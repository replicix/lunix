#!/bin/bash
# X1-B (plan M17): the X1 iterations against a real MinIO, no device. The children of exit2_x1 (a work phase, one to three
# attach phases, killed at crash points or by themselves, in half the iterations after a partition window), then destroy
# local, import at the latest commit, fsck --bucket --deep, prefix-consistency at the imported cut_seq, nothing published
# lost, contiguity of the prefix-writer's records, detach and a second import. Clients are lunix_s3::Backend over the
# endpoint of a bucket gate (tcpgate.py), so partitions are real and the gate counts requests per kind.
#
#   tools/remote.sh -m exit2 run bash tests/exit2/x1b.sh                      # smoke (3 iterations; never the gate)
#   LUNIX_EXIT2_FULL=1 tools/remote.sh -m exit2 run-detached x1b.log bash tests/exit2/x1b.sh   # the gate: 100 iterations
#
# MinIO is started here (tools/minio.sh) and removed with its data at the end; a MinIO that cannot start is a failed
# gate ("blocked: docker"), never a skip. Environment: LUNIX_EXIT2_FULL=1, LUNIX_EXIT2_SEED_BASE=n, LUNIX_EXIT2_ITERS=n
# (smoke only), LUNIX_MINIO_ID (default exit2f). Wall-clock budget: 3 hours for the 100 (the script's timeout aborts, it
# does not extend). Disk: MinIO data of one iteration at a time is emptied; the volume directories are removed; the run
# stays far below 40 GiB (asserted by disk_guard before the start and by the record's disk figure at the end).
here="$(cd "$(dirname "$0")" && pwd)"
. "$here/lib2.sh"
REPO="$L2_REPO"; cd "$REPO" || exit 2
l2_cell_env_dir exit2-x1b || exit 2
trap l2_cleanup EXIT INT TERM
R="$LUNIX_X2_DIR/results.md"; : > "$R"; say() { echo "$*" | tee -a "$R"; }
BUDGET=${LUNIX_X1B_TIMEOUT:-10800}
say "# X1-B on MinIO ($(date -u +%FT%TZ)), full=${LUNIX_EXIT2_FULL:-0}"
disk_guard 20 || exit 2
minio_up || { say "- FAIL blocked: MinIO"; exit 2; }
gate_up || { say "- FAIL blocked: the bucket gate"; exit 2; }
mkdir -p "$LUNIX_X2_DIR/scratch"; export LUNIX_SPIKE_DIR="$LUNIX_X2_DIR/scratch"   # the cells' volumes and bucket scratch (not tmpfs)
disk_sampler_start "$LUNIX_X2_DIR"
export LUNIX_EXIT2_MINIO=1 LUNIX_EXIT2_RUN="x1b-$(date +%s)-$$"
[ -n "${LUNIX_EXIT2_SEED_BASE:-}" ] && export LUNIX_EXIT2_SEED_BASE
l2_cargo_test "$LUNIX_X2_DIR/build-fsck.log" --no-run --test exit2_x1 || { tail -20 "$LUNIX_X2_DIR/build-fsck.log" | scrub; say "- FAIL build"; exit 1; }
CARGO_PROFILE_RELEASE_DEBUG=0 cargo build -j "${LUNIX_JOBS:-4}" --release -p lunix-fsck --features crashpoints >> "$LUNIX_X2_DIR/build-fsck.log" 2>&1 || { say "- FAIL build lunix-fsck"; exit 1; }

# The negative controls of the harness on MinIO first: a cell that cannot go red proves nothing.
CTRL=(control_a_calm_iteration_is_green control_a_wrong_prefix_turns_the_cell_red control_a_lost_commit_turns_the_cell_red minio_x1_b_control_a_partition_left_on_turns_it_red)
CARGO_PROFILE_RELEASE_DEBUG=0 timeout -k 30 1800 cargo test -j "${LUNIX_JOBS:-4}" --release -p lunixd --features testsupport,crashpoints --test exit2_x1 -- --exact "${CTRL[@]}" --nocapture --test-threads=1 > "$LUNIX_X2_DIR/controls.log" 2>&1
rc=$?
for t in "${CTRL[@]}"; do assert_ran "$t" "$LUNIX_X2_DIR/controls.log" || rc=1; done
[ "$rc" = 0 ] && say "- PASS negative controls on MinIO (4)" || { say "- FAIL negative controls (rc $rc)"; tail -40 "$LUNIX_X2_DIR/controls.log" | scrub; }
assert_partition_off || rc=1
request_counts_reset

# The cell.
CMD="LUNIX_EXIT2_FULL=${LUNIX_EXIT2_FULL:-0} bash tests/exit2/x1b.sh"
t0=$(date +%s)
CARGO_PROFILE_RELEASE_DEBUG=0 timeout -k 60 "$BUDGET" cargo test -j "${LUNIX_JOBS:-4}" --release -p lunixd --features testsupport,crashpoints --test exit2_x1 -- --exact minio_x1_b_cell --nocapture --test-threads=1 > "$LUNIX_X2_DIR/cell.log" 2>&1
crc=$?
wall=$(( $(date +%s) - t0 ))
assert_ran minio_x1_b_cell "$LUNIX_X2_DIR/cell.log" || crc=1
want=3; [ "${LUNIX_EXIT2_FULL:-0}" = 1 ] && want=100; [ "${LUNIX_EXIT2_FULL:-0}" != 1 ] && [ -n "${LUNIX_EXIT2_ITERS:-}" ] && want=$LUNIX_EXIT2_ITERS
got=$(grep -Eo '^x1-b iterations: [0-9]+' "$LUNIX_X2_DIR/cell.log" | tail -1 | awk '{print $3}')
assert_count "X1-B iterations" "${got:-0}" "$want" || crc=1
red=$(grep -c 'x1-a RED' "$LUNIX_X2_DIR/cell.log")
assert_count "red iterations" "$red" 0 || crc=1
assert_partition_off || crc=1
grep -E '^x1-(a|b) (RED|kills|points killed|requests|wall)' "$LUNIX_X2_DIR/cell.log" | scrub | tee -a "$R"
[ "$crc" = 0 ] && say "- PASS X1-B cell (exit $crc, wall ${wall} s)" || { say "- FAIL X1-B cell (exit $crc, wall ${wall} s)"; tail -60 "$LUNIX_X2_DIR/cell.log" | scrub; }
cell_record x1b "$CMD" "${LUNIX_EXIT2_SEED_BASE:-0}" "iterations=${got:-0}/$want" "wall_s=$wall" "failed_iterations=$red" | tee -a "$R" >/dev/null
[ "$L2_FAIL" = 0 ] && [ "$crc" = 0 ] && [ "$rc" = 0 ]
code=$?
cp "$R" "${LUNIX_X1B_RESULT:-/dev/null}" 2>/dev/null
exit "$code"
