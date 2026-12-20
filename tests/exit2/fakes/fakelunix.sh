#!/bin/bash
# Stand-in for the lunix CLI in the trap self-test: one volume "v" with a device while $FAKE_DEV exists; a detach removes it.
# Every call is logged to $FAKE_LOG.
shift 2   # --socket PATH
echo "$*" >> "$FAKE_LOG"
case "$1 $2" in
  "volume list") if [ -e "$FAKE_DEV" ]; then echo '[{"name":"v","device":"/dev/fake0"}]'; else echo '[]'; fi ;;
  "detach v") [ "${3:-}" = --no-wait ] && rm -f "$FAKE_DEV" ;;
esac
exit 0
