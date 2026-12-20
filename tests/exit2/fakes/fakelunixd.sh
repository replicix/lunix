#!/bin/bash
# Stand-in for lunixd in the trap self-test (selftest.sh): `ctl` answers, anything else serves until TERM.
[ "${1:-}" = ctl ] && exit 0
trap 'exit 0' TERM
while :; do sleep 0.2; done
