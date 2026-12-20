#!/bin/bash
# The trap path of a device cell (selftest.sh): a supervised fake daemon and a fake attached volume, then a way out of the
# script that is not the normal end. usage: trapcell.sh wedged|fail|term|noclean DIR. DIR/pids names the supervisor and the daemon.
here="$(cd "$(dirname "$0")" && pwd)"
MODE=$1; D=$2
export LUNIX_SPIKE_DIR="$D/spike" LUNIX_ROOT_TESTS=1
mkdir -p "$LUNIX_SPIKE_DIR"
. "$here/../../exit/lib.sh"; . "$here/../../exit/crashlib.sh"; . "$here/../lib2.sh"; . "$here/../devlib.sh"
teardown() { :; }; gate_down() { :; }; minio_down() { :; }; cleanup() { :; }
OUT="$D/out"; ST="$D/st"; SOCK="$ST/ctl.sock"; MNT="$D/mnt"; VOLS="$D/vols"; KEYS="$D/keys"; LUNIX_X2_DIR="$D/x2"
mkdir -p "$OUT" "$ST" "$MNT" "$VOLS" "$KEYS" "$LUNIX_X2_DIR"
export FAKE_DEV="$D/fakedev" FAKE_LOG="$D/cli.log"
LUNIX="$here/fakelunix.sh"; LUNIXD="$here/fakelunixd.sh"; TESTD="$here/fakelunixd.sh"; DAEMON_CPUS=0
FIO_PIDS=(); _cn=0; _dn=0; CUR_VOL=v; DPID=""; CRASH_ENV=""
[ "$MODE" = noclean ] && dev_selfclean() { DEV_LEFT=""; }   # the negative control: no cleanup on the way out
dev_install_traps
start_lunixd
echo "$SUPPID $(cat "$ST/daemon.pid")" > "$D/pids"
: > "$FAKE_DEV"
case "$MODE" in
  wedged|noclean) wedged "simulated wedge" ;;
  fail) exit 1 ;;
  term) kill -TERM $$; sleep 5 ;;
esac
