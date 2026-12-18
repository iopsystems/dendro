//! The primitives of FORMAT-v6.md §2.1: WIRE.md §3's little-endian integers,
//! `str`, `bytes`, plus `fileid`, `map`, `opt<T>`, `blob` and `ref`.
//!
//! [`Put`] appends to a `Vec<u8>`; [`Get`] reads from a slice and reports a
//! short or malformed input as [`Malformed`], which the caller turns into the
//! error its context needs (a torn record is not the same failure as a valid
//! record whose meta does not parse).

use std::collections::BTreeMap;

/// A decode failure: the bytes do not hold what the layout says. The string
/// names the field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Malformed(pub(crate) String);

pub(crate) type DecodeResult<T> = std::result::Result<T, Malformed>;

fn malformed<T>(what: impl Into<String>) -> DecodeResult<T> {
    Err(Malformed(what.into()))
}

/// The largest blob a record may name (FORMAT-v6.md §2.1).
pub(crate) const MAX_BLOB: u64 = 1_000_000_000;

/// 16 raw bytes from the OS random source: a file's `file_uuid`,
/// `rebased_from` and `lineage_uuid`.
pub(crate) type FileId = [u8; 16];

/// A byte range of the enclosing record's body, from the body's first byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Blob {
    pub(crate) offset: u64,
    pub(crate) len: u32,
    pub(crate) crc: u32,
}

/// A byte range addressed from the start of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Ref {
    pub(crate) offset: u64,
    pub(crate) len: u32,
    pub(crate) crc: u32,
}

impl Blob {
    /// The same range addressed from the start of the file, for a body that
    /// starts at `body_start`.
    pub(crate) fn at(self, body_start: u64) -> Ref {
        Ref {
            offset: body_start + self.offset,
            len: self.len,
            crc: self.crc,
        }
    }
}

/// Appends §2.1 primitives.
pub(crate) trait Put {
    fn put_u8(&mut self, v: u8);
    fn put_u16(&mut self, v: u16);
    fn put_u32(&mut self, v: u32);
    fn put_u64(&mut self, v: u64);
    fn put_i64(&mut self, v: i64);
    fn put_bytes(&mut self, v: &[u8]);
    fn put_str(&mut self, v: &str);
    fn put_fileid(&mut self, v: &FileId);
    fn put_map(&mut self, v: &BTreeMap<String, String>);
    fn put_blob(&mut self, v: Blob);
    fn put_ref(&mut self, v: Ref);
    fn put_bool(&mut self, v: bool);
}

/// Narrow a length to the format's `u32`. Every length that reaches here is
/// bounded well below 4 GiB by [`MAX_BLOB`] or by the meta size, so an
/// overflow is a caller bug, not a runtime condition.
pub(crate) fn len32(n: usize) -> u32 {
    u32::try_from(n).expect("a v6 length fits in u32")
}

impl Put for Vec<u8> {
    fn put_u8(&mut self, v: u8) {
        self.push(v);
    }
    fn put_u16(&mut self, v: u16) {
        self.extend_from_slice(&v.to_le_bytes());
    }
    fn put_u32(&mut self, v: u32) {
        self.extend_from_slice(&v.to_le_bytes());
    }
    fn put_u64(&mut self, v: u64) {
        self.extend_from_slice(&v.to_le_bytes());
    }
    fn put_i64(&mut self, v: i64) {
        self.extend_from_slice(&v.to_le_bytes());
    }
    fn put_bytes(&mut self, v: &[u8]) {
        self.put_u32(len32(v.len()));
        self.extend_from_slice(v);
    }
    fn put_str(&mut self, v: &str) {
        self.put_bytes(v.as_bytes());
    }
    fn put_fileid(&mut self, v: &FileId) {
        self.extend_from_slice(v);
    }
    fn put_map(&mut self, v: &BTreeMap<String, String>) {
        self.put_u32(len32(v.len()));
        for (k, val) in v {
            self.put_str(k);
            self.put_str(val);
        }
    }
    fn put_blob(&mut self, v: Blob) {
        self.put_u64(v.offset);
        self.put_u32(v.len);
        self.put_u32(v.crc);
    }
    fn put_ref(&mut self, v: Ref) {
        self.put_u64(v.offset);
        self.put_u32(v.len);
        self.put_u32(v.crc);
    }
    fn put_bool(&mut self, v: bool) {
        self.put_u8(u8::from(v));
    }
}

/// Write `opt<T>`: 0, or 1 followed by what `put` writes.
pub(crate) fn put_opt<T>(out: &mut Vec<u8>, v: Option<T>, put: impl FnOnce(&mut Vec<u8>, T)) {
    match v {
        None => out.put_u8(0),
        Some(v) => {
            out.put_u8(1);
            put(out, v);
        }
    }
}

/// Reads §2.1 primitives from a slice.
pub(crate) struct Get<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Get<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Get { bytes, pos: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    pub(crate) fn take(&mut self, n: usize, what: &str) -> DecodeResult<&'a [u8]> {
        if self.remaining() < n {
            return malformed(format!(
                "{what}: needs {n} bytes, {} left",
                self.remaining()
            ));
        }
        let s = &self.bytes[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn array<const N: usize>(&mut self, what: &str) -> DecodeResult<[u8; N]> {
        let s = self.take(N, what)?;
        Ok(s.try_into().expect("take returned N bytes"))
    }

    pub(crate) fn u8(&mut self, what: &str) -> DecodeResult<u8> {
        Ok(self.array::<1>(what)?[0])
    }
    pub(crate) fn u16(&mut self, what: &str) -> DecodeResult<u16> {
        Ok(u16::from_le_bytes(self.array(what)?))
    }
    pub(crate) fn u32(&mut self, what: &str) -> DecodeResult<u32> {
        Ok(u32::from_le_bytes(self.array(what)?))
    }
    pub(crate) fn u64(&mut self, what: &str) -> DecodeResult<u64> {
        Ok(u64::from_le_bytes(self.array(what)?))
    }
    pub(crate) fn i64(&mut self, what: &str) -> DecodeResult<i64> {
        Ok(i64::from_le_bytes(self.array(what)?))
    }
    pub(crate) fn bytes(&mut self, what: &str) -> DecodeResult<&'a [u8]> {
        let n = self.u32(what)? as usize;
        self.take(n, what)
    }
    pub(crate) fn string(&mut self, what: &str) -> DecodeResult<String> {
        let b = self.bytes(what)?;
        match std::str::from_utf8(b) {
            Ok(s) => Ok(s.to_string()),
            Err(_) => malformed(format!("{what}: not UTF-8")),
        }
    }
    pub(crate) fn fileid(&mut self, what: &str) -> DecodeResult<FileId> {
        self.array(what)
    }
    /// A `map`: keys must be strictly ascending by byte order, so one map
    /// has one encoding and a duplicate key cannot be written.
    pub(crate) fn map(&mut self, what: &str) -> DecodeResult<BTreeMap<String, String>> {
        let n = self.count(what, 8)?;
        let mut out = BTreeMap::new();
        let mut last: Option<String> = None;
        for _ in 0..n {
            let k = self.string(what)?;
            let v = self.string(what)?;
            if last.as_ref().is_some_and(|l| l.as_bytes() >= k.as_bytes()) {
                return malformed(format!("{what}: keys not strictly ascending"));
            }
            last = Some(k.clone());
            out.insert(k, v);
        }
        Ok(out)
    }
    pub(crate) fn blob(&mut self, what: &str) -> DecodeResult<Blob> {
        let offset = self.u64(what)?;
        let len = self.u32(what)?;
        let crc = self.u32(what)?;
        if u64::from(len) > MAX_BLOB {
            return malformed(format!("{what}: blob of {len} bytes exceeds the limit"));
        }
        Ok(Blob { offset, len, crc })
    }
    pub(crate) fn reference(&mut self, what: &str) -> DecodeResult<Ref> {
        let offset = self.u64(what)?;
        let len = self.u32(what)?;
        let crc = self.u32(what)?;
        if u64::from(len) > MAX_BLOB {
            return malformed(format!("{what}: ref of {len} bytes exceeds the limit"));
        }
        Ok(Ref { offset, len, crc })
    }
    /// The `len` and `crc` of a `ref` whose offset was read already, as a
    /// region file's `(seq, offset)` is (FORMAT-v6-regions §R3).
    pub(crate) fn reference_tail(&mut self, offset: u64, what: &str) -> DecodeResult<Ref> {
        let len = self.u32(what)?;
        let crc = self.u32(what)?;
        if u64::from(len) > MAX_BLOB {
            return malformed(format!("{what}: ref of {len} bytes exceeds the limit"));
        }
        Ok(Ref { offset, len, crc })
    }
    pub(crate) fn bool(&mut self, what: &str) -> DecodeResult<bool> {
        match self.u8(what)? {
            0 => Ok(false),
            1 => Ok(true),
            v => malformed(format!("{what}: {v} is not 0 or 1")),
        }
    }
    /// `opt<T>`'s presence byte.
    pub(crate) fn present(&mut self, what: &str) -> DecodeResult<bool> {
        self.bool(what)
    }
    pub(crate) fn opt<T>(
        &mut self,
        what: &str,
        get: impl FnOnce(&mut Self) -> DecodeResult<T>,
    ) -> DecodeResult<Option<T>> {
        if self.present(what)? {
            Ok(Some(get(self)?))
        } else {
            Ok(None)
        }
    }
    /// A `u32` element count, refused when the elements could not fit in
    /// what is left at `min_size` bytes each, so a corrupt count cannot ask
    /// for a huge allocation.
    pub(crate) fn count(&mut self, what: &str, min_size: usize) -> DecodeResult<usize> {
        let n = self.u32(what)? as usize;
        if n.saturating_mul(min_size) > self.remaining() {
            return malformed(format!("{what}: count {n} exceeds the bytes left"));
        }
        Ok(n)
    }
    /// The input must be used up.
    pub(crate) fn finish(&self, what: &str) -> DecodeResult<()> {
        if self.remaining() != 0 {
            return malformed(format!("{what}: {} trailing bytes", self.remaining()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_map_with_keys_out_of_order_is_malformed() {
        let mut out = Vec::new();
        out.put_u32(2);
        out.put_str("b");
        out.put_str("1");
        out.put_str("a");
        out.put_str("2");
        let err = Get::new(&out).map("labels").unwrap_err();
        assert!(err.0.contains("ascending"), "{err:?}");
    }

    #[test]
    fn a_count_larger_than_the_input_is_malformed_before_allocating() {
        let mut out = Vec::new();
        out.put_u32(u32::MAX);
        assert!(Get::new(&out).count("rows", 8).is_err());
    }
}
