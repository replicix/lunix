#!/usr/bin/env bash
# Every SegmentStore, PackRead, NodeSource and SpaceGate outside the tests
# directories defines the cache seams (M10 review M2: a default, or a wrapper
# that does not forward, would read the bucket from the dedup confirmation or
# charge the cache like a write, with nothing saying so).
#
#   tools/check-seams.sh [--root DIR]
#
# The rule is per impl block, not per file: a second impl in the same file (a
# test double) must not stand in for a wrapper that forgot to forward. An impl
# whose end cannot be found fails (review 31 N1); a trait named by a path
# (`impl lunix_iface::store::SegmentStore for X`) or with generics
# (`impl<T: A<B>> SegmentStore for X`) is found like any other. The end of an
# impl is found by counting braces outside strings and `//` comments, so a
# one-line impl or a closing `} // comment` is closed too.
#
# A spec may carry a third field, a marker: the methods are then required only
# of an impl whose body matches it, i.e. of a wrapper or adapter that forwards
# to another instance of the trait. The trait defaults of `has_remote_tier`
# (false), `mode` (Complete) and `lost_state` (false) are the unsafe answer, so
# a wrapper that forgets to forward them would tell GC an index is whole or
# retire a segment over a tier. A leaf impl may keep the default. The line is
# drawn by the forward of one seam: `.list_local()` for a store (a leaf lists
# itself), `.iter_entries(` for an index.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$here/.."
if [ "${1:-}" = "--root" ]; then root="$2"; shift 2; fi
[ $# -eq 0 ] || { echo "check-seams: unexpected argument $1" >&2; exit 2; }
cd "$root"

seams=(
  "SegmentStore:read_extent_cached list_local reject_extent"
  "SegmentStore:has_remote_tier:[.]list_local[(]"
  "ChunkIndex:mode lost_state:[.]iter_entries[(]"
  "PackRead:reject_node"
  "NodeSource:reject_node"
  "SpaceGate:try_charge"
)
bad=0
for spec in "${seams[@]}"; do
  trait="${spec%%:*}"
  rest="${spec#*:}"
  methods="${rest%%:*}"
  marker=""
  case "$rest" in *:*) marker="${rest#*:}" ;; esac
  starts="^[[:space:]]*(unsafe[[:space:]]+)?impl(<.*>)?[[:space:]]+([A-Za-z_0-9]+::)*$trait(<.*>)?[[:space:]]+for[[:space:]]"
  files="$(grep -rlE "$starts" crates --include=*.rs | grep -vE '/tests?/' || true)"
  for f in $files; do
    awk -v trait="$trait" -v methods="$methods" -v marker="$marker" -v starts="$starts" '
      BEGIN { n = split(methods, want, " "); inimpl = 0 }
      !inimpl {
        if ($0 !~ starts) next
        inimpl = 1; first = FNR; body = ""; depth = 0; opened = 0
      }
      {
        body = body "\n" $0
        t = $0
        gsub(/"([^"\\]|\\.)*"/, "", t)
        sub(/\/\/.*/, "", t)
        u = t; opens = gsub(/\{/, "", u)
        u = t; closes = gsub(/\}/, "", u)
        depth += opens - closes
        if (opens > 0) opened = 1
        if (opened && depth <= 0) {
          for (k = 1; k <= n; k++)
            if ((marker == "" || body ~ marker) && body !~ ("fn " want[k] "[(<]")) {
              printf "%s:%d: impl %s does not define %s\n", FILENAME, first, trait, want[k] > "/dev/stderr"
              bad = 1
            }
          inimpl = 0
        }
      }
      END {
        if (inimpl) {
          printf "%s:%d: impl %s: its end was not found, so it was not checked\n", FILENAME, first, trait > "/dev/stderr"
          bad = 1
        }
        exit bad
      }
    ' "$f" || bad=1
  done
done
exit "$bad"
