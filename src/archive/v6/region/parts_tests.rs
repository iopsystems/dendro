//! `Index` parts (FORMAT-v6-regions §R3.1): the merge in open, against a
//! file that states the same catalog inline, and each damage case.

use super::parts::{Body, Edits, PartRef};
use super::testing::RegionFixture;
use super::*;
use crate::archive::v6::log::{self, Opened};
use crate::archive::Archive;
use crate::error::Error;

const S: u64 = MIN_REGION_BYTES;
const SRC: u32 = 1;

/// A source with metadata, two streams, five segments and live rows.
fn content() -> RegionFixture {
    let mut f = RegionFixture::create(S);
    assert_eq!(
        f.add_source_with_metadata("src", &[("a", "1"), ("b", "2"), ("c", "3")]),
        SRC
    );
    assert_eq!(f.define_stream(SRC, "s"), 1);
    assert_eq!(f.define_stream(SRC, "t"), 2);
    for seq in 1..=3u64 {
        let ts = seq as i64 * 10;
        f.segment(SRC, 1, seq, 2, ts, ts + 1, format!("s{seq}").as_bytes());
    }
    for seq in 1..=2u64 {
        let ts = seq as i64 * 10;
        f.segment(SRC, 2, seq, 2, ts, ts + 1, format!("t{seq}").as_bytes());
    }
    f.wal_row(SRC, 1, 100, b"live");
    f
}

/// [`content`] with its segments and metadata moved into parts, and an
/// `Index` naming them.
fn with_parts() -> RegionFixture {
    let mut f = content();
    f.move_segments_to_part(SRC);
    f.move_metadata_to_part(SRC);
    f.index();
    f
}

/// [`content`] with the same regions in use and the same catalog inline:
/// a cold region holding a blob nothing names, then an `Index`.
fn inline_twin() -> RegionFixture {
    let mut f = content();
    f.cold_region(&[b"nothing names this"]);
    f.index();
    f
}

fn open(f: &RegionFixture) -> crate::error::Result<Opened> {
    log::open(f.bytes(), "f")
}

fn corrupt(f: &RegionFixture) -> String {
    match Archive::open_bytes(f.bytes().to_vec()) {
        Err(e @ Error::Corrupt { .. }) => e.to_string(),
        Err(e) => panic!("not Corrupt: {e:?}"),
        Ok(_) => panic!("opened"),
    }
}

/// The parts the next `Index` of `f` would name, edited by `edit`, and an
/// `Index` naming them.
fn index_with(f: &mut RegionFixture, edit: impl FnOnce(&mut Vec<PartRef>)) {
    let mut refs = f.w.parts_section();
    edit(&mut refs);
    f.w.parts_override = Some(refs);
    f.index();
}

/// The newest `Index` of `f`, decoded, with its parts unmerged.
fn newest_index(f: &RegionFixture) -> crate::archive::v6::index::IndexMeta {
    let o = open(f).unwrap();
    let space = &o.regions.as_ref().unwrap().space;
    let m = Mapped {
        inner: f.bytes(),
        space,
        check_headers: false,
    };
    let fr = read_framed(&m, o.newest_index, o.end).unwrap().unwrap();
    match log::decode(&fr).unwrap().0 {
        log::Decoded::Index(i) => *i,
        _ => panic!("not an Index"),
    }
}

/// §R3.1, "The catalog an `Index` states": a file whose newest `Index`
/// names a metadata part and a `Segments` part opens to the catalog of a
/// file that states the same content inline. The parts are named, and
/// the inline sections leave out what they hold.
#[test]
fn a_catalog_with_parts_equals_the_one_stated_inline() {
    let f = with_parts();
    let i = newest_index(&f);
    assert_eq!(i.parts.len(), 2);
    let src = &i.catalog.sources[&SRC];
    assert!(src.metadata.is_empty());
    assert!(src.streams.values().all(|s| s.segments.is_empty()));
    let got = open(&f).unwrap();
    let want = open(&inline_twin()).unwrap();
    assert_eq!(got.catalog, want.catalog);
    assert_eq!(got.regions.as_ref().unwrap().parts.addresses().len(), 2);
    assert_eq!(want.catalog.sources[&SRC].metadata.len(), 3);
    assert_eq!(
        want.catalog.sources[&SRC]
            .streams
            .values()
            .map(|s| s.segments.len())
            .sum::<usize>(),
        5
    );
    // The same through the public reads.
    let a = Archive::open_bytes(f.bytes().to_vec()).unwrap();
    let b = Archive::open_bytes(inline_twin().bytes().to_vec()).unwrap();
    assert_eq!(a.read_sources().unwrap(), b.read_sources().unwrap());
    for s in ["s", "t"] {
        assert_eq!(
            a.read_segments(1, s).unwrap(),
            b.read_segments(1, s).unwrap()
        );
    }
}

/// The meta length of the newest `Index` of `f`.
fn index_meta_len(f: &RegionFixture) -> usize {
    let o = open(f).unwrap();
    let m = Mapped {
        inner: f.bytes(),
        space: &o.regions.as_ref().unwrap().space,
        check_headers: false,
    };
    read_framed(&m, o.newest_index, o.end)
        .unwrap()
        .unwrap()
        .meta
        .len()
}

/// Apply the same changes to a file with parts, `a`, and its inline
/// twin, `b`. When `op` writes an `Index`, `a`'s is padded to the length
/// of `b`'s, so the records after it lie at the same log addresses in
/// both.
fn change_both(a: &mut RegionFixture, b: &mut RegionFixture, op: impl Fn(&mut RegionFixture)) {
    let before = open(b).unwrap().newest_index;
    op(b);
    if open(b).unwrap().newest_index != before {
        a.w.pad_index_to = Some(index_meta_len(b));
    }
    op(a);
    a.w.pad_index_to = None;
}

/// The catalog of `f`, with `skipped_unknown` clear: the padding of a
/// file with parts is a section this build skips.
fn catalog(f: &RegionFixture) -> crate::archive::v6::catalog::Catalog {
    let mut c = open(f).unwrap().catalog;
    c.skipped_unknown = false;
    c
}

/// §R3.1, "Frozen entries": the log after an `Index` with parts applies
/// to the merged catalog, and the next `Index` states the changes as
/// `dead` bits, inline replacements and `removed` keys. At each step the
/// catalog equals the inline twin's, before the next `Index`, after it,
/// and after a region change whose `Index` names the parts again.
#[test]
fn dead_bits_and_removed_keys_state_the_changes() {
    let mut a = content();
    a.move_segments_to_part(SRC);
    a.move_metadata_to_part(SRC);
    let mut b = content();
    b.cold_region(&[b"nothing names this"]);
    change_both(&mut a, &mut b, |f| {
        f.index();
    });
    change_both(&mut a, &mut b, |f| {
        f.drop_segment(SRC, 1, 2);
        // Replace a segment in place: a drop, then the same seq again.
        f.drop_segment(SRC, 2, 1);
        f.segment(SRC, 2, 1, 3, 10, 12, b"t1 again");
        f.segment(SRC, 1, 4, 1, 40, 40, b"s4");
        f.patch_metadata(SRC, &[("a", "one"), ("d", "4")], &["b"]);
    });
    assert_eq!(catalog(&a), catalog(&b));
    change_both(&mut a, &mut b, |f| {
        f.index();
    });
    let i = newest_index(&a);
    let dead: Vec<_> = i.parts.iter().map(|p| p.edits.clone()).collect();
    assert!(
        dead.contains(&Edits::Metadata {
            removed: vec!["b".into()]
        }),
        "{dead:?}"
    );
    // Ordinals: (1,1) (1,2) (1,3) (2,1) (2,2); (1,2) dropped and (2,1)
    // replaced.
    assert!(
        dead.contains(&Edits::Segments {
            entries: 5,
            dead: vec![0b0_1010],
        }),
        "{dead:?}"
    );
    let inline = &i.catalog.sources[&SRC];
    assert_eq!(
        inline.metadata.keys().collect::<Vec<_>>(),
        vec!["a", "d"],
        "a set key and a changed key inline"
    );
    assert_eq!(
        inline.streams[&2].segments.len(),
        1,
        "the replacement inline"
    );
    assert_eq!(catalog(&a), catalog(&b));
    change_both(&mut a, &mut b, |f| {
        f.change_region();
        f.wal_row(SRC, 1, 101, b"after");
    });
    assert_eq!(newest_index(&a).parts.len(), 2);
    assert_eq!(catalog(&a), catalog(&b));
}

/// Region files without parts read no part.
#[test]
fn a_file_without_parts_reads_none() {
    let o = open(&inline_twin()).unwrap();
    assert!(o.regions.unwrap().parts.is_empty());
}

// The damage cases. Each is `Corrupt`, and the message names the rule.

/// §R3.1: "The `entries` of the part's `edits` in the `Parts` section
/// must equal the body's `entries`; a part whose counts differ is damage
/// (`Corrupt`)."
#[test]
fn entries_that_differ_from_the_body_are_corrupt() {
    let mut f = content();
    f.move_segments_to_part(SRC);
    index_with(&mut f, |refs| {
        refs[0].edits = Edits::Segments {
            entries: 6,
            dead: vec![],
        }
    });
    let e = corrupt(&f);
    assert!(
        e.contains("6 entries in the Parts section and 5 in its body"),
        "{e}"
    );
}

/// §R3.1: "A segment stated twice (in two parts ...) is damage."
#[test]
fn a_segment_in_two_parts_is_corrupt() {
    let mut f = content();
    f.move_segments_to_part(SRC);
    let entries = match &f.w.parts[0].content {
        Body::Segments(e) => e.clone(),
        _ => unreachable!(),
    };
    f.w.write_part(SRC, Body::Segments(entries));
    // The encoder sets the second part's bits; a damaged section clears
    // them.
    index_with(&mut f, |refs| {
        refs[1].edits = Edits::Segments {
            entries: 5,
            dead: vec![],
        }
    });
    let e = corrupt(&f);
    assert!(e.contains("is stated twice"), "{e}");
}

/// §R3.1: "A segment stated twice (... in a part with its bit clear and
/// inline) is damage."
#[test]
fn a_segment_in_a_part_and_inline_is_corrupt() {
    let mut f = content();
    f.move_segments_to_part(SRC);
    // The part's entry for (1, 2) live, and the same seq inline.
    f.drop_segment(SRC, 1, 2);
    f.segment(SRC, 1, 2, 9, 20, 29, b"s2 again");
    index_with(&mut f, |refs| {
        refs[0].edits = Edits::Segments {
            entries: 5,
            dead: vec![],
        }
    });
    let e = corrupt(&f);
    assert!(
        e.contains("segment 2 of stream 1 of source 1 is stated twice"),
        "{e}"
    );
}

/// §R3.1: "A source has at most one such part" (a metadata part).
#[test]
fn a_source_with_two_metadata_parts_is_corrupt() {
    let mut f = content();
    f.move_metadata_to_part(SRC);
    index_with(&mut f, |refs| {
        let again = refs[0].clone();
        refs.push(again);
    });
    let e = corrupt(&f);
    assert!(e.contains("has two metadata parts"), "{e}");
}

/// §R2.1: "A part must fit half a region."
#[test]
fn a_part_larger_than_half_a_region_is_corrupt() {
    let mut f = content();
    f.move_metadata_to_part(SRC);
    index_with(&mut f, |refs| refs[0].body.len = (S / 2 + 1) as u32);
    let e = corrupt(&f);
    assert!(e.contains("more than half a region"), "{e}");
    // The control: at half a region exactly, the size check passes and
    // the CRC check fails.
    let mut f = content();
    f.move_metadata_to_part(SRC);
    index_with(&mut f, |refs| refs[0].body.len = (S / 2) as u32);
    let e = corrupt(&f);
    assert!(!e.contains("more than half a region"), "{e}");
}

/// §R5 step 4: each part is "checked by its CRC". A body damaged in
/// place does not match the CRC its `ref` carries.
#[test]
fn a_part_that_fails_its_crc_is_corrupt() {
    let mut f = content();
    f.move_metadata_to_part(SRC);
    f.index();
    let body = f.w.parts[0].body;
    let space = f.w.space();
    let (_, at) = space.to_file(body.offset).unwrap();
    f.bytes_mut()[at as usize + 2] ^= 1;
    let e = corrupt(&f);
    assert!(e.contains("does not match its CRC"), "{e}");
}

/// §R3.1: "`dead` is either empty (`dead_len` 0, no entry dead) or
/// `ceil(entries / 8)` bytes ... as is a `dead_len` of another length."
#[test]
fn a_dead_bitmap_of_another_length_is_corrupt() {
    let mut f = content();
    f.move_segments_to_part(SRC);
    index_with(&mut f, |refs| {
        refs[0].edits = Edits::Segments {
            entries: 5,
            dead: vec![0, 0],
        }
    });
    let e = corrupt(&f);
    assert!(e.contains("dead bitmap of 2 bytes"), "{e}");
}

/// §R3.1: "... as is ... an entry of a stream the `Streams` section does
/// not define."
#[test]
fn an_entry_of_an_undefined_stream_is_corrupt() {
    let mut f = content();
    let mut entries = f.w.inline_segments(SRC);
    entries.retain(|e| e.0 == 2);
    for e in &mut entries {
        e.0 = 9;
    }
    f.w.write_part(SRC, Body::Segments(entries));
    index_with(&mut f, |refs| {
        refs[0].edits = Edits::Segments {
            entries: 2,
            dead: vec![],
        }
    });
    let e = corrupt(&f);
    assert!(
        e.contains("stream 9, which the Streams section does not define"),
        "{e}"
    );
}

/// A part of a source the `Sources` section does not hold: its metadata
/// and segments have no source to merge into.
#[test]
fn a_part_of_an_unknown_source_is_corrupt() {
    let mut f = content();
    f.move_metadata_to_part(SRC);
    index_with(&mut f, |refs| refs[0].source_id = 7);
    let e = corrupt(&f);
    assert!(e.contains("names source 7"), "{e}");
}

/// §R3.1: a `Segments` body is "ordered by `stream_id` then the segment's
/// `seq`", and nothing follows it; §R9 checks "its encoding".
#[test]
fn a_part_body_out_of_order_or_with_trailing_bytes_is_corrupt() {
    let mut f = content();
    let mut entries = f.w.inline_segments(SRC);
    entries.swap(0, 1);
    f.w.write_part(SRC, Body::Segments(entries));
    index_with(&mut f, |_| {});
    let e = corrupt(&f);
    assert!(e.contains("not ordered by stream_id then seq"), "{e}");

    let mut f = content();
    let space = f.w.space();
    let mut bytes = Body::Metadata(f.w.catalog.sources[&SRC].metadata.clone())
        .encode(crate::archive::v6::index::Addrs(Some(&space)));
    bytes.push(0);
    let body = f.w.write_part_bytes(&bytes);
    f.w.name_part(SRC, body, Body::Metadata(Default::default()));
    index_with(&mut f, |_| {});
    let e = corrupt(&f);
    assert!(
        e.contains("does not decode") && e.contains("trailing"),
        "{e}"
    );
}

/// A part's `ref` must lie in its region's records, after the header
/// block (§R2.2).
#[test]
fn a_part_inside_a_header_block_is_corrupt() {
    let mut f = content();
    f.move_metadata_to_part(SRC);
    index_with(&mut f, |refs| {
        refs[0].body.offset = within_set(refs[0].body.offset, 64)
    });
    let e = corrupt(&f);
    assert!(e.contains("lies outside its region's records"), "{e}");
}

fn within_set(a: u64, w: u64) -> u64 {
    addr(seq_of(a), w)
}

/// "the Parts section appears twice".
#[test]
fn a_parts_section_twice_is_corrupt() {
    let mut f = content();
    f.move_metadata_to_part(SRC);
    f.w.extra_section = Some(parts::PARTS_SECTION);
    f.index();
    let e = corrupt(&f);
    assert!(e.contains("the Parts section appears twice"), "{e}");
}

/// §R3.1, "What does not move": "a reader refuses a `what` it does not
/// know", by §14.6's high-bit rule: `UnsupportedFeature`, not `Corrupt`.
#[test]
fn an_unknown_what_is_an_unsupported_feature() {
    let mut f = content();
    f.move_metadata_to_part(SRC);
    f.index();
    // Find the Parts section's first `what` byte in the newest Index and
    // set it to 2, then rewrite the record's CRCs.
    let o = open(&f).unwrap();
    let space = o.regions.as_ref().unwrap().space.clone();
    let (_, at) = space.to_file(o.newest_index).unwrap();
    let m = Mapped {
        inner: f.bytes(),
        space: &space,
        check_headers: false,
    };
    let fr = read_framed(&m, o.newest_index, o.end).unwrap().unwrap();
    let mut meta = fr.meta.clone();
    let code = parts::PARTS_SECTION.to_le_bytes();
    let pos = (0..meta.len() - 10)
        .rev()
        .find(|&i| meta[i..i + 2] == code && meta[i + 6..i + 10] == 1u32.to_le_bytes())
        .expect("the Parts section");
    meta[pos + 10] = 2;
    let (seq, nonce) = {
        let (p, n) = space.region(seq_of(o.newest_index)).unwrap();
        let _ = p;
        (seq_of(o.newest_index), n)
    };
    let rec = crate::archive::v6::record::encode_seeded(
        Some(seed_crc(seq, nonce)),
        fr.head.kind,
        fr.head.number,
        fr.head.index_offset,
        &meta,
        &[],
    );
    assert_eq!(rec.len() as u64, o.end - o.newest_index);
    f.bytes_mut()[at as usize..at as usize + rec.len()].copy_from_slice(&rec);
    let e = Archive::open_bytes(f.bytes().to_vec()).unwrap_err();
    assert!(
        matches!(&e, Error::UnsupportedFeature { feature, .. } if feature.contains("an Index part of kind (`what`) 2")),
        "{e:?}"
    );
}

/// §R5 step 4: the parts of every `Index` of the log are read, an
/// earlier one's included, so a damaged part that only an `Index` a later
/// one replaces names is still found.
#[test]
fn a_damaged_part_of_an_earlier_index_is_corrupt() {
    let mut f = content();
    let i = f.move_metadata_to_part(SRC);
    f.index();
    let body = f.w.parts[i].body;
    f.unname_part(i);
    f.index();
    f.wal_row(SRC, 1, 101, b"after");
    let space = f.w.space();
    let (_, at) = space.to_file(body.offset).unwrap();
    open(&f).unwrap();
    f.bytes_mut()[at as usize] ^= 1;
    let e = corrupt(&f);
    assert!(e.contains("does not match its CRC"), "{e}");
}

/// §R3: "a part whose region now holds another `seq` is gone." §R5 step
/// 5: every part the `Index` names "must lie in a region whose header
/// holds that `seq`"; "a reader whose two consecutive attempts read the
/// same header vector and meet the same mismatch reports `Corrupt`". The
/// cold region is freed, and then reused by another cold region. The
/// check is the `Index`'s decode, which resolves every `(seq, offset)`,
/// a part's `ref` included, through the regions of the header vector.
#[test]
fn a_part_whose_region_holds_another_seq_is_corrupt_at_open() {
    let f0 = with_parts();
    let cold = f0.w.parts[0].body;
    let space = f0.w.space();
    let (p, _) = space.region(seq_of(cold.offset)).unwrap();
    for reuse in [false, true] {
        let mut f = f0.clone();
        f.free_unpunched(p);
        if reuse {
            assert_eq!(f.cold_region(&[b"another use"]), p);
        }
        let mut counts = log::Counts::default();
        let (header_rec, header, _) = log::read_header(f.bytes(), "f").unwrap();
        let _ = header_rec;
        let got = open::open(f.bytes(), "f", &header, &mut counts);
        let e = got.unwrap_err();
        assert!(matches!(e, Error::Corrupt { .. }), "{e:?}");
        assert!(
            e.to_string()
                .contains(&format!("names seq {}", seq_of(cold.offset))),
            "{e}"
        );
        // The second attempt read the same vector and met the same
        // mismatch.
        assert_eq!(counts.restarts, 1);
    }
}

/// `verify` runs the open's checks of every part (§R9): a part damaged
/// after the handle opened is reported at both depths.
#[test]
fn verify_finds_a_damaged_part() {
    use crate::archive::Depth;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.dendro");
    let mut f = with_parts();
    std::fs::write(&path, f.bytes()).unwrap();
    let db = Archive::open(&path).unwrap();
    assert!(db.verify(Depth::Full).unwrap().problems.is_empty());
    let body = f.w.parts[0].body;
    let (_, at) = f.w.space().to_file(body.offset).unwrap();
    f.bytes_mut()[at as usize + 1] ^= 1;
    std::fs::write(&path, f.bytes()).unwrap();
    for depth in [Depth::Quick, Depth::Full] {
        let problems: Vec<String> = db
            .verify(depth)
            .unwrap()
            .problems
            .iter()
            .map(|p| format!("{p:?}"))
            .collect();
        assert!(
            problems
                .iter()
                .any(|p| p.contains("does not match its CRC")),
            "{depth:?}: {problems:?}"
        );
    }
}

/// §R2.6: "A part is a `Blobs` record of its own, with `count` 1", in a
/// cold region. The open checks a part by its CRC and its region's header
/// (§R5 step 4), so a range of a head region whose bytes match the CRC
/// opens; `verify` at `Depth::Full` reports it (§R9). Here an `Index`
/// names the payload of a WAL row, which encodes a metadata map, as a
/// metadata part.
#[test]
fn verify_finds_a_part_that_is_not_a_blobs_record() {
    use crate::archive::Depth;
    let mut f = content();
    let map = std::collections::BTreeMap::from([("from".to_string(), "a row".to_string())]);
    let space = f.w.space();
    let bytes = Body::Metadata(map.clone()).encode(crate::archive::v6::index::Addrs(Some(&space)));
    f.wal_row(SRC, 2, 500, &bytes);
    let row = f.w.catalog.sources[&SRC].streams[&2].live[&500].row;
    f.w.name_part(SRC, row, Body::Metadata(map.clone()));
    // The part's key is merged in, not removed.
    index_with(&mut f, |refs| {
        refs[0].edits = Edits::Metadata { removed: vec![] }
    });
    let mut want = f.w.catalog.sources[&SRC].metadata.clone();
    for (k, v) in &map {
        want.entry(k.clone()).or_insert_with(|| v.clone());
    }
    assert_eq!(open(&f).unwrap().catalog.sources[&SRC].metadata, want);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.dendro");
    std::fs::write(&path, f.bytes()).unwrap();
    let db = Archive::open(&path).unwrap();
    let problems = |depth| -> Vec<String> {
        db.verify(depth)
            .unwrap()
            .problems
            .iter()
            .map(|p| format!("{p:?}"))
            .collect()
    };
    assert!(
        problems(Depth::Quick).is_empty(),
        "{:?}",
        problems(Depth::Quick)
    );
    let full = problems(Depth::Full);
    assert_eq!(full.len(), 1, "{full:?}");
    assert!(
        full[0].contains("is not the one blob of a Blobs record of a cold region"),
        "{full:?}"
    );
    // The control: the same file with the part in a cold region.
    let f = with_parts();
    std::fs::write(&path, f.bytes()).unwrap();
    let db = Archive::open(&path).unwrap();
    assert!(db.verify(Depth::Full).unwrap().problems.is_empty());
}

/// A writer of this build does not open a file whose `Index` names parts.
#[cfg(feature = "write")]
#[test]
fn a_writer_refuses_a_file_with_parts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.dendro");
    let f = with_parts();
    std::fs::write(&path, f.bytes()).unwrap();
    let e = crate::archive::ArchiveMut::open_with_layout(
        &path,
        crate::archive::Layout::Regions { region_bytes: S },
    )
    .unwrap_err();
    assert!(
        matches!(&e, Error::UnsupportedFeature { feature, .. } if feature.contains("Index parts")),
        "{e:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), f.bytes());
}

/// A merge copies a part's body, so the `Index` the catalog is built from
/// is charged each body's length for every part it names, to a parts
/// budget of eight times the file's length plus 1 MiB. Here forty sources
/// name one metadata body of about 1.9 MiB; the file is about 8 MiB.
/// Charged only when read, the body would cost 1.9 MiB, and the open would
/// build forty copies of it.
#[test]
fn a_body_named_many_times_counts_against_the_budget() {
    let mut f = RegionFixture::create(S);
    let ids: Vec<u32> = (0..40).map(|i| f.add_source(&format!("src{i}"))).collect();
    let big = std::collections::BTreeMap::from([("k".to_string(), "v".repeat(1_900_000))]);
    let space = f.w.space();
    let bytes = Body::Metadata(big.clone()).encode(crate::archive::v6::index::Addrs(Some(&space)));
    let body = f.w.write_part_bytes(&bytes);
    let refs: Vec<PartRef> = ids
        .iter()
        .map(|&source_id| PartRef {
            source_id,
            body,
            edits: Edits::Metadata { removed: vec![] },
        })
        .collect();
    // The control: named by one source, the file opens.
    let mut one = f.clone();
    one.w.parts_override = Some(refs[..1].to_vec());
    one.index();
    let o = open(&one).unwrap();
    assert_eq!(o.catalog.sources[&ids[0]].metadata, big);
    f.w.parts_override = Some(refs);
    f.index();
    let e = corrupt(&f);
    assert!(
        e.contains("parts the Index records of the log name cost more than"),
        "{e}"
    );
}

/// §R6.5 writes an `Index` at every clean close, and §R6.4 step 3 goes on
/// in the same region, so a head region's log can hold many `Index`
/// records naming the same parts. Each `Index` the catalog is not built
/// from is checked, not merged: its metadata parts cost a source lookup.
/// Here 120 `Index` records name one metadata part of about 1.9 MiB in a
/// file of about 8 MiB, and the file opens. Each follows a `PatchMetadata`
/// of another key, so no two state the same `Sources` section and each
/// is checked.
#[test]
fn a_head_log_of_many_index_records_naming_one_part_opens() {
    let mut f = RegionFixture::create(S);
    let value = "v".repeat(1_900_000);
    let id = f.add_source_with_metadata("src", &[("k", &value)]);
    f.move_metadata_to_part(id);
    for n in 0..120 {
        f.patch_metadata(id, &[(&format!("n{n}"), "x")], &[]);
        f.index();
    }
    let o = open(&f).unwrap();
    assert_eq!(o.catalog.sources[&id].metadata["k"], value);
    assert_eq!(o.catalog.sources[&id].metadata.len(), 121);
    assert!(f.bytes().len() < 9 << 20, "{}", f.bytes().len());
    let a = Archive::open_bytes(f.bytes().to_vec()).unwrap();
    assert_eq!(a.read_sources().unwrap().len(), 1);
}

/// §R3.1: "an entry of a stream the `Streams` section does not define" is
/// damage, a dead entry included.
#[test]
fn a_dead_entry_of_an_undefined_stream_is_corrupt() {
    let mut f = content();
    let mut entries = f.w.inline_segments(SRC);
    entries.retain(|e| e.0 == 2);
    for e in &mut entries {
        e.0 = 9;
    }
    f.w.write_part(SRC, Body::Segments(entries));
    index_with(&mut f, |refs| {
        refs[0].edits = Edits::Segments {
            entries: 2,
            dead: vec![0b11],
        }
    });
    let e = corrupt(&f);
    assert!(
        e.contains("stream 9, which the Streams section does not define"),
        "{e}"
    );
}

/// §R3.1: a `Segments` body is "ordered by `stream_id` then the segment's
/// `seq`", so one entry twice in one body is damage, whether its `dead`
/// bits are clear or set.
#[test]
fn the_same_entry_twice_in_one_part_is_corrupt() {
    for dead in [vec![], vec![0b11]] {
        let mut f = content();
        let mut entries = f.w.inline_segments(SRC);
        entries.truncate(1);
        entries.push(entries[0].clone());
        let space = f.w.space();
        let bytes = Body::Segments(entries).encode(crate::archive::v6::index::Addrs(Some(&space)));
        let body = f.w.write_part_bytes(&bytes);
        f.w.name_part(SRC, body, Body::Segments(vec![]));
        index_with(&mut f, |refs| {
            refs[0].edits = Edits::Segments {
                entries: 2,
                dead: dead.clone(),
            }
        });
        let e = corrupt(&f);
        assert!(e.contains("is stated twice in one part"), "{dead:?}: {e}");
    }
}

/// §R3.1, "Frozen entries": after a `SetIdentity` of a source whose
/// metadata is in a part, "the part is no longer named; the source's
/// metadata is inline again". The catalog equals the inline twin's before
/// the next `Index` (the log applies the `SetIdentity` to the merged
/// catalog) and after it. A part still named, with the part's keys
/// `removed`, states the same catalog.
#[test]
fn set_identity_un_names_a_metadata_part() {
    use crate::archive::v6::ops::Op;
    let set_identity = |f: &mut RegionFixture| {
        let labels = f.w.catalog.sources[&SRC].labels.clone();
        f.w.commit(&[Op::SetIdentity {
            source_id: SRC,
            labels,
            metadata: [("x".to_string(), "9".to_string())].into(),
        }]);
    };
    for keep_naming in [false, true] {
        let mut a = content();
        a.move_metadata_to_part(SRC);
        let mut b = content();
        b.cold_region(&[b"nothing names this"]);
        change_both(&mut a, &mut b, |f| {
            f.index();
        });
        change_both(&mut a, &mut b, set_identity);
        assert_eq!(catalog(&a), catalog(&b));
        if !keep_naming {
            let i =
                a.w.parts
                    .iter()
                    .position(|p| matches!(p.content, Body::Metadata(_)))
                    .unwrap();
            a.unname_part(i);
        }
        change_both(&mut a, &mut b, |f| {
            f.index();
        });
        let i = newest_index(&a);
        assert_eq!(i.parts.len(), usize::from(keep_naming));
        if keep_naming {
            assert_eq!(
                i.parts[0].edits,
                Edits::Metadata {
                    removed: vec!["a".into(), "b".into(), "c".into()]
                }
            );
        }
        assert_eq!(
            i.catalog.sources[&SRC].metadata,
            [("x".to_string(), "9".to_string())].into()
        );
        assert_eq!(catalog(&a), catalog(&b), "keep naming: {keep_naming}");
    }
}

/// Segments 1 and 2 of stream 1 in head region A, a region change,
/// segment 3, all three moved to a part, segments 1 and 2 dropped, an
/// `Index` naming the part with their `dead` bits, a region change, and
/// region A freed (§R7.2: nothing the catalog names is in it). With
/// `reuse`, a region change then takes A's position again. Returns the
/// file and A's position.
fn retained(reuse: bool) -> (RegionFixture, u32) {
    let mut f = RegionFixture::create(S);
    assert_eq!(f.add_source("src"), SRC);
    assert_eq!(f.define_stream(SRC, "s"), 1);
    f.segment(SRC, 1, 1, 1, 10, 10, b"one");
    f.segment(SRC, 1, 2, 1, 20, 20, b"two");
    let a = f.head_position();
    f.change_region();
    f.segment(SRC, 1, 3, 1, 30, 30, b"three");
    f.move_segments_to_part(SRC);
    f.index();
    f.drop_segment(SRC, 1, 1);
    f.drop_segment(SRC, 1, 2);
    f.index();
    f.change_region();
    f.free(a);
    if reuse {
        f.change_region();
        assert_eq!(f.head_position(), a, "the change reuses A's position");
    }
    (f, a)
}

/// Every reader of `f` sees one segment, `seq` 3, of stream 1: a fresh
/// open, `open_bytes`, and `verify` at both depths with no problem.
fn reads_segment_3(f: &RegionFixture, what: &str) {
    use crate::archive::Depth;
    let o = open(f).unwrap_or_else(|e| panic!("{what}: {e}"));
    let segs: Vec<u64> = o.catalog.sources[&SRC].streams[&1]
        .segments
        .keys()
        .copied()
        .collect();
    assert_eq!(segs, vec![3], "{what}");
    let a = Archive::open_bytes(f.bytes().to_vec()).unwrap_or_else(|e| panic!("{what}: {e}"));
    let rows: Vec<u64> = a
        .read_segments(i64::from(SRC), "s")
        .unwrap()
        .iter()
        .map(|s| s.seq)
        .collect();
    assert_eq!(rows, vec![3], "{what}");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.dendro");
    std::fs::write(&path, f.bytes()).unwrap();
    let db = Archive::open(&path).unwrap_or_else(|e| panic!("{what}: {e}"));
    for depth in [Depth::Quick, Depth::Full] {
        let problems = db.verify(depth).unwrap().problems;
        assert!(problems.is_empty(), "{what}, {depth:?}: {problems:?}");
    }
}

/// §R5 step 5 checks "every `(seq, offset)` the resulting catalog names";
/// a dead entry of a part is not in the catalog, so its `ref`s are not
/// resolved. After ordinary retention the immutable part still names
/// segments 1 and 2 in region A, which is freed, and then reused: every
/// reader opens the file with one segment.
#[test]
fn a_dead_entry_naming_a_freed_region_is_not_resolved() {
    for reuse in [false, true] {
        let (f, _) = retained(reuse);
        let i = newest_index(&f);
        assert_eq!(
            i.parts[0].edits,
            Edits::Segments {
                entries: 3,
                dead: vec![0b011]
            },
            "reuse {reuse}"
        );
        reads_segment_3(&f, &format!("reuse {reuse}"));
    }
}

/// The same for a dead entry whose caller-index `ref` alone names a freed
/// region: its data lies in a region in use.
#[test]
fn a_dead_entry_whose_caller_index_names_a_freed_region_is_not_resolved() {
    let mut f = RegionFixture::create(S);
    assert_eq!(f.add_source("src"), SRC);
    assert_eq!(f.define_stream(SRC, "s"), 1);
    f.segment(SRC, 1, 1, 1, 10, 10, b"one");
    let a = f.head_position();
    f.change_region();
    f.segment(SRC, 1, 2, 1, 20, 20, b"two");
    f.segment(SRC, 1, 3, 1, 30, 30, b"three");
    let segs = f.w.catalog.sources[&SRC].streams[&1].segments.clone();
    // Entry 2's data is segment 2's, in the head region; its caller index
    // names segment 1's data, in A.
    let mut two = segs[&2].clone();
    two.index = Some(segs[&1].data);
    let entries = vec![(1, 2, two), (1, 3, segs[&3].clone())];
    f.w.write_part(SRC, Body::Segments(entries));
    f.drop_segment(SRC, 1, 1);
    f.drop_segment(SRC, 1, 2);
    f.index();
    f.change_region();
    f.free(a);
    let i = newest_index(&f);
    assert_eq!(
        i.parts[0].edits,
        Edits::Segments {
            entries: 2,
            dead: vec![0b01]
        }
    );
    reads_segment_3(&f, "caller index");
}

/// The converse: a live entry of a part naming a freed region is §R5 step
/// 5's mismatch. The open restarts once, meets the same mismatch over the
/// same header vector, and reports `Corrupt`.
#[test]
fn a_live_entry_naming_a_freed_region_is_corrupt_after_one_restart() {
    let mut f = RegionFixture::create(S);
    assert_eq!(f.add_source("src"), SRC);
    assert_eq!(f.define_stream(SRC, "s"), 1);
    f.segment(SRC, 1, 1, 1, 10, 10, b"one");
    let a = f.head_position();
    f.change_region();
    f.segment(SRC, 1, 2, 1, 20, 20, b"two");
    f.move_segments_to_part(SRC);
    f.index();
    f.change_region();
    // No writer frees a region the catalog names; the reader must not
    // take it for a dead entry.
    f.free(a);
    let (r, counts) = log::open_counting(f.bytes(), "f");
    let e = match r {
        Err(e @ Error::Corrupt { .. }) => e.to_string(),
        other => panic!("not Corrupt: {other:?}"),
    };
    assert!(
        e.contains("holds segment 1 of stream 1 live") && e.contains("no region at position"),
        "{e}"
    );
    assert_eq!(counts.restarts, 1);
    assert!(corrupt(&f).contains("holds segment 1 of stream 1 live"));
}

/// A file of 8 MiB regions whose source [`SRC`] has stream 1 with `n`
/// segments, all moved into one `Segments` part, and no `Index` naming
/// the part yet.
pub(crate) fn large_segments_part(n: u64) -> RegionFixture {
    use crate::archive::v6::ops::{Op, SegmentOp};
    let mut f = RegionFixture::create(8 << 20);
    assert_eq!(f.add_source_with_metadata("src", &[("k", "0")]), SRC);
    assert_eq!(f.define_stream(SRC, "s"), 1);
    let ops: Vec<Op<Vec<u8>>> = (1..=n)
        .map(|seq| {
            Op::Segment(SegmentOp {
                source_id: SRC,
                stream_id: 1,
                seq,
                rows: 1,
                first_ts: seq as i64,
                last_ts: seq as i64,
                dropped_leading: 0,
                data: vec![1],
                index: None,
            })
        })
        .collect();
    f.w.commit(&ops);
    f.move_segments_to_part(SRC);
    f
}

/// Open and close cycles that change no segment, stream, source or part
/// write `Index` records whose parts check the same way, though other
/// fields of their `Sources` and `Streams` sections (a heartbeat, a live
/// summary) may differ. Here the records are equal: the open checks the
/// parts of the first earlier `Index` and not those of the others, so a
/// log of thousands of them naming a `Segments` part of 12,000 entries
/// opens within the parts budget.
#[test]
fn a_head_log_of_thousands_of_index_records_naming_a_large_segments_part_opens() {
    const N: u64 = 12_000;
    let mut f = large_segments_part(N);
    let first = f.head_seq();
    // `write_indexes` writes the Index records `index` writes.
    let (mut x, mut y) = (f.clone(), f.clone());
    x.index();
    x.index();
    y.w.write_indexes(2);
    assert_eq!(x.bytes(), y.bytes());
    f.w.write_indexes(4_461);
    assert_eq!(f.head_seq(), first, "one head log");
    // A head region of 8 MiB and the cold region holding the part.
    assert!(f.bytes().len() <= 17 << 20, "{}", f.bytes().len());
    let o = open(&f).unwrap();
    assert_eq!(
        o.catalog.sources[&SRC].streams[&1].segments.len(),
        N as usize
    );
    let a = Archive::open_bytes(f.bytes().to_vec()).unwrap();
    assert_eq!(
        a.read_segments(i64::from(SRC), "s").unwrap().len(),
        N as usize
    );
}

/// [`large_segments_part`] of 12,000 entries, and a metadata part of
/// source 1 holding 1,000 keys, `k0000` to `k0999`, besides `k`.
pub(crate) fn large_segments_and_metadata_parts() -> RegionFixture {
    let mut f = large_segments_part(12_000);
    let keys: Vec<String> = (0..1_000).map(|i| format!("k{i:04}")).collect();
    let set: Vec<(&str, &str)> = keys.iter().map(|k| (k.as_str(), "v")).collect();
    f.patch_metadata(SRC, &set, &[]);
    f.move_metadata_to_part(SRC);
    f
}

/// `cycle` run 1,000 times over `f`, which holds a `Segments` part of
/// 12,000 entries, each time followed by an `Index`, in one head log;
/// the file opens by path and by bytes with every segment. Returns the
/// file.
fn opens_after_cycles(
    mut f: RegionFixture,
    mut cycle: impl FnMut(&mut RegionFixture, i64),
) -> RegionFixture {
    const N: u64 = 12_000;
    let first = f.head_seq();
    for c in 1..=1_000 {
        cycle(&mut f, c);
        f.index();
    }
    assert_eq!(f.head_seq(), first, "one head log");
    let o = open(&f).unwrap();
    assert_eq!(
        o.catalog.sources[&SRC].streams[&1].segments.len(),
        N as usize
    );
    let a = Archive::open_bytes(f.bytes().to_vec()).unwrap();
    assert_eq!(
        a.read_segments(i64::from(SRC), "s").unwrap().len(),
        N as usize
    );
    f
}

/// Each cycle appends one WAL row and retires the row before it, which
/// changes the stream's live summary and `rows_from` in the `Streams`
/// section and the `LiveRecords` section (retiring keeps the `Index`
/// small enough for 1,000 in one head log), and writes an `Index`. No
/// source, stream, inline segment or part changes, so the earlier
/// records check the same way and the open checks the parts once: it
/// stays within the parts budget.
#[test]
fn a_head_log_of_index_records_each_after_an_appended_row_opens() {
    opens_after_cycles(large_segments_part(12_000), |f, c| {
        f.wal_row(SRC, 1, 100_000 + c, b"row");
        f.retire_rows(SRC, 1, 100_000 + c - 1);
    });
}

/// Each cycle patches one metadata key, which changes the source's
/// entry in the `Sources` section, and writes an `Index`. As with
/// appended rows, the parts are checked once.
#[test]
fn a_head_log_of_index_records_each_after_a_metadata_patch_opens() {
    opens_after_cycles(large_segments_part(12_000), |f, c| {
        f.patch_metadata(SRC, &[("k", &c.to_string())], &[]);
    });
}

/// Each cycle removes one key of the metadata part, which changes the
/// part's `removed` edits in the `Parts` section, and writes an `Index`.
/// The check does not read `removed`, so the parts are checked once and
/// the open stays within the parts budget; the merge drops each key
/// removed.
#[test]
fn a_head_log_of_index_records_each_after_a_metadata_part_key_removal_opens() {
    let f = large_segments_and_metadata_parts();
    let last = opens_after_cycles(f, |f, c| {
        f.patch_metadata(SRC, &[], &[&format!("k{:04}", c - 1)]);
    });
    let o = open(&last).unwrap();
    let keys: Vec<&String> = o.catalog.sources[&SRC].metadata.keys().collect();
    assert_eq!(keys, ["k"]);
}

/// An earlier `Index` is checked when its `parts_check_key` differs from
/// that of every `Index` checked already: here its `Parts` section equals
/// the one before it, and its inline `Segments` section states segment 2
/// of stream 1, which the part also states live.
#[test]
fn an_earlier_index_with_the_same_parts_and_other_segments_is_checked() {
    let mut f = content();
    f.move_segments_to_part(SRC);
    f.index();
    f.drop_segment(SRC, 1, 2);
    f.segment(SRC, 1, 2, 9, 20, 29, b"s2 again");
    index_with(&mut f, |refs| {
        refs[0].edits = Edits::Segments {
            entries: 5,
            dead: vec![],
        }
    });
    f.wal_row(SRC, 1, 200, b"after");
    f.index();
    let e = corrupt(&f);
    assert!(
        e.contains("segment 2 of stream 1 of source 1 is stated twice"),
        "{e}"
    );
}

/// `f` with a valid `Index`, then an `Index` whose `Parts` section is the
/// one the valid `Index` names and whose inline catalog is `f`'s after
/// `edit`, then a valid `Index` again; the first two are earlier records
/// of the open's log. Returns the open's `Corrupt` message.
fn earlier_index_differing_in_one_respect(
    mut f: RegionFixture,
    edit: impl FnOnce(&mut crate::archive::v6::catalog::Catalog),
) -> String {
    f.index();
    let refs = f.w.parts_section();
    let kept = f.w.catalog.clone();
    edit(&mut f.w.catalog);
    f.w.parts_override = Some(refs);
    f.index();
    f.w.catalog = kept;
    f.wal_row(SRC, 1, 200, b"after");
    f.index();
    corrupt(&f)
}

/// An earlier `Index` that differs from the valid one before it only in
/// its `Parts` section, whose `Segments` part states 6 entries over a
/// body of 5, is checked, and is `Corrupt`.
#[test]
fn an_earlier_index_differing_only_in_a_parts_entry_count_is_checked() {
    let mut f = content();
    f.move_segments_to_part(SRC);
    f.index();
    let mut refs = f.w.parts_section();
    refs[0].edits = Edits::Segments {
        entries: 6,
        dead: vec![],
    };
    f.w.parts_override = Some(refs);
    f.index();
    f.wal_row(SRC, 1, 200, b"after");
    f.index();
    let e = corrupt(&f);
    assert!(
        e.contains("has 6 entries in the Parts section and 5 in its body"),
        "{e}"
    );
}

/// An earlier `Index` that differs from the valid one before it only in
/// that its `Streams` section lacks stream 2, which the `Segments` part
/// holds entries of, is checked, and is `Corrupt`.
#[test]
fn an_earlier_index_differing_only_by_a_missing_stream_is_checked() {
    let mut f = content();
    f.move_segments_to_part(SRC);
    let e = earlier_index_differing_in_one_respect(f, |c| {
        c.sources.get_mut(&SRC).unwrap().streams.remove(&2).unwrap();
    });
    assert!(
        e.contains("holds an entry of stream 2, which the Streams section does not define"),
        "{e}"
    );
}

/// An earlier `Index` that differs from the valid one before it only in
/// that its `Sources` section lacks source 2, which has a metadata part
/// and no stream, is checked, and is `Corrupt`.
#[test]
fn an_earlier_index_differing_only_by_a_missing_source_is_checked() {
    let mut f = content();
    assert_eq!(f.add_source_with_metadata("two", &[("x", "1")]), 2);
    f.move_metadata_to_part(2);
    let e = earlier_index_differing_in_one_respect(f, |c| {
        let s = c.sources.remove(&2).unwrap();
        assert!(s.streams.is_empty());
    });
    assert!(
        e.contains("the Parts section names source 2, which the Sources section does not hold"),
        "{e}"
    );
}

/// An earlier `Index` that differs from the valid one before it only in
/// the id of one stream, 2 there and 77 here, with as many streams, is
/// checked: the `Segments` part's entries of stream 2 have no stream.
#[test]
fn an_earlier_index_differing_only_in_a_stream_id_is_checked() {
    let mut f = content();
    f.move_segments_to_part(SRC);
    let e = earlier_index_differing_in_one_respect(f, |c| {
        let s = c.sources.get_mut(&SRC).unwrap();
        let mut st = s.streams.remove(&2).unwrap();
        // The part holds stream 2's segments; stream 77 states none.
        st.segments.clear();
        s.streams.insert(77, st);
    });
    assert!(
        e.contains("holds an entry of stream 2, which the Streams section does not define"),
        "{e}"
    );
}

/// An earlier `Index` that differs from the valid one before it only in
/// the source of stream 2, source 1 there and source 2 here, with as many
/// streams of the same ids, is checked: source 1's `Segments` part holds
/// entries of stream 2, which source 1 no longer has.
#[test]
fn an_earlier_index_differing_only_in_a_stream_source_id_is_checked() {
    let mut f = content();
    assert_eq!(f.add_source_with_metadata("two", &[("x", "1")]), 2);
    f.move_segments_to_part(SRC);
    let e = earlier_index_differing_in_one_respect(f, |c| {
        let mut st = c.sources.get_mut(&SRC).unwrap().streams.remove(&2).unwrap();
        // The part holds stream 2's segments; source 2's stream 2 states none.
        st.segments.clear();
        c.sources.get_mut(&2).unwrap().streams.insert(2, st);
    });
    assert!(
        e.contains("holds an entry of stream 2, which the Streams section does not define"),
        "{e}"
    );
}

/// An earlier `Index` that differs from the valid one before it only in
/// the id of one source, 2 there and 77 here, with as many sources, is
/// checked: source 2's metadata part has no source.
#[test]
fn an_earlier_index_differing_only_in_a_source_id_is_checked() {
    let mut f = content();
    assert_eq!(f.add_source_with_metadata("two", &[("x", "1")]), 2);
    f.move_metadata_to_part(2);
    let e = earlier_index_differing_in_one_respect(f, |c| {
        let s = c.sources.remove(&2).unwrap();
        c.next_source_id = 78;
        c.sources.insert(77, s);
    });
    assert!(
        e.contains("the Parts section names source 2, which the Sources section does not hold"),
        "{e}"
    );
}

/// An earlier `Index` that differs from the one checked before it only
/// in the seq of one inline segment, with as many inline segments, is
/// checked: the first states seq 9,999, which no part holds, and the
/// second seq 2, which the `Segments` part holds live.
#[test]
fn an_earlier_index_differing_only_in_an_inline_segment_seq_is_checked() {
    let mut f = content();
    f.move_segments_to_part(SRC);
    let mut seg = f.w.catalog.sources[&SRC].streams[&1].segments[&2].clone();
    seg.rows += 8;
    let refs = f.w.parts_section();
    let kept = f.w.catalog.clone();
    for seq in [9_999, 2] {
        f.w.catalog = kept.clone();
        let st = f.w.catalog.sources.get_mut(&SRC).unwrap();
        let segs = &mut st.streams.get_mut(&1).unwrap().segments;
        segs.insert(seq, seg.clone());
        f.w.parts_override = Some(refs.clone());
        f.index();
    }
    f.w.catalog = kept;
    f.wal_row(SRC, 1, 200, b"after");
    f.index();
    let e = corrupt(&f);
    assert!(
        e.contains("segment 2 of stream 1 of source 1 is stated twice"),
        "{e}"
    );
}

/// [`content`] with a source 2 that has streams 1 and 2, and source 1's
/// segments in a part; then an `Index` that states one segment `seq`
/// inline, in stream `first.1` of source `first.0`, which no part holds,
/// and opens; then an `Index` that states it in stream `second.1` of
/// source `second.0` instead, and a valid `Index`. Returns the open's
/// `Corrupt` message.
fn earlier_index_differing_only_in_an_inline_segment_stream(
    first: (u32, u32),
    second: (u32, u32),
    seq: u64,
) -> String {
    let mut f = content();
    assert_eq!(f.add_source_with_metadata("two", &[("x", "1")]), 2);
    assert_eq!(f.define_stream(2, "s"), 1);
    assert_eq!(f.define_stream(2, "t"), 2);
    f.move_segments_to_part(SRC);
    let mut seg = f.w.catalog.sources[&SRC].streams[&1].segments[&2].clone();
    seg.rows += 8;
    let refs = f.w.parts_section();
    let kept = f.w.catalog.clone();
    for (n, (src, st)) in [first, second].into_iter().enumerate() {
        f.w.catalog = kept.clone();
        let s = f.w.catalog.sources.get_mut(&src).unwrap();
        let segs = &mut s.streams.get_mut(&st).unwrap().segments;
        segs.insert(seq, seg.clone());
        f.w.parts_override = Some(refs.clone());
        f.index();
        if n == 0 {
            open(&f).unwrap();
        }
    }
    f.w.catalog = kept;
    f.wal_row(SRC, 1, 200, b"after");
    f.index();
    corrupt(&f)
}

/// An earlier `Index` that differs from the one checked before it only
/// in the source of one inline segment, with as many inline segments, is
/// checked: the first states seq 2 in stream 1 of source 2, which no part
/// holds, and the second in stream 1 of source 1, whose `Segments` part
/// holds seq 2 live.
#[test]
fn an_earlier_index_differing_only_in_an_inline_segment_source_id_is_checked() {
    let e = earlier_index_differing_only_in_an_inline_segment_stream((2, 1), (SRC, 1), 2);
    assert!(
        e.contains("segment 2 of stream 1 of source 1 is stated twice"),
        "{e}"
    );
}

/// An earlier `Index` that differs from the one checked before it only
/// in the stream of one inline segment, with as many inline segments, is
/// checked: the first states seq 3 in stream 2 of source 1, which no part
/// holds, and the second in stream 1, whose seq 3 the `Segments` part
/// holds live.
#[test]
fn an_earlier_index_differing_only_in_an_inline_segment_stream_id_is_checked() {
    let e = earlier_index_differing_only_in_an_inline_segment_stream((SRC, 2), (SRC, 1), 3);
    assert!(
        e.contains("segment 3 of stream 1 of source 1 is stated twice"),
        "{e}"
    );
}

/// An earlier `Index` that differs from the valid one before it only in
/// the source its `Segments` part names, 2 here where it is 1 there, is
/// checked: source 2 has no stream, so the part's entries name streams
/// the `Streams` section does not define for it.
#[test]
fn an_earlier_index_differing_only_in_a_part_source_id_is_checked() {
    let mut f = content();
    assert_eq!(f.add_source_with_metadata("two", &[("x", "1")]), 2);
    f.move_segments_to_part(SRC);
    f.index();
    open(&f).unwrap();
    index_with(&mut f, |refs| refs[0].source_id = 2);
    f.wal_row(SRC, 1, 200, b"after");
    f.index();
    let e = corrupt(&f);
    assert!(
        e.contains("which the Streams section does not define"),
        "{e}"
    );
}

/// `f` over [`content`] with its segments in a part, segment 2 dropped
/// and stated again inline, so the part holds it dead; then a valid
/// `Index`, an `Index` whose `Parts` section is the valid one's after
/// `edit`, and a valid `Index` again. Returns the open's `Corrupt`
/// message.
fn earlier_index_with_parts_edited(edit: impl FnOnce(&mut Vec<PartRef>)) -> String {
    let mut f = content();
    f.move_segments_to_part(SRC);
    f.drop_segment(SRC, 1, 2);
    f.segment(SRC, 1, 2, 9, 20, 29, b"s2 again");
    f.index();
    open(&f).unwrap();
    index_with(&mut f, edit);
    f.wal_row(SRC, 1, 200, b"after");
    f.index();
    corrupt(&f)
}

/// An earlier `Index` whose `Segments` part differs from the valid one's
/// only in its `dead` bitmap, one byte with no bit set here, is checked:
/// segment 2 is then live in the part and inline.
#[test]
fn an_earlier_index_differing_only_in_the_dead_bits_is_checked() {
    let e = earlier_index_with_parts_edited(|refs| {
        assert!(matches!(
            &refs[0].edits,
            Edits::Segments { entries: 5, dead } if dead.len() == 1
        ));
        refs[0].edits = Edits::Segments {
            entries: 5,
            dead: vec![0],
        };
    });
    assert!(
        e.contains("segment 2 of stream 1 of source 1 is stated twice"),
        "{e}"
    );
}

/// An earlier `Index` whose `Segments` part differs from the valid one's
/// only in the body's CRC is checked: the body does not match it.
#[test]
fn an_earlier_index_differing_only_in_a_part_crc_is_checked() {
    let e = earlier_index_with_parts_edited(|refs| refs[0].body.crc ^= 1);
    assert!(e.contains("does not match its CRC"), "{e}");
}

/// An earlier `Index` that names two parts and differs from the valid one
/// before it only in the second part's CRC is checked: the key holds
/// every part of the list, not only the first.
#[test]
fn an_earlier_index_differing_only_in_its_second_parts_crc_is_checked() {
    let mut f = with_parts();
    open(&f).unwrap();
    index_with(&mut f, |refs| {
        assert_eq!(refs.len(), 2);
        refs[1].body.crc ^= 1;
    });
    f.wal_row(SRC, 1, 200, b"after");
    f.index();
    let e = corrupt(&f);
    assert!(e.contains("does not match its CRC"), "{e}");
}

/// An earlier `Index` whose `Segments` part differs from the valid one's
/// only in the body's address, 8 bytes on, is checked: the bytes there
/// do not match the CRC.
#[test]
fn an_earlier_index_differing_only_in_a_part_address_is_checked() {
    let e = earlier_index_with_parts_edited(|refs| refs[0].body.offset += 8);
    assert!(e.contains("does not match its CRC"), "{e}");
}

/// An earlier `Index` whose `Segments` part differs from the valid one's
/// only in the body's length, one byte less, is checked: the bytes do
/// not match the CRC.
#[test]
fn an_earlier_index_differing_only_in_a_part_length_is_checked() {
    let e = earlier_index_with_parts_edited(|refs| refs[0].body.len -= 1);
    assert!(e.contains("does not match its CRC"), "{e}");
}

/// `load` charges each body it reads its length, before it reads it, and
/// a body it takes from the cache nothing: a charge refused stops the
/// load with no read of that body.
#[test]
fn load_charges_each_body_it_reads_before_reading_it() {
    use super::parts::{load, PartCache, PartError};
    let f = with_parts();
    let i = newest_index(&f);
    let o = open(&f).unwrap();
    let space = &o.regions.as_ref().unwrap().space;
    let m = Mapped {
        inner: f.bytes(),
        space,
        check_headers: false,
    };
    let lens: Vec<u64> = i.parts.iter().map(|p| u64::from(p.body.len)).collect();
    let mut cache = PartCache::default();
    let mut charged = Vec::new();
    load(&m, &i.parts, &mut cache, |n| {
        charged.push(n);
        Ok::<(), ()>(())
    })
    .unwrap();
    assert_eq!(charged, lens);
    // Every body is in the cache now: nothing is charged.
    charged.clear();
    load(&m, &i.parts, &mut cache, |n| {
        charged.push(n);
        Ok::<(), ()>(())
    })
    .unwrap();
    assert!(charged.is_empty(), "{charged:?}");
    // A refused charge: the body is not read, so the cache stays empty.
    let mut cache = PartCache::default();
    match load(&m, &i.parts, &mut cache, |_| Err(())) {
        Err(PartError::Stopped(())) => {}
        other => panic!("not stopped: {other:?}"),
    }
    assert!(cache.is_empty());
}

/// §R2.6: a part is "a `Blobs` record of its own, with `count` 1". A part
/// that is one blob of a `Blobs` record of two, in a cold region, checks
/// by its CRC and opens; `verify` at `Depth::Full` reports it.
#[test]
fn verify_finds_a_part_that_shares_its_blobs_record() {
    use crate::archive::Depth;
    let mut f = content();
    let map = std::collections::BTreeMap::from([("shared".to_string(), "record".to_string())]);
    let space = f.w.space();
    let bytes = Body::Metadata(map.clone()).encode(crate::archive::v6::index::Addrs(Some(&space)));
    let p = f.cold_region(&[&bytes, b"another blob"]);
    let start = f.region_start(p) as usize;
    let end = start + f.region_bytes() as usize;
    let at = start
        + f.bytes()[start..end]
            .windows(bytes.len())
            .position(|w| w == &bytes[..])
            .expect("the blob is in the region");
    let space = f.w.space();
    // The cold region's `seq` is the newest issued.
    let seq = space.high_seq();
    assert_eq!(space.region(seq).map(|(q, _)| q), Some(p));
    let body = crate::archive::v6::codec::Ref {
        offset: space.to_addr(seq, at as u64).unwrap(),
        len: bytes.len() as u32,
        crc: crc32c::crc32c(&bytes),
    };
    f.w.name_part(SRC, body, Body::Metadata(map.clone()));
    index_with(&mut f, |refs| {
        refs[0].edits = Edits::Metadata { removed: vec![] }
    });
    assert_eq!(
        open(&f).unwrap().catalog.sources[&SRC].metadata["shared"],
        "record"
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.dendro");
    std::fs::write(&path, f.bytes()).unwrap();
    let db = Archive::open(&path).unwrap();
    let problems = |depth| -> Vec<String> {
        db.verify(depth)
            .unwrap()
            .problems
            .iter()
            .map(|p| format!("{p:?}"))
            .collect()
    };
    assert!(
        problems(Depth::Quick).is_empty(),
        "{:?}",
        problems(Depth::Quick)
    );
    let full = problems(Depth::Full);
    assert_eq!(full.len(), 1, "{full:?}");
    assert!(
        full[0].contains("is not the one blob of a Blobs record of a cold region"),
        "{full:?}"
    );
}

/// `verify` at `Depth::Full` checks every distinct part `ref` an `Index`
/// names, not one per address: two `Parts` entries at one log address
/// with different lengths are two parts. Here one body of 113 bytes is
/// the one blob of its `Blobs` record and decodes as a metadata map; its
/// first 73 bytes decode as a `Segments` body of one entry, named with
/// its `dead` bit set, and are not a `Blobs` record's one blob.
#[test]
fn verify_checks_each_part_named_at_one_address() {
    use crate::archive::v6::codec::{Put, Ref};
    use crate::archive::Depth;
    let mut b = Vec::new();
    // The Segments body: entries 1, stream_id 1. The map: 1 entry, a key
    // of 1 byte.
    b.put_u32(1);
    b.put_u32(1);
    // The entry's seq; the map's key "k" and the value's length, 100.
    b.push(b'k');
    b.put_u32(100);
    b.extend([b'a'; 3]);
    // rows, first_ts, last_ts, dropped_leading, the data ref's seq and
    // offset; then its len and crc, and no caller index.
    b.extend([b'a'; 48]);
    b.put_u32(1);
    b.put_u32(7);
    b.push(0);
    assert_eq!(b.len(), 73);
    b.extend([b'z'; 40]);
    let mut f = content();
    let whole = f.w.write_part_bytes(&b);
    let prefix = Ref {
        offset: whole.offset,
        len: 73,
        crc: crc32c::crc32c(&b[..73]),
    };
    let map = std::collections::BTreeMap::from([(
        "k".to_string(),
        String::from_utf8(b[13..].to_vec()).unwrap(),
    )]);
    f.w.name_part(SRC, prefix, Body::Segments(vec![]));
    f.w.name_part(SRC, whole, Body::Metadata(map.clone()));
    index_with(&mut f, |refs| {
        refs[0].edits = Edits::Segments {
            entries: 1,
            dead: vec![1],
        };
        refs[1].edits = Edits::Metadata { removed: vec![] };
    });
    let o = open(&f).unwrap();
    assert_eq!(o.catalog.sources[&SRC].metadata["k"], map["k"]);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.dendro");
    std::fs::write(&path, f.bytes()).unwrap();
    let db = Archive::open(&path).unwrap();
    let problems = |depth| -> Vec<String> {
        db.verify(depth)
            .unwrap()
            .problems
            .iter()
            .map(|p| format!("{p:?}"))
            .collect()
    };
    assert!(
        problems(Depth::Quick).is_empty(),
        "{:?}",
        problems(Depth::Quick)
    );
    let full = problems(Depth::Full);
    assert_eq!(full.len(), 1, "{full:?}");
    assert!(
        full[0].contains("is not the one blob of a Blobs record of a cold region"),
        "{full:?}"
    );
}
