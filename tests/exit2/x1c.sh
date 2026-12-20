#!/bin/bash
# shellcheck disable=SC2319,SC2154  # `[ test ]; expect LABEL $?` is the idiom of the M12a scripts; variables come from the sourced libraries
# X1-C (plan M17, design 4.3): the device cells. A volume with a MinIO bucket behind the bucket gate, a guest file system on
# the ublk device, fio verify + two acknowledged-fsync writers + a heartbeat + the prefix-writer on it, and the daemon killed
# with kill -9 (a crash point or a random time). After every iteration: the load verdicts, the prefix check (every record the
# writer was told was durable is there, in order, no hole), the guest `e2fsck -fn` / `xfs_repair -n`, the published tip never
# going back, a detach that releases the lease, `lunix fsck --deep`, `fsck --bucket --deep` (no error; only listed warning
# codes), zero I/O errors in the kernel log and, in the file system parts, the volume destroyed locally and imported from the
# bucket: the same files, bit for bit, and the prefix again. The first red iteration stops the invocation (seed and command
# are in the output); nothing is retried.
#
# One part per invocation (root, one cell at a time, `remote.sh df-guard` first):
#   sweep     every registered phase 2 crash point once at its "middle" hit (a counting run first; the executed set is asserted
#             equal to the list minus the exemption set below), ext4; the counting runs and the sweep are one invocation
#   ext4a     iterations 1-15 on ext4, a kill -9 at a seeded random time in each
#   ext4b     iterations 16-30 on ext4 (the same)
#   xfs       iterations 31-40 on xfs (the same)
#   smoke     one ext4 iteration of 15 s (never the gate)
#   count     the counting runs only (print the hit counts, change nothing else)
#
#   tools/remote.sh -m exit2 root bash -c 'LUNIX_BIN_DIR=<bin> LUNIX_SPIKE_DIR=<scratch> exec bash tests/exit2/x1c.sh PART'
#
# Environment: LUNIX_BIN_DIR, LUNIX_SPIKE_DIR (required), SEED_BASE (default 1700), ITERS (smoke/ext4/xfs: override the count, a
# smoke only), POINTS_FROM/POINTS_TO or POINTS="a b" (sweep slices), STOP_ON_FAIL (default 1).
# Timeouts (LUNIX_ROOT_TIMEOUT of remote.sh): sweep 21600, the others 14400; the script's own cap is 300 s below.
here="$(cd "$(dirname "$0")" && pwd)"
PART=${1:?usage: x1c.sh sweep|ext4a|ext4b|xfs|smoke|count}
case "$PART" in sweep) : "${SCRIPT_CAP:=21000}" ;; *) : "${SCRIPT_CAP:=14000}" ;; esac
export SCRIPT_CAP
: "${VOL_GIB:=8}" "${QUEUES:=2}" "${COMMIT_INTERVAL_MS:=2000}" "${SEED_BASE:=1700}" "${STOP_ON_FAIL:=1}" "${MKFS_GIB:=12}"
: "${CACHE_MAX:=1G}" "${GC_EVERY_S:=15}" "${WL_SECS:=75}" "${POST_SECS:=20}" "${RUN_CAP_S:=420}"
export COMMIT_INTERVAL_MS MKFS_GIB CACHE_MAX
. "$here/../exit/lib.sh"; . "$here/../exit/crashlib.sh"; . "$here/lib2.sh"; . "$here/devlib.sh"
: "${LUNIX_BIN_DIR:?LUNIX_BIN_DIR is not set}"
export LUNIXD="$LUNIX_BIN_DIR/lunixd-cp"
dev_prepare "x1c-$PART" "$QUEUES"
disk_sampler_start "$LUNIX_X2_DIR" "$ST" "$VOLS" "$OUT"
export LUNIX_X2_DISK_PATHS="$LUNIX_X2_DIR $ST $VOLS $OUT"
T0=$SECONDS
say "# X1-C part $PART ($(date -u +%FT%TZ), kernel $(uname -r | cut -d- -f1), $(nproc) cpus), $VOL_GIB GiB, $QUEUES queues, journal_max $JOURNAL_MAX, cache_max $CACHE_MAX"
CMD="bash tests/exit2/x1c.sh $PART (SEED_BASE=$SEED_BASE)"
IOERR_PAT='I/O error, dev ublkb'
ioerrs() { dmesg 2>/dev/null | grep -c "$IOERR_PAT"; }

# ---- one iteration ---------------------------------------------------------------------------------------------------
# x_iter LABEL FS CHUNK KIND ARG SEED IMPORT LATE
#   KIND  time   ARG = seconds into the load of the kill -9
#         point  ARG = point:hit (the daemon kills itself there)
#         count  ARG = the counts file ("" kills nothing; the counts are written at the clean exit)
# Sets I_STATUS (pass, fail, unreached), I_NOTES and the fields of rec.
x_iter() {
  local label=$1 fs=$2 chunk=$3 kind=$4 arg=$5 seed=$6 imp=$7 late=$8
  local vol=x1c rc ok=0 t0=$SECONDS io0 old planned=0
  DEV_LIVE_ADD=0; I_STATUS=pass; I_NOTES=""; RUN_STATUS=pass; RUN_NOTES=""; CRASHED=0; CRASH_T=""; RUN_EPOCH0=$(date +%s)
  CUR_VOL=$vol; CUR_MODE=integrity; CUR_DEV=""
  BPREFIX="x1c-$label"; local url="s3://$LUNIX_S3_TEST_BUCKET/$BPREFIX"
  io0=$(ioerrs)
  cell_reset
  case "$kind" in
    point) CRASH_ENV="LUNIX_CRASH_AT=$arg"; planned=1 ;;
    count) CRASH_ENV="LUNIX_CRASH_COUNT=$arg" ;;
    time) CRASH_ENV=""; planned=1 ;;
  esac
  start_lunixd || wedged "lunixd did not start for $label"
  local step_ok=1
  dev_create "$vol" "$VOL_GIB" "$chunk" || { I_NOTES="$I_NOTES;create failed"; step_ok=0; }
  [ "$step_ok" = 1 ] && [ "$late" != 1 ] && { dev_add_backend "$vol" "$url" || { I_NOTES="$I_NOTES;backend add failed"; step_ok=0; }; }
  [ "$step_ok" = 1 ] && { dev_attach "$vol" || { I_NOTES="$I_NOTES;attach failed (no device)"; step_ok=0; }; }
  if [ "$step_ok" = 1 ]; then
    mkfs_fs "$fs" "$CUR_DEV" || { I_NOTES="$I_NOTES;mkfs failed"; step_ok=0; }
  fi
  if [ "$step_ok" = 1 ]; then
    mount_fs "$fs" "$CUR_DEV" "$MNT" || { I_NOTES="$I_NOTES;mount failed"; step_ok=0; }
  fi
  if [ "$step_ok" != 1 ]; then
    crash_seen; [ "$CRASHED" = 0 ] || I_NOTES="$I_NOTES;crashed in the setup"
    I_STATUS=fail; dev_iter_cleanup "$vol"; x_report "$label" "$kind" "$arg" "$fs" "$seed" "$t0" "$io0"; return
  fi
  local fsize=$((256 << 20)); [ "$imp" = 1 ] && fsize=$((512 << 20))
  local rt=$((WL_SECS + POST_SECS + 240)); [ "$kind" = time ] && rt=$((arg + POST_SECS + 240))
  local start=$SECONDS postdl=""
  if [ "$late" = 1 ]; then
    DEV_LIVE_ADD=1
    # live: the volume is attached and mounted, the load has not started (a saturating load keeps the space gate in Slowdown,
    # and the add is refused with "busy" for as long as that lasts); retry for a minute anyway
    for _ in $(seq 1 60); do
      lx_logged add-live backend add "$vol" "$url" --yes --accept-warnings && break
      crash_seen && break
      sleep 1
    done
    crash_seen && { old=$DLOG; RUN_NOTES="$RUN_NOTES;crash in the live add"; }
    wait_ping 90
    if [ "$CRASHED" = 1 ]; then
      dev_wait_recovered "" 180; rc=$?; [ "$rc" = 0 ] || { I_NOTES="$I_NOTES;no recovery after the add crash ($rc)"; I_STATUS=fail; }
    fi
    dev_add_backend "$vol" "$url" || { I_NOTES="$I_NOTES;backend add after the crash failed"; I_STATUS=fail; }
  fi
  dev_load_start "$label" "$fs" "$rt" "$fsize" "$seed"
  chain_tip_sampler "$vol" "$WL_DIR/tips.txt"
  ( while :; do sleep "$GC_EVERY_S"; timeout -k 5 120 "$LUNIX" --socket "$SOCK" gc "$vol" >/dev/null 2>&1; done ) </dev/null >/dev/null 2>&1 &
  GC_PID=$!
  case "$kind" in
    time)
      sleep "$arg"
      wl_alive || I_NOTES="$I_NOTES;load ended before the kill"
      old=$(cat "$ST/daemon.log.path"); dev_kill_daemon
      sleep 1; crash_seen
      dev_wait_recovered "$old" 180; rc=$?
      [ "$rc" = 0 ] || { I_NOTES="$I_NOTES;recovery after the kill: rc $rc"; I_STATUS=fail; }
      postdl=$((SECONDS + POST_SECS)) ;;
    point)
      while :; do
        sleep 0.5
        if [ -z "$postdl" ] && crash_seen; then
          postdl=$((SECONDS + POST_SECS)); old=$(cat "$ST/daemon.log.path")
          say "- crashed after ${CRASH_T}s"
          dev_wait_recovered "" 180; rc=$?
          [ "$rc" = 0 ] || [ "$late" = 1 ] || { I_NOTES="$I_NOTES;recovery after the crash point: rc $rc"; I_STATUS=fail; }
          [ "$rc" = 0 ] || { has_backend "$vol" || [ "$late" != 1 ] || dev_add_backend "$vol" "$url"; }
        fi
        [ -n "$postdl" ] && [ "$SECONDS" -ge "$postdl" ] && break
        [ -z "$postdl" ] && [ $((SECONDS - start)) -ge "$WL_SECS" ] && break
        [ $((SECONDS - t0)) -ge "$RUN_CAP_S" ] && { I_NOTES="$I_NOTES;run cap"; break; }
        wl_alive || { I_NOTES="$I_NOTES;load ended early"; break; }
      done ;;
    count)
      sleep "$WL_SECS" ;;
  esac
  [ "$kind" = time ] && sleep "$POST_SECS"
  wl_alive || I_NOTES="$I_NOTES;the load was not alive at the end of the run"
  stop_gc_loop; chain_tip_sampler_stop
  # the tip once more, then the load is finished (umount, guest fsck, remount, acknowledged fsyncs, umount)
  local tip_end; tip_end=$(bucket_chain_tip "$vol"); [ -z "$tip_end" ] || echo "$(date +%s) $tip_end" >> "$WL_DIR/tips.txt"
  dev_load_finish "$fs"
  ok=$WL_OKRC
  [ "$ok" = 0 ] || I_STATUS=fail
  # the prefix check on the remounted file system
  mount_fs "$fs" "$CUR_DEV" "$MNT" || wedged "remount for the prefix check failed"
  dev_prefix_check "$seed"; PREFIX_RC=$?
  [ "$PREFIX_RC" = 0 ] || { I_STATUS=fail; I_NOTES="$I_NOTES;prefix check: $(tr '\n' ' ' < "$WL_DIR/prefix.err")"; }
  local sha_pre="$OUT/raw/sha-$label-pre.txt"; dev_tree_sha "$MNT" "$sha_pre"
  umount_fs "$MNT"
  chain_tip_monotonic "$WL_DIR/tips.txt" || { I_STATUS=fail; I_NOTES="$I_NOTES;the published tip went back or was never sampled"; }
  TIP_LAST=$(tail -1 "$WL_DIR/tips.txt" 2>/dev/null | awk '{print $2}')
  # detach with release, local fsck, bucket fsck
  [ "$late" = 1 ] || dev_wait_warm "$vol" 300 || I_NOTES="$I_NOTES;the remote half was not armed 300 s after the attach"
  dev_detach_release "$vol"; DREL_RC=$?
  [ "$DREL_RC" = 0 ] || { I_STATUS=fail; I_NOTES="$I_NOTES;detach --release exit $DREL_RC"; }
  for _ in $(seq 1 100); do [ -b "$CUR_DEV" ] || break; sleep 0.1; done
  lunix_fsck "$vol" "$label"; LFSCK_RC=$?
  [ "$LFSCK_RC" = 0 ] || { I_STATUS=fail; I_NOTES="$I_NOTES;lunix fsck --deep (exit $FSCK_RC)"; }
  dev_bucket_fsck "$vol" "$label"; BF_RC=$?
  [ "$BF_RC" = 0 ] || { I_STATUS=fail; I_NOTES="$I_NOTES;fsck --bucket --deep (exit $BFSCK_RC)"; }
  [ "$kind" = count ] && stop_lunixd   # the counts are written at the daemon's clean exit
  # the daemon exits: exactly the planned kill, nothing else
  local nexit; nexit=$(awk '$2 != 0 {c++} END {print c + 0}' "$OUT/sup-exits.log" 2>/dev/null)
  [ "$RUN_STATUS" = fail ] && { I_STATUS=fail; I_NOTES="$I_NOTES;$RUN_NOTES"; }
  [ "$nexit" -le "$planned" ] || { I_STATUS=fail; I_NOTES="$I_NOTES;$nexit daemon exits with a failure status, $planned planned"; }
  if [ "$planned" = 1 ] && [ "$CRASHED" = 0 ]; then
    [ "$I_STATUS" = fail ] || I_STATUS=unreached
  fi
  if [ "$imp" = 1 ] && [ "$I_STATUS" = pass ]; then x_import_check "$vol" "$fs" "$label" "$seed" "$sha_pre" "$url" || I_STATUS=fail; fi
  dev_iter_cleanup "$vol"
  x_report "$label" "$kind" "$arg" "$fs" "$seed" "$t0" "$io0"
}
# x_import_check: the volume is destroyed locally (state and volume directory), imported from the bucket into a fresh daemon
# and attached: the same files bit for bit, the prefix, the acknowledged fsyncs, then released again
x_import_check() {
  local vol=$1 fs=$2 label=$3 seed=$4 sha_pre=$5 url=$6 key="$KEYS/vol.key" f
  f=$(ls "$VOLS"/*/integrity.key 2>/dev/null | head -1); [ -n "$f" ] || { I_NOTES="$I_NOTES;import: no key file"; return 1; }
  cp "$f" "$key"; chmod 600 "$key"
  CRASH_ENV=""; cell_reset   # the local volume and the daemon's state are gone; the bucket is all that is left
  start_lunixd || wedged "lunixd did not start for the import of $label"
  # the CLI import takes a key file as an encrypted-mode credential; an integrity volume needs the raw request (as M16's smoke)
  _cn=$((_cn + 1)); local imp_out="$OUT/lx.$_cn.import.json"
  timeout -k 10 900 "$LUNIXD" ctl --socket "$SOCK" "{\"method\":\"volume_import\",\"params\":{\"name\":\"$vol\",\"url\":\"$url/$VUUID\",\"dir\":\"$VOLS\",\"backend\":\"main\",\"credential\":{\"key_file\":\"$key\",\"mode\":\"integrity\"}}}" > "$imp_out" 2>&1
  grep -q '"volume_imported"' "$imp_out" || { I_NOTES="$I_NOTES;import failed: $(head -c 200 "$imp_out" | tr '\n' ' ')"; return 1; }
  lx_logged attach-imp attach "$vol" --queues "$QUEUES" --key-file "$key" --credential-mode integrity || { I_NOTES="$I_NOTES;attach of the import failed"; return 1; }
  CUR_DEV=$(dev_of "$vol"); [ -b "$CUR_DEV" ] || { I_NOTES="$I_NOTES;no device after the import"; return 1; }
  register_id "${CUR_DEV#/dev/ublkb}"
  mount_fs "$fs" "$CUR_DEV" "$MNT" || { I_NOTES="$I_NOTES;mount of the import failed"; return 1; }
  local rc=0
  dev_tree_sha "$MNT" "$OUT/raw/sha-$label-imp.txt"
  cmp -s "$sha_pre" "$OUT/raw/sha-$label-imp.txt" || { I_NOTES="$I_NOTES;the imported files differ from the detached ones"; rc=1; }
  [ -s "$sha_pre" ] || { I_NOTES="$I_NOTES;no files were hashed"; rc=1; }
  dev_prefix_check "$seed" || { I_NOTES="$I_NOTES;prefix check after the import"; rc=1; }
  python3 -I "$ROOTDIR/fsyncer.py" verify "$MNT/fs1.dat" "$WL_DIR/ack1" > "$WL_DIR/imp-fs1.out" 2>&1 || { I_NOTES="$I_NOTES;fsyncer 1 after the import"; rc=1; }
  python3 -I "$ROOTDIR/fsyncer.py" verify "$MNT/fs2.dat" "$WL_DIR/ack2" > "$WL_DIR/imp-fs2.out" 2>&1 || { I_NOTES="$I_NOTES;fsyncer 2 after the import"; rc=1; }
  umount_fs "$MNT"
  dev_wait_warm "$vol" 600 || I_NOTES="$I_NOTES;the imported volume's remote half was not armed 600 s after the attach"
  dev_detach_release "$vol" || { I_NOTES="$I_NOTES;detach of the import exit $DETACH_RC"; rc=1; }
  for _ in $(seq 1 100); do [ -b "$CUR_DEV" ] || break; sleep 0.1; done
  say "- import check: $(wc -l < "$sha_pre") files compared after the volume was destroyed locally and imported (rc $rc)"
  return $rc
}
# dev_iter_cleanup VOL: nothing of the iteration stays: no mount, no device, no daemon, no bucket data, no local volume
dev_iter_cleanup() {
  stop_gc_loop; chain_tip_sampler_stop
  mountpoint -q "$MNT" 2>/dev/null && timeout -k 10 180 umount "$MNT" 2>/dev/null
  if daemon_alive && [ -n "$(dev_of "$1" 2>/dev/null)" ]; then
    lx detach "$1" --no-wait >> "$OUT/teardown.log" 2>&1
    local i; for i in $(seq 1 300); do [ -b "$(dev_of "$1" 2>/dev/null)" ] || break; sleep 0.1; done
  fi
  stop_lunixd || wedged "the daemon would not stop at the end of an iteration"
  local d
  for d in $(grep -o '/dev/ublkb[0-9]*' "$CREATED_DEVICES" 2>/dev/null | sort -u); do
    [ -b "$d" ] && { echo "iteration cleanup: deleting $d (its daemon is gone)" >> "$OUT/teardown.log"; timeout -k 5 75 "$TESTD" del --id "${d#/dev/ublkb}" --force >> "$OUT/teardown.log" 2>&1; }
  done
  need_safe "$BUCKET_DATA"; rm -rf "${BUCKET_DATA:?}/${BPREFIX:?}"
}
x_report() { # LABEL KIND ARG FS SEED T0 IO0
  local label=$1 kind=$2 arg=$3 fs=$4 seed=$5 t0=$6 io0=$7 io1 dio
  io1=$(ioerrs); dio=$((io1 - io0))
  [ "$dio" = 0 ] || { I_STATUS=fail; I_NOTES="$I_NOTES;$dio I/O errors in the kernel log"; }
  dev_cred_scan || { I_STATUS=fail; I_NOTES="$I_NOTES;a credential value is in a file"; }
  X_DONE=$((X_DONE + 1))
  case "$I_STATUS" in pass) X_PASS=$((X_PASS + 1)) ;; unreached) X_UNREACHED=$((X_UNREACHED + 1)) ;; *) X_FAIL=$((X_FAIL + 1)); FAIL=1 ;; esac
  rec "x1c/$PART/$label" "$I_STATUS" kind="$kind" arg="$arg" fs="$fs" seed="$seed" crashed="$CRASHED" crash_after_s="${CRASH_T:-}" secs=$((SECONDS - t0)) \
      fio_rc="${WL_FIO_RC:-}" fio_errors="${WL_FIO_ERRS:-}" guest_fsck="${WL_FSCK_RC:-}" fsyncer_verify="${WL_VERIFY_RC:-}" prefix_rc="${PREFIX_RC:-}" \
      lunix_fsck="${LFSCK_RC:-}" bucket_fsck="${BF_RC:-}" tip_last="${TIP_LAST:-}" io_errors="$dio" notes="$I_NOTES$RUN_NOTES"
  case "$I_STATUS" in
    pass) pass "$label ($kind $arg on $fs, seed $seed, crashed after ${CRASH_T:-n/a} s, $((SECONDS - t0)) s)" ;;
    unreached) say "- UNREACHED $label: the run ended without the crash of $arg" ;;
    *) fail "$label ($kind $arg on $fs, seed $seed, fio rc ${WL_FIO_RC:-?} errors ${WL_FIO_ERRS:-?}, guest fsck ${WL_FSCK_RC:-?}, fsyncer ${WL_VERIFY_RC:-?}, prefix ${PREFIX_RC:-?};$I_NOTES$RUN_NOTES); command: $CMD, iteration seed $seed" ;;
  esac
  [ "$I_STATUS" = fail ] && [ "$STOP_ON_FAIL" = 1 ] && { say "STOP: the first red iteration ends the invocation (nothing is retried)"; X_STOP=1; }
  return 0
}
X_DONE=0; X_PASS=0; X_FAIL=0; X_UNREACHED=0; X_STOP=0
final() { # the verdict and the record
  local wall=$((SECONDS - T0)) reqs
  say ""; say "## summary ($PART)"
  say "- iterations run: $X_DONE, passed: $X_PASS, failed: $X_FAIL, unreached: $X_UNREACHED, wall ${wall} s"
  say "- requests (gate): $(request_counts | tr -d '\n')"
  say "- disk peak: $(disk_peak) bytes"
  dev_cred_scan; ex $? "no credential value in any file of the run"
  bash "$REPO/spikes/common/ublk-leftovers.sh" > "$OUT/leftovers-end.txt" 2>&1; ex $? "leftovers check after the cell ($(tail -1 "$OUT/leftovers-end.txt"))"
  cell_record "x1c-$PART" "$CMD" "$SEED_BASE" "iterations=$X_DONE" "passed=$X_PASS" "failed=$X_FAIL" "unreached=$X_UNREACHED" "wall_s=$wall" | tee -a "$R" >/dev/null
  say "overall FAIL=$FAIL"; echo "$FAIL" > "$OUT/result.txt"
  cp "$R" "$OUT/summary.md"
  tail -n +1 "$RES"
  exit "$FAIL"
}
rand_in() { local seed=$1 lo=$2 span=$3; RANDOM=$seed; echo $((lo + RANDOM % span)); }

# ---- the file system parts ---------------------------------------------------------------------------------------------
fs_part() { # FS FIRST LAST
  local fs=$1 first=$2 last=$3 i seed chunk kt n
  [ -z "${ITERS:-}" ] || last=$((first + ITERS - 1))
  say ""; say "## $fs iterations $first-$last, each with a kill -9 at a seeded random time (planned $((last - first + 1)))"
  for i in $(seq "$first" "$last"); do
    seed=$((SEED_BASE + i)); chunk=65536; [ $((i % 2)) = 0 ] && chunk=16384
    kt=$(rand_in "$seed" 15 30)
    say ""; say "## iteration $i ($fs, chunk $chunk, kill after ${kt}s, seed $seed)"
    x_iter "$PART-$i" "$fs" "$chunk" time "$kt" "$seed" 1 0
    [ "$X_STOP" = 1 ] && break
  done
  n=$((last - first + 1))
  assert_count "$fs iterations in this part" "$X_PASS" "$n" || { FAIL=1; say "- the part has $X_PASS green of $n planned iterations"; }
}

# ---- the sweep ------------------------------------------------------------------------------------------------------
# Exemption set: registered points that are not swept in a device cell, each with its reason. A point that is exempt here
# and still reached by the counting run is an error (the list would be stale), and a point neither swept nor exempt is a failure.
# 1. the phase 1 points: swept by M15 on phase 1 code (bench/phase1/exit/crashpoints-table.md lists them); their paths are
#    not changed by phase 2 except through the points below.
# 2. the points of the file EXEMPT_PHASE2 below.
EXEMPT_PHASE2="$here/x1c-exempt.txt"
sweep() {
  local all="$OUT/points-all.txt" p1="$OUT/points-p1.txt" p2="$OUT/points-p2.txt" ex="$OUT/points-exempt.txt"
  "$LUNIXD" --list-crashpoints | sort > "$all" || { say "FAIL: no crash points (built without the crashpoints feature)"; FAIL=1; return; }
  awk -F'|' 'NR>2{gsub(/ /,"",$2); if ($2 != "") print $2}' "$REPO/bench/phase1/exit/crashpoints-table.md" | sort > "$p1"
  comm -23 "$all" "$p1" > "$p2"
  grep -v '^#' "$EXEMPT_PHASE2" | awk 'NF{print $1}' | sort > "$ex"
  say "- registered points: $(wc -l < "$all"); phase 1 (exempt, M15): $(comm -12 "$all" "$p1" | wc -l); phase 2: $(wc -l < "$p2"); exempt phase 2: $(comm -12 "$p2" "$ex" | wc -l)"
  [ -z "$(comm -13 "$all" "$ex")" ] || { say "FAIL: the exemption file names points that are not registered: $(comm -13 "$all" "$ex" | tr '\n' ' ')"; FAIL=1; return; }
  # counting runs: the same workload with the daemon counting every point; the live-add variant counts the backendadd points
  say ""; say "## counting run (normal), $WL_SECS s of the workload"
  x_iter count-normal ext4 65536 count "$OUT/counts.normal" $((SEED_BASE + 900)) 0 0
  say "## counting run (live add), $WL_SECS s of the workload"
  x_iter count-late ext4 65536 count "$OUT/counts.late" $((SEED_BASE + 901)) 0 1
  [ "$X_FAIL" = 0 ] || { say "FAIL: a counting run failed"; return; }
  [ -s "$OUT/counts.normal" ] && [ -s "$OUT/counts.late" ] || { say "FAIL: a counting run wrote no counts (the daemon writes them at its clean exit)"; FAIL=1; return; }
  local normal_n late_n; normal_n=$(wc -l < "$OUT/counts.normal"); late_n=$(wc -l < "$OUT/counts.late")
  say "- counted points: normal $normal_n, live add $late_n"
  [ "$PART" = count ] && { cat "$OUT/counts.normal"; echo ---; cat "$OUT/counts.late"; return; }
  : > "$OUT/executed.txt"; : > "$OUT/unreached.txt"
  local -a pts; mapfile -t pts < <(sed -n "${POINTS_FROM:-1},${POINTS_TO:-\$}p" "$p2")
  [ -z "${POINTS:-}" ] || mapfile -t pts < <(tr ' ' '\n' <<< "$POINTS" | sort)
  local p c f late hit n=0
  for p in "${pts[@]}"; do
    [ -n "$p" ] || continue
    grep -qxF "$p" "$ex" && continue
    late=0; f="$OUT/counts.normal"; case "$p" in backendadd.*) late=1; f="$OUT/counts.late" ;; esac
    c=$(awk -v p="$p" '$1==p{print $2}' "$f"); c=${c:-0}
    if [ "$c" = 0 ]; then say "- UNREACHED $p: the counting run never executed it (and it is not exempt)"; echo "$p" >> "$OUT/unreached.txt"; continue; fi
    hit=$(((c + 1) / 2)); n=$((n + 1))
    say ""; say "## point $n: $p hit $hit of $c (middle)$([ "$late" = 1 ] && echo ', live add')"
    x_iter "p$n-$(echo "$p" | tr '.' '_')" ext4 65536 point "$p:$hit" $((SEED_BASE + n)) 0 "$late"
    if [ "$I_STATUS" = unreached ] && [ "$hit" -gt 2 ]; then
      hit=$(((c + 3) / 4)); say "- retry once at hit $hit (a quarter of the count: the first run ended before its middle hit)"
      x_iter "p$n-$(echo "$p" | tr '.' '_')-r" ext4 65536 point "$p:$hit" $((SEED_BASE + n)) 0 "$late"
    fi
    [ "$I_STATUS" = pass ] && echo "$p" >> "$OUT/executed.txt"
    [ "$I_STATUS" = unreached ] && echo "$p" >> "$OUT/unreached.txt"
    [ "$X_STOP" = 1 ] && break
  done
  # the hit set: executed == phase 2 minus the exemption set (a full sweep only)
  if [ -z "${POINTS:-}${POINTS_FROM:-}${POINTS_TO:-}" ] && [ "$X_STOP" = 0 ]; then
    sort -u "$OUT/executed.txt" > "$OUT/executed.s"; comm -23 "$p2" "$ex" > "$OUT/want.txt"
    say ""; say "## the executed hit set"
    say "- executed $(wc -l < "$OUT/executed.s") of $(wc -l < "$OUT/want.txt") phase 2 points that are not exempt"
    if hitset_check "$OUT/want.txt" "$OUT/executed.s"; then pass "the executed hit set equals the registered phase 2 points minus the exemption set"
    else fail "the executed hit set differs from the registered phase 2 points minus the exemption set"; fi
    local reached; reached=$(awk 'NR==FNR{e[$1]=1; next} ($1 in e){print $1}' "$ex" "$OUT/counts.normal" "$OUT/counts.late" 2>/dev/null | sort -u | tr '\n' ' ')
    [ -z "$reached" ] || fail "points in the exemption file that the counting runs reached (the file is stale): $reached"
    assert_count "phase 2 points swept" "$(wc -l < "$OUT/executed.s")" "$(wc -l < "$OUT/want.txt")" || FAIL=1
  fi
}

case "$PART" in
  sweep|count) sweep ;;
  ext4a) fs_part ext4 1 15 ;;
  ext4b) fs_part ext4 16 30 ;;
  xfs) fs_part xfs 31 40 ;;
  smoke) WL_SECS=20; POST_SECS=10; ITERS=${ITERS:-1}; fs_part ext4 1 1 ;;
  *) echo "unknown part $PART" >&2; exit 2 ;;
esac
final
