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
#   sweep     every registered phase 2 crash point once at its "middle" hit, further attempts when unreached (sweep_plan); a
#             counting run per scenario first; the executed set is asserted equal to the list minus the exemption set below,
#             ext4; the counting runs and the sweep are one invocation. Scenarios (x_iter, x_doctor): normal, late, long, recover,
#             import, repair, and the doctored restarts lost, mend, stale, adopt for the points only a scripted event reaches
#   ext4a     iterations 1-15 on ext4, a kill -9 at a seeded random time in each
#   ext4b     iterations 16-30 on ext4 (the same)
#   xfs       iterations 31-40 on xfs (the same)
#   smoke     one ext4 iteration of 15 s (never the gate)
#   count     the counting runs only (print the hit counts, change nothing else)
#   hitset    no root, no daemon: the executed points of the sweep slices kept under $LUNIX_SPIKE_DIR/x1c-counts (one file per
#             slice, written by each sweep invocation) are united and asserted equal to the registered phase 2 points minus the
#             exemption set (the sweep run in slices POINTS_FROM/POINTS_TO is judged here); the sets are printed
#
#   tools/remote.sh -m exit2 root bash -c 'LUNIX_BIN_DIR=<bin> LUNIX_SPIKE_DIR=<scratch> exec bash tests/exit2/x1c.sh PART'
#
# Environment: LUNIX_BIN_DIR, LUNIX_SPIKE_DIR (required), SEED_BASE (default 1700), ITERS (smoke/ext4/xfs: override the count, a
# smoke only), POINTS_FROM/POINTS_TO or POINTS="a b" (sweep slices), STOP_ON_FAIL (default 1).
# Timeouts (LUNIX_ROOT_TIMEOUT of remote.sh): sweep 21600, the others 14400; the script's own cap is 300 s below.
here="$(cd "$(dirname "$0")" && pwd)"
PART=${1:?usage: x1c.sh sweep|ext4a|ext4b|xfs|smoke|count|hitset}
case "$PART" in sweep) : "${SCRIPT_CAP:=21000}" ;; *) : "${SCRIPT_CAP:=14000}" ;; esac
export SCRIPT_CAP
: "${VOL_GIB:=8}" "${QUEUES:=2}" "${COMMIT_INTERVAL_MS:=2000}" "${SEED_BASE:=1700}" "${STOP_ON_FAIL:=1}" "${MKFS_GIB:=12}"
: "${CACHE_CAP_MIN:=1G}" "${GC_EVERY_S:=15}" "${WL_SECS:=75}" "${POST_SECS:=20}" "${RUN_CAP_S:=420}"
: "${WL_LONG:=210}" "${WL_REPAIR:=210}" "${WL_IMPORT:=45}" "${RECOVER_KILL_S:=30}" "${PROVOKE_S:=30}" "${SWEEP_GRACE_MS:=72000}"
export COMMIT_INTERVAL_MS MKFS_GIB
# the sweep and its counting runs use the shortest remote grace the daemon accepts (its floor), so that the delete, repair and
# lost-list points are reached inside one run; the file system parts keep the default grace
case "$PART" in sweep|count) DEV_CFG_EXTRA="gc_remote_grace_ms = $SWEEP_GRACE_MS" ;; *) DEV_CFG_EXTRA="" ;; esac
export DEV_CFG_EXTRA
. "$here/../exit/lib.sh"; . "$here/../exit/crashlib.sh"; . "$here/lib2.sh"; . "$here/devlib.sh"
if [ "$PART" = hitset ]; then
  : "${LUNIX_SPIKE_DIR:?LUNIX_SPIKE_DIR is not set}"
  cdir="$LUNIX_SPIKE_DIR/x1c-counts"; hs_fail=0
  [ -s "$cdir/want.txt" ] || { echo "FAIL hitset: no want.txt (no sweep ran)"; exit 1; }
  ls "$cdir"/executed.* > /dev/null 2>&1 || { echo "FAIL hitset: no executed.* file (no sweep slice ran)"; exit 1; }
  echo "## hit set over the union of the sweep slices"
  for f in "$cdir"/executed.*; do echo "- slice ${f##*/executed.}: $(wc -l < "$f") executed"; done
  sort -u "$cdir"/executed.* > "$cdir/executed-union.txt"
  echo "- registered phase 2 points minus the exemption set: $(wc -l < "$cdir/want.txt"); executed (union): $(wc -l < "$cdir/executed-union.txt")"
  if hitset_check "$cdir/want.txt" "$cdir/executed-union.txt"; then echo "- PASS the executed hit set (union of the slices) equals the registered points minus the exemption set"
  else echo "- FAIL the executed hit set differs from the registered points minus the exemption set"; hs_fail=1; fi
  [ "$(wc -l < "$cdir/executed-union.txt")" = "$(wc -l < "$cdir/want.txt")" ] || { echo "- FAIL count: $(wc -l < "$cdir/executed-union.txt") executed of $(wc -l < "$cdir/want.txt")"; hs_fail=1; }
  echo "EXECUTED-UNION-BEGIN"; cat "$cdir/executed-union.txt"; echo "EXECUTED-UNION-END"
  echo "hitset FAIL=$hs_fail"; exit "$hs_fail"
fi
: "${LUNIX_BIN_DIR:?LUNIX_BIN_DIR is not set}"
export LUNIXD="$LUNIX_BIN_DIR/lunixd-cp"
dev_prepare "x1c-$PART" "$QUEUES"
disk_sampler_start "$LUNIX_X2_DIR" "$ST" "$VOLS" "$OUT"
export LUNIX_X2_DISK_PATHS="$LUNIX_X2_DIR $ST $VOLS $OUT"
T0=$SECONDS
say "# X1-C part $PART ($(date -u +%FT%TZ), kernel $(uname -r | cut -d- -f1), $(nproc) cpus), $VOL_GIB GiB, $QUEUES queues, journal_max $JOURNAL_MAX, cache cap twice the load (at least $CACHE_CAP_MIN)"
CMD="bash tests/exit2/x1c.sh $PART (SEED_BASE=$SEED_BASE)"
IOERR_PAT='I/O error, dev ublkb'
ioerrs() { dmesg 2>/dev/null | grep -c "$IOERR_PAT"; }

# repair_provoke: the newest segment objects of the volume's prefix are removed from the bucket's data directory (an out-of-band
# loss); their local copies stay, so the collector can put them back
repair_provoke() {
  local d f n=0
  d=$(find "$BUCKET_DATA/$BPREFIX" -type d -name segments 2>/dev/null | head -1)
  [ -n "$d" ] || { echo "repair_provoke: no segments directory under the bucket prefix" >> "$OUT/provoke.log"; return 1; }
  need_safe "$d"
  for f in $(ls -t "$d" | head -3); do
    rm -rf "${d:?}/${f:?}"; n=$((n + 1)); echo "removed $f" >> "$OUT/provoke.log"
  done
  echo "provoked $n" >> "$OUT/provoke.log"
}
stop_provoke() {
  [ -n "${PROVOKE_PID:-}" ] && { kill "$PROVOKE_PID" 2>/dev/null; wait "$PROVOKE_PID" 2>/dev/null; PROVOKE_PID=""; }
  [ -n "${CMP_PID:-}" ] && { kill "$CMP_PID" 2>/dev/null; wait "$CMP_PID" 2>/dev/null; CMP_PID=""; }
  return 0
}

# ---- one iteration ---------------------------------------------------------------------------------------------------
# x_iter LABEL FS CHUNK KIND ARG SEED IMPORT LATE
#   KIND  time   ARG = seconds into the load of the kill -9
#         point  ARG = point:hit (the daemon kills itself there)
#         count  ARG = the counts file ("" kills nothing; the counts are written at the clean exit)
# SCN (a global) is the scenario the run provokes; the point and count kinds work in each:
#   normal   the load for WL_SECS                       late     the same, the backend added live before the load
#   long     the load for WL_LONG s (remote deletes)    recover  a kill -9 at RECOVER_KILL_S, the point or counter is in the
#                                                       recovery start (the second daemon)
#   import   a short load, clean detach, the volume destroyed locally and imported again: the point or counter is in the
#            importing daemon (import, warm-up, adopt)
#   repair   the load; after PROVOKE_S s the newest segment objects are removed from the bucket out of band and the collector
#            compares the bucket every GC_EVERY_S s (repair, lost-list marker)
# Sets I_STATUS (pass, fail, unreached), I_NOTES and the fields of rec.
x_iter() {
  local label=$1 fs=$2 chunk=$3 kind=$4 arg=$5 seed=$6 imp=$7 late=$8
  case "${SCN:-normal}" in lost|mend|stale|adopt) x_doctor "$SCN" "$label" "$kind" "$arg" "$seed"; return ;; esac
  local vol=x1c rc ok=0 t0=$SECONDS io0 old planned=0 wl=$WL_SECS want_crashes=0
  case "${SCN:-normal}" in late) late=1 ;; long) wl=$WL_LONG ;; repair) wl=$WL_REPAIR ;; import) wl=$WL_IMPORT ;; esac
  IMP_ENV=""; IMP_ENV2=""; IMP_CRASHED=0; CRASH_ENV2=""
  DEV_LIVE_ADD=0; I_STATUS=pass; I_NOTES=""; RUN_STATUS=pass; RUN_NOTES=""; CRASHED=0; CRASH_T=""; RUN_EPOCH0=$(date +%s)
  CUR_VOL=$vol; CUR_MODE=integrity; CUR_DEV=""; DEV_ATTACH_EXTRA=""
  BPREFIX="x1c-$label"; local url="s3://$LUNIX_S3_TEST_BUCKET/$BPREFIX"
  io0=$(ioerrs); X_IO0=$io0
  cell_reset
  CRASH_ENV=""
  case "$kind" in
    point) want_crashes=1 ;;
    time) planned=1 ;;
  esac
  case "${SCN:-normal}" in
    recover)  # the kill -9 is planned; the point or counter is in the recovery start
      planned=1
      case "$kind" in point) CRASH_ENV2="LUNIX_CRASH_AT=$arg"; planned=2 ;; count) CRASH_ENV2="LUNIX_CRASH_COUNT=$arg" ;; esac ;;
    import)   # the importing daemon has it
      case "$kind" in point) IMP_ENV="LUNIX_CRASH_AT=$arg" ;; count) IMP_ENV="LUNIX_CRASH_COUNT=$arg" ;; esac; imp=1; want_crashes=0; kind=imwait
      # a point of the restart that follows a crash at IMP_FIRST (the warm-up adopts a run file the first pass renamed and died
      # before the swap): the importing daemon crashes at IMP_FIRST, the daemon that restarts carries the point
      [ -z "${IMP_FIRST:-}" ] || { IMP_ENV="LUNIX_CRASH_AT=$IMP_FIRST"; IMP_ENV2="LUNIX_CRASH_AT=$arg"; } ;;
    *)
      case "$kind" in point) CRASH_ENV="LUNIX_CRASH_AT=$arg"; planned=1 ;; count) CRASH_ENV="LUNIX_CRASH_COUNT=$arg" ;; esac ;;
  esac
  # the cache cap fits the load: a load that outruns the cap waits for the evictor (--on-full wait), and the evictor evicts an
  # uploaded segment only after the remote grace, a stall that aborts the guest journal (seen: 2 GiB of files under 1 GiB).
  # The 1 GiB load of the other scenarios runs under CACHE_CAP_MIN (the counting runs of g2 passed that way and reach the
  # evict points); a load of 512 MiB writers (the import scenario and the file system parts) gets twice its size.
  local fsize=$((256 << 20)) CACHE_MAX; CACHE_MAX=$(numfmt --from=iec "$CACHE_CAP_MIN")
  [ "$imp" = 1 ] && { fsize=$((512 << 20)); CACHE_MAX=$(dev_cap_for $((fsize * 4)) "$CACHE_MAX"); }
  start_lunixd || wedged "lunixd did not start for $label"
  local step_ok=1
  dev_create "$vol" "$VOL_GIB" "$chunk" || { I_NOTES="$I_NOTES;create failed"; step_ok=0; }
  [ "$step_ok" = 1 ] && [ "$late" != 1 ] && { dev_add_backend "$vol" "$url" || { I_NOTES="$I_NOTES;backend add failed"; step_ok=0; }; }
  [ "$step_ok" = 1 ] && { dev_attach "$vol" || { I_NOTES="$I_NOTES;attach failed (no device)"; step_ok=0; }; }
  [ "$step_ok" != 1 ] || dev_watch_start "$vol"
  if [ "$step_ok" = 1 ]; then
    mkfs_fs "$fs" "$CUR_DEV" || { I_NOTES="$I_NOTES;mkfs failed"; step_ok=0; }
  fi
  if [ "$step_ok" = 1 ]; then
    mount_fs "$fs" "$CUR_DEV" "$MNT" || { I_NOTES="$I_NOTES;mount failed"; step_ok=0; }
  fi
  dev_imp_watch_stop
  if [ "$step_ok" != 1 ]; then
    crash_seen; [ "$CRASHED" = 0 ] || I_NOTES="$I_NOTES;crashed in the setup"
    I_STATUS=fail; dev_iter_cleanup "$vol"; x_report "$label" "$kind" "$arg" "$fs" "$seed" "$t0" "$io0"; return
  fi
  local rt=$((wl + POST_SECS + 240)); [ "$kind" = time ] && rt=$((arg + POST_SECS + 240))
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
      # a crash past the flip of the add leaves the volume not recovered at start (status 2): dev_recover attaches it again with
      # --reclaim before anything touches the device (the harness never leaves it to block); the add is finished first (a volume
      # takes --reclaim only with a backend)
      dev_recover "$vol" "" 180 "$url"; rc=$?; [ "$rc" = 0 ] || [ "$rc" = 2 ] || { I_NOTES="$I_NOTES;no recovery after the add crash ($rc)"; I_STATUS=fail; }
    fi
    dev_add_backend "$vol" "$url" || { I_NOTES="$I_NOTES;backend add after the crash failed"; I_STATUS=fail; }
  fi
  dev_watch_start "$vol"
  dev_load_start "$label" "$fs" "$rt" "$fsize" "$seed"
  dev_imp_watch_stop
  chain_tip_sampler "$vol" "$WL_DIR/tips.txt"
  ( while :; do sleep "$GC_EVERY_S"; timeout -k 5 120 "$LUNIX" --socket "$SOCK" gc "$vol" >/dev/null 2>&1; done ) </dev/null >/dev/null 2>&1 &
  GC_PID=$!
  if [ "${SCN:-normal}" = repair ]; then
    ( sleep "$PROVOKE_S"; repair_provoke ) </dev/null >/dev/null 2>&1 &
    PROVOKE_PID=$!
    ( while :; do sleep "$GC_EVERY_S"; { date +%T; timeout -k 5 120 "$LUNIX" --socket "$SOCK" gc "$vol" --bucket-compare; } >> "$OUT/compare.log" 2>&1; done ) </dev/null >/dev/null 2>&1 &
    CMP_PID=$!
  fi
  if [ "${SCN:-normal}" = recover ] && [ "$kind" != time ]; then
    # kill -9 of the serving daemon; the recovery start (second daemon) carries the point or the counter
    sleep "$RECOVER_KILL_S"
    old=$(cat "$ST/daemon.log.path"); dev_kill_daemon
    sleep 1; crash_seen
    kind_orig=$kind; kind=recover_$kind
  fi
  case "$kind" in
    recover_point|recover_count)
      local rstart=$SECONDS
      dev_recover "$vol" "$old" 180; rc=$?
      [ "$rc" = 0 ] || { I_NOTES="$I_NOTES;recovery after the kill: rc $rc"; I_STATUS=fail; }
      while [ $((SECONDS - rstart)) -lt "$wl" ]; do
        sleep 0.5
        if [ "$kind" = recover_point ] && [ "$(crashes_seen)" -ge 2 ] && [ -z "$postdl" ]; then
          say "- the recovery start crashed at the point"
          dev_recover "$vol" "" 180; rc=$?
          [ "$rc" = 0 ] || { I_NOTES="$I_NOTES;recovery after the point: rc $rc"; I_STATUS=fail; }
          postdl=$((SECONDS + POST_SECS))
        fi
        [ -n "$postdl" ] && [ "$SECONDS" -ge "$postdl" ] && break
        wl_alive || { I_NOTES="$I_NOTES;load ended early"; break; }
      done
      kind=$kind_orig ;;
    time)
      sleep "$arg"
      wl_alive || I_NOTES="$I_NOTES;load ended before the kill"
      old=$(cat "$ST/daemon.log.path"); dev_kill_daemon
      sleep 1; crash_seen
      dev_recover "$vol" "$old" 180; rc=$?
      [ "$rc" = 0 ] || { I_NOTES="$I_NOTES;recovery after the kill: rc $rc"; I_STATUS=fail; }
      postdl=$((SECONDS + POST_SECS)) ;;
    point)
      while :; do
        sleep 0.5
        if [ -z "$postdl" ] && crash_seen; then
          postdl=$((SECONDS + POST_SECS)); old=$(cat "$ST/daemon.log.path")
          say "- crashed after ${CRASH_T}s"
          dev_recover "$vol" "" 180 "$([ "$late" = 1 ] && echo "$url")"; rc=$?
          [ "$rc" = 0 ] || { [ "$late" = 1 ] && [ "$rc" != 3 ]; } || { I_NOTES="$I_NOTES;recovery after the crash point: rc $rc"; I_STATUS=fail; }
          [ "$rc" = 0 ] || { has_backend "$vol" || [ "$late" != 1 ] || dev_add_backend "$vol" "$url"; }
        fi
        [ -n "$postdl" ] && [ "$SECONDS" -ge "$postdl" ] && break
        [ -z "$postdl" ] && [ $((SECONDS - start)) -ge "$wl" ] && break
        [ $((SECONDS - t0)) -ge "$RUN_CAP_S" ] && { I_NOTES="$I_NOTES;run cap"; break; }
        wl_alive || { I_NOTES="$I_NOTES;load ended early"; break; }
      done ;;
    count|imwait)
      sleep "$wl" ;;
  esac
  [ "$kind" = time ] && sleep "$POST_SECS"
  wl_alive || I_NOTES="$I_NOTES;the load was not alive at the end of the run"
  stop_gc_loop; stop_provoke; chain_tip_sampler_stop
  dev_watch_start "$vol"   # a point that fires only now: the checks below must not block for good
  # the tip once more, then the load is finished (umount, guest fsck, remount, acknowledged fsyncs, umount)
  local tip_end; tip_end=$(bucket_chain_tip "$vol"); [ -z "$tip_end" ] || [ "$tip_end" = 0 ] || echo "$(date +%s) $tip_end" >> "$WL_DIR/tips.txt"
  dev_load_finish "$fs"
  ok=$WL_OKRC
  [ "$ok" = 0 ] || I_STATUS=fail
  # the prefix check on the remounted file system
  mount_fs "$fs" "$CUR_DEV" "$MNT" || wedged "remount for the prefix check failed"
  dev_prefix_check "$seed"; PREFIX_RC=$?
  [ "$PREFIX_RC" = 0 ] || { I_STATUS=fail; I_NOTES="$I_NOTES;prefix check: $(tr '\n' ' ' < "$WL_DIR/prefix.err")"; }
  local sha_pre="$OUT/raw/sha-$label-pre.txt"; dev_tree_sha "$MNT" "$sha_pre"
  umount_fs "$MNT"
  # after a live backend add the remote half (the publishing of cuts) starts only at the next attach (attach-matrix.md, "After a
  # live backend add"): the daemon reports no published tip during the load, and an empty sample file is no failure there
  if [ "$late" = 1 ] && [ ! -s "$WL_DIR/tips.txt" ]; then I_NOTES="$I_NOTES;late: no published tip during the load"
  else chain_tip_monotonic "$WL_DIR/tips.txt" || { I_STATUS=fail; I_NOTES="$I_NOTES;the published tip went back or was never sampled"; }; fi
  TIP_LAST=$(tail -1 "$WL_DIR/tips.txt" 2>/dev/null | awk '{print $2}')
  # detach with release, local fsck, bucket fsck
  [ "$late" = 1 ] || dev_wait_warm "$vol" 300 || I_NOTES="$I_NOTES;the remote half was not armed 300 s after the attach"
  dev_imp_watch_stop
  [ ! -e "$OUT/imp-dev-changed" ] || { I_STATUS=fail; I_NOTES="$I_NOTES;another device after the reattach"; }
  dev_detach_crashsafe "$vol"; DREL_RC=$?
  [ "$DREL_RC" = 0 ] || { I_STATUS=fail; I_NOTES="$I_NOTES;detach --release exit $DREL_RC"; }
  for _ in $(seq 1 100); do [ -b "$CUR_DEV" ] || break; sleep 0.1; done
  lunix_fsck "$vol" "$label"; LFSCK_RC=$?
  [ "$LFSCK_RC" = 0 ] || { I_STATUS=fail; I_NOTES="$I_NOTES;lunix fsck --deep (exit $FSCK_RC)"; }
  dev_bucket_fsck "$vol" "$label"; BF_RC=$?
  [ "$BF_RC" = 0 ] || { I_STATUS=fail; I_NOTES="$I_NOTES;fsck --bucket --deep (exit $BFSCK_RC)"; }
  # the daemon is stopped before its exits are judged, so that none comes after the verdict (and the counts are written at
  # its clean exit)
  stop_lunixd || wedged "the daemon would not stop before the verdict of $label"
  crash_seen
  # the daemon exits: exactly the planned kill, nothing else
  local nexit; nexit=$(awk '$2 != 0 {c++} END {print c + 0}' "$OUT/sup-exits.log" 2>/dev/null)
  [ "$RUN_STATUS" = fail ] && { I_STATUS=fail; I_NOTES="$I_NOTES;$RUN_NOTES"; }
  [ "$nexit" -le "$planned" ] || { I_STATUS=fail; I_NOTES="$I_NOTES;$nexit daemon exits with a failure status, $planned planned"; }
  if [ "$want_crashes" = 1 ] && [ "$nexit" -lt "$planned" ]; then
    [ "$I_STATUS" = fail ] || I_STATUS=unreached
  fi
  [ "$kind" = time ] && [ "$CRASHED" = 0 ] && { [ "$I_STATUS" = fail ] || I_STATUS=unreached; }
  if [ "$imp" = 1 ] && [ "$I_STATUS" = pass ]; then
    x_import_check "$vol" "$fs" "$label" "$seed" "$sha_pre" "$url" || I_STATUS=fail
    if [ "${SCN:-normal}" = import ] && [ "$IMP_ENV" != "${IMP_ENV#LUNIX_CRASH_AT}" ] && [ "$IMP_CRASHED" = 0 ] && [ "$I_STATUS" = pass ]; then I_STATUS=unreached; fi
    if [ -n "$IMP_ENV2" ] && [ "$(crashes_seen)" -lt 2 ] && [ "$I_STATUS" = pass ]; then I_STATUS=unreached; fi
  fi
  dev_iter_cleanup "$vol"
  x_report "$label" "$kind" "$arg" "$fs" "$seed" "$t0" "$io0"
}
# ---- the doctored restarts: lost list, repair, stale and adopting local state ----------------------------------------------
# Points that only a scripted event reaches (the in-process cell X1-A scripts the same events, tests/exit2_x1.rs): the volume
# is written, detached with release and the daemon stopped; then the volume directory is doctored and the daemon started
# again (with the crash point or the counter), the volume attached:
#   lost    state/gc/condemned is garbage: the collector writes the lost-list marker and the compare clears it
#           (gc.lost.*); a writer ticks on the mount so that new cuts give the clearing pass a reason to run
#   mend    a condemned list names the newest segment, which is still referenced, and its bucket object is removed: the
#           collector asks the publisher to repair it and unlists it (sync.repair.*, gc.remote.repair.*)
#   stale   the local volume is put back to a copy taken before a second attach with writes: the bucket is ahead, a full
#           offline reconcile (reconcile.after_journal .. after_window, after_aside) and the adoption of the local index runs the
#           warm-up finds (index.adopt_local.after_swap)
#   adopt   the same, with a second attach that wrote nothing and was killed (-9) right after it: the bucket holds the
#           EPOCH control commit only above the local tip, nothing local above it: the online adopt (reconcile.after_adopt)
# After it: the files are those the bucket holds (compared bit for bit with the tree hashed at the last detach), the guest
# fsck, `lunix fsck --deep` and the bucket fsck are clean.
x_doc_write() { dev_guard x_doc_write 300 x_doc_write_ "$@"; }
x_doc_write_() { # TAG MIB: files of random bytes on the mount, synced
  local i
  for i in 1 2 3 4; do dd if=/dev/urandom of="$MNT/$1-$i.dat" bs=1M count="$2" conv=fsync 2>/dev/null || return 1; done
  sync; return 0
}
x_doc_cycle_end() { # VOL: unmount, wait for the remote half, detach with release
  umount_fs "$MNT"
  dev_wait_warm "$1" 300 || I_NOTES="$I_NOTES;the remote half was not armed"
  dev_detach_release "$1" || { I_NOTES="$I_NOTES;detach --release exit $DETACH_RC"; I_STATUS=fail; }
  local _i; for _i in $(seq 1 100); do [ -b "$CUR_DEV" ] || break; sleep 0.1; done
}
x_doctor() {
  local mode=$1 label=$2 kind=$3 arg=$4 seed=$5
  local vol=x1c fs=ext4 t0=$SECONDS io0 planned=0 want_crashes=0 step_ok=1 d snap="$LUNIX_X2_DIR/snap" expect_sha="$OUT/raw/sha-$label-want.txt"
  local CACHE_MAX; CACHE_MAX=$(numfmt --from=iec "$CACHE_CAP_MIN")
  DEV_LIVE_ADD=0; I_STATUS=pass; I_NOTES=""; RUN_STATUS=pass; RUN_NOTES=""; CRASHED=0; CRASH_T=""; RUN_EPOCH0=$(date +%s)
  CUR_VOL=$vol; CUR_MODE=integrity; CUR_DEV=""; IMP_ENV=""; IMP_CRASHED=0; CRASH_ENV2=""; DEV_ATTACH_EXTRA=""
  WL_FIO_RC=""; WL_FIO_ERRS=""; WL_FSCK_RC=""; WL_VERIFY_RC=""; PREFIX_RC=""; LFSCK_RC=""; BF_RC=""; TIP_LAST=""
  BPREFIX="x1c-$label"; local url="s3://$LUNIX_S3_TEST_BUCKET/$BPREFIX"
  io0=$(ioerrs); X_IO0=$io0; cell_reset; CRASH_ENV=""
  case "$kind" in point) want_crashes=1; planned=1 ;; esac
  start_lunixd || wedged "lunixd did not start for $label"
  dev_create "$vol" "$VOL_GIB" 65536 || { I_NOTES="$I_NOTES;create failed"; step_ok=0; }
  [ "$step_ok" = 1 ] && { dev_add_backend "$vol" "$url" || { I_NOTES="$I_NOTES;backend add failed"; step_ok=0; }; }
  [ "$step_ok" = 1 ] && { dev_attach "$vol" || { I_NOTES="$I_NOTES;attach failed"; step_ok=0; }; }
  [ "$step_ok" = 1 ] && { mkfs_fs "$fs" "$CUR_DEV" || { I_NOTES="$I_NOTES;mkfs failed"; step_ok=0; }; }
  [ "$step_ok" = 1 ] && { mount_fs "$fs" "$CUR_DEV" "$MNT" || { I_NOTES="$I_NOTES;mount failed"; step_ok=0; }; }
  [ "$step_ok" = 1 ] && { x_doc_write a 24 || { I_NOTES="$I_NOTES;the first write failed"; step_ok=0; }; }
  if [ "$step_ok" != 1 ]; then I_STATUS=fail; dev_iter_cleanup "$vol"; x_report "$label" "$kind" "$arg" "$fs" "$seed" "$t0" "$io0"; return; fi
  dev_tree_sha "$MNT" "$expect_sha"
  x_doc_cycle_end "$vol"
  local vdir; vdir=$(vol_dir "$vol")
  stop_lunixd || wedged "the daemon would not stop (doctored restart of $label)"
  case "$mode" in
    stale|adopt)
      # the local copy of this state; the second cycle moves the bucket ahead of it
      rm -rf "$snap"; mkdir -p "$snap"
      cp -a --sparse=always "$VOLS" "$snap/vols"; cp -a --sparse=always "$ST/state" "$snap/state"
      start_lunixd || wedged "lunixd did not start for the second cycle of $label"
      dev_attach "$vol" || { I_NOTES="$I_NOTES;attach of the second cycle failed"; I_STATUS=fail; }
      if [ "$mode" = stale ] && [ "$I_STATUS" = pass ]; then
        mount_fs "$fs" "$CUR_DEV" "$MNT" && x_doc_write b 24 || { I_NOTES="$I_NOTES;the second write failed"; I_STATUS=fail; }
        dev_tree_sha "$MNT" "$expect_sha"
      fi
      if [ "$I_STATUS" = pass ] && [ "$mode" = stale ]; then x_doc_cycle_end "$vol"
      elif [ "$I_STATUS" = pass ]; then
        # the attach published the EPOCH commit and nothing else: the daemon is killed (-9, the supervisor stopped first), its
        # device deleted; the bucket holds control commits only above the local tip
        sleep 10; touch "$ST/sup.stop"; kill -KILL "$(cat "$ST/daemon.pid")" 2>/dev/null
      fi
      stop_lunixd || wedged "the daemon would not stop after the second cycle of $label"
      for d in $(grep -o '/dev/ublkb[0-9]*' "$CREATED_DEVICES" 2>/dev/null | sort -u); do
        [ -b "$d" ] && { echo "doctor: deleting $d (its daemon is gone)" >> "$OUT/teardown.log"; timeout -k 5 75 "$TESTD" del --id "${d#/dev/ublkb}" --force >> "$OUT/teardown.log" 2>&1; }
      done
      rm -rf "${VOLS:?}" "${ST:?}/state"; mv "$snap/vols" "$VOLS"; mv "$snap/state" "$ST/state"; rmdir "$snap" ;;
    lost)
      need_safe "$vdir"; printf 'not a list' > "$vdir/state/gc/condemned" ;;
    mend)
      local segf seg bytes
      segf=$(ls "$vdir/segments" 2>/dev/null | grep -E '^[0-9a-f]{16}\.seg$' | sort | tail -1); segf=${segf%.seg}
      [ -n "$segf" ] || { I_NOTES="$I_NOTES;no local segment to doctor"; I_STATUS=fail; }
      if [ -n "$segf" ]; then
        bytes=$(stat -c %s "$vdir/segments/$segf.seg"); MEND_SEG=$segf
        python3 -I "$here/condemned.py" "$vdir/state/gc/condemned" "$segf" "$bytes" || { I_NOTES="$I_NOTES;condemned.py failed"; I_STATUS=fail; }
        local bd; bd=$(find "$BUCKET_DATA/$BPREFIX" -type d -name segments | head -1)
        if [ -n "$bd" ] && [ -e "$bd/$segf" ]; then need_safe "$bd"; rm -rf "${bd:?}/${segf:?}"; echo "removed $segf" >> "$OUT/provoke.log"
        else I_NOTES="$I_NOTES;the bucket holds no object $segf"; I_STATUS=fail; fi
      fi ;;
  esac
  [ "$I_STATUS" = pass ] || { dev_iter_cleanup "$vol"; x_report "$label" "$kind" "$arg" "$fs" "$seed" "$t0" "$io0"; return; }
  # the doctored restart: the daemon carries the point or the counter
  case "$kind" in point) CRASH_ENV="LUNIX_CRASH_AT=$arg" ;; count) CRASH_ENV="LUNIX_CRASH_COUNT=$arg" ;; esac
  start_lunixd || wedged "lunixd did not start after the doctoring of $label"
  CRASH_ENV=""
  # a local copy put back after a killed daemon of a later epoch: its lease is waited out
  [ "$mode" = adopt ] && DEV_ATTACH_EXTRA="--wait"
  dev_attach "$vol" || { I_NOTES="$I_NOTES;attach after the doctoring failed"; I_STATUS=fail; }
  DEV_ATTACH_EXTRA=""
  crash_seen
  if [ "$I_STATUS" = pass ]; then
    dev_watch_start "$vol"
    local w0=$SECONDS tick="" seen=0 quiet=0 queued back=1 bd=""
    if [ "$mode" = mend ]; then
      # no writes while the repair runs (the segment must stay referenced); passes on request until the object is back
      back=0; bd=$(find "$BUCKET_DATA/$BPREFIX" -type d -name segments | head -1)
      while [ $((SECONDS - w0)) -lt 300 ]; do
        [ -e "$bd/$MEND_SEG" ] && { back=1; break; }
        timeout -k 5 120 "$LUNIX" --socket "$SOCK" gc "$vol" >/dev/null 2>&1
        sleep 3
      done
      w0=$SECONDS
    fi
    mount_fs "$fs" "$CUR_DEV" "$MNT" || { I_NOTES="$I_NOTES;mount after the doctoring failed"; I_STATUS=fail; }
    # ticks on the mount: an index run the bucket lacks waits for the next FULL that names it, and the clearing pass needs a
    # reason to run (a new tip), so cuts go on until the marker stays away and no repair is queued (X1-A: "no repair is
    # pending"); a detach in the middle of it is not durable
    ( while :; do dd if=/dev/urandom of="$MNT/tick.dat" bs=64k count=2 conv=fsync 2>/dev/null; sleep 5; done ) </dev/null >/dev/null 2>&1 &
    tick=$!; TICK_PID=$tick
    while [ $((SECONDS - w0)) -lt "${DOCTOR_WAIT_S:-480}" ]; do
      if [ -e "$vdir/state/gc/lost" ]; then seen=1; quiet=0
      else
        queued=$(status_json "$vol" 2>/dev/null | jq -r '.backend.remote_gc.repair.queued // 0')
        [ "${queued:-x}" = 0 ] && [ "$back" = 1 ] && quiet=$((quiet + 1)) || quiet=0
        [ "$quiet" -ge 4 ] && { [ "$mode" != lost ] || [ "$seen" = 1 ] || [ $((SECONDS - w0)) -ge 120 ]; } && break
      fi
      timeout -k 5 120 "$LUNIX" --socket "$SOCK" gc "$vol" >/dev/null 2>&1   # a pass on request: the repair, the listed objects
      timeout -k 5 120 "$LUNIX" --socket "$SOCK" gc "$vol" --bucket-compare >> "$OUT/compare.log" 2>&1
      sleep 5
    done
    kill "$tick" 2>/dev/null; wait "$tick" 2>/dev/null; TICK_PID=""
    [ "$back" = 1 ]; ex $? "${mode}: the removed object is back / nothing was removed (waited $((SECONDS - w0)) s)" || { I_STATUS=fail; I_NOTES="$I_NOTES;the removed object was not repaired"; }
    [ "$quiet" -ge 4 ]; ex $? "${mode}: the marker stays away and no repair is queued (marker seen $seen)" || { I_STATUS=fail; I_NOTES="$I_NOTES;the collector did not settle"; }
    [ "$mode" != lost ] || [ "$seen" = 1 ]; ex $? "${mode}: the lost-list marker was written" || { I_STATUS=fail; I_NOTES="$I_NOTES;no lost-list marker"; }
    # the tick file is not part of the tree compared below
    dev_guard rm-tick 300 rm -f "$MNT/tick.dat"; dev_guard sync 300 sync; dev_tree_sha "$MNT" "$OUT/raw/sha-$label-got.txt"; umount_fs "$MNT"
    cmp -s "$expect_sha" "$OUT/raw/sha-$label-got.txt" && [ -s "$expect_sha" ] || { I_STATUS=fail; I_NOTES="$I_NOTES;the files differ from the tree of the last detach"; }
    guest_fsck "$fs" "$CUR_DEV"; WL_FSCK_RC=$?
    [ "$WL_FSCK_RC" = 0 ] || { I_STATUS=fail; I_NOTES="$I_NOTES;guest fsck $WL_FSCK_RC"; }
    dev_wait_warm "$vol" 300 || I_NOTES="$I_NOTES;the remote half was not armed"
    dev_imp_watch_stop
    [ ! -e "$OUT/imp-dev-changed" ] || { I_STATUS=fail; I_NOTES="$I_NOTES;another device after the reattach"; }
    dev_detach_crashsafe "$vol"; DREL_RC=$?
    [ "$DREL_RC" = 0 ] || { I_STATUS=fail; I_NOTES="$I_NOTES;detach --release exit $DREL_RC"; }
    for _ in $(seq 1 100); do [ -b "$CUR_DEV" ] || break; sleep 0.1; done
    lunix_fsck "$vol" "$label"; LFSCK_RC=$?
    [ "$LFSCK_RC" = 0 ] || { I_STATUS=fail; I_NOTES="$I_NOTES;lunix fsck --deep (exit $FSCK_RC, $(dev_fsck_bad "$OUT/raw/fsck-$label.json" "$(dev_local_fsck_allowed)"))"; }
    dev_bucket_fsck "$vol" "$label"; BF_RC=$?
    [ "$BF_RC" = 0 ] || { I_STATUS=fail; I_NOTES="$I_NOTES;fsck --bucket --deep (exit $BFSCK_RC)"; }
  fi
  stop_lunixd || wedged "the daemon would not stop before the verdict of $label"   # as in x_iter
  crash_seen
  local nexit; nexit=$(awk '$2 != 0 {c++} END {print c + 0}' "$OUT/sup-exits.log" 2>/dev/null)
  [ "$RUN_STATUS" = fail ] && { I_STATUS=fail; I_NOTES="$I_NOTES;$RUN_NOTES"; }
  [ "$nexit" -le "$planned" ] || { I_STATUS=fail; I_NOTES="$I_NOTES;$nexit daemon exits with a failure status, $planned planned"; }
  if [ "$want_crashes" = 1 ] && [ "$nexit" -lt "$planned" ]; then [ "$I_STATUS" = fail ] || I_STATUS=unreached; fi
  dev_iter_cleanup "$vol"
  x_report "$label" "$kind" "$arg" "$fs" "$seed" "$t0" "$io0"
}
# x_import_check: the volume is destroyed locally (state and volume directory), imported from the bucket into a fresh daemon
# and attached: the same files bit for bit, the prefix, the acknowledged fsyncs, then released again
x_import_check() {
  local vol=$1 fs=$2 label=$3 seed=$4 sha_pre=$5 url=$6 key="$KEYS/vol.key" f
  f=$(ls "$VOLS"/*/integrity.key 2>/dev/null | head -1); [ -n "$f" ] || { I_NOTES="$I_NOTES;import: no key file"; return 1; }
  cp "$f" "$key"; chmod 600 "$key"
  # from here on every attach of this volume (this function, the watcher, dev_detach_release, the self-clean) has the credential
  DEV_ATTACH_EXTRA="--key-file $key --credential-mode integrity"
  CRASH_ENV=${IMP_ENV:-}; CRASH_ENV2=${IMP_ENV2:-}; cell_reset   # the local volume and the daemon's state are gone; the bucket is all that is left
  start_lunixd || wedged "lunixd did not start for the import of $label"
  # the CLI import takes a key file as an encrypted-mode credential; an integrity volume needs the raw request (as M16's smoke)
  local t imp_out
  for t in 1 2 3; do
    _cn=$((_cn + 1)); imp_out="$OUT/lx.$_cn.import.json"
    timeout -k 10 900 "$LUNIXD" ctl --socket "$SOCK" "{\"method\":\"volume_import\",\"params\":{\"name\":\"$vol\",\"url\":\"$url/$VUUID\",\"dir\":\"$VOLS\",\"backend\":\"main\",\"credential\":{\"key_file\":\"$key\",\"mode\":\"integrity\"}}}" > "$imp_out" 2>&1
    grep -q '"volume_imported"' "$imp_out" && break
    # the importing daemon may have crashed at the point: the supervisor restarts it plain, the import is repeated (or the
    # volume is there already when the crash came after the registry)
    sleep 1; crash_seen && IMP_CRASHED=1
    wait_ping 90
    vol_exists "$vol" && break
  done
  crash_seen && IMP_CRASHED=1
  for t in 1 2 3; do wait_ping 90; vol_exists "$vol" && break; sleep 1; done
  vol_exists "$vol" || { I_NOTES="$I_NOTES;import failed: $(head -c 200 "$imp_out" | tr '\n' ' ')"; return 1; }
  # The armed point can fire at any moment from here, also just after the attach has returned. One attacher at a time: the
  # watcher runs from before the first attach but is held while the loop below attaches; then it takes over (devlib.sh). The
  # volume has its device by the attach or by the watcher, within 90 s. (An early return: dev_iter_cleanup stops the watcher.)
  dev_watch_start "$vol" held
  local a d="" until
  for a in 1 2 3; do
    # shellcheck disable=SC2086
    lx_logged attach-imp attach "$vol" --queues "$QUEUES" $DEV_ATTACH_EXTRA $([ "$a" = 1 ] || echo --reclaim) && break
    sleep 1; crash_seen && IMP_CRASHED=1
    wait_ping 90
  done
  rm -f "$OUT/imp-attach.busy"
  until=$((SECONDS + 90))
  while :; do
    d=$(LX_TIMEOUT=30 dev_of "$vol"); dev_blk "$d" && break
    [ "$SECONDS" -lt "$until" ] || { I_NOTES="$I_NOTES;attach of the import failed: no device after 90 s"; return 1; }
    sleep 0.2
  done
  CUR_DEV=$d; echo "$d" > "$OUT/imp-dev"
  register_id "${CUR_DEV#/dev/ublkb}"
  local rc=0
  x_import_steps "$vol" "$fs" "$label" "$seed" "$sha_pre" || rc=1
  dev_imp_watch_stop
  [ ! -e "$OUT/imp-dev-changed" ] || { I_NOTES="$I_NOTES;the import got another device ($(cat "$OUT/imp-dev-changed")) after the reattach"; rc=1; }
  dev_detach_crashsafe "$vol" || { I_NOTES="$I_NOTES;detach of the import exit $DETACH_RC"; rc=1; }
  for _ in $(seq 1 100); do [ -b "$CUR_DEV" ] || break; sleep 0.1; done
  stop_lunixd || wedged "the daemon would not stop after the import check of $label"   # no exit comes after the verdict
  # evaluated again at the end: a crash after the attach (also in the detach) counts as reached, and an exit that was not armed
  # (or that was not a SIGKILL) fails the iteration
  crash_seen && IMP_CRASHED=1
  local armed=0 why
  [ "$IMP_ENV" = "${IMP_ENV#LUNIX_CRASH_AT}" ] || armed=$((armed + 1))
  [ "${IMP_ENV2:-}" = "${IMP_ENV2#LUNIX_CRASH_AT}" ] || armed=$((armed + 1))
  why=$(dev_exits_judge "$armed") || { I_NOTES="$I_NOTES;import: $why"; rc=1; }
  say "- import check: $(wc -l < "$sha_pre") files compared after the volume was destroyed locally and imported (rc $rc)"
  return $rc
}
# x_import_steps: the steps on the mounted import (each under dev_guard): mount, the tree hash against the one taken at the last
# detach, the prefix check, the acknowledged fsyncs, umount, the warm-up wait
x_import_steps() {
  local vol=$1 fs=$2 label=$3 seed=$4 sha_pre=$5 rc=0
  mount_fs "$fs" "$CUR_DEV" "$MNT" || { I_NOTES="$I_NOTES;mount of the import failed"; return 1; }
  dev_tree_sha "$MNT" "$OUT/raw/sha-$label-imp.txt"
  cmp -s "$sha_pre" "$OUT/raw/sha-$label-imp.txt" || { I_NOTES="$I_NOTES;the imported files differ from the detached ones"; rc=1; }
  [ -s "$sha_pre" ] || { I_NOTES="$I_NOTES;no files were hashed"; rc=1; }
  dev_prefix_check "$seed" || { I_NOTES="$I_NOTES;prefix check after the import"; rc=1; }
  dev_guard fsyncer-verify 600 python3 -I "$ROOTDIR/fsyncer.py" verify "$MNT/fs1.dat" "$WL_DIR/ack1" > "$WL_DIR/imp-fs1.out" 2>&1 || { I_NOTES="$I_NOTES;fsyncer 1 after the import"; rc=1; }
  dev_guard fsyncer-verify 600 python3 -I "$ROOTDIR/fsyncer.py" verify "$MNT/fs2.dat" "$WL_DIR/ack2" > "$WL_DIR/imp-fs2.out" 2>&1 || { I_NOTES="$I_NOTES;fsyncer 2 after the import"; rc=1; }
  umount_fs "$MNT"
  dev_wait_warm "$vol" 600 || I_NOTES="$I_NOTES;the imported volume's remote half was not armed 600 s after the attach"
  return $rc
}
# dev_iter_cleanup VOL: nothing of the iteration stays: no mount, no device, no daemon, no bucket data, no local volume (a red
# iteration moves its volume directory and bucket prefix to the evidence directory first)
dev_iter_cleanup() {
  dev_imp_watch_stop; stop_gc_loop; stop_provoke; chain_tip_sampler_stop
  mountpoint -q "$MNT" 2>/dev/null && dev_bg_wait 180 umount "$MNT" >/dev/null 2>&1
  if daemon_alive && [ -n "$(dev_of "$1" 2>/dev/null)" ]; then
    lx detach "$1" --no-wait >> "$OUT/teardown.log" 2>&1
    local i; for i in $(seq 1 300); do [ -b "$(dev_of "$1" 2>/dev/null)" ] || break; sleep 0.1; done
  fi
  stop_lunixd || wedged "the daemon would not stop at the end of an iteration"
  local d
  for d in $(grep -o '/dev/ublkb[0-9]*' "$CREATED_DEVICES" 2>/dev/null | sort -u); do
    [ -b "$d" ] && { echo "iteration cleanup: deleting $d (its daemon is gone)" >> "$OUT/teardown.log"; timeout -k 5 75 "$TESTD" del --id "${d#/dev/ublkb}" --force >> "$OUT/teardown.log" 2>&1; }
  done
  # a red iteration keeps its evidence (volume directory, state, bucket prefix, output with the fsck json and the daemon logs)
  if [ "${I_STATUS:-pass}" = fail ] || [ "${RUN_STATUS:-pass}" = fail ] || [ "$(ioerrs)" != "${X_IO0:-$(ioerrs)}" ]; then dev_keep_evidence "$BPREFIX"; fi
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
SCN=normal; : "${SCENARIOS:=normal late long recover import repair lost mend stale adopt}"; SCENARIOS=${SCENARIOS//,/ }   # a comma list passes through `remote.sh root bash -c`
X_DONE=0; X_PASS=0; X_FAIL=0; X_UNREACHED=0; X_RETRIES=0; X_STOP=0
final() { # the verdict and the record
  local wall=$((SECONDS - T0)) reqs
  say ""; say "## summary ($PART)"
  say "- iterations run: $X_DONE, passed: $X_PASS, failed: $X_FAIL, unreached: $X_UNREACHED, retries: $X_RETRIES, wall ${wall} s"
  say "- requests (gate): $(request_counts | tr -d '\n')"
  say "- disk peak: $(disk_peak) bytes"
  dev_cred_scan; ex $? "no credential value in any file of the run"
  bash "$REPO/spikes/common/ublk-leftovers.sh" > "$OUT/leftovers-end.txt" 2>&1; ex $? "leftovers check after the cell ($(tail -1 "$OUT/leftovers-end.txt"))"
  cell_record "x1c-$PART" "$CMD" "$SEED_BASE" "iterations=$X_DONE" "passed=$X_PASS" "failed=$X_FAIL" "unreached=$X_UNREACHED" "retries=$X_RETRIES" "wall_s=$wall" | tee -a "$R" >/dev/null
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
# Exemption set (x1c-exempt.txt): only phase 1 points, each with the justification "swept as root in M15 (<report file>)". Every
# other registered point (all of phase 2) is executed once; a phase 2 point in the file, a point that is not registered, a line
# without the justification, an exempt point the counting runs reached, and a point neither executed nor exempt are failures.
EXEMPT_PHASE2="$here/x1c-exempt.txt"
declare -A TWO_STEP=([index.adopt_local.after_swap]=index.adopt.after_rename)
# sweep_point N POINT PLAN: the runs of one point, the attempts of PLAN (sweep_plan, devlib.sh) in order until one does not end
# unreached: a pass or a red run ends it, a red run is never retried. A point unreached by all of them is listed as unreached,
# never as executed.
sweep_point() {
  local n=$1 p=$2 label l a c hit i=0
  local -a plan; mapfile -t plan <<< "$3"
  label="p$n-$(echo "$p" | tr '.' '_')"
  for a in "${plan[@]}"; do
    read -r SCN c hit <<< "$a"
    if [ "$i" = 0 ]; then l=$label; say ""; say "## point $n: $p hit $hit of $c, scenario $SCN"
    else
      l=$label-r$i; X_RETRIES=$((X_RETRIES + 1))
      say "- retry $X_RETRIES: $p once more, hit $hit of $c, scenario $SCN (the run before ended without the crash)"
    fi
    x_iter "$l" ext4 65536 point "$p:$hit" $((SEED_BASE + n)) 0 0
    { [ "$I_STATUS" = unreached ] && [ "$X_STOP" != 1 ]; } || break
    i=$((i + 1))
  done
  SCN=normal
  [ "$I_STATUS" != pass ] || echo "$p" >> "$OUT/executed.txt"
  [ "$I_STATUS" != unreached ] || echo "$p" >> "$OUT/unreached.txt"
}
sweep() {
  local all="$OUT/points-all.txt" p1="$OUT/points-p1.txt" p2="$OUT/points-p2.txt" ex="$OUT/points-exempt.txt"
  "$LUNIXD" --list-crashpoints | sort > "$all" || { say "FAIL: no crash points (built without the crashpoints feature)"; FAIL=1; return; }
  awk -F'|' 'NR>2{gsub(/ /,"",$2); if ($2 != "") print $2}' "$REPO/bench/phase1/exit/crashpoints-table.md" | sort > "$p1"
  comm -23 "$all" "$p1" > "$p2"
  grep -v '^#' "$EXEMPT_PHASE2" | awk 'NF{print $1}' | sort > "$ex"
  [ -s "$ex" ] || { say "FAIL: the exemption file lists no point"; FAIL=1; return; }
  [ -z "$(comm -12 "$p2" "$ex")" ] || { say "FAIL: phase 2 points in the exemption file: $(comm -12 "$p2" "$ex" | tr '\n' ' ')"; FAIL=1; return; }
  [ -z "$(grep -v '^#' "$EXEMPT_PHASE2" | awk 'NF && !/ swept as root in M15 \(bench\/phase1\/exit\/[A-Za-z0-9._-]+\.md\)$/')" ] || { say "FAIL: an exemption line lacks the justification 'swept as root in M15 (report file)'"; FAIL=1; return; }
  say "- registered points: $(wc -l < "$all"); phase 1: $(comm -12 "$all" "$p1" | wc -l); phase 2: $(wc -l < "$p2"); exempt (phase 1, M15): $(wc -l < "$ex")"
  [ -z "$(comm -13 "$all" "$ex")" ] || { say "FAIL: the exemption file names points that are not registered: $(comm -13 "$all" "$ex" | tr '\n' ' ')"; FAIL=1; return; }
  # counting runs, one per scenario (see x_iter): the same workload with the daemon counting every point. The scenarios and the
  # hits of the attempts of a point come from these counts (sweep_plan in devlib.sh).
  # COUNTS_REUSE=1: the counts of an earlier invocation of this run (kept under $LUNIX_SPIKE_DIR/x1c-counts) stand in for the
  # counting runs, so that the sweep can be split over invocations (POINTS_FROM/POINTS_TO) without counting again
  local scn n_c=0 cdir="$LUNIX_SPIKE_DIR/x1c-counts"
  for scn in $SCENARIOS; do
    n_c=$((n_c + 1)); SCN=$scn
    if [ "${COUNTS_REUSE:-0}" = 1 ]; then
      [ -s "$cdir/counts.$scn" ] || { say "FAIL: COUNTS_REUSE=1 but there are no counts of $scn"; FAIL=1; return; }
      cp "$cdir/counts.$scn" "$OUT/counts.$scn"; say "- counts of $scn reused: $(awk '$2 > 0' "$OUT/counts.$scn" | wc -l) reached of $(wc -l < "$OUT/counts.$scn")"
      continue
    fi
    say ""; say "## counting run ($scn)"
    x_iter "count-$scn" ext4 65536 count "$OUT/counts.$scn" $((SEED_BASE + 900 + n_c)) 0 0
    SCN=normal
    [ "$X_FAIL" = 0 ] || { say "FAIL: a counting run failed"; return; }
    [ -s "$OUT/counts.$scn" ] || { say "FAIL: the counting run $scn wrote no counts (the daemon writes them at its clean exit)"; FAIL=1; return; }
    say "- counted points ($scn): $(awk '$2 > 0' "$OUT/counts.$scn" | wc -l) reached of $(wc -l < "$OUT/counts.$scn")"
    mkdir -p "$cdir"; cp "$OUT/counts.$scn" "$cdir/counts.$scn"
  done
  [ "$PART" = count ] && { for scn in $SCENARIOS; do echo "== $scn"; awk '$2 > 0' "$OUT/counts.$scn"; done; return; }
  : > "$OUT/executed.txt"; : > "$OUT/unreached.txt"
  comm -23 "$all" "$ex" > "$OUT/want.txt"
  mkdir -p "$cdir"; cp "$OUT/want.txt" "$cdir/want.txt"
  local -a pts; mapfile -t pts < <(sed -n "${POINTS_FROM:-1},${POINTS_TO:-\$}p" "$OUT/want.txt")
  [ -z "${POINTS:-}" ] || mapfile -t pts < <(tr ', ' '\n\n' <<< "$POINTS" | sort)
  local p plan n=0
  for p in "${pts[@]}"; do
    [ -n "$p" ] || continue
    grep -qxF "$p" "$ex" && continue
    if [ -n "${TWO_STEP[$p]:-}" ]; then
      # reached only in the restart after a crash at another point (no counting run sees it): import scenario, hit 1 of 1
      n=$((n + 1)); SCN=import; IMP_FIRST="${TWO_STEP[$p]}:1"
      say ""; say "## point $n: $p hit 1 (the restart after a crash at ${TWO_STEP[$p]}), scenario import"
      x_iter "p$n-$(echo "$p" | tr '.' '_')" ext4 65536 point "$p:1" $((SEED_BASE + n)) 0 0
      SCN=normal; IMP_FIRST=""
      [ "$I_STATUS" = pass ] && echo "$p" >> "$OUT/executed.txt"
      [ "$I_STATUS" = unreached ] && echo "$p" >> "$OUT/unreached.txt"
      [ "$X_STOP" = 1 ] && break
      continue
    fi
    if ! plan=$(sweep_plan "$OUT" "$p" "$SCENARIOS"); then say "- UNREACHED $p: no counting run executed it (and it is not exempt)"; echo "$p" >> "$OUT/unreached.txt"; continue; fi
    n=$((n + 1))
    sweep_point "$n" "$p" "$plan"
    [ "$X_STOP" = 1 ] && break
  done
  # the executed and the unreached points of this invocation (a split sweep is judged over the union of its invocations)
  mkdir -p "$cdir"; sort -u "$OUT/executed.txt" > "$cdir/executed.${POINTS_FROM:-1}-${POINTS_TO:-end}${POINTS:+-list}"
  say ""; say "EXECUTED-BEGIN"; sort -u "$OUT/executed.txt" | tee -a "$R"; say "EXECUTED-END"
  say "UNREACHED-BEGIN"; sort -u "$OUT/unreached.txt" | tee -a "$R"; say "UNREACHED-END"
  # the hit set: executed == phase 2 minus the exemption set (a full sweep only)
  if [ -z "${POINTS:-}${POINTS_FROM:-}${POINTS_TO:-}" ] && [ "$X_STOP" = 0 ]; then
    sort -u "$OUT/executed.txt" > "$OUT/executed.s"
    say ""; say "## the executed hit set"
    say "- executed $(wc -l < "$OUT/executed.s") of $(wc -l < "$OUT/want.txt") registered points that are not exempt"
    if hitset_check "$OUT/want.txt" "$OUT/executed.s"; then pass "the executed hit set equals the registered points minus the exemption set"
    else fail "the executed hit set differs from the registered points minus the exemption set"; fi
    assert_count "points swept (all of phase 2)" "$(wc -l < "$OUT/executed.s")" "$(wc -l < "$OUT/want.txt")" || FAIL=1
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
