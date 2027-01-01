#!/usr/bin/env bash
# Opens the dashboard as a Rex session of panes, laid out for a phone held upright:
# an Overview tab (CPU, memory, storage, network), then Agents and Processes tabs.
# Usage: deploy/rex.sh [SESSION]   (default: sys)
# SYSDASH picks the binary to run (default: the sysdash on PATH). Needs jq.
set -euo pipefail

name=${1:-sys}
sysdash=$(command -v "${SYSDASH:-sysdash}")

if rex ls --json | jq -e --arg name "$name" 'any(.sessions[]?; .label == $name)' >/dev/null; then
  echo "A Rex session named '$name' already exists; close it first: rex kill $name" >&2
  exit 1
fi

created=$(rex new "$name" -c "$HOME" --window Overview --json -- "$sysdash" tui cpu --truecolor)
session=$(jq -er .session_id <<<"$created")
cpu=$(jq -er '.initial_windows[0].block_ids[0]' <<<"$created")

label() { # BLOCK LABEL
  rex api call session.set_block_label "$(jq -n --arg s "$session" --arg b "$1" --arg l "$2" \
    '{session_id: $s, block_id: $b, label: $l}')" >/dev/null
}
below() { # ANCHOR PERCENT LABEL PANEL: prints the new block's ID
  rex split -s "$session" -b "$1" --split=below --ratio "$2" --label "$3" --focus=false --json \
    -- "$sysdash" tui "$4" --truecolor | jq -er '.block_ids[0]'
}
tab() { # LABEL PANEL
  local block
  block=$(rex window new "$1" -s "$session" --focus=false --json -- "$sysdash" tui "$2" --truecolor | jq -er '.block_ids[0]')
  label "$block" "$1"
}

label "$cpu" CPU
memory=$(below "$cpu" 65 Memory memory)
storage=$(below "$memory" 58 Storage storage)
below "$storage" 40 Network network >/dev/null
tab Agents agents
tab Processes processes
echo "$session"
