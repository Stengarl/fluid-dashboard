//! DEX (poolT1) data for the dashboard, written to `<out>/<chainId>/dex.json` (current state) and
//! `<out>/<chainId>/dex-history.json` (daily swap volume), read by `dashboard/dex.html`.
//!
//! Sources:
//! - **Pools**: `DexResolver.getAllDexEntireDatas()` (all DEXes, including those the API hides): configs (fee,
//!   revenue cut, ranges, shift thresholds, center price bounds, share caps, utilization limits), prices (`pex`,
//!   1e27 precision, token1 per token0 in token units), collateral and debt reserves (real and imaginary, native
//!   token decimals), state (shares, pause, shifts in progress) and the DEX's Liquidity Layer positions and limits.
//! - **Vaults on each DEX**: `VaultResolver.getVaultsEntireData()`: smart collateral / smart debt vaults and their
//!   share totals.
//! - **Trading APR and USD prices**: Fluid API (`/v2/{chainId}/dexes`), DefiLlama for tokens without an API price.
//! - **Volume history**: `Swap(bool swap0to1, uint256 amountIn, uint256 amountOut, address to)` and
//!   `LogArbitrage(int256 routing, uint256 amtOut)` on every DEX, via `eth_getLogs`, aggregated per UTC day.
//!   The scan is incremental and saved every segment. USD prices: DefiLlama at noon UTC of each day.
//!   Fees are an estimate: volume × the **current** fee (some pools have a dynamic fee; the event has no fee).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use alloy::eips::BlockId;
use alloy::primitives::{Address, U256};
use alloy::providers::DynProvider;
use alloy::sol_types::SolEvent;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::api;
use crate::liquidations::dex_abi::DexResolverJ;
use crate::liquidations::vault_abi::VaultResolverJ;
use crate::liquidations::{block_timestamp, chain_config, f, lc, llama_current, llama_historical, llama_id, scan_logs};
use crate::onchain::{self, NATIVE_TOKEN};

alloy::sol! {
    event Swap(bool swap0to1, uint256 amountIn, uint256 amountOut, address to);
    event LogArbitrage(int256 routing, uint256 amtOut);
}

/// Seconds of chain time per checkpoint of the history scan (500 000 Ethereum blocks, about 69 days).
/// The first block scanned is `ChainConfig::dex_start_block` (Ethereum: the first DEX, wstETH/ETH, was
/// deployed between blocks 21.0M and 21.2M, November 2024).
const SEGMENT_SECS: u64 = 6_000_000;
/// 1e27: precision of DEX prices.
const PRICE_PRECISION: f64 = 1e27;

// ---------- Output format (read by dashboard/dex.html) ----------

#[derive(Serialize, Deserialize, Clone)]
pub struct TokenOut {
    pub address: String,
    pub symbol: String,
    pub decimals: u8,
    pub price_usd: Option<f64>,
    pub logo_url: Option<String>,
}

/// A shift of the range or of the thresholds in progress: the values move linearly from `old_*` to the
/// configured ones between `start` and `start + duration_s`.
#[derive(Serialize)]
pub struct ShiftOut {
    pub old_upper_pct: f64,
    pub old_lower_pct: f64,
    pub duration_s: u64,
    pub start: u64,
}

#[derive(Serialize)]
pub struct CenterShiftOut {
    pub shift_pct: f64,
    pub duration_s: u64,
    pub start: u64,
}

#[derive(Serialize)]
pub struct ShiftsOut {
    pub range: Option<ShiftOut>,
    pub threshold: Option<ShiftOut>,
    pub center_price: Option<CenterShiftOut>,
}

/// Collateral side (smart collateral): token units.
#[derive(Serialize)]
pub struct ColOut {
    pub real: [f64; 2],
    pub imaginary: [f64; 2],
    pub total_shares: f64,
    pub max_shares: f64,
    pub per_share: [f64; 2],
}

/// Debt side (smart debt): token units. `real` is what the debt pool can still lend out in a swap.
#[derive(Serialize)]
pub struct DebtOut {
    pub debt: [f64; 2],
    pub real: [f64; 2],
    pub imaginary: [f64; 2],
    pub total_shares: f64,
    pub max_shares: f64,
    pub per_share: [f64; 2],
}

/// One token of the DEX in the Liquidity Layer: the market and the DEX's own position and limits (token units).
#[derive(Serialize)]
pub struct TokenLiquidityOut {
    pub supply_apr_pct: f64,
    pub borrow_apr_pct: f64,
    pub utilization_pct: f64,
    pub max_utilization_pct: f64,
    pub market_supply: f64,
    pub market_borrow: f64,
    /// DEX supply position (collateral side) and its withdrawal limit.
    pub dex_supply: f64,
    pub withdrawal_limit: f64,
    pub withdrawable: f64,
    /// DEX borrow position (debt side) and its borrow limits.
    pub dex_borrow: f64,
    pub borrow_limit: f64,
    pub max_borrow_limit: f64,
    pub borrowable: f64,
    pub expand_pct: f64,
    pub expand_duration_s: u64,
    /// DEX config: swaps stop when the token's Liquidity utilization would exceed this.
    pub utilization_limit_pct: f64,
    pub withdrawable_until_utilization_limit: f64,
    pub borrowable_until_utilization_limit: f64,
}

#[derive(Serialize)]
pub struct VaultOnDex {
    pub id: u64,
    pub address: String,
    pub vault_type: u8,
    /// "col" (smart collateral) or "debt" (smart debt).
    pub side: String,
    pub shares: f64,
    pub share_pct: f64,
    /// The other side of the vault (normal token or the other DEX pair), for labels.
    pub other: String,
}

#[derive(Serialize)]
pub struct DexOut {
    pub id: u64,
    pub address: String,
    pub listed_in_api: bool,
    pub token0: TokenOut,
    pub token1: TokenOut,
    pub smart_col_enabled: bool,
    pub smart_debt_enabled: bool,
    pub paused: bool,
    pub hook: Option<String>,
    pub fee_pct: f64,
    pub revenue_cut_pct: f64,
    /// Token1 per token0.
    pub price: f64,
    pub last_to_last_price: f64,
    pub center_price: f64,
    pub upper_price: f64,
    pub lower_price: f64,
    pub geometric_mean: f64,
    /// Ratio of the USD prices (token0 / token1), when both are known.
    pub market_price: Option<f64>,
    pub last_update: u64,
    pub upper_range_pct: f64,
    pub lower_range_pct: f64,
    pub upper_threshold_pct: f64,
    pub lower_threshold_pct: f64,
    pub shifting_time_s: u64,
    pub center_price_address: Option<String>,
    pub min_center_price: f64,
    pub max_center_price: f64,
    pub shifts: ShiftsOut,
    pub col: ColOut,
    pub debt: DebtOut,
    pub liquidity: [TokenLiquidityOut; 2],
    pub trading_apr_pct: Option<f64>,
    pub vaults: Vec<VaultOnDex>,
}

#[derive(Serialize)]
pub struct DexFile {
    pub generated_at: u64,
    pub chain_id: u64,
    pub block: u64,
    pub block_timestamp: u64,
    pub dexes: Vec<DexOut>,
    pub notes: Vec<String>,
}

/// Swaps of one DEX on one UTC day. `in0` / `in1`: token units sold into the pool.
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct DayStat {
    pub swaps: u64,
    pub in0: f64,
    pub in1: f64,
    pub arbs: u64,
}

/// Version of the history files: a file written by an older version is rescanned from the start
/// (the USD price cache is kept). v2 added the hourly series; v3 keeps dust swaps out of the hourly prices.
const HISTORY_VERSION: u32 = 3;

#[derive(Serialize, Deserialize)]
pub struct HistoryFile {
    #[serde(default)]
    pub version: u32,
    pub chain_id: u64,
    pub scanned_to_block: u64,
    /// DEX address → (token0, token1).
    pub dex_tokens: BTreeMap<String, (String, String)>,
    /// Token address → metadata (decimals used to scale the amounts).
    pub tokens: BTreeMap<String, TokenOut>,
    /// UTC day number (unix seconds / 86 400) → DEX address → stats.
    pub days: BTreeMap<u64, BTreeMap<String, DayStat>>,
    /// Token address → UTC day → USD price (DefiLlama, noon UTC).
    pub prices: BTreeMap<String, BTreeMap<u64, f64>>,
}

/// One hour of one pool: (hour = unix s / 3600, last fee-corrected swap price of the hour (token1 per token0),
/// token0 sold, token1 sold, swaps). Hours without swaps are absent: the pool price only moves with swaps.
pub type HourRow = (u64, f64, f64, f64, u32);

/// Hourly series of every pool, scanned with the daily history (same `scanned_to_block`).
#[derive(Serialize, Deserialize)]
pub struct HourlyFile {
    pub version: u32,
    pub chain_id: u64,
    pub scanned_to_block: u64,
    pub pools: BTreeMap<String, Vec<HourRow>>,
}

fn units(v: U256, decimals: u8) -> f64 {
    onchain::to_units(v, decimals)
}

fn finite(x: f64) -> f64 {
    if x.is_finite() { x } else { 0.0 }
}

/// Range, threshold and fee configs are in 1e4 precision (1e6 = 100 %).
fn pct4(v: U256) -> f64 {
    f(v) / 1e4
}

pub async fn run(
    http: &reqwest::Client,
    provider: &DynProvider,
    chain_id: u64,
    logs_rpc: Option<String>,
    out_dir: &Path,
) -> Result<()> {
    let cfg = chain_config(chain_id)?;
    let res = onchain::resolvers(chain_id)?;
    let dir = out_dir.join(chain_id.to_string());
    std::fs::create_dir_all(&dir)?;

    // 1. Current state, all at one block.
    eprintln!("[1/4] DEX pools, vaults and API data…");
    let block = alloy::providers::Provider::get_block_number(provider).await.context("eth_blockNumber")?;
    let at = BlockId::number(block);
    let block_ts = block_timestamp(provider, block).await.unwrap_or(0);
    let dex_res = DexResolverJ::new(res.dex, provider);
    let vault_res = VaultResolverJ::new(res.vault, provider);
    let (dexes, vaults, api_snap) = tokio::join!(
        async { dex_res.getAllDexEntireDatas().block(at).call().await },
        async {
            // In chunks: with ~190 vaults the single call exceeds the 50M eth_call gas cap of publicnode.
            let addrs = vault_res.getAllVaultsAddresses().block(at).call().await.context("VaultResolver.getAllVaultsAddresses")?;
            let mut all = Vec::new();
            for chunk in addrs.chunks(40) {
                all.extend(vault_res.getVaultsEntireData_0(chunk.to_vec()).block(at).call().await.context("VaultResolver.getVaultsEntireData")?);
            }
            anyhow::Ok(all)
        },
        api::fetch(http, chain_id)
    );
    let dexes = dexes.context("DexResolver.getAllDexEntireDatas")?;
    let vaults = vaults?;
    let api_snap = api_snap.context("Fluid API")?;
    let api_tokens = api_snap.token_index();
    let api_dex: HashMap<String, &api::Dex> = api_snap.dexes.iter().map(|d| (d.address.to_lowercase(), d)).collect();

    // Token metadata and prices.
    let mut tokens: BTreeMap<String, TokenOut> = BTreeMap::new();
    for d in &dexes {
        for t in [d.constantViews.token0, d.constantViews.token1] {
            let key = lc(t);
            if tokens.contains_key(&key) {
                continue;
            }
            let a = api_tokens.get(&key);
            let (symbol, decimals) = match a.and_then(|a| Some((a.symbol.clone()?, a.decimals?))) {
                Some(sd) => sd,
                None if t == NATIVE_TOKEN => (cfg.native_symbol.to_string(), 18),
                None => onchain::erc20_meta(provider, t).await.unwrap_or_else(|| ("?".into(), 18)),
            };
            tokens.insert(
                key.clone(),
                TokenOut {
                    address: key,
                    symbol,
                    decimals,
                    price_usd: a.and_then(|a| a.price_usd()),
                    logo_url: a.and_then(|a| a.logo_url.clone()),
                },
            );
        }
    }
    let missing: Vec<String> = tokens.values().filter(|t| t.price_usd.is_none()).map(|t| t.address.clone()).collect();
    if !missing.is_empty() {
        let ids: Vec<String> = missing.iter().map(|a| llama_id(&cfg, a)).collect();
        if let Ok(found) = llama_current(http, &ids).await {
            for (a, id) in missing.iter().zip(&ids) {
                if let Some(p) = found.get(id) {
                    tokens.get_mut(a).unwrap().price_usd = Some(*p);
                }
            }
        }
    }
    let sym = |a: Address| tokens.get(&lc(a)).map(|t| t.symbol.clone()).unwrap_or_else(|| "?".into());

    // Vaults on each DEX (smart sides). The vault's total in a smart side counts DEX shares (18 decimals).
    let mut on_dex: HashMap<Address, Vec<(u64, Address, u8, bool, f64, String)>> = HashMap::new();
    for v in &vaults {
        let c = &v.constantVariables;
        let vt = (c.vaultType.saturating_to::<u64>() / 10_000).max(1) as u8;
        let id = c.vaultId.saturating_to::<u64>();
        let label = |t0: Address, t1: Address| {
            if t1 == Address::ZERO { sym(t0) } else { format!("{}/{}", sym(t0), sym(t1)) }
        };
        if v.isSmartCol {
            let shares = f(v.totalSupplyAndBorrow.totalSupplyVault) / 1e18;
            let other = label(c.borrowToken.token0, c.borrowToken.token1);
            on_dex.entry(c.supply).or_default().push((id, v.vault, vt, true, shares, other));
        }
        if v.isSmartDebt {
            let shares = f(v.totalSupplyAndBorrow.totalBorrowVault) / 1e18;
            let other = label(c.supplyToken.token0, c.supplyToken.token1);
            on_dex.entry(c.borrow).or_default().push((id, v.vault, vt, false, shares, other));
        }
    }

    let mut out = vec![];
    for d in &dexes {
        let cv = &d.constantViews;
        let (t0, t1) = (tokens[&lc(cv.token0)].clone(), tokens[&lc(cv.token1)].clone());
        let (d0, d1) = (t0.decimals, t1.decimals);
        let c = &d.configs;
        let s = &d.dexState;
        let px = |v: U256| f(v) / PRICE_PRECISION;
        let total_col = f(s.totalSupplyShares) / 1e18;
        let total_debt = f(s.totalBorrowShares) / 1e18;
        let col_real = [units(d.colReserves.token0RealReserves, d0), units(d.colReserves.token1RealReserves, d1)];
        let debt_amt = [units(d.debtReserves.token0Debt, d0), units(d.debtReserves.token1Debt, d1)];
        let per = |a: [f64; 2], total: f64| if total > 0.0 { [a[0] / total, a[1] / total] } else { [0.0, 0.0] };
        let sh = &s.shifts;
        let shift = |active: bool, x: &crate::liquidations::dex_abi::Structs::ShiftData| {
            active.then(|| ShiftOut {
                old_upper_pct: pct4(x.oldUpper),
                old_lower_pct: pct4(x.oldLower),
                duration_s: x.duration.saturating_to(),
                start: x.startTimestamp.saturating_to(),
            })
        };
        let l = &d.limitsAndAvailability;
        let liq = |i: usize| -> TokenLiquidityOut {
            let (dec, td, us, ub, ul, wl, bl) = if i == 0 {
                (
                    d0,
                    &l.liquidityTokenData0,
                    &l.liquidityUserSupplyDataToken0,
                    &l.liquidityUserBorrowDataToken0,
                    c.utilizationLimitToken0,
                    l.withdrawableUntilUtilizationLimitToken0,
                    l.borrowableUntilUtilizationLimitToken0,
                )
            } else {
                (
                    d1,
                    &l.liquidityTokenData1,
                    &l.liquidityUserSupplyDataToken1,
                    &l.liquidityUserBorrowDataToken1,
                    c.utilizationLimitToken1,
                    l.withdrawableUntilUtilizationLimitToken1,
                    l.borrowableUntilUtilizationLimitToken1,
                )
            };
            TokenLiquidityOut {
                supply_apr_pct: f(td.supplyRate) / 100.0,
                borrow_apr_pct: f(td.borrowRate) / 100.0,
                utilization_pct: f(td.lastStoredUtilization) / 100.0,
                max_utilization_pct: f(td.maxUtilization) / 100.0,
                market_supply: units(td.totalSupply, dec),
                market_borrow: units(td.totalBorrow, dec),
                dex_supply: units(us.supply, dec),
                withdrawal_limit: units(us.withdrawalLimit, dec),
                withdrawable: units(us.withdrawable, dec),
                dex_borrow: units(ub.borrow, dec),
                borrow_limit: units(ub.borrowLimit, dec),
                max_borrow_limit: units(ub.maxBorrowLimit, dec),
                borrowable: units(ub.borrowable, dec),
                expand_pct: f(us.expandPercent.max(ub.expandPercent)) / 100.0,
                expand_duration_s: us.expandDuration.max(ub.expandDuration).saturating_to(),
                // Utilization limits are in 1e3 precision (1000 = 100 %).
                utilization_limit_pct: f(ul) / 10.0,
                withdrawable_until_utilization_limit: units(wl, dec),
                borrowable_until_utilization_limit: units(bl, dec),
            }
        };
        let key = lc(d.dex);
        let api_d = api_dex.get(&key);
        let mut vs: Vec<VaultOnDex> = on_dex
            .get(&d.dex)
            .map(|list| {
                list.iter()
                    .map(|(id, a, vt, col, shares, other)| {
                        let total = if *col { total_col } else { total_debt };
                        VaultOnDex {
                            id: *id,
                            address: lc(*a),
                            vault_type: *vt,
                            side: if *col { "col" } else { "debt" }.into(),
                            shares: *shares,
                            share_pct: if total > 0.0 { finite(shares / total * 100.0) } else { 0.0 },
                            other: other.clone(),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        vs.sort_by(|a, b| b.shares.total_cmp(&a.shares));
        let market_price = match (t0.price_usd, t1.price_usd) {
            (Some(a), Some(b)) if b > 0.0 => Some(a / b),
            _ => None,
        };
        let nz = |a: Address| (a != Address::ZERO).then(|| lc(a));
        out.push(DexOut {
            id: cv.dexId.saturating_to(),
            address: key.clone(),
            listed_in_api: api_d.is_some(),
            smart_col_enabled: c.isSmartCollateralEnabled,
            smart_debt_enabled: c.isSmartDebtEnabled,
            paused: s.isSwapAndArbitragePaused,
            hook: nz(c.hookAddress),
            fee_pct: pct4(c.fee),
            revenue_cut_pct: f(c.revenueCut),
            price: px(d.pex.lastStoredPrice),
            last_to_last_price: px(s.lastToLastStoredPrice),
            center_price: px(d.pex.centerPrice),
            upper_price: px(d.pex.upperRange),
            lower_price: px(d.pex.lowerRange),
            geometric_mean: px(d.pex.geometricMean),
            market_price,
            last_update: s.lastUpdateTimestamp.saturating_to(),
            upper_range_pct: pct4(c.upperRange),
            lower_range_pct: pct4(c.lowerRange),
            upper_threshold_pct: pct4(c.upperShiftThreshold),
            lower_threshold_pct: pct4(c.lowerShiftThreshold),
            shifting_time_s: c.shiftingTime.saturating_to(),
            center_price_address: nz(c.centerPriceAddress),
            min_center_price: px(c.minCenterPrice),
            max_center_price: px(c.maxCenterPrice),
            shifts: ShiftsOut {
                range: shift(sh.isRangeChangeActive, &sh.rangeShift),
                threshold: shift(sh.isThresholdChangeActive, &sh.thresholdShift),
                center_price: sh.isCenterPriceShiftActive.then(|| CenterShiftOut {
                    shift_pct: pct4(sh.centerPriceShift.shiftPercentage),
                    duration_s: sh.centerPriceShift.duration.saturating_to(),
                    start: sh.centerPriceShift.startTimestamp.saturating_to(),
                }),
            },
            col: ColOut {
                real: col_real,
                imaginary: [
                    units(d.colReserves.token0ImaginaryReserves, d0),
                    units(d.colReserves.token1ImaginaryReserves, d1),
                ],
                total_shares: total_col,
                max_shares: f(c.maxSupplyShares) / 1e18,
                per_share: per(col_real, total_col),
            },
            debt: DebtOut {
                debt: debt_amt,
                real: [units(d.debtReserves.token0RealReserves, d0), units(d.debtReserves.token1RealReserves, d1)],
                imaginary: [
                    units(d.debtReserves.token0ImaginaryReserves, d0),
                    units(d.debtReserves.token1ImaginaryReserves, d1),
                ],
                total_shares: total_debt,
                max_shares: f(c.maxBorrowShares) / 1e18,
                per_share: per(debt_amt, total_debt),
            },
            liquidity: [liq(0), liq(1)],
            trading_apr_pct: api_d.and_then(|a| a.apy.trading_apy.as_deref()).and_then(|s| s.parse::<f64>().ok()).map(|v| v / 100.0),
            vaults: vs,
            token0: t0,
            token1: t1,
        });
        if std::env::var("DEX_DEBUG").is_ok() && cv.dexId == U256::from(1) {
            eprintln!(
                "      debug dex 1 raw configs: fee {} revenueCut {} upperRange {} lowerRange {} utilLimit0 {} imag0 {} imag1 {}",
                c.fee, c.revenueCut, c.upperRange, c.lowerRange, c.utilizationLimitToken0,
                d.colReserves.token0ImaginaryReserves, d.colReserves.token1ImaginaryReserves
            );
        }
    }
    out.sort_by_key(|d| d.id);

    // 2. Swap and arbitrage history (incremental, checkpointed).
    let hist_path = dir.join("dex-history.json");
    let mut hist: HistoryFile = std::fs::read_to_string(&hist_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|h: &HistoryFile| h.chain_id == chain_id)
        .unwrap_or(HistoryFile {
            version: HISTORY_VERSION,
            chain_id,
            scanned_to_block: cfg.dex_start_block - 1,
            dex_tokens: BTreeMap::new(),
            tokens: BTreeMap::new(),
            days: BTreeMap::new(),
            prices: BTreeMap::new(),
        });
    let hourly_path = dir.join("dex-hourly.json");
    let mut hourly: HourlyFile = std::fs::read_to_string(&hourly_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|h: &HourlyFile| h.chain_id == chain_id && h.version == HISTORY_VERSION)
        .unwrap_or(HourlyFile { version: HISTORY_VERSION, chain_id, scanned_to_block: cfg.dex_start_block - 1, pools: BTreeMap::new() });
    // Older history file, or the two files out of step: rescan the swaps from the start, keep the price cache.
    if hist.version != HISTORY_VERSION || hourly.scanned_to_block != hist.scanned_to_block {
        eprintln!("      history format changed or hourly series missing: rescanning swaps from block {}", cfg.dex_start_block);
        hist.version = HISTORY_VERSION;
        hist.scanned_to_block = cfg.dex_start_block - 1;
        hist.days.clear();
        hourly.scanned_to_block = cfg.dex_start_block - 1;
        hourly.pools.clear();
    }
    let fee_of: HashMap<Address, f64> = out.iter().map(|d| (d.address.parse().unwrap(), d.fee_pct / 100.0)).collect();
    // Current USD prices, only to tell dust swaps from real ones.
    let usd_of: HashMap<Address, (f64, f64)> = out
        .iter()
        .map(|d| (d.address.parse().unwrap(), (d.token0.price_usd.unwrap_or(f64::NAN), d.token1.price_usd.unwrap_or(f64::NAN))))
        .collect();
    for d in &out {
        hist.dex_tokens.insert(d.address.clone(), (d.token0.address.clone(), d.token1.address.clone()));
    }
    for (k, t) in &tokens {
        hist.tokens.insert(k.clone(), t.clone());
    }
    let logs_rpc = logs_rpc.or(cfg.default_logs_rpc.map(str::to_owned)).context("no log RPC: pass --logs-rpc")?;
    let logs_provider = onchain::connect(&logs_rpc)?;
    let addrs: Vec<Address> = dexes.iter().map(|d| d.dex).collect();
    let dec_of: HashMap<Address, (u8, u8)> =
        out.iter().map(|d| (d.address.parse().unwrap(), (d.token0.decimals, d.token1.decimals))).collect();
    let topics = [Swap::SIGNATURE_HASH, LogArbitrage::SIGNATURE_HASH];
    let first = hist.scanned_to_block + 1;
    eprintln!("[2/4] Swap and LogArbitrage events, blocks {first}..={block} via {logs_rpc}…");
    let mut ts_cache: HashMap<u64, u64> = HashMap::new();
    let mut seg_from = first;
    let mut n_swaps = 0u64;
    while seg_from <= block {
        let seg_to = (seg_from + cfg.blocks_in(SEGMENT_SECS) - 1).min(block);
        let mut logs = scan_logs(&logs_provider, &addrs, &topics, seg_from, seg_to, cfg.logs_chunk).await?;
        // Chunks come back in any order: the hourly prices need the swaps in chain order.
        logs.sort_by_key(|l| (l.block_number.unwrap_or_default(), l.log_index.unwrap_or_default()));
        for log in logs {
            let Some((dec0, dec1)) = dec_of.get(&log.address()).copied() else { continue };
            let n = log.block_number.unwrap_or_default();
            let ts = match crate::liquidations::log_ts(&log) {
                Some(t) => t,
                None => crate::liquidations::interp_ts(&logs_provider, &mut ts_cache, n).await?,
            };
            let day = hist.days.entry(ts / 86_400).or_default().entry(lc(log.address())).or_default();
            let topic0 = log.topics().first().copied();
            if topic0 == Some(Swap::SIGNATURE_HASH) {
                let Ok(e) = Swap::decode_log_data(log.data()) else { continue };
                day.swaps += 1;
                n_swaps += 1;
                let (a_in, a_out) = if e.swap0to1 {
                    (units(e.amountIn, dec0), units(e.amountOut, dec1))
                } else {
                    (units(e.amountIn, dec1), units(e.amountOut, dec0))
                };
                if e.swap0to1 {
                    day.in0 += a_in;
                } else {
                    day.in1 += a_in;
                }
                // Execution price (token1 per token0) corrected for the fee taken on the input: an estimate of the
                // pool's mid price (half the price impact remains, negligible on deep pools).
                let fee = fee_of.get(&log.address()).copied().unwrap_or(0.0);
                let px = if e.swap0to1 { a_out / a_in / (1.0 - fee) } else { a_in / a_out * (1.0 - fee) };
                let series = hourly.pools.entry(lc(log.address())).or_default();
                let hour = ts / 3600;
                let prev = series.last().map(|r| r.1);
                // Dust swaps round badly (tokens with 6 or 8 decimals): a swap sets the hourly price only with at least
                // 1e6 raw units on both sides (rounding below 1e-6) and $10 when the price is known, and if it is less
                // than 50 % away from the previous price.
                let big = e.amountIn >= U256::from(1_000_000u64) && e.amountOut >= U256::from(1_000_000u64);
                let usd_in = usd_of.get(&log.address()).map(|p| a_in * if e.swap0to1 { p.0 } else { p.1 }).unwrap_or(f64::NAN);
                let ok_px = big
                    && !(usd_in < 10.0)
                    && px.is_finite()
                    && px > 0.0
                    && prev.is_none_or(|p| (px / p).ln().abs() < 0.5);
                match series.last_mut() {
                    Some(r) if r.0 == hour => {
                        if ok_px {
                            r.1 = px;
                        }
                        if e.swap0to1 { r.2 += a_in } else { r.3 += a_in }
                        r.4 += 1;
                    }
                    _ => {
                        let p = if ok_px { px } else { prev.unwrap_or(f64::NAN) };
                        if p.is_finite() {
                            series.push((hour, p, if e.swap0to1 { a_in } else { 0.0 }, if e.swap0to1 { 0.0 } else { a_in }, 1));
                        }
                    }
                }
            } else if topic0 == Some(LogArbitrage::SIGNATURE_HASH) {
                day.arbs += 1;
            }
        }
        hist.scanned_to_block = seg_to;
        hourly.scanned_to_block = seg_to;
        std::fs::write(&hourly_path, serde_json::to_string(&hourly)?)?;
        std::fs::write(&hist_path, serde_json::to_string(&hist)?)?;
        eprintln!("      checkpoint: scanned to block {seg_to} ({n_swaps} new swaps)");
        seg_from = seg_to + 1;
    }

    // 3. Daily USD prices of the tokens traded each day (DefiLlama, noon UTC); recent days use the current price.
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let mut wanted: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut want_keys: Vec<(String, u64)> = vec![];
    for (day, per_dex) in &hist.days {
        let noon = day * 86_400 + 43_200;
        for (dex, st) in per_dex {
            let Some((a0, a1)) = hist.dex_tokens.get(dex) else { continue };
            for (tok, amt) in [(a0, st.in0 + st.in1), (a1, st.in0 + st.in1)] {
                if amt <= 0.0 || hist.prices.get(tok).is_some_and(|m| m.contains_key(day)) {
                    continue;
                }
                if noon + 2 * 86_400 > now {
                    if let Some(p) = hist.tokens.get(tok).and_then(|t| t.price_usd) {
                        hist.prices.entry(tok.clone()).or_default().insert(*day, p);
                    }
                    continue;
                }
                if !want_keys.contains(&(tok.clone(), *day)) {
                    want_keys.push((tok.clone(), *day));
                    wanted.entry(llama_id(&cfg, tok)).or_default().push(noon);
                }
            }
        }
    }
    eprintln!("[3/4] {} daily prices (DefiLlama)…", want_keys.len());
    if !want_keys.is_empty() {
        match llama_historical(http, wanted).await {
            Ok(found) => {
                for (tok, day) in &want_keys {
                    if let Some(p) = found.get(&(llama_id(&cfg, tok), day * 86_400 + 43_200)) {
                        hist.prices.entry(tok.clone()).or_default().insert(*day, *p);
                    }
                }
            }
            Err(e) => eprintln!("      warning: DefiLlama prices failed (retried next run): {e}"),
        }
    }
    std::fs::write(&hist_path, serde_json::to_string(&hist)?)?;

    // 4. Current state file.
    let generated_at = now;
    let file = DexFile {
        generated_at,
        chain_id,
        block,
        block_timestamp: block_ts,
        dexes: out,
        notes: vec![
            "Reserves, prices and limits: DexResolver.getAllDexEntireDatas at the snapshot block (every DEX, including those the API hides).".into(),
            "Trading APR: Fluid API (computed off-chain from swaps). Not available for DEXes the API hides.".into(),
            "Volume: Swap events (amount sold into the pool), per UTC day, valued with DefiLlama prices at noon UTC.".into(),
            "Fees are estimated as volume × current fee: some pools use a dynamic fee and Swap events carry no fee.".into(),
            "Depth is computed on the imaginary reserves (x·y = k) of the collateral and debt pools, capped by their real reserves; Liquidity Layer limits can cap it further.".into(),
        ],
    };
    let path = dir.join("dex.json");
    std::fs::write(&path, serde_json::to_string_pretty(&file)?)?;
    let tvl: f64 = file
        .dexes
        .iter()
        .map(|d| {
            let p0 = d.token0.price_usd.unwrap_or(0.0);
            let p1 = d.token1.price_usd.unwrap_or(0.0);
            finite(d.col.real[0] * p0 + d.col.real[1] * p1)
        })
        .sum();
    eprintln!(
        "[4/4] {} DEXes ({} in the API), {:.1} M$ smart collateral reserves, {} history days → {}",
        file.dexes.len(),
        file.dexes.iter().filter(|d| d.listed_in_api).count(),
        tvl / 1e6,
        hist.days.len(),
        path.display()
    );
    Ok(())
}
