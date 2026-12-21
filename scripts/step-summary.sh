#!/usr/bin/env bash
# Markdown table of the collector steps recorded by collect.sh in a status file.
# Usage: scripts/step-summary.sh <status file>
echo "### Collector steps"
echo
echo "| Chain | Step | Status | Minutes |"
echo "|---|---|---|---|"
[ -f "${1:-}" ] || exit 0
while read -r chain step status secs; do
  echo "| $chain | $step | $status | $((secs / 60)) |"
done < "$1"
