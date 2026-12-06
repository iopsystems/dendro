//! Files a conversion writes its copy to (FORMAT-v6.md §14.3).

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use crate::archive::v6::writer::random_bytes;
use crate::error::{Error, Result};

/// 16 random hex digits.
fn hex16() -> Result<String> {
    let suffix: [u8; 8] = random_bytes()?;
    Ok(suffix.iter().map(|b| format!("{b:02x}")).collect())
}

/// `<path>.<tag>-<16 hex>`, a name beside `path` that does not exist yet.
pub(super) fn sibling(path: &Path, tag: &str) -> Result<PathBuf> {
    let mut p = path.as_os_str().to_os_string();
    p.push(format!(".{tag}-{}", hex16()?));
    Ok(PathBuf::from(p))
}

/// `<dir>/dendro-convert-<16 hex>`, the name [`create`] uses where it
/// cannot create an unnamed file.
fn named(dir: &Path) -> Result<PathBuf> {
    Ok(dir.join(format!("dendro-convert-{}", hex16()?)))
}

fn failed(dir: &Path, e: std::io::Error) -> Error {
    Error::Io {
        what: dir.display().to_string(),
        doing: "create a temporary file for a conversion in".into(),
        source: e,
    }
}

/// A file in `dir` that no name reaches, for `Archive::open`'s copy, and a
/// name to use for it in errors. On Linux an `O_TMPFILE` file, or, where
/// the filesystem refuses that, a named file as elsewhere: created with
/// `O_CREAT | O_EXCL` as `dendro-convert-<16 hex>` and unlinked at once
/// (on Windows, opened with `FILE_FLAG_DELETE_ON_CLOSE`). The copy is gone
/// when the last descriptor on it closes or the process dies.
pub(super) fn create(dir: &Path) -> Result<(File, PathBuf)> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        match OpenOptions::new()
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_TMPFILE)
            .open(dir)
        {
            Ok(f) => return Ok((f, dir.join("<unnamed conversion copy>"))),
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::EOPNOTSUPP) | Some(libc::EISDIR) | Some(libc::EINVAL)
                ) => {}
            Err(e) => return Err(failed(dir, e)),
        }
    }
    let name = named(dir)?;
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        opts.custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
    }
    let file = opts.open(&name).map_err(|e| failed(dir, e))?;
    #[cfg(not(windows))]
    if let Err(e) = std::fs::remove_file(&name) {
        return Err(failed(dir, e));
    }
    Ok((file, name))
}

#[cfg(test)]
mod tests {
    /// The named fallback is `dendro-convert-<16 hex>` in the directory
    /// (FORMAT-v6.md §14.3), and [`create`](super::create) leaves no name
    /// in the directory.
    #[test]
    fn the_copy_is_named_dendro_convert_and_unlinked() {
        let dir = tempfile::tempdir().unwrap();
        let name = super::named(dir.path()).unwrap();
        assert_eq!(name.parent(), Some(dir.path()));
        let n = name.file_name().unwrap().to_str().unwrap();
        let hex = n.strip_prefix("dendro-convert-").expect(n);
        assert_eq!(hex.len(), 16, "{n}");
        assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()), "{n}");

        let (_file, made) = super::create(dir.path()).unwrap();
        #[cfg(not(target_os = "linux"))]
        assert!(made
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("dendro-convert-"));
        let _ = made;
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
