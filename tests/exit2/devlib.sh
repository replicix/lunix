#!/bin/bash
# shellcheck disable=SC2034,SC2154,SC2319  # variables are read by the cells that source this file; names come from tests/exit/lib.sh
# Shared helpers of the M17 exit2 device cells x1c.sh and x4.sh (root, through `tools/remote.sh root`). Source order:
#   tests/exit/lib.sh, tests/exit/crashlib.sh, tests/exit2/lib2.sh, then this file (it overrides the daemon start and stop
#   of lib.sh with the supervised ones of tests/exit/crashpoints.sh, so a kill -9 is followed by a plain recovery start).
#
# Environment (the cells are started as `tools/remote.sh root bash -c 'LUNIX_BIN_DIR=... LUNIX_SPIKE_DIR=... exec bash ...'`):
#   LUNIX_BIN_DIR    directory with lunixd, lunixd-cp (crashpoints build), lunix, lunix-ublk-testd (built beforehand as the user)
#   LUNIX_SPIKE_DIR  scratch of the run (every mkfs, mount and removal stays under it, lib.sh safe_path)
# The MinIO of the run is the one lib2.sh starts (container named after LUNIX_MINIO_ID, default exit2g) and the daemon
# reaches it through the bucket gate (tcpgate.py), so every request is counted. Credentials live in the environment of
# the daemon only (backend.main.env_prefix = LUNIX_S3_TEST); dev_cred_scan fails the cell when a value shows in any file.
_dl_here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
: "${LUNIX_MINIO_ID:=exit2g}"
export LUNIX_MINIO_ID

# dev_prepare NAME QUEUES: directories, MinIO, gate, config, harness (lib.sh harness_init). The caller sets
# LUNIXD (default $LUNIX_BIN_DIR/lunixd; x1c uses lunixd-cp) before the call.
dev_prepare() {
  local name=$1 q=$2
  : "${LUNIX_SPIKE_DIR:?LUNIX_SPIKE_DIR is not set}" "${LUNIX_BIN_DIR:?LUNIX_BIN_DIR is not set}"
  export LUNIXD="${LUNIXD:-$LUNIX_BIN_DIR/lunixd}" LUNIX="$LUNIX_BIN_DIR/lunix" TESTD="$LUNIX_BIN_DIR/lunix-ublk-testd"
  local b; for b in "$LUNIXD" "$LUNIX" "$TESTD"; do [ -x "$b" ] || { echo "dev_prepare: $(basename "$b") is missing or not executable" >&2; exit 2; }; done
  QUEUES=$q; export QUEUES
  LUNIX_X2_DIR="$LUNIX_SPIKE_DIR/$name-x2"; export LUNIX_X2_DIR
  rm -rf "$LUNIX_X2_DIR"; mkdir -p "$LUNIX_X2_DIR"
  trap 'dev_services_down' EXIT INT TERM
  minio_up || { echo "- FAIL blocked: MinIO"; exit 2; }
  gate_up || { echo "- FAIL blocked: the bucket gate"; exit 2; }
  CFG_EXTRA="queues = $q
backend.main.endpoint = \"$LUNIX_S3_TEST_ENDPOINT\"
backend.main.region = \"$LUNIX_S3_TEST_REGION\"
backend.main.path_style = true
backend.main.allow_http = true
backend.main.env_prefix = \"LUNIX_S3_TEST\"
${DEV_CFG_EXTRA:-}"
  ORPHAN_CODES="orphan crash_leftover leftover bucket_orphan"
  harness_init "$name"
  dev_install_traps
  BUCKET_DATA="$LUNIX_X2_DIR/minio/minio-data/$LUNIX_S3_TEST_BUCKET"
  # the credentials are for the daemon only: fsck --bucket gets its own copy in a subshell
  DEV_ACCESS="$LUNIX_S3_TEST_ACCESS_KEY_ID"; DEV_SECRET="$LUNIX_S3_TEST_SECRET_ACCESS_KEY"
  FSCK_BUCKET_Q="endpoint=$LUNIX_S3_TEST_ENDPOINT&region=$LUNIX_S3_TEST_REGION&path_style=1&allow_http=1"
  request_counts_reset
}
dev_services_down() { trap - EXIT INT TERM HUP; gate_down; minio_down; }
# The traps of a cell: EXIT runs dev_exit (every way out of the script: the end, `exit`, wedged, a failed step, the script cap).
# INT and TERM turn into an exit, so the cleanup runs once and the script does not go on after a signal.
# HUP too: a dropped ssh session ends the cell through the cleanup, not around it.
dev_install_traps() { trap dev_exit EXIT; trap 'exit 130' INT; trap 'exit 143' TERM; trap 'exit 129' HUP; }
# dev_selfclean: a cell never leaves a volume, a mount, a device or a daemon behind, on any exit path (success, failure,
# WEDGED/STOP, TERM of the script cap or of remote.sh). Order: the load of the cell (its own PIDs only), the mount, the
# volumes detached with the lunix CLI (--no-wait), the supervisor stopped (sup.stop) and the daemon sent TERM (its exact PID
# from $ST/daemon.pid; a stopping daemon is never killed), then any recorded device whose daemon is gone deleted with
# the test daemon's `del --force`. Every wait is bounded. What could not be cleaned is named in DEV_LEFT (and in
# $OUT/selfclean.log); nothing is retried another way.
dev_selfclean() {
  DEV_LEFT=""
  [ -n "${ST:-}" ] && [ -n "${OUT:-}" ] && [ -d "$OUT" ] || return 0
  local log="$OUT/selfclean.log" p i n d
  {
    echo "selfclean: begin"
    stop_gc_loop
    declare -F stop_compare >/dev/null && stop_compare
    declare -F x4_samplers_stop >/dev/null && x4_samplers_stop
    chain_tip_sampler_stop 2>/dev/null
    for p in "${PW_PID:-}" "${HB_PID:-}" "${S1_PID:-}" "${S2_PID:-}" "${TICK_PID:-}" "${IMPW_PID:-}"; do [ -n "$p" ] && kill -TERM "$p" 2>/dev/null; done
    stop_fio
    # a volume the restarted daemon did not recover has a device that answers nothing (I/O to it blocks in D state): take
    # it back with --reclaim first, so that the umount below can finish
    if [ -n "${SUPPID:-}" ] && kill -0 "$SUPPID" 2>/dev/null && dev_have_devs; then
      if wait_ping 30; then dev_reattach_unattached; else echo "selfclean: the daemon did not answer within 30 s"; fi
    fi
    if [ -n "${MNT:-}" ] && mountpoint -q "$MNT" 2>/dev/null; then
      dev_bg_wait 120 umount "$MNT" || echo "selfclean: umount of the cell's mount did not end (rc $?); the devices are deleted below"
    fi
    if [ -n "${SUPPID:-}" ] && kill -0 "$SUPPID" 2>/dev/null; then
      # a supervisor in its restart gap: wait for the daemon, then detach every volume that still has a device
      if wait_ping 30; then
        for n in $(LX_TIMEOUT=60 lx volume list --json 2>/dev/null | jq -r '.[] | select(.device != null) | .name'); do
          echo "selfclean: detach $n"; LX_TIMEOUT=60 lx detach "$n" --no-wait
        done
        for i in $(seq 1 1200); do dev_have_devs || break; sleep 0.1; done
      else
        echo "selfclean: the daemon did not answer within 30 s"
      fi
    fi
    # stop_lunixd: sup.stop, TERM of the exact daemon PID, a bounded wait for the supervisor; never a kill
    stop_lunixd || DEV_LEFT="$DEV_LEFT daemon"
    if [ -s "$ST/daemon.pid" ] && kill -0 "$(cat "$ST/daemon.pid")" 2>/dev/null; then DEV_LEFT="$DEV_LEFT daemon"; fi
    if ! echo "$DEV_LEFT" | grep -q daemon; then
      dev_delete_devices
      # a mount that was stuck on a device that is gone now
      if [ -n "${MNT:-}" ] && mountpoint -q "$MNT" 2>/dev/null; then
        dev_bg_wait 60 umount -l "$MNT" || echo "selfclean: umount -l failed (rc $?)"
        mountpoint -q "$MNT" 2>/dev/null && DEV_LEFT="$DEV_LEFT mount"
      fi
    else
      for d in $(grep -o '/dev/ublkb[0-9]*' "$CREATED_DEVICES" 2>/dev/null | sort -u); do [ -b "$d" ] && DEV_LEFT="$DEV_LEFT $d"; done
    fi
    # the cell's own load processes must not stay in D state
    for p in "${PW_PID:-}" "${HB_PID:-}" "${S1_PID:-}" "${S2_PID:-}" "${TICK_PID:-}" "${FIO_PID:-}" "${IMPW_PID:-}"; do
      [ -n "$p" ] || continue
      for i in $(seq 1 100); do kill -0 "$p" 2>/dev/null || break; sleep 0.1; done
      if kill -0 "$p" 2>/dev/null; then echo "selfclean: process $p is still alive ($(awk '{print $3}' "/proc/$p/stat" 2>/dev/null))"; DEV_LEFT="$DEV_LEFT pid:$p"; fi
    done
    echo "selfclean: end, left:${DEV_LEFT:- nothing}"
  } >> "$log" 2>&1
  return 0
}
# dev_have_devs: a device recorded for this cell still exists (the self-test replaces it)
dev_have_devs() { local d; for d in $(grep -o '/dev/ublkb[0-9]*' "$CREATED_DEVICES" 2>/dev/null | sort -u); do [ -b "$d" ] && return 0; done; return 1; }
# dev_delete_devices: every recorded device whose daemon is gone is deleted with the test daemon's `del --force` (it ends the
# I/O that waits on it); each delete is bounded and waited apart, so that a delete that hangs does not hold the cell
dev_delete_devices() {
  local d
  for d in $(grep -o '/dev/ublkb[0-9]*' "$CREATED_DEVICES" 2>/dev/null | sort -u); do
    [ -b "$d" ] || continue
    echo "selfclean: deleting $d (its daemon is gone)"
    dev_bg_wait 90 "$TESTD" del --id "${d#/dev/ublkb}" --force || echo "selfclean: delete of $d failed (rc $?)"
    [ -b "$d" ] && DEV_LEFT="$DEV_LEFT $d"
  done
  return 0
}
# dev_bg_wait SECS CMD...: CMD runs apart and is waited for at most SECS (a process in D state cannot be killed, so `timeout`
# would wait for it forever); the status of CMD when it ended, 124 when it did not (it is left running, TERM sent)
dev_bg_wait() {
  local secs=$1 pid i; shift
  "$@" </dev/null & pid=$!
  for i in $(seq 1 $((secs * 10))); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
  if kill -0 "$pid" 2>/dev/null; then kill -TERM "$pid" 2>/dev/null; return 124; fi
  wait "$pid"
}
# dev_reattach VOL: take the volume's own device back after a restart that did not recover it (`attach --reclaim`, as the log
# line "volume not recovered at start; attach it" says); 0 when the volume has a device again. Bounded: three tries.
dev_reattach() {
  local vol=$1 t
  wait_ping 90 || return 1
  for t in 1 2 3; do
    # shellcheck disable=SC2086
    LX_TIMEOUT=300 lx_logged "reclaim-$t" attach "$vol" --queues "$QUEUES" --reclaim ${DEV_ATTACH_EXTRA:-} && [ -n "$(dev_of "$vol")" ] && { CUR_DEV=$(dev_of "$vol"); return 0; }
    sleep 2
  done
  return 1
}
# dev_reattach_unattached: every volume of the daemon without a device is reattached (a cell has one volume)
dev_reattach_unattached() {
  local n
  for n in $(LX_TIMEOUT=60 lx volume list --json 2>/dev/null | jq -r '.[] | select(.device == null) | .name'); do
    echo "reattach: $n has no device while a device of this cell exists: attach --reclaim"
    if dev_reattach "$n"; then echo "reattach: $n attached again"; else echo "reattach: $n could not be attached"; fi
  done
}
# dev_keep_evidence TAG: a red cell keeps its evidence (run after the daemon is stopped, i.e. after the clean detach and the
# self-clean): the volume directory and the bucket data (the volume's prefix) are MOVED, the daemon state and the whole output
# directory (fsck json, daemon logs, results) are copied, into one directory next to the run's scratch (outside the run's own
# directories, which the cell removes); its path is printed. Nothing is deleted. A bucket without a prefix (x4) is copied whole.
dev_keep_evidence() {
  local tag=${1:-cell} ev
  : "${LUNIX_SPIKE_DIR:?}"
  ev="$LUNIX_SPIKE_DIR/evidence-${NAME:-cell}-${tag//[^A-Za-z0-9._-]/_}-$(date -u +%Y%m%dT%H%M%S)"
  mkdir -p "$ev" || return 1
  if [ -d "${VOLS:-/nonexistent}" ]; then mv "$VOLS" "$ev/vols" && mkdir -p "$VOLS"; fi
  if [ -d "${ST:-/nonexistent}/state" ]; then cp -a --sparse=always "$ST/state" "$ev/state"; fi
  if [ -n "${BPREFIX:-}" ] && [ -d "${BUCKET_DATA:-/nonexistent}/$BPREFIX" ]; then mv "$BUCKET_DATA/$BPREFIX" "$ev/bucket-prefix"
  elif [ -z "${BPREFIX:-}" ] && [ -d "${BUCKET_DATA:-/nonexistent}" ]; then cp -a --sparse=always "$BUCKET_DATA" "$ev/bucket"; fi
  if [ -d "${OUT:-/nonexistent}" ]; then cp -a --sparse=always "$OUT" "$ev/out"; fi
  DEV_EVIDENCE_DIR=$ev; DEV_EVIDENCE_KEPT=1
  echo "EVIDENCE-KEPT: $ev"
  if [ -d "${OUT:-/nonexistent}" ]; then echo "EVIDENCE-KEPT: $ev" >> "$OUT/results.md"; fi
  return 0
}
dev_exit() {
  local rc=$?
  trap 'DEV_SIGNALED=1' INT TERM HUP; trap - EXIT
  [ ! -e "${OUT:-/nonexistent}/w9.flag" ] || rc=9   # a W9 step ends the cell with 9 whatever the exit status was
  dev_selfclean
  # the library teardown (it leaves a WEDGED run alone) and its own removal of the volumes and keys only when nothing is left
  # a red cell keeps its evidence before anything is removed (an iteration that failed has kept it already)
  if { [ "$rc" != 0 ] || [ "${FAIL:-0}" != 0 ]; } && [ -z "${DEV_EVIDENCE_KEPT:-}" ] && [ -z "$DEV_LEFT" ]; then dev_keep_evidence "${CUR_VOL:-exit}-exit"; fi
  [ -n "$DEV_LEFT" ] || teardown >> "$OUT/teardown.log" 2>&1
  cleanup
  chain_tip_sampler_stop; disk_sampler_stop
  dev_services_down
  # the run's directory stays when something could not be cleaned (a daemon may still use it)
  [ -n "${DEV_KEEP:-}" ] || [ -n "$DEV_LEFT" ] || { rm -rf "$LUNIX_X2_DIR"; }
  # the last line of the cell's output: a driver that polls a log (the ssh session of a long cell ends at the tunnel's limit
  # while the cell goes on) waits for it
  echo "CELL-END rc=$rc left:${DEV_LEFT:-nothing}"
  if [ -n "$DEV_LEFT" ]; then echo "SELFCLEAN-LEFT:$DEV_LEFT (named in $OUT/selfclean.log; nothing else was tried)" >&2; exit 9; fi
  exit "$rc"
}
# dev_cap_for LOADBYTES MINBYTES: the cache cap of a scenario whose load is LOADBYTES: twice the load (the segments of rewrites
# and the journal's replay come on top), never below MINBYTES. A load that outruns a cap waits for the evictor, which
# drops a segment once its commit is published and a HEAD confirms it (no grace): a stall of minutes aborts the guest journal.
dev_cap_for() { local c=$(($1 * 2)); [ "$c" -ge "$2" ] || c=$2; echo "$c"; }
dev_cred_scan() { # fails (1) when a credential value shows in a file under the run's directories
  local f
  for f in "$OUT" "$LUNIX_X2_DIR"; do
    grep -rqF -e "$DEV_ACCESS" -e "$DEV_SECRET" "$f" --exclude-dir=minio 2>/dev/null && return 1
  done
  return 0
}

# ---- the supervised daemon (the supervisor of tests/exit/crashpoints.sh) -----------------------------------------
SUPGEN=0; SUPPID=""; SUP_ENV=""; SUP_ENV2=""; CRASHED=0; CRASH_T=""; RUN_EPOCH0=$(date +%s)
sup_loop() {
  local first=1 n=0 dl
  while :; do
    n=$((n + 1)); dl="$OUT/lunixd.s$SUPGEN.$n.log"
    if [ "$first" = 1 ]; then
      # shellcheck disable=SC2086  # SUP_ENV is a list of VAR=value words
      env -u LUNIX_CRASH_AT -u LUNIX_CRASH_COUNT $SUP_ENV taskset -c "$DAEMON_CPUS" "$LUNIXD" --config "$ST/lunixd.toml" > "$dl" 2>&1 &
    elif [ "$n" = 2 ] && [ -n "$SUP_ENV2" ]; then
      # the recovery start after the first exit may carry a crash point or a counter (the recovery points of the sweep)
      # shellcheck disable=SC2086
      env -u LUNIX_CRASH_AT -u LUNIX_CRASH_COUNT $SUP_ENV2 taskset -c "$DAEMON_CPUS" "$LUNIXD" --config "$ST/lunixd.toml" > "$dl" 2>&1 &
    else
      env -u LUNIX_CRASH_AT -u LUNIX_CRASH_COUNT taskset -c "$DAEMON_CPUS" "$LUNIXD" --config "$ST/lunixd.toml" > "$dl" 2>&1 &
    fi
    echo $! > "$ST/daemon.pid"; echo "$dl" > "$ST/daemon.log.path"
    wait $!; local rc=$?
    echo "$(date +%s) $rc $dl" >> "$OUT/sup-exits.log"
    [ -e "$ST/sup.stop" ] && break
    first=0; sleep 0.2
    [ -e "$ST/sup.stop" ] && break
    sup_gap
  done
}
# sup_gap: the rest of the restart gap, where a sup.stop is no longer seen before the start (the self-test holds it open)
sup_gap() { :; }
# catches_term PID: the process has a handler for SIGTERM (before that a TERM ends it with status 143)
catches_term() { local m; m=$(awk '/^SigCgt:/ {print $2}' "/proc/$1/status" 2>/dev/null); [ -n "$m" ] && [ $((16#$m & 0x4000)) != 0 ]; }
# sup_stop: sup.stop, then TERM once to every PID that appears in daemon.pid while the supervisor lives (a restart that was
# already under way starts a new daemon, which nobody else would stop). The TERM goes out once the process catches it, or
# after 10 s. Never a KILL. Status 1 when the supervisor still lives after 60 s.
sup_stop() {
  local i p sent=" " seen="" since=0
  touch "$ST/sup.stop"
  for i in $(seq 1 600); do
    kill -0 "$SUPPID" 2>/dev/null || return 0
    p=$(cat "$ST/daemon.pid" 2>/dev/null)
    [ "$p" = "$seen" ] || { seen=$p; since=$i; }
    if [ -n "$p" ] && [[ $sent != *" $p "* ]] && { catches_term "$p" || [ $((i - since)) -ge 100 ]; }; then
      kill -TERM "$p" 2>/dev/null; sent="$sent$p "
    fi
    sleep 0.1
  done
  ! kill -0 "$SUPPID" 2>/dev/null
}
daemon_alive() { [ -s "$ST/daemon.pid" ] && kill -0 "$(cat "$ST/daemon.pid")" 2>/dev/null; }
wait_ping() { local i; for i in $(seq 1 $(($1 * 10))); do "$LUNIXD" ctl --socket "$SOCK" '{"method":"ping"}' >/dev/null 2>&1 && return 0; sleep 0.1; done; return 1; }
start_lunixd() {
  rm -f "$ST/sup.stop" "$ST/daemon.pid" "$ST/daemon.log.path"; : > "$OUT/sup-exits.log"
  SUP_ENV=$CRASH_ENV; SUP_ENV2=${CRASH_ENV2:-}; SUPGEN=$((SUPGEN + 1))
  sup_loop & SUPPID=$!
  wait_ping 90 || wedged "no daemon answered within 90 s of the supervisor start"
  DLOG=$(cat "$ST/daemon.log.path"); DPID=$(cat "$ST/daemon.pid"); register_all
}
stop_lunixd() { # TERM = QuiesceAll then exit; the supervisor ends; a stopping daemon is never killed (W4)
  [ -n "$SUPPID" ] || return 0
  sup_stop || { echo "lunixd did not exit within 60 s of SIGTERM; not killing it" >&2; return 1; }
  wait "$SUPPID" 2>/dev/null; SUPPID=""; DPID=""; return 0
}
crashes_seen() { awk '$2 != 0 {c++} END {print c + 0}' "$OUT/sup-exits.log" 2>/dev/null; }
crash_seen() { # sets CRASHED, CRASH_T, DLOG; true when the daemon exited with a status other than 0 since the start
  local n; n=$(awk '$2 != 0 {c++} END {print c + 0}' "$OUT/sup-exits.log" 2>/dev/null)
  [ "${n:-0}" -gt 0 ] || return 1
  if [ "$CRASHED" = 0 ]; then
    CRASHED=1; CRASH_T=$(($(awk 'NR==1{print $1}' "$OUT/sup-exits.log") - RUN_EPOCH0))
    local st; st=$(awk 'NR==1{print $2}' "$OUT/sup-exits.log")
    [ "$st" = 137 ] || { RUN_NOTES="$RUN_NOTES;daemon exited with status $st instead of SIGKILL"; RUN_STATUS=fail; }
  fi
  DLOG=$(cat "$ST/daemon.log.path")
  return 0
}
GC_PID=""
stop_gc_loop() { [ -n "$GC_PID" ] && { kill "$GC_PID" 2>/dev/null; wait "$GC_PID" 2>/dev/null; GC_PID=""; }; return 0; }
# dev_kill_daemon: kill -9 of the serving daemon (that is the test); the monotonic time before the signal is KILL_NS
dev_kill_daemon() {
  local pid; pid=$(cat "$ST/daemon.pid" 2>/dev/null) || return 1
  KILL_NS=$(python3 -I -c 'import time; print(time.monotonic_ns())')
  kill -KILL "$pid" 2>/dev/null
}
# dev_first_attach_unfinished: true when a daemon exited with a status other than 0 (sup-exits.log: time, status, log) and
# none of the logs of those daemons says `attached volume=` (the line a finished attach leaves): the crash fired inside the
# volume's first attach, so no attach was recorded and the restarted daemon has nothing to recover.
dev_first_attach_unfinished() {
  local lg n=0
  while read -r _ st lg; do
    [ "$st" != 0 ] || continue
    n=$((n + 1)); grep -q 'daemon: attached volume=' "$lg" 2>/dev/null && return 1
  done < "$OUT/sup-exits.log"
  [ "$n" -gt 0 ]
}
# dev_wait_recovered OLDLOG SECS: the restarted daemon logs "volume recovered at start" (0), "not recovered" (2), or neither (1);
# 4 when the crash fired inside the volume's first attach (dev_first_attach_unfinished) and the restarted daemon answers: it
# has no volume to recover, so there is no line to wait for (the step that attaches again is the caller's)
dev_wait_recovered() {
  local old=$1 n=$(($2 * 10)) cur
  while [ "$n" -gt 0 ]; do
    cur=$(cat "$ST/daemon.log.path" 2>/dev/null)
    if [ -n "$cur" ] && [ "$cur" != "$old" ]; then
      grep -q 'volume recovered at start' "$cur" 2>/dev/null && { DLOG=$cur; return 0; }
      grep -q 'not recovered at start' "$cur" 2>/dev/null && { DLOG=$cur; return 2; }
      if dev_first_attach_unfinished && wait_ping 20; then
        sleep 2   # the start-up recovery pass would have logged by now
        grep -q 'recovered at start' "$cur" 2>/dev/null || { DLOG=$cur; return 4; }
      fi
    fi
    sleep 0.1; n=$((n - 1))
  done
  return 1
}

# dev_recover VOL OLDLOG SECS [URL]: dev_wait_recovered, and when the restarted daemon did not recover the volume (status 2; after
# a crash in a live backend add, "a backend add is past its flip: the open needs its lease") the volume is attached again with
# --reclaim before anything touches the device (docs/reference/attach-matrix.md, "After a live backend add"). A volume takes
# --reclaim only when it has a backend ("--steal and --reclaim need a volume with a backend"), so with URL the add is finished
# first: `backend add` is repeated (idempotent, detached) and the attach follows. A volume that already has a device is left
# alone (the wait reads a log line that stays after the attach). Returns the status of the wait (0 recovered, 1 no answer,
# 2 not recovered, attached again), 3 when the add or the attach failed. The verdict on a status 2 stays with the caller: only
# the crash of a live add is expected to end there.
dev_recover() {
  local vol=$1 rc
  dev_wait_recovered "$2" "$3"; rc=$?
  if [ "$rc" = 4 ]; then RUN_NOTES="$RUN_NOTES;the crash fired in the first attach: nothing to recover"; rc=0; fi
  if [ "$rc" = 2 ]; then
    if [ -n "$(dev_of "$vol" 2>/dev/null)" ]; then RUN_NOTES="$RUN_NOTES;not recovered at start, the volume has its device again"
    else
      echo "- the volume was not recovered at start: attach --reclaim" | tee -a "$R"
      if [ -n "${4:-}" ] && ! dev_add_backend "$vol" "$4"; then RUN_NOTES="$RUN_NOTES;not recovered at start and the backend add failed"; rc=3
      elif dev_reattach "$vol"; then RUN_NOTES="$RUN_NOTES;not recovered at start, attached again with --reclaim"
      else RUN_NOTES="$RUN_NOTES;not recovered at start and the attach --reclaim failed"; rc=3; fi
    fi
  fi
  return $rc
}

# ---- bounded steps on the guest file system and the device -------------------------------------------------------------
# Every step that touches the mounted guest file system or the ublk device (mkfs, mount, umount, the guest fsck, the load's
# finish, the tree hash, the prefix check, a fio run on the device) runs under dev_guard: when the daemon is gone or the volume
# is not recovered, I/O to the device blocks in D state and `timeout` cannot end it. The guard's watchdog (a process apart)
# declares W9 at the bound: it writes $OUT/w9.flag, takes the volume back with `attach --reclaim` when the daemon is up and the
# volume has no device, and, if the step is still stuck DEV_UNSTICK_GRACE s later (default 60), stops its own daemon (TERM of
# the exact PID) and deletes the recorded devices with `del --force`, which ends the blocked I/O. When the step has returned,
# the cell records W9 for its point and exits with 9, through the self-clean. Nothing is retried.
GUARD_N=0
dev_guard() { # LABEL SECS CMD...
  local label=$1 secs=$2 wd rc g parent=$$; shift 2
  GUARD_N=$((GUARD_N + 1)); g="$OUT/guard.$BASHPID.$GUARD_N.done"; rm -f "$g"
  ( local i; for i in $(seq 1 "$secs"); do [ -e "$g" ] && exit 0; kill -0 "$parent" 2>/dev/null || exit 0; sleep 1; done; [ -e "$g" ] || dev_unstick "$label" "$secs" "$g" ) </dev/null >/dev/null 2>&1 &
  wd=$!
  "$@"; rc=$?
  : > "$g"; wait "$wd" 2>/dev/null
  if [ -e "$OUT/w9.flag" ]; then
    rec "w9/${BPREFIX:-cell}" fail step="$label" bound_s="$secs" 2>/dev/null
    say "- W9: the step '$label' ran past its bound of $secs s (point ${BPREFIX:-?}); the cell stops here and cleans up (no retry)"
    wedged "W9: step '$label' of ${BPREFIX:-the cell} ran past $secs s"
  fi
  return $rc
}
dev_unstick() { # LABEL SECS DONEFILE: runs in the watchdog of dev_guard
  local label=$1 secs=$2 g=$3 i
  echo "W9: step '$label' alive past ${secs} s at $(date -u +%FT%TZ)" >> "$OUT/w9.flag"
  {
    echo "unstick: step '$label' is still running after $secs s"
    if dev_have_devs && wait_ping 10; then dev_reattach_unattached; fi
    for i in $(seq 1 "${DEV_UNSTICK_GRACE:-60}"); do [ -e "$g" ] && { echo "unstick: the step ended"; return 0; }; sleep 1; done
    echo "unstick: still stuck: the daemon is stopped (TERM, exact PID) and the devices are deleted"
    if ! sup_stop; then echo "unstick: the daemon did not stop within 60 s (not killed)"; return 0; fi
    DEV_LEFT=""; dev_delete_devices
    for i in $(seq 1 "${DEV_UNSTICK_GRACE:-60}"); do [ -e "$g" ] && { echo "unstick: the step ended after the delete"; return 0; }; sleep 1; done
    echo "unstick: the step is still alive"
  } >> "$OUT/selfclean.log" 2>&1
}
dev_wrap() { # FUNCTION SECS: the function keeps its name and runs under dev_guard (once)
  declare -F "_dl_orig_$1" >/dev/null && return 0
  declare -F "$1" >/dev/null || return 0   # not sourced (the self-test sources this file without tests/exit/lib.sh)
  eval "_dl_orig_$(declare -f "$1")"
  eval "$1() { dev_guard $1 \${GUARD_$1_S:-$2} _dl_orig_$1 \"\$@\"; }"
}
dev_wrap mkfs_fs 900; dev_wrap mount_fs 180; dev_wrap umount_fs 240; dev_wrap guest_fsck 1200; dev_wrap wl_finish 2400
dev_wrap wl_start 180   # rm of the files of the last load on the fresh mount
# fio on the device (x4): its own bound (run time + grace) plus a margin
if declare -F fio_run >/dev/null && ! declare -F _dl_orig_fio_run >/dev/null; then
  eval "_dl_orig_$(declare -f fio_run)"
  fio_run() { dev_guard fio_run $(($2 + ${FIO_GRACE:-900} + 120)) _dl_orig_fio_run "$@"; }
fi

# ---- volume steps (tolerant of a crash in the middle: the supervisor restarts the daemon, the step is repeated) -----
vol_exists() { lx volume list --json 2>/dev/null | jq -e --arg n "$1" '.[] | select(.name==$n)' >/dev/null; }
vol_uuid() { lx volume list --json 2>/dev/null | jq -r --arg n "$1" '.[] | select(.name==$n) | .uuid'; }
has_backend() { lx backend ls "$1" 2>/dev/null | grep -q '^main '; }
# dev_create VOL GIB CHUNK
dev_create() {
  local t
  for t in 1 2 3; do vol_exists "$1" && break; mkvol "$1" $(($2 * GIB)) "$3" integrity; wait_ping 90; done
  for t in 1 2 3; do wait_ping 90; VUUID=$(vol_uuid "$1"); [ -n "$VUUID" ] && return 0; sleep 1; done
  return 1
}
# dev_add_backend VOL URL: backend add (detached or live), repeated after a crash; then the cache cap
dev_add_backend() {
  local t
  for t in 1 2 3; do has_backend "$1" && break; lx_logged "add-$t" backend add "$1" "$2" --yes --accept-warnings; wait_ping 90; done
  has_backend "$1" || return 1
  # a load that outruns the cap waits for the evictor (it drops a segment only once it is uploaded and published) instead of
  # failing with ENOSPC after the default 60 s, which aborts the guest journal (seen: the import scenario, 512 MiB of files
  # under a 1 GiB cap). The cap takes effect at once but eviction starts only at the next attach: on a live add (DEV_LIVE_ADD=1) a cap would fill
  # the store under the load until writes wait and fail with ENOSPC (seen: ext4 journal abort), so a live add sets none
  { [ -z "${CACHE_MAX:-}" ] || [ "${DEV_LIVE_ADD:-0}" = 1 ]; } && return 0
  local n0
  for t in 1 2 3; do
    n0=$(crashes_seen)
    lx_logged "space-$1" space "$1" --cache-max "$CACHE_MAX" --on-full wait --full-timeout "${FULL_TIMEOUT_S:-900}s" && return 0
    sleep 1; [ "$(crashes_seen)" -gt "$n0" ] || return 1   # repeated only when the daemon exited meanwhile
    wait_ping 90
  done
  return 1
}
# dev_attach VOL: attach with QUEUES queues; after a crash the own lease is taken back (--reclaim)
dev_attach() {
  local t extra="${DEV_ATTACH_EXTRA:-}"   # e.g. --wait: the lease of a killed daemon's later epoch is waited out (a local copy put back cannot reclaim it)
  CUR_DEV=""
  for t in 1 2 3; do
    # shellcheck disable=SC2086
    lx_logged "attach-$t" attach "$1" --queues "$QUEUES" $extra && { CUR_DEV=$(dev_of "$1"); [ -b "$CUR_DEV" ] && break; }
    wait_ping 90
    CUR_DEV=$(dev_of "$1"); [ -b "${CUR_DEV:-/nonexistent}" ] && break
    has_backend "$1" && extra="${DEV_ATTACH_EXTRA:-} --reclaim"
  done
  [ -b "${CUR_DEV:-/nonexistent}" ] || return 1
  register_id "${CUR_DEV#/dev/ublkb}"
}
# dev_wait_warm VOL SECS: the index warm-up has ended and the remote half is armed (a detach before that leaves the lease to expire)
dev_wait_warm() {
  local i st
  for i in $(seq 1 "$2"); do
    st=$(status_json "$1" 2>/dev/null)
    case "$(jq -r '.backend.warm.phase // empty' <<< "$st")" in
      complete|done) [ "$(jq -r '.backend.remote_gc.armed // false' <<< "$st")" = true ] && return 0 ;;
    esac
    sleep 1
  done
  return 1
}
# dev_detach_release VOL: a detach that must release the lease; after a live add the lease is left to expire, so the own
# lease is taken back and the detach repeated (docs/reference/attach-matrix.md, "After a live backend add")
dev_detach_release() {
  local t out
  for t in $(seq 1 "${DETACH_TRIES:-14}"); do
    lx_logged "detach-$t" detach "$1" --release; DETACH_RC=$?
    out=$(cat "$OUT/lx.$_cn.detach-$t.txt" 2>/dev/null)
    [ "$DETACH_RC" = 0 ] && { DETACH_OUT=$out; return 0; }
    DETACH_OUT=$out
    case "$out" in
      *"left to expire"*|*left_to_expire*) ;;
      *"not durable"*|*not_durable*)
        # repairs of referenced bucket objects are pending: attach again, let the collector compare and repair, try again
        # shellcheck disable=SC2086
        lx_logged "reattach-$t" attach "$1" --queues "$QUEUES" --reclaim ${DEV_ATTACH_EXTRA:-} || return 1
        CUR_DEV=$(dev_of "$1")
        dev_wait_warm "$1" 300 || return 1
        lx_logged "compare-$t" gc "$1" --bucket-compare >/dev/null 2>&1
        sleep 20; continue ;;
      *) return "$DETACH_RC" ;;
    esac
    # shellcheck disable=SC2086
    lx_logged "reattach-$t" attach "$1" --queues "$QUEUES" --reclaim ${DEV_ATTACH_EXTRA:-} || return 1
    CUR_DEV=$(dev_of "$1")
    # the next detach releases only once the warm-up has ended and the remote half is armed
    dev_wait_warm "$1" 300 || return 1
  done
  return "$DETACH_RC"
}
# dev_detach_crashsafe VOL: dev_detach_release that a crash of the daemon before or during it cannot turn red: a volume the
# restart left without a device is attached again first, and a detach that failed while the daemon exited is repeated.
# A detach that fails without a new exit stays failed.
dev_detach_crashsafe() {
  local a n0
  for a in 1 2 3; do
    n0=$(crashes_seen)
    if [ "$n0" -gt 0 ] && wait_ping 90 && [ -z "$(dev_of "$1" 2>/dev/null)" ]; then dev_reattach "$1" && dev_wait_warm "$1" 300; fi
    dev_detach_release "$1"; DETACH_RC=$?
    [ "$DETACH_RC" = 0 ] && break
    sleep 1; [ "$(crashes_seen)" -gt "$n0" ] || break
    I_NOTES="${I_NOTES:-};the daemon exited during a detach"
  done
  return "$DETACH_RC"
}
# dev_fsck_bad JSON ALLOWED: the shared fail-closed filter of tests/exit/lib.sh (fsck_bad_codes).
dev_fsck_bad() { fsck_bad_codes "$@"; }
# The warnings the local `fsck --deep` of a cache-role volume may report: the orphan class and map_pack_remote (a cache volume
# keeps the map packs of cold subtrees in the bucket, the fsck warns once per pack and does not judge what it skipped).
dev_local_fsck_allowed() { echo "${ORPHAN_CODES:-orphan crash_leftover leftover bucket_orphan} map_pack_remote"; }
# lunix_fsck NAME TAG: overrides tests/exit/lib.sh: offline `fsck --deep` of a detached volume; 0 when clean (exit 0) or exit 1
# with no error finding and only warnings of dev_local_fsck_allowed. Any other exit status fails.
lunix_fsck() {
  local name=$1 tag=$2; shift 2
  local d out="$OUT/raw/fsck-$tag.json" rc bad
  d=$(vol_dir "$name")
  if [ -n "${LUNIX_FSCK:-}" ]; then
    # shellcheck disable=SC2046
    "$LUNIX_FSCK" --deep --json $(key_opts "$CUR_MODE") "$@" "$d" > "$out" 2> "$out.err"; rc=$?
  else
    # shellcheck disable=SC2046
    lx fsck "$name" --dir "$VOLS" --deep --json $(key_opts "$CUR_MODE") "$@" > "$out" 2> "$out.err"; rc=$?
  fi
  FSCK_RC=$rc
  case $rc in
    0) return 0 ;;
    1)
      bad=$(dev_fsck_bad "$out" "$(dev_local_fsck_allowed)") || bad=unreadable
      [ -z "$bad" ] && return 0
      echo "fsck $tag: findings other than the allowed warnings: $bad" >&2; return 1 ;;
    *) return 1 ;;
  esac
}
# dev_bucket_fsck VOL TAG: `fsck --deep --bucket` of the volume's prefix; 0 clean, or only the allowed warning codes
dev_bucket_fsck() {
  local out="$OUT/raw/bfsck-$2.json" rc bad
  ( export LUNIX_S3_FSCK_ACCESS_KEY_ID=$DEV_ACCESS LUNIX_S3_FSCK_SECRET_ACCESS_KEY=$DEV_SECRET
    lx fsck "$1" --dir "$VOLS" --deep --json --bucket "s3://$LUNIX_S3_TEST_BUCKET/$BPREFIX?$FSCK_BUCKET_Q" --volume "$VUUID" > "$out" 2> "$out.err" ); rc=$?
  BFSCK_RC=$rc
  case $rc in
    0) return 0 ;;
    1)
      bad=$(dev_fsck_bad "$out" "$ORPHAN_CODES") || bad=unreadable
      [ -z "$bad" ] && return 0
      echo "bucket fsck $2: findings other than the allowed warnings: $bad" >&2; return 1 ;;
    *) return 1 ;;
  esac
}
# dev_tree_sha DIR OUT: sha256 of every regular file under DIR (sorted by name)
dev_tree_sha() { ( cd "$1" && find . -type f -print0 | sort -z | xargs -0 -r sha256sum ) > "$2"; }
mono_ns() { python3 -I -c 'import time; print(time.monotonic_ns())'; }

# ---- the load: fio + two acknowledged-fsync writers + heartbeat (crashlib wl_start) + the prefix-writer ------------
# dev_load_start LABEL FS RUNTIME_S FIO_SIZE SEED
dev_load_start() {
  wl_start "$1" "$2" "$3" "$4" 4
  python3 -I "$_dl_here/prefixwriter.py" "$MNT/prefix.dat" "$WL_DIR/pw.ack" --interval-ms 100 --seed "$5" > "$WL_DIR/pw.out" 2>&1 &
  PW_PID=$!
}
# dev_load_finish FS: stop the prefix-writer (between two records) and fio, then wl_finish (umount, guest fsck, remount,
# acknowledged fsyncs, umount). Sets the WL_* verdicts of crashlib.
dev_load_finish() {
  kill -TERM "$PW_PID" 2>/dev/null; wait "$PW_PID" 2>/dev/null; PW_PID=""
  WL_STOPPED=1; kill -TERM "$FIO_PID" 2>/dev/null
  wl_finish "$1" 600
  wl_ok; WL_OKRC=$?   # judged while WL_STOPPED=1: fio ended by the TERM of this script is not a failure (status 124)
  WL_STOPPED=0
}
# dev_prefix_check SEED: every record the writer was told is durable is there, in order, no hole (needs $MNT mounted)
dev_prefix_check() {
  python3 -I "$_dl_here/verify_prefix.py" "$MNT/prefix.dat" "$WL_DIR/pw.ack" --seed "$1" --cut-ns "$(mono_ns)" --slack-ns 0 > "$WL_DIR/prefix.out" 2> "$WL_DIR/prefix.err"
}
# The guards of the two steps that read the mounted guest file system. They must come AFTER the definitions: dev_wrap of a
# function that does not exist yet does nothing (that was the defect: both ran unguarded and a stuck read hung the cell for good).
dev_wrap dev_tree_sha 900; dev_wrap dev_prefix_check 300

# ---- a crash of the daemon while the cell is busy with the device ----------------------------------------------------------
# dev_watch_start VOL [held] ... dev_imp_watch_stop: around every stretch in which the cell itself works on the device (mkfs and
# mount, the load start, the end checks, the whole import check) and does not look for a crash. dev_imp_watch runs apart (&):
# when the daemon has exited with a failure status (sup-exits.log), the restarted one answers and the volume has no device
# (the plain restart waits for its credential: "volume not recovered at start; attach it"), it attaches the volume again with
# --reclaim (dev_reattach; DEV_ATTACH_EXTRA carries the credential), so that the I/O blocked on the device goes on. A volume
# that has its device is left alone. One attacher at a time: the cell attaches itself only while no watcher runs or while the
# watcher is held ($OUT/imp-attach.busy; the cell removes the file to hand over). A device with another name after the
# reattach is written to $OUT/imp-dev-changed.
dev_watch_start() {
  dev_imp_watch_stop
  rm -f "$OUT/imp-watch.stop" "$OUT/imp-dev-changed" "$OUT/imp-dev" "$OUT/imp-attach.busy"
  if [ "${2:-}" = held ]; then : > "$OUT/imp-attach.busy"; else echo "${CUR_DEV:-}" > "$OUT/imp-dev"; fi
  dev_imp_watch "$1" & IMPW_PID=$!
}
dev_imp_watch() {
  local vol=$1 dev was
  while [ ! -e "$OUT/imp-watch.stop" ]; do
    if [ ! -e "$OUT/imp-attach.busy" ] && [ "$(crashes_seen)" -gt 0 ] && wait_ping 1 && vol_exists "$vol" && [ -z "$(dev_of "$vol" 2>/dev/null)" ]; then
      echo "$(date -u +%FT%TZ) the daemon exited and the volume has no device: attach --reclaim" >> "$OUT/imp-watch.log"
      if dev_reattach "$vol"; then
        echo "$(date -u +%FT%TZ) attached again" >> "$OUT/imp-watch.log"
        dev=$(dev_of "$vol" 2>/dev/null); was=$(cat "$OUT/imp-dev" 2>/dev/null)
        [ -z "$was" ] || [ "$dev" = "$was" ] || echo "$dev" > "$OUT/imp-dev-changed"
      else echo "$(date -u +%FT%TZ) the attach --reclaim failed" >> "$OUT/imp-watch.log"; fi
    fi
    sleep 0.3
  done
}
dev_imp_watch_stop() {
  [ -n "${IMPW_PID:-}" ] || return 0
  touch "$OUT/imp-watch.stop"
  local i; for i in $(seq 1 1500); do kill -0 "$IMPW_PID" 2>/dev/null || break; sleep 0.1; done
  kill -0 "$IMPW_PID" 2>/dev/null && { kill -TERM "$IMPW_PID" 2>/dev/null; echo "imp watch: still alive 150 s after the stop (TERM sent)" >&2; }
  wait "$IMPW_PID" 2>/dev/null; IMPW_PID=""; return 0
}
dev_blk() { [ -b "${1:-/nonexistent}" ]; }   # (the self-test replaces it)
# dev_exits_judge ALLOWED: the daemon exits with a failure status in sup-exits.log are at most ALLOWED (the armed crash points) and
# every one of them is a SIGKILL (137); the reason is printed and the status is 1 otherwise. An unarmed exit fails the iteration.
dev_exits_judge() {
  local n bad; n=$(awk '$2 != 0 {c++} END {print c + 0}' "$OUT/sup-exits.log" 2>/dev/null)
  bad=$(awk '$2 != 0 && $2 != 137 {printf "%s ", $2}' "$OUT/sup-exits.log" 2>/dev/null)
  [ "$n" -le "$1" ] || { echo "$n daemon exits with a failure status, $1 armed"; return 1; }
  [ -z "$bad" ] || { echo "daemon exit status ${bad}instead of SIGKILL"; return 1; }
  return 0
}

# ---- pure checks of the cells (the self-test, tests/exit2/selftest.sh, runs them) ---------------------------------------
# x4_bound CMAX HEADROOM JOURNAL: the largest store the sampler accepts
x4_bound() { echo $(($1 + $2 + $3 + (1 << 30))); }
# x4_store_ok SAMPLES BOUND: SAMPLES (one byte count a line) has samples, at least one above zero, and none above BOUND
x4_store_ok() {
  [ -s "$1" ] || { echo "x4_store_ok: no samples" >&2; return 1; }
  awk -v b="$2" '$1 > m {m = $1} END {if (m <= 0) exit 2; exit !(m <= b)}' "$1"
}
# x4_trace_csv LOG...: fio per-I/O logs as `t_ns,op,offset,len` (op R or W) sorted by time. Two kinds of log:
#  - an iops log (log_offset=1: time ms, value, ddir, bs, offset) holds real times;
#  - a write_iolog (header "fio version 3 iolog": `usec file action offset len`; fio 3.41 aborts on an iops log in a
#    verify_only run, so the verify passes use this one) holds the data direction and the time since the start of the pass.
# A sibling file LOG.base "BASE_NS SPAN_NS" (ns since the start of the cell, ns the pass lasted) places the log in the run.
x4_trace_csv() {
  python3 -I - "$@" <<'PY'
import os, sys
rows = []
for path in sys.argv[1:]:
    base, span = 0, 0
    if os.path.exists(path + ".base"):
        f = open(path + ".base").read().split()
        base, span = int(f[0]), int(f[1])
    lines = open(path).read().splitlines()
    if lines and lines[0].startswith("fio version") and "iolog" in lines[0]:
        # iolog v3: `usec file action offset len` (add/open/close lines carry no offset); the times are the pass's own
        for line in lines[1:]:
            f = line.split()
            if len(f) == 5 and f[0].isdigit() and f[2] in ("read", "write") and f[3].isdigit() and f[4].isdigit() and int(f[4]) > 0:
                rows.append((base + int(f[0]) * 1000, "R" if f[2] == "read" else "W", int(f[3]), int(f[4])))
        continue
    for line in lines:
        f = [x.strip() for x in line.split(",")]
        if len(f) < 5 or not f[0].isdigit():
            continue
        t, d, bs, off = int(f[0]), int(f[2]), int(f[3]), int(f[4])
        if d in (0, 1) and bs > 0:
            rows.append((base + t * 1_000_000, "R" if d == 0 else "W", off, bs))
rows.sort(key=lambda r: r[0])
print("t_ns,op,offset,len")
for t, op, off, ln in rows:
    print("%d,%s,%d,%d" % (t, op, off, ln))
PY
}

# ---- the sweep's choice of a hit (x1c.sh) ------------------------------------------------------------------------------
# A counting run tells how often a scenario executes a point; a run with few executions may well end before it gets there
# again, so the sweep needs a scenario that reaches the point often enough.
# sweep_reached CDIR POINT SCENARIOS: "SCN COUNT" lines, in the order of SCENARIOS, of the scenarios whose counting run
# (CDIR/counts.SCN) executed POINT. backendadd.* points run in live-add mode: only the late scenario counts for them.
sweep_reached() {
  local scn c
  for scn in $3; do
    case "$2" in backendadd.*) [ "$scn" = late ] || continue ;; esac
    c=$(awk -v p="$2" '$1 == p {print $2}' "$1/counts.$scn")
    [ "${c:-0}" -le 0 ] || echo "$scn $c"
  done
  return 0
}
# sweep_plan CDIR POINT SCENARIOS: the attempts of one point in order, "SCN COUNT HIT" a line, at most 4, no SCN+HIT twice:
# the first scenario with a count >= 8 (if none the one with the highest count, the first of equals) at its middle hit; the
# same at a quarter of its count (rounded up); the other scenario with the highest count at a quarter; the first one at hit 1.
# Counts vary between runs of a scenario, hence the later attempts. Status 1 when no scenario executed the point.
sweep_plan() {
  sweep_reached "$@" | awk '{s[NR] = $1; c[NR] = $2 + 0}
    function q(i) {return int((c[i] + 3) / 4)}
    function try(i, h) {if (i && !seen[i, h]++) print s[i], c[i], h}
    END {if (!NR) exit 1
      for (i = 1; i <= NR; i++) if (!a && c[i] >= 8) a = i
      if (!a) for (i = a = 1; i <= NR; i++) if (c[i] > c[a]) a = i
      for (i = 1; i <= NR; i++) if (i != a && (!b || c[i] > c[b])) b = i
      try(a, int((c[a] + 1) / 2)); try(a, q(a)); if (b) try(b, q(b)); try(a, 1)}'
}

# compare_ok LOG: the compares of a finished run: at least one saw the whole bucket, and none found a lost object
compare_ok() { grep -qE '^complete +yes$' "$1" 2>/dev/null && ! grep -qE '^lost +[1-9]' "$1"; }

# ---- what the kernel log does not show (x4.sh) -------------------------------------------------------------------------
# x4_no_enospc RAW: no fio job of the cell ended with ENOSPC (an ENOSPC of the ublk device writes no kernel-log line). The
# reports and the fio output in RAW are read, also those of a fio that left no readable report. No fio file at all is red.
x4_no_enospc() {
  local f n=0 bad=""
  for f in "$1"/fio-*.json "$1"/fio-*.stdout; do
    [ -e "$f" ] || continue
    n=$((n + 1))
    ! grep -qE '"(error|first_error)" *: *28([^0-9]|$)|No space left on device|error=28([^0-9]|$)' "$f" || bad="$bad ${f##*/}"
  done
  [ "$n" -gt 0 ] || { echo "no fio output to read"; return 1; }
  [ -z "$bad" ] || { echo "ENOSPC in$bad"; return 1; }
}
# x4_publication_alive OUT: no daemon log of the cell (OUT/lunixd*.log) says `publication stopped`. No log at all is red.
x4_publication_alive() {
  local f n=0 bad=""
  for f in "$1"/lunixd*.log; do
    [ -e "$f" ] || continue
    n=$((n + 1))
    ! grep -q 'publication stopped' "$f" || bad="$bad ${f##*/}"
  done
  [ "$n" -gt 0 ] || { echo "no daemon log to read"; return 1; }
  [ -z "$bad" ] || { echo "publication stopped in$bad"; return 1; }
}

# hitset_check WANT EXECUTED: both files hold sorted point names, one a line; 0 when equal and not empty, else the
# difference is printed (the sweep asserts the executed hit set equals the registered phase 2 points minus the exemptions)
hitset_check() {
  [ -s "$1" ] || { echo "hitset_check: nothing is wanted (an empty set proves nothing)" >&2; return 2; }
  if cmp -s "$1" "$2"; then return 0; fi
  echo "missing: $(comm -23 "$1" "$2" | tr '\n' ' ') extra: $(comm -13 "$1" "$2" | tr '\n' ' ')" >&2; return 1
}

# ex RC LABEL...: lib.sh `expect` with the status first, so that a command substitution in the label cannot change it
# (`expect "a $(b)" $?` sees the status of b, not of the test before it)
ex() { local rc=$1; shift; expect "$*" "$rc"; }
