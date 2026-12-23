#!/usr/bin/env bash
# Assembles the static site published on GitHub Pages into ./site
# (dashboard pages + only the JSON files the pages fetch; collector caches,
# logs and Solana event dumps stay out). Run from the project root, then
# commit and push from ./site.
set -euo pipefail
cd "$(dirname "$0")"

OUT=site
FILES="latest.json lending.json lending-history.json dex.json dex-history.json dex-gas.json dex-v2.json
dex-pool-days.json dex-positions.json financials.json token.json liquidations.json
vaults.json vaults-flows.json"

mkdir -p "$OUT"
rm -rf "$OUT/dashboard" "$OUT/data"
cp -r dashboard "$OUT/dashboard"

for chain in 1 42161 solana; do
  mkdir -p "$OUT/data/$chain"
  for f in $FILES; do
    [ -f "data/$chain/$f" ] && cp "data/$chain/$f" "$OUT/data/$chain/$f"
  done
done

# Root entry: forward to the Summary page, keeping ?chain=…&range=…
cat > "$OUT/index.html" <<'EOF'
<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><title>Fluid dashboard</title>
<meta name="viewport" content="width=device-width,initial-scale=1">
<script>location.replace("dashboard/summary.html" + location.search + location.hash);</script>
<meta http-equiv="refresh" content="0; url=dashboard/summary.html">
</head><body><a href="dashboard/summary.html">Fluid dashboard</a></body></html>
EOF
touch "$OUT/.nojekyll"

du -sh "$OUT"
