#!/bin/bash
# seqprof: where the sequential 1 MiB write shortfall against raw goes (measurement only; reuses partA.sh and rawbase.sh).
# Knobs: RAW=0 (no raw baseline), RAWCELLS (rawbase.sh cells, default seqw), CHUNKS, REPS (4), SKIP_READ_CELLS (1), SKIP_WRITE_CELLS, DROP_CACHES (partA).
#   tools/remote.sh root env LUNIXD=.. LUNIX=.. TESTD=.. LUNIX_HOST_QUIET=1 LUNIX_SPIKE_DIR=<abs scratch> MODE=disk|ram bash tests/perf/seqprof.sh
# MODE=disk: raw seqw x3, then partA (seqw/w4k cells, 4 reps, no read cells, no verify, no null_blk), then raw seqw x3 again, all on the
#            file system that holds the journal and the store; devstat.tsv samples the backing device once per second.
# MODE=ram:  the same partA with LUNIX_SPIKE_DIR = the mount point of a fresh ext4 on a brd RAM block device (RAM_GIB, 14; the daemon
#            refuses a volume on tmpfs), smaller volume (VOL_GIB 8, WS_GIB 2); brd must not be loaded already; unmounted and removed at the end.
here="$(cd "$(dirname "$0")" && pwd)"
: "${MODE:=disk}" "${LUNIX_SPIKE_DIR:?}"
if [ "$MODE" = ram ]; then
  lsmod | grep -q '^brd ' && { echo "brd is already loaded by someone else: not touched"; exit 2; }
  mkdir -p "$LUNIX_SPIKE_DIR"; mountpoint -q "$LUNIX_SPIKE_DIR" && { echo "$LUNIX_SPIKE_DIR is a mount point already"; exit 2; }
  RAM_KEEP="${RAM_KEEP:?RAM_KEEP (a directory outside the RAM file system for the results) is not set}"
  modprobe brd rd_nr=1 rd_size=$(( ${RAM_GIB:-14} * 1048576 )) || exit 2
  ram_down() { [ -d "${OUT:-}" ] && { rm -rf "${RAM_KEEP:?}"; cp -a "$OUT" "$RAM_KEEP"; }; umount "$LUNIX_SPIKE_DIR" 2>/dev/null; rmmod brd 2>/dev/null; }
  trap ram_down EXIT
  mkfs.ext4 -q -F /dev/ram0 && mount -o nosuid,nodev /dev/ram0 "$LUNIX_SPIKE_DIR" || exit 2
fi
OUT="$LUNIX_SPIKE_DIR/seqprof-$MODE-out"
rm -rf "$OUT" "$LUNIX_SPIKE_DIR/seqprof-$MODE-raw"; mkdir -p "$OUT"
src=$(findmnt -no SOURCE -T "$LUNIX_SPIKE_DIR"); disk=$(lsblk -no pkname "$src" 2>/dev/null | head -1)
SIDE=""
if [ "$MODE" = disk ]; then
  [ -n "$disk" ] && [ -r "/sys/block/$disk/stat" ] || { echo "no backing disk found"; exit 2; }
  RAWDIR="$LUNIX_SPIKE_DIR/seqprof-raw"
  echo "backing: $(cat /sys/block/"$disk"/queue/rotational) rot, sched $(cat /sys/block/"$disk"/queue/scheduler), nr_requests $(cat /sys/block/"$disk"/queue/nr_requests)" > "$OUT/devinfo.txt"
  bash "$here/seqprof-side.sh" "$OUT" "/sys/block/$disk/stat" & SIDE=$!
  sleep 2
  if [ "${RAW:-1}" = 1 ]; then DIR="$RAWDIR" OUT="$OUT/rawpre" CELLS="${RAWCELLS:-seqw}" REPS=3 RUNTIME=30 bash "$here/rawbase.sh" > "$OUT/rawpre.log" 2>&1; rm -rf "$RAWDIR"; fi
  export CHUNKS="${CHUNKS:-65536 16384}" VOL_GIB=32 WS_GIB=4 DF_GIB=30
else
  export RUNTIME="${RUNTIME:-20}" W_RUNTIME="${W_RUNTIME:-30}"
  bash "$here/seqprof-side.sh" "$OUT" /proc/loadavg & SIDE=$!
  export CHUNKS="${CHUNKS:-65536 16384}" VOL_GIB="${VOL_GIB:-8}" WS_GIB="${WS_GIB:-2}" DF_GIB="${DF_GIB:-10}"
fi
export QUEUES_LIST=4 REPS="${REPS:-4}" SKIP_READ_CELLS="${SKIP_READ_CELLS:-1}" VERIFY_READS=0 NULLBLK=0 PERF=1 DAEMON_CPUS=0-7 FIO_CPUS=8-15
OUT="$OUT/partA" bash "$here/partA.sh"; rc=$?
if [ "$MODE" = disk ] && [ "${RAW:-1}" = 1 ]; then
  sleep 5; sync
  DIR="$RAWDIR" OUT="$OUT/rawpost" CELLS="${RAWCELLS:-seqw}" REPS=3 RUNTIME=30 bash "$here/rawbase.sh" > "$OUT/rawpost.log" 2>&1
  rm -rf "$RAWDIR"
fi
if [ -n "$SIDE" ]; then touch "$OUT/side.stop"; wait "$SIDE"; fi
echo "partA rc=$rc"; exit "$rc"
