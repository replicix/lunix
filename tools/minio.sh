#!/usr/bin/env bash
# A throwaway MinIO for Lunix's S3 integration tests (plan 02, M3). Runs on the test host only.
#
#   tools/minio.sh start    start one container, generate credentials, create the two buckets
#   tools/minio.sh env      print the path of the 0600 env file (never its contents)
#   tools/minio.sh stop     remove the container and the env file (the data stays)
#   tools/minio.sh clean    stop, then remove the data directory
#
# One container per milestone: its name and port derive from $LUNIX_M (default "s3"), it listens
# on 127.0.0.1 only, and its data lives under $LUNIX_SPIKE_DIR (default ~/lunix-minio-$LUNIX_M).
# The env file holds LUNIX_S3_TEST_{ENDPOINT,BUCKET,VBUCKET,REGION,PATH_STYLE,ALLOW_HTTP,
# ACCESS_KEY_ID,SECRET_ACCESS_KEY}; source it with `set -a; . "$(tools/minio.sh env)"; set +a`.
# Credentials come from /dev/urandom, are never printed and never leave that file.
# Refuses to start when the container exists. Exit 77 when docker is missing (tests SKIP).
set -euo pipefail

m="${LUNIX_M:-s3}"
[[ "$m" =~ ^[a-z][a-z0-9]*$ ]] || { echo "minio.sh: bad milestone id '$m'" >&2; exit 2; }
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
name="lunix-minio-$m"
port=$((19200 + $(printf '%s' "$m" | cksum | cut -d' ' -f1) % 700))
dir="${LUNIX_SPIKE_DIR:-$HOME/lunix-minio-$m}"
data="$dir/minio-data"
envf="$dir/minio.env"
# Pinned to the release the reports quote (RELEASE.2026-11-23T00-10-37Z); override with MINIO_IMAGE.
image="${MINIO_IMAGE:-cgr.dev/chainguard/minio@sha256:3afa53f93cbc0f3301d3d0fb455a66462b0195f0010d587c2f589dcec0a6627e}"
bucket=lunix-s3-test
vbucket=lunix-s3-test-ver

need_docker() { command -v docker >/dev/null 2>&1 || { echo "minio.sh: docker is not installed" >&2; exit 77; }; }

cmd="${1:-}"
case "$cmd" in
  start)
    need_docker
    if docker ps -a --format '{{.Names}}' | grep -qx "$name"; then
      echo "minio.sh: container $name already exists; refusing" >&2
      exit 1
    fi
    mkdir -p "$data/$bucket" "$data/$vbucket"   # a top-level directory is a bucket (single drive)
    umask 077
    ak="$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')"
    sk="$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')"
    cenv="$(mktemp "$dir/.minio-container.XXXXXX")"
    # Until start succeeds, any failure removes the credential files and the container.
    started=0
    cleanup_failed_start() { [ "$started" = 1 ] || { rm -f "$cenv" "$envf"; docker rm -f "$name" >/dev/null 2>&1 || true; }; }
    trap cleanup_failed_start EXIT
    printf 'MINIO_ROOT_USER=%s\nMINIO_ROOT_PASSWORD=%s\n' "$ak" "$sk" > "$cenv"
    {
      printf 'LUNIX_S3_TEST_ENDPOINT=http://127.0.0.1:%s\n' "$port"
      printf 'LUNIX_S3_TEST_BUCKET=%s\nLUNIX_S3_TEST_VBUCKET=%s\n' "$bucket" "$vbucket"
      printf 'LUNIX_S3_TEST_REGION=us-east-1\nLUNIX_S3_TEST_PATH_STYLE=1\nLUNIX_S3_TEST_ALLOW_HTTP=1\n'
      printf 'LUNIX_S3_TEST_ACCESS_KEY_ID=%s\nLUNIX_S3_TEST_SECRET_ACCESS_KEY=%s\n' "$ak" "$sk"
    } > "$envf"
    chmod 600 "$envf"
    docker run -d --name "$name" --user "$(id -u):$(id -g)" --cpus 4 --memory 2g \
      -p "127.0.0.1:$port:9000" --env-file "$cenv" -v "$data:/data" "$image" server /data --address :9000 >/dev/null
    rm -f "$cenv"
    i=0
    until [ "$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port/minio/health/live" || true)" = 200 ]; do
      i=$((i + 1))
      if [ "$i" -gt 60 ]; then echo "minio.sh: MinIO did not become healthy" >&2; docker rm -f "$name" >/dev/null 2>&1 || true; rm -f "$envf"; exit 1; fi
      sleep 1
    done
    ENDPOINT="http://127.0.0.1:$port" BUCKET="$vbucket" AK="$ak" SK="$sk" \
      python3 -I "$here/../spikes/s3probe/tools/enable_versioning.py" >/dev/null
    started=1
    echo "minio.sh: $name is up on 127.0.0.1:$port; env file $envf"
    ;;
  env)
    [ -f "$envf" ] || { echo "minio.sh: no env file (is $name started?)" >&2; exit 1; }
    printf '%s\n' "$envf"
    ;;
  stop)
    command -v docker >/dev/null 2>&1 && docker rm -f "$name" >/dev/null 2>&1 || true
    rm -f "$envf"
    ;;
  clean)
    "$0" stop
    rm -rf "$data"
    ;;
  *)
    echo "usage: tools/minio.sh start|env|stop|clean" >&2
    exit 2
    ;;
esac
