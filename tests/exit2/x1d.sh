#!/bin/bash
# shellcheck disable=SC2034,SC2154,SC2319,SC2153  # variables are read by functions taken from x1c.sh and by the sourced libraries
# X1-D (plan M17, design 4.4): the provider cell. Three iterations of X1-C's iteration (x1c.sh x_iter, without the sweep)
# against a bucket named by the environment: 4 GiB volume, ext4; #1 ends with a graceful detach, #2 and #3 with a kill -9 at
# a seeded random time and recovery. Each is judged as in X1-C (load, prefix, e2fsck, published tip, detach with release,
# fsck --deep, fsck --bucket --deep, no I/O error, destroy local + import + same files + prefix). The first iteration that is
# not green stops the cell; nothing is retried. No MinIO is started and no gate sits in the path.
#
#   x1d.sh start LOG BUILD_LOCK ROOT_LOCK   reads NAME=value lines on stdin, detaches `run` under both locks, output to LOG
#   x1d.sh [run]                            the cell, from the environment
#
# The lead starts it detached, credentials on stdin only (printf is a shell builtin: nothing shows in `ps`). From the lead's
# machine, after `tools/remote.sh sync` and a release build of lunixd, lunix and lunix-ublk-testd on the host:
#
#   for v in $(compgen -v | grep -E '^LUNIX_(S3_X1D|X1D)_[A-Z_]+$'); do printf '%s=%s\n' "$v" "${!v}"; done |
#     ssh -o BatchMode=yes "$LUNIX_HOST" 'cd <src> && sudo -n env LUNIX_BIN_DIR=<bin> LUNIX_SPIKE_DIR=<scratch> \
#       bash tests/exit2/x1d.sh start <log> <home>/.lunix-build.lock <base>/root.lock'
#
# It prints "started" and returns; the last line of <log> is "x1d: ended rc=N" (0 green). A busy lock ends it with rc 75.
#
# Environment:
#   LUNIX_S3_X1D_BUCKET, _REGION                         required
#   LUNIX_S3_X1D_ENDPOINT, _PATH_STYLE, _ALLOW_HTTP      only for a MinIO rehearsal (or a non-AWS provider)
#   LUNIX_S3_X1D_ACCESS_KEY_ID, _SECRET_ACCESS_KEY, _SESSION_TOKEN   without the first two: "skipped: no credentials", exit 0
#   LUNIX_X1D_PREFIX       key prefix; every object goes under <prefix>/<run id>/. Nothing outside is touched by the script,
#                          and it never deletes what it wrote (the lead empties the prefix)
#   LUNIX_X1D_VALID_S      seconds the credentials stay valid; at least the cell's time cap (2700: a role session of one hour covers it)
#   LUNIX_X1D_ACCOUNT      optional account id, only to redact and scan it
#   LUNIX_X1D_MAX_REQUESTS, _MAX_WRITTEN_GIB, _MAX_STORED_GIB   caps (50000, 30, 30); they can only be lowered
#   LUNIX_BIN_DIR, LUNIX_SPIKE_DIR                       as for every device cell
#
# What is counted (a watcher, every second; at 90 % of the request cap or 80 % of a byte cap the load is ended, the cell
# detaches and reports STOPPED: cap; the watcher goes on counting until the cell is gone):
#   requests  daemon status `backend.requests` (get with ranged GETs, put, list, head, delete), summed over daemon restarts and
#             the importing daemon, PLUS a bound for what status does not show (x1d_bound: the add's doctor, fsck --bucket,
#             the import before its attach, multipart, the last second before a kill). The running iteration is charged a
#             provisional bound from its start (x1d_provisional), so the total at a stop is not below the truth
#   written   bytes the host sent on its network interfaces (lo for a loopback endpoint): an upper bound, headers included
#   stored    bounded by written (nothing is stored that was not sent)
#   read      bytes received on the same interfaces (an upper bound; reported, no cap)
# A cap stop is not a red of the product: no volume, state or key is kept for it (logs and table stay).
# The output has paths relative to the scratch directory (or the source tree) only. A kept file with a NUL byte is not
# redacted; when it holds a value it is named as "not redacted, keep on the host".
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
X1D_CELL_S=2700
X1D_ITERS=3
X1D_FSIZE=$((128 << 20))   # per fio job, four jobs
X1D_NET=/sys/class/net
X1D_CRED_NAMES="LUNIX_S3_X1D_ACCESS_KEY_ID LUNIX_S3_X1D_SECRET_ACCESS_KEY LUNIX_S3_X1D_SESSION_TOKEN"
X1D_NAMES="$X1D_CRED_NAMES LUNIX_S3_X1D_BUCKET LUNIX_X1D_ACCOUNT X1D_HOST"
X1D_CELL=(bash "$here/x1d.sh" cell)

x1d_refuse() { echo "x1d: refused: $*" >&2; return 2; }
x1d_flag() { case "$1" in 1|true|yes) echo 1 ;; *) echo 0 ;; esac; }
# x1d_cap NAME DEFAULT: the value of $NAME, a number not above DEFAULT
x1d_cap() {
  local v=${!1:-$2}
  [[ "$v" =~ ^[0-9]{1,9}$ ]] && [ $((10#$v)) -le "$2" ] || { x1d_refuse "$1 must be a number <= $2 (a cap can only be lowered)"; return 2; }
  echo $((10#$v))
}
# x1d_check_env: 77 = no credentials, 2 = refused (the reason on stderr, never a value)
x1d_check_env() {
  [ -n "${LUNIX_S3_X1D_ACCESS_KEY_ID:-}" ] && [ -n "${LUNIX_S3_X1D_SECRET_ACCESS_KEY:-}" ] || { echo "skipped: no credentials"; return 77; }
  local p=${LUNIX_X1D_PREFIX:-} c
  while [ "${p#/}" != "$p" ]; do p=${p#/}; done
  while [ "${p%/}" != "$p" ]; do p=${p%/}; done
  [[ "$p" =~ ^[A-Za-z0-9._-]+(/[A-Za-z0-9._-]+)*$ ]] || { x1d_refuse "LUNIX_X1D_PREFIX must name a prefix of its own (not empty, not /)"; return 2; }
  for c in ${p//\// }; do [ "$c" != . ] && [ "$c" != .. ] || { x1d_refuse "LUNIX_X1D_PREFIX has a . or .. component"; return 2; }; done
  X1D_PREFIX=$p
  [[ "${LUNIX_S3_X1D_BUCKET:-}" =~ ^[a-z0-9][a-z0-9.-]{2,62}$ ]] || { x1d_refuse "LUNIX_S3_X1D_BUCKET is missing or not a bucket name"; return 2; }
  [[ "${LUNIX_S3_X1D_REGION:-}" =~ ^[a-z0-9-]+$ ]] || { x1d_refuse "LUNIX_S3_X1D_REGION is missing or not a region"; return 2; }
  local ep=${LUNIX_S3_X1D_ENDPOINT:-}
  [[ -z "$ep" || "$ep" =~ ^https?://[A-Za-z0-9.:-]+/?$ ]] || { x1d_refuse "LUNIX_S3_X1D_ENDPOINT must be http(s)://host[:port]"; return 2; }
  X1D_HOST=${ep#*://}; X1D_HOST=${X1D_HOST%/}; X1D_HOST=${X1D_HOST%:*}; X1D_LOOPBACK=0
  case "$X1D_HOST" in 127.*|localhost) X1D_HOST=""; X1D_LOOPBACK=1 ;; esac
  export X1D_HOST
  [[ "${LUNIX_X1D_VALID_S:-}" =~ ^[0-9]{1,9}$ ]] && [ $((10#$LUNIX_X1D_VALID_S)) -ge "$X1D_CELL_S" ] \
    || { x1d_refuse "LUNIX_X1D_VALID_S must be at least $X1D_CELL_S (the cell's time cap)"; return 2; }
  X1D_MAX_REQ=$(x1d_cap LUNIX_X1D_MAX_REQUESTS 50000) || return 2
  X1D_MAX_WRITTEN=$(x1d_cap LUNIX_X1D_MAX_WRITTEN_GIB 30) || return 2
  X1D_MAX_STORED=$(x1d_cap LUNIX_X1D_MAX_STORED_GIB 30) || return 2
  # every child (daemon, CLI, fsck) reads the credentials from the environment
  export LUNIX_S3_X1D_ACCESS_KEY_ID LUNIX_S3_X1D_SECRET_ACCESS_KEY LUNIX_S3_X1D_SESSION_TOKEN
}

# ---- redaction and scan: the values are read from the environment or a pipe, never put on a command line -------------------
# x1d_py stream NAMES < in > out | x1d_py files NAMES PATH...: the values of NAMES (and any ARN) become <redacted>
X1D_PY='
import os, re, sys
def paths():
    out = []
    for n, to in (("LUNIX_SPIKE_DIR", ""), ("X1D_TREE", ""), ("LUNIX_BIN_DIR", "bin/"), ("HOME", "<home>/")):
        d = os.environ.get(n, "").rstrip("/")
        if d.startswith("/"):
            out += [(p.encode(), to.encode()) for p in {d, os.path.realpath(d)}]
    return sorted(out, key=lambda x: len(x[0]), reverse=True)
def relative(b, table):
    for p, to in table:
        b = b.replace(p + b"/", to)
        b = re.sub(re.escape(p) + rb"(?![A-Za-z0-9._-])", to.rstrip(b"/") or b".", b)
    return re.sub(rb"/home/[^/\s:]+", b"<home>", b)
mode, vals = sys.argv[1], sorted((os.environ.get(n, "").encode() for n in sys.argv[2].split()), key=len, reverse=True)
def clean(b):
    for v in vals:
        if v:
            b = b.replace(v, b"<redacted>")
    return re.sub(rb"arn:aws[a-z-]*:[A-Za-z0-9_+=,.@:/*-]+", b"<redacted>", b)
if mode == "stream":
    table = paths()
    for line in sys.stdin.buffer:
        if re.match(rb".*: line [0-9]+: +[0-9]+ Killed( |$)", line):
            continue
        sys.stdout.buffer.write(clean(relative(line, table)))
        sys.stdout.buffer.flush()
else:
    base = os.environ.get("LUNIX_SPIKE_DIR", "/")
    for top in sys.argv[3:]:
        for d, _, files in os.walk(top):
            for f in files:
                p = os.path.join(d, f)
                if os.path.islink(p) or not os.path.isfile(p):
                    continue
                with open(p, "rb") as h:
                    old = h.read()
                new = clean(old)
                if new != old and b"\0" in old:
                    print("x1d: not redacted, keep on the host: " + os.fsdecode(clean(os.fsencode(os.path.relpath(p, base)))))
                elif new != old:
                    with open(p, "wb") as h:
                        h.write(new)
'
x1d_py() { python3 -I -u -c "$X1D_PY" "$@"; }
x1d_values() { local n; for n in $1; do [ -z "${!n:-}" ] || printf '%s\n' "${!n}"; done; }
# x1d_scan NAMES PATH...: 0 when no value of NAMES is in any file under the paths; a hit or a scan that could not run is 1
x1d_scan() {
  local names=$1 rc; shift
  grep -rqF -D skip -f <(x1d_values "$names") -- "$@" 2>/dev/null; rc=$?
  [ "$rc" = 1 ]
}
# x1d_scan_text NAMES PATH...: the same, without the files that have a NUL byte (they are not redacted)
x1d_scan_text() {
  local names=$1 list f n m rc=0 g; shift
  list=$(mktemp) || return 1
  find "$@" -type f -print0 > "$list" 2>/dev/null || rc=1
  while IFS= read -r -d '' f; do
    n=$(wc -c < "$f") || { rc=1; continue; }
    m=$(tr -d '\0' < "$f" | wc -c)
    [ "$n" = "$m" ] || continue
    grep -qF -f <(x1d_values "$names") -- "$f" 2>/dev/null; g=$?
    [ "$g" = 1 ] || rc=1
  done < "$list"
  rm -f "$list"
  return "$rc"
}

# ---- counting and caps -----------------------------------------------------------------------------------------------------
# x1d_net: "sent received", bytes, summed over lo (loopback endpoint) or every interface backed by a device
x1d_net() {
  local d tx=0 rx=0 n=0
  for d in "$X1D_NET"/*; do
    if [ "$X1D_LOOPBACK" = 1 ]; then [ "${d##*/}" = lo ] || continue; else [ -e "$d/device" ] || continue; fi
    tx=$((tx + $(cat "$d/statistics/tx_bytes"))); rx=$((rx + $(cat "$d/statistics/rx_bytes"))); n=$((n + 1))
  done
  [ "$n" -gt 0 ] && echo "$tx $rx"
}
# x1d_tick: one sample of the daemon's counters added to $OUT/req.now ("get put list head delete", whole cell). The daemon
# counts since the attach: another daemon PID or a counter that went down starts again from zero.
X1D_LAST=(0 0 0 0 0); X1D_SUM=(0 0 0 0 0); X1D_PID=""
x1d_tick() {
  local pid line k reset=0; local -a cur
  pid=$(cat "$ST/daemon.pid" 2>/dev/null)
  line=$(LX_TIMEOUT=10 lx status x1c --json 2>/dev/null | jq -r '.backend.requests // empty | "\(.get) \(.put) \(.list) \(.head) \(.delete)"' 2>/dev/null)
  [ -n "$line" ] || return 0
  read -r -a cur <<< "$line"
  [ "$pid" = "$X1D_PID" ] || reset=1
  for k in 0 1 2 3 4; do [ "${cur[k]}" -ge "${X1D_LAST[k]}" ] || reset=1; done
  for k in 0 1 2 3 4; do
    if [ "$reset" = 1 ]; then X1D_SUM[k]=$((X1D_SUM[k] + cur[k])); else X1D_SUM[k]=$((X1D_SUM[k] + cur[k] - X1D_LAST[k])); fi
  done
  X1D_LAST=("${cur[@]}"); X1D_PID=$pid
  echo "${X1D_SUM[*]}" > "$OUT/req.new" && mv "$OUT/req.new" "$OUT/req.now"
}
x1d_requests_seen() { cat "$OUT/req.now" 2>/dev/null || echo "0 0 0 0 0"; }
x1d_bound_total() { awk '{s += $1} END {print s + 0}' "$OUT/bound" 2>/dev/null || echo 0; }
x1d_total() { x1d_requests_seen | awk -v b="$(x1d_bound_total)" '{print $1 + $2 + $3 + $4 + $5 + b}'; }
# x1d_provisional: what the iteration that starts now is charged until its own bound is known
x1d_provisional() { cat "$OUT/bound" 2>/dev/null | awk '$1 > m {m = $1} END {print (m + 1 > 2000) ? m + 1 : 2000}'; }
# x1d_charge KEEP [VALUE]: $OUT/bound becomes its first KEEP lines and VALUE, in one step (the watcher reads it)
x1d_charge() { { head -n "$1" "$OUT/bound" 2>/dev/null; [ $# -lt 2 ] || echo "$2"; } > "$OUT/bound.new"; mv "$OUT/bound.new" "$OUT/bound"; }
# x1d_bound FSCK_JSON: requests of one iteration that status does not show, as a bound: the add's doctor (plan G19: 400),
# fsck --bucket and the import before its attach (each 2 per commit, segment and pack of the fsck report, plus 250; about
# twice what the MinIO trace showed), and 200 for multipart calls and the last unsampled second of a killed daemon.
# Status 1 when the report cannot be read.
x1d_bound() {
  local n; n=$(jq -r '.stats.commits + .stats.segments + .stats.packs' "$1" 2>/dev/null)
  [[ "$n" =~ ^[0-9]+$ ]] || return 1
  echo $((400 + 2 * (2 * n + 250) + 200))
}
# x1d_over: prints the cap that is reached: requests at 90 % or more, bytes at 80 % (0 = one is)
x1d_over() {
  local req w now
  req=$(x1d_total)
  [ $((req * 100)) -lt $((X1D_MAX_REQ * 90)) ] || { echo "requests: $req of $X1D_MAX_REQ"; return 0; }
  now=$(x1d_net) || { echo "the network counters cannot be read"; return 0; }
  w=$((${now% *} - $(cut -d' ' -f1 "$OUT/net0")))
  [ $((w * 100)) -lt $((X1D_MAX_WRITTEN * (1 << 30) * 80)) ] || { echo "written: $w bytes of $X1D_MAX_WRITTEN GiB"; return 0; }
  [ $((w * 100)) -lt $((X1D_MAX_STORED * (1 << 30) * 80)) ] || { echo "stored: at most $w bytes of $X1D_MAX_STORED GiB"; return 0; }
  return 1
}
# x1d_watch: until the cell's shell (MAIN_PID) is gone. At a cap, once: the load is ended (exact PIDs) and the cell gets a
# TERM, whose trap unmounts, detaches and cleans up. The counting goes on meanwhile.
x1d_watch() {
  local why p fired=0
  while kill -0 "$MAIN_PID" 2>/dev/null; do
    x1d_tick
    if [ "$fired" = 0 ] && why=$(x1d_over); then
      fired=1
      echo "$why" > "$OUT/cap.stop"; echo "STOPPED: cap ($why)"
      for p in $(cat "$OUT/load.pids" 2>/dev/null); do kill -TERM "$p" 2>/dev/null; done
      kill -TERM "$MAIN_PID" 2>/dev/null
    fi
    sleep 1
  done
}

# ---- evidence: not for a cap stop ------------------------------------------------------------------------------------------
# x1d_capped_only: the cell stops at a cap and nothing is red: no failed or wedged step, no new I/O error, no daemon exit
# other than the planned SIGKILL of the running iteration
x1d_capped_only() {
  [ -e "$OUT/cap.stop" ] && [ ! -e "$OUT/w9.flag" ] && [ ! -e "$OUT/WEDGED" ] || return 1
  [ "${X_FAIL:-0}" = 0 ] && [ "${I_STATUS:-pass}" != fail ] && [ "${RUN_STATUS:-pass}" != fail ] || return 1
  [ -z "${X_IO0:-}" ] || [ "$(ioerrs)" = "$X_IO0" ] || return 1
  [ ! -e "$OUT/sup-exits.log" ] || dev_exits_judge "${X1D_PLANNED:-0}" > /dev/null
}
# x1d_hook_evidence: devlib.sh's dev_keep_evidence, skipped for a cap stop (the volume, state and keys then go)
x1d_hook_evidence() {
  eval "x1d_orig_$(declare -f dev_keep_evidence)"
  dev_keep_evidence() {
    if x1d_capped_only; then echo "cap stop, nothing red: no evidence kept (logs and table stay)"; return 0; fi
    x1d_orig_dev_keep_evidence "$@"
  }
}

# ---- the iterations ----------------------------------------------------------------------------------------------------------
x1d_iterations() {
  local i seed kind arg kt t0 why r0 r1 n0 n1 bound prov
  {
    echo "| # | seed | kill after s | verdict | wall s | get | put | list | head | delete | unseen (bound) | bytes out | bytes in |"
    echo "|---|---|---|---|---|---|---|---|---|---|---|---|---|"
  } > "$OUT/table.md"
  for i in $(seq 1 "$X1D_ITERS"); do
    seed=$((SEED_BASE + i))
    if [ "$i" = 1 ]; then kind=count; arg="$OUT/counts.unused"; kt=graceful   # no kill: "count" ignores arg with a plain lunixd
    else kind="time"; arg=$(rand_in "$seed" 15 30); kt=$arg; fi
    prov=$(x1d_provisional); x1d_charge $((i - 1)) "$prov"
    if why=$(x1d_over); then
      x1d_charge $((i - 1)); echo "$why" > "$OUT/cap.stop"; say "STOPPED: cap ($why), iteration $i not started"; FAIL=1; break
    fi
    X1D_PLANNED=0; [ "$kind" != time ] || X1D_PLANNED=1
    say ""; say "## iteration $i (seed $seed, kill: $kt)"
    read -r -a r0 <<< "$(x1d_requests_seen)"; n0=$(x1d_net); t0=$SECONDS
    x_iter "d$i" ext4 65536 "$kind" "$arg" "$seed" 1 0
    rm -f "$OUT/load.pids"
    bound=$(x1d_bound "$OUT/raw/bfsck-d$i.json") || bound=$prov; x1d_charge $((i - 1)) "$bound"
    read -r -a r1 <<< "$(x1d_requests_seen)"; n1=$(x1d_net)
    echo "| $i | $seed | $kt | $I_STATUS | $((SECONDS - t0)) | $((r1[0] - r0[0])) | $((r1[1] - r0[1])) | $((r1[2] - r0[2])) | $((r1[3] - r0[3])) | $((r1[4] - r0[4])) | $bound | $((${n1% *} - ${n0% *})) | $((${n1#* } - ${n0#* })) |" >> "$OUT/table.md"
    [ "$I_STATUS" = pass ] || { FAIL=1; say "- STOP: iteration $i is $I_STATUS; nothing is retried"; break; }
    if why=$(x1d_over); then echo "$why" > "$OUT/cap.stop"; say "STOPPED: cap ($why)"; FAIL=1; break; fi
  done
  assert_count "green iterations" "$X_PASS" "$X1D_ITERS" || FAIL=1
}

# ---- the run: the cell as a child, then its output and files are filtered, scanned and judged --------------------------------
x1d_run() {
  : "${LUNIX_SPIKE_DIR:?LUNIX_SPIKE_DIR is not set}"
  export OUT="$LUNIX_SPIKE_DIR/x1d-out"
  X1D_RUN_ID=${X1D_RUN_ID:-$(date -u +%Y%m%dT%H%M%S)-$$}; export X1D_RUN_ID
  local raw="$LUNIX_SPIKE_DIR/x1d-run.raw" child tp rc red=0 rows
  local -a kept=()
  rm -rf "$OUT" "$raw"; mkdir -p "$LUNIX_SPIKE_DIR"; ( umask 077; : > "$raw" )
  echo "x1d: run $X1D_RUN_ID"
  "${X1D_CELL[@]}" > "$raw" 2>&1 < /dev/null &
  child=$!
  trap 'kill -TERM "$child" 2>/dev/null' INT TERM HUP
  tail -n +1 -f --pid="$child" "$raw" | X1D_TREE="${here%/tests/exit2}" x1d_py stream "$X1D_NAMES" &
  tp=$!
  while :; do wait "$child"; rc=$?; kill -0 "$child" 2>/dev/null || break; done
  wait "$tp"
  trap - INT TERM HUP
  # state, volumes and keys name the bucket; a cell that could not clean up (9) keeps them for the lead
  [ "$rc" = 9 ] || rm -rf "${LUNIX_SPIKE_DIR:?}/x1d-state" "${LUNIX_SPIKE_DIR:?}/x1d-vols" "${LUNIX_SPIKE_DIR:?}/x1d-keys"
  for d in "$OUT" "$LUNIX_SPIKE_DIR"/evidence-x1d-*; do [ -d "$d" ] && kept+=("$d"); done
  x1d_scan "$X1D_CRED_NAMES" "$raw" "${kept[@]}" || { echo "x1d: FAIL a credential value was written to a file or the output"; red=1; }
  rm -f "$raw"
  if [ ${#kept[@]} -gt 0 ]; then
    x1d_py files "$X1D_NAMES" "${kept[@]}" || { echo "x1d: FAIL the kept files could not be filtered"; red=1; }
    x1d_scan_text "$X1D_NAMES" "${kept[@]}" || { echo "x1d: FAIL a bucket, endpoint, account or credential value is in a kept text file"; red=1; }
  fi
  cat "$OUT/table.md" 2>/dev/null
  echo "requests seen (get put list head delete): $(x1d_requests_seen); unseen, bound: $(x1d_bound_total); total $(x1d_total) of $X1D_MAX_REQ"
  rows=$(grep -cE '^\| [0-9]+ \| [0-9]+ \| [a-z0-9]+ \| pass \|' "$OUT/table.md" 2>/dev/null)
  echo "green iterations: ${rows:-0} of $X1D_ITERS"
  [ "${rows:-0}" = "$X1D_ITERS" ] && [ "$rc" = 0 ] || red=1
  if [ -e "$OUT/cap.stop" ]; then echo "STOPPED: cap ($(cat "$OUT/cap.stop")), not green"; red=1; fi
  if [ "$red" = 0 ]; then echo "x1d: PASS"; else echo "x1d: FAIL (cell rc $rc)"; fi
  return "$red"
}

# x1d_start LOG BUILD_LOCK ROOT_LOCK: NAME=value lines on stdin into the environment, then `run` detached under both locks
x1d_start() {
  [ $# = 3 ] || { x1d_refuse "usage: x1d.sh start LOG BUILD_LOCK ROOT_LOCK"; return 2; }
  local line rc
  while IFS= read -r line; do
    [[ "$line" =~ ^LUNIX_(S3_X1D|X1D)_[A-Z_]+= ]] || { x1d_refuse "stdin takes only LUNIX_S3_X1D_* and LUNIX_X1D_* lines"; return 2; }
    export "${line?}"
  done
  x1d_check_env; rc=$?
  [ "$rc" != 77 ] || return 0
  [ "$rc" = 0 ] || return "$rc"
  export LUNIX_ROOT_TESTS=1
  # shellcheck disable=SC2016  # expanded by the inner shell
  setsid nohup bash -c 'flock -n -E 75 -o "$1" flock -n -E 75 -o "$2" bash "$3" run; echo "x1d: ended rc=$?"' _ "$2" "$3" "$here/x1d.sh" > "$1" 2>&1 < /dev/null &
  echo started
}

[ "${BASH_SOURCE[0]}" = "$0" ] || return 0   # sourced by the self-test
MODE=${1:-run}
case "$MODE" in
  start) shift; x1d_start "$@"; exit ;;
  run)
    x1d_check_env; rc=$?
    [ "$rc" != 77 ] || exit 0
    [ "$rc" = 0 ] || exit "$rc"
    x1d_run; exit ;;
  cell) ;;
  *) echo "usage: x1d.sh [run] | start LOG BUILD_LOCK ROOT_LOCK" >&2; exit 2 ;;
esac

# ---- the cell (root; started by x1d_run) -------------------------------------------------------------------------------------
x1d_check_env || exit 2
: "${LUNIX_BIN_DIR:?LUNIX_BIN_DIR is not set}" "${LUNIX_SPIKE_DIR:?LUNIX_SPIKE_DIR is not set}" "${X1D_RUN_ID:?}"
export SCRIPT_CAP=$((X1D_CELL_S - 300))
VOL_GIB=4; QUEUES=2; COMMIT_INTERVAL_MS=2000; MKFS_GIB=12; DEV_CFG_EXTRA=""
export COMMIT_INTERVAL_MS MKFS_GIB
. "$here/../exit/lib.sh"; . "$here/../exit/crashlib.sh"; . "$here/lib2.sh"; . "$here/devlib.sh"

# the iteration of x1c.sh, taken from the file (not copied; x1c.sh is not changed)
x1d_take() {
  eval "$(awk -v f="$1() {" 'index($0, f) == 1 {p = 1; if ($0 ~ /}$/) {print; exit}} p {print} p && /^}/ {exit}' "$here/x1c.sh")"
  declare -F "$1" >/dev/null || { echo "x1d: x1c.sh has no function $1" >&2; exit 2; }
}
for fn in ioerrs rand_in stop_compare x_iter x_import_check x_import_steps dev_iter_cleanup x_report; do x1d_take "$fn"; done
PART=x1d; CMD="bash tests/exit2/x1d.sh"; SCN=normal; IMP_FIRST=""; STOP_ON_FAIL=1
IOERR_PAT='I/O error, dev ublkb'; GC_EVERY_S=15; CACHE_CAP_MIN=1G; WL_SECS=45; POST_SECS=20; RUN_CAP_S=420
: "${SEED_BASE:=4100}"
X_DONE=0; X_PASS=0; X_FAIL=0; X_UNREACHED=0; X_STOP=0

# no MinIO and no gate: the backend is the one of the environment. x1c.sh names the objects
# s3://$LUNIX_S3_TEST_BUCKET/x1c-<label>, so the run's prefix goes into that variable.
minio_up() {
  LUNIX_S3_TEST_BUCKET="$LUNIX_S3_X1D_BUCKET/$X1D_PREFIX/$X1D_RUN_ID"; LUNIX_S3_TEST_REGION=$LUNIX_S3_X1D_REGION
  LUNIX_S3_TEST_ENDPOINT=${LUNIX_S3_X1D_ENDPOINT:-}
  LUNIX_S3_TEST_ACCESS_KEY_ID=$LUNIX_S3_X1D_ACCESS_KEY_ID; LUNIX_S3_TEST_SECRET_ACCESS_KEY=$LUNIX_S3_X1D_SECRET_ACCESS_KEY
}
gate_up() { :; }; gate_down() { :; }; minio_down() { :; }; request_counts_reset() { :; }
dev_cred_scan() { x1d_scan "$X1D_CRED_NAMES" "$OUT" "$LUNIX_X2_DIR" "$ST"; }
# the load: smaller files than X1-C (the requests and bytes are paid for); its PIDs are kept for the cap watcher
eval "x1d_orig_$(declare -f dev_load_start)"
dev_load_start() {
  x1d_orig_dev_load_start "$1" "$2" "$3" "$X1D_FSIZE" "$5"
  echo "$FIO_PID $S1_PID $S2_PID $HB_PID $PW_PID" > "$OUT/load.pids"
}
eval "x1d_orig_$(declare -f dev_load_finish)"
dev_load_finish() { rm -f "$OUT/load.pids"; x1d_orig_dev_load_finish "$@"; }

x1d_hook_evidence
export LUNIXD="$LUNIX_BIN_DIR/lunixd"
dev_prepare x1d "$QUEUES"
BUCKET_DATA="$LUNIX_X2_DIR/no-bucket-data"   # x1c.sh removes and keeps MinIO's files here; there are none
# the daemon's backend and the bucket fsck: as configured by the environment; the daemon reads LUNIX_S3_X1D_* itself
CFG_EXTRA="queues = $QUEUES
backend.main.region = \"$LUNIX_S3_X1D_REGION\"
backend.main.env_prefix = \"LUNIX_S3_X1D\""
FSCK_BUCKET_Q="region=$LUNIX_S3_X1D_REGION"
[ -z "${LUNIX_S3_X1D_ENDPOINT:-}" ] || { CFG_EXTRA="$CFG_EXTRA
backend.main.endpoint = \"$LUNIX_S3_X1D_ENDPOINT\""; FSCK_BUCKET_Q="$FSCK_BUCKET_Q&endpoint=$LUNIX_S3_X1D_ENDPOINT"; }
for f in path_style allow_http; do
  v="LUNIX_S3_X1D_${f^^}"
  [ "$(x1d_flag "${!v:-}")" = 0 ] || { CFG_EXTRA="$CFG_EXTRA
backend.main.$f = true"; FSCK_BUCKET_Q="$FSCK_BUCKET_Q&$f=1"; }
done
write_config
export LUNIX_S3_FSCK_SESSION_TOKEN="${LUNIX_S3_X1D_SESSION_TOKEN:-}"   # the keys are exported by dev_bucket_fsck
sed 's/^\[mixed\]$/[mixed]\nrate=,4m/' "$FIO_JOB" > "$OUT/x1d-load.fio"
grep -q '^rate=' "$OUT/x1d-load.fio" || { say "FAIL: the fio job has no [mixed] section to limit"; exit 1; }
FIO_JOB="$OUT/x1d-load.fio"

x1d_net > "$OUT/net0" || { say "FAIL: no network interface to count bytes on"; FAIL=1; exit 1; }
say "# X1-D ($(date -u +%FT%TZ), kernel $(uname -r | cut -d- -f1)): $VOL_GIB GiB, $X1D_ITERS iterations, caps $X1D_MAX_REQ requests, $X1D_MAX_WRITTEN GiB written, $X1D_MAX_STORED GiB stored"
MAIN_PID=$$
x1d_watch < /dev/null &
x1d_iterations
n=$(x1d_net)
say "- totals: requests seen (get put list head delete) $(x1d_requests_seen), unseen bound $(x1d_bound_total); bytes sent $((${n% *} - $(cut -d' ' -f1 "$OUT/net0"))), received $((${n#* } - $(cut -d' ' -f2 "$OUT/net0")))"
LUNIX_MINIO_SH=/dev/null cell_record x1d "$CMD" "$SEED_BASE" "iterations=$X_DONE" "passed=$X_PASS" >> "$R"
exit "$FAIL"
