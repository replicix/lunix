#!/bin/bash
# shellcheck disable=SC2034,SC2317  # variables and stubs are used by the functions taken from x1c.sh
# x_import_check and x_import_steps of x1c.sh against a fake daemon and CLI, with a crash at one boundary (selftest.sh).
# usage: importcell.sh none|import|attach-during|attach-after|before-mount|during-read|before-detach|during-detach|selfclean DIR
# prints `IMPORT rc=N reached=0|1 sup=gone|PID`. Device I/O "blocks" while the fake device does not exist.
here="$(cd "$(dirname "$0")" && pwd)"
MODE=$1; D=$2
export LUNIX_SPIKE_DIR="$D/spike" LUNIX_ROOT_TESTS=1
mkdir -p "$LUNIX_SPIKE_DIR"
. "$here/../../exit/lib.sh"; . "$here/../../exit/crashlib.sh"; . "$here/../lib2.sh"; . "$here/../devlib.sh"; . "$here/crash.sh"
eval "$(sed -n '/^x_import_check() {/,/^}/p;/^x_import_steps() {/,/^}/p' "$here/../x1c.sh")"
teardown() { :; }; gate_down() { :; }; minio_down() { :; }; cleanup() { :; }; register_id() { :; }
OUT="$D/out"; R="$D/out/results.md"; RES="$D/out/results.jsonl"; ST="$D/st"; SOCK="$ST/ctl.sock"; MNT="$D/mnt"; VOLS="$D/vols"; KEYS="$D/keys"; LUNIX_X2_DIR="$D/x2"
WL_DIR="$D/wl"; ROOTDIR="$D/root"
mkdir -p "$OUT/raw" "$ST" "$MNT" "$VOLS/u" "$KEYS" "$LUNIX_X2_DIR" "$WL_DIR" "$ROOTDIR"
echo k > "$VOLS/u/integrity.key"; : > "$ROOTDIR/fsyncer.py"; echo x > "$D/sha_pre"; : > "$D/cli.log"
export FAKE_DEV="$D/fakedev" FAKE_LOG="$D/cli.log" FAKE_VOL="$D/fakevol" FAKE_PIDFILE="$ST/daemon.pid" FAKE_FIRED="$D/fired"
export FAKE_NEEDS_KEY=1 FAKE_PLAIN_ATTACH=1 FAKE_CRASH_AT=$MODE
LUNIX="$here/fakelunix.sh"; LUNIXD="$here/fakelunixd.sh"; TESTD="$here/fakelunixd.sh"; DAEMON_CPUS=0; QUEUES=2
FIO_PIDS=(); _cn=0; CUR_VOL=v; CRASH_ENV=""; VUUID=u; BPREFIX="x1c-pN-fake"; DEV_UNSTICK_GRACE=2
I_NOTES=""; RUN_NOTES=""; CRASHED=0; CRASH_T=""; IMP_CRASHED=0; IMP_ENV=""; IMP_ENV2=""
[ "$MODE" = none ] || IMP_ENV="LUNIX_CRASH_AT=fake:1"
blocked_io() { while [ ! -e "$FAKE_DEV" ]; do sleep 0.2; done; }
dev_blk() { [ -n "$1" ] && [ -e "$FAKE_DEV" ]; }
mount_fs() { crash_at before-mount; dev_guard mount 20 blocked_io; }
umount_fs() { dev_guard umount 20 blocked_io; }
dev_prefix_check() { dev_guard prefix 20 blocked_io; }
dev_tree_sha() {
  if [ "$MODE" = selfclean ]; then
    # the cell dies here: the daemon is gone and nothing but the self-clean is left to attach the volume again
    kill "$IMPW_PID"; wait "$IMPW_PID" 2>/dev/null
    FAKE_CRASH_AT=selfclean; crash_at selfclean
    exit 1
  fi
  crash_at during-read; dev_guard tree-sha 20 blocked_io; echo x > "$2"
}
# the crash between the end of the watcher and the detach
eval "orig_$(declare -f dev_imp_watch_stop)"
dev_imp_watch_stop() { local had=${IMPW_PID:-}; orig_dev_imp_watch_stop; [ -z "$had" ] || crash_at before-detach; return 0; }
# a device recorded for the cell exists until the self-clean has detached it
dev_have_devs() { ! grep -q '^detach v --no-wait' "$FAKE_LOG"; }
dev_install_traps
x_import_check v ext4 pN 1 "$D/sha_pre" s3://fake/p; rc=$?
echo "IMPORT rc=$rc reached=$IMP_CRASHED sup=${SUPPID:-gone}"
[ "$rc" = 0 ] || echo "notes: $I_NOTES" >&2
exit 0
