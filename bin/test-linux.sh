#!/usr/bin/env bash
#
# Runs the tests on Linux in a container, with the image that Cloud Build uses.
#
# The build output stays in the container's own filesystem, and `--rm` deletes it with the container,
# also after a failure or Ctrl-C. Do not move it to a volume. A volume outlives the run, and grows
# with every build.
#
# Only downloaded crates are kept, in the volume zaz-linux-cargo. To drop those too, run
# `docker volume rm zaz-linux-cargo`.
#
# The checkout is mounted read-only. The tests write to the container's filesystem, so they get the
# file events of Linux and not those of a folder shared with the host.

set -euo pipefail

if [ "$#" -ne 1 ]; then
  echo "usage: test-linux.sh TESTS" >&2
  echo "TESTS holds test-name filters. An empty value runs every test." >&2
  exit 2
fi

if ! docker info >/dev/null 2>&1; then
  echo "test-linux: Docker does not answer. Start Docker, then run this again." >&2
  exit 1
fi

root="$(cd "$(dirname "$0")/.." && pwd)"

tty=()
if [ -t 0 ] && [ -t 1 ]; then
  tty=(--interactive --tty)
fi

# The tests run as uid 1000, as in Cloud Build. Root ignores file modes, so a test of a refused file
# would prove nothing. A new volume belongs to root, so the container starts as root to hand it over.
#
# TINI_KILL_PROCESS_GROUP is read by the init of --init. A signal would otherwise reach make alone,
# which waits for cargo, so the container would run on after the run is stopped from a script.
exec docker run --rm --init ${tty[@]+"${tty[@]}"} \
  --volume "$root:/src:ro" \
  --volume zaz-linux-cargo:/cargo-home \
  --workdir /src \
  --env CARGO_HOME=/cargo-home \
  --env CARGO_TARGET_DIR=/tmp/target \
  --env CARGO_INCREMENTAL=0 \
  --env CARGO_PROFILE_DEV_DEBUG=0 \
  --env TESTS="$1" \
  --env TINI_KILL_PROCESS_GROUP=1 \
  rust:1-trixie bash -c '
    set -e
    useradd --uid 1000 --create-home ci
    chown ci:ci /cargo-home
    exec setpriv --reuid=ci --regid=ci --init-groups env HOME=/home/ci USER=ci make test-select TESTS="$TESTS"
  '
