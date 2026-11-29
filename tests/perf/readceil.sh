#!/bin/bash
# readceil: cache-hit reads of a Lunix volume against the ublk framework ceiling (libublk null target), one session, back to back
# (ADR-33 W9). Measurement only; reuses the M16 harness (tests/perf/partA.sh with its lib.sh, perflib.sh, bench/phase1/perf/fio/*.fio,
# taken unmodified from origin/p1/m16 and not committed) and spikes/ublk-baseline (binary ublk-spike).
#   tools/remote.sh root env LUNIXD=.. LUNIX=.. TESTD=.. NULLSPIKE=<ublk-spike> LUNIX_HOST_QUIET=1 LUNIX_SPIKE_DIR=<abs scratch> bash tests/perf/readceil.sh
# Order: null target (REPS of r4k, seqr), Lunix (fill, warm pass, REPS of r4k, seqr with a read cache that holds the working set),
# null target again. Same queues (4, CPUs 0-3), depth 128, fio CPUs 8-15, 8 jobs, QD 128 (r4k) and 32 (seqr), 4 GiB working set,
# 30 s + 5 s ramp as the Lunix cells. Writes $OUT/readceil.tsv: label cell rep iops bw_bytes clat_p50_us clat_p99_us.
here="$(cd "$(dirname "$0")" && pwd)"
: "${NULLSPIKE:?NULLSPIKE is not set}" "${QUEUES:=4}" "${QCPUS:=0-3}" "${FIO_CPUS:=8-15}" "${JOBS:=8}" "${REPS:=3}" "${RUNTIME:=30}" "${RAMP:=5}" "${WS_GIB:=4}"
: "${DAEMON_CPUS:=0-7}" "${LUNIX_SPIKE_DIR:?LUNIX_SPIKE_DIR is not set}" "${CHUNK:=65536}" "${READ_CACHE_BYTES:=6442450944}"
. "$here/../../crates/lunix-ublk/tests/root/lib.sh"
require_root; need_root_tests
: "${OUT:=$LUNIX_SPIKE_DIR/readceil-out}"; need_safe "$OUT"; rm -rf "$OUT"; mkdir -p "$OUT/raw"
script_cap 3300
lsmod | grep -q '^ublk_drv ' || { modprobe ublk_drv && add_cleanup 'rmmod ublk_drv'; }
JOBDIR="$here/../../bench/phase1/perf/fio"
TSV="$OUT/readceil.tsv"; : > "$TSV"
WS=$((WS_GIB << 30)); SLICE=$((WS / JOBS))

null_phase() { # LABEL
  local label=$1 dpid="" dev c rep qd
  bash "$here/../../spikes/common/ublk-leftovers.sh" > "$OUT/leftovers-$label.txt" || { echo "not clean before $label"; return 2; }
  : > "$CREATED_DEVICES"
  taskset -c "$QCPUS" "$NULLSPIKE" add --target null --queues "$QUEUES" --depth 128 --cpus "$QCPUS" --size-gib 32 > "$OUT/null-$label.log" 2>&1 &
  dpid=$!
  for _i in $(seq 1 100); do grep -q '^READY' "$OUT/null-$label.log" && break; sleep 0.1; done
  dev=$(sed -n 's/^READY id=[0-9]* bdev=\([^ ]*\).*/\1/p' "$OUT/null-$label.log"); [ -n "$dev" ] || { echo "null target did not start"; cat "$OUT/null-$label.log"; return 1; }
  register_device "$dev"; register_device "${dev/ublkb/ublkc}"
  for c in r4k seqr; do
    qd=128; [ "$c" = seqr ] && qd=32
    for rep in $(seq 1 "$REPS"); do
      DEV=$dev WS=$WS SLICE=$SLICE RUNTIME=$RUNTIME RAMP=$RAMP CPUS=$FIO_CPUS JOBS=$JOBS QD=$qd SEED=$((200 + rep)) \
        timeout -k 30 $((RUNTIME + RAMP + 120)) fio "$JOBDIR/$c.fio" --output-format=json --output="$OUT/raw/null-$label-$c-rep$rep.json" > "$OUT/raw/null-$label-$c-rep$rep.stdout" 2>&1
      sed -n '/^{/,$p' "$OUT/raw/null-$label-$c-rep$rep.json" | jq -r --arg l "null-$label" --arg c "$c" --arg r "$rep" \
        '.jobs[0] as $j | [$l, $c, $r, ($j.read.iops + $j.write.iops), ($j.read.bw_bytes + $j.write.bw_bytes), (($j.read.clat_ns.percentile["50.000000"] // 0) / 1000), (($j.read.clat_ns.percentile["99.000000"] // 0) / 1000)] | @tsv' >> "$TSV"
    done
  done
  kill -TERM "$dpid" 2>/dev/null
  for _i in $(seq 1 100); do kill -0 "$dpid" 2>/dev/null || break; sleep 0.1; done
  [ -b "$dev" ] && timeout -k 5 75 "$TESTD" del --id "${dev#/dev/ublkb}" --force >/dev/null 2>&1
  bash "$here/../../spikes/common/ublk-leftovers.sh" > "$OUT/leftovers-$label-end.txt" || { echo "leftovers after $label"; return 2; }
}

null_phase pre || exit $?
# Lunix: 64 KiB chunks, 4 queues, integrity volume as in the gate; the read cache holds the working set; one warm pass; no write cells
env OUT="$OUT/partA" CHUNKS=$CHUNK QUEUES_LIST=$QUEUES REPS=$REPS RUNTIME=$RUNTIME RAMP=$RAMP WS_GIB=$WS_GIB VOL_GIB=32 DF_GIB=30 \
  READ_CACHE_BYTES=$READ_CACHE_BYTES WARM_CACHE=1 SKIP_WRITE_CELLS=1 SKIP_READ_CELLS=0 VERIFY_READS=0 NULLBLK=0 PERF=0 \
  DAEMON_CPUS=$DAEMON_CPUS FIO_CPUS=$FIO_CPUS QCPUS_4=$QCPUS bash "$here/partA.sh"; prc=$?
jq -r 'select(.cell_name=="r4k" or .cell_name=="seqr") | ["lunix", .cell_name, .rep, .iops, .bw_bytes, .p50_us, .p99_us] | @tsv' "$OUT/partA/results.jsonl" >> "$TSV"
null_phase post || exit $?
echo "partA rc=$prc"; cat "$TSV"; exit "$prc"
