#!/usr/bin/env bash
# Dev helper: prepends MODE="status" and evaluates src/sync.js in plasmashell. Prints one JSON object.
set -euo pipefail
d="$(cd "$(dirname "$0")" && pwd)"
out="$(qdbus6 org.kde.plasmashell /PlasmaShell org.kde.PlasmaShell.evaluateScript "$(printf 'var MODE = "status";\n'; cat "$d/../src/sync.js")")"
if command -v jq >/dev/null 2>&1; then printf '%s\n' "$out" | jq .; else printf '%s\n' "$out"; fi
