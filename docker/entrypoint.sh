#!/bin/sh
#
# Watch the CenterClick appliance CHRONYMON_APPLIANCE (NAME=URL) with
# chronymond and serve its dashboard with chronymon-web, in one
# container: when either stops, so does the container, for its restart
# policy to start both again.

set -eu

# The user both programs run as, and the database's folder, which a
# named volume or a folder of the host's may have made root's.
readonly RUN_AS=10001
readonly DATA=/var/lib/chronymon

if [ "$(id -u)" = 0 ]; then
  mkdir -p "${DATA}"
  chown -R "${RUN_AS}:${RUN_AS}" "${DATA}"
  exec setpriv --reuid="${RUN_AS}" --regid="${RUN_AS}" --clear-groups "$0" "$@"
fi

if [ -z "${CHRONYMON_APPLIANCE:-}" ]; then
  echo "chronymon: set CHRONYMON_APPLIANCE to the appliance to watch, NAME=URL" >&2
  exit 2
fi

export CHRONYMOND_WATCH="${CHRONYMON_APPLIANCE}"
export CHRONYMOND_DATABASE="${CHRONYMOND_DATABASE:-${DATA}/chronymon.sqlite}"
export CHRONYMON_WEB_DATABASE="${CHRONYMOND_DATABASE}"
export CHRONYMON_WEB_LISTEN="${CHRONYMON_WEB_LISTEN:-0.0.0.0:8323}"

/usr/local/bin/chronymond &
daemon=$!
/usr/local/bin/chronymon-web &
web=$!

stop() {
  kill -TERM "${daemon}" "${web}" 2>/dev/null || true
}
trap stop INT TERM

# Whichever ends first ends the container.
while kill -0 "${daemon}" 2>/dev/null && kill -0 "${web}" 2>/dev/null; do
  sleep 5
done
stop
wait "${daemon}" || true
wait "${web}" || true
