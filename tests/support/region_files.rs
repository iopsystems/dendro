//! Running a test binary again on region files (FORMAT-v6-regions): the
//! binary itself, as a child process, with `DENDRO_TEST_LAYOUT` set, under
//! which `ArchiveMut::create` and `ArchiveMut::open` (and the `Writer` and
//! `Subscriber` built on them) write the regions layout.

use std::process::Command;

/// Run the tests of this binary in a child with `DENDRO_TEST_LAYOUT` at
/// `layout`, passing on `--include-ignored` and `--ignored`, and fail with
/// the child's output unless every test it ran passed and it ran one.
fn run(layout: &str, args: Vec<String>) {
    let mut args = args;
    args.extend(
        std::env::args()
            .skip(1)
            .filter(|a| a == "--include-ignored" || a == "--ignored"),
    );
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
    assert!(
        out.status.success() && summary.contains(" 0 failed") && !summary.contains(" 0 passed"),
        "on region files ({layout}): {summary}\n{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    println!("on region files ({layout}): {summary}");
}

/// Bit 0 of the header meta's `reserved` field, file bytes 50 and 51:
/// "regions" (FORMAT-v6-regions §R2.1, §R11).
fn is_region_file(path: &std::path::Path) -> bool {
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
    let mut skip = Vec::new();
    for name in large {
        skip.push("--skip".into());
        skip.push(name.to_string());
    }
    run("regions", skip);
    if !large.is_empty() {
        let mut only: Vec<String> = large.iter().map(|n| n.to_string()).collect();
        only.push(this.to_string());
        only.push("--exact".into());
        run("regions:128", only);
    }
}
