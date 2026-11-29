#!/bin/bash
# seqprof sidecar (root, on the test host): next to tests/perf/partA.sh, never touches the daemon.
#   seqprof-side.sh OUT DEVSTAT   OUT = the partA result dir (raw/ holds the cell dirs), DEVSTAT = /sys/block/<dev>/stat
# * once per second: epoch time and the backing device's counters -> $OUT/devstat.tsv
# * when the cell dir of a seqw repetition appears: rep 2 -> block-layer issue trace of 8 s (bytes per issuing thread),
#   rep 3 -> perf CPU profile (999 Hz, call graphs) and pidstat -t of lunixd for 8 s, both from 11 s into the cell.
# Sampling only: no gdb, no signal to the daemon. Ends when $OUT/side.stop exists.
OUT=$1; STAT=$2
mkdir -p "$OUT/side"
: > "$OUT/devstat.tsv"
act() { # cell dir name
  local d=$1 rep=${1##*rep}
  sleep 11
  local dp; dp=$(pgrep -x lunixd | head -1)
  case "$rep" in
    2)
      perf record -e block:block_rq_issue -a -o "$OUT/side/$d.blk.data" -- sleep 8 >/dev/null 2>&1
      perf script -i "$OUT/side/$d.blk.data" -F comm,trace 2>/dev/null \
        | awk '$2 ~ /^[0-9]+,[0-9]+$/ { k = $1 " " $2 " " $3; s[k] += $4; n[k]++ }
               END { for (k in s) printf "%s\t%d\t%d\n", k, n[k], s[k] }' | sort -t$'\t' -k3 -nr > "$OUT/side/$d.blk.tsv"
      rm -f "$OUT/side/$d.blk.data" ;;
    3)
      [ -n "$dp" ] || return 0
      pidstat -t -p "$dp" 1 8 > "$OUT/side/$d.pidstat.txt" 2>&1 &
      perf record -F 999 -g -p "$dp" -o "$OUT/side/$d.cpu.data" -- sleep 8 >/dev/null 2>&1
      wait
      perf report --stdio --no-children -i "$OUT/side/$d.cpu.data" --sort comm -g none 2>/dev/null | head -60 > "$OUT/side/$d.cpu-comm.txt"
      perf report --stdio --no-children -i "$OUT/side/$d.cpu.data" --sort comm,dso,sym -g none 2>/dev/null | head -120 > "$OUT/side/$d.cpu-sym.txt"
      perf report --stdio --no-children -i "$OUT/side/$d.cpu.data" --sort sym -g caller,0.5,callee --max-stack 10 2>/dev/null | head -250 > "$OUT/side/$d.cpu-graph.txt"
      rm -f "$OUT/side/$d.cpu.data" ;;
  esac
}
while [ ! -e "$OUT/side.stop" ]; do
  printf '%s\t%s\n' "$(date +%s.%N)" "$(tr -s ' ' '\t' < "$STAT" | sed 's/^\t//')" >> "$OUT/devstat.tsv"
  for p in "$OUT"/partA/raw/partA_*_seqw_rep[23]; do
    [ -d "$p" ] || continue
    n=$(basename "$p"); [ -e "$OUT/side/$n.started" ] && continue
    : > "$OUT/side/$n.started"; act "$n" &
  done
  sleep 1
done
wait
