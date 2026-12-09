#!/bin/sh
# M12 study part (a): MSR Cambridge traces, segment-granular replay.
#
# Usage: run-msr.sh TRACE_DIR OUT_DIR [JOBS] [THREADS]
#
#   TRACE_DIR  the directory with the <host>_<disk>.csv.gz files, or a directory
#              whose msr/ subdirectory has them. Read-only; each file is
#              streamed through `gzip -dc` and nothing is decompressed to disk.
#   OUT_DIR    results: <vol>.rows.csv, <vol>.info.csv, log.<vol>.txt,
#              timing.txt, wall.txt, scan-volumes.txt and gate.md.
#   JOBS       volume files in parallel (default 4), largest files first.
#   THREADS    replay threads inside one file (default 4).
#
# The segsim binary is $SEGSIM, or $CARGO_TARGET_DIR/release/segsim (build it
# with: cargo build --release --manifest-path bench/phase2/evict/segsim/Cargo.toml).
# Scan-test volumes are the spike's list (bench/tracesim/raw/scan-volumes.txt).
# One process per file keeps the memory bounded. Any failed file fails the run
# and no gate is written.
set -eu
T=${1:?trace dir}
O=${2:?out dir}
J=${3:-4}
TH=${4:-4}
here=$(cd "$(dirname "$0")" && pwd)
B=${SEGSIM:-${CARGO_TARGET_DIR:?set SEGSIM or CARGO_TARGET_DIR}/release/segsim}
[ -x "$B" ] || { echo "run-msr.sh: no segsim binary at the expected place" >&2; exit 2; }
[ -d "$T/msr" ] && T=$T/msr
set -- "$T"/*.csv.gz
[ -e "$1" ] || { echo "run-msr.sh: no .csv.gz files in the trace directory" >&2; exit 2; }
mkdir -p "$O"
rm -f "$O"/timing.txt "$O"/*.rows.csv "$O"/*.info.csv
SCAN=$(sed -n 's/^scan volumes: //p' "$here/../../tracesim/raw/scan-volumes.txt")
echo "scan volumes: $SCAN" > "$O/scan-volumes.txt"
start=$(date +%s)
ls -S "$T"/*.csv.gz | xargs -P "$J" -I{} sh -c '
  f=$1; b=$2; o=$3; th=$4; scan=$5
  v=$(basename "$f" .csv.gz)
  s=$(date +%s)
  flag=
  case ",$scan," in *",$v,"*) flag=--scan ;; esac
  timeout -k 30 14400 "$b" run --vol "$v" --chunk 16384,65536 $flag --threads "$th" --out "$o" "$f" 2> "$o/log.$v.txt"
  echo "$v $(( $(date +%s) - s )) s" >> "$o/timing.txt"
' sh {} "$B" "$O" "$TH" "$SCAN"
echo "total $(( $(date +%s) - start )) s" > "$O/wall.txt"
n=$(ls "$T"/*.csv.gz | wc -l)
d=$(ls "$O"/*.rows.csv | wc -l)
[ "$n" -eq "$d" ] || { echo "run-msr.sh: $d of $n volumes finished" >&2; exit 1; }
"$B" gate "$O" > "$O/gate.md"
echo "run-msr.sh: $d volumes done, gate in $O/gate.md ($(cat "$O/wall.txt"))"
