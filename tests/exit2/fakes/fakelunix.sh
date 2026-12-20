#!/bin/bash
# Stand-in for the lunix CLI in the trap and recovery self-tests: one volume "v" with a device while $FAKE_DEV exists. A detach
# removes it; an `attach` needs --reclaim (a restarted daemon that did not recover the volume answers a plain attach with
# an error) and creates it, and removes $FAKE_STUCK (the blocked I/O of the self-test), unless FAKE_ATTACH_FAIL is set.
# FAKE_BACKEND (a path): the volume has a backend while the file exists; `backend add` creates it and an attach needs it.
# Every call is logged to $FAKE_LOG.
shift 2   # --socket PATH
echo "$*" >> "$FAKE_LOG"
case "$1 $2" in
  "volume list") if [ -e "$FAKE_DEV" ]; then echo '[{"name":"v","device":"/dev/fake0"}]'; else echo '[{"name":"v","device":null}]'; fi ;;
  "status v") if [ -e "$FAKE_DEV" ]; then echo '{"device":"/dev/fake0"}'; else echo '{"device":null}'; fi ;;
  "detach v") [ "${3:-}" = --no-wait ] && rm -f "$FAKE_DEV" ;;
  "backend ls") if [ -z "${FAKE_BACKEND:-}" ] || [ -e "$FAKE_BACKEND" ]; then echo "main s3://fake/p"; fi ;;
  "backend add") [ -z "${FAKE_BACKEND:-}" ] || : > "$FAKE_BACKEND" ;;
  "attach v")
    [ -z "${FAKE_ATTACH_FAIL:-}" ] || exit 1
    if [ -n "${FAKE_BACKEND:-}" ] && [ ! -e "$FAKE_BACKEND" ]; then echo "lunix: invalid: --steal and --reclaim need a volume with a backend" >&2; exit 1; fi
    case " $* " in *" --reclaim "*) : > "$FAKE_DEV"; rm -f "${FAKE_STUCK:-/nonexistent}" ;; *) exit 1 ;; esac ;;
esac
exit 0
