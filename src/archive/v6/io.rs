//! Positioned reads over a file or a byte slice, so open (§4.2) runs the
//! same code on disk and over an in-memory image (§12.4).

use std::fs::File;
use std::io;

/// The longest read [`ReadAt::read_vec_at`] allocates for without checking
/// the source's length first. A shorter one, other than an empty read of a
/// file (which `read_exact_at` checks), costs no `fstat`.
pub(crate) const CHECKED_READ: u64 = 1 << 20;

/// A source of bytes read by offset.
pub(crate) trait ReadAt {
    /// The source's length now. A live file grows between calls.
    fn len_now(&self) -> io::Result<u64>;
    /// Fill `buf` from `offset`, or fail with `UnexpectedEof` when the
    /// source is shorter.
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()>;

    /// `len` bytes from `offset`, read as [`read_exact_at`](Self::read_exact_at)
    /// reads them. A read longer than [`CHECKED_READ`] first checks that it
    /// ends inside the source, so that a length read from a damaged file
    /// cannot size an allocation larger than the source.
    fn read_vec_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        if len as u64 > CHECKED_READ {
            let source = self.len_now()?;
            if offset
                .checked_add(len as u64)
                .is_none_or(|end| end > source)
            {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        let mut buf = vec![0u8; len];
        self.read_exact_at(&mut buf, offset)?;
        Ok(buf)
    }
    /// The first offset at or after `offset` that may hold data: past a
    /// punched hole where the source can say (`SEEK_DATA` on a file),
    /// `offset` itself otherwise.
    fn data_from(&self, offset: u64) -> io::Result<u64> {
        Ok(offset)
    }
    /// The block a writer punches whole (§10.3): the filesystem's
    /// `f_frsize` for a file, 4096 otherwise.
    fn block_size(&self) -> u64 {
        4096
    }
    /// The region address space this source reads in
    /// (FORMAT-v6-regions §R3): offsets are log addresses, not file
    /// offsets. `None` for a source read by file offset.
    fn space(&self) -> Option<&std::sync::Arc<super::region::Space>> {
        None
    }
    /// The seed of `meta_crc` for a record at `offset` (FORMAT-v6-regions
    /// §R2.3): the CRC32C of its region's `seq` and `nonce`. `None` for an
    /// unseeded record.
    fn crc_seed(&self, offset: u64) -> Option<u32> {
        let _ = offset;
        None
    }
}

impl ReadAt for [u8] {
    fn len_now(&self) -> io::Result<u64> {
        Ok(self.len() as u64)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        let start = usize::try_from(offset).map_err(|_| io::ErrorKind::UnexpectedEof)?;
        let end = start
            .checked_add(buf.len())
            .filter(|&e| e <= self.len())
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(&self[start..end]);
        Ok(())
    }
}

impl ReadAt for Vec<u8> {
    fn len_now(&self) -> io::Result<u64> {
        self.as_slice().len_now()
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.as_slice().read_exact_at(buf, offset)
    }
}

impl ReadAt for File {
    fn len_now(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn data_from(&self, offset: u64) -> io::Result<u64> {
        super::sys::data_from_os(self, offset)
    }

    fn block_size(&self) -> u64 {
        super::sys::block_size_os(self)
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        // std returns `Ok` for an empty read at any offset. The trait's
        // contract, which the slice's read keeps, fails one that starts
        // past the end.
        if buf.is_empty() {
            return if offset <= self.len_now()? {
                Ok(())
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        file_read_exact_at(self, buf, offset)
    }
}

#[cfg(unix)]
fn file_read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(windows)]
fn file_read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// wasm32 and other targets without positioned reads. `&File` implements
// `Read` and `Seek`, so this needs no `&mut`; nothing on these targets
// shares the descriptor between threads.
#[cfg(not(any(unix, windows)))]
fn file_read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = file;
    f.seek(SeekFrom::Start(offset))?;
    f.read_exact(buf)
}

/// A file through the `sys` layer, which may be a simulated one.
#[cfg(any(test, feature = "test-support"))]
impl ReadAt for super::sys::Handle {
    fn len_now(&self) -> io::Result<u64> {
        super::sys::len(self)
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        #[cfg(test)]
        test_io::on_read(offset, buf.len() as u64)?;
        match self {
            super::sys::Handle::Os(f) => f.read_exact_at(buf, offset),
            super::sys::Handle::Sim(s) => s.read_exact_at(buf, offset),
        }
    }
    fn data_from(&self, offset: u64) -> io::Result<u64> {
        super::sys::data_from(self, offset)
    }
    fn block_size(&self) -> u64 {
        super::sys::block_size(self)
    }
}

/// A source read only up to `end`: `len_now` is at most `end`, and a read
/// that reaches past `end` fails with `UnexpectedEof`. `verify` opens the
/// file through this so the catalog it builds describes the bytes of the
/// handle's view, not records a writer appended after it.
pub(crate) struct Capped<'a> {
    pub(crate) inner: &'a dyn ReadAt,
    pub(crate) end: u64,
}

impl ReadAt for Capped<'_> {
    fn len_now(&self) -> io::Result<u64> {
        Ok(self.inner.len_now()?.min(self.end))
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        offset
            .checked_add(buf.len() as u64)
            .filter(|&e| e <= self.end)
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        self.inner.read_exact_at(buf, offset)
    }
    fn data_from(&self, offset: u64) -> io::Result<u64> {
        Ok(self.inner.data_from(offset)?.min(self.end))
    }
    fn block_size(&self) -> u64 {
        self.inner.block_size()
    }
    fn space(&self) -> Option<&std::sync::Arc<super::region::Space>> {
        self.inner.space()
    }
    fn crc_seed(&self, offset: u64) -> Option<u32> {
        self.inner.crc_seed(offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slice_read_past_its_end_is_unexpected_eof() {
        let bytes = [1u8, 2, 3];
        let mut buf = [0u8; 2];
        let err = bytes[..].read_exact_at(&mut buf, 2).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        bytes[..].read_exact_at(&mut buf, 1).unwrap();
        assert_eq!(buf, [2, 3]);
    }

    // An empty read past the end fails on a file as it does on a slice, so
    // a zero-length blob the catalog places past the end of the log reads
    // the same through `Archive::open` and `Archive::open_bytes`.
    #[test]
    fn an_empty_read_past_the_end_is_unexpected_eof_on_a_file_and_a_slice() {
        let bytes = vec![1u8, 2, 3];
        let mut file = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut file, &bytes).unwrap();
        for r in [&bytes as &dyn ReadAt, &file] {
            r.read_exact_at(&mut [], 3).unwrap();
            let err = r.read_exact_at(&mut [], 4).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        }
    }
}

/// Test hooks on the file calls of this thread: the bytes read and written
/// through [`ReadAt`] and `sys::write_at`, file ranges whose reads or writes
/// fail with `EIO` for as long as they are set, and an offset past which
/// every write fails with `ENOSPC`, as on a volume whose blocks before it
/// are allocated and whose others are not.
///
/// The hooks see only a file through the `sys` layer (`sys::Handle`, real
/// or simulated). A writer or reader on in-memory media (`serialize`,
/// `open_bytes`) bypasses them: nothing it reads or writes is counted, and
/// no range or offset set here fails it.
#[cfg(test)]
pub(crate) mod test_io {
    use std::cell::{Cell, RefCell};
    thread_local! {
        pub(crate) static READ: Cell<u64> = const { Cell::new(0) };
        pub(crate) static WROTE: Cell<u64> = const { Cell::new(0) };
        pub(crate) static BAD_READS: RefCell<Vec<(u64, u64)>> = const { RefCell::new(Vec::new()) };
        pub(crate) static BAD_WRITES: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
        /// While not 0: the first write of exactly this many bytes passes,
        /// and every later one fails with `EIO` (a test sets it to a sync
        /// marker's length to fail every marker after the first).
        pub(crate) static FAIL_LEN_AFTER_ONE: Cell<u64> = const { Cell::new(0) };
        static PASSED_ONE: Cell<bool> = const { Cell::new(false) };
        pub(crate) static NOSPC_FROM: Cell<u64> = const { Cell::new(u64::MAX) };
    }

    /// Every hook off.
    #[cfg(feature = "write")]
    pub(crate) fn clear() {
        BAD_READS.with(|b| b.borrow_mut().clear());
        BAD_WRITES.with(|b| b.set((0, 0)));
        NOSPC_FROM.with(|n| n.set(u64::MAX));
        FAIL_LEN_AFTER_ONE.with(|n| n.set(0));
        PASSED_ONE.with(|n| n.set(false));
    }

    pub(crate) fn on_read(at: u64, len: u64) -> std::io::Result<()> {
        READ.with(|r| r.set(r.get() + len));
        if BAD_READS.with(|b| b.borrow().iter().any(|&(lo, hi)| at < hi && at + len > lo)) {
            return Err(std::io::Error::from_raw_os_error(5));
        }
        Ok(())
    }

    pub(crate) fn on_write(at: u64, len: u64) -> std::io::Result<()> {
        if at + len > NOSPC_FROM.with(Cell::get) {
            return Err(std::io::Error::from_raw_os_error(28));
        }
        if len != 0
            && len == FAIL_LEN_AFTER_ONE.with(Cell::get)
            && PASSED_ONE.with(|p| p.replace(true))
        {
            return Err(std::io::Error::from_raw_os_error(5));
        }
        let (lo, hi) = BAD_WRITES.with(Cell::get);
        if at < hi && at + len > lo {
            return Err(std::io::Error::from_raw_os_error(5));
        }
        WROTE.with(|r| r.set(r.get() + len));
        Ok(())
    }
}
