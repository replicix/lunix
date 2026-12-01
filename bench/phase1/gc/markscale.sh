#!/usr/bin/env bash
# Phase 2 mark scaling (run on the test host from the repository root, through
# tools/remote.sh run or a detached shell there; never on a workstation).
#
#   bash bench/phase1/gc/markscale.sh <ids> [layout] [stale] [cut]
#
# Builds an LsmIndex (persist and size-tiered compaction as the daemon leaves
# it) and the map of <ids> chunks, then runs the real mark cold and warm.
# Needs LUNIX_MS_DIR (index directory, on the disk under test) and optionally
# LUNIX_MS_PERF (perf data directory; uses `sudo -n perf record`, sampling
# only). Output: one RUNS line and one MARK line per phase on stderr.
set -euo pipefail
cd "$(dirname "$0")/../../.."
: "${LUNIX_MS_DIR:?set LUNIX_MS_DIR}"
export CARGO_INCREMENTAL=0
export LUNIX_MS_IDS="$1"
export LUNIX_MS_LAYOUT="${2:-seq}"
export LUNIX_MS_STALE="${3:-0}"
export LUNIX_MS_CUT="${4:-262144}"
cargo test -j "${LUNIX_JOBS:-8}" --release -p lunix-gc --test mark_scale -- --ignored --nocapture 2>&1 \
  | grep -E "^(RUNS|MARK|MICRO|SORT|SORTP) |panicked|test result|error"
