#!/usr/bin/env bash
# Reads changed paths on stdin and prints the ones that need a version bump: everything except
# files that cannot change the released binaries. A path this list does not know needs a bump.
set -euo pipefail

while IFS= read -r path; do
  case "$path" in
    '') ;;
    assets/*) echo "$path" ;; # prompts here are Markdown and are compiled in
    .github/* | docs/* | specs/* | tests/* | *.md) ;;
    *) echo "$path" ;;
  esac
done
