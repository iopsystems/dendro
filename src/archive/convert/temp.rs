//! Files a conversion writes its copy to (FORMAT-v6.md §14.3).

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use crate::archive::v6::writer::random_bytes;
use crate::error::{Error, Result};

/// `<path>.<tag>-<16 hex>`, a name beside `path` that does not exist yet.
pub(super) fn sibling(path: &Path, tag: &str) -> Result<PathBuf> {
    let suffix: [u8; 8] = random_bytes()?;
    let mut p = path.as_os_str().to_os_string();
    p.push(format!(".{tag}-"));
    for b in suffix {
        p.push(format!("{b:02x}"));
    }
    Ok(PathBuf::from(p))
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
    let name = sibling(&dir.join("dendro"), "convert")?;
    let name = dir.join(
        name.file_name()
            .expect("a file name")
            .to_string_lossy()
            .trim_start_matches("dendro."),
    );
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
