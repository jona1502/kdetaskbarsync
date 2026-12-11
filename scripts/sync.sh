#!/usr/bin/env bash
# Dev helper: prepends MODE="sync" and evaluates src/sync.js in plasmashell. Prints one JSON object.
# WARNING: this WRITES to the non-master panels.
set -euo pipefail
d="$(cd "$(dirname "$0")" && pwd)"
out="$(qdbus6 org.kde.plasmashell /PlasmaShell org.kde.PlasmaShell.evaluateScript "$(printf 'var MODE = "sync";\n'; cat "$d/../src/sync.js")")"
if command -v jq >/dev/null 2>&1; then printf '%s\n' "$out" | jq .; else printf '%s\n' "$out"; fi
