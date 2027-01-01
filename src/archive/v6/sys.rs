//! The platform calls of FORMAT-v6.md §7 (syncs), §8.1 (the writer lock and
//! the identity check) and §9 (a rename that does not replace), each behind
//! the fault hook.

use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;

use super::fault::{injected, Allow, FaultPoint, Faults};

/// An open file the log layer reads and writes. In a build with neither
/// `test-support` nor `cfg(test)` (a release build, or any build a
/// dependent makes) it is `std::fs::File` and every call below is the
/// platform call. With either, a file may also be one on the simulated
/// filesystem of `super::sim::fs`, and each call that reaches the file or
/// a path dispatches to it: the fault hook above still runs first. So the
/// crate's own unit tests (`cargo test`, with or without `test-support`)
/// run through the enum.
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) type Handle = File;

/// An open file the log layer reads and writes: a platform file, or one on
/// the simulated filesystem of `super::sim::fs`.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub(crate) enum Handle {
    Os(File),
    Sim(super::sim::fs::SimFile),
}

#[cfg(any(test, feature = "test-support"))]
impl From<File> for Handle {
    fn from(f: File) -> Handle {
        Handle::Os(f)
    }
}

/// A platform file as a [`Handle`].
#[allow(clippy::useless_conversion)]
pub(crate) fn os(f: File) -> Handle {
    Handle::from(f)
}

/// The platform file of a handle that is one. A conversion (§14.3) runs
/// only on platform files.
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(feature = "read-v5"), allow(dead_code))]
pub(crate) fn os_ref(h: &Handle) -> &File {
    match h {
        Handle::Os(f) => f,
        Handle::Sim(_) => panic!("a simulated file where only a platform file can be"),
    }
}

/// The platform file of a handle that is one.
#[cfg(not(any(test, feature = "test-support")))]
#[cfg_attr(not(feature = "read-v5"), allow(dead_code))]
#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), allow(dead_code))]
pub(crate) fn os_ref(h: &Handle) -> &File {
    h
}

/// [`os_ref`], by value.
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(feature = "read-v5"), allow(dead_code))]
pub(crate) fn into_os(h: Handle) -> File {
    match h {
        Handle::Os(f) => f,
        Handle::Sim(_) => panic!("a simulated file where only a platform file can be"),
    }
}

/// [`os_ref`], by value.
#[cfg(not(any(test, feature = "test-support")))]
#[cfg_attr(not(feature = "read-v5"), allow(dead_code))]
#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), allow(dead_code))]
pub(crate) fn into_os(h: Handle) -> File {
    h
}

/// The platform file under `$h`, or, for a simulated one, return `$sim`
/// with the simulated file bound to `$s`. Without `test-support`, `$h`
/// itself.
macro_rules! os_file {
    ($h:expr, |$s:ident| $sim:expr) => {{
        #[cfg(any(test, feature = "test-support"))]
        #[allow(clippy::unused_unit)]
        let f: &File = match $h {
            Handle::Os(f) => f,
            Handle::Sim($s) => return $sim,
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let f: &File = $h;
        f
    }};
}

/// For a path on the simulated filesystem, return `$sim`.
macro_rules! sim_path {
    ($path:expr, $sim:expr) => {
        #[cfg(any(test, feature = "test-support"))]
        #[allow(clippy::unused_unit)]
        if super::sim::fs::is_sim($path) {
            return $sim;
        }
    };
}

/// How [`open`] opens a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenHow {
    /// Read-only.
    Read,
    /// Read and write, an existing file.
    ReadWrite,
    /// Read and write, a new file (`O_CREAT | O_EXCL`).
    CreateNew,
}

/// Open the file at `path`.
pub(crate) fn open(path: &Path, how: OpenHow) -> io::Result<Handle> {
    sim_path!(
        path,
        super::sim::fs::open(
            path,
            match how {
                OpenHow::Read => super::sim::fs::OpenHow::Read,
                OpenHow::ReadWrite => super::sim::fs::OpenHow::ReadWrite,
                OpenHow::CreateNew => super::sim::fs::OpenHow::CreateNew,
            }
        )
        .map(Handle::Sim)
    );
    let mut o = std::fs::OpenOptions::new();
    match how {
        OpenHow::Read => o.read(true),
        OpenHow::ReadWrite => o.read(true).write(true),
        OpenHow::CreateNew => o.read(true).write(true).create_new(true),
    };
    o.open(path).map(os)
}

/// Whether anything, a dangling symlink included, is at `path`.
pub(crate) fn exists(path: &Path) -> bool {
    sim_path!(path, super::sim::fs::exists(path));
    path.symlink_metadata().is_ok()
}

/// `path` with its symlinks resolved. A simulated path has none.
pub(crate) fn canonicalize(path: &Path) -> io::Result<std::path::PathBuf> {
    sim_path!(
        path,
        if super::sim::fs::exists(path) {
            Ok(path.to_path_buf())
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    );
    std::fs::canonicalize(path)
}

/// The file's length.
pub(crate) fn len(file: &Handle) -> io::Result<u64> {
    let f = os_file!(file, |s| s.len());
    Ok(f.metadata()?.len())
}

/// Set the file's length, as `ftruncate`.
pub(crate) fn set_len(file: &Handle, len: u64) -> io::Result<()> {
    let f = os_file!(file, |s| s.set_len(len));
    f.set_len(len)
}

/// A second descriptor on the same open file.
pub(crate) fn try_clone(file: &Handle) -> io::Result<Handle> {
    let f = os_file!(file, |s| Ok(Handle::Sim(s.clone())));
    f.try_clone().map(os)
}

/// Read up to `buf.len()` bytes at `offset`; how many were read.
#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), allow(dead_code))]
pub(crate) fn read_at(file: &Handle, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    let f = os_file!(file, |s| s.read_at(buf, offset));
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_at(f, buf, offset)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::FileExt::seek_read(f, buf, offset)
    }
    #[cfg(not(any(unix, windows)))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = f;
        f.seek(SeekFrom::Start(offset))?;
        f.read(buf)
    }
}

/// How strong a sync (§7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Durability {
    /// Per commit: survives a process kill and a kernel panic, and orders
    /// this record's write before the next one's. `fdatasync` on Linux,
    /// `F_BARRIERFSYNC` on macOS, `FlushFileBuffers` on Windows.
    Commit,
    /// At create, close, finalize and every `DURABLE_INTERVAL`: also out of
    /// the drive's cache. `F_FULLFSYNC` on macOS; the same call as `Commit`
    /// elsewhere.
    Full,
}

/// Write all of `buf` at `offset`.
pub(crate) fn write_at(file: &Handle, faults: &Faults, buf: &[u8], offset: u64) -> io::Result<()> {
    #[cfg(test)]
    super::io::test_io::on_write(offset, buf.len() as u64)?;
    let allow = faults.check(FaultPoint::Write)?;
    // The fault model of a full volume: a write that needs a new block (one
    // over a hole, or at or past the end of file) fails as on APFS.
    // `SEEK_HOLE` at or past the end of file finds no hole (ENXIO): the
    // length is checked first.
    if faults.volume_full() {
        let len = len(file)?;
        let hole = if offset >= len {
            Some(offset)
        } else {
            hole_from(file, offset)
        };
        if hole.is_some_and(|h| h < offset + buf.len() as u64) {
            return Err(injected(FaultPoint::Write));
        }
    }
    match allow {
        Allow::All => write_all_at(file, buf, offset),
        Allow::Short(n) => {
            write_all_at(file, &buf[..n.min(buf.len())], offset)?;
            Err(injected(FaultPoint::Write))
        }
    }
}

fn write_all_at(file: &Handle, buf: &[u8], offset: u64) -> io::Result<()> {
    let f = os_file!(file, |s| s.write_all_at(buf, offset));
    write_all_at_os(f, buf, offset)
}

#[cfg(unix)]
fn write_all_at_os(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
}

#[cfg(windows)]
fn write_all_at_os(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_write(buf, offset) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                buf = &buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn write_all_at_os(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let mut f = file;
    f.seek(SeekFrom::Start(offset))?;
    f.write_all(buf)
}

/// Sync `file` (§7).
pub(crate) fn sync(file: &Handle, faults: &Faults, how: Durability) -> io::Result<()> {
    faults.check(FaultPoint::Sync)?;
    faults.synced(how);
    let f = os_file!(file, |s| s.sync(how));
    sync_file(f, how)
}

#[cfg(target_vendor = "apple")]
fn sync_file(file: &File, how: Durability) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fcntl = |cmd| {
        // SAFETY: `fcntl` with `F_BARRIERFSYNC` or `F_FULLFSYNC` takes no
        // argument and reads no memory; the descriptor is open for the life
        // of `file`.
        if unsafe { libc::fcntl(file.as_raw_fd(), cmd) } == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    };
    let refused =
        |e: &io::Error| matches!(e.raw_os_error(), Some(libc::ENOTSUP) | Some(libc::EINVAL));
    // §7: a filesystem that refuses `F_FULLFSYNC` gets `fsync`. SQLite's
    // `full_fsync` (`os_unix.c`) falls back on any failure; this falls back
    // only on these two codes, so an I/O error is still reported.
    let full =
        || fcntl(libc::F_FULLFSYNC).or_else(|e| if refused(&e) { file.sync_all() } else { Err(e) });
    match how {
        // A filesystem without barrier support refuses `F_BARRIERFSYNC`;
        // `F_FULLFSYNC` is stronger and keeps the ordering §2.4 needs.
        Durability::Commit => {
            fcntl(libc::F_BARRIERFSYNC).or_else(|e| if refused(&e) { full() } else { Err(e) })
        }
        Durability::Full => full(),
    }
}

// Linux: `fdatasync` for both. Windows: `FlushFileBuffers` for both. Other
// targets: the platform's data sync, the closest std offers.
#[cfg(not(target_vendor = "apple"))]
fn sync_file(file: &File, _how: Durability) -> io::Result<()> {
    file.sync_data()
}

/// Sync the directory holding `path`, so a rename in it is durable.
///
/// A filesystem that refuses to sync a directory with `EINVAL`, `ENOTSUP`
/// or `EOPNOTSUPP` (some network and FUSE filesystems) is not synced, as
/// SQLite ignores the result of its own directory sync (FORMAT-v6.md §7).
/// Failing would fail every create, conversion, snapshot and rebase on
/// that filesystem after its rename, every writer open, and every append
/// after a rebase (§10.6).
pub(crate) fn sync_dir(path: &Path, faults: &Faults) -> io::Result<()> {
    faults.check(FaultPoint::SyncDir)?;
    faults.synced_dir(path);
    let synced = match faults.dir_sync_errno() {
        Some(code) => Err(io::Error::from_raw_os_error(code)),
        None => sync_dir_of(path),
    };
    match synced {
        Err(e) if refuses_dir_sync(&e) => Ok(()),
        other => other,
    }
}

#[cfg(unix)]
fn refuses_dir_sync(e: &io::Error) -> bool {
    e.raw_os_error()
        .is_some_and(|c| c == libc::EINVAL || c == libc::ENOTSUP || c == libc::EOPNOTSUPP)
}

#[cfg(not(unix))]
fn refuses_dir_sync(_e: &io::Error) -> bool {
    false
}

#[cfg(unix)]
fn sync_dir_of(path: &Path) -> io::Result<()> {
    sim_path!(path, super::sim::fs::sync_dir(path));
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    match File::open(dir) {
        Ok(d) => sync_file(&d, Durability::Full),
        // A directory this process may not read cannot be opened to sync
        // it (FORMAT-v6.md §7). Failing would leave a writer that renamed
        // into it unable to append at all (§10.6), so it is not synced.
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(()),
        Err(e) => Err(e),
    }
}

// Windows opens a directory only with backup semantics, which std does not
// expose, and NTFS journals the rename's metadata itself.
#[cfg(not(unix))]
fn sync_dir_of(_path: &Path) -> io::Result<()> {
    sim_path!(_path, super::sim::fs::sync_dir(_path));
    Ok(())
}

/// Truncate `file` to `len`.
pub(crate) fn truncate(file: &Handle, faults: &Faults, len: u64) -> io::Result<()> {
    faults.check(FaultPoint::Truncate)?;
    set_len(file, len)
}

/// Remove a temporary file. Refused after a crash fault.
pub(crate) fn remove(path: &Path, faults: &Faults) -> io::Result<()> {
    faults.check(FaultPoint::Remove)?;
    sim_path!(path, super::sim::fs::remove(path));
    std::fs::remove_file(path)
}

/// Rename `from` to `to` without replacing an existing `to` (§9). An
/// existing `to` is `AlreadyExists`.
pub(crate) fn rename_noreplace(from: &Path, to: &Path, faults: &Faults) -> io::Result<()> {
    faults.check(FaultPoint::Rename)?;
    sim_path!(from, super::sim::fs::rename(from, to, false));
    match rename_excl(from, to) {
        Err(e) if unsupported(&e) => link_then_unlink(from, to),
        other => other,
    }
}

fn unsupported(e: &io::Error) -> bool {
    #[cfg(unix)]
    if let Some(code) = e.raw_os_error() {
        return code == libc::EINVAL || code == libc::ENOSYS || code == libc::ENOTSUP;
    }
    e.kind() == io::ErrorKind::Unsupported
}

/// The fallback where the filesystem has no exclusive rename: `link` refuses
/// an existing name.
fn link_then_unlink(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::hard_link(from, to)?;
    std::fs::remove_file(from)
}

#[cfg(unix)]
fn cpath(p: &Path) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path holds a NUL byte"))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn rename_excl(from: &Path, to: &Path) -> io::Result<()> {
    let (f, t) = (cpath(from)?, cpath(to)?);
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            f.as_ptr(),
            libc::AT_FDCWD,
            t.as_ptr(),
            libc::RENAME_NOREPLACE as _,
        )
    };
    if rc == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_vendor = "apple")]
fn rename_excl(from: &Path, to: &Path) -> io::Result<()> {
    let (f, t) = (cpath(from)?, cpath(to)?);
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    let rc = unsafe { libc::renamex_np(f.as_ptr(), t.as_ptr(), libc::RENAME_EXCL) };
    if rc == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

// Windows' `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` is not in std,
// whose `rename` replaces; the link fallback refuses an existing name the
// same way. Other targets have no exclusive rename either.
#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn rename_excl(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Take the writer lock on `file` without waiting (§8.1). `Ok(false)` when
/// another descriptor holds it.
///
/// On unix std's `try_lock` is `flock(LOCK_EX | LOCK_NB)`, which belongs to
/// the open file description, so closing another descriptor on the archive
/// releases nothing. On Windows std locks the whole file, where §8.1 asks
/// for the one byte at `0x7fff_ffff_ffff_fffe` so readers are not blocked:
/// §8.1's Windows byte lock is not implemented, and no CI runs Windows.
pub(crate) fn try_lock(file: &Handle) -> io::Result<bool> {
    let file = os_file!(file, |s| s.try_lock());
    try_lock_os(file)
}

pub(crate) fn try_lock_os(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Whether `file` is the file now at `path` (§8.1): device and inode on
/// unix. Elsewhere this reports `true`; the check needs a file index std
/// does not expose on stable.
pub(crate) fn is_file_at(file: &Handle, path: &Path) -> io::Result<bool> {
    let file = os_file!(file, |s| match super::sim::fs::lookup(path) {
        Some((_, name)) => s.is_named(&name),
        None => Ok(false),
    });
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let held = file.metadata()?;
        let named = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        Ok(held.dev() == named.dev() && held.ino() == named.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path);
        Ok(true)
    }
}

/// §10.6: refuse to rename a rebase over `path` unless `path` names `held`,
/// the file the rebasing writer holds locked, and that file has no other
/// hard link. Otherwise the rename would replace another file, or leave
/// another name on the replaced one.
pub(crate) fn check_rebase_target(held: &Handle, path: &Path) -> crate::error::Result<()> {
    let refuse = |why: String| crate::error::Error::Message(format!("{}: {why}", path.display()));
    if !is_file_at(held, path).map_err(|e| refuse(e.to_string()))? {
        return Err(refuse(
            "no longer names the file this handle writes; not rebased".into(),
        ));
    }
    #[cfg(unix)]
    {
        let links = nlink(held).map_err(|e| refuse(e.to_string()))?;
        if links > 1 {
            return Err(refuse(format!(
                "has {links} hard links; a rebase would leave the other names on the \
                 replaced file"
            )));
        }
    }
    Ok(())
}

/// Give the file at `path`'s mode bits, and its owner where permitted, to
/// `file` (§10.6). Nothing for a simulated file.
pub(crate) fn copy_owner(file: &Handle, path: &Path) {
    let f = os_file!(file, |_s| ());
    if let Ok(meta) = std::fs::metadata(path) {
        let _ = f.set_permissions(meta.permissions());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // Permitted only to root or to an owner already in the
            // group; a refusal keeps this process's owner.
            let _ = std::os::unix::fs::fchown(f, Some(meta.uid()), Some(meta.gid()));
        }
    }
}

/// The number of names the file has.
#[cfg(unix)]
fn nlink(file: &Handle) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let f = os_file!(file, |s| s.nlink());
    Ok(f.metadata()?.nlink())
}

/// The outcome of a space call (§10.1, §10.3) that the filesystem may not
/// support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpaceCall {
    Done,
    /// The filesystem or platform does not implement the call
    /// (`EOPNOTSUPP` and its kin). The writer counts it and stops asking.
    Refused,
    /// The call failed for another reason (`ENOSPC`, an I/O error); the
    /// writer counts it and asks again next time.
    Failed,
}

#[cfg(unix)]
fn space_result(rc: libc::c_int) -> SpaceCall {
    if rc != -1 {
        return SpaceCall::Done;
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(libc::EOPNOTSUPP) | Some(libc::ENOSYS) | Some(libc::EINVAL) => SpaceCall::Refused,
        #[allow(unreachable_patterns)]
        Some(libc::ENOTSUP) => SpaceCall::Refused,
        _ => SpaceCall::Failed,
    }
}

/// The filesystem's allocation block, from `fstatvfs`'s `f_frsize`; 4096
/// where it cannot be read. A punch covers only whole blocks (§10.3).
pub(crate) fn block_size(file: &Handle) -> u64 {
    let file = os_file!(file, |_s| super::sim::fs::BS);
    block_size_os(file)
}

/// [`block_size`] of a platform file.
pub(crate) fn block_size_os(file: &File) -> u64 {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: `statvfs` is plain data; `fstatvfs` fills it from an open
        // descriptor that outlives the call.
        let mut sv: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::fstatvfs(file.as_raw_fd(), &mut sv) };
        let frsize = sv.f_frsize as u64;
        if rc == 0
            && frsize.is_power_of_two()
            && (super::log::PUNCH_BLOCK_MIN..=super::log::PUNCH_BLOCK_MAX).contains(&frsize)
        {
            return frsize;
        }
    }
    let _ = file;
    4096
}

/// Write zeros over `[from, to)`, which moves the file's length to `to`
/// when `to` is past it (FORMAT-v6.md §10.1: the writer keeps the file
/// longer than its log, so a commit overwrites blocks already written and
/// its sync commits no change of size). Not a counted fault point: it is
/// the preallocation's successor, and a failure costs only the cheap
/// commits; a crash fault stops it.
pub(crate) fn write_zeros(file: &Handle, faults: &Faults, from: u64, to: u64) -> io::Result<()> {
    faults.check(FaultPoint::Allocate)?;
    let mut at = from;
    while at < to {
        let n = usize::try_from((to - at).min(ZEROS.len() as u64)).expect("at most 1 MiB");
        write_zeros_at(file, n, at)?;
        at += n as u64;
    }
    Ok(())
}

/// Write `n` zeros, at most 1 MiB, at `offset`.
fn write_zeros_at(file: &Handle, n: usize, offset: u64) -> io::Result<()> {
    let f = os_file!(file, |s| s.write_zeros_at(n as u64, offset));
    write_all_at_os(f, &ZEROS[..n], offset)
}

/// Overwrite the allocated bytes from `from` to `to` with zeros, stepping
/// over holes, which read as zeros already, and over blocks that read as
/// zeros. Writes over allocated bytes need no new block, so on a full
/// volume they succeed where a write of new zeros or a change of length
/// fails (FORMAT-v6.md §10.1). Each file block in the range is compared on
/// its own and written only when it holds a byte that is not zero, because
/// on a full APFS volume a sync after a write into a block before a hole
/// failed with `ENOSPC`. Where the platform cannot find holes, every byte
/// is read.
pub(crate) fn zero_allocated(file: &Handle, faults: &Faults, from: u64, to: u64) -> io::Result<()> {
    let block = block_size(file);
    let mut at = from;
    while at < to {
        let d = data_from(file, at)?;
        if d >= to {
            break;
        }
        let h = hole_from(file, d).filter(|&h| h > d).unwrap_or(to).min(to);
        let mut buf =
            vec![0u8; usize::try_from((h - d).min(ZEROS.len() as u64)).expect("at most 1 MiB")];
        let mut w = d;
        while w < h {
            let n = usize::try_from((h - w).min(ZEROS.len() as u64)).expect("at most 1 MiB");
            let piece = &mut buf[..n];
            let read = read_exact(file, piece, w);
            // The block boundaries inside the piece; a block whose bytes
            // did not read (`read` false) is written.
            let mut b = w;
            while b < w + n as u64 {
                let e = ((b / block + 1) * block).min(w + n as u64);
                let (i, j) = ((b - w) as usize, (e - w) as usize);
                if !read || piece[i..j].iter().any(|&x| x != 0) {
                    write_at(file, faults, &ZEROS[..j - i], b)?;
                }
                b = e;
            }
            w += n as u64;
        }
        at = h;
    }
    Ok(())
}

static ZEROS: [u8; 1 << 20] = [0; 1 << 20];

/// Read `buf.len()` bytes at `offset`; whether they all read.
fn read_exact(file: &Handle, buf: &mut [u8], offset: u64) -> bool {
    let file = os_file!(file, |s| s.read_exact_at(buf, offset).is_ok());
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_exact_at(file, buf, offset).is_ok()
    }
    #[cfg(windows)]
    {
        let mut at = 0;
        while at < buf.len() {
            match std::os::windows::fs::FileExt::seek_read(file, &mut buf[at..], offset + at as u64)
            {
                Ok(0) | Err(_) => return false,
                Ok(n) => at += n,
            }
        }
        true
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, buf, offset);
        false
    }
}

/// Grow the file's length to `len` with `ftruncate`, which on Linux and
/// macOS leaves a hole and allocates no data block, so it can succeed where
/// [`write_zeros`] fails for want of space; on a full APFS volume it fails
/// too until a punch frees space (FORMAT-v6.md §10.1). The hole reads as
/// zeros. Not a counted fault point; a crash fault stops it.
pub(crate) fn grow_to(file: &Handle, faults: &Faults, len: u64) -> io::Result<()> {
    faults.check(FaultPoint::Resize)?;
    set_len(file, len)
}

/// Allocate `len` bytes at `offset` without changing the file's length
/// (§10.1): `fallocate(FALLOC_FL_KEEP_SIZE)` on Linux, `F_PREALLOCATE` from
/// the physical end of file on macOS. Elsewhere it is refused. Not a
/// counted fault point; a crash fault stops it.
pub(crate) fn preallocate(file: &Handle, faults: &Faults, offset: u64, len: u64) -> SpaceCall {
    if faults.check(FaultPoint::Allocate).is_err() {
        return SpaceCall::Failed;
    }
    if faults.refuses_preallocation() {
        return SpaceCall::Refused;
    }
    let file = os_file!(file, |s| match s.preallocate(offset, len) {
        super::sim::fs::Space::Done => SpaceCall::Done,
        super::sim::fs::Space::Failed => SpaceCall::Failed,
    });
    preallocate_impl(file, offset, len)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn preallocate_impl(file: &File, offset: u64, len: u64) -> SpaceCall {
    use std::os::fd::AsRawFd;
    let (Ok(off), Ok(n)) = (libc::off_t::try_from(offset), libc::off_t::try_from(len)) else {
        return SpaceCall::Failed;
    };
    // SAFETY: plain integer arguments on an open descriptor.
    space_result(unsafe { libc::fallocate(file.as_raw_fd(), libc::FALLOC_FL_KEEP_SIZE, off, n) })
}

#[cfg(target_vendor = "apple")]
fn preallocate_impl(file: &File, _offset: u64, len: u64) -> SpaceCall {
    use std::os::fd::AsRawFd;
    let Ok(n) = libc::off_t::try_from(len) else {
        return SpaceCall::Failed;
    };
    let mut store = libc::fstore_t {
        fst_flags: libc::F_ALLOCATEALL,
        fst_posmode: libc::F_PEOFPOSMODE,
        fst_offset: 0,
        fst_length: n,
        fst_bytesalloc: 0,
    };
    // SAFETY: `store` is a valid `fstore_t` that outlives the call.
    space_result(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &mut store) })
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn preallocate_impl(_file: &File, _offset: u64, _len: u64) -> SpaceCall {
    SpaceCall::Refused
}

/// Free the blocks of `[offset, offset + len)`, which must be whole blocks
/// inside the file, without changing its length (§10.3): the range then
/// reads as zeros. `fallocate(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)` on
/// Linux, `F_PUNCHHOLE` on macOS; refused elsewhere. Not a counted fault
/// point; a crash fault stops it.
pub(crate) fn punch(file: &Handle, faults: &Faults, offset: u64, len: u64) -> SpaceCall {
    if faults.check(FaultPoint::Punch).is_err() {
        return SpaceCall::Failed;
    }
    if faults.refuses_punches() {
        return SpaceCall::Refused;
    }
    // The fault model of a full volume ends only when the punch frees a
    // block: when the range held data.
    let frees = faults.volume_full() && data_from(file, offset).is_ok_and(|d| d < offset + len);
    let r = punch_dispatch(file, offset, len);
    if frees && r == SpaceCall::Done {
        faults.freed_block();
    }
    r
}

fn punch_dispatch(file: &Handle, offset: u64, len: u64) -> SpaceCall {
    let file = os_file!(file, |s| match s.punch(offset, len) {
        super::sim::fs::Space::Done => SpaceCall::Done,
        super::sim::fs::Space::Failed => SpaceCall::Failed,
    });
    punch_impl(file, offset, len)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn punch_impl(file: &File, offset: u64, len: u64) -> SpaceCall {
    use std::os::fd::AsRawFd;
    let (Ok(off), Ok(n)) = (libc::off_t::try_from(offset), libc::off_t::try_from(len)) else {
        return SpaceCall::Failed;
    };
    // SAFETY: plain integer arguments on an open descriptor.
    space_result(unsafe {
        libc::fallocate(
            file.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            off,
            n,
        )
    })
}

#[cfg(target_vendor = "apple")]
fn punch_impl(file: &File, offset: u64, len: u64) -> SpaceCall {
    use std::os::fd::AsRawFd;
    let (Ok(off), Ok(n)) = (libc::off_t::try_from(offset), libc::off_t::try_from(len)) else {
        return SpaceCall::Failed;
    };
    let mut hole = libc::fpunchhole_t {
        fp_flags: 0,
        reserved: 0,
        fp_offset: off,
        fp_length: n,
    };
    // SAFETY: `hole` is a valid `fpunchhole_t` that outlives the call.
    space_result(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &mut hole) })
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn punch_impl(_file: &File, _offset: u64, _len: u64) -> SpaceCall {
    SpaceCall::Refused
}

/// Release the blocks allocated past `len`, the end of the file (§10.1).
/// The file is grown by one byte and cut back to `len`: a shrinking
/// `ftruncate` frees every block past the new end, preallocated ones
/// included. A punch past the end of file does not: APFS ignores it
/// (measured: `F_PUNCHHOLE` returns 0 and `st_blocks` is unchanged), and
/// ext4 returns 0 without freeing anything for an offset at or past the
/// file size. A crash between the two calls leaves one zero byte after the
/// last record, a torn tail that readers ignore and the next writer
/// removes (§2.4). Not a counted fault point; a crash fault stops it.
pub(crate) fn release_past(file: &Handle, faults: &Faults, len: u64) -> SpaceCall {
    if faults.check(FaultPoint::Allocate).is_err() {
        return SpaceCall::Failed;
    }
    match set_len(file, len + 1).and_then(|()| set_len(file, len)) {
        Ok(()) => SpaceCall::Done,
        Err(_) => SpaceCall::Failed,
    }
}

/// The first offset at or after `offset` that holds data, by
/// `lseek(SEEK_DATA)`; `offset` itself where the platform or filesystem
/// cannot say, and the file's length when only a hole follows. A walk over
/// a punched file uses it to step over holes without reading them.
pub(crate) fn data_from(file: &Handle, offset: u64) -> io::Result<u64> {
    let file = os_file!(file, |s| s.data_from(offset));
    data_from_os(file, offset)
}

/// [`data_from`] on a platform file.
pub(crate) fn data_from_os(file: &File, offset: u64) -> io::Result<u64> {
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        use std::os::fd::AsRawFd;
        let Ok(off) = libc::off_t::try_from(offset) else {
            return Ok(offset);
        };
        // SAFETY: plain integer arguments on an open descriptor. `lseek`
        // moves the descriptor's offset, which nothing here uses: every
        // read and write is positioned.
        let rc = unsafe { libc::lseek(file.as_raw_fd(), off, libc::SEEK_DATA) };
        if rc >= 0 {
            return Ok(rc as u64);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ENXIO) {
            return file.metadata().map(|m| m.len().max(offset));
        }
        Ok(offset)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    {
        let _ = file;
        Ok(offset)
    }
}

/// The first offset at or after `offset` in a hole, by `lseek(SEEK_HOLE)`,
/// where the end of file counts as one; `None` where the platform or
/// filesystem cannot say.
pub(crate) fn hole_from(file: &Handle, offset: u64) -> Option<u64> {
    let file = os_file!(file, |s| s.hole_from(offset));
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        use std::os::fd::AsRawFd;
        let off = libc::off_t::try_from(offset).ok()?;
        // SAFETY: as in `data_from`.
        let rc = unsafe { libc::lseek(file.as_raw_fd(), off, libc::SEEK_HOLE) };
        u64::try_from(rc).ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    {
        let _ = (file, offset);
        None
    }
}

/// The bytes allocated to `file` (`st_blocks` × 512), or `None` where the
/// platform does not say.
pub(crate) fn allocated_bytes(file: &Handle) -> io::Result<Option<u64>> {
    let file = os_file!(file, |s| s.allocated_bytes().map(Some));
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(Some(file.metadata()?.blocks() * 512))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(None)
    }
}

/// Rename `from` over `to`, replacing it (§10.6 step 3).
pub(crate) fn rename_replace(from: &Path, to: &Path, faults: &Faults) -> io::Result<()> {
    faults.check(FaultPoint::Rename)?;
    sim_path!(from, super::sim::fs::rename(from, to, true));
    std::fs::rename(from, to)
}

/// Remove the `-wal`, `-shm`, `-journal` and `-lock` an in-place conversion
/// of a v4 or v5 file can leave beside the v6 file at `path` (§8.1, §14.3),
/// beside its symlink-resolved path as SQLite names them. Only once
/// `flock(LOCK_EX | LOCK_NB)` on `-lock` succeeds, held while removing, or
/// at once when there is no `-lock`: a held `-lock` is an older writer's,
/// and everything is left, as it is when `-lock` is not a regular file.
/// Failures are ignored; the next writer's open tries again.
///
/// `file` is the writer's locked descriptor; on unix nothing is removed
/// unless the resolved path still names it (elsewhere [`is_file_at`]
/// reports a match), so a symlink retargeted since the
/// writer's identity check cannot point the removal at another file.
pub(crate) fn remove_v5_sidecars(path: &Path, file: &Handle) {
    sim_path!(path, ());
    let Ok(resolved) = std::fs::canonicalize(path) else {
        return;
    };
    if !is_file_at(file, &resolved).unwrap_or(false) {
        return;
    }
    let beside = |suffix: &str| {
        let mut p = resolved.as_os_str().to_os_string();
        p.push(suffix);
        std::path::PathBuf::from(p)
    };
    let lock = beside("-lock");
    // Read-write first: on Linux NFS an exclusive `flock` needs it. Without
    // following a symlink, and without blocking on a FIFO someone put
    // under the name; anything but a regular file leaves everything.
    let open = |write: bool| {
        let mut o = std::fs::OpenOptions::new();
        o.read(true).write(write);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        o.open(&lock)
    };
    let held = match open(true).or_else(|_| open(false)) {
        Ok(f) if f.metadata().is_ok_and(|m| m.is_file()) => match try_lock_os(&f) {
            Ok(true) => Some(f),
            _ => return,
        },
        Ok(_) => return,
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return,
    };
    for suffix in ["-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(beside(suffix));
    }
    if held.is_some() {
        let _ = std::fs::remove_file(&lock);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The fault model of a full volume (`Faults::set_volume_full`): a
    /// write that needs a new block fails, one over allocated bytes
    /// succeeds. A write at or past the end of file needs one.
    #[test]
    fn a_full_volume_fails_writes_that_need_a_block() {
        let dir = tempfile::tempdir().unwrap();
        let f = os(std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(dir.path().join("f"))
            .unwrap());
        let faults = Faults::none();
        write_at(&f, &faults, &[1; 8192], 0).unwrap();
        faults.set_volume_full(true);
        write_at(&f, &faults, &[2; 100], 4000).expect("over allocated bytes");
        assert!(
            write_at(&f, &faults, &[3; 8], 8192).is_err(),
            "at the end of file"
        );
        assert!(
            write_at(&f, &faults, &[3; 8], 9000).is_err(),
            "past the end of file"
        );
        assert!(
            write_at(&f, &faults, &[3; 8], 8188).is_err(),
            "across the end of file"
        );
        assert_eq!(len(&f).unwrap(), 8192);
    }

    /// `zero_allocated` writes only the blocks that hold a byte that is not
    /// zero (FORMAT-v6.md §10.1): none over allocated zeros, one per such
    /// block otherwise, each of one block, and the range then reads as
    /// zeros.
    #[test]
    fn zero_allocated_writes_only_the_blocks_that_are_not_zeros() {
        let dir = tempfile::tempdir().unwrap();
        let f = os(std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(dir.path().join("f"))
            .unwrap());
        let block = block_size(&f);
        let len = 16 * block;
        let faults = Faults::none();
        write_at(&f, &faults, &vec![0u8; len as usize], 0).unwrap();
        os_ref(&f).sync_all().unwrap();
        let writes = |faults: &Faults| {
            faults
                .calls()
                .iter()
                .filter(|&&p| p == FaultPoint::Write)
                .count()
        };
        // From part way into the first block, as after a log's end.
        let from = 100;
        let n0 = writes(&faults);
        zero_allocated(&f, &faults, from, len).unwrap();
        assert_eq!(writes(&faults), n0, "allocated zeros are not written");
        // One non-zero byte: that block alone.
        write_at(&f, &faults, &[9], 5 * block + 17).unwrap();
        let n0 = writes(&faults);
        zero_allocated(&f, &faults, from, len).unwrap();
        assert_eq!(writes(&faults), n0 + 1, "one block");
        // Two blocks apart, inside one piece read: two writes, so each
        // covers one block.
        write_at(&f, &faults, &[9], 3 * block).unwrap();
        write_at(&f, &faults, &[9], 10 * block - 1).unwrap();
        let n0 = writes(&faults);
        zero_allocated(&f, &faults, from, len).unwrap();
        assert_eq!(writes(&faults), n0 + 2, "two blocks");
        let mut bytes = vec![0u8; len as usize];
        std::os::unix::fs::FileExt::read_exact_at(os_ref(&f), &mut bytes, 0).unwrap();
        assert!(bytes.iter().all(|&b| b == 0));
        assert_eq!(super::len(&f).unwrap(), len);
    }

    /// A symlink retargeted after the writer's identity check, from the
    /// writer's file to another file with sidecars beside it: nothing
    /// beside the other file is removed. Removing the `is_file_at` check
    /// turns this red: the other file's sidecars are deleted.
    #[test]
    fn a_retargeted_symlink_removes_nothing_beside_its_new_target() {
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join("a.dendro");
        let other = dir.path().join("b.dendro");
        std::fs::write(&ours, b"the writer's file").unwrap();
        std::fs::write(&other, b"another file").unwrap();
        let link = dir.path().join("link.dendro");
        std::os::unix::fs::symlink(&ours, &link).unwrap();
        let locked = os(File::open(&link).unwrap());

        // Retargeted between the writer's check and the removal.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&other, &link).unwrap();
        let beside = |suffix: &str| {
            let mut p = other.as_os_str().to_os_string();
            p.push(suffix);
            std::path::PathBuf::from(p)
        };
        for s in ["-wal", "-shm", "-journal"] {
            std::fs::write(beside(s), b"live").unwrap();
        }

        remove_v5_sidecars(&link, &locked);
        for s in ["-wal", "-shm", "-journal"] {
            assert!(beside(s).exists(), "{s} beside the other file was removed");
        }
        // The same call through the writer's own path removes them.
        remove_v5_sidecars(&other, &os(File::open(&other).unwrap()));
        for s in ["-wal", "-shm", "-journal"] {
            assert!(
                !beside(s).exists(),
                "{s} was not removed (positive control)"
            );
        }
    }
}
