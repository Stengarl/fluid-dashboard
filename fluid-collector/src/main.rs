//! Collecteur Fluid : prend un snapshot hybride (API REST + resolvers on-chain) et l'écrit en JSON.
//!
//! Usage : `cargo run --release -- [liquidations|financials|lending|dex|dex-positions|dex-v2|token|vaults|gas] [--chain 1|42161] [--rpc URL] [--logs-rpc URL] [--archive-rpc URL] [--out ../data]`
//! No subcommand: general snapshot. `liquidations`: liquidation history and open positions
//! (see `liquidations.rs`), written to `<out>/<chainId>/liquidations.json`. `financials`: revenue, expenses,
//! treasury flows and holdings (see `financials.rs`), written to `<out>/<chainId>/financials.json`. `lending`: fTokens,
//! their markets and a daily history (see `lending.rs`), written to `<out>/<chainId>/lending.json` and `lending-history.json`. `dex`: DEX pools,
//! their ranges, reserves, limits and daily swap volume (see `dex.rs`), written to `<out>/<chainId>/dex.json` and `dex-history.json`. `dex-positions`: history and P&L (fees, LVR) of the smart vault
//! positions on the DEXes (see `dex_positions.rs`), written to `<out>/<chainId>/dex-positions.json`. `dex-v2`: the D3/D4
//! concentrated-liquidity pools of DEX v2 (see `dex_v2.rs`), written to `<out>/<chainId>/dex-v2.json`. `token`: the FLUID token
//! (supply, vesting, treasury flows, emissions, depth, governance; see `token.rs`), written to `<out>/<chainId>/token.json`. `vaults`: every vault's size, limits, rates and carry, oracle
//! divergence, position health, exit liquidity and flows (see `vaults.rs`), written to `<out>/<chainId>/vaults.json`. `gas`: gas cost of
//! every liquidation and of a sample of swaps (see `gas.rs`), written to `liquidations.json` and `dex-gas.json`.
//! L'URL RPC peut aussi venir de la variable d'environnement `RPC_URL`.
//!
//! Sortie : `<out>/<chainId>/latest.json` et `<out>/<chainId>/snapshot-<unix_ts>.json`.
//! Les snapshots horodatés servent à construire l'historique, que l'API Fluid ne fournit pas.
#![recursion_limit = "256"]

mod api;
mod dex;
mod dex_v2;
mod dex_positions;
mod financials;
mod gas;
mod lending;
mod liquidations;
mod onchain;
mod solana;
mod token;
mod token_bridged;
mod vaults;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use alloy::primitives::Address;
use anyhow::{Context, Result, bail};
use serde::Serialize;

struct Args {
    liquidations: bool,
    financials: bool,
    lending: bool,
    dex: bool,
    dex_positions: bool,
    dex_v2: bool,
    token: bool,
    vaults: bool,
    gas: bool,
    logs_rpc: Option<String>,
    /// Liquidations whose LT → liquidation delay is measured per run (archive calls; results are cached).
    delay_budget: usize,
    chain_id: u64,
    rpc_url: String,
    out_dir: PathBuf,
}

fn default_rpc(chain_id: u64) -> Option<&'static str> {
    Some(match chain_id {
        1 => "https://ethereum-rpc.publicnode.com",
        42161 => "https://arbitrum-one-rpc.publicnode.com",
        8453 => "https://base-rpc.publicnode.com",
        137 => "https://polygon-bor-rpc.publicnode.com",
        56 => "https://bsc-rpc.publicnode.com",
        _ => return None,
    })
}

fn parse_args() -> Result<Args> {
    let mut chain_id = 1;
    let mut rpc_url = std::env::var("RPC_URL").ok();
    let mut out_dir = PathBuf::from("../data");
    let mut liquidations = false;
    let mut financials = false;
    let mut lending = false;
    let mut dex = false;
    let mut dex_positions = false;
    let mut token = false;
    let mut vaults = false;
    let mut gas = false;
    let mut logs_rpc = None;
    let mut dex_v2 = false;
    let mut delay_budget = 1500;
    if let Ok(u) = std::env::var("ARCHIVE_RPC") {
        let _ = liquidations::ARCHIVE_RPC.set(u);
    }
    let mut it = std::env::args().skip(1).peekable();
    match it.peek().map(String::as_str) {
        Some("liquidations") => liquidations = true,
        Some("financials") => financials = true,
        Some("lending") => lending = true,
        Some("dex") => dex = true,
        Some("dex-positions") => dex_positions = true,
        Some("token") => token = true,
        Some("vaults") => vaults = true,
        Some("gas") => gas = true,
        Some("dex-v2") => dex_v2 = true,
        _ => {}
    }
    if liquidations || financials || lending || dex || dex_positions || token || vaults || dex_v2 || gas {
        it.next();
    }
    while let Some(arg) = it.next() {
        let mut value = || it.next().with_context(|| format!("valeur manquante après {arg}"));
        match arg.as_str() {
            "--chain" => chain_id = value()?.parse().context("--chain attend un chainId")?,
            "--rpc" => rpc_url = Some(value()?),
            "--out" => out_dir = PathBuf::from(value()?),
            "--logs-rpc" => logs_rpc = Some(value()?),
            "--archive-rpc" => {
                let _ = liquidations::ARCHIVE_RPC.set(value()?);
            }
            "--delay-budget" => delay_budget = value()?.parse().context("--delay-budget attend un nombre")?,
            other => bail!("argument inconnu : {other} (attendus : liquidations, financials, lending, dex, dex-positions, dex-v2, token, vaults, gas, --chain, --rpc, --logs-rpc, --archive-rpc, --delay-budget, --out)"),
        }
    }
    let rpc_url = match rpc_url.or_else(|| default_rpc(chain_id).map(str::to_owned)) {
        Some(u) => u,
        None => bail!("pas de RPC public par défaut pour la chaîne {chain_id} : passer --rpc"),
    };
    Ok(Args { liquidations, financials, lending, dex, dex_positions, dex_v2, token, vaults, gas, logs_rpc, delay_budget, chain_id, rpc_url, out_dir })
}

// ---------- Format de sortie (consommé par le dashboard) ----------

#[derive(Serialize)]
struct Snapshot {
    generated_at: u64,
    chain_id: u64,
    block: u64,
    totals: Totals,
    counts: CountsOut,
    markets: Vec<MarketOut>,
    ftokens: Vec<FTokenOut>,
    vaults: Vec<VaultOut>,
    dexes: Vec<DexOut>,
}

#[derive(Serialize)]
struct Totals {
    /// Somme des supply de la Liquidity Layer en USD : la vraie TVL (sans double comptage).
    supply_usd: f64,
    borrow_usd: f64,
    /// Revenu non collecté de la Liquidity Layer, en USD.
    revenue_usd: f64,
    /// Marchés exclus des totaux faute de prix.
    markets_without_price: usize,
}

#[derive(Serialize)]
struct CountsOut {
    api: EntityCounts,
    onchain: EntityCounts,
    onchain_listed_tokens: usize,
}

#[derive(Serialize)]
struct EntityCounts {
    ftokens: Option<u64>,
    vaults: Option<u64>,
    dexes: Option<u64>,
}

#[derive(Serialize)]
struct MarketOut {
    token: String,
    symbol: String,
    decimals: u8,
    price_usd: Option<f64>,
    logo_url: Option<String>,
    total_supply: f64,
    total_borrow: f64,
    supply_usd: Option<f64>,
    borrow_usd: Option<f64>,
    revenue: f64,
    utilization_pct: f64,
    max_utilization_pct: f64,
    supply_apr_pct: f64,
    borrow_apr_pct: f64,
    fee_pct: f64,
}

#[derive(Serialize)]
struct FTokenOut {
    address: String,
    symbol: String,
    asset_symbol: String,
    total_assets: f64,
    total_assets_usd: Option<f64>,
    supply_apr_pct: f64,
    rewards_apr_pct: f64,
    total_apr_pct: f64,
}

#[derive(Serialize)]
struct VaultOut {
    id: u64,
    vault_type: u8,
    address: String,
    /// Ex. "ETH" (T1) ou "wstETH/ETH" (collatéral smart).
    supply: String,
    borrow: String,
    /// Montants en USD : seulement pour les vaults T1, les autres comptent en shares DEX.
    supply_usd: Option<f64>,
    borrow_usd: Option<f64>,
    collateral_factor_pct: f64,
    liquidation_threshold_pct: f64,
    liquidation_max_limit_pct: f64,
    liquidation_penalty_pct: f64,
    total_positions: u64,
}

#[derive(Serialize)]
struct DexOut {
    id: u64,
    address: String,
    pair: String,
    total_supply_shares: f64,
    total_borrow_shares: f64,
    trading_apr_pct: Option<f64>,
}

// ---------- Assemblage ----------

fn num(s: &str) -> f64 {
    s.parse().unwrap_or(f64::NAN)
}

fn pair_label(p: &api::TokenPair) -> String {
    let sym = |t: &api::ApiToken| t.symbol.clone().unwrap_or_else(|| "?".into());
    if p.token1.address.trim_start_matches("0x").chars().all(|c| c == '0') {
        sym(&p.token0)
    } else {
        format!("{}/{}", sym(&p.token0), sym(&p.token1))
    }
}

fn usd(amount_raw: &str, token: &api::ApiToken) -> Option<f64> {
    Some(num(amount_raw) / 10f64.powi(token.decimals? as i32) * token.price_usd()?)
}

#[tokio::main]
async fn main() -> Result<()> {
    // Jupiter Lend (Solana) has its own subcommands and options
    let raw: Vec<String> = std::env::args().skip(1).collect();
    if let Some(cmd) = raw.first().filter(|c| c.starts_with("sol-")) {
        return solana::cli(cmd, raw[1..].to_vec()).await;
    }
    let args = parse_args()?;
    let http = reqwest::Client::builder().user_agent("fluid-collector/0.1").build()?;
    let provider = onchain::connect(&args.rpc_url)?;
    if args.dex_v2 {
        return dex_v2::run(&http, &provider, args.chain_id, args.logs_rpc, &args.out_dir).await;
    }
    if args.liquidations {
        return liquidations::run(&http, &provider, args.chain_id, args.logs_rpc, args.delay_budget, &args.out_dir).await;
    }
    if args.gas {
        return gas::run(&http, args.chain_id, args.logs_rpc, &args.out_dir).await;
    }
    if args.financials {
        return financials::run(&http, &provider, args.chain_id, args.logs_rpc, &args.out_dir).await;
    }
    if args.vaults {
        return vaults::run(&http, &provider, args.chain_id, args.logs_rpc, &args.out_dir).await;
    }
    if args.token && args.chain_id != 1 {
        return token_bridged::run(&http, &provider, args.chain_id, args.logs_rpc, &args.out_dir).await;
    }
    if args.token {
        return token::run(&http, &provider, args.chain_id, args.logs_rpc, &args.out_dir).await;
    }
    if args.dex_positions {
        return dex_positions::run(&http, &provider, args.chain_id, args.logs_rpc, &args.out_dir).await;
    }
    if args.dex {
        return dex::run(&http, &provider, args.chain_id, args.logs_rpc, &args.out_dir).await;
    }
    if args.lending {
        return lending::run(&http, &provider, args.chain_id, args.logs_rpc, &args.out_dir).await;
    }

    eprintln!("chaîne {} — lecture de l'API et des resolvers…", args.chain_id);
    let (api, chain) = tokio::join!(api::fetch(&http, args.chain_id), onchain::fetch(&provider, args.chain_id));
    let api = api.context("API Fluid")?;
    let chain = chain.context("resolvers on-chain")?;
    let tokens = api.token_index();

    // Métadonnées des tokens listés dans la Liquidity mais absents de l'API.
    let mut meta: HashMap<Address, (String, u8)> = HashMap::new();
    for m in &chain.markets {
        let key = m.token.to_string().to_lowercase();
        if let Some(t) = tokens.get(&key) {
            if let (Some(s), Some(d)) = (&t.symbol, t.decimals) {
                meta.insert(m.token, (s.clone(), d));
                continue;
            }
        }
        if m.token == onchain::NATIVE_TOKEN {
            meta.insert(m.token, ("NATIVE".into(), 18));
        } else if let Some(md) = onchain::erc20_meta(&provider, m.token).await {
            meta.insert(m.token, md);
        }
    }

    let mut totals = Totals { supply_usd: 0.0, borrow_usd: 0.0, revenue_usd: 0.0, markets_without_price: 0 };
    let mut markets = Vec::new();
    for m in &chain.markets {
        let key = m.token.to_string().to_lowercase();
        let api_tok = tokens.get(&key);
        let (symbol, decimals) = meta.get(&m.token).cloned().unwrap_or_else(|| ("?".into(), 18));
        let price = api_tok.and_then(|t| t.price_usd());
        let d = &m.data;
        let supply = onchain::to_units(d.totalSupply, decimals);
        let borrow = onchain::to_units(d.totalBorrow, decimals);
        let revenue = onchain::to_units(d.revenue, decimals);
        match price {
            Some(p) => {
                totals.supply_usd += supply * p;
                totals.borrow_usd += borrow * p;
                totals.revenue_usd += revenue * p;
            }
            None if supply > 0.0 => totals.markets_without_price += 1,
            None => {}
        }
        markets.push(MarketOut {
            token: key,
            symbol,
            decimals,
            price_usd: price,
            logo_url: api_tok.and_then(|t| t.logo_url.clone()),
            total_supply: supply,
            total_borrow: borrow,
            supply_usd: price.map(|p| supply * p),
            borrow_usd: price.map(|p| borrow * p),
            revenue,
            utilization_pct: onchain::bps_to_pct(d.lastStoredUtilization),
            max_utilization_pct: onchain::bps_to_pct(d.maxUtilization),
            supply_apr_pct: onchain::bps_to_pct(d.supplyRate),
            borrow_apr_pct: onchain::bps_to_pct(d.borrowRate),
            fee_pct: onchain::bps_to_pct(d.fee),
        });
    }
    markets.sort_by(|a, b| b.supply_usd.unwrap_or(0.0).total_cmp(&a.supply_usd.unwrap_or(0.0)));

    let ftokens = api
        .ftokens
        .iter()
        .map(|f| FTokenOut {
            address: f.address.to_lowercase(),
            symbol: f.symbol.clone(),
            asset_symbol: f.asset.symbol.clone().unwrap_or_default(),
            total_assets: num(&f.total_assets) / 10f64.powi(f.decimals as i32),
            total_assets_usd: usd(&f.total_assets, &f.asset),
            supply_apr_pct: num(&f.supply_rate) / 100.0,
            rewards_apr_pct: num(&f.rewards_rate) / 100.0,
            total_apr_pct: num(&f.total_rate) / 100.0,
        })
        .collect();

    let vaults = api
        .vaults
        .iter()
        .map(|v| {
            let t1 = v.vault_type == "1";
            VaultOut {
                id: num(&v.id) as u64,
                vault_type: num(&v.vault_type) as u8,
                address: v.address.to_lowercase(),
                supply: pair_label(&v.supply_token),
                borrow: pair_label(&v.borrow_token),
                supply_usd: if t1 { usd(&v.total_supply, &v.supply_token.token0) } else { None },
                borrow_usd: if t1 { usd(&v.total_borrow, &v.borrow_token.token0) } else { None },
                collateral_factor_pct: v.collateral_factor as f64 / 100.0,
                liquidation_threshold_pct: v.liquidation_threshold as f64 / 100.0,
                liquidation_max_limit_pct: v.liquidation_max_limit as f64 / 100.0,
                liquidation_penalty_pct: v.liquidation_penalty as f64 / 100.0,
                total_positions: num(&v.total_positions) as u64,
            }
        })
        .collect();

    let dexes = api
        .dexes
        .iter()
        .map(|d| DexOut {
            id: num(&d.id) as u64,
            address: d.address.to_lowercase(),
            pair: format!("{}/{}", d.token0.symbol.as_deref().unwrap_or("?"), d.token1.symbol.as_deref().unwrap_or("?")),
            // Les shares DEX ont 18 décimales.
            total_supply_shares: num(&d.total_supply_shares) / 1e18,
            total_borrow_shares: num(&d.total_borrow_shares) / 1e18,
            trading_apr_pct: d.apy.trading_apy.as_deref().map(|s| num(s) / 100.0),
        })
        .collect();

    let counts = CountsOut {
        api: EntityCounts {
            ftokens: Some(api.ftokens.len() as u64),
            vaults: Some(api.vaults.len() as u64),
            dexes: Some(api.dexes.len() as u64),
        },
        onchain: EntityCounts {
            ftokens: chain.counts.ftokens.map(|n| n as u64),
            vaults: chain.counts.vaults,
            dexes: chain.counts.dexes,
        },
        onchain_listed_tokens: chain.counts.listed_tokens,
    };

    let generated_at = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let snapshot = Snapshot {
        generated_at,
        chain_id: args.chain_id,
        block: chain.block,
        totals,
        counts,
        markets,
        ftokens,
        vaults,
        dexes,
    };

    let dir = args.out_dir.join(args.chain_id.to_string());
    std::fs::create_dir_all(&dir).with_context(|| format!("création de {}", dir.display()))?;
    let json = serde_json::to_string_pretty(&snapshot)?;
    std::fs::write(dir.join("latest.json"), &json)?;
    std::fs::write(dir.join(format!("snapshot-{generated_at}.json")), &json)?;

    let t = &snapshot.totals;
    eprintln!(
        "bloc {} — {} marchés, TVL {:.1} M$, emprunts {:.1} M$, revenu non collecté {:.0} $ → {}",
        snapshot.block,
        snapshot.markets.len(),
        t.supply_usd / 1e6,
        t.borrow_usd / 1e6,
        t.revenue_usd,
        dir.join("latest.json").display()
    );
    if t.markets_without_price > 0 {
        eprintln!("avertissement : {} marché(s) non nul(s) sans prix, exclus des totaux", t.markets_without_price);
    }
    Ok(())
}
