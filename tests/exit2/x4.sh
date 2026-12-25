#!/bin/bash
# shellcheck disable=SC2319,SC2154  # `[ test ]; expect LABEL $?` is the idiom of the M12a scripts; variables come from the sourced libraries
# X4 (plan M17, design 4.3): a volume larger than its local cache passes fio verify. A raw device (no file system), role cache
# with `space.cache_max` an eighth of the volume, MinIO behind the bucket gate, four queues, journal_max 512 MiB, integrity mode.
#   1. fio randwrite, mixed block sizes 4 KiB-1 MiB, crc32c verify state saved, every block of the volume written once (four
#      jobs over four regions, loops = 1, half compressible); the store directory is sampled every 10 s and must stay under
#      cache_max + headroom + journal ring + 1 GiB (the bound of the M15 fio cells); no I/O error
#   2. wait until the daemon has nothing unpublished and the evictor has the cache under its limit
#   3. fio --verify_only of the whole volume: zero verify failures, zero I/O errors, extent_auth_failures 0, cache misses > 0
#      (cache_hit_ratio < 1) and ranged GETs > 0 at the bucket gate (the run really read the bucket)
#   4. detach with release, the local segments/ and cache/ removed (state and the volume record stay), attach, verify again;
#      the cold rate is reported (M18 gates it)
#   5. verify of region A (repeated passes) while a writer rewrites region B at 50 MB/s for REWRITE_S (300) seconds: no errors,
#      the store stays under the bound
# Variants: main (32 GiB, 64 KiB chunks, cache_max 4 GiB), small (8 GiB, 16 KiB chunks, cache_max 1 GiB), smoke (never the gate).
# Over the whole cell also: no fio job ended with ENOSPC and no daemon log line `publication stopped`.
# The access trace (fio's per-I/O log of every run on the device) is converted to the csv `t_ns,op,offset,len` (op R or W) that
# `segsim --fmt lunix` reads; a trace under 5 MiB compressed is kept in the output directory of the run for the repository.
#
#   tools/remote.sh -m exit2 root bash -c 'LUNIX_BIN_DIR=<bin> LUNIX_SPIKE_DIR=<scratch> exec bash tests/exit2/x4.sh main'
# Timeouts (LUNIX_ROOT_TIMEOUT): main 10800, small 7200.
here="$(cd "$(dirname "$0")" && pwd)"
VARIANT=${1:?usage: x4.sh main|small|smoke}
case "$VARIANT" in
  main)  : "${VOL_GIB:=32}" "${CHUNK:=65536}" "${CACHE_MAX:=4G}" "${REWRITE_S:=300}" "${WRITE_CAP_S:=4800}" "${SCRIPT_CAP:=10500}" ;;
  small) : "${VOL_GIB:=8}" "${CHUNK:=16384}" "${CACHE_MAX:=1G}" "${REWRITE_S:=300}" "${WRITE_CAP_S:=3000}" "${SCRIPT_CAP:=6900}" ;;
  smoke) : "${VOL_GIB:=2}" "${CHUNK:=65536}" "${CACHE_MAX:=256M}" "${REWRITE_S:=20}" "${WRITE_CAP_S:=600}" "${SCRIPT_CAP:=3000}" ;;
  *) echo "unknown variant $VARIANT" >&2; exit 2 ;;
esac
export SCRIPT_CAP
: "${DAEMON_CPUS:=8-13}" "${FIO_CPUS:=14-15}" "${QUEUES:=4}" "${COMMIT_INTERVAL_MS:=5000}" "${MKFS_GIB:=1}" "${SAMPLE_S:=10}" "${SETTLE_S:=1200}" "${VERIFY_CAP_S:=3600}" "${NJOBS:=4}"
# the load is meant to outrun the cache cap: the writes wait for the evictor, which drops an uploaded segment once its commit
# is published and a HEAD confirms it (no grace). The remote grace only delays remote deletes; 72 s, the least the daemon
# accepts, lets them happen inside the run
DEV_CFG_EXTRA="gc_remote_grace_ms = 72000"
export COMMIT_INTERVAL_MS FIO_GRACE=600 DEV_CFG_EXTRA
. "$here/../exit/lib.sh"; . "$here/../exit/crashlib.sh"; . "$here/lib2.sh"; . "$here/devlib.sh"
: "${LUNIX_BIN_DIR:?LUNIX_BIN_DIR is not set}"
dev_prepare "x4-$VARIANT" "$QUEUES"
disk_sampler_start "$LUNIX_X2_DIR" "$ST" "$VOLS" "$OUT"
export LUNIX_X2_DISK_PATHS="$LUNIX_X2_DIR $ST $VOLS $OUT"
T0=$SECONDS; RUN_N0=$(mono_ns)
CMD="bash tests/exit2/x4.sh $VARIANT"
GIBN=$((1 << 30)); MIBN=$((1 << 20))
say "# X4 variant $VARIANT ($(date -u +%FT%TZ), kernel $(uname -r | cut -d- -f1), $(nproc) cpus): $VOL_GIB GiB, chunk $CHUNK, cache_max $CACHE_MAX, $QUEUES queues, journal_max $JOURNAL_MAX"

# ---- fio job files -----------------------------------------------------------------------------------------------------
JOBS_DIR="$OUT/jobs"; mkdir -p "$JOBS_DIR"
PER_JOB=$((VOL_GIB * GIBN / NJOBS))
# x4_job FILE MODE SECTIONS: MODE write (state saved, no verify pass) or verify (verify_only from the saved state)
x4_job() {
  local f=$1 mode=$2 sections=$3 s
  {
    echo "[global]"; echo "filename=$CUR_DEV"; echo "ioengine=io_uring"; echo "direct=1"; echo "rw=randwrite"
    echo "bssplit=4k/20:8k/15:16k/15:64k/15:128k/10:256k/10:512k/8:1m/7"
    echo "iodepth=32"; echo "size=$PER_JOB"; echo "loops=1"; echo "buffer_compress_percentage=50"; echo "refill_buffers"
    echo "verify=crc32c"; echo "verify_fatal=1"; echo "verify_dump=1"; echo "randseed=4242"
    echo "log_offset=1"
    if [ "$mode" = write ]; then echo "verify_state_save=1"; echo "do_verify=0"
    else echo "verify_state_save=0"; echo "verify_state_load=1"; echo "verify_only=1"; echo "do_verify=1"; fi
    for s in $sections; do
      echo "[w$s]"; echo "offset=$((s * PER_JOB))"
      # fio 3.41 aborts ("double free") on an iops log in a verify_only run: the verify passes log the order with write_iolog
      if [ "$mode" = write ]; then echo "write_iops_log=$OUT/raw/trace-$TRACE_TAG-w$s"; else echo "write_iolog=$OUT/raw/trace-$TRACE_TAG-w$s.iolog"; fi
    done
  } > "$f"
}
ALL_SECTIONS=$(seq -s ' ' 0 $((NJOBS - 1)))
# fresh_state: every verify pass gets a fresh copy of the state the write run left, so no pass changes what the next one loads
fresh_state() { rm -rf "$STATE"; cp -a "$STATE_W" "$STATE"; }
# trace_span GLOB START_NS: the logs matching GLOB (in raw/) ran from START_NS (mono_ns) until now
trace_span() {
  local f n1; n1=$(mono_ns)
  for f in "$OUT"/raw/$1; do [ -e "$f" ] && echo "$(($2 - RUN_N0)) $((n1 - $2))" > "$f.base"; done
  return 0
}
# x4_fio_verify LABEL SECTIONS: one verify_only pass over the sections, returns fio's rc; FIO_ERRS the job errors
x4_fio_verify() {
  local label=$1 sections=$2
  TRACE_TAG=$label; x4_job "$JOBS_DIR/$label.fio" verify "$sections"; fresh_state
  local n0; n0=$(mono_ns)
  fio_run "$label" "$VERIFY_CAP_S" "$JOBS_DIR/$label.fio" "--aux-path=$STATE"; local rc=$?
  trace_span "trace-$label-w*.iolog" "$n0"
  FIO_ERRS=$(fio_errors "$OUT/raw/fio-$label.json"); return $rc
}

# ---- samplers ------------------------------------------------------------------------------------------------------------
x4_samplers_start() {
  VDIR=$(vol_dir "$VOL"); : > "$D/store-samples.txt"; : > "$D/status-samples.jsonl"
  ( while :; do du -s --block-size=1 "$VDIR" 2>/dev/null | cut -f1 >> "$D/store-samples.txt"; sleep "$SAMPLE_S"; done ) </dev/null >/dev/null 2>&1 &
  SAMPLER_PID=$!
  ( while :; do status_json "$VOL" 2>/dev/null | jq -c --arg t "$(date +%s)" '{t:($t|tonumber), used:.space.used, limit:.space.limit, unsynced:.backend.unsynced_bytes, evicted:.backend.evicted_segments, get:.backend.requests.get, put:.backend.requests.put, hit:.backend.cache_hit_ratio, tip:.backend.published_cut_seq}' >> "$D/status-samples.jsonl" 2>/dev/null; sleep "$SAMPLE_S"; done ) </dev/null >/dev/null 2>&1 &
  STATUS_SAMPLER_PID=$!
}
x4_samplers_stop() { kill "$SAMPLER_PID" "$STATUS_SAMPLER_PID" 2>/dev/null; wait "$SAMPLER_PID" "$STATUS_SAMPLER_PID" 2>/dev/null; SAMPLER_PID=""; STATUS_SAMPLER_PID=""; }

# ---- the cell -----------------------------------------------------------------------------------------------------------
VOL=x4; BPREFIX="x4-$VARIANT"; URL="s3://$LUNIX_S3_TEST_BUCKET/$BPREFIX"
D=$(cell_dir "x4-$VARIANT"); STATE="$D/state"; STATE_W="$D/stateW"; mkdir -p "$STATE"
CRASH_ENV=""; CUR_VOL=$VOL; CUR_MODE=integrity
io0=$(dmesg 2>/dev/null | grep -c 'I/O error, dev ublkb')
hung0=$(dmesg 2>/dev/null | grep -ciE 'hung task|blocked for more than')
cell_reset
start_lunixd || wedged "lunixd did not start"
dev_create "$VOL" "$VOL_GIB" "$CHUNK" || { fail "create"; exit 1; }
dev_add_backend "$VOL" "$URL" || { fail "backend add"; exit 1; }
lx space "$VOL" --json > "$D/space.json" 2>&1
CMAX=$(jq -r '.settings.cache_max // empty' "$D/space.json"); HDR=$(jq -r '.settings.headroom // 268435456' "$D/space.json")
[ -n "$CMAX" ] || CMAX=$(numfmt --from=iec "$CACHE_MAX")
BOUND=$(x4_bound "$CMAX" "$HDR" "$JOURNAL_MAX")
say "- cache_max $((CMAX >> 20)) MiB, headroom $((HDR >> 20)) MiB, store bound $((BOUND >> 20)) MiB"
df_guard "$LUNIX_SPIKE_DIR" "$((VOL_GIB + 8))" || exit 2
dev_attach "$VOL" || { fail "attach"; exit 1; }
say "- device $CUR_DEV, role: $(lx backend ls "$VOL" | tail -1 | awk '{print $2, $3}')"
x4_samplers_start
request_counts_reset

say ""; say "## step 1: randwrite, mixed block sizes, $NJOBS jobs over $VOL_GIB GiB, crc32c, state saved"
TRACE_TAG="write"; x4_job "$JOBS_DIR/write.fio" write "$ALL_SECTIONS"
t1=$SECONDS
WN0=$(mono_ns)
fio_run write "$WRITE_CAP_S" "$JOBS_DIR/write.fio" "--aux-path=$STATE"; wrc=$?
trace_span "trace-write-w*_iops.*.log" "$WN0"
WERRS=$(fio_errors "$OUT/raw/fio-write.json"); rm -rf "$STATE_W"; cp -a "$STATE" "$STATE_W"
WRITTEN=$(fio_json "$OUT/raw/fio-write.json" | jq -r '[.jobs[] | .write.io_bytes] | add' 2>/dev/null)
[ "$wrc" = 0 ] && [ "$WERRS" = 0 ]; ex $? "step 1: fio rc $wrc, job errors $WERRS ($((t1 > 0 ? SECONDS - t1 : 0)) s, ${WRITTEN:-0} bytes written)"
[ "${WRITTEN:-0}" -ge $((VOL_GIB * GIBN - NJOBS * MIBN)) ] 2>/dev/null; ex $? "step 1: every block of the volume was written (${WRITTEN:-0} of $((VOL_GIB * GIBN)) bytes)"
status_json "$VOL" > "$D/status-after-write.json" 2>/dev/null

say ""; say "## step 2: nothing unpublished, the cache under its limit"
ok2=1; ts=$SECONDS
while [ $((SECONDS - ts)) -lt "$SETTLE_S" ]; do
  st=$(status_json "$VOL" 2>/dev/null)
  un=$(jq -r '.backend.unsynced_bytes // "x"' <<< "$st"); used=$(jq -r '.space.used' <<< "$st"); lim=$(jq -r '.space.limit' <<< "$st")
  [ "$un" = 0 ] && [ -n "$used" ] && [ "$lim" -gt 0 ] && [ "$used" -le "$lim" ] && { ok2=0; break; }
  sleep 5
done
EVICTED=$(jq -r '.backend.evicted_segments // 0' <<< "$st")
[ "$ok2" = 0 ]; ex $? "step 2: unsynced 0, space used $((${used:-0} >> 20)) MiB of $((${lim:-0} >> 20)) MiB after $((SECONDS - ts)) s (evicted segments $EVICTED)"
[ "$EVICTED" -gt 0 ] 2>/dev/null; ex $? "step 2: the evictor ran (evicted segments $EVICTED)"

say ""; say "## step 3: fio --verify_only of the whole volume"
GET0=$(jq -r '.backend.requests.get // 0' < <(status_json "$VOL")); RG0=$(request_counts | jq -r '.ranged_get // 0')
t3=$SECONDS; x4_fio_verify verify1 "$ALL_SECTIONS"; vrc=$?; V1ERRS=$FIO_ERRS; t3=$((SECONDS - t3))
status_json "$VOL" > "$D/status-after-verify1.json" 2>/dev/null
GET1=$(jq -r '.backend.requests.get // 0' "$D/status-after-verify1.json"); RG1=$(request_counts | jq -r '.ranged_get // 0')
HIT=$(jq -r '.backend.cache_hit_ratio // "none"' "$D/status-after-verify1.json"); EAF=$(jq -r '.stats.extent_auth_failures // "none"' "$D/status-after-verify1.json")
[ "$vrc" = 0 ] && [ "$V1ERRS" = 0 ]; ex $? "step 3: verify_only rc $vrc, job errors $V1ERRS (zero verify failures; $t3 s, $((VOL_GIB * 1024 / (t3 > 0 ? t3 : 1))) MiB/s)"
[ "$EAF" = 0 ]; ex $? "step 3: extent_auth_failures $EAF"
awk -v h="$HIT" 'BEGIN{exit !(h != "none" && h + 0 < 1)}'; ex $? "step 3: cache misses > 0 (hit ratio $HIT)"
[ $((RG1 - RG0)) -gt 0 ]; ex $? "step 3: ranged GETs at the bucket gate: $((RG1 - RG0)); GETs by the daemon: $((GET1 - GET0))"

say ""; say "## step 4: detach, delete segments/ and cache/, attach, verify cold"
dev_wait_warm "$VOL" 600; ex $? "step 4: the remote half is armed before the detach"
dev_detach_release "$VOL"; ex $? "step 4: detach --release (exit $DETACH_RC)"
for _ in $(seq 1 100); do [ -b "$CUR_DEV" ] || break; sleep 0.1; done
# the contents go, the directories stay (a daemon that finds segments/ missing fails its next seal with ENOENT: noted in the report)
nfiles=0
for sub in segments cache; do
  [ -d "$VDIR/$sub" ] || continue
  need_safe "$VDIR/$sub"; nfiles=$((nfiles + $(find "$VDIR/$sub" -mindepth 1 | wc -l)))
  find "${VDIR:?}/$sub" -mindepth 1 -delete
done
left=$(find "$VDIR/segments" "$VDIR/cache" -mindepth 1 2>/dev/null | wc -l)
[ "$nfiles" -gt 0 ] && [ "$left" = 0 ]; ex $? "step 4: the contents of segments/ and cache/ are removed ($nfiles entries, $left left; the volume directory holds: $(ls "$VDIR" | tr '\n' ' '))"
dev_attach "$VOL"; ex $? "step 4: attach with a cold cache"
RG2=$(request_counts | jq -r '.ranged_get // 0'); G2=$(request_counts | jq -r '.methods.GET // 0')
t4=$SECONDS; x4_fio_verify verify2 "$ALL_SECTIONS"; v2rc=$?; V2ERRS=$FIO_ERRS; t4=$((SECONDS - t4))
RG3=$(request_counts | jq -r '.ranged_get // 0'); G3=$(request_counts | jq -r '.methods.GET // 0')
status_json "$VOL" > "$D/status-after-verify2.json" 2>/dev/null
EAF2=$(jq -r '.stats.extent_auth_failures // "none"' "$D/status-after-verify2.json")
[ "$v2rc" = 0 ] && [ "$V2ERRS" = 0 ]; ex $? "step 4: cold verify_only rc $v2rc, job errors $V2ERRS"
[ "$EAF2" = 0 ]; ex $? "step 4: extent_auth_failures $EAF2"
COLD=$((VOL_GIB * 1024 / (t4 > 0 ? t4 : 1)))
say "- cold sequential-ish rate (reported, M18 gates it): $VOL_GIB GiB in $t4 s = $COLD MiB/s; GETs at the gate $((G3 - G2)), ranged $((RG3 - RG2))"

say ""; say "## step 5: verify of region A while a writer rewrites region B at 50 MB/s for $REWRITE_S s"
HALF=$((NJOBS / 2)); SEC_A=$(seq -s ' ' 0 $((HALF - 1)))
cat > "$JOBS_DIR/rewrite.fio" <<EOF
[global]
filename=$CUR_DEV
ioengine=io_uring
direct=1
[rewriteB]
rw=randwrite
bs=64k
iodepth=8
offset=$((HALF * PER_JOB))
size=$((HALF * PER_JOB))
rate=50m
time_based
runtime=$REWRITE_S
randseed=777
verify=crc32c
verify_backlog=128
verify_fatal=1
do_verify=1
write_iolog=$OUT/raw/trace-rewrite-b.iolog
EOF
RWN0=$(mono_ns)
fio_bg rewrite "$REWRITE_S" "$JOBS_DIR/rewrite.fio"; RW_PID=$LAST_FIO
passes=0; badpass=0
while kill -0 "$RW_PID" 2>/dev/null; do
  x4_fio_verify "verifyA$passes" "$SEC_A"; r=$?; [ "$r" = 0 ] && [ "$FIO_ERRS" = 0 ] || badpass=$((badpass + 1))
  passes=$((passes + 1))
done
wait_fio "$RW_PID" $((REWRITE_S + 900)); rwrc=$?
trace_span "trace-rewrite-b.iolog" "$RWN0"
RWERRS=$(fio_errors "$OUT/raw/fio-rewrite.json")
[ "$rwrc" = 0 ] && [ "$RWERRS" = 0 ]; ex $? "step 5: the rewrite of region B: fio rc $rwrc, job errors $RWERRS"
[ "$passes" -ge 1 ] && [ "$badpass" = 0 ]; ex $? "step 5: $passes verify pass(es) of region A during the rewrite, $badpass bad"
RWBW=$(fio_json "$OUT/raw/fio-rewrite.json" | jq -r '[.jobs[] | .write.bw_bytes] | add / 1048576 | floor' 2>/dev/null)
say "- the rewrite ran at $RWBW MiB/s (asked 50 MB/s)"
x4_samplers_stop

say ""; say "## the checks over the whole run"
smax=$(sort -n "$D/store-samples.txt" | tail -1); smax=${smax:-0}
x4_store_ok "$D/store-samples.txt" "$BOUND"; ex $? "the store stayed under cache_max + headroom + journal ring + 1 GiB (max $((smax >> 20)) MiB of $((BOUND >> 20)) MiB, $(wc -l < "$D/store-samples.txt") samples)"
# the negative control: the same samples against a bound below the observed store must be red
x4_store_ok "$D/store-samples.txt" $((smax > 0 ? smax - 1 : 0)) 2>/dev/null; [ $? != 0 ]; ex $? "negative control: a bound below the observed store turns the sampler red"
dio=$(( $(dmesg 2>/dev/null | grep -c 'I/O error, dev ublkb') - io0 )); [ "$dio" = 0 ]; ex $? "zero I/O errors in the kernel log ($dio)"
hung1=$(dmesg 2>/dev/null | grep -ciE 'hung task|blocked for more than'); [ "$hung1" = "$hung0" ]; ex $? "no hung-task line in the kernel log"
jq -r 'select(.tip != null and .tip != 0) | "\(.t) \(.tip)"' "$D/status-samples.jsonl" > "$D/tips.txt"   # a tip of 0 is a daemon that has not read the chain yet (after an attach)
chain_tip_monotonic "$D/tips.txt"; ex $? "the published tip never went back"
dev_wait_warm "$VOL" 600; ex $? "the remote half is armed before the final detach"
dev_detach_release "$VOL"; ex $? "final detach --release (exit $DETACH_RC)"
for _ in $(seq 1 100); do [ -b "$CUR_DEV" ] || break; sleep 0.1; done
lunix_fsck "$VOL" x4; ex $? "lunix fsck --deep clean after the final detach (exit $FSCK_RC)"
dev_bucket_fsck "$VOL" x4; ex $? "fsck --bucket --deep clean (exit $BFSCK_RC)"
stop_lunixd
why=$(dev_exits_judge 0); ex $? "no daemon exit with a failure status in the whole cell (${why:-none})"
why=$(x4_no_enospc "$OUT/raw"); ex $? "no fio job ended with ENOSPC (${why:-none})"
why=$(x4_publication_alive "$OUT"); ex $? "no 'publication stopped' line in the daemon log (${why:-none})"

# the access trace
TRACE_CSV="$D/x4-$VARIANT-trace.csv"
# shellcheck disable=SC2046
x4_trace_csv $(ls "$OUT"/raw/trace-*_iops.*.log "$OUT"/raw/trace-*.iolog 2>/dev/null | sort -u) > "$TRACE_CSV"
NTR=$(($(wc -l < "$TRACE_CSV") - 1)); gzip -9 -c "$TRACE_CSV" > "$TRACE_CSV.gz"
TSZ=$(stat -c %s "$TRACE_CSV.gz"); TSHA=$(sha256sum "$TRACE_CSV.gz" | cut -d' ' -f1)
[ "$NTR" -gt 0 ]; ex $? "the access trace has $NTR requests (R $(grep -c ',R,' "$TRACE_CSV"), W $(grep -c ',W,' "$TRACE_CSV"))"
say "- trace: x4-$VARIANT-trace.csv.gz, $TSZ bytes compressed, sha256 $TSHA"
if [ "$TSZ" -lt $((5 << 20)) ]; then
  say "- trace small enough to keep (< 5 MiB): base64 follows between the markers"
  echo "TRACE-BEGIN x4-$VARIANT-trace.csv.gz"; base64 -w0 "$TRACE_CSV.gz"; echo; echo "TRACE-END"
fi

say ""; say "## summary"
wall=$((SECONDS - T0))
say "- steps 1-4 wall: $((SECONDS - t1)) s in total with the settle; request counts (gate): $(request_counts | tr -d '\n')"
say "- disk peak: $(disk_peak) bytes; store max $((smax >> 20)) MiB"
dev_cred_scan; ex $? "no credential value in any file of the run"
bash "$REPO/spikes/common/ublk-leftovers.sh" > "$OUT/leftovers-end.txt" 2>&1; ex $? "leftovers check after the cell ($(tail -1 "$OUT/leftovers-end.txt"))"
cell_record "x4-$VARIANT" "$CMD" 4242 "wall_s=$wall" "cold_rate_mib_s=$COLD" "rewrite_mib_s=${RWBW:-n/a}" "store_max_bytes=$smax" "trace_requests=$NTR" "trace_gz_bytes=$TSZ" "trace_sha256=$TSHA" | tee -a "$R" >/dev/null
rec "x4/$VARIANT" "$([ "$FAIL" = 0 ] && echo pass || echo fail)" wall_s="$wall" cold_mib_s="$COLD" store_max="$smax" bound="$BOUND" evicted="$EVICTED" hit_ratio_step3="$HIT" ranged_gets_step3="$((RG1 - RG0))"
say "overall FAIL=$FAIL"; echo "$FAIL" > "$OUT/result.txt"; cp "$R" "$OUT/summary.md"
exit "$FAIL"
