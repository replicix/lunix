#!/bin/bash
# shellcheck disable=SC2016,SC2034,SC2317,SC2319,SC2329,SC2030,SC2031  # variables and stubs are used by the functions of x1d.sh, in subshells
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
for s in "" 2699 x; do envck "LUNIX_X1D_VALID_S=$s"; nck "x1d validity '$s' is refused" $?; done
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
[ "$(x1d_bound "$T/bfsck.json")" = $((600 + 2 * (2 * 32 + 250))) ]; ck "x1d_bound from the fsck report" $?
echo '{}' > "$T/bfsck.bad"; x1d_bound "$T/bfsck.bad" >/dev/null; nck "x1d_bound: an unreadable report gives no bound" $?
OUT="$T/chg"; mkdir -p "$OUT"
[ "$(x1d_provisional)" = 2000 ]; ck "x1d provisional: at least 2000" $?
x1d_charge 0 2000; x1d_charge 0 1500; x1d_charge 1 2000; [ "$(x1d_bound_total)" = 3500 ]; ck "x1d charge: the running one is replaced, not added" $?
x1d_charge 1 2500; [ "$(x1d_provisional)" = 2501 ]; ck "x1d provisional: 1 + the largest bound so far" $?
x1d_charge 1; [ "$(x1d_bound_total)" = 1500 ]; ck "x1d charge: an iteration that did not start is dropped" $?

# ---- the caps stop the cell, each kind -----------------------------------------------------------------------------------
NETD="$T/net"; mkdir -p "$NETD/lo/statistics" "$NETD/eth0/statistics" "$NETD/eth0/device" "$NETD/veth1/statistics"
netset() { echo "$1" > "$NETD/eth0/statistics/tx_bytes"; echo 7 > "$NETD/eth0/statistics/rx_bytes"
           local k; for k in lo veth1; do echo 999 > "$NETD/$k/statistics/tx_bytes"; echo 999 > "$NETD/$k/statistics/rx_bytes"; done; }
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
    [ ! -e "$OUT/cap.stop" ] && kill -0 "$load" 2>/dev/null && kill -0 "$main" 2>/dev/null; ck "x1d cap $name: below the threshold nothing stops" $?
  else
    for i in $(seq 1 30); do kill -0 "$load" 2>/dev/null || kill -0 "$main" 2>/dev/null || break; sleep 0.1; done
    grep -q "^$want" "$OUT/cap.stop" 2>/dev/null && ! kill -0 "$load" 2>/dev/null && ! kill -0 "$main" 2>/dev/null; r=$?; ck "x1d cap $name: load ended, cell told to stop ($(cat "$OUT/cap.stop" 2>/dev/null))" "$r"
    grep -q '^STOPPED: cap' "$OUT/watch.out"; ck "x1d cap $name: says STOPPED: cap" $?
  fi
  kill "$load" "$main" "$w" 2>/dev/null; wait "$load" "$main" "$w" 2>/dev/null
}
G=$((1 << 30))
# seen requests are $3 + 14 (put, list, head, delete of the fake)
capcase below "" 70 5 $((8 * G / 10 - 1)) 100 1 1
capcase requests requests: 71 5 0 100 30 30
capcase written written: 0 0 $((8 * G / 10 + 1)) 50000 1 30
capcase stored stored: 0 0 $((8 * G / 10 + 1)) 50000 30 1

# the watcher counts on after it has fired: a cell shell that outlives the TERM
OUT="$T/after"; mkdir -p "$OUT"; echo "0 0" > "$OUT/net0"; netset 0; X1D_SUM=(0 0 0 0 0); X1D_LAST=(0 0 0 0 0); X1D_PID=""
X1D_MAX_REQ=100; X1D_MAX_WRITTEN=30; X1D_MAX_STORED=30
lx() { echo "{\"backend\":{\"requests\":{\"get\":$(cat "$T/get"),\"put\":0,\"list\":0,\"head\":0,\"delete\":0}}}"; }
echo 95 > "$T/get"
bash -c 'trap "echo t >> \"$0\"" TERM; while :; do sleep 0.1; done' "$OUT/terms" & main=$!; PIDS+=("$main")
sleep 0.3; MAIN_PID=$main; x1d_watch > "$OUT/watch.out" & w=$!; PIDS+=("$w")
for _ in $(seq 1 50); do [ -e "$OUT/cap.stop" ] && break; sleep 0.1; done
echo 400 > "$T/get"
for _ in $(seq 1 50); do [ "$(x1d_total)" = 400 ] && break; sleep 0.1; done
[ "$(x1d_total)" = 400 ]; r=$?; ck "x1d watch: counts on after the stop ($(x1d_total))" "$r"
sleep 1.5; [ "$(wc -l < "$OUT/terms")" = 1 ] && [ "$(grep -c '^STOPPED: cap' "$OUT/watch.out")" = 1 ]; ck "x1d watch: stops the cell once" $?
grep -q '95 of 100' "$OUT/cap.stop"; ck "x1d watch: the stop keeps its own number" $?
kill -KILL "$main" 2>/dev/null; wait "$main" 2>/dev/null
for _ in $(seq 1 50); do kill -0 "$w" 2>/dev/null || break; sleep 0.1; done
! kill -0 "$w" 2>/dev/null; ck "x1d watch: ends when the cell is gone" $?

# ---- a red iteration makes the cell red ---------------------------------------------------------------------------------
. "$here/lib2.sh"; say() { echo "$*"; }
iters() { # STATUSES: the loop with a fake x_iter; prints calls, FAIL
  ( read -r -a st <<< "$1"; n=0; OUT="$T/it"; rm -rf "$OUT"; mkdir -p "$OUT/raw"; echo "0 0" > "$OUT/net0"; netset "${SENT:-0}"
    X1D_MAX_REQ=50000; X1D_MAX_WRITTEN=1; X1D_MAX_STORED=1; SEED_BASE=10; X_PASS=0; FAIL=0; calls=""
    rand_in() { echo 17; }
    x_iter() { calls="$calls $4:$6"; charged="${charged:-}$(x1d_bound_total),"; I_STATUS=${st[n]:-toomany}; n=$((n + 1)); netset "${SENT_AFTER:-${SENT:-0}}"
               [ "$I_STATUS" != pass ] || { X_PASS=$((X_PASS + 1)); echo "{\"stats\":{\"commits\":${COMMITS:-100},\"segments\":0,\"packs\":0}}" > "$OUT/raw/bfsck-$1.json"; }; [ "$I_STATUS" != fail ] || FAIL=1; }
    x1d_iterations > "$T/it.out"
    echo "calls=$calls FAIL=$FAIL"; echo "${charged:-} $(x1d_bound_total)" > "$T/charged" )
}
got=$(iters "pass pass pass"); [ "$got" = "calls= count:11 time:12 time:13 FAIL=0" ]; ck "x1d iterations: graceful, kill, kill ($got)" $?
[ "$(grep -c '| pass |' "$T/it/table.md")" = 3 ]; ck "x1d iterations: three rows" $?
got=$(iters "pass fail pass"); [ "$got" = "calls= count:11 time:12 FAIL=1" ]; ck "x1d iterations: a red one stops the cell, red ($got)" $?
got=$(iters "pass pass unreached"); [ "$got" = "calls= count:11 time:12 time:13 FAIL=1" ]; ck "x1d iterations: unreached is red ($got)" $?
c=$(cat "$T/charged"); [ "$c" = "2000,3500,5000, 5000" ]; r=$?; ck "x1d iterations: an unreadable report keeps the provisional ($c)" "$r"
got=$(SENT_AFTER=$G iters "pass pass pass"); [ "$got" = "calls= count:11 FAIL=1" ]; ck "x1d iterations: a cap between iterations stops ($got)" $?
got=$(SENT=$G iters "pass pass pass"); [ "$got" = "calls= FAIL=1" ]; ck "x1d iterations: a cap reached at the start starts nothing ($got)" $?
got=$(iters "pass pass pass"); c=$(cat "$T/charged"); [ "$c" = "2000,3500,5000, 4500" ]; r=$?; ck "x1d iterations: the running one is charged ($c)" "$r"
got=$(COMMITS=1000 iters "pass pass pass"); c=$(cat "$T/charged"); [ "$c" = "2000,10201,15301, 15300" ]; r=$?; ck "x1d iterations: the provisional follows the largest bound ($c)" "$r"
got=$(iters "pass fail pass"); c=$(cat "$T/charged"); [ "$c" = "2000,3500, 3500" ]; r=$?; ck "x1d iterations: a red one keeps its provisional ($c)" "$r"

# ---- a cap stop keeps no evidence, a red does ---------------------------------------------------------------------------------
# devexit NAME RC SETUP: devlib.sh's dev_exit with the hook, the clean-up steps stubbed; status 0 when no evidence was kept
devexit() {
  local d="$T/ex-$1" rc=$2 setup=$3
  mkdir -p "$d/x1d-out" "$d/x1d-vols" "$d/x1d-state/state"
  ( export LUNIX_SPIKE_DIR="$d" OUT="$d/x1d-out" ST="$d/x1d-state" VOLS="$d/x1d-vols" LUNIX_X2_DIR="$d/x2"; NAME=x1d
    . "$here/lib2.sh"; . "$here/devlib.sh"; x1d_hook_evidence
    dev_selfclean() { DEV_LEFT=""; }; teardown() { rm -rf "$VOLS"; }; cleanup() { :; }; dev_services_down() { :; }; disk_sampler_stop() { :; }
    ioerrs() { echo "${NOW_IO:-0}"; }
    FAIL=0; X_FAIL=0; X_IO0=0; I_STATUS=pass; RUN_STATUS=pass; X1D_PLANNED=0; CUR_VOL=x1c
    eval "$setup"; (exit "$rc"); dev_exit ) > "$d/out" 2>&1
  ! compgen -G "$d/evidence-*" > /dev/null
}
cap=': > "$OUT/cap.stop";'
devexit cap 143 "$cap"; ck "x1d evidence: none for a cap stop during the load" $?
devexit capfail 1 "$cap FAIL=1; : > \"\$OUT/sup-exits.log\""; ck "x1d evidence: none for a cap stop between iterations" $?
devexit capkill 143 "$cap X1D_PLANNED=1; echo '1 137 x' > \"\$OUT/sup-exits.log\""; ck "x1d evidence: none for a cap stop after the planned kill" $?
devexit nocap 1 ":"; nck "x1d evidence: kept for a red" $?
devexit capred 143 "$cap I_STATUS=fail"; nck "x1d evidence: kept for a red iteration at a cap" $?
devexit capxfail 143 "$cap X_FAIL=1"; nck "x1d evidence: kept after a failed iteration at a cap" $?
devexit caprun 143 "$cap RUN_STATUS=fail"; nck "x1d evidence: kept for a red run status at a cap" $?
devexit capio 143 "$cap NOW_IO=1"; nck "x1d evidence: kept for an I/O error at a cap" $?
devexit capexit 143 "$cap echo '1 137 x' > \"\$OUT/sup-exits.log\""; nck "x1d evidence: kept for an unplanned daemon exit at a cap" $?
devexit capwedge 143 "$cap : > \"\$OUT/WEDGED\""; nck "x1d evidence: kept for a wedged cell at a cap" $?
grep -q '^x1d_hook_evidence$' "$here/x1d.sh"; ck "x1d cell installs the hook" $?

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
  binary) mkdir -p "$LUNIX_SPIKE_DIR/evidence-x1d-a"; printf 'a\0%s' "$LUNIX_S3_X1D_BUCKET" > "$LUNIX_SPIKE_DIR/evidence-x1d-a/commit" ;;
  bincred) mkdir -p "$LUNIX_SPIKE_DIR/evidence-x1d-a"; printf 'a\0%s' "$LUNIX_S3_X1D_SESSION_TOKEN" > "$LUNIX_SPIKE_DIR/evidence-x1d-a/commit" ;;
  paths) echo "- PASS d1 (count $OUT/counts.unused) $LUNIX_SPIKE_DIR $X1D_HERE/devlib.sh $LUNIX_BIN_DIR/lunixd /home/someone/x"
         bash -c 'sleep 30 & kill -9 $!; wait $!' ;;
  endpoint) echo "at $LUNIX_S3_X1D_ENDPOINT"; echo "endpoint = $LUNIX_S3_X1D_ENDPOINT" > "$OUT/raw/cfg.toml" ;;
  evidence) mkdir -p "$LUNIX_SPIKE_DIR/evidence-x1d-a"; echo "$LUNIX_S3_X1D_ACCESS_KEY_ID" > "$LUNIX_SPIKE_DIR/evidence-x1d-a/f" ;;
esac
exit 0
CELL
runcase() { # CASE [ROWS]: x1d_run with the fake cell; the status is x1d_run's
  ( export "${good[@]}" LUNIX_SPIKE_DIR="$T/r-$1" LUNIX_BIN_DIR="$T/the-bin" X1D_HERE="$here" FAKE_CASE=$1 FAKE_ROWS="${2:-3}"; x1d_check_env; X1D_CELL=(bash "$T/fakecell.sh"); x1d_run ) > "$T/r-$1.out" 2>&1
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
runcase binary; ck "x1d run: a bucket name in a binary file is not a red" $?
printf 'a\0fake-bucket-sentinel' | cmp -s - "$T/r-binary/evidence-x1d-a/commit"; ck "x1d run: the binary file is left as it is" $?
grep -qx 'x1d: not redacted, keep on the host: evidence-x1d-a/commit' "$T/r-binary.out"; ck "x1d run: the binary file is named" $?
runcase bincred; nck "x1d run: a credential in a binary file is red" $?
runcase paths; ck "x1d run: paths cell is green" $?
grep -qF -- '- PASS d1 (count x1d-out/counts.unused) . tests/exit2/devlib.sh bin/lunixd <home>/x' "$T/r-paths.out"; ck "x1d run: the paths are relative" $?
! grep -qE "$T|$here|/home/|Killed" "$T/r-paths.out"; ck "x1d run: no absolute path and no Killed line in the output" $?
grep -q 'Killed' <(bash -c 'sleep 30 & kill -9 $!; wait $!' 2>&1); ck "x1d run: bash does print a Killed line to drop" $?
grep -q '; total 0 of 50000$' "$T/r-green.out"; ck "x1d run: the final line has the total" $?
( export "${good[@]}" LUNIX_S3_X1D_ENDPOINT=http://fake-endpoint-sentinel:9000 LUNIX_SPIKE_DIR="$T/r-ep" FAKE_CASE=endpoint; x1d_check_env; X1D_CELL=(bash "$T/fakecell.sh"); x1d_run ) > "$T/r-ep.out" 2>&1
ck "x1d run: a cell with an endpoint is green" $?
! grep -rq fake-endpoint-sentinel "$T/r-ep" "$T/r-ep.out" && grep -q '^at http://<redacted>:9000' "$T/r-ep.out"; ck "x1d run: the endpoint host is redacted in output and files" $?
mkdir -p "$T/scan"; echo "a fake-bucket-sentinel b" > "$T/scan/f"
( export "${good[@]}"; x1d_scan "$X1D_NAMES" "$T/scan" ); nck "x1d scan: a planted bucket name is red" $?
( export "${good[@]}"; x1d_scan "$X1D_CRED_NAMES" "$T/scan" ); ck "x1d scan: green without a credential" $?
( export "${good[@]}"; x1d_scan "$X1D_NAMES" "$T/no-such-dir" ); nck "x1d scan: a scan that cannot run is red" $?
( export "${good[@]}"; x1d_scan_text "$X1D_NAMES" "$T/scan" ); nck "x1d text scan: a planted bucket name is red" $?
( export "${good[@]}"; x1d_scan_text "$X1D_NAMES" "$T/no-such-dir" ); nck "x1d text scan: a scan that cannot run is red" $?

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
for fn in ioerrs rand_in stop_compare x_iter x_import_check x_import_steps dev_iter_cleanup x_report; do
  grep -q "^$fn() {" "$here/x1c.sh"; ck "x1c.sh defines $fn" $?
done
exit "$FAIL"
