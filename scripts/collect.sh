#!/usr/bin/env bash
# Runs every collector step of one chain, in dependency order (see fluid-collector/README.md).
# Usage: scripts/collect.sh eth|arb|sol
# A failed or timed-out step is reported and the next one still runs: the previous JSON of
# that step stays in data/, so the page keeps its last good data. Each step's outcome is
# appended to $STATUS_FILE (one "chain step status seconds" line) for the job summary.
set -uo pipefail
cd "$(dirname "$0")/.."

BIN=${BIN:-fluid-collector/target/release/fluid-collector}
OUT=${OUT:-data}
STATUS_FILE=${STATUS_FILE:-/dev/null}
group=${1:?usage: collect.sh eth|arb|sol}

step() { # step <label> <time limit> <collector args...>
  local label=$1 limit=$2; shift 2
  local t0=$SECONDS rc
  echo "::group::[$group] $label"
  timeout --kill-after=60 "$limit" "$BIN" "$@" --out "$OUT"
  rc=$?
  echo "::endgroup::"
  local status=ok
  if [ $rc -eq 124 ] || [ $rc -eq 137 ]; then status=timeout; elif [ $rc -ne 0 ]; then status="failed($rc)"; fi
  [ "$status" = ok ] || echo "::warning::[$group] $label: $status"
  echo "$group $label $status $((SECONDS - t0))" >> "$STATUS_FILE"
}

# RPC_URL overrides the default public RPC of the general snapshot and resolver calls.
# An empty value would be taken as a URL, so it is only set when a chain-specific one is given.
unset RPC_URL
case "$group" in
  eth) [ -n "${ETH_RPC_URL:-}" ] && export RPC_URL=$ETH_RPC_URL ;;
  arb) [ -n "${ARB_RPC_URL:-}" ] && export RPC_URL=$ARB_RPC_URL ;;
esac

case "$group" in
  eth)
    step snapshot       15m
    step lending        40m lending
    step liquidations   90m liquidations --delay-budget 600
    step vaults         30m vaults
    step dex            40m dex
    step dex-positions  60m dex-positions
    step gas            40m gas
    step dex-v2         15m dex-v2
    step financials     40m financials
    step token          40m token
    ;;
  arb)
    step snapshot       15m --chain 42161
    step lending        40m lending --chain 42161
    step liquidations   90m liquidations --chain 42161 --delay-budget 300
    step vaults         30m vaults --chain 42161
    step dex            40m dex --chain 42161
    step dex-positions  60m dex-positions --chain 42161
    step gas            40m gas --chain 42161
    step financials     40m financials --chain 42161
    step token          40m token --chain 42161
    ;;
  sol)
    if [ -n "${SOLANA_RPC_URL:-}" ]; then
      step sol-accounts 30m sol-accounts
    else
      echo "::warning::SOLANA_RPC_URL is not set: keyed Solana steps are skipped, pages are rebuilt from the cached events"
    fi
    step sol-snapshot   15m sol-snapshot
    step sol-llama      15m sol-llama
    step sol-prices     20m sol-prices
    if [ -n "${SOLANA_RPC_URL:-}" ]; then
      step sol-events   120m sol-events --programs vaults,dex --days 90
      step sol-targets  30m sol-targets
    fi
    # One process per page group: the whole build peaks near 8 GB, too close to a runner's 16 GB.
    # financials reads vaults.json and lending.json, so it comes last.
    step sol-build-lending     30m sol-build --only lending
    step sol-build-vaults      30m sol-build --only vaults
    step sol-build-dex         40m sol-build --only dex
    step sol-build-financials  20m sol-build --only financials
    step sol-token      15m sol-token
    ;;
  *) echo "unknown group $group (expected eth, arb or sol)" >&2; exit 2 ;;
esac
