//! The region primitives and the open of a region file
//! (FORMAT-v6-regions), on files the test writer builds.

use super::testing::RegionFixture;
use super::*;
use crate::archive::Archive;
use crate::error::Error;

const S: u64 = MIN_REGION_BYTES;

fn rows(db: &Archive) -> Vec<(i64, Vec<u8>)> {
    db.live_wal(1, "s")
        .unwrap()
        .into_iter()
        .map(|r| (r.ts, r.row))
        .collect()
}

fn with_rows(n: i64) -> RegionFixture {
    let mut f = RegionFixture::create(S);
    let s = f.add_source("src");
    assert_eq!(s, 1);
    let st = f.define_stream(s, "s");
    assert_eq!(st, 1);
    for ts in 1..=n {
        f.wal_row(s, st, ts, &ts.to_le_bytes());
    }
    f
}

#[test]
fn a_new_region_file_opens_empty() {
    let f = RegionFixture::create(S);
    let db = Archive::open_bytes(f.bytes().to_vec()).unwrap();
    assert!(db.read_sources().unwrap().is_empty());
}

#[test]
fn rows_in_one_region_read_back() {
    let f = with_rows(3);
    let db = Archive::open_bytes(f.bytes().to_vec()).unwrap();
    assert_eq!(
        rows(&db),
        (1..=3).map(|t: i64| (t, t.to_le_bytes().to_vec())).collect::<Vec<_>>()
    );
}

#[test]
fn rows_across_region_changes_read_back() {
    let mut f = with_rows(2);
    f.change_region();
    f.wal_row(1, 1, 3, b"three");
    f.change_region();
    f.wal_row(1, 1, 4, b"four");
    let db = Archive::open_bytes(f.bytes().to_vec()).unwrap();
    let got: Vec<i64> = rows(&db).into_iter().map(|r| r.0).collect();
    assert_eq!(got, vec![1, 2, 3, 4]);
    assert_eq!(rows(&db)[2].1, b"three");
}

#[test]
fn a_header_round_trips() {
    let h = RegionHeader {
        seq: 7,
        nonce: 99,
        position: 3,
        file_uuid: [1; 16],
        role: Role::Head,
        prev: Some(Prev {
            seq: 6,
            end: 12345,
            abandoned: true,
            first_number: 40,
        }),
    };
    assert_eq!(RegionHeader::decode_meta(&h.encode_meta()).unwrap(), h);
    let cold = RegionHeader {
        role: Role::Cold,
        prev: None,
        ..h
    };
    assert_eq!(RegionHeader::decode_meta(&cold.encode_meta()).unwrap(), cold);
}

#[test]
fn a_file_with_no_head_region_is_corrupt() {
    let mut f = RegionFixture::create(S);
    let start = f.region_start(0) as usize;
    f.bytes_mut()[start + 10] ^= 1;
    let e = Archive::open_bytes(f.bytes().to_vec()).unwrap_err();
    assert!(matches!(e, Error::Corrupt { .. }), "{e:?}");
}
