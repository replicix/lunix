#!/usr/bin/env bash
# A fake tools/minio.sh for tests/exit2/selftest.sh: no docker, one env file whose endpoint is FAKE_MINIO_PORT on the
# loopback (a Python HTTP server the self-test started). FAKE_MINIO_MODE=nodocker answers like a host without docker.
set -euo pipefail
dir="${LUNIX_SPIKE_DIR:?}"
case "${1:-}" in
  start)
    [ "${FAKE_MINIO_MODE:-}" = nodocker ] && { echo "minio.sh: docker is not installed" >&2; exit 77; }
    mkdir -p "$dir"; umask 077
    {
      printf 'LUNIX_S3_TEST_ENDPOINT=http://127.0.0.1:%s\n' "${FAKE_MINIO_PORT:?}"
      printf 'LUNIX_S3_TEST_BUCKET=fake-bucket\nLUNIX_S3_TEST_VBUCKET=fake-vbucket\n'
      printf 'LUNIX_S3_TEST_REGION=us-east-1\nLUNIX_S3_TEST_PATH_STYLE=1\nLUNIX_S3_TEST_ALLOW_HTTP=1\n'
      printf 'LUNIX_S3_TEST_ACCESS_KEY_ID=FAKEACCESSKEYSENTINEL\nLUNIX_S3_TEST_SECRET_ACCESS_KEY=FAKESECRETSENTINEL\n'
    } > "$dir/minio.env"
    echo "fake minio started" ;;
  env) printf '%s\n' "$dir/minio.env" ;;
  stop) rm -f "$dir/minio.env" ;;
  clean) rm -f "$dir/minio.env"; rm -rf "$dir/minio-data" ;;
  *) exit 2 ;;
esac
