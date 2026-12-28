#!/usr/bin/env bash
#
# Runs a release binary through its basic commands, and fails if any of them does not work.
#
# It uses a temporary project and a temporary HOME, so it never touches a daemon or state of the
# user who runs it. It leaves that directory behind. The binary must be built for this machine.

set -euo pipefail

if [ "$#" -ne 2 ]; then
  echo "usage: smoke-release.sh BINARY TAG" >&2
  exit 2
fi

zaz="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
version="${2#v}"

fail() {
  echo "smoke-release: $1" >&2
  exit 1
}

work="$(mktemp -d)"
export HOME="$work/home"
unset XDG_STATE_HOME XDG_CONFIG_HOME
mkdir -p "$HOME" "$work/project/.zaz"
cd "$work/project"

# A failure between start and stop would otherwise leave the daemon running.
trap '"$zaz" stop >/dev/null 2>&1 || true' EXIT

cat > zaz.toml <<'TOML'
[[group]]
name = "smoke"
patterns = ["*.txt"]

[[group.task]]
name = "touch"
command = "touch ran"
TOML

reported="$("$zaz" --version)" || fail "the binary does not run"
[ "$reported" = "zaz $version" ] || fail "--version says '$reported', and the tag says '$version'"

"$zaz" check || fail "zaz check failed"

"$zaz" run-tasks || fail "zaz run-tasks failed"
[ -e ran ] || fail "zaz run-tasks did not run its task"

"$zaz" start || fail "zaz start failed"
"$zaz" status || fail "zaz status does not see the daemon that zaz start left running"
"$zaz" stop || fail "zaz stop failed"

code=0
"$zaz" status || code=$?
[ "$code" -eq 3 ] || fail "zaz status exited $code after zaz stop, and 3 means not running"

echo "smoke-release: zaz $version works"
