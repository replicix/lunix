#!/bin/bash
# Self-test of the M17 exit2 shell harness (no root, no MinIO, no Lunix binary): a fake MinIO env and a fake HTTP server
# stand in. Run on the host: tools/remote.sh run bash tests/exit2/selftest.sh. PASS/FAIL lines, exit 1 on any FAIL.
# It includes the negative controls of the harness parts: a broken prefix, a hole in the records, a partition left on and
# an oversized size ratio each turn a check red.
here="$(cd "$(dirname "$0")" && pwd)"
FAIL=0
ck() { if [ "$2" = 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAIL=1; fi; }
nck() { if [ "$2" != 0 ]; then echo "PASS $1 (red as it must be)"; else echo "FAIL $1 (stayed green)"; FAIL=1; fi; }
T=$(mktemp -d "${TMPDIR:-/tmp}/exit2-selftest.XXXXXX") || exit 2
SRV=""
cleanup() { [ -n "$SRV" ] && kill "$SRV" 2>/dev/null; [ -n "${L2_GATE_PID:-}" ] && kill "$L2_GATE_PID" 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT

for f in "$here"/*.sh "$here"/fakes/*.sh; do bash -n "$f"; ck "bash -n $(basename "$f")" $?; done
for f in "$here"/*.py "$here"/fakes/*.py; do python3 -I -c "import ast,sys; ast.parse(open(sys.argv[1]).read())" "$f"; ck "python syntax $(basename "$f")" $?; done
if command -v shellcheck > /dev/null; then shellcheck -x --source-path=SCRIPTDIR -S warning "$here"/*.sh "$here"/fakes/*.sh; ck "shellcheck" $?; else echo "SKIP shellcheck (not installed here)"; fi

# ---- the fake server and the lifecycle -------------------------------------------------------------------------------
PORT=$((20000 + $$ % 20000))
python3 -I "$here/fakes/server.py" "$PORT" & SRV=$!
export FAKE_MINIO_PORT=$PORT
export LUNIX_X2_DIR="$T/run"; mkdir -p "$LUNIX_X2_DIR"
export LUNIX_MINIO_SH="$here/fakes/minio.sh" LUNIX_MINIO_ID=selftest
. "$here/lib2.sh"
# devlib's dev_fsck_bad calls fsck_bad_codes of tests/exit/lib.sh, which is not sourced here (its trap and cleanup would replace
# this file's): the one function is taken out of it
eval "$(sed -n '/^fsck_bad_codes() {/,/^}/p' "$here/../exit/lib.sh")"; declare -F fsck_bad_codes >/dev/null; ck "fsck_bad_codes taken from tests/exit/lib.sh" $?
. "$here/devlib.sh"
for _ in $(seq 1 50); do (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null && break; sleep 0.1; done

minio_up > "$T/up.out" 2>&1; ck "minio_up with the fake env" $?
out=$(cat "$T/up.out")
[ "${LUNIX_S3_TEST_BUCKET:-}" = fake-bucket ] && [ -n "${LUNIX_S3_TEST_SECRET_ACCESS_KEY:-}" ]; ck "minio_up exports the env" $?
case "$out" in *SENTINEL*) false ;; *) true ;; esac; ck "minio_up prints no credential" $?
( FAKE_MINIO_MODE=nodocker minio_up ) >/dev/null 2>&1; nck "minio_up without docker is a failed gate, not a skip" $?

gate_up; ck "gate_up" $?
case "$LUNIX_S3_TEST_ENDPOINT" in "http://127.0.0.1:$PORT") false ;; http://127.0.0.1:*) true ;; *) false ;; esac; ck "the env names the gate, not MinIO" $?
req() { python3 -I - "$LUNIX_S3_TEST_ENDPOINT" "$1" "$2" <<'PY'
import http.client, sys
host = sys.argv[1].split("//")[1]
c = http.client.HTTPConnection(host, timeout=8)
body = b"x" * 5000 if sys.argv[2] in ("PUT", "POST") else None
import os
c.request(sys.argv[2], sys.argv[3], body=body, headers=({"Range": os.environ["REQ_RANGE"]} if os.environ.get("REQ_RANGE") else {}))
r = c.getresponse(); d = r.read(); print(r.status, len(d))
PY
}
[ "$(req GET /b/k1)" = "200 11" ]; ck "a GET goes through the gate" $?
[ "$(req PUT /b/k2)" = "200 4" ]; ck "a PUT with a body goes through" $?
[ "$(req DELETE /b/k2)" = "204 0" ]; ck "a DELETE goes through" $?
[ "$(req HEAD /b/k1)" = "200 0" ]; ck "a HEAD goes through" $?
c=$(request_counts)
echo "$c" | jq -e '.methods.GET == 1 and .methods.PUT == 1 and .methods.DELETE == 1 and .methods.HEAD == 1 and .total == 4' >/dev/null; ck "request_counts per kind" $?
request_counts_reset; request_counts | jq -e '.total == 0' >/dev/null; ck "request_counts_reset" $?

bucket_partition on; req GET /b/k1 >/dev/null 2>&1; nck "a partitioned bucket answers nothing" $?
assert_partition_off >/dev/null 2>&1; nck "a partition left on turns the check red" $?
bucket_partition off; [ "$(req GET /b/k1)" = "200 11" ]; ck "the bucket answers again after the window" $?
assert_partition_off >/dev/null 2>&1; ck "assert_partition_off after a window" $?

gate_hold DELETE 1
( req DELETE /b/late > "$T/late.out" 2>&1 ) & HP=$!
for _ in $(seq 1 50); do [ "$(gate_held)" = 1 ] && break; sleep 0.1; done
[ "$(gate_held)" = 1 ]; ck "a held DELETE is parked (held 1)" $?
sleep 0.5; [ ! -s "$T/late.out" ]; ck "the held DELETE has not reached the server (no answer yet)" $?
[ "$(req GET /b/other)" = "200 14" ]; ck "other requests pass while one is held" $?
gate_release; wait "$HP"; [ "$(cat "$T/late.out")" = "204 0" ]; ck "a released DELETE completes late" $?
[ "$(gate_held)" = 0 ]; ck "nothing held after the release" $?

# a second gate for one host of a two-host cell: its partition leaves the main gate alone
gate_up a; ck "gate_up a" $?
case "$LUNIX_EXIT2_GATE_A_ENDPOINT" in http://127.0.0.1:*) true ;; *) false ;; esac; ck "gate a has its own endpoint" $?
EP_MAIN=$LUNIX_S3_TEST_ENDPOINT
LUNIX_S3_TEST_ENDPOINT=$LUNIX_EXIT2_GATE_A_ENDPOINT req GET /b/k1 >/dev/null; ck "a request through gate a" $?
GATE_NAME=a bucket_partition on
LUNIX_S3_TEST_ENDPOINT=$LUNIX_EXIT2_GATE_A_ENDPOINT req GET /b/k1 >/dev/null 2>&1; nck "gate a partitioned: no answer" $?
LUNIX_S3_TEST_ENDPOINT=$EP_MAIN req GET /b/k1 >/dev/null 2>&1; ck "the main gate is not partitioned by gate a" $?
GATE_NAME=a bucket_partition off
GATE_NAME=a gate_ctl counts | jq -e '.methods.GET >= 1' >/dev/null; ck "gate a counts its own requests" $?
# a hold with a method list and a target match: only the matching request is parked
gate_hold POST,DELETE 1 delete
LUNIX_S3_TEST_ENDPOINT=$EP_MAIN req POST /b/other >/dev/null; ck "a POST that does not match the target passes" $?
( LUNIX_S3_TEST_ENDPOINT=$EP_MAIN req POST "/b?delete" > "$T/post.out" 2>&1 ) & HP2=$!
for _ in $(seq 1 50); do [ "$(gate_held)" = 1 ] && break; sleep 0.1; done
[ "$(gate_held)" = 1 ]; ck "a POST ?delete is parked by the match" $?
gate_release; wait "$HP2"; [ "$(cat "$T/post.out")" = "200 4" ]; ck "the parked POST completes after the release" $?

# ranged GETs are counted apart (X4 asserts the run read the bucket with ranged GETs)
request_counts_reset
REQ_RANGE="bytes=0-4" req GET /b/ranged >/dev/null; req GET /b/plain >/dev/null; REQ_RANGE="bytes=5-9" req HEAD /b/k1 >/dev/null
request_counts | jq -e '.ranged_get == 1 and .methods.GET == 2' >/dev/null; ck "request_counts: one ranged GET of two, a ranged HEAD is not counted" $?
request_counts_reset; request_counts | jq -e '.ranged_get == 0' >/dev/null; ck "request_counts_reset zeroes the ranged counter" $?

# ---- the pure checks of the device cells (devlib.sh) ----------------------------------------------------------------------
printf '1000\n5000\n3000\n' > "$T/store"
x4_store_ok "$T/store" 5000; ck "x4_store_ok: a store at the bound is green" $?
x4_store_ok "$T/store" 4999 2>/dev/null; nck "x4_store_ok: a bound below the observed store is red (the sampler negative control)" $?
: > "$T/store"; x4_store_ok "$T/store" 5000 2>/dev/null; nck "x4_store_ok: no samples is red" $?
printf '0\n0\n' > "$T/store"; x4_store_ok "$T/store" 5000 2>/dev/null; nck "x4_store_ok: only zero samples is red (a vacuous sampler)" $?
[ "$(x4_bound 4 3 2)" = $((9 + (1 << 30))) ]; ck "x4_bound is cache_max + headroom + journal + 1 GiB" $?
printf '0,5,1,4096,8192\n10,1,0,65536,0\n5,1,2,4096,4096\nbad line\n7,1,1,512,100\n' > "$T/iops.log"
x4_trace_csv "$T/iops.log" > "$T/trace.csv"
[ "$(head -1 "$T/trace.csv")" = "t_ns,op,offset,len" ] && [ "$(sed -n 2p "$T/trace.csv")" = "0,W,8192,4096" ] && [ "$(sed -n 3p "$T/trace.csv")" = "7000000,W,100,512" ] && [ "$(sed -n 4p "$T/trace.csv")" = "10000000,R,0,65536" ] && [ "$(wc -l < "$T/trace.csv")" = 4 ]
ck "x4_trace_csv: sorted by time, R/W, trims and bad lines dropped" $?
printf 'fio version 3 iolog\n8 /dev/x add\n13709 /dev/x open\n2000 /dev/x write 0 1024\n100 /dev/x read 4096 512\n79 /dev/x close\n' > "$T/io.iolog"; echo "1000000000 4000" > "$T/io.iolog.base"
x4_trace_csv "$T/io.iolog" > "$T/trace2.csv"
[ "$(sed -n 2p "$T/trace2.csv")" = "1000100000,R,4096,512" ] && [ "$(sed -n 3p "$T/trace2.csv")" = "1002000000,W,0,1024" ] && [ "$(wc -l < "$T/trace2.csv")" = 3 ]
ck "x4_trace_csv: an iolog keeps its own times and directions, add/open/close lines dropped" $?
printf 'a.b\nc.d\ne.f\n' > "$T/want"; printf 'a.b\nc.d\ne.f\n' > "$T/got"
hitset_check "$T/want" "$T/got" 2>/dev/null; ck "hitset_check: equal sets" $?
printf 'a.b\ne.f\n' > "$T/got"; hitset_check "$T/want" "$T/got" 2>/dev/null; nck "hitset_check: a point that was not executed is red" $?
printf 'a.b\nc.d\ne.f\nx.y\n' > "$T/got"; hitset_check "$T/want" "$T/got" 2>/dev/null; nck "hitset_check: an extra executed point is red" $?
: > "$T/want"; : > "$T/got"; hitset_check "$T/want" "$T/got" 2>/dev/null; nck "hitset_check: two empty sets are red" $?

# the sweep's attempts, with faked counts
SW="$T/sweep"; mkdir -p "$SW"
ALL_SCN="normal late long"
counts() { local s; for s in $ALL_SCN; do echo "pt.a $1" > "$SW/counts.$s"; echo "backendadd.x $1" >> "$SW/counts.$s"; shift; done; }
plan_is() { local got; got=$( (sweep_plan "$SW" "${3:-pt.a}" "$ALL_SCN" || echo "status $?") | tr '\n' ';'); [ "$got" = "$1" ]; ck "sweep_plan: $2 (got $got)" $?; }
counts 40 12 499; plan_is "normal 40 20;normal 40 10;long 499 125;normal 40 1;" "middle, quarter, the other highest at a quarter, hit 1: in order, 4"
counts 1 38 499; plan_is "late 38 19;late 38 10;long 499 125;late 38 1;" "the first scenario with a count of 8 or more, not the first that reached the point"
counts 8 0 499; plan_is "normal 8 4;normal 8 2;long 499 125;normal 8 1;" "a count of 8 is enough for the first scenario"
counts 7 8 499; plan_is "late 8 4;late 8 2;long 499 125;late 8 1;" "a count of 7 is not"
counts 2 0 6; plan_is "long 6 3;long 6 2;normal 2 1;long 6 1;" "no count of 8: the highest count"
counts 2 1 2; plan_is "normal 2 1;long 2 1;" "the first of equals; the same scenario and hit once"
counts 40 0 0; plan_is "normal 40 20;normal 40 10;normal 40 1;" "one scenario only"
counts 4 0 0; plan_is "normal 4 2;normal 4 1;" "a quarter that is hit 1 is not tried twice"
counts 1 0 0; plan_is "normal 1 1;" "a count of 1 only"
counts 0 0 0; plan_is "status 1;" "no scenario executed the point"
counts 100 40 100; plan_is "late 40 20;late 40 10;late 40 1;" "a backendadd point counts only the late scenario" backendadd.x
# sweep_point of x1c.sh with a faked x_iter: STATUSES holds the status of each run in turn, STOP the run that sets X_STOP
eval "$(sed -n '/^sweep_point() {/,/^}/p' "$here/x1c.sh")"
PLAN=$'normal 40 20\nnormal 40 10\nlong 499 125\nnormal 40 1'
sweep_case() { # STATUSES [STOP]: prints the runs, then the retries, executed and unreached points
  ( OUT=$SW; SEED_BASE=100; X_RETRIES=0; X_STOP=0; st=($1); run=0; stop=${2:-0}
    : > "$SW/executed.txt"; : > "$SW/unreached.txt"; : > "$SW/runs"; : > "$SW/said"
    say() { echo "$*" >> "$SW/said"; }
    x_iter() { echo "$1 $SCN $5 $6" >> "$SW/runs"; I_STATUS=${st[$run]:-toomany}; run=$((run + 1)); [ "$run" != "$stop" ] || X_STOP=1; }
    sweep_point 3 pt.a "$PLAN"
    echo "runs=$(tr '\n' ';' < "$SW/runs") retries=$X_RETRIES said=$(grep -c '^- retry ' "$SW/said") executed=$(cat "$SW/executed.txt") unreached=$(cat "$SW/unreached.txt")" )
}
sweep_is() { local got; got=$(sweep_case "$2" "${4:-}"); [ "$got" = "$1" ]; ck "sweep_point: $3 (got $got)" $?; }
R0="p3-pt_a normal pt.a:20 103;"; R1="p3-pt_a-r1 normal pt.a:10 103;"; R2="p3-pt_a-r2 long pt.a:125 103;"; R3="p3-pt_a-r3 normal pt.a:1 103;"
sweep_is "runs=$R0 retries=0 said=0 executed=pt.a unreached=" "pass" "a pass runs once"
sweep_is "runs=$R0 retries=0 said=0 executed= unreached=" "fail" "a red run is not retried and not executed"
sweep_is "runs=$R0$R1$R2 retries=2 said=2 executed=pt.a unreached=" "unreached unreached pass" "a pass of a later attempt counts, the retries are printed and counted"
sweep_is "runs=$R0$R1 retries=1 said=1 executed= unreached=" "unreached fail" "a red retry ends the attempts"
sweep_is "runs=$R0$R1$R2$R3 retries=3 said=3 executed= unreached=pt.a" "unreached unreached unreached unreached" "unreached by all attempts is unreached, not a pass"
sweep_is "runs=$R0 retries=0 said=0 executed= unreached=pt.a" "unreached" "X_STOP ends the attempts" 1

# what the kernel log does not show: an ENOSPC of a fio job, a publisher that stopped
EN="$T/enospc"; mkdir -p "$EN"
x4_no_enospc "$EN" >/dev/null; nck "x4_no_enospc: no fio output is red" $?
printf '{ "jobs" : [ { "error" : 0 } ], "x" : 2800 }\n' > "$EN/fio-write.json"; : > "$EN/fio-write.stdout"
x4_no_enospc "$EN" >/dev/null; ck "x4_no_enospc: clean fio output is green" $?
printf '{ "jobs" : [ { "error" : 28,\n' > "$EN/fio-verify1.json"
x4_no_enospc "$EN" >/dev/null; nck "x4_no_enospc: a job error of 28 is red" $?
rm "$EN/fio-verify1.json"; echo 'fio: io_u error on file /dev/x: No space left on device: write offset=0, buflen=4096' > "$EN/fio-rewrite.stdout"
x4_no_enospc "$EN" >/dev/null; nck "x4_no_enospc: the ENOSPC message of a fio without a report is red" $?
x4_publication_alive "$EN" >/dev/null; nck "x4_publication_alive: no daemon log is red" $?
echo '1 INFO lunix_sync::publish: published' > "$EN/lunixd.s1.1.log"
x4_publication_alive "$EN" >/dev/null; ck "x4_publication_alive: a log without the line is green" $?
echo '2 ERROR lunix_sync::publish: publication stopped reason=local' > "$EN/lunixd.s1.2.log"
x4_publication_alive "$EN" >/dev/null; nck "x4_publication_alive: a 'publication stopped' line in any daemon log is red" $?
CL=$(mktemp)
printf 'complete         no\nlost             0\n' > "$CL"; compare_ok "$CL"; nck "compare_ok: no complete compare is red" $?
printf 'complete         yes\nlost             0\n' >> "$CL"; compare_ok "$CL"; ck "compare_ok: a complete compare without a loss is green" $?
printf 'complete         yes\nlost             2\n' >> "$CL"; compare_ok "$CL"; nck "compare_ok: a lost object is red" $?
rm -f "$CL"; compare_ok "$CL"; nck "compare_ok: no log is red" $?
for fn in 'x4_no_enospc "$OUT/raw"' 'x4_publication_alive "$OUT"'; do
  grep -qF "why=\$($fn); ex \$? " "$here/x4.sh"; ck "x4.sh judges ${fn%% *}" $?
done

# the cache cap of a scenario: twice the load, never below the minimum
[ "$(dev_cap_for $((2 << 30)) $((1 << 30)))" = $((4 << 30)) ] && [ "$(dev_cap_for $((256 << 20)) $((1 << 30)))" = $((1 << 30)) ]; ck "dev_cap_for: twice the load, at least the minimum" $?

# ---- the trap path: a failed, wedged or terminated cell leaves no daemon, no supervisor, no attached volume --------------
# (a fake supervised daemon and a fake CLI; the real cells run as root and also unmount and delete devices)
for mode in wedged fail term noclean ok; do
  TD="$T/trap-$mode"; mkdir -p "$TD"
  bash "$here/fakes/trapcell.sh" "$mode" "$TD" > "$TD/stdout" 2> "$TD/stderr"; trc=$?
  read -r sp dp < "$TD/pids" 2>/dev/null
  if [ "$mode" = noclean ]; then
    # the negative control: without the cleanup the daemon and the supervisor survive, the check below sees them
    { [ -n "${dp:-}" ] && kill -0 "$dp" 2>/dev/null; }; ck "trap path negative control: the daemon is left alive without the cleanup" $?
    [ -n "${sp:-}" ] && kill -TERM "$sp" 2>/dev/null; [ -n "${dp:-}" ] && kill -TERM "$dp" 2>/dev/null
    continue
  fi
  case "$mode" in wedged) want=9 ;; fail) want=1 ;; term) want=143 ;; ok) want=0 ;; esac
  [ "$trc" = "$want" ]; ck "trap path ($mode): the cell exits with $want (got $trc)" $?
  [ -n "${dp:-}" ] && ! kill -0 "$dp" 2>/dev/null; ck "trap path ($mode): the daemon PID is gone" $?
  [ -n "${sp:-}" ] && ! kill -0 "$sp" 2>/dev/null; ck "trap path ($mode): the supervisor PID is gone" $?
  [ -e "$TD/st/sup.stop" ]; ck "trap path ($mode): sup.stop was written" $?
  grep -q '^detach v --no-wait$' "$TD/cli.log" && [ ! -e "$TD/fakedev" ]; ck "trap path ($mode): the volume was detached with --no-wait" $?
  grep -q 'left: nothing' "$TD/out/selfclean.log"; ck "trap path ($mode): nothing is left" $?
  grep -q "^CELL-END rc=$want left:nothing$" "$TD/stdout"; ck "trap path ($mode): the last line names the exit status" $?
  # a red cell keeps its evidence (moved volume directory and bucket prefix, copied state and output), prints the path; a green cell keeps none
  ev=$(ls -d "$TD"/spike/evidence-trapcell-* 2>/dev/null | head -1)
  if [ "$mode" = ok ]; then
    [ -z "$ev" ] && ! grep -q EVIDENCE-KEPT "$TD/stdout"; ck "evidence ($mode): a green cell keeps none" $?
  else
    [ -n "$ev" ] && [ -f "$ev/vols/v/volume.dat" ] && [ -f "$ev/bucket-prefix/obj" ] && [ -f "$ev/state/s.db" ] && [ -f "$ev/out/raw/fsck-t.json" ] && [ -f "$ev/out/lunixd.log" ]; ck "evidence ($mode): volume dir, state, bucket prefix, fsck json and logs are kept" $?
    grep -q "^EVIDENCE-KEPT: $ev\$" "$TD/stdout"; ck "evidence ($mode): the path is printed" $?
    [ ! -e "$TD/x2" ]; ck "evidence ($mode): the run's own directory is removed, the evidence is outside it" $?
  fi
done

# a restarted daemon that did not recover the volume: the cell attaches it again with --reclaim before any I/O
for mode in recovered notrec notrec_fail plainwait notrec_add notrec_nourl notrec_attached firstattach firstattach_done; do
  RD="$T/rec-$mode"; mkdir -p "$RD"
  res=$(bash "$here/fakes/recovercell.sh" "$mode" "$RD" 2>/dev/null | tail -1)
  case "$mode" in
    recovered) want="rc=0 dev=no" ;;
    notrec) want="rc=2 dev=yes" ;;
    notrec_fail) want="rc=3 dev=no" ;;
    plainwait) want="rc=2 dev=no" ;;
    notrec_add) want="rc=2 dev=yes" ;;
    notrec_nourl) want="rc=3 dev=no" ;;   # a volume without a backend takes no --reclaim: the add must be finished first
    notrec_attached) want="rc=2 dev=yes" ;;
    firstattach) want="rc=0 dev=no" ;;      # the crash fired in the first attach: nothing to recover, no wait for a log line
    firstattach_done) want="rc=1 dev=no" ;; # negative control: the crashed daemon had finished its attach, so a missing line is a failure
  esac
  [ "$res" = "$want" ]; ck "restart path ($mode): $want (got $res)" $?
  case "$mode" in
    notrec) grep -q '^attach v --queues 2 --reclaim$' "$RD/cli.log"; ck "restart path (notrec): attach --reclaim with the queue count" $? ;;
    recovered) ! grep -q '^attach ' "$RD/cli.log" 2>/dev/null; ck "restart path (recovered): no attach" $? ;;
    notrec_attached) ! grep -q '^attach ' "$RD/cli.log" 2>/dev/null; ck "restart path (volume already has its device): no second attach" $? ;;
    firstattach) ! grep -q '^attach ' "$RD/cli.log" 2>/dev/null; ck "restart path (first attach crashed): the harness attaches nothing here" $? ;;
    notrec_add) [ "$(grep -n '^backend add v ' "$RD/cli.log" | head -1 | cut -d: -f1)" -lt "$(grep -n '^attach v ' "$RD/cli.log" | tail -1 | cut -d: -f1)" ]; ck "restart path (notrec_add): the add is repeated before the attach" $? ;;
  esac
done
# (plainwait is the negative control: the plain wait of the old harness returns 2 and leaves the volume without a device,
# the state in which every I/O to the ublk device blocked)

# a guarded step that does not return: W9 is recorded, the volume is attached again (or the daemon stopped and the devices
# deleted) and the cell exits with 9 through the self-clean; a quick step passes
for mode in guard guardforce guardok; do
  TD="$T/guard-$mode"; mkdir -p "$TD"
  bash "$here/fakes/trapcell.sh" "$mode" "$TD" > "$TD/stdout" 2> "$TD/stderr"; trc=$?
  read -r sp dp < "$TD/pids" 2>/dev/null
  if [ "$mode" = guardok ]; then
    [ "$trc" = 0 ] && [ ! -e "$TD/out/w9.flag" ]; ck "guard (quick step): no W9, exit 0 (got $trc)" $?
    continue
  fi
  [ "$trc" = 9 ]; ck "guard ($mode): the cell exits with 9 (got $trc)" $?
  ! grep -q 'NOT REACHED' "$TD/stdout"; ck "guard ($mode): the cell did not go on after W9" $?
  [ -s "$TD/out/w9.flag" ] && grep -q 'W9' "$TD/out/WEDGED"; ck "guard ($mode): W9 flag and WEDGED marker written" $?
  grep -q '"cell":"w9/x1c-pN-fake"' "$TD/out/results.jsonl" 2>/dev/null; ck "guard ($mode): W9 recorded for the point" $?
  [ -n "${dp:-}" ] && ! kill -0 "$dp" 2>/dev/null && [ -n "${sp:-}" ] && ! kill -0 "$sp" 2>/dev/null; ck "guard ($mode): daemon and supervisor are gone" $?
  [ ! -e "$TD/stuck" ]; ck "guard ($mode): the stuck step was released" $?
  grep -q 'left: nothing' "$TD/out/selfclean.log"; ck "guard ($mode): nothing is left" $?
  case "$mode" in
    guard) grep -q '^attach v --queues 2 --reclaim$' "$TD/cli.log"; ck "guard (guard): the volume was attached again with --reclaim" $? ;;
    guardforce) grep -q '^delete: daemon gone$' "$TD/cli.log"; ck "guard (guardforce): the devices were deleted only after the daemon stopped" $? ;;
  esac
done

# the local fsck: warnings of the allowed set pass (map_pack_remote among them), any error finding fails, so does a warning
# outside the set or a report that cannot be read; an injected error code turns it red
ORPHAN_CODES="orphan crash_leftover leftover bucket_orphan"
mkreport() { printf '{"findings":[%s]}\n' "$1" > "$T/fsck.json"; }
okw=$(dev_local_fsck_allowed)
mkreport '{"code":"map_pack_remote","severity":"warning"},{"code":"orphan","severity":"warning"},{"code":"x","severity":"note"}'
[ -z "$(dev_fsck_bad "$T/fsck.json" "$okw")" ]; ck "local fsck: map_pack_remote, an orphan warning and a note are green" $?
mkreport '{"code":"map_pack_remote","severity":"warning"},{"code":"map_node_missing","severity":"error"}'
[ "$(dev_fsck_bad "$T/fsck.json" "$okw")" = map_node_missing ]; ck "local fsck: an injected error code is red (the negative control)" $?
mkreport '{"code":"map_pack_remote","severity":"error"}'
[ "$(dev_fsck_bad "$T/fsck.json" "$okw")" = map_pack_remote ]; ck "local fsck: an error finding fails even with an allowed code" $?
mkreport '{"code":"segment_unreferenced","severity":"warning"}'
[ "$(dev_fsck_bad "$T/fsck.json" "$okw")" = segment_unreferenced ]; ck "local fsck: a warning outside the set is red" $?
printf 'not json' > "$T/fsck.json"; [ "$(dev_fsck_bad "$T/fsck.json" "$okw")" = unreadable ]; ck "local fsck: an unreadable report is red" $?
# through lunix_fsck itself (a fake fsck binary: exit 1 and a report)
printf '#!/bin/bash\ncat "$FAKE_FSCK_JSON"; exit "${FAKE_FSCK_RC:-1}"\n' > "$T/fakefsck.sh"; chmod +x "$T/fakefsck.sh"
lf() { ( OUT="$T/fsckout"; mkdir -p "$OUT/raw"; CUR_MODE=integrity; LUNIX="$here/fakes/fakelunix.sh"; SOCK=x
         export FAKE_LOG="$T/fsck-cli.log" FAKE_DEV="$T/nodev" LUNIX_FSCK="$T/fakefsck.sh" FAKE_FSCK_JSON="$T/fsck2.json"; lunix_fsck v "$1" ) 2>/dev/null; }
printf '{"findings":[{"code":"map_pack_remote","severity":"warning"}]}\n' > "$T/fsck2.json"; lf t1; ck "lunix_fsck: exit 1 with map_pack_remote only is green" $?
printf '{"findings":[{"code":"map_pack_remote","severity":"warning"},{"code":"map_node_missing","severity":"error"}]}\n' > "$T/fsck2.json"; lf t2; nck "lunix_fsck: exit 1 with an injected error code is red" $?
FAKE_FSCK_RC=2 lf t3; nck "lunix_fsck: exit 2 is red" $?

# the shared fail-closed filter of tests/exit/lib.sh (the phase 1 cells and cell_end use it): its own lunix_fsck, taken from a
# fresh shell that sources only lib.sh (devlib.sh overrides lunix_fsck above). Red with an injected unknown warning code, an
# injected error (also with an allowed code) and garbage json; green with allowed warnings and notes only.
sf() { ( . "$here/../exit/lib.sh" >/dev/null 2>&1; OUT="$T/sfout"; mkdir -p "$OUT/raw"; CUR_MODE=integrity; LUNIX="$here/fakes/fakelunix.sh"; SOCK=x
         export FAKE_LOG="$T/sf-cli.log" FAKE_DEV="$T/nodev" LUNIX_FSCK="$T/fakefsck.sh" FAKE_FSCK_JSON="$T/sf.json"; ORPHAN_CODES="orphan crash_leftover leftover"; lunix_fsck v "$1" ) 2>/dev/null; }
printf '{"findings":[{"code":"orphan","severity":"warning"},{"code":"x","severity":"note"}]}\n' > "$T/sf.json"; sf s1; ck "shared lunix_fsck: allowed warning and a note are green" $?
printf '{"findings":[{"code":"orphan","severity":"warning"},{"code":"made_up_warning","severity":"warning"}]}\n' > "$T/sf.json"; sf s2; nck "shared lunix_fsck: an injected unknown warning code is red" $?
printf '{"findings":[{"code":"map_node_missing","severity":"error"}]}\n' > "$T/sf.json"; sf s3; nck "shared lunix_fsck: an injected error is red" $?
printf '{"findings":[{"code":"orphan","severity":"error"}]}\n' > "$T/sf.json"; sf s4; nck "shared lunix_fsck: an error with an allowed code is red" $?
printf 'not json' > "$T/sf.json"; sf s5; nck "shared lunix_fsck: garbage json is red" $?
printf '{"nofindings":1}\n' > "$T/sf.json"; sf s6; nck "shared lunix_fsck: a report without findings is red" $?

# the condemned-list writer of the doctored restarts: crc32c check value, envelope length and checksum
python3 -I "$here/condemned.py" --selftest > "$T/cond.out"; [ "$(cat "$T/cond.out")" = ok ]; ck "condemned.py: crc32c check value and envelope" $?
python3 -I "$here/condemned.py" "$T/cond.bin" 00000200000000ee 4096; [ "$(wc -c < "$T/cond.bin")" = 49 ]; ck "condemned.py: a one-entry list is 49 bytes" $?
python3 -I "$here/condemned.py" "$T/cond.bin" 00000200000000ee 0 2>/dev/null; nck "condemned.py: a zero byte count is refused" $?

# the exemption file of the sweep: phase 1 points only, every line with the M15 justification and a report file that exists
grep -v '^#' "$here/x1c-exempt.txt" | awk 'NF && !/^[a-z0-9_.]+ swept as root in M15 \(bench\/phase1\/exit\/[A-Za-z0-9._-]+\.md\)$/' | grep -q .; nck "x1c-exempt.txt: every line carries the M15 justification" $?
[ -s "$here/../../bench/phase1/exit/crashpoints-table.md" ]; ck "x1c-exempt.txt: the cited M15 report file exists" $?
ex_bad=$(grep -v '^#' "$here/x1c-exempt.txt" | awk 'NF{print $1}' | sort | comm -23 - <(awk -F'|' 'NR>2{gsub(/ /,"",$2); if ($2 != "") print $2}' "$here/../../bench/phase1/exit/crashpoints-table.md" | sort) | wc -l)
[ "$ex_bad" = 0 ]; ck "x1c-exempt.txt: every exempt point is a phase 1 point of the M15 table" $?
printf 'a.b swept as root in M15 (bench/phase1/exit/x.md)\nc.d no reason\n' | awk 'NF && !/^[a-z0-9_.]+ swept as root in M15 \(bench\/phase1\/exit\/[A-Za-z0-9._-]+\.md\)$/' | grep -q .; ck "the exemption justification check turns a line without it red" $?
# the chain-tip sampler records no tip of 0 (a restarted daemon reports none until it read the chain)
declare -F bucket_chain_tip >/dev/null; ck "bucket_chain_tip is defined" $?
grep -q '\[ "\$t" != 0 \]' "$here/lib2.sh"; ck "chain_tip_sampler skips a tip of 0" $?

# ---- the chain-tip sampler and the asserts --------------------------------------------------------------------------
printf '1 5\n2 5\n3 7\n' > "$T/tips"; chain_tip_monotonic "$T/tips"; ck "chain_tip_monotonic accepts a rising tip" $?
printf '1 5\n2 7\n3 6\n' > "$T/tips"; chain_tip_monotonic "$T/tips"; nck "chain_tip_monotonic sees a tip that went back" $?
: > "$T/tips"; chain_tip_monotonic "$T/tips" 2>/dev/null; nck "chain_tip_monotonic: no samples is a failure" $?
printf 'test backendadd_minio ... ok\ntest result: ok. 1 passed; 0 failed\n' > "$T/a.log"; assert_ran backendadd_minio "$T/a.log" >/dev/null; ck "assert_ran: ran" $?
printf 'SKIPPED backendadd_minio: x\ntest backendadd_minio ... ok\ntest result: ok. 1 passed; 0 failed\n' > "$T/a.log"; assert_ran backendadd_minio "$T/a.log" >/dev/null; nck "assert_ran: SKIPPED turns it red" $?
printf 'test x ... FAILED\ntest result: FAILED. 0 passed; 1 failed\n' > "$T/a.log"; assert_ran x "$T/a.log" >/dev/null; nck "assert_ran: a failed test is red" $?
printf 'running 0 tests\ntest result: ok. 0 passed; 0 failed\n' > "$T/a.log"; assert_ran x "$T/a.log" >/dev/null; nck "assert_ran: a test that never ran is red" $?
assert_count "20 of 20" 20 20 >/dev/null; ck "assert_count 20 of 20" $?
assert_count "19 of 20" 19 20 >/dev/null; nck "19 of 20 is red" $?
assert_ratio_le r 14 10 1.5 >/dev/null; ck "ratio 1.4 <= 1.5" $?
assert_ratio_le r 16 10 1.5 >/dev/null; nck "an oversized ratio 1.6 is red" $?
assert_ratio_le r 5 0 1.5 >/dev/null; nck "a ratio with no base is red" $?

# ---- the prefix-writer and its verifier ------------------------------------------------------------------------------
PW="$here/prefixwriter.py"; VP="$here/verify_prefix.py"
python3 -I "$PW" "$T/p.dat" "$T/p.ack" --interval-ms 5 --max 30 --seed 9; ck "prefixwriter writes 30 records" $?
[ "$(wc -c < "$T/p.dat")" = $((30 * 64)) ]; ck "30 records of 64 bytes" $?
python3 -I "$VP" "$T/p.dat" "$T/p.ack" --seed 9 >/dev/null; ck "verify_prefix: a clean file" $?
python3 -I "$VP" "$T/p.dat" "$T/p.ack" --seed 8 >/dev/null 2>&1; nck "a broken prefix check: the wrong seed" $?
# a crash of the daemon after the attach of the import: the watcher attaches the volume again with --reclaim and the credential, the
# blocked step goes on (no W9) and the crash is in sup-exits.log (the import check counts it as reached); the mutant without the
# watcher is bounded by the guard (W9, exit 9)
for mode in latecrash latecrash_nowatch; do
  TD="$T/late-$mode"; mkdir -p "$TD"
  bash "$here/fakes/trapcell.sh" "$mode" "$TD" > "$TD/stdout" 2> "$TD/stderr"; trc=$?
  if [ "$mode" = latecrash ]; then
    [ "$trc" = 0 ] && grep -q '^LATE-OK$' "$TD/stdout" && [ ! -e "$TD/out/w9.flag" ]; ck "late crash: the blocked step goes on after the reattach, no W9 (rc $trc)" $?
    grep -q '^attach v --queues 2 --reclaim --key-file k --credential-mode integrity$' "$TD/cli.log"; ck "late crash: attach --reclaim with the credential" $?
    awk '$2 == 137 {c++} END {exit !(c == 1)}' "$TD/out/sup-exits.log"; ck "late crash: the exit is recorded (reached)" $?
  else
    [ "$trc" = 9 ] && ! grep -q '^LATE-OK$' "$TD/stdout" && [ -s "$TD/out/w9.flag" ]; ck "late crash without the watcher (mutant) is red, bounded by its guard (W9, exit $trc)" $?
  fi
done
# the import check itself (x_import_check of x1c.sh with a fake daemon and CLI) with a crash at each of its boundaries: it
# completes, counts the crash as reached and leaves no daemon; the cell dying in it is cleaned up with the credential
for mode in none import attach-during attach-after before-mount during-read before-detach during-detach; do
  TD="$T/imp-$mode"; mkdir -p "$TD"
  timeout -k 10 150 bash "$here/fakes/importcell.sh" "$mode" "$TD" > "$TD/stdout" 2> "$TD/stderr"; trc=$?
  reached=1; [ "$mode" != none ] || reached=0
  [ "$trc" = 0 ] && grep -q "^IMPORT rc=0 reached=$reached sup=gone\$" "$TD/stdout" && [ ! -e "$TD/out/w9.flag" ]; r=$?
  ck "import check ($mode): completed, reached=$reached, no W9 (rc $trc: $(grep '^IMPORT' "$TD/stdout"))" "$r"
  dp=$(cat "$TD/st/daemon.pid" 2>/dev/null); [ -n "$dp" ] && ! kill -0 "$dp" 2>/dev/null; ck "import check ($mode): no daemon is left" $?
  [ "$mode" = none ] || { [ -e "$TD/fired" ]; ck "import check ($mode): the crash fired" $?; }
done
TD="$T/imp-selfclean"; mkdir -p "$TD"
timeout -k 10 150 bash "$here/fakes/importcell.sh" selfclean "$TD" > "$TD/stdout" 2> "$TD/stderr"; trc=$?
[ "$trc" = 1 ] && grep -q '^reattach: v attached again$' "$TD/out/selfclean.log" && grep -q '^attach v --queues 2 --reclaim --key-file .*/vol.key --credential-mode integrity$' "$TD/cli.log"; ck "self-clean of an imported volume: attached again with the credential (rc $trc)" $?
grep -q 'left: nothing' "$TD/out/selfclean.log"; ck "self-clean of an imported volume: nothing is left" $?

# a stop against a supervisor in its restart gap: the daemon that starts afterwards is stopped too
TD="$T/stopgap"; mkdir -p "$TD"
timeout -k 10 150 bash "$here/fakes/trapcell.sh" stopgap "$TD" > "$TD/stdout" 2> "$TD/stderr"
read -r sp _ < "$TD/pids" 2>/dev/null
gap=$(grep '^GAP ' "$TD/stdout"); new=${gap##*new=}; old=${gap#*old=}; old=${old%% *}
case "$gap" in "GAP rc=0 "*) [ -n "$new" ] && [ "$new" != "$old" ] ;; *) false ;; esac; ck "stop in the restart gap: stop_lunixd succeeds after a new daemon started ($gap)" $?
[ -e "$TD/in-gap" ] && ! kill -0 "$new" 2>/dev/null && ! kill -0 "$sp" 2>/dev/null; ck "stop in the restart gap: daemon and supervisor are gone" $?
awk 'END {exit !(NR == 2 && $2 == 0)}' "$TD/out/sup-exits.log"; ck "stop in the restart gap: the new daemon ended by the TERM, status 0" $?
# (only a red run leaves them: exact PIDs of this test)
for p in "${new:-}" "$(cat "$TD/st/daemon.pid" 2>/dev/null)"; do [ -z "$p" ] || kill -TERM "$p" 2>/dev/null; done
# the exits of the import check: only the armed ones, each a SIGKILL
OUT="$T/exits"; mkdir -p "$OUT"
printf '1 137 a\n' > "$OUT/sup-exits.log"; dev_exits_judge 1 >/dev/null; ck "exits: one armed SIGKILL passes" $?
dev_exits_judge 0 >/dev/null; nck "exits: an exit that was not armed fails" $?
printf '1 137 a\n2 137 b\n' > "$OUT/sup-exits.log"; dev_exits_judge 1 >/dev/null; nck "exits: an extra exit fails" $?
printf '1 1 a\n' > "$OUT/sup-exits.log"; dev_exits_judge 1 >/dev/null; nck "exits: a status other than SIGKILL fails" $?
printf '1 0 a\n' > "$OUT/sup-exits.log"; dev_exits_judge 0 >/dev/null; ck "exits: a clean exit is no failure" $?
unset OUT
# every guard of devlib.sh is in place: the functions it wraps are defined before dev_wrap runs (the defect: two were not)
wr=$(bash -c '. "$1/../exit/lib.sh"; . "$1/../exit/crashlib.sh"; . "$1/lib2.sh"; . "$1/devlib.sh"; for f in mkfs_fs mount_fs umount_fs guest_fsck wl_finish wl_start dev_tree_sha dev_prefix_check; do declare -F "_dl_orig_$f" >/dev/null || echo "$f"; done' _ "$here" 2>/dev/null)
[ -z "$wr" ]; ck "dev_wrap: every guarded step is wrapped (unwrapped: ${wr:-none})" $?

head -c $((20 * 64 + 17)) "$T/p.dat" > "$T/torn.dat"; python3 -I "$VP" "$T/torn.dat" "$T/p.ack" --seed 9 >/dev/null; ck "a torn last append is tolerated" $?
cp "$T/p.dat" "$T/hole.dat"; printf '\0%.0s' $(seq 1 64) | dd of="$T/hole.dat" bs=1 seek=$((10 * 64)) conv=notrunc 2>/dev/null
python3 -I "$VP" "$T/hole.dat" "$T/p.ack" --seed 9 >/dev/null 2>&1; nck "a hole in the records" $?
cp "$T/p.dat" "$T/flip.dat"; printf 'Z' | dd of="$T/flip.dat" bs=1 seek=$((12 * 64 + 30)) conv=notrunc 2>/dev/null
python3 -I "$VP" "$T/flip.dat" "$T/p.ack" --seed 9 >/dev/null 2>&1; nck "a flipped byte inside a record" $?
last=$(tail -1 "$T/p.ack" | cut -d' ' -f2)
head -c $((10 * 64)) "$T/p.dat" > "$T/short.dat"
python3 -I "$VP" "$T/short.dat" "$T/p.ack" --seed 9 --cut-ns "$last" --slack-ns 0 >/dev/null 2>&1; nck "acknowledged records lost past the bound" $?
python3 -I "$VP" "$T/short.dat" "$T/p.ack" --seed 9 --cut-ns "$last" --slack-ns 100000000000 >/dev/null 2>&1; ck "records inside the RPO slack may be missing" $?

# ---- the cell record names no host -------------------------------------------------------------------------------------
cell_record selftest "bash tests/exit2/selftest.sh" 42 note=hello > "$T/rec.txt"
grep -q 'kernel: [0-9.]*$' "$T/rec.txt"; ck "cell_record: kernel number without a suffix" $?
grep -q -- '- seed: 42' "$T/rec.txt" && grep -q -- '- requests:' "$T/rec.txt" && grep -q -- '- minio:' "$T/rec.txt"; ck "cell_record has seed, requests, minio" $?
leak=0
for w in "$(hostname)" "$(id -un)" "$HOME" "$T" SENTINEL; do [ -n "$w" ] && grep -qF -- "$w" "$T/rec.txt" && leak=1; done
[ "$leak" = 0 ]; ck "cell_record names no host, user, path or credential" $?
echo "run at $HOME/x on $(hostname)" | scrub | grep -qF "$(hostname)"; [ $? != 0 ]; ck "scrub removes the host name" $?

minio_down; ck "minio_down" $?
[ ! -e "$LUNIX_X2_DIR/minio/minio.env" ]; ck "minio_down removes the env file" $?
# the provider cell X1-D (its own shell: it unsets and exports its own environment)
bash "$here/selftest-x1d.sh"; ck "selftest-x1d.sh" $?
exit "$FAIL"
