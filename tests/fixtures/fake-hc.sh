#!/bin/sh
# Fake `hc` for stage runner tests. Records argv, cwd and environment, writes nothing else.
# FAKE_HC_LOG: path prefix for the records (<prefix>.argv, .cwd, .env). Required.
# FAKE_HC_EXEC=1: after recording, drop hc's own options up to `--` and exec the rest.
: "${FAKE_HC_LOG:?FAKE_HC_LOG must be set}"
printf '%s\n' "$@" > "$FAKE_HC_LOG.argv"
pwd > "$FAKE_HC_LOG.cwd"
env > "$FAKE_HC_LOG.env"
if [ "${FAKE_HC_EXEC:-0}" = 1 ]; then
  while [ $# -gt 0 ] && [ "$1" != "--" ]; do shift; done
  shift
  exec "$@"
fi
exit "${FAKE_HC_EXIT:-0}"
