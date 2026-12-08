//! Points in a conversion where a test can pause it (FORMAT-v6.md §15,
//! conversion cases (j), (l) and (o)), and per-file counts of conversions
//! (case (m)). Without `test-support` every call here does nothing.

use std::path::Path;

/// Where a conversion can be paused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Point {
    /// `ArchiveMut::open` of a v4 or v5 file, after its first sniff and
    /// before the in-place conversion's step 1.
    AfterSniff,
    /// `Archive::open` or `ArchiveMut::open` of a file its sniff found to be
    /// v6, before it opens the file.
    #[cfg_attr(not(feature = "test-support"), allow(dead_code))]
    AfterV6Sniff,
    /// An in-place conversion after step 4: SQLite's exclusive lock is
    /// held and nothing is copied yet.
    AfterStep4,
    /// An in-place conversion after step 5: the copy is written and
    /// compared, and the source is not yet stamped.
    AfterStep5,
    /// An `Archive::open` conversion, `rewrite::copy_forward`'s copy, or an
    /// in-place conversion's step 5, after it copied its first segment.
    AfterFirstSegment,
    /// A dendro open of the file (`sniff`, a conversion-cache check, an
    /// in-place conversion's step 1) with no reader of it in the process,
    /// after it opened its descriptor and before it closes it
    /// (FORMAT-v6.md §14.3, "In the same process").
    #[cfg_attr(not(feature = "test-support"), allow(dead_code))]
    TransientDescriptor,
}

#[cfg(feature = "test-support")]
mod imp {
    use super::Point;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, OnceLock};

    type Hook = Arc<dyn Fn(&Path) + Send + Sync>;

    fn hooks() -> &'static Mutex<Vec<(Point, PathBuf, Hook)>> {
        static H: OnceLock<Mutex<Vec<(Point, PathBuf, Hook)>>> = OnceLock::new();
        H.get_or_init(Default::default)
    }

    fn counts() -> &'static Mutex<HashMap<PathBuf, u64>> {
        static C: OnceLock<Mutex<HashMap<PathBuf, u64>>> = OnceLock::new();
        C.get_or_init(Default::default)
    }

    /// The path hooks and counts are keyed on: canonical when it resolves.
    pub(super) fn key(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    pub(super) fn reach(point: Point, path: &Path) {
        let k = key(path);
        let found: Vec<Hook> = hooks()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|(p, at, _)| *p == point && *at == k)
            .map(|(_, _, h)| h.clone())
            .collect();
        for h in found {
            h(path);
        }
    }

    pub(super) fn set(point: Point, path: &Path, hook: Hook) {
        hooks()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((point, key(path), hook));
    }

    pub(super) fn clear(path: &Path) {
        let k = key(path);
        hooks()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|(_, at, _)| *at != k);
    }

    pub(super) fn converted(path: &Path) {
        *counts()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(key(path))
            .or_default() += 1;
    }

    pub(super) fn sqlite_opened(path: &Path) {
        *opens()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(key(path))
            .or_default() += 1;
    }

    pub(super) fn sqlite_opens(path: &Path) -> u64 {
        opens()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key(path))
            .copied()
            .unwrap_or(0)
    }

    fn opens() -> &'static Mutex<HashMap<PathBuf, u64>> {
        static C: OnceLock<Mutex<HashMap<PathBuf, u64>>> = OnceLock::new();
        C.get_or_init(Default::default)
    }

    pub(super) fn conversions(path: &Path) -> u64 {
        counts()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key(path))
            .copied()
            .unwrap_or(0)
    }
}

/// Run the hooks set for `point` on `path`.
pub(crate) fn reach(point: Point, path: &Path) {
    #[cfg(feature = "test-support")]
    imp::reach(point, path);
    #[cfg(not(feature = "test-support"))]
    let _ = (point, path);
}

/// Count one conversion of `path` by `Archive::open`.
pub(crate) fn converted(path: &Path) {
    #[cfg(feature = "test-support")]
    imp::converted(path);
    #[cfg(not(feature = "test-support"))]
    let _ = path;
}

/// Count one SQLite open of `path` by an in-place conversion (step 4).
pub(crate) fn sqlite_opened(path: &Path) {
    #[cfg(feature = "test-support")]
    imp::sqlite_opened(path);
    #[cfg(not(feature = "test-support"))]
    let _ = path;
}

/// Test-only controls of the conversion (FORMAT-v6.md §15). Hooks and
/// counts are keyed by the file's canonical path, so tests that run in
/// parallel on different files do not see each other's.
#[cfg(feature = "test-support")]
pub mod test_hooks {
    pub use super::Point;
    use std::path::Path;

    /// Run `hook` each time a conversion of `path` reaches `point`, on the
    /// converting thread, which waits for it to return.
    pub fn set(point: Point, path: &Path, hook: impl Fn(&Path) + Send + Sync + 'static) {
        super::imp::set(point, path, std::sync::Arc::new(hook));
    }

    /// Remove every hook on `path`.
    pub fn clear(path: &Path) {
        super::imp::clear(path);
    }

    /// How many times an in-place conversion has opened `path` with SQLite
    /// (FORMAT-v6.md §14.3 step 4) in this process.
    pub fn sqlite_opens(path: &Path) -> u64 {
        super::imp::sqlite_opens(path)
    }

    /// How many times `Archive::open` (or `open_converting_in`) has copied
    /// `path` forward in this process, cache hits not counted.
    pub fn conversions(path: &Path) -> u64 {
        super::imp::conversions(path)
    }
}
