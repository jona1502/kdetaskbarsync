#!/usr/bin/env bash
# Compares the dump of each dst widget with its source (string for string), ignoring the skipped keys/groups.
# Usage: compare.sh dump.json src:dst [src:dst ...]
set -euo pipefail
f="$1"; shift
for pair in "$@"; do
  src="${pair%%:*}"; dst="${pair##*:}"
  norm='.config | del(.groups.ConfigDialog) | del(.vals.popupWidth, .vals.popupHeight, .vals.CurrentPreset) | del(.keys) | walk(if type=="object" then del(.keys) else . end)'
  if diff <(jq -S ".\"$src\" | $norm" "$f") <(jq -S ".\"$dst\" | $norm" "$f") >/dev/null; then echo "$src -> $dst: identical"; else echo "$src -> $dst: DIFFERENT"; diff <(jq -S ".\"$src\" | $norm" "$f") <(jq -S ".\"$dst\" | $norm" "$f") || true; fi
done
