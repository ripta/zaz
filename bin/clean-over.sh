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

cargo clean --quiet --target-dir "$target_dir"
echo "clean-over: cleaned $target_dir, which held $usage (limits: $max_files files, $max_gb GB)"
