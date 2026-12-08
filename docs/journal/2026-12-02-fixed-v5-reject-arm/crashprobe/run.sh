#!/bin/bash
# Run one group of the crash probe on a fresh filesystem, as root, on a
# Debian host. Usage: run.sh <ext4|xfs> <group> <outdir>
#
# Groups for the fixed-v5 entry (v5, at 3dc5c1b and earlier): kill, targeted,
# create, ioerr, gate1, twouser. Groups for Gate 1 on v6: plan, sweep (the
# scenario in $SCEN, the modes in $MODES, default "kill short"), ioerr6,
# twouser6, refused6, cargo (the library's tests on the filesystem), romount
# (tests/read_only_mount.rs alone), procs (view and copies, no shim).
#
# Expects the dendro checkout at $DENDRO (default /tmp/job/dendro) with this
# directory inside it at docs/journal/2026-12-02-fixed-v5-reject-arm/crashprobe.
# The v6 groups need $V5BIN, the probe built against a v5 dendro (3dc5c1b),
# for convert's input; $HELPER, tools/old-format-helper's binary, for
# twouser6's case D.
set +e
FS=$1
GROUP=$2
OUT=$3
DENDRO=${DENDRO:-/tmp/job/dendro}
export HOME=${HOME:-/root}
mkdir -p "$OUT"
echo 1 > "$OUT/status"

echo "== host"
uname -a
grep PRETTY /etc/os-release
nproc
df -h /

echo "== packages"
# Retried: on a freshly booted host the package lock may be held for a while.
apt_ok=0
for i in 1 2 3 4 5 6 7 8 9 10; do
  apt-get update -qq >/dev/null 2>&1
  apt-get install -y -qq build-essential xfsprogs curl git >/dev/null 2>&1 && { apt_ok=1; break; }
  sleep 20
done
[ "$apt_ok" = 1 ] || { echo "APT FAILED"; exit 1; }
if ! command -v cargo >/dev/null 2>&1 && [ ! -x "$HOME/.cargo/bin/cargo" ]; then
  curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal >/dev/null 2>&1 || { echo "RUSTUP FAILED"; exit 1; }
fi
export PATH="$HOME/.cargo/bin:$PATH"
cargo --version

echo "== build"
P=$DENDRO/docs/journal/2026-12-02-fixed-v5-reject-arm/crashprobe
git -C "$DENDRO" rev-parse HEAD
cd "$P" || exit 1
cargo build --release -q 2>&1 | tail -20
[ -x target/release/crashprobe ] || { echo "BUILD FAILED"; exit 1; }
# The host's root has about 5 GiB free and holds the loop image: keep the
# binary and drop the build directory.
install -m 0755 target/release/crashprobe /tmp/job/crashprobe && rm -rf target
cc -O2 -shared -fPIC -o faultshim.so faultshim.c -ldl || { echo "SHIM BUILD FAILED"; exit 1; }
grep -A1 'name = "libsqlite3-sys"' "$DENDRO/Cargo.lock" | head -2
BIN=/tmp/job/crashprobe
export CRASHPROBE_V5_BIN=${V5BIN:-}
SHIM=$P/faultshim.so

echo "== filesystem: $FS on a loop device"
truncate -s 8G /tmp/job/fs.img
LOOP=$(losetup --direct-io=on -f --show /tmp/job/fs.img)
if [ "$FS" = xfs ]; then mkfs.xfs -q -f "$LOOP"; else mkfs.ext4 -q -F "$LOOP"; fi
mkdir -p /mnt/t
# discard: the filesystem returns freed blocks to the sparse image, which
# otherwise grows toward 8 GiB over a long sweep and fills the host's root.
mount -o discard "$LOOP" /mnt/t || { echo "MOUNT FAILED"; exit 1; }
mount | grep /mnt/t

rc=0
case "$GROUP" in
kill)
  for s in seal checkpoint vacuum; do
    echo "== sweep $s"
    "$BIN" sweep "$s" "/mnt/t/$s" "$SHIM" 2>&1 | tee "$OUT/$s.txt"
    cp "/mnt/t/$s/$s-trace.log" "$OUT/$s-trace.log"
    grep -q '^SUMMARY.* fail=0' "$OUT/$s.txt" || rc=1
  done
  echo "== mutation: drop the -wal after the kill; the check must fail"
  CRASHPROBE_MUTATE=drop-wal "$BIN" sweep seal /mnt/t/mutate "$SHIM" 1000000 2>&1 | tee "$OUT/mutate.txt"
  if grep -q '^SUMMARY.* pass=0 fail=1' "$OUT/mutate.txt"; then echo "MUTATION RED (expected)"; else echo "MUTATION NOT RED"; rc=1; fi
  ;;
targeted)
  # Kill points at and around every sync and truncate in each scenario's
  # trace (call numbers from the first wave's traces, identical on ext4
  # and xfs at fd5f378), plus mid-checkpoint points.
  "$BIN" sweep seal /mnt/t/seal "$SHIM" 3523,3524,3525,3526,3527,4400,5388,5389,5390,5391 2>&1 | tee "$OUT/t-seal.txt"
  grep -q '^SUMMARY.* fail=0' "$OUT/t-seal.txt" || rc=1
  "$BIN" sweep checkpoint /mnt/t/checkpoint "$SHIM" 322,323,324,325,578,579,580,581,814,815,816,817,1051,1052,1053,1054,2521,2522,2523,2524,2805,2806,2807,2808,3040,3041,3042,3043,3258,3259,3260,3261,3476,3477,3478,3479,4999,5000,5001,5002,5283,5284,5285,5286,5519,5520,5521,5522,5737,5738,5739,5740,5956,5957,5958,5959,7479,7480,7481,7482,7763,7764,7765,7766,7999,8000,8001,8002,8217,8218,8219,8220,8436,8437,8438,8439,9959,9960,9961,9962,10243,10244,10245,10246,10479,10480,10481,10482,10697,10698,10699,10700,10916,10917,10918,10919,12440,12441,12442,12443,12722,12723,12724,12725,12956,12957,12958,12959,13172,13173,13174,13175,13389,13390,13391,13392 2>&1 | tee "$OUT/t-checkpoint.txt"
  grep -q '^SUMMARY.* fail=0' "$OUT/t-checkpoint.txt" || rc=1
  "$BIN" sweep vacuum /mnt/t/vacuum "$SHIM" 26,27,28,100,237,238,239,240,400,544,545,546,547 2>&1 | tee "$OUT/t-vacuum.txt"
  grep -q '^SUMMARY.* fail=0' "$OUT/t-vacuum.txt" || rc=1
  echo "== mutation: a half-applied seal; the check must fail"
  CRASHPROBE_MUTATE=cover "$BIN" sweep seal /mnt/t/cover "$SHIM" 1000000 2>&1 | tee "$OUT/t-cover.txt"
  if grep -q '^SUMMARY.* pass=0 fail=1' "$OUT/t-cover.txt"; then echo "MUTATION RED (expected)"; else echo "MUTATION NOT RED"; rc=1; fi
  ;;
create)
  echo "== sweep create"
  "$BIN" sweep create /mnt/t/create "$SHIM" 2>&1 | tee "$OUT/create.txt"
  cp /mnt/t/create/create-trace.log "$OUT/create-trace.log"
  grep -q '^SUMMARY.* fail=0' "$OUT/create.txt" || rc=1
  ;;
ioerr)
  echo "== EIO on one sync, the writer retries"
  FAULT_MODE=eio FAULT_OPS=sync "$BIN" sweep ioerr /mnt/t/eio-sync "$SHIM" 1,2,3,10 2>&1 | tee "$OUT/eio-sync.txt"
  echo "== EIO on one write"
  FAULT_MODE=eio FAULT_OPS=write "$BIN" sweep ioerr /mnt/t/eio-write "$SHIM" 1,5,50 2>&1 | tee "$OUT/eio-write.txt"
  echo "== EIO on one sync, then SIGKILL at the next call"
  FAULT_MODE=eio-kill FAULT_OPS=sync "$BIN" sweep ioerr /mnt/t/eio-kill "$SHIM" 1,2,3,10 2>&1 | tee "$OUT/eio-kill.txt"
  echo "== EIO on every sync from the first armed one"
  FAULT_MODE=eio-from FAULT_OPS=sync "$BIN" sweep ioerr /mnt/t/eio-from "$SHIM" 1 2>&1 | tee "$OUT/eio-from.txt"
  # Every variant reports; which outcomes are failures is read from the
  # lines, not from this status (eio-from is expected to lose ticks).
  ;;
gate1)
  # The Gate 1 harness changes, run against whatever the checkout builds.
  # Every sweep reports; which outcomes are failures is read from the lines
  # (on v5, addresume, tick2 and refused-open are expected to fail).
  echo "== shim self-test: every class, the fallocate mode, a short write"
  "$BIN" shimtest /mnt/t/shimtest "$SHIM" 2>&1 | tee "$OUT/shimtest.txt"
  grep -q '^SHIMTEST ok=true' "$OUT/shimtest.txt" || rc=1
  echo "== seal, FAULT_MODE=short"
  FAULT_MODE=short "$BIN" sweep seal /mnt/t/seal-short "$SHIM" 2>&1 | tee "$OUT/seal-short.txt"
  cp /mnt/t/seal-short/seal-trace.log "$OUT/seal-short-trace.log"
  grep -q '^SUMMARY.* fail=0 torn_final_writes=[1-9]' "$OUT/seal-short.txt" || rc=1
  for s in addresume tick2 refused-open; do
    echo "== sweep $s"
    "$BIN" sweep "$s" "/mnt/t/$s" "$SHIM" 2>&1 | tee "$OUT/$s.txt"
    cp "/mnt/t/$s/$s-trace.log" "$OUT/$s-trace.log"
  done
  echo "== mutation: tick2 with each source's rows as their own commit; the check must fail"
  CRASHPROBE_MUTATE=tick2-split "$BIN" sweep tick2 /mnt/t/tick2-split "$SHIM" 2>&1 | tee "$OUT/tick2-split.txt"
  if grep -q '^RUN.*torn_ticks=[1-9]' "$OUT/tick2-split.txt"; then echo "MUTATION RED (expected)"; else echo "MUTATION NOT RED"; rc=1; fi
  ;;
twouser)
  useradd -M alice 2>/dev/null; useradd -M bob 2>/dev/null
  install -m 0755 "$BIN" /usr/local/bin/crashprobe
  mkdir -p /mnt/t/tu && chown alice:alice /mnt/t/tu && chmod 0755 /mnt/t/tu
  A=/mnt/t/tu/a.dendro
  echo "== A: bob holds a read handle on alice's finished archive while alice resumes it"
  runuser -u alice -- crashprobe twouser-create "$A"
  ls -la /mnt/t/tu
  runuser -u bob -- crashprobe twouser-read "$A" 45 > "$OUT/twouser-A-reader.txt" 2>&1 &
  RD=$!
  sleep 3
  runuser -u alice -- crashprobe twouser-resume "$A" 35 2>&1 | tail -3
  wait $RD
  cat "$OUT/twouser-A-reader.txt"
  ls -la /mnt/t/tu
  echo "== B: bob opens afresh each pass while alice's writer is live (-wal and -shm exist, -shm not writable by bob)"
  runuser -u alice -- crashprobe twouser-resume "$A" 35 > "$OUT/twouser-B-writer.txt" 2>&1 &
  WR=$!
  sleep 3
  ls -la /mnt/t/tu
  runuser -u bob -- crashprobe twouser-reopen "$A" 25 > "$OUT/twouser-B-reader.txt" 2>&1
  wait $WR
  cat "$OUT/twouser-B-reader.txt" "$OUT/twouser-B-writer.txt"
  echo "== C (control): alice holds the read handle, so the directory is writable to the reader"
  C=/mnt/t/tu/c.dendro
  runuser -u alice -- crashprobe twouser-create "$C"
  runuser -u alice -- crashprobe twouser-read "$C" 45 > "$OUT/twouser-C-reader.txt" 2>&1 &
  RD=$!
  sleep 3
  runuser -u alice -- crashprobe twouser-resume "$C" 35 2>&1 | tail -3
  wait $RD
  cat "$OUT/twouser-C-reader.txt"
  ;;
plan)
  "$BIN" shimtest /mnt/t/shimtest "$SHIM" 2>&1 | tee "$OUT/shimtest.txt"
  grep -q '^SHIMTEST ok=true' "$OUT/shimtest.txt" || rc=1
  for s in create seal index punch rebase convert addresume tick2 refused-open; do
    for m in kill short; do
      CRASHPROBE_PLAN=1 FAULT_MODE=$m "$BIN" sweep "$s" "/mnt/t/plan-$s-$m" "$SHIM" 2>&1 | grep -E '^(PLAN|TRACE_PUNCH)' | tee -a "$OUT/plan.txt"
      cp "/mnt/t/plan-$s-$m/$s-trace.log" "$OUT/$s-$m-trace.log" 2>/dev/null
    done
  done
  ;;
sweep)
  # One scenario, every mode in $MODES; four points at a time. $PTS, when
  # set, gives the points (a mutation run).
  export CRASHPROBE_JOBS=${CRASHPROBE_JOBS:-4}
  for m in ${MODES:-kill short}; do
    echo "== sweep $SCEN, FAULT_MODE=$m"
    FAULT_MODE=$m "$BIN" sweep "$SCEN" "/mnt/t/$SCEN-$m" "$SHIM" ${PTS:+"$PTS"} 2>&1 | tee "$OUT/$SCEN-$m.txt"
    cp "/mnt/t/$SCEN-$m/$SCEN-trace.log" "$OUT/$SCEN-$m-trace.log" 2>/dev/null
    df -h / /mnt/t | tail -2
    S=$(grep '^SUMMARY' "$OUT/$SCEN-$m.txt")
    echo "$S" | grep -q ' fail=0 ' || rc=1
    echo "$S" | grep -q 'FAILED' && rc=1
    [ -n "$S" ] || rc=1
    echo "VERDICT scenario=$SCEN mode=$m rc_so_far=$rc"
  done
  ;;
ioerr6)
  # Rows L5 and L6. Every RUN line is judged by the probe (common check and
  # check_ioerr); eio-from (L6) must report the limit error.
  for spec in "eio sync 1,2,3,10" "eio write 1,5,50" "eio-kill sync 1,2,3,10" "eio-from sync 1"; do
    set -- $spec
    echo "== FAULT_MODE=$1 FAULT_OPS=$2 points $3"
    FAULT_MODE=$1 FAULT_OPS=$2 "$BIN" sweep ioerr "/mnt/t/$1-$2" "$SHIM" "$3" 2>&1 | tee "$OUT/$1-$2.txt"
    grep -q '^SUMMARY.* fail=0 ' "$OUT/$1-$2.txt" || rc=1
  done
  grep -q 'limit_error_reported=true' "$OUT/eio-from-sync.txt" || { echo "L6: no limit error"; rc=1; }
  ;;
procs)
  # F2 (b) and F3 with the writer or reader in another process: view and
  # copies, no shim.
  "$BIN" view /mnt/t/view.dendro 20 2>&1 | tee "$OUT/view.txt"
  grep -q '^VIEW ok=true' "$OUT/view.txt" || rc=1
  "$BIN" copies /mnt/t/copies 2>&1 | tee "$OUT/copies.txt"
  grep -q '^COPIES ok=true' "$OUT/copies.txt" || rc=1
  ;;
romount)
  # F2 (e) and (f) alone, as root: tests/read_only_mount.rs.
  export DENDRO_OLD_FORMAT_HELPER=$HELPER CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
  cd "$DENDRO"
  TMPDIR=/mnt/t/tmp; mkdir -p $TMPDIR && chmod 1777 $TMPDIR; export TMPDIR
  timeout 1800 cargo test -q --all-features --test read_only_mount -- --include-ignored --test-threads=1 2>&1 | tee "$OUT/romount.txt" | grep -E '^test |^test result|panicked|left|right' | head -40
  [ "${PIPESTATUS[0]}" = 0 ] || rc=1
  grep -q '^test result: ok. 2 passed' "$OUT/romount.txt" || rc=1  # the third test is macOS's
  ;;
ctest)
  # One library test, $CTEST ("<cargo target args> <filter>"), five times
  # alone with the temporary directory on the filesystem under test, then
  # once with --test-threads=1.
  export DENDRO_OLD_FORMAT_HELPER=$HELPER CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
  cd "$DENDRO"
  TMPDIR=/mnt/t/tmp; mkdir -p $TMPDIR && chmod 1777 $TMPDIR; export TMPDIR
  for i in 1 2 3 4 5 6; do
    extra=""; [ $i = 6 ] && extra="--test-threads=1"
    cargo test -q --all-features $CTEST -- --include-ignored --nocapture $extra > "$OUT/ctest-$i.txt" 2>&1
    r=$?
    echo "CTEST run=$i rc=$r $(grep -E '^test result' "$OUT/ctest-$i.txt" | tail -1) $(grep -m1 -A3 'panicked at' "$OUT/ctest-$i.txt" | tr '\n' ' ')"
    [ $r = 0 ] || rc=1
  done
  ;;
refused6)
  # Row F1 on Linux: the trace run is the test; repeated five times.
  for i in 1 2 3 4 5; do
    "$BIN" sweep refused-open "/mnt/t/ro-$i" "$SHIM" 2>&1 | tee "$OUT/refused-open-$i.txt"
    grep -q '^SUMMARY.* pass=1 fail=0' "$OUT/refused-open-$i.txt" || rc=1
  done
  ;;
twouser6)
  # Row L7 on v6. A, B: bob reads alice's v6 archive while alice writes
  # (seals, retention, rebases); C: alice reads (the control). D1: bob's
  # Archive::open of alice's finished v5 archive (0.8.3 helper) is refused
  # with SQLite's error. D2: while alice's helper writes it, bob's opens are
  # refused or read sound rows (with -wal and -shm present SQLite can read
  # it read-only); none is unsound.
  useradd -M alice 2>/dev/null; useradd -M bob 2>/dev/null
  install -m 0755 "$BIN" /usr/local/bin/crashprobe
  [ -n "$HELPER" ] && install -m 0755 "$HELPER" /usr/local/bin/old-format-helper
  mkdir -p /mnt/t/tu && chown alice:alice /mnt/t/tu && chmod 0755 /mnt/t/tu
  A=/mnt/t/tu/a.dendro
  echo "== A: bob holds one read handle while alice resumes and writes"
  runuser -u alice -- crashprobe twouser-create "$A"
  ls -la /mnt/t/tu
  runuser -u bob -- crashprobe twouser-read "$A" 45 > "$OUT/twouser-A-reader.txt" 2>&1 &
  RD=$!
  sleep 3
  runuser -u alice -- crashprobe twouser-resume "$A" 35 2>&1 | tail -3
  wait $RD
  cat "$OUT/twouser-A-reader.txt"
  grep -q '^READER .* unsound=0$' "$OUT/twouser-A-reader.txt" || rc=1
  ls -la /mnt/t/tu
  echo "== B: bob opens afresh each pass while alice writes"
  runuser -u alice -- crashprobe twouser-resume "$A" 35 > "$OUT/twouser-B-writer.txt" 2>&1 &
  WR=$!
  sleep 3
  runuser -u bob -- crashprobe twouser-reopen "$A" 25 > "$OUT/twouser-B-reader.txt" 2>&1
  wait $WR
  cat "$OUT/twouser-B-reader.txt" "$OUT/twouser-B-writer.txt"
  grep -q '^READER .* unsound=0$' "$OUT/twouser-B-reader.txt" || rc=1
  echo "== C (control): alice reads"
  C=/mnt/t/tu/c.dendro
  runuser -u alice -- crashprobe twouser-create "$C"
  runuser -u alice -- crashprobe twouser-read "$C" 45 > "$OUT/twouser-C-reader.txt" 2>&1 &
  RD=$!
  sleep 3
  runuser -u alice -- crashprobe twouser-resume "$C" 35 2>&1 | tail -3
  wait $RD
  cat "$OUT/twouser-C-reader.txt"
  grep -q '^READER .* unsound=0$' "$OUT/twouser-C-reader.txt" || rc=1
  echo "== D1: bob opens alice's finished v5 archive"
  D=/mnt/t/tu/d.dendro
  runuser -u alice -- old-format-helper 083 create "$D" --sources 1 --streams 4
  runuser -u alice -- old-format-helper 083 write "$D" --ticks 400 --seal-every 100 --finish > /dev/null
  ls -la /mnt/t/tu
  runuser -u bob -- crashprobe twouser-reopen "$D" 2 > "$OUT/twouser-D1-reader.txt" 2>&1
  cat "$OUT/twouser-D1-reader.txt"
  grep -q '^READER .* passes=0 ' "$OUT/twouser-D1-reader.txt" && grep -q '^READER open refused' "$OUT/twouser-D1-reader.txt" || { echo "D1 FAILED"; rc=1; }
  echo "== D2: the same while alice's 0.8.3 helper writes it"
  ( for i in $(seq 1 400); do echo tick; sleep 0.05; done; echo quit ) | runuser -u alice -- old-format-helper 083 hold "$D" > "$OUT/twouser-D-writer.txt" 2>&1 &
  WR=$!
  sleep 1
  runuser -u bob -- crashprobe twouser-reopen "$D" 15 > "$OUT/twouser-D-reader.txt" 2>&1
  wait $WR
  cat "$OUT/twouser-D-reader.txt"
  grep -c '^ACK' "$OUT/twouser-D-writer.txt"
  grep -q '^READER .* unsound=0$' "$OUT/twouser-D-reader.txt" || { echo "D2 FAILED"; rc=1; }
  ;;
cargo)
  # The library's tests with the temporary directory on the filesystem under
  # test: as root (F2 (e) and (f) mount; everything else), then as an
  # unprivileged user (F2 (d) skips as root). The helper-based tests are
  # ignored by default and run with --include-ignored.
  export DENDRO_OLD_FORMAT_HELPER=$HELPER
  mkdir -p /mnt/t/tmp && chmod 1777 /mnt/t/tmp
  # Keep debug info out of the test build (the host's root is small).
  export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
  rustup component add clippy >/dev/null 2>&1 || echo "CLIPPY INSTALL FAILED"
  cd "$DENDRO"
  df -h /
  echo "== clippy (Linux)"
  cargo clippy -q --all-targets --all-features -- -D warnings 2>&1 | tail -30
  [ "${PIPESTATUS[0]}" = 0 ] || { echo "CLIPPY FAILED"; rc=1; }
  echo "== cargo test as root, TMPDIR=/mnt/t/tmp"
  TMPDIR=/mnt/t/tmp timeout 3600 cargo test -q --all-features -- --include-ignored 2>&1 | tee "$OUT/cargo-root.txt" | grep -E '^test result|FAILED|panicked|^failures' | sort | uniq -c
  [ "${PIPESTATUS[0]}" = 0 ] || rc=1
  echo "== cargo test as an unprivileged user"
  useradd -m tester 2>/dev/null
  chmod -R a+rX "$DENDRO"; chmod a+x /root; chmod -R a+rwX /root/.cargo /root/.rustup
  chown -R tester "$DENDRO/target"
  runuser -u tester -- env PATH="$PATH" HOME=/home/tester CARGO_HOME=/root/.cargo RUSTUP_HOME=/root/.rustup TMPDIR=/mnt/t/tmp DENDRO_OLD_FORMAT_HELPER=$HELPER \
    cargo test -q --all-features --lib archive::convert::tests::a_v5_file_in_an_unwritable_directory_is_refused_at_the_sqlite_open -- --nocapture 2>&1 | tee "$OUT/cargo-user.txt" | tail -5
  [ "${PIPESTATUS[0]}" = 0 ] || rc=1
  grep -q skipped "$OUT/cargo-user.txt" && { echo "F2 (d) skipped as the user"; rc=1; }
  ;;
esac

umount /mnt/t
losetup -d "$LOOP"
echo "$rc" > "$OUT/status"
echo "== done, status $rc"
exit 0
