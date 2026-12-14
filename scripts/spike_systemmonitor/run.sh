#!/usr/bin/env bash
# Spike helper: evaluates a probe script in the running plasmashell.
# Usage: run.sh script.js [VAR=jsonvalue ...]   (each VAR becomes a "var VAR = <jsonvalue>;" line in front of the script)
set -euo pipefail
d="$(cd "$(dirname "$0")" && pwd)"
script="$1"; shift
[[ "$script" = /* ]] || script="$d/$script"
pre=""
for kv in "$@"; do pre+="var ${kv%%=*} = ${kv#*=};"$'\n'; done
busctl --user --json=short call org.kde.plasmashell /PlasmaShell org.kde.PlasmaShell evaluateScript s "$(printf '%s' "$pre"; cat "$script")" | jq -r '.data[0]'
