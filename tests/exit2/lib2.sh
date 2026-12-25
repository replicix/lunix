#!/bin/bash
# Shared helpers of the M17 exit2 cells (source this file). It adds the MinIO lifecycle, the bucket gate (a TCP
# forwarder in front of MinIO: partitions, held requests, request counts), the chain-tip sampler, disk use and the cell
# record. It needs nothing of tests/exit/lib.sh (a device cell sources both: lib.sh first, then this file; the
# functions `lx`, `status_json` and `say` of lib.sh are used when they exist).
#
# No credential is ever printed: minio_up reads the env file of tools/minio.sh (mode 0600) into the environment of the
# script only, and nothing here echoes a LUNIX_S3_TEST_* value but the endpoint (loopback) and the bucket name.
# No host name, address of the host, user or path is written to a record: `scrub` removes them.
#
# Environment: LUNIX_X2_DIR (scratch of the run, required), LUNIX_MINIO_ID (default exit2f, names the container),
#   LUNIX_MINIO_SH (default tools/minio.sh; the self-test points it at a fake), LUNIX_GATE_PY (default tcpgate.py).
# shellcheck disable=SC2034  # variables are read by the cells that source this file
_l2_here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
L2_REPO="$(cd "$_l2_here/../.." && pwd)"
: "${LUNIX_MINIO_ID:=exit2f}" "${LUNIX_MINIO_SH:=$L2_REPO/tools/minio.sh}" "${LUNIX_GATE_PY:=$_l2_here/tcpgate.py}"
L2_FAIL=0
l2_say() { if declare -F say >/dev/null; then say "$*"; else echo "$*"; fi; }
l2_fail() { l2_say "- FAIL $*"; L2_FAIL=1; }
l2_pass() { l2_say "- PASS $*"; }
l2_need_dir() { [ -n "${LUNIX_X2_DIR:-}" ] && [ -d "$LUNIX_X2_DIR" ] || { echo "lib2: LUNIX_X2_DIR is not a directory" >&2; return 2; }; }

# scrub: stdin to stdout without anything that identifies the host: home and scratch paths, the host name, the user
# name, IPv4 addresses other than 127.0.0.1 (the loopback MinIO), and kernel suffixes after the release number.
scrub() {
  local h u n
  h=$(hostname 2>/dev/null || true); u=$(id -un 2>/dev/null || true); n=$(hostname -s 2>/dev/null || true)
  sed -E \
    -e "s#${HOME:-/nonexistent-home}#<home>#g" \
    -e "s#${LUNIX_X2_DIR:-/nonexistent-dir}#<dir>#g" \
    -e "s#${LUNIX_SPIKE_DIR:-/nonexistent-spike}#<dir>#g" \
    ${h:+-e "s#\\b${h}\\b#<host>#g"} ${n:+-e "s#\\b${n}\\b#<host>#g"} ${u:+-e "s#\\b${u}\\b#<user>#g"} \
    -e 's#\b(10|172|192|169)\.[0-9]+\.[0-9]+\.[0-9]+\b#<ip>#g' \
    -e 's#\b(ip|ec2|i)-[0-9a-f-]{8,}\b#<host>#g'
}

# ---- MinIO ------------------------------------------------------------------------------------------------------
# minio_up: starts the run's MinIO (tools/minio.sh, one container named after LUNIX_MINIO_ID), reads its 0600 env file
# into the environment. A MinIO that cannot start is a failed gate, not a skip (return 2, "blocked: <tool>").
minio_up() {
  l2_need_dir || return 2
  local rc=0 envf
  mkdir -p "$LUNIX_X2_DIR/minio"
  LUNIX_M="$LUNIX_MINIO_ID" LUNIX_SPIKE_DIR="$LUNIX_X2_DIR/minio" timeout -k 5 240 bash "$LUNIX_MINIO_SH" start > "$LUNIX_X2_DIR/minio-start.log" 2>&1 || rc=$?
  if [ "$rc" != 0 ]; then
    echo "blocked: MinIO did not start (rc $rc; 77 = no docker)" >&2; tail -3 "$LUNIX_X2_DIR/minio-start.log" | scrub >&2; return 2
  fi
  L2_MINIO_UP=1
  envf=$(LUNIX_M="$LUNIX_MINIO_ID" LUNIX_SPIKE_DIR="$LUNIX_X2_DIR/minio" bash "$LUNIX_MINIO_SH" env) || { echo "blocked: no MinIO env file" >&2; return 2; }
  set -a; . "$envf"; set +a
  local v
  for v in ENDPOINT BUCKET REGION PATH_STYLE ALLOW_HTTP ACCESS_KEY_ID SECRET_ACCESS_KEY; do
    [ -n "$(eval "echo \"\${LUNIX_S3_TEST_$v:-}\"")" ] || { echo "blocked: LUNIX_S3_TEST_$v missing from the MinIO env file" >&2; return 2; }
  done
  L2_DIRECT_ENDPOINT="$LUNIX_S3_TEST_ENDPOINT"
  return 0
}
# minio_down: stops the container and removes its data directory (nothing of the run stays on the host).
minio_down() {
  [ "${L2_MINIO_UP:-0}" = 1 ] || return 0
  gate_down
  LUNIX_M="$LUNIX_MINIO_ID" LUNIX_SPIKE_DIR="$LUNIX_X2_DIR/minio" timeout -k 5 120 bash "$LUNIX_MINIO_SH" clean >> "$LUNIX_X2_DIR/minio-start.log" 2>&1 || true
  L2_MINIO_UP=0
  unset LUNIX_S3_TEST_ACCESS_KEY_ID LUNIX_S3_TEST_SECRET_ACCESS_KEY
}

# ---- the bucket gate ----------------------------------------------------------------------------------------------
# gate_up [NAME]: tcpgate in front of the MinIO endpoint. Without a name it is the main gate: LUNIX_S3_TEST_ENDPOINT then
# names the gate and LUNIX_EXIT2_GATE_CTL is its control socket (the Rust cells partition and count through it). With a name
# (a, b, ...) it is a second gate for one host of a two-host cell: LUNIX_EXIT2_GATE_<NAME>_ENDPOINT and _CTL.
gate_up() {
  l2_need_dir || return 2
  local n=${1:-main} ep="${L2_DIRECT_ENDPOINT:-$LUNIX_S3_TEST_ENDPOINT}" tp port i up
  tp=${ep#http://}; port=$((${tp##*:} + 1000 + ${#L2_GATES[@]} * 7))
  [ "$port" -lt 64000 ] || port=$((port - 3000))
  local ctl="$LUNIX_X2_DIR/gate-$n.sock" log="$LUNIX_X2_DIR/gate-$n.log" rdy="$LUNIX_X2_DIR/gate-$n.ready"
  rm -f "$rdy"
  python3 -I "$LUNIX_GATE_PY" --listen "127.0.0.1:$port" --target "$tp" --ctl "$ctl" --log "$log" --ready "$rdy" > "$LUNIX_X2_DIR/gate-$n.out" 2>&1 &
  local pid=$!
  for i in $(seq 1 100); do [ -e "$rdy" ] && break; kill -0 "$pid" 2>/dev/null || { echo "gate $n died at start" >&2; return 2; }; sleep 0.1; done
  [ -e "$rdy" ] || { echo "gate $n not ready after 10 s" >&2; return 2; }
  L2_GATES[$n]=$pid; L2_GATE_CTLS[$n]=$ctl
  if [ "$n" = main ]; then
    L2_GATE_PID=$pid; L2_GATE_CTL=$ctl; L2_GATE_LOG=$log
    export LUNIX_S3_TEST_ENDPOINT="http://127.0.0.1:$port" LUNIX_EXIT2_GATE_CTL="$ctl"
  else
    up=$(echo "$n" | tr '[:lower:]' '[:upper:]')
    export "LUNIX_EXIT2_GATE_${up}_ENDPOINT=http://127.0.0.1:$port" "LUNIX_EXIT2_GATE_${up}_CTL=$ctl"
  fi
}
declare -A L2_GATES=() L2_GATE_CTLS=()
gate_down() {
  local n pid i
  for n in "${!L2_GATES[@]}"; do
    pid=${L2_GATES[$n]}
    GATE_NAME=$n gate_ctl quit >/dev/null 2>&1 || true
    for i in $(seq 1 50); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
    kill -0 "$pid" 2>/dev/null && kill "$pid" 2>/dev/null   # our own PID only
    wait "$pid" 2>/dev/null || true
  done
  L2_GATES=(); L2_GATE_CTLS=(); L2_GATE_PID=""
  [ -z "${L2_DIRECT_ENDPOINT:-}" ] || export LUNIX_S3_TEST_ENDPOINT="$L2_DIRECT_ENDPOINT"
  unset LUNIX_EXIT2_GATE_CTL
}
# gate_ctl WORDS...: one control command to the gate GATE_NAME (default main), the reply on stdout; non-zero when the reply
# is an error. `GATE_NAME=a bucket_partition on` partitions host A's gate only.
gate_ctl() {
  local ctl=${L2_GATE_CTLS[${GATE_NAME:-main}]:-${L2_GATE_CTL:-}}
  python3 -I - "$ctl" "$*" <<'PY'
import socket, sys
s = socket.socket(socket.AF_UNIX); s.settimeout(10)
s.connect(sys.argv[1]); s.sendall((sys.argv[2] + "\n").encode())
r = s.makefile().readline().strip(); print(r); sys.exit(1 if r.startswith("error") else 0)
PY
}
# bucket_partition on|off: the bucket stops answering (open connections reset, new ones closed) or answers again.
bucket_partition() {
  case "$1" in on) gate_ctl mode partition >/dev/null ;; off) gate_ctl mode pass >/dev/null ;; *) echo "bucket_partition on|off" >&2; return 2 ;; esac
}
# assert_partition_off: the gate passes traffic (a partition left on turns the cell red: the check after every window).
assert_partition_off() {
  local m; m=$(gate_ctl mode) || { l2_fail "the gate does not answer"; return 1; }
  [ "$m" = pass ] || { l2_fail "the bucket partition was left on (mode $m)"; return 1; }
  l2_pass "no partition left on"
}
# gate_hold METHODS [N [SUBSTR]]: parks the next N requests of those methods (a comma list) whose target contains SUBSTR
# before they reach MinIO; gate_release sends them on.
gate_hold() { gate_ctl hold "$@" >/dev/null; }
gate_release() { gate_ctl release >/dev/null; }
gate_held() { gate_ctl held; }
# request_counts: the gate's JSON (requests per method, total, bytes). request_counts_reset zeroes it.
request_counts() { gate_ctl counts; }
request_counts_reset() { gate_ctl reset >/dev/null; }

# ---- the chain tip ------------------------------------------------------------------------------------------------
# bucket_chain_tip NAME: the published cut_seq of volume NAME from `lunix status NAME --json` (needs lx/status_json).
bucket_chain_tip() {
  status_json "$1" 2>/dev/null | jq -r '[.. | objects | .published_cut_seq? // empty] | first // empty'
}
# chain_tip_sampler NAME FILE: every second one line "unix_s tip" in FILE, in the background (pid in L2_SAMPLER). A tip of 0 is
# not recorded: a daemon that was just restarted reports no published tip until it has read the bucket's chain (seen: 0 for
# three seconds after a kill -9 with 36000 before and after), which is not a tip that went back.
chain_tip_sampler() {
  local name=$1 out=$2
  ( while :; do t=$(bucket_chain_tip "$name"); [ -n "$t" ] && [ "$t" != 0 ] && echo "$(date +%s) $t" >> "$out"; sleep 1; done ) &
  L2_SAMPLER=$!
}
chain_tip_sampler_stop() { [ -n "${L2_SAMPLER:-}" ] && { kill "$L2_SAMPLER" 2>/dev/null; wait "$L2_SAMPLER" 2>/dev/null; }; L2_SAMPLER=""; return 0; }
# chain_tip_monotonic FILE: the sampled tips never decrease and the file has samples (a vacuous pass is a failure).
chain_tip_monotonic() {
  [ -s "$1" ] || { echo "chain_tip_monotonic: no samples in $1" >&2; return 1; }
  awk 'NR>1 && $2<prev {bad=1} {prev=$2} END{exit bad}' "$1"
}

# ---- disk -----------------------------------------------------------------------------------------------------------
# disk_used PATH...: blocks the paths really occupy, bytes.
disk_used() { du -s --block-size=1 "$@" 2>/dev/null | awk '{s+=$1} END{print s+0}'; }
# disk_sampler_start PATH...: every 10 s the bytes the paths occupy; the largest is the run's peak (disk_peak).
disk_sampler_start() {
  local peak="$LUNIX_X2_DIR/disk.peak"; echo 0 > "$peak"
  ( while :; do u=$(disk_used "$@"); [ "$u" -gt "$(cat "$peak")" ] && echo "$u" > "$peak"; sleep 10; done ) &
  L2_DISK_SAMPLER=$!
}
disk_sampler_stop() { [ -n "${L2_DISK_SAMPLER:-}" ] && { kill "$L2_DISK_SAMPLER" 2>/dev/null; wait "$L2_DISK_SAMPLER" 2>/dev/null; }; L2_DISK_SAMPLER=""; return 0; }
disk_peak() { cat "$LUNIX_X2_DIR/disk.peak" 2>/dev/null || echo 0; }
# disk_guard GIB: fails unless the file system of LUNIX_X2_DIR keeps LUNIX_MIN_FREE_GIB (default 120) GiB after GIB more.
disk_guard() {
  local free_kb need=$(( ${1:?GiB} + ${LUNIX_MIN_FREE_GIB:-120} ))
  free_kb=$(df -Pk "$LUNIX_X2_DIR" | awk 'NR==2{print $4}')
  [ $((free_kb / 1048576)) -ge "$need" ] || { echo "disk_guard: need $need GiB free, have $((free_kb / 1048576))" >&2; return 1; }
}

# ---- asserts of the gate (plan M17 4.2) ------------------------------------------------------------------------
# assert_ran NAME LOG: the test NAME ran and passed: no SKIPPED anywhere in the log, a line "test NAME ... " (the result
# may follow later under --nocapture), no FAILED line, and a "test result: ok. N passed" summary with N > 0.
assert_ran() {
  if grep -q 'SKIPPED' "$2"; then l2_fail "$1 printed SKIPPED (it must run on MinIO)"; return 1; fi
  if ! grep -Eq "^test (.*::)?$1 \.\.\." "$2"; then l2_fail "$1 did not run"; return 1; fi
  if grep -Eq "^test (.*::)?$1 \.\.\. FAILED|^test result: FAILED" "$2"; then l2_fail "$1 failed"; return 1; fi
  if ! grep -Eq '^test result: ok\. [1-9][0-9]* passed' "$2"; then l2_fail "$1: no passing test result in the log"; return 1; fi
  l2_pass "$1 ran (no SKIPPED)"
}
# assert_count LABEL GOT WANT: exact (the 20-of-20 count, iteration counts).
assert_count() {
  if [ "$2" = "$3" ]; then l2_pass "$1: $2 of $3"; else l2_fail "$1: $2 of $3"; return 1; fi
}
# assert_ratio_le LABEL A B MAX: A/B <= MAX (the size gate's 1.5), B > 0; the ratio is printed.
assert_ratio_le() {
  awk -v a="$2" -v b="$3" -v m="$4" 'BEGIN{ if (b <= 0) exit 2; exit !(a / b <= m) }'
  local rc=$?
  local r; r=$(awk -v a="$2" -v b="$3" 'BEGIN{ if (b > 0) printf "%.3f", a / b; else print "n/a" }')
  case $rc in 0) l2_pass "$1: ratio $r <= $4" ;; 2) l2_fail "$1: no base measurement ($3)"; return 1 ;; *) l2_fail "$1: ratio $r > $4"; return 1 ;; esac
}

# ---- the cell record ------------------------------------------------------------------------------------------------
# cell_record CELL COMMAND SEED [extra key=value ...]: one scrubbed markdown block on stdout (and appended to
# $LUNIX_X2_DIR/records.md): kernel release (the number only), CPU model and count, file system types, fio and MinIO
# versions, the command, the seed, the git revision, disk used (LUNIX_X2_DISK_PATHS), and the requests per kind.
cell_record() {
  local cell=$1 cmd=$2 seed=$3; shift 3
  local mver rev disk reqs fsv
  mver=$(grep -Eo 'RELEASE\.[0-9T-]+Z' "$LUNIX_MINIO_SH" 2>/dev/null | head -1); : "${mver:=unknown}"
  rev="${LUNIX_GIT_REV:-$(git -C "$L2_REPO" rev-parse --short=12 HEAD 2>/dev/null || echo unknown)}"
  # shellcheck disable=SC2086  # a list of paths
  disk=$(disk_used ${LUNIX_X2_DISK_PATHS:-$LUNIX_X2_DIR})
  reqs=$(if [ -n "${L2_GATE_PID:-}" ]; then request_counts 2>/dev/null; else echo '"no gate"'; fi)
  fsv=$(awk '$3 !~ /^(proc|sysfs|cgroup2?|devpts|devtmpfs|tmpfs|mqueue|securityfs|debugfs|tracefs|fusectl|configfs|pstore|bpf|autofs|hugetlbfs|binfmt_misc|overlay|squashfs)$/ {print $3}' /proc/mounts | sort -u | paste -sd, -)
  {
    echo "### cell $cell"
    echo "- command: $cmd"
    echo "- seed: $seed"
    echo "- git revision: $rev"
    echo "- kernel: $(uname -r | cut -d- -f1)"
    echo "- cpu: $(lscpu | sed -n 's/^Model name: *//p' | head -1), $(nproc) cpus"
    echo "- filesystems: ${fsv:-unknown}"
    echo "- fio: $(fio --version 2>&1 | head -1 || true)"
    echo "- minio: $mver"
    echo "- disk used: $disk bytes (peak sampled: $(disk_peak) bytes)"
    echo "- requests: $reqs"
    local kv; for kv in "$@"; do echo "- ${kv%%=*}: ${kv#*=}"; done
    echo "- date: $(date -u +%FT%TZ)"
  } | scrub | tee -a "${LUNIX_X2_DIR:-/dev/null}/records.md" 2>/dev/null || true
}

# ---- running a Rust cell ----------------------------------------------------------------------------------------
# l2_cell_env_dir PREFIX: makes LUNIX_X2_DIR (a fresh scratch directory of the run) when it is not set; the cells remove it
# at the end through l2_cleanup.
l2_cell_env_dir() {
  if [ -z "${LUNIX_X2_DIR:-}" ]; then LUNIX_X2_DIR=$(mktemp -d "${LUNIX_X2_BASE:-$HOME}/$1.XXXXXX") || return 2; fi
  mkdir -p "$LUNIX_X2_DIR"; export LUNIX_X2_DIR
  L2_OWN_DIR=1
}
# l2_cleanup: the gates and MinIO down, the scratch removed (a run leaves nothing on the host).
l2_cleanup() {
  trap - EXIT INT TERM
  chain_tip_sampler_stop; disk_sampler_stop
  gate_down; minio_down
  [ "${L2_OWN_DIR:-0}" = 1 ] && [ -n "${LUNIX_X2_DIR:-}" ] && rm -rf "$LUNIX_X2_DIR"
  return 0
}
# l2_cargo_test LOG ARGS...: `cargo test --release` of lunixd with the testsupport and crashpoints features, output to LOG
# (the debug info is off: a small target), the exit status returned.
l2_cargo_test() {
  local log=$1; shift
  CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 cargo test -j "${LUNIX_JOBS:-4}" --release -p lunixd --features "${L2_FEATURES:-testsupport,crashpoints}" "$@" > "$log" 2>&1
}
