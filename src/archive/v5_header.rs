//! The header of a v4 or v5 archive, a SQLite file: what [`sniff_bytes`]
//! reads from its first 100 bytes. Kept out of the `read-v5` feature so
//! that a build without SQLite still recognises such a file and refuses it
//! by name.

use super::types::Sniff;

/// `PRAGMA application_id`, stamped into the SQLite file header of a v4 or
/// v5 archive at creation: the ASCII bytes `dend`, four because the field is
/// a 32-bit integer and the crate's name does not fit. It is what makes such
/// an archive recognizable as one and not merely as a SQLite database.
/// [`sniff_bytes`](crate::archive::sniff_bytes) reads it from the first 100
/// bytes without opening the file. A v6 archive has its own magic
/// (FORMAT-v6.md §2.3) and does not carry it.
pub const APPLICATION_ID: u32 = 0x6465_6e64;

/// The offset added to `user_version` by an in-place conversion's stamp
/// (FORMAT-v6.md §14.3 step 6): a v5 file stamped 1005 is refused by every
/// build that writes v4 or v5, and read by a v6 build as v5.
pub(crate) const CONVERTED_STAMP: i64 = 1000;

/// Classify a file by its SQLite header alone: bytes `0..16` are the magic,
/// the big-endian u32 at offset 68 is `application_id`, the one at offset 60
/// is `user_version`. Needs at least the 100-byte header; fewer bytes is not
/// an archive. A `user_version` of 1004 or 1005, which an in-place
/// conversion stamps before it replaces the file (FORMAT-v6.md §14.3), is
/// reported as 4 or 5.
pub fn sniff_bytes(bytes: &[u8]) -> Sniff {
    const MAGIC: &[u8; 16] = b"SQLite format 3\0";
    const HEADER_LEN: usize = 100;
    const USER_VERSION_OFFSET: usize = 60;
    const APPLICATION_ID_OFFSET: usize = 68;
    if bytes.len() < HEADER_LEN || &bytes[..MAGIC.len()] != MAGIC {
        return Sniff::NotAnArchive;
    }
    let be = |at: usize| {
        let mut b = [0u8; 4];
        b.copy_from_slice(&bytes[at..at + 4]);
        u32::from_be_bytes(b)
    };
    match be(APPLICATION_ID_OFFSET) {
        APPLICATION_ID => Sniff::Stamped {
            version: unstamped(i64::from(be(USER_VERSION_OFFSET))),
        },
        _ => Sniff::NotAnArchive,
    }
}

/// A `user_version` with an in-place conversion's stamp removed: 1004 and
/// 1005 are 4 and 5; any other value is itself.
pub(crate) fn unstamped(user_version: i64) -> i64 {
    match user_version {
        v @ 1004..=1005 => v - CONVERTED_STAMP,
        v => v,
    }
}
