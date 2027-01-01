//! Running a test binary again on region files (FORMAT-v6-regions): the
//! binary itself, as a child process, with `DENDRO_TEST_LAYOUT` set, under
//! which `ArchiveMut::create` and `ArchiveMut::open` (and the `Writer` and
//! `Subscriber` built on them) write the regions layout.

use std::process::Command;

/// `--include-ignored` and `--ignored`, as this process was given them.
fn ignored_flags() -> Vec<String> {
    std::env::args()
        .skip(1)
        .filter(|a| a == "--include-ignored" || a == "--ignored")
        .collect()
}

/// The tests of this binary that a run with [`ignored_flags`] and no
/// filter lists.
fn listed() -> Vec<String> {
    let out = Command::new(std::env::current_exe().unwrap())
        .arg("--list")
        .args(ignored_flags())
        .output()
        .unwrap();
    assert!(out.status.success(), "--list failed");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_suffix(": test"))
        .map(str::to_string)
        .collect()
}

/// The count after `word` in a test summary line, e.g. `3` in `3 passed`.
fn count(summary: &str, word: &str) -> usize {
    summary
        .split(';')
        .find_map(|p| p.trim().strip_suffix(word))
        .and_then(|p| p.trim().rsplit(' ').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("no count of {word} in {summary:?}"))
}

/// Run the tests of this binary in a child with `DENDRO_TEST_LAYOUT` at
/// `layout`, passing on `--include-ignored` and `--ignored`, and fail with
/// the child's output unless every test it ran passed, and the tests it
/// passed or ignored are the `expected` of this binary's listing.
fn run(layout: &str, args: Vec<String>, expected: usize) {
    let mut args = args;
    args.extend(ignored_flags());
    let out = Command::new(std::env::current_exe().unwrap())
        .env("DENDRO_TEST_LAYOUT", layout)
        .args(&args)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let summary = stdout
        .lines()
        .find(|l| l.starts_with("test result:"))
        .unwrap_or("no summary")
        .to_string();
    let ok = out.status.success()
        && summary.starts_with("test result:")
        && count(&summary, "failed") == 0
        && count(&summary, "passed") + count(&summary, "ignored") == expected;
    assert!(
        ok,
        "on region files ({layout}), {expected} tests expected: {summary}\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    println!("on region files ({layout}): {summary}");
}

/// Bit 0 of the header meta's `reserved` field, file bytes 50 and 51:
/// "regions" (FORMAT-v6-regions §R2.1, §R11).
pub fn is_region_file(path: &std::path::Path) -> bool {
    let b = std::fs::read(path).unwrap();
    u16::from_le_bytes([b[50], b[51]]) & 1 == 1
}

/// Run every test of this binary again on region files of the default
/// size, 8 MiB, except the tests `large`, which write a commit larger than
/// such a region holds; those run on regions of 128 MiB. In those
/// children, `this` checks that `ArchiveMut::create` writes a region file.
pub fn rerun_on_region_files(this: &str, large: &[&str]) {
    if std::env::var_os("DENDRO_TEST_LAYOUT").is_some() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("probe.dendro");
        drop(dendro::archive::ArchiveMut::create(&path).unwrap());
        assert!(is_region_file(&path), "the child writes region files");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("probe.dendro");
    drop(dendro::archive::ArchiveMut::create(&path).unwrap());
    assert!(!is_region_file(&path), "this process writes linear files");
    let all = listed();
    assert!(all.iter().any(|n| n == this), "{this} is listed");
    let mut skip = Vec::new();
    for name in large {
        skip.push("--skip".into());
        skip.push(name.to_string());
    }
    // `--skip` leaves out every test whose name contains the pattern.
    let rest = all
        .iter()
        .filter(|n| !large.iter().any(|l| n.contains(l)))
        .count();
    assert!(rest > 1, "more than {this} runs on region files");
    run("regions", skip, rest);
    if !large.is_empty() {
        let mut only: Vec<String> = large.iter().map(|n| n.to_string()).collect();
        only.push(this.to_string());
        only.push("--exact".into());
        let n = all
            .iter()
            .filter(|n| *n == this || large.contains(&n.as_str()))
            .count();
        assert_eq!(n, large.len() + 1, "every large test is listed");
        run("regions:128", only, n);
    }
}
