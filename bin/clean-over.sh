#!/usr/bin/env bash
#
# Runs `cargo clean` once the build cache passes a file count or a size on disk.
#
# Incremental builds on macOS leave stale object files in target/debug/deps on every rebuild, and
# cargo never deletes them. Most are hard links, so the file count grows much faster than the disk
# use does. That is why there are two limits.
#
# Do not run this while another build uses the same target directory.

set -euo pipefail

if [ "$#" -ne 3 ]; then
  echo "usage: clean-over.sh TARGET_DIR MAX_FILES MAX_GB" >&2
  exit 2
fi

target_dir="$1"
max_files="$2"
max_gb="$3"

for limit in "$max_files" "$max_gb"; do
  if ! [[ "$limit" =~ ^[0-9]+$ ]]; then
    echo "clean-over: limits must be whole numbers, got '$limit'" >&2
    exit 2
  fi
done

if [ ! -d "$target_dir" ]; then
  echo "clean-over: $target_dir does not exist, nothing to clean"
  exit 0
fi

files="$(find "$target_dir" -type f | wc -l | tr -d ' ')"

# du counts each hard-linked file once. The total that cargo clean prints does not.
mb="$(($(du -sk "$target_dir" | cut -f1) / 1024))"
usage="$files files, $mb MB on disk"

if [ "$files" -le "$max_files" ] && [ "$mb" -le "$((max_gb * 1024))" ]; then
  echo "clean-over: kept $target_dir at $usage (limits: $max_files files, $max_gb GB)"
  exit 0
fi

# With --target-dir, cargo cleans only a directory that holds a CACHEDIR.TAG. An interrupted clean
# deletes that file first, and cargo writes it only when it creates the directory. So the check would
# refuse every later clean.
#
# A workspace's own target directory needs no such check. Cargo itself names it as build output, and
# cleans it without the file when --target-dir is absent. Every other directory keeps the check.
clean=(cargo clean --target-dir "$target_dir")
manifest="$(dirname "$target_dir")/Cargo.toml"

if [ -f "$manifest" ]; then
  # The caller's variables would name the directory under test, whatever the workspace says.
  own=(env -u CARGO_TARGET_DIR -u CARGO_BUILD_TARGET_DIR cargo)
  own_target="$("${own[@]}" metadata --no-deps --format-version 1 --manifest-path "$manifest" |
    sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')" || own_target=""

  if [ -n "$own_target" ] && [ "$target_dir" -ef "$own_target" ]; then
    clean=("${own[@]}" clean --manifest-path "$manifest")
  fi
fi

# --quiet would hide cargo's error as well as its summary. So cargo runs without it, and its
# output is shown only when it fails.
if output="$("${clean[@]}" 2>&1)"; then
  echo "clean-over: cleaned $target_dir, which held $usage (limits: $max_files files, $max_gb GB)"
  exit 0
else
  status=$?
fi

{
  echo "clean-over: cargo clean failed on $target_dir, which holds $usage:"
  echo "$output"
  echo "clean-over: if cargo names a missing CACHEDIR.TAG, it removed nothing, to protect unrelated files"
  echo "clean-over: check that $target_dir holds only build output, then remove it by hand"
  echo "clean-over: after any other error, part of it may be gone; stop builds that use it, then run this again"
} >&2

exit "$status"
