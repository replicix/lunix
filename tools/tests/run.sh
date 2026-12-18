#!/usr/bin/env bash
# Tests of the tools themselves (no cargo, no network).
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
tools="$here/.."
fail=0

expect() { # <exit code wanted> <description> <command...>
  local want="$1" what="$2"; shift 2
  set +e
  "$@" >/dev/null 2>&1
  local got=$?
  set -e
  if [ "$got" != "$want" ]; then
    echo "FAIL: $what (exit $got, wanted $want)" >&2
    fail=1
  else
    echo "ok: $what"
  fi
}

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

# --- check-features.sh against fixtures
expect 0 "features: clean tree passes" bash "$tools/check-features.sh" --input "$here/fixtures/cargo-tree-ok.txt"
expect 1 "features: crashpoints on lunix-store fails" bash "$tools/check-features.sh" --input "$here/fixtures/cargo-tree-violation.txt"
expect 1 "features: tripwire on lunix-engine fails" bash "$tools/check-features.sh" --input "$here/fixtures/cargo-tree-violation2.txt"
expect 1 "features: lunix-gc/mutate on a normal edge of lunixd fails" bash "$tools/check-features.sh" --input "$here/fixtures/cargo-tree-violation-mutate.txt"
expect 1 "features: testsupport on lunixd's normal edge fails" bash "$tools/check-features.sh" --input "$here/fixtures/cargo-tree-violation-testsupport.txt"

# dependency rule: the engine side is free of lunix-s3 and tokio
expect 0 "features: engine-side crates free of lunix-s3 and tokio pass" bash "$tools/check-features.sh" --input "$here/fixtures/cargo-tree-ok.txt" --deps-input "$here/fixtures/deps-ok.txt"
expect 1 "features: lunix-s3 under lunix-store fails" bash "$tools/check-features.sh" --input "$here/fixtures/cargo-tree-ok.txt" --deps-input "$here/fixtures/deps-violation-s3.txt"
expect 1 "features: tokio under lunix-gc fails" bash "$tools/check-features.sh" --input "$here/fixtures/cargo-tree-ok.txt" --deps-input "$here/fixtures/deps-violation-tokio.txt"
expect 1 "features: a crate missing from the dependency input fails" bash "$tools/check-features.sh" --input "$here/fixtures/cargo-tree-ok.txt" --deps-input "$here/fixtures/deps-missing.txt"

# --- check-ownership.sh against synthetic diffs
own() { bash "$tools/check-ownership.sh" "$@"; }
printf 'crates/lunix-map/src/lib.rs\ncrates/lunix-map/tests/a.rs\ndocs/plans/v1/reports/p1-m5.md\ncrates/lunix-map/README.md\n' > "$tmp/ok.txt"
expect 0 "ownership: m5 may change lunix-map and its report" own m5 --changed-list "$tmp/ok.txt"

printf 'crates/lunix-map/src/lib.rs\ncrates/lunix-index/src/lib.rs\n' > "$tmp/bad.txt"
expect 1 "ownership: m5 may not change lunix-index" own m5 --changed-list "$tmp/bad.txt"

printf 'crates/lunix-format/src/lib.rs\n' > "$tmp/fmt.txt"
expect 1 "ownership: m5 may not change lunix-format" own m5 --changed-list "$tmp/fmt.txt"
expect 0 "ownership: m1a may change lunix-format" own m1a --changed-list "$tmp/fmt.txt"

printf 'crates/lunix-gc/src/lib.rs\ncrates/lunix-gc/tests/churn.rs\n' > "$tmp/gc.txt"
expect 1 "ownership: m17a may not change lunix-gc/tests" own m17a --changed-list "$tmp/gc.txt"
printf 'crates/lunix-gc/tests/churn.rs\ncrates/lunix-fsck/src/gc.rs\n' > "$tmp/gc2.txt"
expect 0 "ownership: m17b may change lunix-gc/tests and fsck gc.rs" own m17b --changed-list "$tmp/gc2.txt"
printf 'crates/lunix-gc/src/lib.rs\n' > "$tmp/gc3.txt"
expect 1 "ownership: m17b may not change lunix-gc/src" own m17b --changed-list "$tmp/gc3.txt"

printf 'crates/lunixd/src/lib.rs\ncrates/lunixd/tests/stack_a.rs\n' > "$tmp/d.txt"
expect 1 "ownership: m12a may not change tests/stack_*.rs" own m12a --changed-list "$tmp/d.txt"
expect 1 "ownership: m12b may not change lunixd/src/lib.rs" own m12b --changed-list "$tmp/d.txt"
printf 'crates/lunixd/tests/stack_a.rs\ncrates/lunixd/src/testsupport.rs\n' > "$tmp/d2.txt"
expect 0 "ownership: m12b may change stack tests and testsupport" own m12b --changed-list "$tmp/d2.txt"

printf 'Cargo.toml\n' > "$tmp/cargo.txt"
expect 0 "ownership: Cargo.toml is allowed by path for m5 (commit title checked in git mode)" own m5 --changed-list "$tmp/cargo.txt"
expect 2 "ownership: unknown milestone is an error" own m99 --changed-list "$tmp/ok.txt"

printf 'docs/plans/v1/reports/p1-m6.md\n' > "$tmp/rep.txt"
expect 1 "ownership: m5 may not write m6's report" own m5 --changed-list "$tmp/rep.txt"

# phase 2: p2- reports, and Cargo.toml for the lead's m0
printf 'docs/plans/v1/reports/p2-s3fault.md\ncrates/lunix-s3fault/src/lib.rs\n' > "$tmp/p2.txt"
expect 0 "ownership: s3fault may change its crate and its p2 report" own s3fault --changed-list "$tmp/p2.txt"
printf 'docs/plans/v1/reports/p2-model.md\n' > "$tmp/p2b.txt"
expect 1 "ownership: s3fault may not write model's p2 report" own s3fault --changed-list "$tmp/p2b.txt"

# --- remote.sh milestone ids: a plain word with an ownership entry (m18a excepted)
rem() { env -u LUNIX_HOST -u LUNIX_M bash "$tools/remote.sh" "$@"; }
expect 0 "remote: gcrate is a known milestone id" rem -m gcrate check-id
expect 0 "remote: m12c is a known milestone id" rem -m m12c check-id
expect 0 "remote: m18a needs no entry" rem -m m18a check-id
expect 0 "remote: s3fault (phase 2) is a known milestone id" rem -m s3fault check-id
expect 0 "remote: m0 is a known milestone id" rem -m m0 check-id
expect 2 "remote: an id without an ownership entry is refused" rem -m cargo check-id
expect 2 "remote: an id with a slash is refused" rem -m "m1/x" check-id
expect 2 "remote: an id with a dot is refused" rem -m "m1.x" check-id

# --- lunix-cache kernel claims (M10 design note 7 and S5, review N7): plain
# userspace file I/O only, and the one `ftruncate` the slab needs (cutting a file
# at the stop of its recovery scan, S5) stays the only one.
cache_claims() { # <crate dir>: names each violation on stderr, exit 1 if any
  local dir="$1" bad=0 hits
  code() { # the lines of the crate's own source (no tests) that match, comments skipped
    { grep -rnE "$1" "$dir/src" --include='*.rs' --exclude=tests.rs --exclude-dir=tests || true; } \
      | grep -vE '^[^:]+:[0-9]+:[[:space:]]*//' || true
  }
  hits="$(code 'io_uring|io-uring|libublk|copy_file_range|fallocate|O_TMPFILE|renameat2|statx|RWF_')"
  if [ -n "$hits" ]; then echo "kernel-specific call in lunix-cache:" >&2; echo "$hits" >&2; bad=1; fi
  if grep -qE '^[[:space:]]*(io-uring|libublk|lunix-ublk)[[:space:]]*[.=]' "$dir/Cargo.toml"; then
    echo "lunix-cache depends on a ublk or io_uring crate" >&2; bad=1
  fi
  hits="$(code '\bset_len\(|\bftruncate\b' | grep -vE "^$dir/src/slab/io\.rs:" || true)"
  if [ -n "$(printf '%s\n' "$hits" | grep -vE "^$dir/src/slab/mod\.rs:" | grep . || true)" ]; then
    echo "ftruncate or set_len outside the slab (S5):" >&2; echo "$hits" >&2; bad=1
  fi
  if [ "$(printf '%s\n' "$hits" | grep -cE "^$dir/src/slab/mod\.rs:" || true)" -gt 2 ]; then
    echo "more than the two S5 truncations in the slab" >&2; echo "$hits" >&2; bad=1
  fi
  return "$bad"
}
expect 0 "cache claims: lunix-cache passes" cache_claims "$tools/../crates/lunix-cache"
cc="$tmp/cc"
mkcc() { # <name> : a minimal crate tree that passes
  mkdir -p "$cc/$1/src/slab" "$cc/$1/src/tier"
  printf '[dependencies]\nbytes.workspace = true\n' > "$cc/$1/Cargo.toml"
  printf '// io_uring is not used here; neither is statx\nfn a() {}\n' > "$cc/$1/src/lib.rs"
  printf 'fn set_len(&self) { self.0.set_len(1) }\n' > "$cc/$1/src/slab/io.rs"
  printf 'fn t() {\n  h.set_len(1);\n  h.set_len(2);\n}\n' > "$cc/$1/src/slab/mod.rs"
  printf 'fn test() { f.set_len(1); io_uring(); }\n' > "$cc/$1/src/slab/tests.rs"
}
mkcc ok
expect 0 "cache claims: comments, the seam, two S5 truncations and unit tests pass" cache_claims "$cc/ok"
mkcc uring; printf 'fn f() { let r = io_uring::IoUring::new(8); }\n' > "$cc/uring/src/tier/fetch.rs"
expect 1 "cache claims: io_uring in code fails" cache_claims "$cc/uring"
for word in libublk copy_file_range fallocate O_TMPFILE renameat2 statx RWF_NOWAIT; do
  mkcc "w-$word"; printf 'fn f() { call("%s"); }\n' "$word" > "$cc/w-$word/src/tier/fetch.rs"
  expect 1 "cache claims: $word in code fails" cache_claims "$cc/w-$word"
done
mkcc dep; printf '[dependencies]\nlibublk.workspace = true\n' > "$cc/dep/Cargo.toml"
expect 1 "cache claims: a ublk dependency fails" cache_claims "$cc/dep"
mkcc trunc; printf 'fn f(file: &F) { file.set_len(0); }\n' > "$cc/trunc/src/tier/fetch.rs"
expect 1 "cache claims: set_len outside the slab fails" cache_claims "$cc/trunc"
mkcc ftrunc; printf 'fn f() { rustix::fs::ftruncate(fd, 0); }\n' > "$cc/ftrunc/src/inventory.rs"
expect 1 "cache claims: ftruncate outside the slab fails" cache_claims "$cc/ftrunc"
mkcc third; printf 'fn t() {\n  h.set_len(1);\n  h.set_len(2);\n  h.set_len(3);\n}\n' > "$cc/third/src/slab/mod.rs"
expect 1 "cache claims: a third truncation in the slab fails" cache_claims "$cc/third"

# --- check-seams.sh: the cache seams of every impl (M10 review M2, review 31 N1)
seams() { bash "$tools/check-seams.sh" --root "$1"; }
expect 0 "seams: the tree passes" seams "$tools/.."
sm="$tmp/seams"
mkseam() { # <name> <file body>: a tree with one source file
  mkdir -p "$sm/$1/crates/x/src"
  printf '%s\n' "$2" > "$sm/$1/crates/x/src/lib.rs"
}
GOOD='impl SegmentStore for A {
    fn read_extent_cached(&self) {}
    fn list_local(&self) {}
    fn reject_extent(&self) {}
}'
mkseam good "$GOOD"
expect 0 "seams: an impl that defines all three passes" seams "$sm/good"
mkseam missing 'impl SegmentStore for A {
    fn read_extent_cached(&self) {}
    fn list_local(&self) {}
}'
expect 1 "seams: an impl without reject_extent fails" seams "$sm/missing"
# A second impl in the file does not stand in for the first.
mkseam second "impl SegmentStore for Wrapper {
    fn list_local(&self) {}
}
$GOOD"
expect 1 "seams: a complete second impl does not cover an incomplete first" seams "$sm/second"
mkseam path 'impl lunix_iface::store::SegmentStore for A {
    fn list_local(&self) {}
}'
expect 1 "seams: a path-qualified trait name is checked" seams "$sm/path"
mkseam generic 'impl<T: Inner<Other>> SegmentStore for A<T> {
    fn list_local(&self) {}
}'
expect 1 "seams: an impl with nested generics is checked" seams "$sm/generic"
mkseam pathgeneric 'impl<S: Q> lunix_iface::store::PackRead for A<S> {
    fn read_node(&self) {}
}'
expect 1 "seams: PackRead through a path without reject_node fails" seams "$sm/pathgeneric"
mkseam oneline 'impl SpaceGate for A { fn reserve(&self) {} }'
expect 1 "seams: a one-line impl without try_charge fails" seams "$sm/oneline"
mkseam onelineok 'impl SpaceGate for A { fn try_charge(&self) {} }'
expect 0 "seams: a one-line impl with try_charge passes" seams "$sm/onelineok"
mkseam comment 'impl NodeSource for A {
    fn read(&self) {}
} // the end'
expect 1 "seams: a closing brace with a comment is still the end" seams "$sm/comment"
mkseam braces 'impl NodeSource for A {
    fn reject_node(&self) { let s = "}"; f(s); } // a } in a string and a comment {
}'
expect 0 "seams: braces in strings and comments do not end an impl early" seams "$sm/braces"
mkseam unclosed 'impl SpaceGate for A {
    fn try_charge(&self) {}'
expect 1 "seams: an impl whose end is not found fails" seams "$sm/unclosed"
mkseam intests 'impl SegmentStore for A {}'
mkdir -p "$sm/intests/crates/x/tests" && mv "$sm/intests/crates/x/src/lib.rs" "$sm/intests/crates/x/tests/t.rs"
expect 0 "seams: impls under tests directories are not checked" seams "$sm/intests"

# A wrapper (it forwards list_local or iter_entries) must define the fail-open
# seams; a leaf impl may keep the trait default.
mkseam wrapnotier "impl SegmentStore for W {
    fn read_extent_cached(&self) { self.i.read_extent_cached() }
    fn list_local(&self) { self.i.list_local() }
    fn reject_extent(&self) {}
}"
expect 1 "seams: a store wrapper without has_remote_tier fails" seams "$sm/wrapnotier"
mkseam wraptier "impl SegmentStore for W {
    fn read_extent_cached(&self) { self.i.read_extent_cached() }
    fn list_local(&self) { self.i.list_local() }
    fn reject_extent(&self) {}
    fn has_remote_tier(&self) -> bool { self.i.has_remote_tier() }
}"
expect 0 "seams: a store wrapper with has_remote_tier passes" seams "$sm/wraptier"
mkseam leafnotier "impl SegmentStore for L {
    fn read_extent_cached(&self) {}
    fn list_local(&self) { self.list() }
    fn reject_extent(&self) {}
}"
expect 0 "seams: a leaf store may keep the has_remote_tier default" seams "$sm/leafnotier"
mkseam ixnomode "impl ChunkIndex for W {
    fn iter_entries(&self) { self.i.iter_entries() }
    fn lost_state(&self) -> bool { self.i.lost_state() }
}"
expect 1 "seams: an index wrapper without mode fails" seams "$sm/ixnomode"
mkseam ixnolost "impl ChunkIndex for W {
    fn iter_entries(&self) { self.i.iter_entries() }
    fn mode(&self) -> IndexMode { self.i.mode() }
}"
expect 1 "seams: an index wrapper without lost_state fails" seams "$sm/ixnolost"
mkseam ixok "impl ChunkIndex for W {
    fn iter_entries(&self) { self.i.iter_entries() }
    fn mode(&self) -> IndexMode { self.i.mode() }
    fn lost_state(&self) -> bool { self.i.lost_state() }
}"
expect 0 "seams: an index wrapper with both passes" seams "$sm/ixok"
mkseam ixleaf "impl ChunkIndex for L {
    fn iter_entries(&self) { self.scan() }
}"
expect 0 "seams: a leaf index may keep the defaults" seams "$sm/ixleaf"

# --- the evict surface (p2-evict S4, p2-miss S7)
mkfile() { # <tree> <path> <body>
  mkdir -p "$sm/$1/$(dirname "$2")"
  printf '%s\n' "$3" > "$sm/$1/$2"
}
mkfile evok crates/lunix-cache/src/evict/cache.rs 'pub struct CacheEvictor; pub struct SegmentEvictor;'
mkfile evok crates/lunix-cache/tests/t.rs 'use lunix_cache::evict::CacheEvictor;'
mkfile evok crates/lunixd/src/a.rs 'use lunix_cache::tier::{TierConfig, TierDeps, TieredSegments};
// a comment may name SegmentEvictor and tier::fetch::Fetcher
use lunix_cache::evict::{EvictConfig, Evictor};'
expect 0 "seams: evictors under evict/ and a narrow lunixd pass" seams "$sm/evok"
mkfile evout crates/lunix-sync/src/x.rs 'use lunix_cache::evict::CacheEvictor;'
expect 1 "seams: CacheEvictor named outside evict/ fails" seams "$sm/evout"
mkfile evseg crates/lunixd/src/x.rs 'fn f(e: &lunix_cache::evict::SegmentEvictor) {}'
expect 1 "seams: SegmentEvictor named in lunixd fails" seams "$sm/evseg"
mkfile evtier crates/lunixd/src/x.rs 'use lunix_cache::tier::fetch::Fetcher;'
expect 1 "seams: lunixd naming tier::fetch fails" seams "$sm/evtier"
mkfile evbrace crates/lunixd/src/x.rs 'use lunix_cache::tier::{
    TierDeps,
    plan,
};'
expect 1 "seams: lunixd naming a hidden tier module in a brace list fails" seams "$sm/evbrace"
mkfile evslab crates/lunixd/src/x.rs 'use lunix_cache::slab::file;'
expect 1 "seams: lunixd naming slab::file fails" seams "$sm/evslab"
mkfile evid crates/lunixd/src/x.rs 'fn g() { let _ = MERGE_MAX; }'
expect 1 "seams: lunixd naming a hidden tier constant fails" seams "$sm/evid"

# --- the ownership base is origin/main, not a stale local main
repo="$tmp/repo"
mkdir -p "$repo"
git_() { git -C "$repo" -c user.name=t -c user.email=t@t -c commit.gpgsign=false "$@" >/dev/null 2>&1; }
git_ init -q -b main
mkdir -p "$repo/tools" "$repo/crates/lunix-gc/src" "$repo/crates/lunix-space/src"
cp "$tools/check-ownership.sh" "$repo/tools/"
printf '[gcrate]\npaths = ["crates/lunix-gc/**"]\n' > "$repo/tools/ownership.toml"
echo a > "$repo/crates/lunix-gc/src/a.rs"
git_ add -A && git_ commit -q -m base
git_ checkout -q -b upstream
echo b > "$repo/crates/lunix-space/src/b.rs"
git_ add -A && git_ commit -q -m "another milestone, merged upstream"
git_ update-ref refs/remotes/origin/main upstream
git_ checkout -q -b p1/gcrate main
echo c > "$repo/crates/lunix-gc/src/c.rs"
git_ add -A && git_ commit -q -m own
git_ merge -q --no-edit upstream
# local main is still at the base: only origin/main gives the right base
expect 0 "ownership: a branch merged with origin/main is judged against origin/main" \
  env -u LUNIX_M LUNIX_BRANCH=p1/gcrate bash "$repo/tools/check-ownership.sh"
git_ update-ref -d refs/remotes/origin/main
expect 1 "ownership: without origin/main the stale local main is the base" \
  env -u LUNIX_M LUNIX_BRANCH=p1/gcrate bash "$repo/tools/check-ownership.sh"

# --- milestone guess from branch names (all names the plan's branches use)
guess() { # <branch> <wanted milestone>
  set +e
  out="$(env -u LUNIX_M LUNIX_BRANCH="$1" bash "$tools/check-ownership.sh" --changed-list "$tmp/none.txt" 2>&1)"
  set -e
  if [[ "$out" == "check-ownership: $2 ok"* ]]; then echo "ok: branch $1 -> $2"; else echo "FAIL: branch $1 -> $2 (got: $out)" >&2; fail=1; fi
}
: > "$tmp/none.txt"
for pair in p1/m1-a:m1a p1/m1-a0:m1a0 p1/m1-b1:m1b1 p1/m1-b2a:m1b2a p1/m1-b2b:m1b2b \
            p1/m2-crypto:m2 p1/m5-map:m5 p1/m12-a:m12a p1/m12-b:m12b p1/m13-a:m13a \
            p1/m13-b:m13b p1/m17-a:m17a p1/m17-b:m17b p1/m18-b:m18b p1/gcrate:gcrate \
            p2/m0:m0 p2/s3fault:s3fault p2/model:model p2/s3:s3 p2/chain:chain; do
  guess "${pair%%:*}" "${pair##*:}"
done

# --- lunixd: one remote-grace rule (M17 c). The text of the refusal lives in
# check_remote_grace only; the config load and the attach both call it.
grace_text() { grep -rl "is below .* ms, the data client's longest PUT" "$tools/../crates/lunixd/src" | sort; }
expect 0 "lunixd: the grace refusal text is written in one file" \
  test "$(grace_text | wc -l)" = 1
expect 0 "lunixd: that file is config.rs" \
  test "$(grace_text | xargs -n1 basename)" = "config.rs"
expect 0 "lunixd: the config load calls check_remote_grace" \
  grep -q "check_remote_grace(self.remote.gc.grace" "$tools/../crates/lunixd/src/config.rs"
expect 0 "lunixd: the attach calls check_remote_grace" \
  grep -q "check_remote_grace(p.gc.grace" "$tools/../crates/lunixd/src/stack/attach.rs"
expect 1 "lunixd: the attach has no grace comparison of its own" \
  grep -q "p.gc.grace < " "$tools/../crates/lunixd/src/stack/attach.rs"

# M17 c3 N2: no comparison of a `.grace` value outside config.rs, whatever the
# operator or the side (the old check saw only `p.gc.grace < `).
grace_cmp='\.grace +(<=|>=|<|>|==|!=) |(<=|>=|<|>|==|!=) +[A-Za-z_.]*\.grace\b'
lunixd_src="$tools/../crates/lunixd/src"
grace_cmp_hits() {
  grep -rEn --include='*.rs' "$grace_cmp" "$lunixd_src" | grep -v "/config.rs:" || true
}
expect 0 "lunixd: no grace comparison outside config.rs" \
  test -z "$(grace_cmp_hits)"
printf 'fn f() { if p.gc.grace <= floor {} }\n' > "$tmp/g1.rs"
printf 'fn f() { if floor > p.gc.grace {} }\n' > "$tmp/g2.rs"
printf 'fn f() { if grace == 3 {} }\n' > "$tmp/g3.rs"
expect 0 "lunixd: the grace pattern catches <=" grep -Eq "$grace_cmp" "$tmp/g1.rs"
expect 0 "lunixd: the grace pattern catches a reversed comparison" grep -Eq "$grace_cmp" "$tmp/g2.rs"
expect 1 "lunixd: the grace pattern leaves an unrelated name alone" grep -Eq "$grace_cmp" "$tmp/g3.rs"

# M17 c3 S5: `Credentials::Chain` is built in creds::resolve only, behind the
# explicit `chain = true` key; nothing else in the daemon (doctor, CLI paths)
# may select the AWS chain by itself.
chain_users() {
  grep -rlE --include='*.rs' "Credentials::Chain" "$lunixd_src" \
    | grep -v "/bucket/creds.rs$" | grep -v "/bucket/tests.rs$" || true
}
expect 0 "lunixd: Credentials::Chain is named only in creds.rs (and its tests)" \
  test -z "$(chain_users)"
expect 0 "lunixd: creds.rs builds Credentials::Chain once" \
  test "$(grep -c 'return Ok(Credentials::Chain)' "$lunixd_src/bucket/creds.rs")" = 1
expect 0 "lunixd: that construction sits behind conf.chain" \
  bash -c "grep -B16 'return Ok(Credentials::Chain)' '$lunixd_src/bucket/creds.rs' | grep -q 'conf.chain'"

exit $fail
