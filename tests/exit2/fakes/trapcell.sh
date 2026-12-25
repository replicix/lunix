#!/bin/bash
# The trap path of a device cell (selftest.sh): a supervised fake daemon and a fake attached volume, then a way out of the
# script that is not the normal end. usage: trapcell.sh wedged|fail|term|noclean|ok|stopgap|guard|guardforce|guardok DIR. DIR/pids names the supervisor and the daemon.
here="$(cd "$(dirname "$0")" && pwd)"
MODE=$1; D=$2
export LUNIX_SPIKE_DIR="$D/spike" LUNIX_ROOT_TESTS=1
mkdir -p "$LUNIX_SPIKE_DIR"
. "$here/../../exit/lib.sh"; . "$here/../../exit/crashlib.sh"; . "$here/../lib2.sh"; . "$here/../devlib.sh"
teardown() { :; }; gate_down() { :; }; minio_down() { :; }; cleanup() { :; }
OUT="$D/out"; R="$D/out/results.md"; RES="$D/out/results.jsonl"; ST="$D/st"; SOCK="$ST/ctl.sock"; MNT="$D/mnt"; VOLS="$D/vols"; KEYS="$D/keys"; LUNIX_X2_DIR="$D/x2"
mkdir -p "$OUT" "$ST" "$MNT" "$VOLS" "$KEYS" "$LUNIX_X2_DIR"
export FAKE_DEV="$D/fakedev" FAKE_LOG="$D/cli.log"
LUNIX="$here/fakelunix.sh"; LUNIXD="$here/fakelunixd.sh"; TESTD="$here/fakelunixd.sh"; DAEMON_CPUS=0
FIO_PIDS=(); _cn=0; _dn=0; CUR_VOL=v; DPID=""; CRASH_ENV=""
# the blocked I/O of a device the daemon does not serve: a step that waits while $FAKE_STUCK exists; an `attach --reclaim`
# of the fake CLI (or the delete of the devices, below) ends it
FAKE_STUCK="$D/stuck"; export FAKE_STUCK
dev_have_devs() { [ -e "$FAKE_STUCK" ]; }
stuck_step() { while [ -e "$FAKE_STUCK" ]; do sleep 0.2; done; }
[ "$MODE" = noclean ] && dev_selfclean() { DEV_LEFT=""; }   # the negative control: no cleanup on the way out
# what a red cell must keep: a volume directory, the daemon state, a bucket prefix, the fsck json and a daemon log
BUCKET_DATA="$LUNIX_X2_DIR/minio/data"; BPREFIX="pfx"; NAME=trapcell
mkdir -p "$VOLS/v" "$BUCKET_DATA/$BPREFIX" "$OUT/raw"
echo vol > "$VOLS/v/volume.dat"; echo obj > "$BUCKET_DATA/$BPREFIX/obj"; echo '{"findings":[]}' > "$OUT/raw/fsck-t.json"; echo log > "$OUT/lunixd.log"
dev_install_traps
# the restart gap held open (no luck involved): the supervisor has seen no sup.stop and starts the next daemon only on $D/go
[ "$MODE" != stopgap ] || sup_gap() { : > "$D/in-gap"; local i; for i in $(seq 1 100); do [ -e "$D/go" ] && break; sleep 0.1; done; }
start_lunixd
mkdir -p "$ST/state"; echo st > "$ST/state/s.db"
echo "$SUPPID $(cat "$ST/daemon.pid")" > "$D/pids"
: > "$FAKE_DEV"
case "$MODE" in
  wedged|noclean) wedged "simulated wedge" ;;
  fail) exit 1 ;;
  ok) exit 0 ;;
  term) kill -TERM $$; sleep 5 ;;
  stopgap)
    old=$(cat "$ST/daemon.pid"); dev_kill_daemon
    for _ in $(seq 1 50); do [ -e "$D/in-gap" ] && break; sleep 0.1; done
    ( sleep 1; : > "$D/go" ) &
    stop_lunixd; rc=$?
    echo "GAP rc=$rc old=$old new=$(cat "$ST/daemon.pid")"; exit 0 ;;
  guard|guardforce)
    # a guarded step stuck on a volume without a device: the watchdog declares W9, attaches it again (guard) or, when that does
    # not help (guardforce), stops the daemon and deletes the devices
    rm -f "$FAKE_DEV"; : > "$FAKE_STUCK"; DEV_UNSTICK_GRACE=2
    if [ "$MODE" = guardforce ]; then
      export FAKE_ATTACH_FAIL=1
      dev_delete_devices() { if kill -0 "$(cat "$ST/daemon.pid")" 2>/dev/null; then echo "delete: daemon alive" >> "$FAKE_LOG"; else echo "delete: daemon gone" >> "$FAKE_LOG"; fi; rm -f "$FAKE_STUCK"; }
    fi
    BPREFIX="x1c-pN-fake"
    dev_guard stuck 2 stuck_step
    echo "NOT REACHED: the cell went on after W9" ;;
  guardok) dev_guard quick 5 true; exit 0 ;;
  latecrash|latecrash_nowatch)
    # the daemon is killed after the attach of the import: the restarted one has no device for the volume and a step that reads
    # it blocks. With the watcher (dev_imp_watch) the volume is attached again with --reclaim and the credential and the step
    # goes on; without it (the mutant) the step runs into the bound of its guard (W9, exit 9)
    DEV_UNSTICK_GRACE=2; DEV_ATTACH_EXTRA="--key-file k --credential-mode integrity"; BPREFIX="x1c-pN-fake"
    if [ "$MODE" = latecrash ]; then dev_imp_watch v & IMPW_PID=$!; fi
    dev_kill_daemon; sleep 0.5
    rm -f "$FAKE_DEV"; : > "$FAKE_STUCK"
    dev_guard stuck 8 stuck_step
    echo "LATE-OK"; dev_imp_watch_stop; exit 0 ;;
esac
