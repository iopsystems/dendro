#!/usr/bin/env python3
"""Apply one named mutation to the tree: mutate.py <name>. Each is an exact
text replacement that must match once. Revert with
`git checkout -- src/archive/v6/writer.rs src/archive/v6/log.rs`."""
import sys

M = {
    # 1. Punch while the length has not moved since an Index (§10.1).
    "no-punch-held": ("src/archive/v6/writer.rs",
        """    fn punch(&mut self, after_index: bool) {
        if self.punch_held {
            return;
        }
""",
        """    fn punch(&mut self, after_index: bool) {
"""),
    # 2. §4.2 step 6: a log that ends before the length read, in a file
    # whose length has since changed, does not restart.
    "no-step6-restart": ("src/archive/v6/log.rs",
        """            if now != len
                && !being_written(r, what, &opened, len, now)?
                && !written_after(&mut s, &opened, &last)?
            {
                return Err(Attempt::Changed { len: now });
            }""",
        """            let _ = (now, being_written::<R>, written_after::<R>);"""),
    # 3. `written_after` takes a record of any number.
    "written-after-any-number": ("src/archive/v6/log.rs",
        """        if f.head.number != last.number + 1 {
            return Ok(false);
        }
        match decode(&f) {""",
        """        match decode(&f) {"""),
    # 4. The writer's open does not sync a last record a killed writer left
    # unsynced (§2.4).
    "no-open-sync": ("src/archive/v6/writer.rs",
        """                w.media
                    .sync(&w.faults, Durability::Commit)
                    .map_err(io(path, "sync"))?;
            }
            // A rebased file""",
        """            }
            // A rebased file"""),
    # 5. No directory sync after a rebase's rename (§10.6).
    "no-rebase-dir-sync": ("src/archive/v6/writer.rs",
        """        self.dir_unsynced = true;
        sys::sync_dir(path, &self.faults).map_err(io(path, "sync the directory of"))?;
        self.dir_unsynced = false;""",
        """        self.dir_unsynced = false;"""),
    # 6. Release a held punch on any record that crosses the length, not
    # only one past every length the handle has had (§10.1).
    "punch-held-any-crossing": ("src/archive/v6/writer.rs",
        """            if need > self.max_len {
                self.punch_held = false;
            }""",
        """            self.punch_held = false;"""),
    # 7. A writing handle truncates the bytes after its log, as before the
    # length was kept within a handle's life (§10.1): a failed append's
    # cleanup, the retries of it, and the close.
    "clean-tail-truncates": ("src/archive/v6/writer.rs",
        """        self.max_len = self.max_len.max(l);
        if self.keeps_len() {""",
        """        self.max_len = self.max_len.max(l);
        if false {"""),
    # 8. After a rebase, the handle releases the copy's preallocation at
    # its close, which cuts the file to its log, rather than before the
    # rename (§10.1, "Releasing preallocation"). Two replacements.
    "release-at-close-after-rebase": [
        ("src/archive/v6/writer.rs",
         """            self.write_index()?;
            // Free what the copy preallocated past its log while nothing
            // reads it: after the rename this handle keeps the length
            // (§10.1), and its close releases nothing below it.
            self.release_preallocation();""",
         """            self.write_index()?;"""),
        ("src/archive/v6/writer.rs",
         """    fn release_preallocation(&mut self) {
        if self.keeps_len() {
            return;
        }
""",
         """    fn release_preallocation(&mut self) {
"""),
    ],
}

name = sys.argv[1]
edits = M[name] if isinstance(M[name], list) else [M[name]]
for path, old, new in edits:
    s = open(path).read()
    assert s.count(old) == 1, f"{name}: the text to replace matches {s.count(old)} times"
    open(path, "w").write(s.replace(old, new))
    print(f"applied {name} to {path}")
