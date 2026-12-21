#!/bin/bash
# The restart path of a device cell (selftest.sh): a restarted daemon whose log says the volume was (not) recovered at start,
# a fake CLI that attaches only with --reclaim. usage: recovercell.sh recovered|notrec|notrec_fail|plainwait|notrec_add|notrec_nourl|notrec_attached|firstattach|firstattach_done DIR; prints
# `rc=N dev=yes|no`.
here="$(cd "$(dirname "$0")" && pwd)"
MODE=$1; D=$2
export LUNIX_SPIKE_DIR="$D/spike" LUNIX_ROOT_TESTS=1
mkdir -p "$LUNIX_SPIKE_DIR"
. "$here/../../exit/lib.sh"; . "$here/../../exit/crashlib.sh"; . "$here/../lib2.sh"; . "$here/../devlib.sh"
OUT="$D/out"; ST="$D/st"; SOCK="$ST/ctl.sock"; MNT="$D/mnt"; VOLS="$D/vols"; KEYS="$D/keys"; R="$D/results.md"
mkdir -p "$OUT/raw" "$ST" "$MNT" "$VOLS" "$KEYS"; : > "$R"; : > "$CREATED_DEVICES"
export FAKE_DEV="$D/fakedev" FAKE_LOG="$D/cli.log"
LUNIX="$here/fakelunix.sh"; LUNIXD="$here/fakelunixd.sh"; QUEUES=2; CUR_VOL=v; _cn=0; RUN_NOTES=""
rm -f "$FAKE_DEV"
echo "$OUT/lunixd.new.log" > "$ST/daemon.log.path"
case "$MODE" in
  recovered) echo 'INFO volume recovered at start volume=v' > "$OUT/lunixd.new.log" ;;
  firstattach|firstattach_done)
    # the restarted daemon logs nothing about a recovery; the crashed one left its log (sup-exits.log: time status log)
    echo 'INFO lunixd started' > "$OUT/lunixd.new.log"
    echo 'INFO lease acquired: claiming epoch=1' > "$OUT/lunixd.crashed.log"
    [ "$MODE" = firstattach_done ] && echo 'INFO lunixd::daemon: attached volume="v" recovered=false ms=20' >> "$OUT/lunixd.crashed.log"
    echo "1 137 $OUT/lunixd.crashed.log" > "$OUT/sup-exits.log" ;;
  *) echo 'ERROR volume not recovered at start; attach it (with its credential) volume=v' > "$OUT/lunixd.new.log" ;;
esac
[ "$MODE" = notrec_fail ] && export FAKE_ATTACH_FAIL=1
case "$MODE" in notrec_add|notrec_nourl) export FAKE_BACKEND="$D/backend" ;; esac   # the add of the crashed live add is not finished
[ "$MODE" = notrec_attached ] && : > "$FAKE_DEV"
case "$MODE" in
  plainwait) dev_wait_recovered "oldlog" 5 ;;
  notrec_add) dev_recover v oldlog 5 s3://fake/p ;;
  *) dev_recover v oldlog 5 ;;
esac; rc=$?
echo "rc=$rc dev=$([ -e "$FAKE_DEV" ] && echo yes || echo no)"
trap - EXIT
