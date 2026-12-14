#!/bin/bash
# M16 device smoke (root; design note section 8, plan M16 gate "Device smoke").
#
#   MinIO (tools/minio.sh) -> create a volume, attach it, put a bounded fio load on it, add the bucket
#   (`backend_add`) under that load, mkfs.ext4, write 1 GiB with fio verify, umount, `detach` with
#   release, `volume_import` of the bucket into a second directory, attach it, verify the same 1 GiB
#   again, umount, second detach (release), SIGTERM of the daemon, leftovers check, bucket emptied,
#   MinIO stopped. No Date or lease is faked: the daemon and MinIO share the host clock.
#
# Binaries are built beforehand as the normal user (never compile as root):
#   tools/remote.sh -m wire cargo build --release -p lunixd -p lunix-ublk
#   tools/remote.sh -m wire root env LUNIX_ROOT_TESTS=1 LUNIX_SPIKE_DIR=<abs scratch> LUNIX_M=<minio id> \
#       LUNIXD=<abs target>/release/lunixd TESTD=<abs target>/release/lunix-ublk-testd \
#       bash crates/lunixd/tests/root/m16-smoke.sh
#
# The MinIO credentials come from `tools/minio.sh` (its 0600 env file, LUNIX_S3_TEST_*); they are mapped to
# the daemon's `backend.smoke.*` keys (endpoint, region, path_style, allow_http, env_prefix = SMOKE) and to
# SMOKE_ACCESS_KEY_ID / SMOKE_SECRET_ACCESS_KEY in the daemon's environment only; they are never printed.
# Without MinIO (no docker, no env file, a variable missing) the script exits 2 (not a skip).
#
# Safety (plan W1-W9, as m12a-smoke.sh): lunixd never sends a stop command (detach is TRY_STOP_DEV, exit is
# QUIESCE); a delete is only `lunix-ublk-testd del --force` of a device recorded by this run whose daemon is
# gone (W1a); every failure path stops fio, makes sure a daemon serves the device before the unmount,
# unmounts, detaches, and only then lets the daemon exit; a stopping daemon is never killed. No
# LUNIX_CRASH_AT is used. A wedged step is reported and the run stops (W9). The MinIO container is the one
# this script started (its name derives from LUNIX_M); only that one is stopped. Disk: the volume (4 GiB
# logical, about 1.5 GiB written), the bucket copy and the imported volume stay below SMOKE_GIB (8);
# df-guard asks for it before the first write.
here="$(cd "$(dirname "$0")" && pwd)"
ublk_root="$here/../../../lunix-ublk/tests/root"
. "$ublk_root/lib.sh"
require_root; need_root_tests
: "${LUNIXD:?LUNIXD is not set}" "${TESTD:?TESTD is not set}" "${LUNIX_M:?LUNIX_M (the MinIO id) is not set}"
: "${OUT:=$LUNIX_SPIKE_DIR/m16-smoke-out}" "${DAEMON_CPUS:=2-5}" "${FIO_CPUS:=6-7}"
ST="$LUNIX_SPIKE_DIR/m16-smoke-state"; VOLS="$LUNIX_SPIKE_DIR/m16-smoke-vols"; VOLS2="$LUNIX_SPIKE_DIR/m16-smoke-vols2"
MNT="$LUNIX_SPIKE_DIR/m16-smoke-mnt"; MINIO_DIR="$LUNIX_SPIKE_DIR/m16-smoke-minio"
for p in "$OUT" "$ST" "$VOLS" "$VOLS2" "$MNT" "$MINIO_DIR"; do need_safe "$p"; done
MINIO_SH="$here/../../../../tools/minio.sh"
rm -rf "$OUT"; mkdir -p "$OUT"
bash "$here/../../../../spikes/common/ublk-leftovers.sh" > "$OUT/leftovers-start.txt" || { cat "$OUT/leftovers-start.txt"; echo "not clean at start"; exit 2; }
: > "$CREATED_DEVICES"
script_cap "${SCRIPT_CAP:-2400}"
lsmod | grep -q '^ublk_drv ' || { modprobe ublk_drv && add_cleanup 'rmmod ublk_drv'; }
rm -rf "$ST" "$LUNIX_SPIKE_DIR/m16-smoke-state2" "$VOLS" "$VOLS2"; mkdir -p "$ST" "$VOLS" "$VOLS2" "$MNT"
SOCK="$ST/ctl.sock"

R="$OUT/results.md"; : > "$R"; say() { echo "$*" | tee -a "$R"; }
FAIL=0
pass() { say "- PASS $*"; }
fail() { say "- FAIL $*"; FAIL=1; }
expect() { if [ "$2" = 0 ]; then pass "$1"; else fail "$1"; fi; }
DPID=""; FIO_PID=""; _dn=0; MINIO_UP=0
wedged() { echo "WEDGED/STOP: $*" | tee -a "$OUT/WEDGED"; exit 9; }

# ---- MinIO (own container only) ----------------------------------------------------------------
minio_stop() {
  [ "$MINIO_UP" = 1 ] || return 0
  LUNIX_M="$LUNIX_M" LUNIX_SPIKE_DIR="$MINIO_DIR" timeout -k 5 60 bash "$MINIO_SH" stop >> "$OUT/minio.log" 2>&1
  MINIO_UP=0
}
minio_up() {
  mkdir -p "$MINIO_DIR"
  LUNIX_M="$LUNIX_M" LUNIX_SPIKE_DIR="$MINIO_DIR" timeout -k 5 180 bash "$MINIO_SH" start > "$OUT/minio.log" 2>&1
  local rc=$?
  [ "$rc" = 0 ] || { echo "MinIO did not start (rc $rc); this script needs it (exit 2, not a skip)" >&2; tail -5 "$OUT/minio.log" >&2; return 2; }
  MINIO_UP=1
  local envf; envf=$(LUNIX_M="$LUNIX_M" LUNIX_SPIKE_DIR="$MINIO_DIR" bash "$MINIO_SH" env) || return 2
  set -a; . "$envf"; set +a
  local v
  for v in ENDPOINT BUCKET REGION PATH_STYLE ALLOW_HTTP ACCESS_KEY_ID SECRET_ACCESS_KEY; do
    [ -n "$(eval echo "\${LUNIX_S3_TEST_$v:-}")" ] || { echo "LUNIX_S3_TEST_$v missing from the MinIO env file" >&2; return 2; }
  done
  # The credentials reach the daemon only through its own environment (backend.smoke.env_prefix).
  export SMOKE_ACCESS_KEY_ID="$LUNIX_S3_TEST_ACCESS_KEY_ID" SMOKE_SECRET_ACCESS_KEY="$LUNIX_S3_TEST_SECRET_ACCESS_KEY"
  unset LUNIX_S3_TEST_ACCESS_KEY_ID LUNIX_S3_TEST_SECRET_ACCESS_KEY
  return 0
}
bool() { case "$1" in 1|true) echo true;; *) echo false;; esac; }

write_config() {
  cat > "$ST/lunixd.toml" <<CFG
state_dir = "$ST/state"
socket = "$SOCK"
dev_dir = "$ST/dev"
device = "ublk"
harden = true
cpus = "$DAEMON_CPUS"
journal_max = 536870912
commit_interval_ms = 5000
log_level = "info"
backend.smoke.endpoint = "$LUNIX_S3_TEST_ENDPOINT"
backend.smoke.region = "$LUNIX_S3_TEST_REGION"
backend.smoke.path_style = $(bool "$LUNIX_S3_TEST_PATH_STYLE")
backend.smoke.allow_http = $(bool "$LUNIX_S3_TEST_ALLOW_HTTP")
backend.smoke.env_prefix = "SMOKE"
CFG
}

start_lunixd() {
  _dn=$((_dn + 1)); DLOG="$OUT/lunixd.$_dn.log"
  env -u LUNIX_CRASH_AT taskset -c "$DAEMON_CPUS" "$LUNIXD" --config "$ST/lunixd.toml" > "$DLOG" 2>&1 &
  DPID=$!
  local i
  for i in $(seq 1 1200); do
    "$LUNIXD" ctl --socket "$SOCK" '{"method":"ping"}' >/dev/null 2>&1 && break
    kill -0 "$DPID" 2>/dev/null || { echo "lunixd died at start:"; tail -20 "$DLOG"; register_all; return 9; }
    sleep 0.05
  done
  register_all
  "$LUNIXD" ctl --socket "$SOCK" '{"method":"ping"}' >/dev/null 2>&1 || wedged "lunixd $DPID not ready after 60 s"
}
# A long call (add, import, attach, detach) has its own bounds inside the daemon; the cap here is only a wedge guard.
ctl() { timeout -k 5 900 "$LUNIXD" ctl --socket "$SOCK" "$1"; }
register_id() { grep -qxF "/dev/ublkb$1" "$CREATED_DEVICES" || { register_device "/dev/ublkb$1"; register_device "/dev/ublkc$1"; }; }
register_all() {
  local id
  for id in $(cat "$OUT"/lunixd.*.log "$OUT"/ctl.*.json 2>/dev/null | grep -o -E '(dev_id[=":]+ *)[0-9]+' | grep -o -E '[0-9]+$' | sort -u); do register_id "$id"; done
}
_cn=0
ctlj() { # request -> prints the reply; keeps a copy; returns the call's exit code
  _cn=$((_cn + 1)); local f="$OUT/ctl.$_cn.json"
  ctl "$1" > "$f"; local rc=$?
  register_all; cat "$f"; return $rc
}
attached_dev() { ctl "{\"method\":\"volume_status\",\"params\":{\"name\":\"$1\"}}" | jq -r '.ok.device // empty' | xargs -r readlink -f; }

stop_fio() {
  [ -n "$FIO_PID" ] || return 0
  kill -TERM "$FIO_PID" 2>/dev/null
  local i; for i in $(seq 1 600); do kill -0 "$FIO_PID" 2>/dev/null || break; sleep 0.1; done
  kill -0 "$FIO_PID" 2>/dev/null && echo "teardown: fio $FIO_PID did not stop within 60 s (not killed)" >&2
  FIO_PID=""
}
stop_lunixd() { # SIGTERM = QuiesceAll then exit; a stopping daemon is never killed (W4)
  [ -n "$DPID" ] && kill -0 "$DPID" 2>/dev/null || { DPID=""; return 0; }
  kill -TERM "$DPID"
  local i; for i in $(seq 1 600); do kill -0 "$DPID" 2>/dev/null || break; sleep 0.1; done
  if kill -0 "$DPID" 2>/dev/null; then echo "lunixd $DPID did not exit within 60 s of SIGTERM; not killing it" >&2; return 1; fi
  wait "$DPID" 2>/dev/null; DPID=""
}
detach_all() {
  local n
  for n in $(ctl '{"method":"volume_list"}' | jq -r '.ok.volumes[] | select(.device != null) | .name'); do
    ctl "{\"method\":\"detach\",\"params\":{\"name\":\"$n\"}}" >> "$OUT/teardown.log" 2>&1
  done
}
teardown() {
  trap - EXIT INT TERM
  stop_fio
  if [ -e "$OUT/WEDGED" ]; then echo "teardown: run marked WEDGED; nothing else touched" >&2; cap_stop; return 1; fi
  local d left=""
  for d in $(grep -o '/dev/ublkb[0-9]*' "$CREATED_DEVICES" 2>/dev/null | sort -u); do [ -b "$d" ] && left="$left $d"; done
  if [ -n "$left" ] && { [ -z "$DPID" ] || ! kill -0 "$DPID" 2>/dev/null; } && [ "$MINIO_UP" = 1 ]; then
    echo "teardown: devices$left have no daemon; starting lunixd to recover them"
    start_lunixd || echo "teardown: lunixd did not start" >&2
  fi
  if mountpoint -q "$MNT" 2>/dev/null; then
    timeout -k 5 90 umount "$MNT" || { echo "teardown: umount timed out; stopping here" >&2; cap_stop; return 1; }
  fi
  if [ -n "$DPID" ] && kill -0 "$DPID" 2>/dev/null; then detach_all; stop_lunixd || { cap_stop; return 1; }; fi
  for d in $(grep -o '/dev/ublkb[0-9]*' "$CREATED_DEVICES" 2>/dev/null | sort -u); do
    if [ -b "$d" ]; then
      echo "teardown: deleting $d (its daemon is gone)"
      timeout -k 5 75 "$TESTD" del --id "${d#/dev/ublkb}" --force || echo "teardown: delete of $d failed" >&2
    fi
  done
  minio_stop
  rm -rf "$VOLS" "$VOLS2" "$MINIO_DIR"
  cap_stop
  return 0
}
trap 'teardown >> "$OUT/teardown.log" 2>&1; cleanup' EXIT INT TERM

FIO_COMMON=(--filename="$MNT/f" --size=1G --bs=128k --ioengine=libaio --iodepth=16 --direct=1 --verify=crc32c --verify_fatal=1)

say "# M16 device smoke ($(date -u +%FT%TZ), kernel $(uname -r | cut -d- -f1), $(nproc) cpus)"
df_guard "$LUNIX_SPIKE_DIR" "${SMOKE_GIB:-8}" || exit 2
minio_up || exit 2
write_config
URL="s3://$LUNIX_S3_TEST_BUCKET/m16-smoke"   # the backend; an import names s3://bucket/prefix/<uuid>
START=$(date +%s)
start_lunixd || exit 1

say ""; say "## create, attach, add the bucket under fio load"
ctlj "{\"method\":\"volume_create\",\"params\":{\"name\":\"smoke\",\"dir\":\"$VOLS\",\"size_bytes\":$((4 << 30)),\"chunk_size\":65536}}" | tee "$OUT/create.json" | grep -q '"volume_created"'
expect "volume_create (integrity default, 4 GiB, 64 KiB chunks)" $?
UUID=$(jq -r '.ok.uuid // empty' "$OUT/create.json"); [ -n "$UUID" ]; expect "the volume has a uuid" $?
[ -n "$UUID" ] || exit 1
KEYFILE=$(jq -r '.ok.key_file // empty' "$OUT/create.json"); [ -f "$KEYFILE" ]; expect "the generated integrity key file exists" $?
[ -f "$KEYFILE" ] || exit 1
CRED="{\"key_file\":\"$KEYFILE\",\"mode\":\"integrity\"}"   # the key stays on the host: it is not in the bucket
ctlj '{"method":"attach","params":{"name":"smoke","queues":4}}' | grep -q '"attached"'
expect "attach (local volume)" $?
DEV=$(attached_dev smoke); [ -b "$DEV" ]; expect "device $DEV exists" $?
[ -n "$DEV" ] || exit 1
# The load: random writes with verify on the raw device in the last GiB (the fs of the next step is made
# after it), rate-limited and time-bounded; the add runs while it does.
taskset -c "$FIO_CPUS" fio --name=load --filename="$DEV" --direct=1 --ioengine=libaio --rw=randwrite --bs=64k --iodepth=8 \
  --offset=3G --size=1G --io_size=256M --rate=16m --verify=crc32c --verify_fatal=1 --do_verify=1 --verify_backlog=256 \
  --output="$OUT/fio-load.txt" >/dev/null 2>&1 &
FIO_PID=$!
sleep 3
kill -0 "$FIO_PID" 2>/dev/null; expect "fio load running before the add" $?
t0=$(date +%s%N)
ctlj "{\"method\":\"backend_add\",\"params\":{\"name\":\"smoke\",\"url\":\"$URL\",\"id\":\"smoke\"}}" | tee "$OUT/add.json" | grep -q '"backend_added"'
expect "backend_add under load ($(( ($(date +%s%N) - t0) / 1000000 )) ms)" $?
jq -r '.ok | "    tier=\(.tier) epoch=\(.epoch) evicting=\(.evicting)"' "$OUT/add.json" 2>/dev/null | tee -a "$R"
kill -0 "$FIO_PID" 2>/dev/null && say "- (fio load still running after the add)" || say "- (note: the fio load had already ended when the add returned)"
wait_fio() { local i; for i in $(seq 1 1800); do kill -0 "$FIO_PID" 2>/dev/null || break; sleep 0.1; done
  kill -0 "$FIO_PID" 2>/dev/null && wedged "fio load did not finish within 180 s"; wait "$FIO_PID"; local rc=$?; FIO_PID=""; return $rc; }
wait_fio; expect "fio load finished, verify clean across the add (rc $?)" $?
grep -E 'WRITE:|READ:' "$OUT/fio-load.txt" | sed 's/^/    /' | tee -a "$R"
ctl '{"method":"backend_list","params":{"name":"smoke"}}' | grep -q '"smoke"'; expect "backend_list names the backend" $?
ctl '{"method":"volume_status","params":{"name":"smoke"}}' > "$OUT/status-after-add.json"
jq -e '.ok.backend != null' "$OUT/status-after-add.json" >/dev/null; expect "volume_status carries the backend block" $?

say ""; say "## mkfs, write 1 GiB with fio verify"
df_guard "$LUNIX_SPIKE_DIR" "${MKFS_GIB:-6}" || exit 2
mkfs.ext4 -q -F "$DEV"; expect "mkfs.ext4" $?
mount -o nosuid,nodev "$DEV" "$MNT"; expect "mount" $?
taskset -c "$FIO_CPUS" fio --name=w --rw=write --do_verify=1 "${FIO_COMMON[@]}" --output="$OUT/fio-write.txt" >/dev/null 2>&1
expect "fio write + verify of 1 GiB (rc $?)" $?
grep -E 'WRITE:|READ:' "$OUT/fio-write.txt" | sed 's/^/    /' | tee -a "$R"
sync
timeout -k 5 90 umount "$MNT" || wedged "umount timed out"
fsck.ext4 -fn "$DEV" > "$OUT/fsck1.txt" 2>&1; expect "fsck.ext4 -fn clean" $?

say ""; say "## detach after the live add, re-attach (the remote half starts), detach with release"
# A detach of a volume that got a live add cuts the journal locally and leaves the lease to expire: the
# remote half starts at the next attach (daemon.rs live_add_outcome); this host still holds the lease, so the
# attach is a --reclaim. The attach publishes the backlog.
ctlj '{"method":"detach","params":{"name":"smoke","release":true}}' | tee "$OUT/detach0.json" | jq -e '.ok.outcome.left_to_expire' >/dev/null
rc=$?; expect "detach after the live add answers left_to_expire: $(jq -c '.ok.outcome' "$OUT/detach0.json" 2>/dev/null | cut -c1-160)" $rc
for i in $(seq 1 100); do [ -e "$DEV" ] || break; sleep 0.1; done
[ ! -e "$DEV" ]; expect "the device is gone" $?
t0=$(date +%s%N)
ctlj '{"method":"attach","params":{"name":"smoke","queues":4,"reclaim":true}}' | tee "$OUT/attach1.json" | grep -q '"attached"'
rc=$?; expect "re-attach --reclaim with the backend ($(( ($(date +%s%N) - t0) / 1000000 )) ms): $(jq -c '.ok | {lease_epoch, case, set_aside_bytes, rounds}' "$OUT/attach1.json" 2>/dev/null)" $rc
DEV=$(attached_dev smoke); [ -b "$DEV" ]; expect "device $DEV exists" $?
[ -n "$DEV" ] || exit 1
mount -o nosuid,nodev "$DEV" "$MNT"; expect "mount after the re-attach" $?
taskset -c "$FIO_CPUS" fio --name=w --rw=write --verify_only=1 "${FIO_COMMON[@]}" --output="$OUT/fio-verify0.txt" >/dev/null 2>&1
expect "fio verify-only after the re-attach (rc $?)" $?
timeout -k 5 90 umount "$MNT" || wedged "umount timed out"
t0=$(date +%s%N)
ctlj '{"method":"detach","params":{"name":"smoke","release":true}}' | tee "$OUT/detach1.json" | jq -e '.ok.outcome.released' >/dev/null
rc=$?; expect "detach --release: lease released ($(( ($(date +%s%N) - t0) / 1000000 )) ms): $(jq -c '.ok.outcome' "$OUT/detach1.json" 2>/dev/null | cut -c1-160)" $rc
for i in $(seq 1 100); do [ -e "$DEV" ] || break; sleep 0.1; done
[ ! -e "$DEV" ]; expect "the device is gone" $?
stop_lunixd; expect "first daemon exits on SIGTERM" $?

say ""; say "## second daemon (own state directory): import into a second directory, attach, verify"
# One daemon refuses a uuid it already registers, so the import is made by a second daemon, as a second host would.
ST="$LUNIX_SPIKE_DIR/m16-smoke-state2"; need_safe "$ST"; rm -rf "$ST"; mkdir -p "$ST"; SOCK="$ST/ctl.sock"
write_config; start_lunixd || exit 1
t0=$(date +%s%N)
ctlj "{\"method\":\"volume_import\",\"params\":{\"name\":\"smoke2\",\"url\":\"$URL/$UUID\",\"dir\":\"$VOLS2\",\"backend\":\"smoke\",\"credential\":$CRED}}" | tee "$OUT/import.json" | grep -q '"volume_imported"'
rc=$?; expect "volume_import into the second directory ($(( ($(date +%s%N) - t0) / 1000000 )) ms): $(jq -c '.ok' "$OUT/import.json" 2>/dev/null | cut -c1-160)" $rc
t0=$(date +%s%N)
ctlj "{\"method\":\"attach\",\"params\":{\"name\":\"smoke2\",\"queues\":4,\"credential\":$CRED}}" | tee "$OUT/attach2.json" | grep -q '"attached"'
expect "attach of the imported volume ($(( ($(date +%s%N) - t0) / 1000000 )) ms)" $?
DEV2=$(attached_dev smoke2); [ -b "$DEV2" ]; expect "device $DEV2 exists" $?
[ -n "$DEV2" ] || exit 1
mount -o nosuid,nodev "$DEV2" "$MNT"; expect "mount of the imported volume" $?
taskset -c "$FIO_CPUS" fio --name=w --rw=write --verify_only=1 "${FIO_COMMON[@]}" --output="$OUT/fio-verify.txt" >/dev/null 2>&1
expect "fio verify-only of the 1 GiB on the imported volume (rc $?)" $?
grep -E 'WRITE:|READ:' "$OUT/fio-verify.txt" | sed 's/^/    /' | tee -a "$R"
timeout -k 5 90 umount "$MNT" || wedged "umount timed out"
fsck.ext4 -fn "$DEV2" > "$OUT/fsck2.txt" 2>&1; expect "fsck.ext4 -fn clean on the imported volume" $?

say ""; say "## second detach, daemon exit, leftovers, bucket emptied, MinIO stopped"
ctlj '{"method":"detach","params":{"name":"smoke2","release":true}}' | tee "$OUT/detach2.json" | jq -e '.ok.outcome.released' >/dev/null
rc=$?; expect "second detach --release: lease released: $(jq -c '.ok.outcome' "$OUT/detach2.json" 2>/dev/null | cut -c1-120)" $rc
for i in $(seq 1 100); do [ -e "$DEV2" ] || break; sleep 0.1; done
[ ! -e "$DEV2" ]; expect "the second device is gone" $?
stop_lunixd; expect "second daemon exits on SIGTERM (quiesce of no device)" $?
grep -qF -f <(printf '%s\n' "$SMOKE_ACCESS_KEY_ID" "$SMOKE_SECRET_ACCESS_KEY") "$OUT"/lunixd.*.log "$OUT"/*.json; [ $? = 1 ]; expect "neither credential value in the daemon log or any reply" $?
bash "$here/../../../../spikes/common/ublk-leftovers.sh" > "$OUT/leftovers-end.txt" 2>&1
expect "ublk leftovers check ($(tail -1 "$OUT/leftovers-end.txt"))" $?
# The bucket is a top-level directory of the MinIO data directory (single drive): count what the run left in
# it, then empty it. A name this script did not create is never touched: only the prefix of this run.
BDIR="$MINIO_DIR/minio-data/$LUNIX_S3_TEST_BUCKET"
n=$(find "$BDIR/m16-smoke" -type f 2>/dev/null | wc -l)
say "- bucket objects of this run before the cleanup: $n; size $(du -sh "$BDIR/m16-smoke" 2>/dev/null | cut -f1)"
minio_stop; expect "MinIO stopped" $?
need_safe "$BDIR"; rm -rf "${BDIR:?}/m16-smoke"
[ -z "$(find "$BDIR" -mindepth 1 2>/dev/null | head -1)" ]; expect "bucket emptied" $?
rm -rf "$MINIO_DIR"; [ ! -e "$MINIO_DIR" ]; expect "MinIO data removed" $?
say "- runtime: $(( $(date +%s) - START )) s"
rm -rf "$VOLS" "$VOLS2"
say "overall FAIL=$FAIL"; echo "$FAIL" > "$OUT/result.txt"
exit "$FAIL"
