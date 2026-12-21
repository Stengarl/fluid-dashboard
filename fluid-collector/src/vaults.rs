//! Vault overview for the dashboard: size, limits, rates and carry, oracle divergence, position health,
//! exit liquidity of the collateral and net flows, written to `<out>/<chainId>/vaults.json`
//! (plus `vaults-history.json`, one row per UTC day, and `vaults-flows.json`, the LogOperate cache).
//!
//! Sources:
//! - **Vaults**: `VaultResolver.getVaultsEntireData()` (all vaults, the API hides some) for configs, totals,
//!   limits and on-chain rates; `DexResolver.getAllDexEntireDatas()` for the token composition of a DEX share.
//! - **Liquidity markets**: `LiquidityResolver.getAllOverallTokensData()` (utilization of each token).
//! - **Fluid API** (`/v2/borrowing/{chain}/vaults`): token prices, staking APR, DEX trading APR, Merkl rewards,
//!   oracle description, "pegged" flag. Vaults the API hides get on-chain rates only.
//! - **Positions**: `liquidations.json` (written by the `liquidations` command) gives every open position's
//!   LTV, used for concentration and debt close to the liquidation threshold.
//! - **Exit liquidity**: KyberSwap aggregator quotes (collateral → debt token) at a few USD sizes.
//! - **Flows**: vault `LogOperate` events over the last `FLOW_DAYS` days, aggregated per vault and UTC day.
//!   Liquidations do not emit `LogOperate`, so flows are user actions only.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use alloy::eips::BlockId;
use alloy::primitives::{Address, U256};
use alloy::providers::{DynProvider, Provider};
use alloy::sol_types::SolEvent;
use anyhow::{Context, Result};
use futures::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::liquidations::dex_abi::DexResolverJ;
use crate::liquidations::vault_abi::VaultResolverJ;
use crate::liquidations::{LiquidationsFile, chain_config, f, lc, llama_current, llama_id, scan_logs};
use crate::onchain::{self, NATIVE_TOKEN};

alloy::sol! {
    event LogOperate(address user_, uint256 nftId_, int256 colAmt_, int256 debtAmt_, address to_);
}

/// Days of LogOperate flows kept in the cache.
const FLOW_DAYS: u64 = 90;
const DAY: u64 = 86_400;
/// Sale sizes (USD) quoted on KyberSwap for the collateral of each vault pair.
const DEPTH_SIZES_USD: [f64; 5] = [100_000.0, 1_000_000.0, 5_000_000.0, 20_000_000.0, 50_000_000.0];
/// Only pairs whose vaults hold at least this much debt get depth quotes.
const DEPTH_MIN_DEBT_USD: f64 = 500_000.0;
/// Fluid "borrowLimit" and similar amounts: the same raw units as the side (token decimals, or 18 for DEX shares).
const SHARE_DECIMALS: i32 = 18;

// ---------- Output format (read by dashboard/vaults.html) ----------

#[derive(Serialize, Deserialize, Clone)]
pub struct TokenInfo {
    pub address: String,
    pub symbol: String,
    pub decimals: u8,
    pub price_usd: Option<f64>,
    pub logo_url: Option<String>,
    /// Native yield of the token (LST, yield-bearing stablecoin), from the Fluid API.
    pub staking_apr_pct: f64,
    /// Liquidity Layer market of the token.
    pub utilization_pct: Option<f64>,
    pub max_utilization_pct: Option<f64>,
    pub liquidity_supply_apr_pct: Option<f64>,
    pub liquidity_borrow_apr_pct: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Side {
    pub label: String,
    pub tokens: Vec<String>,
    pub smart: bool,
    /// Token amounts per DEX share (smart side only), aligned with `tokens`.
    pub per_share: Option<Vec<f64>>,
    /// USD value of one unit (token or DEX share).
    pub unit_usd: Option<f64>,
    /// Units (tokens, or DEX shares for a smart side).
    pub amount: f64,
    pub usd: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Rates {
    /// Lending (collateral) or borrow (debt) rate of the vault, magnifier included; weighted over the two
    /// tokens for a smart side.
    pub base_pct: f64,
    /// DEX trading APR of a smart side (earned on collateral, reduces the cost of debt).
    pub trading_pct: f64,
    /// Native yield of the token(s): earned on collateral, owed on debt (the debt grows with it).
    pub staking_pct: f64,
    /// Active Merkl rewards.
    pub rewards_pct: f64,
    /// Collateral: base + trading + staking + rewards. Debt: base − trading + staking − rewards.
    pub total_pct: f64,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Limits {
    /// Current (expanded) borrow limit, room left until it, and what can really be borrowed now
    /// (also capped by the Liquidity's available funds and max utilization). USD.
    pub borrow_limit_usd: Option<f64>,
    pub borrowable_until_limit_usd: Option<f64>,
    pub borrowable_usd: Option<f64>,
    /// Share of the current borrow limit in use, %.
    pub borrow_limit_use_pct: Option<f64>,
    /// Hard cap of the borrow limit (normal debt only) and its use, %.
    pub max_borrow_limit_usd: Option<f64>,
    pub max_borrow_limit_use_pct: Option<f64>,
    /// Base limit and expansion: the limit grows by `expand_pct` of the debt over `expand_duration_h` hours.
    pub base_borrow_limit_usd: Option<f64>,
    pub expand_pct: Option<f64>,
    pub expand_duration_h: Option<f64>,
    /// What binds new borrowing: "limit" (vault limit), "liquidity" (Liquidity Layer funds), "closed" (limit set
    /// to ~0, deprecated vault) or "none".
    pub binding: String,
    pub withdrawable_usd: Option<f64>,
    /// Share of the collateral that can be withdrawn right now, %.
    pub withdrawable_pct: Option<f64>,
    pub min_borrow_usd: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Health {
    pub positions_with_debt: u64,
    /// Debt of positions at or above the liquidation threshold (liquidatable now).
    pub liquidatable_debt_usd: f64,
    /// Debt of positions within 2, 5 and 10 LTV points of the liquidation threshold (liquidatable included).
    pub debt_within_2_usd: f64,
    pub debt_within_5_usd: f64,
    pub debt_within_10_usd: f64,
    /// Collateral of the positions within 10 points: what liquidators would have to sell.
    pub col_within_10_usd: f64,
    /// Share of the debt held by the largest position and the 10 largest, %.
    pub top1_share_pct: f64,
    pub top10_share_pct: f64,
    /// Debt-weighted average LTV of the positions, %.
    pub avg_ltv_pct: f64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct VaultRow {
    pub id: u64,
    pub address: String,
    pub vault_type: u8,
    /// Listed by the Fluid API (false = hidden or deprecated).
    pub listed: bool,
    /// Pair of correlated assets (Fluid API flag): a loop on such a vault lives on the carry.
    pub pegged: Option<bool>,
    pub collateral: Side,
    pub debt: Side,
    pub positions: u64,
    pub collateral_factor_pct: f64,
    pub liquidation_threshold_pct: f64,
    pub liquidation_max_limit_pct: f64,
    pub liquidation_penalty_pct: f64,
    pub withdrawal_gap_pct: f64,
    pub borrow_fee_pct: f64,
    /// Rate magnifiers (100 % = neutral): vault rate = Liquidity rate × magnifier.
    pub supply_magnifier_pct: f64,
    pub borrow_magnifier_pct: f64,
    pub col_rates: Rates,
    pub debt_rates: Rates,
    /// Collateral total APR − debt total APR.
    pub spread_pct: f64,
    /// Return on equity of a position looped up to the collateral factor: col + spread × CF / (1 − CF).
    pub max_loop_apy_pct: f64,
    pub limits: Limits,
    /// Highest Liquidity utilization (and its cap) among the debt tokens: near the cap, their lenders cannot withdraw.
    pub debt_utilization_pct: Option<f64>,
    pub debt_max_utilization_pct: Option<f64>,
    pub oracle: String,
    pub oracle_description: Option<String>,
    /// Oracle prices, debt units per collateral unit.
    pub oracle_price_operate: f64,
    pub oracle_price_liquidate: f64,
    /// Market price from USD prices (Fluid API / DefiLlama), debt units per collateral unit.
    pub market_price: Option<f64>,
    /// Oracle (operate) vs market, %: positive = the oracle values the collateral above the market.
    pub oracle_vs_market_pct: Option<f64>,
    /// Operate vs liquidate oracle price, %.
    pub operate_vs_liquidate_pct: f64,
    pub absorbed_col_usd: Option<f64>,
    pub absorbed_debt_usd: Option<f64>,
    /// Absorbed debt not covered by the absorbed collateral (USD, ≥ 0).
    pub bad_debt_usd: Option<f64>,
    pub health: Option<Health>,
    /// Exit liquidity: index into `depth` (normal collateral and normal debt only).
    pub depth: Option<usize>,
    /// Net user flows (deposits − withdrawals, borrows − repayments), USD at current prices.
    pub flows_7d: Flow,
    pub flows_30d: Flow,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct Flow {
    pub col_net_usd: f64,
    pub debt_net_usd: f64,
    pub ops: u64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct DepthPair {
    pub col_token: String,
    pub debt_token: String,
    pub label: String,
    /// `[size_usd, price_impact_pct]`, impact = 1 − out USD / in USD. Missing sizes = no route.
    pub quotes: Vec<(f64, f64)>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Change {
    pub ts: u64,
    pub block: u64,
    pub vault_id: u64,
    pub field: String,
    pub from: String,
    pub to: String,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Totals {
    pub vaults_onchain: usize,
    pub vaults_listed: usize,
    pub vaults_with_debt: usize,
    pub collateral_usd: f64,
    pub debt_usd: f64,
    pub positions: u64,
    pub liquidatable_debt_usd: f64,
    pub debt_within_5_usd: f64,
    pub bad_debt_usd: f64,
    pub flows_7d: Flow,
    pub flows_30d: Flow,
}

#[derive(Serialize, Deserialize)]
pub struct VaultsFile {
    pub generated_at: u64,
    pub chain_id: u64,
    pub block: u64,
    /// Block of the positions read from liquidations.json (None: file missing).
    pub positions_block: Option<u64>,
    pub flows_from_ts: u64,
    pub totals: Totals,
    pub tokens: BTreeMap<String, TokenInfo>,
    pub vaults: Vec<VaultRow>,
    pub depth: Vec<DepthPair>,
    /// Parameter changes seen between runs (newest first).
    pub changes: Vec<Change>,
    pub notes: Vec<String>,
}

/// One day of history: totals and, per vault id, `[collateral_usd, debt_usd, col_apr, debt_apr, borrow_limit_use_pct]`.
#[derive(Serialize, Deserialize, Clone)]
pub struct HistoryDay {
    pub date: String,
    pub ts: u64,
    pub block: u64,
    pub collateral_usd: f64,
    pub debt_usd: f64,
    pub vaults: BTreeMap<u64, (f64, f64, f64, f64, Option<f64>)>,
}

/// LogOperate cache: per vault id, per UTC day, `[col_in, col_out, debt_in, debt_out, ops]` in units.
#[derive(Serialize, Deserialize, Default)]
struct FlowsCache {
    scanned_to_block: u64,
    days: BTreeMap<u64, BTreeMap<u64, [f64; 5]>>,
}

// ---------- Helpers ----------

fn pct(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn sint(v: impl ToString) -> f64 {
    v.to_string().parse().unwrap_or(0.0)
}

fn jnum(v: &Value) -> f64 {
    match v {
        Value::String(s) => s.parse().unwrap_or(0.0),
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn date_of(ts: u64) -> String {
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = (ts / DAY) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

struct RawSide {
    tokens: Vec<Address>,
    smart: bool,
    dex: Address,
}

// ---------- Main entry ----------

pub async fn run(http: &reqwest::Client, provider: &DynProvider, chain_id: u64, logs_rpc: Option<String>, out_dir: &Path) -> Result<()> {
    let cfg = chain_config(chain_id)?;
    let res = onchain::resolvers(chain_id)?;
    let block = provider.get_block_number().await.context("eth_blockNumber")?;
    let at = BlockId::number(block);
    let generated_at = now();
    let dir = out_dir.join(chain_id.to_string());
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("vaults.json");
    let previous: Option<VaultsFile> =
        std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).filter(|p: &VaultsFile| p.chain_id == chain_id);

    // 1. On-chain state: vaults, DEX shares, Liquidity markets.
    eprintln!("[1/6] vaults, DEX and Liquidity data at block {block}…");
    let vault_res = VaultResolverJ::new(res.vault, provider);
    // In chunks: with ~190 vaults the single call exceeds the 50M eth_call gas cap of publicnode.
    let addrs_all = vault_res.getAllVaultsAddresses().block(at).call().await.context("VaultResolver.getAllVaultsAddresses")?;
    let mut all = Vec::new();
    for chunk in addrs_all.chunks(40) {
        let part = vault_res.getVaultsEntireData_0(chunk.to_vec()).block(at).call().await.context("VaultResolver.getVaultsEntireData")?;
        all.extend(part);
    }
    let dexes = DexResolverJ::new(res.dex, provider)
        .getAllDexEntireDatas()
        .block(at)
        .call()
        .await
        .context("DexResolver.getAllDexEntireDatas")?;
    // DEX address → (collateral reserves, debt reserves, total col shares, total debt shares); reserves in native decimals.
    let shares: HashMap<Address, ([f64; 2], [f64; 2], f64, f64)> = dexes
        .iter()
        .map(|d| {
            (
                d.dex,
                (
                    [f(d.colReserves.token0RealReserves), f(d.colReserves.token1RealReserves)],
                    [f(d.debtReserves.token0Debt), f(d.debtReserves.token1Debt)],
                    f(d.dexState.totalSupplyShares) / 1e18,
                    f(d.dexState.totalBorrowShares) / 1e18,
                ),
            )
        })
        .collect();
    let chain = onchain::fetch(provider, chain_id).await.context("Liquidity markets")?;
    let markets: HashMap<String, &onchain::OverallTokenData> = chain.markets.iter().map(|m| (lc(m.token), &m.data)).collect();

    // 2. Fluid API.
    eprintln!("[2/6] Fluid API…");
    let api: Vec<Value> = http
        .get(format!("https://api.fluid.instadapp.io/v2/borrowing/{chain_id}/vaults"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .context("Fluid API borrowing/vaults")?;
    let api_by_addr: HashMap<String, &Value> = api.iter().filter_map(|v| Some((v["address"].as_str()?.to_lowercase(), v))).collect();
    let mut api_tokens: HashMap<String, &Value> = HashMap::new();
    for v in &api {
        for s in ["supplyToken", "borrowToken"] {
            for t in ["token0", "token1"] {
                let tok = &v[s][t];
                if let Some(a) = tok["address"].as_str() {
                    if tok["price"].is_string() {
                        api_tokens.entry(a.to_lowercase()).or_insert(tok);
                    }
                }
            }
        }
    }

    let side = |smart: bool, t0: Address, t1: Address, dex: Address| RawSide {
        tokens: if smart || t1 != Address::ZERO { vec![t0, t1] } else { vec![t0] },
        smart,
        dex,
    };
    struct Raw<'a> {
        v: &'a vault_abi_types::VaultEntireData,
        col: RawSide,
        debt: RawSide,
    }
    let mut raws: Vec<Raw> = all
        .iter()
        .map(|v| {
            let c = &v.constantVariables;
            Raw {
                v,
                col: side(v.isSmartCol, c.supplyToken.token0, c.supplyToken.token1, c.supply),
                debt: side(v.isSmartDebt, c.borrowToken.token0, c.borrowToken.token1, c.borrow),
            }
        })
        .collect();
    raws.sort_by_key(|r| r.v.constantVariables.vaultId.saturating_to::<u64>());

    // Token metadata: API, else ERC-20 + DefiLlama.
    let mut token_set: Vec<Address> = raws.iter().flat_map(|r| r.col.tokens.iter().chain(&r.debt.tokens).copied()).collect();
    token_set.sort();
    token_set.dedup();
    let mut tokens: BTreeMap<String, TokenInfo> = BTreeMap::new();
    for t in token_set {
        let key = lc(t);
        let a = api_tokens.get(&key);
        let (symbol, decimals) = match a.and_then(|a| Some((a["symbol"].as_str()?.to_string(), a["decimals"].as_u64()? as u8))) {
            Some(sd) => sd,
            None if t == NATIVE_TOKEN => (cfg.native_symbol.to_string(), 18),
            None => onchain::erc20_meta(provider, t).await.unwrap_or_else(|| ("?".into(), 18)),
        };
        let m = markets.get(&key);
        tokens.insert(
            key.clone(),
            TokenInfo {
                address: key,
                symbol,
                decimals,
                price_usd: a.and_then(|a| a["price"].as_str()?.parse().ok()),
                logo_url: a.and_then(|a| a["logoUrl"].as_str().map(str::to_owned)),
                staking_apr_pct: a.map(|a| jnum(&a["stakingApr"]) / 100.0).unwrap_or(0.0),
                utilization_pct: m.map(|d| onchain::bps_to_pct(d.lastStoredUtilization)),
                max_utilization_pct: m.map(|d| onchain::bps_to_pct(d.maxUtilization)),
                liquidity_supply_apr_pct: m.map(|d| onchain::bps_to_pct(d.supplyRate)),
                liquidity_borrow_apr_pct: m.map(|d| onchain::bps_to_pct(d.borrowRate)),
            },
        );
    }
    let missing: Vec<String> = tokens.values().filter(|t| t.price_usd.is_none()).map(|t| t.address.clone()).collect();
    if !missing.is_empty() {
        let ids: Vec<String> = missing.iter().map(|a| llama_id(&cfg, a)).collect();
        if let Ok(prices) = llama_current(http, &ids).await {
            for (addr, id) in missing.iter().zip(&ids) {
                if let Some(p) = prices.get(id) {
                    tokens.get_mut(addr).unwrap().price_usd = Some(*p);
                }
            }
        }
    }

    // 3. Positions (liquidations.json).
    eprintln!("[3/6] positions from liquidations.json…");
    let liq: Option<LiquidationsFile> = std::fs::read_to_string(dir.join("liquidations.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|l: &LiquidationsFile| l.chain_id == chain_id);
    let mut positions_by_vault: HashMap<u64, Vec<(f64, f64, f64)>> = HashMap::new();
    if let Some(l) = &liq {
        for &(id, ltv, debt, col) in &l.positions {
            positions_by_vault.entry(id).or_default().push((ltv, debt, col));
        }
    } else {
        eprintln!("      liquidations.json missing: run `liquidations` first for position health");
    }

    // Build the rows (flows and depth are filled in below).
    let dec = |t: &Address| tokens.get(&lc(*t)).map(|x| x.decimals as i32).unwrap_or(18);
    let price = |t: &Address| tokens.get(&lc(*t)).and_then(|x| x.price_usd);
    let side_decimals = |s: &RawSide| if s.smart { SHARE_DECIMALS } else { dec(&s.tokens[0]) };
    let build_side = |s: &RawSide, col: bool, raw_amount: f64| -> Side {
        let per_share = s.smart.then(|| {
            let Some((cr, dr, ts, tb)) = shares.get(&s.dex) else { return vec![] };
            let (r, total) = if col { (cr, *ts) } else { (dr, *tb) };
            if total <= 0.0 {
                return vec![];
            }
            (0..2).map(|i| r[i] / 10f64.powi(dec(&s.tokens[i])) / total).collect()
        });
        let unit_usd = match &per_share {
            Some(ps) if ps.len() == 2 => price(&s.tokens[0]).zip(price(&s.tokens[1])).map(|(a, b)| ps[0] * a + ps[1] * b),
            Some(_) => None,
            None => price(&s.tokens[0]),
        };
        let amount = raw_amount / 10f64.powi(side_decimals(s));
        let label = s.tokens.iter().map(|t| tokens.get(&lc(*t)).map(|x| x.symbol.clone()).unwrap_or("?".into())).collect::<Vec<_>>().join("/");
        Side {
            label,
            tokens: s.tokens.iter().map(|t| lc(*t)).collect(),
            smart: s.smart,
            per_share,
            unit_usd,
            amount,
            usd: unit_usd.map(|p| p * amount),
        }
    };
    // USD weights of the two tokens of a smart side (equal weights when unknown).
    let weights = |s: &Side| -> Vec<f64> {
        match &s.per_share {
            Some(ps) if ps.len() == 2 => {
                let vals: Vec<f64> = (0..2).map(|i| ps[i] * tokens.get(&s.tokens[i]).and_then(|t| t.price_usd).unwrap_or(0.0)).collect();
                let sum = vals[0] + vals[1];
                if sum > 0.0 { vals.iter().map(|v| v / sum).collect() } else { vec![0.5, 0.5] }
            }
            _ => vec![1.0],
        }
    };

    let now_ms = (generated_at * 1000) as f64;
    let mut rows = Vec::new();
    for r in &raws {
        let v = r.v;
        let tsb = &v.totalSupplyAndBorrow;
        let collateral = build_side(&r.col, true, f(tsb.totalSupplyVault));
        let debt = build_side(&r.debt, false, f(tsb.totalBorrowVault));
        let addr = lc(v.vault);
        let a = api_by_addr.get(&addr).copied();
        let ep = &v.exchangePricesAndRates;

        // Rates. Normal side: the vault rate (magnifier included). Smart side: Liquidity rates of the two
        // tokens weighted by the share composition, plus the API trading APR.
        let rewards = |kind: &str| -> f64 {
            a.and_then(|a| a["rewards"].as_array())
                .map(|rs| {
                    rs.iter()
                        .filter(|x| x["type"].as_str() == Some(kind) && jnum(&x["endTime"]) > now_ms)
                        .map(|x| jnum(&x["rate"]) / 100.0)
                        .sum()
                })
                .unwrap_or(0.0)
        };
        let staking = |s: &Side| -> f64 {
            weights(s).iter().zip(&s.tokens).map(|(w, t)| w * tokens.get(t).map(|x| x.staking_apr_pct).unwrap_or(0.0)).sum()
        };
        let liq_rate = |s: &Side, supply: bool| -> f64 {
            weights(s)
                .iter()
                .zip(&s.tokens)
                .map(|(w, t)| {
                    let m = tokens.get(t);
                    w * if supply { m.and_then(|x| x.liquidity_supply_apr_pct) } else { m.and_then(|x| x.liquidity_borrow_apr_pct) }.unwrap_or(0.0)
                })
                .sum()
        };
        let trading = |key: &str| a.map(|a| jnum(&a[key]["dex"]["trading"]) / 100.0).unwrap_or(0.0);
        let mut col_rates = Rates {
            base_pct: if collateral.smart { liq_rate(&collateral, true) } else { sint(ep.supplyRateVault) / 100.0 },
            trading_pct: if collateral.smart { trading("supplyRate") } else { 0.0 },
            staking_pct: staking(&collateral),
            rewards_pct: rewards("supply"),
            total_pct: 0.0,
        };
        col_rates.total_pct = col_rates.base_pct + col_rates.trading_pct + col_rates.staking_pct + col_rates.rewards_pct;
        let mut debt_rates = Rates {
            base_pct: if debt.smart { liq_rate(&debt, false) } else { sint(ep.borrowRateVault) / 100.0 },
            trading_pct: if debt.smart { trading("borrowRate") } else { 0.0 },
            staking_pct: staking(&debt),
            rewards_pct: rewards("borrow"),
            total_pct: 0.0,
        };
        debt_rates.total_pct = debt_rates.base_pct - debt_rates.trading_pct + debt_rates.staking_pct - debt_rates.rewards_pct;
        let cf = v.configs.collateralFactor as f64 / 100.0;
        let spread = col_rates.total_pct - debt_rates.total_pct;
        let max_loop = if cf < 100.0 { col_rates.total_pct + spread * (cf / 100.0) / (1.0 - cf / 100.0) } else { f64::NAN };

        // Limits (side units: tokens, or DEX shares for smart debt / collateral).
        let l = &v.limitsAndAvailability;
        let debt_unit = |raw: U256| -> Option<f64> { debt.unit_usd.map(|p| f(raw) / 10f64.powi(side_decimals(&r.debt)) * p) };
        let col_unit = |raw: U256| -> Option<f64> { collateral.unit_usd.map(|p| f(raw) / 10f64.powi(side_decimals(&r.col)) * p) };
        let borrow_limit = f(l.borrowLimit);
        let until = f(l.borrowableUntilLimit);
        let borrowable = f(l.borrowable);
        let ub = &v.liquidityUserBorrowData;
        let normal_debt = !debt.smart;
        let max_bl = f(ub.maxBorrowLimit);
        // A vault whose borrow limit was set to (almost) nothing is closed to new borrowing (deprecated vaults).
        let closed = debt.amount > 0.0 && debt_unit(l.borrowLimit).is_some_and(|u| u < 1.0);
        let max_bl_usd = debt_unit(ub.maxBorrowLimit).unwrap_or(0.0);
        let limits = Limits {
            borrow_limit_usd: debt_unit(l.borrowLimit),
            borrowable_until_limit_usd: debt_unit(l.borrowableUntilLimit),
            borrowable_usd: debt_unit(l.borrowable),
            borrow_limit_use_pct: if closed { Some(100.0) } else { (borrow_limit > 0.0).then(|| pct((borrow_limit - until).max(0.0) / borrow_limit * 100.0)) },
            max_borrow_limit_usd: (normal_debt && max_bl > 0.0).then(|| debt_unit(ub.maxBorrowLimit)).flatten(),
            max_borrow_limit_use_pct: (normal_debt && max_bl > 0.0 && max_bl_usd >= 1.0).then(|| pct(f(ub.borrow) / max_bl * 100.0)),
            base_borrow_limit_usd: normal_debt.then(|| debt_unit(ub.baseBorrowLimit)).flatten(),
            expand_pct: normal_debt.then(|| ub.expandPercent.saturating_to::<u64>() as f64 / 100.0),
            expand_duration_h: normal_debt.then(|| ub.expandDuration.saturating_to::<u64>() as f64 / 3600.0),
            binding: if closed {
                "closed".into()
            } else if borrowable + 1.0 < until {
                "liquidity".into()
            } else if borrow_limit > 0.0 && until <= borrow_limit * 0.02 {
                "limit".into()
            } else {
                "none".into()
            },
            withdrawable_usd: col_unit(l.withdrawable),
            withdrawable_pct: (collateral.amount > 0.0)
                .then(|| pct((f(l.withdrawable) / 10f64.powi(side_decimals(&r.col)) / collateral.amount * 100.0).min(100.0))),
            min_borrow_usd: debt_unit(l.minimumBorrowing),
        };
        let debt_util = debt.tokens.iter().filter_map(|t| tokens.get(t)?.utilization_pct.map(|u| (u, tokens[t].max_utilization_pct))).max_by(|a, b| a.0.total_cmp(&b.0));

        // Oracle.
        let price_scale = 10f64.powi(side_decimals(&r.col) - side_decimals(&r.debt));
        let op = f(v.configs.oraclePriceOperate) / 1e27 * price_scale;
        let lq = f(v.configs.oraclePriceLiquidate) / 1e27 * price_scale;
        let market = collateral.unit_usd.zip(debt.unit_usd).filter(|(_, d)| *d > 0.0).map(|(c, d)| c / d);
        let absorbed_col_usd = collateral.unit_usd.map(|p| p * f(tsb.absorbedSupply) / 10f64.powi(side_decimals(&r.col)));
        let absorbed_debt_usd = debt.unit_usd.map(|p| p * f(tsb.absorbedBorrow) / 10f64.powi(side_decimals(&r.debt)));
        let lt = v.configs.liquidationThreshold as f64 / 100.0;
        let id: u64 = v.constantVariables.vaultId.saturating_to();

        // Health.
        let health = liq.as_ref().map(|_| {
            let mut ps = positions_by_vault.get(&id).cloned().unwrap_or_default();
            ps.retain(|p| p.1 > 0.0 && p.0.is_finite());
            let total: f64 = ps.iter().map(|p| p.1).sum();
            ps.sort_by(|a, b| b.1.total_cmp(&a.1));
            let sum_if = |gap: f64| ps.iter().filter(|p| p.0 >= lt - gap).map(|p| p.1).sum::<f64>();
            let share = |n: usize| if total > 0.0 { pct(ps.iter().take(n).map(|p| p.1).sum::<f64>() / total * 100.0) } else { 0.0 };
            Health {
                positions_with_debt: ps.len() as u64,
                liquidatable_debt_usd: sum_if(0.0),
                debt_within_2_usd: sum_if(2.0),
                debt_within_5_usd: sum_if(5.0),
                debt_within_10_usd: sum_if(10.0),
                col_within_10_usd: ps.iter().filter(|p| p.0 >= lt - 10.0).map(|p| p.2).sum(),
                top1_share_pct: share(1),
                top10_share_pct: share(10),
                avg_ltv_pct: if total > 0.0 { pct(ps.iter().map(|p| p.0 * p.1).sum::<f64>() / total) } else { 0.0 },
            }
        });

        rows.push(VaultRow {
            id,
            address: addr,
            vault_type: (v.constantVariables.vaultType.saturating_to::<u64>() / 10_000).max(1) as u8,
            listed: a.is_some(),
            pegged: a.and_then(|a| a["metadata"]["pegged"].as_bool()),
            positions: v.vaultState.totalPositions.saturating_to(),
            collateral_factor_pct: cf,
            liquidation_threshold_pct: lt,
            liquidation_max_limit_pct: v.configs.liquidationMaxLimit as f64 / 100.0,
            liquidation_penalty_pct: v.configs.liquidationPenalty as f64 / 100.0,
            withdrawal_gap_pct: v.configs.withdrawalGap as f64 / 100.0,
            borrow_fee_pct: v.configs.borrowFee as f64 / 100.0,
            supply_magnifier_pct: v.configs.supplyRateMagnifier as f64 / 100.0,
            borrow_magnifier_pct: v.configs.borrowRateMagnifier as f64 / 100.0,
            spread_pct: pct(spread),
            max_loop_apy_pct: pct(max_loop),
            col_rates,
            debt_rates,
            limits,
            debt_utilization_pct: debt_util.map(|d| d.0),
            debt_max_utilization_pct: debt_util.and_then(|d| d.1),
            oracle: lc(v.configs.oracle),
            oracle_description: a.and_then(|a| a["oracleDescription"].as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            oracle_price_operate: op,
            oracle_price_liquidate: lq,
            market_price: market,
            oracle_vs_market_pct: market.filter(|m| *m > 0.0 && op > 0.0).map(|m| (op / m - 1.0) * 100.0),
            operate_vs_liquidate_pct: if lq > 0.0 { (op / lq - 1.0) * 100.0 } else { 0.0 },
            bad_debt_usd: absorbed_col_usd.zip(absorbed_debt_usd).map(|(c, d)| (d - c).max(0.0)),
            absorbed_col_usd,
            absorbed_debt_usd,
            health,
            depth: None,
            flows_7d: Flow::default(),
            flows_30d: Flow::default(),
            collateral,
            debt,
        });
    }

    // 4. Exit liquidity: KyberSwap quotes collateral → debt for pairs with enough debt.
    eprintln!("[4/6] exit liquidity (KyberSwap quotes)…");
    let mut pair_debt: HashMap<(String, String), f64> = HashMap::new();
    for r in rows.iter().filter(|r| !r.collateral.smart && !r.debt.smart) {
        *pair_debt.entry((r.collateral.tokens[0].clone(), r.debt.tokens[0].clone())).or_default() += r.debt.usd.unwrap_or(0.0);
    }
    let mut pairs: Vec<(String, String)> = pair_debt.iter().filter(|(_, d)| **d >= DEPTH_MIN_DEBT_USD).map(|(k, _)| k.clone()).collect();
    pairs.sort();
    let depth: Vec<DepthPair> = stream::iter(pairs.iter().cloned())
        .map(|(c, d)| {
            let tokens = &tokens;
            async move {
                let (ct, dt) = (&tokens[&c], &tokens[&d]);
                let mut quotes = Vec::new();
                if let Some(p) = ct.price_usd.filter(|p| *p > 0.0) {
                    for size in DEPTH_SIZES_USD {
                        match kyber_impact(http, chain_id, &c, &d, size / p, ct.decimals).await {
                            Some(impact) => quotes.push((size, pct(impact))),
                            None => break,
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    }
                }
                DepthPair { label: format!("{} → {}", ct.symbol, dt.symbol), col_token: c, debt_token: d, quotes }
            }
        })
        .buffer_unordered(2)
        .collect()
        .await;
    let depth_idx: HashMap<(String, String), usize> = depth.iter().enumerate().map(|(i, p)| ((p.col_token.clone(), p.debt_token.clone()), i)).collect();
    for r in rows.iter_mut().filter(|r| !r.collateral.smart && !r.debt.smart) {
        r.depth = depth_idx.get(&(r.collateral.tokens[0].clone(), r.debt.tokens[0].clone())).copied();
    }

    // 5. Flows: LogOperate over the last FLOW_DAYS days (incremental cache).
    let flows_path = dir.join("vaults-flows.json");
    let mut cache: FlowsCache = std::fs::read_to_string(&flows_path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let window_start = block.saturating_sub(cfg.blocks_in(FLOW_DAYS * DAY));
    let from = if cache.scanned_to_block >= window_start { cache.scanned_to_block + 1 } else { window_start };
    let logs_rpc = logs_rpc.or(cfg.default_logs_rpc.map(str::to_owned)).context("no log RPC: pass --logs-rpc")?;
    eprintln!("[5/6] LogOperate, blocks {from}..={block} via {logs_rpc}…");
    let logs_provider = onchain::connect(&logs_rpc)?;
    let head_ts = provider.get_block_by_number(block.into()).await?.context("head block")?.header.timestamp;
    let addr_to_row: HashMap<Address, usize> = raws.iter().enumerate().map(|(i, r)| (r.v.vault, i)).collect();
    let addrs: Vec<Address> = raws.iter().map(|r| r.v.vault).collect();
    let logs = scan_logs(&logs_provider, &addrs, &[LogOperate::SIGNATURE_HASH], from, block, cfg.logs_chunk).await?;
    let mut decoded = 0usize;
    let mut ts_cache: HashMap<u64, u64> = HashMap::new();
    for log in &logs {
        let Some(&i) = addr_to_row.get(&log.address()) else { continue };
        let Ok(e) = LogOperate::decode_log_data(log.data()) else { continue };
        let n = log.block_number.unwrap_or(block);
        // Block timestamp: from the log when the RPC gives it, else average block times back from the head.
        let ts = match crate::liquidations::log_ts(log) {
            Some(t) => t,
            None => crate::liquidations::interp_ts(&logs_provider, &mut ts_cache, n).await?,
        };
        let (cd, dd) = (side_decimals(&raws[i].col), side_decimals(&raws[i].debt));
        let col = sint(e.colAmt_) / 10f64.powi(cd);
        let debt = sint(e.debtAmt_) / 10f64.powi(dd);
        // Guard against sentinel values (max withdraw / payback) if an event ever carries one.
        if col.abs() > 1e15 || debt.abs() > 1e15 {
            continue;
        }
        let day = cache.days.entry(rows[i].id).or_default().entry(ts / DAY).or_default();
        if col >= 0.0 { day[0] += col } else { day[1] -= col }
        if debt >= 0.0 { day[2] += debt } else { day[3] -= debt }
        day[4] += 1.0;
        decoded += 1;
    }
    eprintln!("      {decoded} LogOperate events");
    cache.scanned_to_block = block;
    let first_day = head_ts / DAY - FLOW_DAYS;
    for days in cache.days.values_mut() {
        days.retain(|d, _| *d >= first_day);
    }
    std::fs::write(&flows_path, serde_json::to_string(&cache)?)?;
    let flows_from_ts = if from == window_start { head_ts.saturating_sub(FLOW_DAYS * DAY) } else { previous.as_ref().map(|p| p.flows_from_ts).unwrap_or(window_start) };
    let today = head_ts / DAY;
    for r in rows.iter_mut() {
        let Some(days) = cache.days.get(&r.id) else { continue };
        let sum = |n: u64| -> Flow {
            let mut fl = Flow::default();
            for (_, x) in days.range(today + 1 - n..) {
                fl.col_net_usd += (x[0] - x[1]) * r.collateral.unit_usd.unwrap_or(0.0);
                fl.debt_net_usd += (x[2] - x[3]) * r.debt.unit_usd.unwrap_or(0.0);
                fl.ops += x[4] as u64;
            }
            fl
        };
        r.flows_7d = sum(7);
        r.flows_30d = sum(30);
    }

    // 6. Totals, changes, history.
    eprintln!("[6/6] totals, parameter changes and history…");
    let mut totals = Totals { vaults_onchain: rows.len(), ..Default::default() };
    for r in &rows {
        totals.vaults_listed += r.listed as usize;
        totals.vaults_with_debt += (r.debt.amount > 0.0) as usize;
        totals.collateral_usd += r.collateral.usd.unwrap_or(0.0);
        totals.debt_usd += r.debt.usd.unwrap_or(0.0);
        totals.positions += r.positions;
        totals.bad_debt_usd += r.bad_debt_usd.unwrap_or(0.0);
        if let Some(h) = &r.health {
            totals.liquidatable_debt_usd += h.liquidatable_debt_usd;
            totals.debt_within_5_usd += h.debt_within_5_usd;
        }
        for (t, fl) in [(&mut totals.flows_7d, &r.flows_7d), (&mut totals.flows_30d, &r.flows_30d)] {
            t.col_net_usd += fl.col_net_usd;
            t.debt_net_usd += fl.debt_net_usd;
            t.ops += fl.ops;
        }
    }

    let mut changes = previous.as_ref().map(|p| p.changes.clone()).unwrap_or_default();
    if let Some(p) = &previous {
        let old: HashMap<u64, &VaultRow> = p.vaults.iter().map(|v| (v.id, v)).collect();
        let mut new_changes = Vec::new();
        for r in &rows {
            let Some(o) = old.get(&r.id) else {
                new_changes.push(Change { ts: generated_at, block, vault_id: r.id, field: "new vault".into(), from: String::new(), to: format!("{} / {}", r.collateral.label, r.debt.label) });
                continue;
            };
            let num_fields: [(&str, f64, f64); 8] = [
                ("collateral factor %", o.collateral_factor_pct, r.collateral_factor_pct),
                ("liquidation threshold %", o.liquidation_threshold_pct, r.liquidation_threshold_pct),
                ("liquidation max limit %", o.liquidation_max_limit_pct, r.liquidation_max_limit_pct),
                ("liquidation penalty %", o.liquidation_penalty_pct, r.liquidation_penalty_pct),
                ("withdrawal gap %", o.withdrawal_gap_pct, r.withdrawal_gap_pct),
                ("borrow fee %", o.borrow_fee_pct, r.borrow_fee_pct),
                ("supply magnifier %", o.supply_magnifier_pct, r.supply_magnifier_pct),
                ("borrow magnifier %", o.borrow_magnifier_pct, r.borrow_magnifier_pct),
            ];
            for (field, a, b) in num_fields {
                if (a - b).abs() > 1e-9 {
                    new_changes.push(Change { ts: generated_at, block, vault_id: r.id, field: field.into(), from: format!("{a}"), to: format!("{b}") });
                }
            }
            if o.oracle != r.oracle {
                new_changes.push(Change { ts: generated_at, block, vault_id: r.id, field: "oracle".into(), from: o.oracle.clone(), to: r.oracle.clone() });
            }
            if o.listed != r.listed {
                new_changes.push(Change { ts: generated_at, block, vault_id: r.id, field: "listed in API".into(), from: o.listed.to_string(), to: r.listed.to_string() });
            }
            // Hard borrow cap: report moves of more than 1 %.
            if let (Some(a), Some(b)) = (o.limits.max_borrow_limit_usd, r.limits.max_borrow_limit_usd) {
                let (ua, ub) = (a / o.debt.unit_usd.unwrap_or(1.0), b / r.debt.unit_usd.unwrap_or(1.0));
                if ua > 0.0 && ((ub / ua) - 1.0).abs() > 0.01 {
                    new_changes.push(Change { ts: generated_at, block, vault_id: r.id, field: "max borrow limit (units)".into(), from: format!("{ua:.0}"), to: format!("{ub:.0}") });
                }
            }
        }
        new_changes.extend(changes);
        changes = new_changes;
    }

    let hist_path = dir.join("vaults-history.json");
    let mut history: Vec<HistoryDay> = std::fs::read_to_string(&hist_path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
    let date = date_of(head_ts);
    history.retain(|d| d.date != date);
    history.push(HistoryDay {
        date,
        ts: head_ts,
        block,
        collateral_usd: totals.collateral_usd,
        debt_usd: totals.debt_usd,
        vaults: rows
            .iter()
            .filter(|r| r.collateral.amount > 0.0)
            .map(|r| (r.id, (r.collateral.usd.unwrap_or(0.0), r.debt.usd.unwrap_or(0.0), r.col_rates.total_pct, r.debt_rates.total_pct, r.limits.borrow_limit_use_pct)))
            .collect(),
    });
    history.sort_by_key(|d| d.ts);
    std::fs::write(&hist_path, serde_json::to_string(&history)?)?;

    let notes = vec![
        "All vaults come from VaultResolver.getVaultsEntireData, including those the Fluid API hides (listed = false). Smart sides count DEX shares, valued with the current token composition of a share.".into(),
        "Rates: a normal side uses the vault rate (Liquidity rate × magnifier); a smart side uses the Liquidity rates of its two tokens weighted by the share composition, plus the DEX trading APR from the API. Staking APR is earned on collateral and owed on debt. Merkl rewards come from the API. Vaults the API hides get no trading APR and no rewards.".into(),
        "Max loop APY assumes a position looped up to the collateral factor and constant rates; it only makes sense for pegged pairs.".into(),
        "Health uses the positions of liquidations.json (run `liquidations` first); its block is positions_block.".into(),
        "Exit liquidity: KyberSwap aggregator quotes for selling the collateral token into the debt token, impact = 1 − USD out / USD in. Pairs with a smart side are not quoted.".into(),
        "Flows: vault LogOperate events (user deposits, withdrawals, borrows, repayments; liquidations excluded), valued at current prices.".into(),
        "Parameter changes are detected between runs of this command, so the log starts with the first run.".into(),
    ];

    let file = VaultsFile {
        generated_at,
        chain_id,
        block,
        positions_block: liq.as_ref().map(|l| l.block),
        flows_from_ts,
        totals,
        tokens,
        vaults: rows,
        depth,
        changes,
        notes,
    };
    std::fs::write(&path, serde_json::to_string(&file)?)?;
    let t = &file.totals;
    eprintln!(
        "block {block}: {} vaults ({} listed), collateral {:.0} M$, debt {:.0} M$, {} depth pairs, {} changes → {}",
        t.vaults_onchain,
        t.vaults_listed,
        t.collateral_usd / 1e6,
        t.debt_usd / 1e6,
        file.depth.len(),
        file.changes.len(),
        path.display()
    );
    Ok(())
}

// Alias for the JSON-ABI struct type (one namespace per ABI module).
mod vault_abi_types {
    pub use crate::liquidations::vault_abi::Structs::VaultEntireData;
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KyberSummary {
    amount_in_usd: String,
    amount_out_usd: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct KyberData {
    route_summary: KyberSummary,
}
#[derive(Deserialize)]
struct KyberResponse {
    data: Option<KyberData>,
}

/// Price impact (%) of selling `amount` collateral tokens for the debt token, from the KyberSwap aggregator.
async fn kyber_impact(http: &reqwest::Client, chain_id: u64, token_in: &str, token_out: &str, amount: f64, decimals: u8) -> Option<f64> {
    let chain = match chain_id {
        1 => "ethereum",
        42161 => "arbitrum",
        8453 => "base",
        137 => "polygon",
        56 => "bsc",
        _ => return None,
    };
    let raw = format!("{:.0}", amount * 10f64.powi(decimals as i32));
    let url = format!("https://aggregator-api.kyberswap.com/{chain}/api/v1/routes?tokenIn={token_in}&tokenOut={token_out}&amountIn={raw}");
    for attempt in 0..3 {
        let resp = http.get(&url).header("x-client-id", "fluid-dashboard").send().await;
        if let Ok(r) = resp {
            if r.status().as_u16() == 429 {
                tokio::time::sleep(std::time::Duration::from_secs(2 << attempt)).await;
                continue;
            }
            let body: KyberResponse = r.json().await.ok()?;
            let s = body.data?.route_summary;
            let (i, o): (f64, f64) = (s.amount_in_usd.parse().ok()?, s.amount_out_usd.parse().ok()?);
            return (i > 0.0).then(|| ((1.0 - o / i) * 100.0).max(0.0));
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    None
}
