//! Jupiter Lend (Solana port of Fluid). Subcommands, all writing to `<out>/solana/`:
//!  - `sol-events [--programs vaults,dex] [--days 90]`: Anchor events of the programs (see `events.rs`).
//!    Needs `SOLANA_RPC_URL` (a keyed RPC such as Helius; read from the process environment, then from the
//!    Windows user environment so a key set with `SetEnvironmentVariable(..., "User")` works without restart).
//!    Uses Helius `getTransactionsForAddress` (100 full transactions per call); `--slow` falls back to
//!    `getSignaturesForAddress` + `getTransaction` for RPCs without that method.
//!  - `sol-accounts`: current on-chain state of all programs, positions and ticks (see `accounts.rs`). Keyed RPC.
//!  - `sol-targets [--days 1000]`: full history of sparse accounts found by `sol-accounts` (run it first):
//!    the revenue collector's token accounts (`revenue.jsonl.gz`, Liquidity `LogCollectRevenue`) and the Lending
//!    and vault rebalancers (`rebalance.jsonl.gz`, Lending and vault `LogRebalance`). Keyed RPC.
//!  - `sol-build`: page files (`lending.json`, `lending-history.json`, `vaults.json`, …) from the collected sources
//!    (see `build.rs`); `--only lending,vaults` limits it to some pages.
//!  - `sol-snapshot`: current state from the Jupiter Lend API (see `snapshot.rs`), no key.
//!  - `sol-llama`: daily history from DefiLlama (see `llama.rs`), no key.
//!
//! Options: `--rps N` (default 8), `--out DIR` (default ../data).
//! Data sources and decisions: `docs/jupiter-lend-protocol-and-data.md`.

mod accounts;
mod build;
mod dex;
mod dex_positions;
mod events;
mod financials;
mod idl;
mod liquidations;
mod llama;
mod rpc;
mod snapshot;
mod token;
mod vaults;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};

pub struct Program {
    pub key: &'static str,
    pub id: &'static str,
    pub idl: &'static str,
}

pub const PROGRAMS: [Program; 4] = [
    Program { key: "liquidity", id: "jupeiUmn818Jg1ekPURTpr4mFo29p46vygyykFJ3wZC", idl: include_str!("../../idl/solana/liquidity.json") },
    Program { key: "lending", id: "jup3YeL8QhtSx1e253b2FDvsMNC87fDrgQZivbrndc9", idl: include_str!("../../idl/solana/lending.json") },
    Program { key: "vaults", id: "jupr81YtYssSyPt8jbnGuiWon5f6x9TcDEFxYe3Bdzi", idl: include_str!("../../idl/solana/vaults.json") },
    Program { key: "dex", id: "jupZ4m2GqUCJ5iueMfzQf8khFfH31d4XAQt3RzCT9Vd", idl: include_str!("../../idl/solana/dex.json") },
];

fn rpc_url() -> Result<String> {
    if let Ok(u) = std::env::var("SOLANA_RPC_URL") {
        if !u.is_empty() {
            return Ok(u);
        }
    }
    #[cfg(windows)]
    {
        let out = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", "[Environment]::GetEnvironmentVariable('SOLANA_RPC_URL','User')"])
            .output()
            .context("reading SOLANA_RPC_URL from the user environment")?;
        let u = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !u.is_empty() {
            return Ok(u);
        }
    }
    bail!("SOLANA_RPC_URL is not set (a keyed Solana RPC URL, e.g. Helius)")
}

/// Sparse accounts worth a full-history scan, from `accounts.json`.
fn targets(out: &std::path::Path) -> Result<Vec<(String, String)>> {
    let path = out.join("solana").join("accounts.json");
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).with_context(|| format!("{} (run sol-accounts first)", path.display()))?)?;
    let mut t: Vec<(String, String)> = Vec::new();
    let mut push = |k: &str, a: Option<&str>| {
        if let Some(a) = a.filter(|a| !a.is_empty() && *a != "11111111111111111111111111111111") {
            if !t.iter().any(|(k2, a2)| k2 == k && a2 == a) {
                t.push((k.to_owned(), a.to_owned()));
            }
        }
    };
    for a in doc["revenue_collector_tokens"].as_array().into_iter().flatten() {
        push("revenue", a["account"].as_str());
    }
    push("rebalance", doc["lending"]["LendingAdmin"][0]["rebalancer"].as_str());
    for c in doc["vaults"]["VaultConfig"].as_array().into_iter().flatten() {
        push("rebalance", c["rebalancer"].as_str());
    }
    Ok(t)
}

/// Entry point for `sol-*` subcommands; `args` starts after the subcommand name.
pub async fn cli(cmd: &str, args: Vec<String>) -> Result<()> {
    let mut out = PathBuf::from("../data");
    let mut rps = 8.0;
    let mut days = 90.0f64;
    let mut days_set = false;
    let mut slow = false;
    let mut programs = vec!["vaults".to_owned(), "dex".to_owned()];
    let mut only: Option<Vec<String>> = None;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().with_context(|| format!("missing value after {a}"));
        match a.as_str() {
            "--out" => out = PathBuf::from(value()?),
            "--rps" => rps = value()?.parse().context("--rps expects a number")?,
            "--days" => {
                days = value()?.parse().context("--days expects a number")?;
                days_set = true;
            }
            "--slow" => slow = true,
            "--programs" => programs = value()?.split(',').map(str::to_owned).collect(),
            "--only" => only = Some(value()?.split(',').map(str::to_owned).collect()),
            other => bail!("unknown argument {other} (expected --programs, --days, --rps, --out, --only)"),
        }
    }
    match cmd {
        "sol-events" => {
            let rpc = rpc::Rpc::new(rpc_url()?, rps, 16)?;
            events::run(&rpc, &programs, days, &out, !slow).await
        }
        "sol-build" => build::run(&out, only.as_deref()),
        "sol-accounts" => {
            let rpc = rpc::Rpc::new(rpc_url()?, rps, 4)?;
            accounts::run(&rpc, &out).await
        }
        "sol-targets" => {
            let rpc = rpc::Rpc::new(rpc_url()?, rps, 16)?;
            let targets = targets(&out)?;
            eprintln!("{} target accounts", targets.len());
            events::run_targets(&rpc, &targets, if days_set { days } else { 1000.0 }, &out).await
        }
        "sol-snapshot" | "sol-llama" | "sol-prices" | "sol-token" => {
            let http = reqwest::Client::builder().user_agent("fluid-collector/0.1").timeout(std::time::Duration::from_secs(90)).build()?;
            match cmd {
                "sol-snapshot" => snapshot::run(&http, &out).await,
                "sol-llama" => llama::run(&http, &out).await,
                "sol-token" => token::run(&http, &out).await,
                _ => llama::prices(&http, &out).await,
            }
        }
        other => bail!("unknown Solana subcommand {other} (expected sol-events, sol-accounts, sol-targets, sol-snapshot, sol-llama, sol-prices, sol-token, sol-build)"),
    }
}
