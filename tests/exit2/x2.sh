#!/bin/bash
# X2 on MinIO (plan M17): the fencing scenarios F1, F3, F4, F5 (a real SIGSTOP of the owner, a commit PUT parked at its
# gate and sent late; the collector's remote DELETE parked and sent late), F6 and F7 with two hosts and a real clock: A is a
# child process with its own gate (its partition is its own), B is the test process. Each asserts its outcome and the global
# invariants (crates/lunixd/tests/exit2_x2_minio.rs). MinIO is started here and removed with its data at the end; a MinIO
# that cannot start is a failed gate, never a skip.
#
#   tools/remote.sh -m exit2 run bash tests/exit2/x2.sh                                       # smoke counts
#   LUNIX_EXIT2_FULL=1 tools/remote.sh -m exit2 run-detached x2.log bash tests/exit2/x2.sh   # the gate's counts
#
# Environment: LUNIX_X2_CONTROLS_ONLY=1 (the negative controls only), LUNIX_EXIT2_FULL=1, LUNIX_EXIT2_SEED_BASE=n, LUNIX_MINIO_ID (default exit2f). Budget: LUNIX_X2_TIMEOUT s
# (default 7200; the timeout aborts, it never extends).
here="$(cd "$(dirname "$0")" && pwd)"
. "$here/lib2.sh"
REPO="$L2_REPO"; cd "$REPO" || exit 2
l2_cell_env_dir exit2-x2 || exit 2
trap l2_cleanup EXIT INT TERM
R="$LUNIX_X2_DIR/results.md"; : > "$R"; say() { echo "$*" | tee -a "$R"; }
BUDGET=${LUNIX_X2_TIMEOUT:-7200}
say "# X2 on MinIO ($(date -u +%FT%TZ)), full=${LUNIX_EXIT2_FULL:-0}"
disk_guard 20 || exit 2
minio_up || { say "- FAIL blocked: MinIO"; exit 2; }
gate_up || { say "- FAIL blocked: the bucket gate"; exit 2; }
gate_up a || { say "- FAIL blocked: the bucket gate of host A"; exit 2; }
mkdir -p "$LUNIX_X2_DIR/scratch"; export LUNIX_SPIKE_DIR="$LUNIX_X2_DIR/scratch"
disk_sampler_start "$LUNIX_X2_DIR"
export LUNIX_EXIT2_MINIO=1 LUNIX_EXIT2_RUN="x2-$(date +%s)-$$"
[ -n "${LUNIX_EXIT2_SEED_BASE:-}" ] && export LUNIX_EXIT2_SEED_BASE
l2_cargo_test "$LUNIX_X2_DIR/build.log" --no-run --test exit2_x2_minio || { tail -20 "$LUNIX_X2_DIR/build.log" | scrub; say "- FAIL build"; exit 1; }
CARGO_PROFILE_RELEASE_DEBUG=0 cargo build -j "${LUNIX_JOBS:-4}" --release -p lunix-fsck --features crashpoints >> "$LUNIX_X2_DIR/build.log" 2>&1 || { say "- FAIL build lunix-fsck"; exit 1; }

run_tests() { # LOG TIMEOUT test...
  local log=$1 to=$2; shift 2
  CARGO_PROFILE_RELEASE_DEBUG=0 timeout -k 60 "$to" cargo test -j "${LUNIX_JOBS:-4}" --release -p lunixd --features testsupport,crashpoints --test exit2_x2_minio -- --exact "$@" --nocapture --test-threads=1 > "$log" 2>&1
}
# The negative controls first: a cell that cannot go red proves nothing.
CTRL=(minio_x2_control_a_partition_is_one_hosts minio_x2_control_a_lost_commit_turns_the_cell_red minio_x2_control_an_early_steal_turns_f3_red)
run_tests "$LUNIX_X2_DIR/controls.log" 1800 "${CTRL[@]}"; rc=$?
for t in "${CTRL[@]}"; do assert_ran "$t" "$LUNIX_X2_DIR/controls.log" || rc=1; done
[ "$rc" = 0 ] && say "- PASS negative controls on MinIO (3)" || { say "- FAIL negative controls (rc $rc)"; tail -60 "$LUNIX_X2_DIR/controls.log" | scrub; }
assert_partition_off || rc=1
[ "${LUNIX_X2_CONTROLS_ONLY:-0}" = 1 ] && exit "$rc"
request_counts_reset

CELLS=(minio_x2_f1_release_then_attach minio_x2_f3_killed_owner_is_taken_over minio_x2_f4_partitioned_owner_is_stolen_from minio_x2_f5_paused_owner_late_commit_put minio_x2_f5_held_delete_released_late minio_x2_f6_steal_from_a_live_owner minio_x2_f7_simultaneous_attach)
if [ "${LUNIX_EXIT2_FULL:-0}" = 1 ]; then WANT=(10 5 3 3 2 3 50); else WANT=(1 1 1 1 1 1 4); fi
LABELS=(F1 F3 F4 "F5 pause" "F5 held DELETE" F6 F7)
CMD="LUNIX_EXIT2_FULL=${LUNIX_EXIT2_FULL:-0} bash tests/exit2/x2.sh"
t0=$(date +%s); crc=0
for i in "${!CELLS[@]}"; do
  c=${CELLS[$i]}; l=${LABELS[$i]}; ts=$(date +%s)
  run_tests "$LUNIX_X2_DIR/$c.log" "$BUDGET" "$c"; r=$?
  assert_ran "$c" "$LUNIX_X2_DIR/$c.log" || r=1
  got=$(grep -Eo "x2-minio $l: [0-9]+ (iteration|round)" "$LUNIX_X2_DIR/$c.log" | tail -1 | awk '{print $(NF-1)}')
  assert_count "X2 $l iterations" "${got:-0}" "${WANT[$i]}" || r=1
  grep -Eo 'x2-minio .*' "$LUNIX_X2_DIR/$c.log" | scrub | tee -a "$R"
  [ "$r" = 0 ] && say "- PASS X2 $l ($(( $(date +%s) - ts )) s)" || { say "- FAIL X2 $l (exit $r, $(( $(date +%s) - ts )) s)"; tail -50 "$LUNIX_X2_DIR/$c.log" | scrub; crc=1; }
  assert_partition_off || crc=1
done
wall=$(( $(date +%s) - t0 ))
cell_record x2-minio "$CMD" "${LUNIX_EXIT2_SEED_BASE:-0}" "wall_s=$wall" | tee -a "$R" >/dev/null
[ "$L2_FAIL" = 0 ] && [ "$crc" = 0 ] && [ "$rc" = 0 ]
code=$?
cp "$R" "${LUNIX_X2_RESULT:-/dev/null}" 2>/dev/null
exit "$code"
