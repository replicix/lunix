#!/bin/bash
# crash_at NAME (the import-check self-test, sourced by the fakes): when FAKE_CRASH_AT is NAME and nothing has fired yet, the
# fake daemon (FAKE_PIDFILE) is killed -9 and the device is gone, as after a real restart of a volume that needs a credential.
crash_at() {
  [ "${FAKE_CRASH_AT:-}" = "$1" ] && [ ! -e "$FAKE_FIRED" ] || return 1
  : > "$FAKE_FIRED"
  kill -KILL "$(cat "$FAKE_PIDFILE")"
  rm -f "$FAKE_DEV"
  return 0
}
