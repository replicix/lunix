#!/bin/bash
# The M17 size gate and the M9/M13 MinIO cells that run in M17 (plan 4.2): backendadd_minio and import_minio must RUN (no
# SKIPPED line, a passing result), N times in a row each (N = 20 for the gate: "20 of 20"), then the size gate itself
# (crates/lunixd/tests/exit2_size_minio.rs): address space 8 and 32 GiB at data D and 4D through the real engine, the real
# add and the daemon's own attach; ratios of the first I/O after an import and of the second attach, at most 1.5 across
# data and across address space, with the negative control (an oversized ratio) first.
#
#   tools/remote.sh -m exit2 run bash tests/exit2/import-size.sh                                       # smoke (1 repeat, D = 8 MiB)
#   LUNIX_EXIT2_FULL=1 tools/remote.sh -m exit2 run-detached size.log bash tests/exit2/import-size.sh # the gate: 20 repeats, D = 64 MiB
#
# MinIO is started here and removed with its data at the end; no MinIO is a failed gate. LUNIX_REPEATS overrides the repeats.
here="$(cd "$(dirname "$0")" && pwd)"
. "$here/lib2.sh"
REPO="$L2_REPO"; cd "$REPO" || exit 2
l2_cell_env_dir exit2-size || exit 2
trap l2_cleanup EXIT INT TERM
R="$LUNIX_X2_DIR/results.md"; : > "$R"; say() { echo "$*" | tee -a "$R"; }
FULL=${LUNIX_EXIT2_FULL:-0}
if [ "$FULL" = 1 ]; then REPEATS=${LUNIX_REPEATS:-20}; D=${LUNIX_EXIT2_SIZE_MIB:-64}; else REPEATS=${LUNIX_REPEATS:-1}; D=${LUNIX_EXIT2_SIZE_MIB:-8}; fi
say "# size gate on MinIO ($(date -u +%FT%TZ)), full=$FULL, repeats $REPEATS, D $D MiB"
disk_guard 30 || exit 2
minio_up || { say "- FAIL blocked: MinIO"; exit 2; }
gate_up || { say "- FAIL blocked: the bucket gate"; exit 2; }
mkdir -p "$LUNIX_X2_DIR/scratch"; export LUNIX_SPIKE_DIR="$LUNIX_X2_DIR/scratch"
disk_sampler_start "$LUNIX_X2_DIR"
export LUNIX_EXIT2_MINIO=1 LUNIX_EXIT2_RUN="size-$(date +%s)-$$" LUNIX_EXIT2_SIZE_MIB=$D
CT="cargo test -j ${LUNIX_JOBS:-4} --release"
export CARGO_PROFILE_RELEASE_DEBUG=0
fail=0
# 1. backendadd_minio and import_minio: they ran (no SKIPPED), REPEATS of REPEATS.
for spec in "backendadd_minio:backendadd_minio" "import_minio:import_minio"; do
  t=${spec%%:*}; n=0
  for i in $(seq 1 "$REPEATS"); do
    # shellcheck disable=SC2086
    timeout -k 60 "${LUNIX_REPEAT_TIMEOUT:-3600}" $CT -p lunix-sync --test "$t" -- --exact "$t" --nocapture > "$LUNIX_X2_DIR/$t.$i.log" 2>&1
    rc=$?
    if [ "$rc" = 0 ] && assert_ran "$t" "$LUNIX_X2_DIR/$t.$i.log" >/dev/null; then n=$((n + 1)); else l2_say "- run $i of $t failed (rc $rc)"; tail -15 "$LUNIX_X2_DIR/$t.$i.log" | scrub; fi
  done
  assert_count "$t green runs" "$n" "$REPEATS" || fail=1
  grep -h '^import_minio ' "$LUNIX_X2_DIR/$t.1.log" 2>/dev/null | scrub | tee -a "$R"
  request_counts_reset
done
# 2. the size gate: its negative control, then the cell.
# shellcheck disable=SC2086
$CT -p lunixd --features testsupport,crashpoints --test exit2_size_minio -- --exact size_control_an_oversized_ratio_is_red --nocapture > "$LUNIX_X2_DIR/size-control.log" 2>&1
assert_ran size_control_an_oversized_ratio_is_red "$LUNIX_X2_DIR/size-control.log" || fail=1
t0=$(date +%s)
# shellcheck disable=SC2086
timeout -k 60 "${LUNIX_SIZE_TIMEOUT:-7200}" $CT -p lunixd --features testsupport,crashpoints --test exit2_size_minio -- --exact minio_size_gate --nocapture > "$LUNIX_X2_DIR/size.log" 2>&1
rc=$?
assert_ran minio_size_gate "$LUNIX_X2_DIR/size.log" || rc=1
grep -E '^size-gate' "$LUNIX_X2_DIR/size.log" | scrub | tee -a "$R"
[ "$rc" = 0 ] && say "- PASS size gate (exit $rc, $(( $(date +%s) - t0 )) s)" || { say "- FAIL size gate (exit $rc)"; tail -30 "$LUNIX_X2_DIR/size.log" | scrub; fail=1; }
cell_record size-gate "LUNIX_EXIT2_FULL=$FULL bash tests/exit2/import-size.sh" 0 "repeats=$REPEATS" "data_mib=$D" | tee -a "$R" >/dev/null
[ "$L2_FAIL" = 0 ] && [ "$fail" = 0 ]
code=$?
cp "$R" "${LUNIX_SIZE_RESULT:-/dev/null}" 2>/dev/null
exit "$code"
