#!/bin/bash
# shellcheck disable=SC2034,SC2317,SC2030,SC2031  # variables and stubs are used by the functions of x1d.sh, in subshells
# Self-test of x1d.sh (run by selftest.sh; no root, no network, fake values only). PASS/FAIL lines, exit 1 on any FAIL.
here="$(cd "$(dirname "$0")" && pwd)"
FAIL=0
ck() { if [ "$2" = 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAIL=1; fi; }
nck() { if [ "$2" != 0 ]; then echo "PASS $1 (red as it must be)"; else echo "FAIL $1 (stayed green)"; FAIL=1; fi; }
T=$(mktemp -d "${TMPDIR:-/tmp}/exit2-x1d.XXXXXX") || exit 2
PIDS=()
cleanup() { local p; for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null; done; rm -rf "$T"; }
trap cleanup EXIT
for v in $(compgen -v | grep -E '^LUNIX_(S3_X1D|X1D)_'); do unset "$v"; done
. "$here/x1d.sh"

good=(LUNIX_S3_X1D_ACCESS_KEY_ID=FAKEKEYIDSENTINEL LUNIX_S3_X1D_SECRET_ACCESS_KEY=FAKESECRETSENTINEL
      LUNIX_S3_X1D_SESSION_TOKEN=FAKETOKENSENTINEL LUNIX_S3_X1D_BUCKET=fake-bucket-sentinel LUNIX_S3_X1D_REGION=fake-region-1
      LUNIX_X1D_PREFIX=fake-prefix/ LUNIX_X1D_VALID_S=3600)
# envck VAR=value...: the verdict of x1d_check_env with the good environment and these changes
envck() { ( export "${good[@]}"; [ $# = 0 ] || export "${@?}"; x1d_check_env ) >"$T/env.out" 2>&1; }
runsh() { env "${good[@]}" LUNIX_SPIKE_DIR="$T/no-spike" "$@" bash "$here/x1d.sh" run > "$T/run.out" 2>&1; }

# ---- refusals ----------------------------------------------------------------------------------------------------------
envck; ck "x1d env: the good environment is accepted" $?
for p in "" / // . .. a/../b a//b 'a?x' 'a b'; do
  envck "LUNIX_X1D_PREFIX=$p"; nck "x1d prefix '$p' is refused" $?
done
envck LUNIX_X1D_PREFIX=/a/b/; ck "x1d prefix a/b is accepted" $?
runsh LUNIX_X1D_PREFIX=/; rc=$?; [ "$rc" = 2 ] && [ ! -e "$T/no-spike" ]; ck "x1d run: a bad prefix ends before anything starts (rc $rc)" $?
for k in LUNIX_S3_X1D_ACCESS_KEY_ID LUNIX_S3_X1D_SECRET_ACCESS_KEY; do
  runsh "$k="; rc=$?; [ "$rc" = 0 ] && grep -qx 'skipped: no credentials' "$T/run.out" && [ ! -e "$T/no-spike" ]; ck "x1d run without $k: skipped, exit 0" $?
done
: | bash "$here/x1d.sh" start "$T/start.log" "$T/l1" "$T/l2" > "$T/start.out" 2>&1; rc=$?
[ "$rc" = 0 ] && grep -qx 'skipped: no credentials' "$T/start.out" && [ ! -e "$T/start.log" ]; ck "x1d start with nothing on stdin: skipped" $?
echo 'PATH=/x' | bash "$here/x1d.sh" start "$T/start.log" "$T/l1" "$T/l2" >/dev/null 2>&1; nck "x1d start: another variable on stdin is refused" $?
for s in "" 3599 x; do envck "LUNIX_X1D_VALID_S=$s"; nck "x1d validity '$s' is refused" $?; done
for c in LUNIX_X1D_MAX_REQUESTS=50001 LUNIX_X1D_MAX_WRITTEN_GIB=31 LUNIX_X1D_MAX_STORED_GIB=31 LUNIX_X1D_MAX_REQUESTS=x; do
  envck "$c"; nck "x1d cap raise $c is refused" $?
done
envck LUNIX_X1D_MAX_REQUESTS=10 LUNIX_X1D_MAX_WRITTEN_GIB=1 LUNIX_X1D_MAX_STORED_GIB=1; ck "x1d caps can be lowered" $?

# ---- the counting ------------------------------------------------------------------------------------------------------
OUT="$T/cnt"; ST="$T/st"; mkdir -p "$OUT" "$ST"
lx() { echo "{\"backend\":{\"requests\":{\"get\":$FAKE_GET,\"put\":2,\"list\":3,\"head\":4,\"delete\":5}}}"; }
echo 100 > "$ST/daemon.pid"
FAKE_GET=10; x1d_tick; FAKE_GET=15; x1d_tick
[ "$(x1d_requests_seen)" = "15 2 3 4 5" ]; r=$?; ck "x1d counts: one daemon, the latest value ($(x1d_requests_seen))" "$r"
echo 101 > "$ST/daemon.pid"; FAKE_GET=20; x1d_tick
[ "$(x1d_requests_seen)" = "35 4 6 8 10" ]; r=$?; ck "x1d counts: a new daemon is added, not replaced ($(x1d_requests_seen))" "$r"
FAKE_GET=1; x1d_tick
[ "$(x1d_requests_seen)" = "36 6 9 12 15" ]; r=$?; ck "x1d counts: a counter that went down starts again ($(x1d_requests_seen))" "$r"
echo '{"stats":{"commits":10,"segments":20,"packs":2}}' > "$T/bfsck.json"
[ "$(x1d_bound "$T/bfsck.json")" = $((600 + 2 * (6 * 32 + 500))) ]; ck "x1d_bound from the fsck report" $?

# ---- the caps stop the cell, each kind -----------------------------------------------------------------------------------
NETD="$T/net"; mkdir -p "$NETD/lo/statistics" "$NETD/eth0/statistics" "$NETD/eth0/device" "$NETD/veth1/statistics"
netset() { echo "$1" > "$NETD/eth0/statistics/tx_bytes"; echo 7 > "$NETD/eth0/statistics/rx_bytes"
           for i in lo veth1; do echo 999 > "$NETD/$i/statistics/tx_bytes"; echo 999 > "$NETD/$i/statistics/rx_bytes"; done; }
netset 5; X1D_NET=$NETD; X1D_LOOPBACK=0; [ "$(x1d_net)" = "5 7" ]; ck "x1d_net: only interfaces with a device" $?
X1D_LOOPBACK=1; [ "$(x1d_net)" = "999 999" ]; ck "x1d_net: lo for a loopback endpoint" $?
X1D_LOOPBACK=0
capcase() { # NAME WANT-PREFIX REQ_LINE BOUND SENT MAXREQ MAXW MAXS: runs the watcher against a fake load and a fake cell shell
  local name=$1 want=$2 load main
  OUT="$T/cap-$name"; mkdir -p "$OUT"; echo "0 0" > "$OUT/net0"; netset "$5"; echo "$4" > "$OUT/bound"
  X1D_MAX_REQ=$6; X1D_MAX_WRITTEN=$7; X1D_MAX_STORED=$8; X1D_SUM=(0 0 0 0 0); X1D_LAST=(0 0 0 0 0); X1D_PID=""
  FAKE_GET=$3; sleep 60 & load=$!; sleep 60 & main=$!; PIDS+=("$load" "$main")
  echo "$load" > "$OUT/load.pids"; MAIN_PID=$main
  x1d_watch > "$OUT/watch.out" & local w=$!; PIDS+=("$w")
  local i; for i in $(seq 1 30); do [ -e "$OUT/cap.stop" ] && break; sleep 0.1; done
  if [ -z "$want" ]; then
    [ ! -e "$OUT/cap.stop" ] && kill -0 "$load" 2>/dev/null && kill -0 "$main" 2>/dev/null; ck "x1d cap $name: below 80 % nothing stops" $?
  else
    for i in $(seq 1 30); do kill -0 "$load" 2>/dev/null || kill -0 "$main" 2>/dev/null || break; sleep 0.1; done
    grep -q "^$want" "$OUT/cap.stop" 2>/dev/null && ! kill -0 "$load" 2>/dev/null && ! kill -0 "$main" 2>/dev/null; r=$?; ck "x1d cap $name: load ended, cell told to stop ($(cat "$OUT/cap.stop" 2>/dev/null))" "$r"
    grep -q '^STOPPED: cap' "$OUT/watch.out"; ck "x1d cap $name: says STOPPED: cap" $?
  fi
  kill "$load" "$main" "$w" 2>/dev/null; wait "$load" "$main" "$w" 2>/dev/null
}
G=$((1 << 30))
# seen requests are $3 + 14 (put, list, head, delete of the fake)
capcase below "" 60 5 $((8 * G / 10 - 1)) 100 1 1
capcase requests requests: 61 5 0 100 30 30
capcase written written: 0 0 $((8 * G / 10 + 1)) 50000 1 30
capcase stored stored: 0 0 $((8 * G / 10 + 1)) 50000 30 1

# ---- a red iteration makes the cell red ---------------------------------------------------------------------------------
. "$here/lib2.sh"; say() { echo "$*"; }
iters() { # STATUSES: the loop with a fake x_iter; prints calls, FAIL
  ( read -r -a st <<< "$1"; n=0; OUT="$T/it"; rm -rf "$OUT"; mkdir -p "$OUT/raw"; echo "0 0" > "$OUT/net0"; netset "${SENT:-0}"
    X1D_MAX_REQ=50000; X1D_MAX_WRITTEN=1; X1D_MAX_STORED=1; SEED_BASE=10; X_PASS=0; FAIL=0; calls=""
    rand_in() { echo 17; }
    x_iter() { calls="$calls $4:$6"; I_STATUS=${st[n]:-toomany}; n=$((n + 1)); [ "$I_STATUS" != pass ] || X_PASS=$((X_PASS + 1)); [ "$I_STATUS" != fail ] || FAIL=1; }
    x1d_iterations > "$T/it.out"
    echo "calls=$calls FAIL=$FAIL" )
}
got=$(iters "pass pass pass"); [ "$got" = "calls= count:11 time:12 time:13 FAIL=0" ]; ck "x1d iterations: graceful, kill, kill ($got)" $?
[ "$(grep -c '| pass |' "$T/it/table.md")" = 3 ]; ck "x1d iterations: three rows" $?
got=$(iters "pass fail pass"); [ "$got" = "calls= count:11 time:12 FAIL=1" ]; ck "x1d iterations: a red one stops the cell, red ($got)" $?
got=$(iters "pass pass unreached"); [ "$got" = "calls= count:11 time:12 time:13 FAIL=1" ]; ck "x1d iterations: unreached is red ($got)" $?
got=$(SENT=$G iters "pass pass pass"); [ "$got" = "calls= count:11 FAIL=1" ]; ck "x1d iterations: a cap between iterations stops ($got)" $?

# ---- the run around the cell: verdict, filter and scan --------------------------------------------------------------------
cat > "$T/fakecell.sh" <<'CELL'
mkdir -p "$OUT/raw"
for i in $(seq 1 "${FAKE_ROWS:-3}"); do echo "| $i | 1 | graceful | pass | 1 |" >> "$OUT/table.md"; done
echo "backend s3://$LUNIX_S3_X1D_BUCKET/x arn:aws:iam::000000000000:user/fake"
echo "url s3://$LUNIX_S3_X1D_BUCKET" > "$OUT/raw/daemon.log"
case "$FAKE_CASE" in
  red) exit 1 ;;
  cap) echo "requests: 1 of 1" > "$OUT/cap.stop" ;;
  credfile) echo "token $LUNIX_S3_X1D_SESSION_TOKEN" > "$OUT/raw/leak.log" ;;
  credout) echo "key $LUNIX_S3_X1D_SECRET_ACCESS_KEY" ;;
  evidence) mkdir -p "$LUNIX_SPIKE_DIR/evidence-x1d-a"; echo "$LUNIX_S3_X1D_ACCESS_KEY_ID" > "$LUNIX_SPIKE_DIR/evidence-x1d-a/f" ;;
esac
exit 0
CELL
runcase() { # CASE [ROWS]: x1d_run with the fake cell; the status is x1d_run's
  ( export "${good[@]}" LUNIX_SPIKE_DIR="$T/r-$1" FAKE_CASE=$1 FAKE_ROWS="${2:-3}"; x1d_check_env; X1D_CELL=(bash "$T/fakecell.sh"); x1d_run ) > "$T/r-$1.out" 2>&1
}
clean_of() { ! grep -rqE 'FAKE(KEYID|SECRET|TOKEN)SENTINEL|fake-bucket-sentinel|arn:aws' "$@"; }
runcase green; ck "x1d run: a green cell is green" $?
clean_of "$T/r-green" "$T/r-green.out"; ck "x1d run: bucket and ARN are redacted in output and files" $?
grep -q '<redacted>' "$T/r-green.out" && grep -q '<redacted>' "$T/r-green/x1d-out/raw/daemon.log"; ck "x1d run: the redaction marks are there" $?
[ ! -e "$T/r-green/x1d-run.raw" ]; ck "x1d run: the unfiltered output is removed" $?
runcase red; nck "x1d run: a red cell is red" $?
runcase short 2; nck "x1d run: two green iterations of three are red" $?
runcase cap; nck "x1d run: a cap stop is red" $?
grep -q '^STOPPED: cap .*not green' "$T/r-cap.out"; ck "x1d run: a cap stop is reported" $?
for c in credfile credout evidence; do
  runcase "$c"; nck "x1d run: a planted credential is red ($c)" $?
  clean_of "$T/r-$c" "$T/r-$c.out"; ck "x1d run: nothing kept holds it ($c)" $?
done
mkdir -p "$T/scan"; echo "a fake-bucket-sentinel b" > "$T/scan/f"
( export "${good[@]}"; x1d_scan "$X1D_NAMES" "$T/scan" ); nck "x1d scan: a planted bucket name is red" $?
( export "${good[@]}"; x1d_scan "$X1D_CRED_NAMES" "$T/scan" ); ck "x1d scan: green without a credential" $?
( export "${good[@]}"; x1d_scan "$X1D_NAMES" "$T/no-such-dir" ); nck "x1d scan: a scan that cannot run is red" $?

# ---- start: credentials on stdin only, detached, locks ----------------------------------------------------------------------
printf '%s\n' "${good[@]}" | LUNIX_SPIKE_DIR="$T/sp" LUNIX_BIN_DIR="$T/nobin" bash "$here/x1d.sh" start "$T/start.log" "$T/l1" "$T/l2" > "$T/start.out" 2>&1
ck "x1d start: started" $?
for _ in $(seq 1 200); do grep -q '^x1d: ended rc=' "$T/start.log" 2>/dev/null && break; sleep 0.1; done
grep -qx 'x1d: ended rc=1' "$T/start.log" && grep -q '^x1d: FAIL' "$T/start.log"; ck "x1d start: the detached run ends red without binaries" $?
grep -q '^dev_prepare: lunixd is missing' "$T/start.log"; ck "x1d cell: the libraries and the x1c functions load, up to the binaries" $?
clean_of "$T/start.log" "$T/sp"; ck "x1d start: log and files hold no value" $?
( flock 9; printf '%s\n' "${good[@]}" | LUNIX_SPIKE_DIR="$T/sp2" bash "$here/x1d.sh" start "$T/busy.log" "$T/l1" "$T/l2" >/dev/null 2>&1
  for _ in $(seq 1 100); do grep -q '^x1d: ended' "$T/busy.log" 2>/dev/null && break; sleep 0.1; done ) 9>"$T/l2"
grep -qx 'x1d: ended rc=75' "$T/busy.log" && [ ! -e "$T/sp2" ]; ck "x1d start: a busy lock runs nothing" $?

# the functions taken from x1c.sh are there under these names
for fn in ioerrs rand_in stop_provoke x_iter x_import_check x_import_steps dev_iter_cleanup x_report; do
  grep -q "^$fn() {" "$here/x1c.sh"; ck "x1c.sh defines $fn" $?
done
exit "$FAIL"
