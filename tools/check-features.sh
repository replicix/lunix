#!/usr/bin/env bash
# Feature-edge check: the test-only features may not appear on a normal or
# build edge of any crate but the one that declares them.
#
#   test-rng, tripwire  -> lunix-crypto
#   crashpoints         -> lunix-iface
#
# `mutate` (lunix-gc, the mutation gate of M14) is on no normal or build edge
# at all: a lunixd build never enables it.
#
# `testsupport` of lunixd (the test bucket, the claimed EPOCH handle) is on no
# normal or build edge of the lunixd package: a crate that depends on lunixd
# with it, or a feature of lunixd that turns it on, would ship the test field
# in the daemon.
#
# Dependency rule (phase 2, ADR-18): the crates the engine's queue threads run
# through depend on neither lunix-s3 nor tokio, on a normal or build edge, so
# the bucket reaches them only through the lunix-iface traits. fsck and lunixd
# may depend on both.
#
# Reads the output of
#   cargo tree --workspace --prefix none -e normal,build -f '{p} {f}'
# from --input FILE (tests) or runs it. Dev-dependency edges are not in that
# output; the explicit `cargo build -p lunixd --features crashpoints` build is
# checked separately by ci.sh and is not an input here. The dependency rule
# reads, per crate, `cargo tree -p CRATE --all-features --prefix none -e normal,build` as
# blocks `== CRATE` followed by the tree, from --deps-input FILE (tests) or
# runs it; with --input alone the dependency rule is skipped.
set -euo pipefail

input=""
deps_input=""
while [ $# -gt 0 ]; do
  case "$1" in
    --input) input="$2"; shift 2 ;;
    --deps-input) deps_input="$2"; shift 2 ;;
    *) echo "check-features: unknown argument $1" >&2; exit 2 ;;
  esac
done

# Crates that stay free of lunix-s3 and tokio.
no_async=(lunix-engine lunix-ublk lunix-journal lunix-overlay lunix-map lunix-index lunix-store lunix-destage lunix-gc lunix-space)

if [ -n "$input" ]; then
  tree="$(cat "$input")"
else
  tree="$(cargo tree --workspace --prefix none -e normal,build -f '{p} {f}')"
fi

printf '%s\n' "$tree" | awk '
  BEGIN { owner["test-rng"] = "lunix-crypto"; owner["tripwire"] = "lunix-crypto"; owner["crashpoints"] = "lunix-iface"; bad = 0 }
  {
    line = $0
    gsub(/\([^)]*\)/, "", line)          # drop (path) and (*) markers
    n = split(line, t, /[ \t]+/)
    k = 0
    for (i = 1; i <= n; i++) if (t[i] != "") w[++k] = t[i]
    if (k < 3) next                        # no feature list on this line
    name = w[1]; feats = w[3]
    nf = split(feats, f, ",")
    for (j = 1; j <= nf; j++) {
      if (f[j] == "mutate") {
        print "check-features: " name " enables mutate on a normal or build edge (the mutation gate is for tests only)" > "/dev/stderr"
        bad = 1
      }
      if (f[j] == "testsupport" && name == "lunixd") {
        print "check-features: lunixd enables testsupport on a normal or build edge (the test handles must not ship in the daemon)" > "/dev/stderr"
        bad = 1
      }
      if ((f[j] in owner) && owner[f[j]] != name) {
        print "check-features: " name " enables " f[j] " on a normal or build edge (only " owner[f[j]] " may)" > "/dev/stderr"
        bad = 1
      }
    }
  }
  END { exit bad }
'

if [ -n "$deps_input" ] || [ -z "$input" ]; then
  if [ -n "$deps_input" ]; then
    deps="$(cat "$deps_input")"
  else
    deps=""
    for c in "${no_async[@]}"; do
      deps+="== $c"$'\n'"$(cargo tree -p "$c" --all-features --prefix none -e normal,build -f '{p}')"$'\n'
    done
  fi
  printf '%s\n' "$deps" | awk -v want="${no_async[*]}" '
    /^== / { crate = $2; seen[crate] = 1; next }
    {
      name = $1
      if (name == "lunix-s3" || name == "tokio") {
        print "check-features: " crate " depends on " name " on a normal or build edge (the engine side is free of lunix-s3 and tokio, ADR-18)" > "/dev/stderr"
        bad = 1
      }
    }
    END {
      n = split(want, w, " ")
      for (i = 1; i <= n; i++) {
        if (!(w[i] in seen)) {
          print "check-features: no dependency tree for " w[i] > "/dev/stderr"
          bad = 1
        }
      }
      exit bad
    }
  '
fi
echo "check-features: ok"
