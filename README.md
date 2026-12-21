# Fluid dashboard

Analytics dashboard for the [Fluid](https://fluid.io) protocol on Ethereum and Arbitrum, and for Jupiter Lend (Fluid's deployment on Solana).

**Live site: https://stengarl.github.io/fluid-dashboard/**

Pages: Summary, Lending, Vaults, DEX (pools, positions and P&L, DEX v2), Liquidations, Financials, FLUID token and governance. How every figure is computed is explained on the [Methodology](https://stengarl.github.io/fluid-dashboard/dashboard/methodology.html) page.

## Repository layout

| Path | Content |
|---|---|
| `dashboard/` | Static pages (HTML, JS, CSS, no build step). They read `data/<chain>/*.json`. |
| `fluid-collector/` | Rust collector: Fluid API, on-chain resolvers and event logs, Jupiter Lend API and Solana RPC. Writes the JSON files. See its [README](fluid-collector/README.md). |
| `scripts/collect.sh` | Runs every collector step of one chain (`eth`, `arb`, `sol`) in dependency order. |
| `build-site.sh` | Assembles `site/`: the pages plus only the JSON files they fetch. |
| `.github/workflows/refresh.yml` | Daily collection and GitHub Pages deployment. |
| `data` branch | Collector output and caches, rewritten as a single commit on each run. |

## Data refresh

The `Refresh data and deploy` workflow runs every day at 05:00 UTC and can be started by hand (Actions tab, with a choice of chains). It:

1. collects Ethereum and Arbitrum on one runner and Jupiter Lend on another (its event cache lives in the Actions cache); a failed or timed-out step keeps that step's previous data, and each job's summary lists the outcome of every step;
2. lays the new data over the `data` branch and pushes it; a job that dies leaves its chain's previous data in place;
3. builds and deploys the site.

A push to `main` that changes `dashboard/` redeploys the site with the current data, without collecting.

Repository secrets:

| Secret | Use |
|---|---|
| `SOLANA_RPC_URL` | Keyed Solana RPC (Helius). Without it, Jupiter Lend pages are rebuilt from cached events only. |
| `ETH_RPC_URL`, `ARB_RPC_URL` | Optional. Replace the public RPCs used for snapshots and resolver calls. |

## Running locally

```sh
cd fluid-collector
cargo build --release
cd ..
scripts/collect.sh eth      # or arb, sol
./build-site.sh             # then serve site/ with any static server
```

The collector writes to `data/` (not tracked on `main`; check out the `data` branch there to start from the published state). Toolchain notes for Windows are in the collector README.

## Sources

Fluid REST API, Fluid resolver contracts, Ethereum and Arbitrum event logs, Jupiter Lend API and Solana programs, DefiLlama, GeckoTerminal, CoinGecko, KyberSwap and ParaSwap quotes, Blockscout.
