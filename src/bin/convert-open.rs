//! `convert-open <path> [--pause-after-sniff <gate>] [--regions]`:
//! `ArchiveMut::open` of `path` in its own process, for FORMAT-v6.md §15
//! conversion case (j); with `--regions`, `ArchiveMut::open_with_layout`
//! with `Layout::regions()`.
//! Prints one line: `CONVERTED` when this process converted a v4 or v5
//! file in place, `OPENED` when it opened a v6 file, `INUSE` when it was
//! refused with `Error::InUse`, or `ERR <message>`.
//!
//! With `--pause-after-sniff <gate>`, it stops after its first sniff,
//! creates `<gate>.reached`, and waits until `<gate>` exists.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use dendro::archive::test_hooks::{self, Point};
use dendro::archive::{ArchiveMut, Layout};
use dendro::Error;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = PathBuf::from(
        args.first()
            .expect("usage: convert-open <path> [--pause-after-sniff <gate>] [--regions]"),
    );
    if let Some(i) = args.iter().position(|a| a == "--pause-after-sniff") {
        let gate = PathBuf::from(&args[i + 1]);
        test_hooks::set(Point::AfterSniff, &path, move |_: &Path| {
            let mut reached = gate.as_os_str().to_os_string();
            reached.push(".reached");
            std::fs::write(&reached, b"").expect("write the reached marker");
            let start = std::time::Instant::now();
            while !gate.exists() {
                assert!(start.elapsed().as_secs() < 60, "the gate never opened");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        });
    }
    let converted = Arc::new(AtomicBool::new(false));
    let c = converted.clone();
    test_hooks::set(Point::AfterStep5, &path, move |_: &Path| {
        c.store(true, Ordering::SeqCst);
    });
    let layout = if args.iter().any(|a| a == "--regions") {
        Layout::regions()
    } else {
        Layout::Linear
    };
    match ArchiveMut::open_with_layout(&path, layout) {
        Ok(db) => {
            drop(db);
            if converted.load(Ordering::SeqCst) {
                println!("CONVERTED");
            } else {
                println!("OPENED");
            }
        }
        Err(Error::InUse { .. }) => println!("INUSE"),
        Err(e) => println!("ERR {e}"),
    }
}
