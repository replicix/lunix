#!/bin/bash
# Stand-in for lunixd in the self-tests (selftest.sh): `ctl` answers (with FAKE_PIDFILE only while that daemon lives; a
# volume_import creates $FAKE_VOL), anything else serves until TERM.
if [ "${1:-}" = ctl ]; then
  [ -z "${FAKE_PIDFILE:-}" ] || kill -0 "$(cat "$FAKE_PIDFILE")" 2>/dev/null || exit 1
  case "${4:-}" in
    *volume_import*)
      . "$(dirname "$0")/crash.sh"
      crash_at import && exit 1
      : > "$FAKE_VOL"; echo '{"volume_imported":{}}' ;;
  esac
  exit 0
fi
trap 'exit 0' TERM
while :; do sleep 0.2; done
