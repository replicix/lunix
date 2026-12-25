#!/bin/bash
# Stand-in for the lunix CLI in the trap and recovery self-tests: one volume "v" with a device while $FAKE_DEV exists. A detach
# removes it; an `attach` needs --reclaim (a restarted daemon that did not recover the volume answers a plain attach with
# an error) and creates it, and removes $FAKE_STUCK (the blocked I/O of the self-test), unless FAKE_ATTACH_FAIL is set.
# FAKE_BACKEND (a path): the volume has a backend while the file exists; `backend add` creates it and an attach needs it.
# The import-check self-test adds: FAKE_VOL (the volume exists while the file does), FAKE_NEEDS_KEY (an attach needs
# --key-file), FAKE_PLAIN_ATTACH (an attach without --reclaim works), FAKE_CRASH_AT (crash.sh).
# Every call is logged to $FAKE_LOG.
. "$(dirname "$0")/crash.sh"
shift 2   # --socket PATH
echo "$*" >> "$FAKE_LOG"
case "$1 $2" in
  "volume list")
    if [ -n "${FAKE_VOL:-}" ] && [ ! -e "$FAKE_VOL" ]; then echo '[]'
    elif [ -e "$FAKE_DEV" ]; then echo '[{"name":"v","device":"/dev/fake0"}]'; else echo '[{"name":"v","device":null}]'; fi ;;
  "status v")
    d=null; [ ! -e "$FAKE_DEV" ] || d='"/dev/fake0"'
    echo "{\"device\":$d,\"backend\":{\"warm\":{\"phase\":\"done\"},\"remote_gc\":{\"armed\":true}}}" ;;
  "detach v")
    if [ "${3:-}" = --release ]; then crash_at during-detach && exit 1; [ -e "$FAKE_DEV" ] || exit 1; fi
    rm -f "$FAKE_DEV" ;;
  "backend ls") if [ -z "${FAKE_BACKEND:-}" ] || [ -e "$FAKE_BACKEND" ]; then echo "main s3://fake/p"; fi ;;
  "backend add") [ -z "${FAKE_BACKEND:-}" ] || : > "$FAKE_BACKEND" ;;
  "attach v")
    [ -z "${FAKE_ATTACH_FAIL:-}" ] || exit 1
    if [ -n "${FAKE_BACKEND:-}" ] && [ ! -e "$FAKE_BACKEND" ]; then echo "lunix: invalid: --steal and --reclaim need a volume with a backend" >&2; exit 1; fi
    if [ -n "${FAKE_NEEDS_KEY:-}" ]; then case " $* " in *" --key-file "*) ;; *) echo "lunix: invalid: the volume needs a credential" >&2; exit 1 ;; esac; fi
    crash_at attach-during && exit 1
    case " $* " in *" --reclaim "*) ;; *) [ -n "${FAKE_PLAIN_ATTACH:-}" ] || exit 1 ;; esac
    : > "$FAKE_DEV"; rm -f "${FAKE_STUCK:-/nonexistent}"
    crash_at attach-after ;;
esac
exit 0
