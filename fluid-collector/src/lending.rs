//! Lending (Earn) data for the dashboard: every fToken with its yield, withdrawal liquidity and the Liquidity
//! Layer market behind it, written to `<out>/<chainId>/lending.json` (read by `dashboard/lending.html`).
//! A daily history of each fToken (total assets, shares, USD price) is kept in `<out>/<chainId>/lending-history.json`.
//!
//! Sources:
//! - **fTokens**: `LendingResolver.getFTokensEntireData()` (all fTokens, including those the API hides): assets,
//!   shares, supply and rewards rates, `rebalanceDifference` (rewards not yet funded by the Reserve when < 0) and
//!   the fToken's Liquidity supply position (withdrawal limit and what can be withdrawn right now).
//! - **Rewards rate model**: `LendingResolver.getFTokenRewardsRateModelConfig(fToken)` (Fluid-funded rewards).
//! - **Merkl rewards**: `rewards[]` of the Fluid API (`/v2/lending/{chainId}/tokens`), off-chain campaigns.
//! - **Market behind each fToken**: `LiquidityResolver.getAllOverallTokensData()`: utilization, rates, fee,
//!   uncollected revenue and the rate curve (V1 one kink, V2 two kinks).
//! - **History**: archive `eth_call`s through Multicall3, one per sample block (every 7 200 blocks, ~1 day):
//!   `totalAssets()` and `totalSupply()` of every fToken plus the block timestamp. The share price
//!   (assets ÷ shares) gives the realized yield; the change in shares × share price gives the net flows.
//!   USD prices: DefiLlama at each sample time. Missing samples are fetched on the next run.
//!   At the same blocks, the Liquidity Layer market behind each fToken is read straight from storage
//!   (`Liquidity.readFromStorage`, slots `_exchangePricesAndConfig` = 5 and `_totalAmounts` = 7): raw (normalized)
//!   and interest-free supply / borrow plus the exchange prices. Raw × exchange price = amount with interest, so the
//!   change in raw borrow × exchange price is borrows − repays with interest left out. Points sampled before this
//!   field existed are backfilled on the next run.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, Bytes, U256, address, keccak256};
use alloy::providers::DynProvider;
use alloy::sol_types::SolCall;
use anyhow::{Context, Result};
use futures::{StreamExt, stream};
use serde::{Deserialize, Serialize};

use crate::api;
use crate::liquidations::{archive_rpc_url, blocks_at_times, block_timestamp, chain_config, f, lc, llama_current, llama_historical, llama_id, retry};
use crate::onchain::{self, NATIVE_TOKEN};

mod lending_abi {
    alloy::sol!(#[sol(rpc)] LendingResolverJ, "abi/LendingResolver.json");
}
use lending_abi::LendingResolverJ;

alloy::sol! {
    #[sol(rpc)]
    interface IMulticall3 {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }
        struct Result3 {
            bool success;
            bytes returnData;
        }
        function aggregate3(Call3[] calldata calls) external payable returns (Result3[] memory returnData);
        function getCurrentBlockTimestamp() external view returns (uint256 timestamp);
    }
    interface ILiquidityStorage {
        function readFromStorage(bytes32 slot_) external view returns (uint256 result_);
    }
    interface IERC4626View {
        function totalAssets() external view returns (uint256);
        function totalSupply() external view returns (uint256);
    }
}

const MULTICALL3: Address = address!("0xcA11bde05977b3631167028862bE2a173976CA11");
/// Liquidity Layer proxy (Ethereum).
const LIQUIDITY: Address = address!("0x52Aa899454998Be5b000Ad077a46Bbe360F4e497");
const SLOT_EXCHANGE_PRICES: u64 = 5;
const SLOT_TOTAL_AMOUNTS: u64 = 7;
/// Ethereum: one history sample every 7 200 blocks (12 s slots: one day).
const SAMPLE_STEP: u64 = 7_200;
/// Ethereum: first sample, a few days before the first fToken (fUSDC, February 2024).
const HISTORY_START: u64 = 19_180_800;
/// Other chains (block time drifts): one sample per UTC day at midnight, `sample_step` = 86 400 (seconds).
const DAILY_STEP: u64 = 86_400;

// ---------- Output format (read by dashboard/lending.html) ----------

#[derive(Serialize)]
pub struct AssetOut {
    pub address: String,
    pub symbol: String,
    pub decimals: u8,
    pub price_usd: Option<f64>,
    pub logo_url: Option<String>,
}

#[derive(Serialize)]
pub struct MerklRewardOut {
    pub token_symbol: String,
    pub apr_pct: f64,
    /// Unix seconds.
    pub end_time: Option<u64>,
    pub name: Option<String>,
}

#[derive(Serialize)]
pub struct RewardsModelOut {
    pub start_time: u64,
    pub end_time: u64,
    pub duration_s: u64,
    /// No rewards while total assets are below this amount (asset units).
    pub start_tvl: f64,
    pub max_rate_pct: f64,
    pub reward_amount: f64,
}

/// The fToken's supply position in the Liquidity Layer (asset units).
#[derive(Serialize)]
pub struct WithdrawalOut {
    pub supply: f64,
    /// Supply that must stay after withdrawals (the limit expands back over time).
    pub withdrawal_limit: f64,
    pub withdrawable_until_limit: f64,
    /// What can be withdrawn now: min(until limit, Liquidity balance).
    pub withdrawable: f64,
    pub base_withdrawal_limit: f64,
    pub expand_pct: f64,
    pub expand_duration_s: u64,
    pub last_update: u64,
}

#[derive(Serialize)]
pub struct FTokenOut {
    pub address: String,
    pub symbol: String,
    pub name: String,
    pub asset: AssetOut,
    /// Liquidity Layer token behind the fToken (native ETH for fWETH).
    pub market: String,
    pub listed_in_api: bool,
    pub total_assets: f64,
    pub total_assets_usd: Option<f64>,
    pub total_shares: f64,
    /// Assets per share.
    pub share_price: f64,
    pub supply_apr_pct: f64,
    /// Fluid-funded rewards (on-chain rate model).
    pub rewards_apr_pct: f64,
    pub merkl_rewards: Vec<MerklRewardOut>,
    /// Liquidity supply − total assets, in asset units: < 0 means rewards accrued but not yet funded.
    pub rebalance_difference: f64,
    pub withdrawal: WithdrawalOut,
    pub rewards_model: Option<RewardsModelOut>,
}

#[derive(Serialize)]
pub struct RatePoint {
    pub utilization_pct: f64,
    pub rate_pct: f64,
}

#[derive(Serialize)]
pub struct MarketOut {
    pub token: String,
    pub symbol: String,
    pub decimals: u8,
    pub price_usd: Option<f64>,
    pub total_supply: f64,
    pub total_borrow: f64,
    pub supply_interest_free: f64,
    pub borrow_interest_free: f64,
    pub utilization_pct: f64,
    pub max_utilization_pct: f64,
    pub supply_apr_pct: f64,
    pub borrow_apr_pct: f64,
    pub fee_pct: f64,
    /// Uncollected revenue in the Liquidity Layer.
    pub revenue: f64,
    pub rate_model_version: u64,
    /// Borrow rate curve: (0, r0), kink(s), (100, rMax).
    pub rate_curve: Vec<RatePoint>,
    pub last_update: u64,
}

#[derive(Serialize)]
pub struct LendingFile {
    pub generated_at: u64,
    pub chain_id: u64,
    pub block: u64,
    pub block_timestamp: u64,
    pub ftokens: Vec<FTokenOut>,
    pub markets: Vec<MarketOut>,
}

/// One sample: per fToken address, [total assets, total shares, asset USD price or null] in units.
#[derive(Serialize, Deserialize, Clone)]
pub struct HistoryPoint {
    pub block: u64,
    pub ts: u64,
    pub v: BTreeMap<String, (f64, f64, Option<f64>)>,
    /// Per Liquidity market token: [supply raw, supply interest-free, borrow raw, borrow interest-free,
    /// supply exchange price, borrow exchange price], amounts in token units, exchange prices as ratios (1e12 = 1).
    /// Total borrow = borrow raw × borrow exchange price + borrow interest-free.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub m: BTreeMap<String, [f64; 6]>,
}

#[derive(Serialize, Deserialize)]
pub struct HistoryFile {
    pub chain_id: u64,
    pub sample_step: u64,
    /// fToken address → (symbol, asset decimals) used to scale the raw values.
    pub ftokens: BTreeMap<String, (String, u8)>,
    /// Liquidity market tokens whose storage has been read at every sample (fToken markets first, then all
    /// markets so that the vault pages can rebuild supply / borrow rates of any collateral or debt token).
    #[serde(default)]
    pub m_tokens: Vec<String>,
    pub points: Vec<HistoryPoint>,
}

fn units(v: U256, decimals: u8) -> f64 {
    onchain::to_units(v, decimals)
}

fn finite(x: f64) -> f64 {
    if x.is_finite() { x } else { 0.0 }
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
    eprintln!("[1/3] fTokens, Liquidity markets and API rewards…");
    let (api_snap, chain) = tokio::join!(api::fetch(http, chain_id), onchain::fetch(provider, chain_id));
    let api_snap = api_snap.context("Fluid API")?;
    let chain = chain.context("Liquidity resolver")?;
    let block = chain.block;
    let at = BlockId::number(block);
    let api_tokens = api_snap.token_index();
    let api_rewards = fetch_api_rewards(http, chain_id).await.unwrap_or_else(|e| {
        eprintln!("      warning: API rewards unavailable: {e}");
        HashMap::new()
    });

    let lending = LendingResolverJ::new(res.lending, provider);
    let details = lending.getFTokensEntireData().block(at).call().await.context("LendingResolver.getFTokensEntireData")?;
    let block_ts = {
        let mc = IMulticall3::new(MULTICALL3, provider);
        mc.getCurrentBlockTimestamp().block(at).call().await.map(|t| t.saturating_to::<u64>()).unwrap_or(0)
    };

    // Prices: API, else DefiLlama current.
    let mut prices: HashMap<String, f64> = HashMap::new();
    let mut missing = vec![];
    for d in &details {
        let a = lc(d.asset);
        match api_tokens.get(&a).and_then(|t| t.price_usd()) {
            Some(p) => {
                prices.insert(a, p);
            }
            None => missing.push(a),
        }
    }
    if !missing.is_empty() {
        let ids: Vec<String> = missing.iter().map(|a| llama_id(&cfg, a)).collect();
        if let Ok(found) = llama_current(http, &ids).await {
            for (a, id) in missing.iter().zip(&ids) {
                if let Some(p) = found.get(id) {
                    prices.insert(a.clone(), *p);
                }
            }
        }
    }

    let market_of = |asset: Address| -> Address {
        if chain.markets.iter().any(|m| m.token == asset) {
            asset
        } else if asset == cfg.wrapped_native {
            NATIVE_TOKEN
        } else {
            asset
        }
    };

    let mut ftokens = vec![];
    let mut market_tokens: Vec<Address> = vec![];
    for d in &details {
        let dec = d.decimals.saturating_to::<u8>();
        let asset_key = lc(d.asset);
        let api_tok = api_tokens.get(&asset_key);
        let asset_symbol = match api_tok.and_then(|t| t.symbol.clone()) {
            Some(s) => s,
            None => onchain::erc20_meta(provider, d.asset).await.map(|m| m.0).unwrap_or_else(|| "?".into()),
        };
        let price = prices.get(&asset_key).copied();
        let total_assets = units(d.totalAssets, dec);
        let total_shares = units(d.totalSupply, dec);
        let l = &d.liquidityUserSupplyData;
        let rewards_model = lending
            .getFTokenRewardsRateModelConfig(d.tokenAddress)
            .block(at)
            .call()
            .await
            .ok()
            .filter(|r| !r.duration_.is_zero() || !r.maxRate_.is_zero())
            .map(|r| RewardsModelOut {
                start_time: r.startTime_.saturating_to(),
                end_time: r.endTime_.saturating_to(),
                duration_s: r.duration_.saturating_to(),
                start_tvl: units(r.startTvl_, dec),
                // The rewards rate model works in 1e12 precision (1e12 = 100 %).
                max_rate_pct: f(r.maxRate_) / 1e10,
                reward_amount: units(r.rewardAmount_, dec),
            });
        let market = market_of(d.asset);
        if !market_tokens.contains(&market) {
            market_tokens.push(market);
        }
        let ft_key = lc(d.tokenAddress);
        ftokens.push(FTokenOut {
            address: ft_key.clone(),
            symbol: d.symbol.clone(),
            name: d.name.clone(),
            asset: AssetOut {
                address: asset_key.clone(),
                symbol: asset_symbol,
                decimals: dec,
                price_usd: price,
                logo_url: api_tok.and_then(|t| t.logo_url.clone()),
            },
            market: lc(market),
            listed_in_api: api_snap.ftokens.iter().any(|x| x.address.eq_ignore_ascii_case(&ft_key)),
            total_assets,
            total_assets_usd: price.map(|p| finite(total_assets * p)),
            total_shares,
            share_price: if total_shares > 0.0 { total_assets / total_shares } else { 1.0 },
            supply_apr_pct: f(d.supplyRate) / 100.0,
            rewards_apr_pct: f(d.rewardsRate) / 100.0,
            merkl_rewards: api_rewards.get(&ft_key).map(|v| v.iter().map(|r| r.to_out()).collect()).unwrap_or_default(),
            rebalance_difference: {
                let v = d.rebalanceDifference;
                let mag = units(v.unsigned_abs(), dec);
                if v.is_negative() { -mag } else { mag }
            },
            withdrawal: WithdrawalOut {
                supply: units(l.supply, dec),
                withdrawal_limit: units(l.withdrawalLimit, dec),
                withdrawable_until_limit: units(l.withdrawableUntilLimit, dec),
                withdrawable: units(l.withdrawable, dec),
                base_withdrawal_limit: units(l.baseWithdrawalLimit, dec),
                expand_pct: f(l.expandPercent) / 100.0,
                expand_duration_s: l.expandDuration.saturating_to(),
                last_update: l.lastUpdateTimestamp.saturating_to(),
            },
            rewards_model,
        });
    }
    ftokens.sort_by(|a, b| b.total_assets_usd.unwrap_or(0.0).total_cmp(&a.total_assets_usd.unwrap_or(0.0)));

    let mut markets = vec![];
    for token in &market_tokens {
        let Some(m) = chain.markets.iter().find(|m| m.token == *token) else { continue };
        let ft = ftokens.iter().find(|f| f.market == lc(*token)).expect("market comes from an fToken");
        let dec = ft.asset.decimals;
        let d = &m.data;
        let rd = &d.rateData;
        let version = rd.version.saturating_to::<u64>();
        let p = |u: U256, r: U256| RatePoint { utilization_pct: f(u) / 100.0, rate_pct: f(r) / 100.0 };
        let rate_curve = if version == 2 {
            let v = &rd.rateDataV2;
            vec![
                p(U256::ZERO, v.rateAtUtilizationZero),
                p(v.kink1, v.rateAtUtilizationKink1),
                p(v.kink2, v.rateAtUtilizationKink2),
                p(U256::from(10_000), v.rateAtUtilizationMax),
            ]
        } else {
            let v = &rd.rateDataV1;
            vec![
                p(U256::ZERO, v.rateAtUtilizationZero),
                p(v.kink, v.rateAtUtilizationKink),
                p(U256::from(10_000), v.rateAtUtilizationMax),
            ]
        };
        markets.push(MarketOut {
            token: lc(*token),
            symbol: if *token == NATIVE_TOKEN { cfg.native_symbol.to_string() } else { ft.asset.symbol.clone() },
            decimals: dec,
            price_usd: ft.asset.price_usd,
            total_supply: units(d.totalSupply, dec),
            total_borrow: units(d.totalBorrow, dec),
            supply_interest_free: units(d.supplyInterestFree, dec),
            borrow_interest_free: units(d.borrowInterestFree, dec),
            utilization_pct: f(d.lastStoredUtilization) / 100.0,
            max_utilization_pct: f(d.maxUtilization) / 100.0,
            supply_apr_pct: f(d.supplyRate) / 100.0,
            borrow_apr_pct: f(d.borrowRate) / 100.0,
            fee_pct: f(d.fee) / 100.0,
            revenue: units(d.revenue, dec),
            rate_model_version: version,
            rate_curve,
            last_update: d.lastUpdateTimestamp.saturating_to(),
        });
    }

    let generated_at = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let file = LendingFile { generated_at, chain_id, block, block_timestamp: block_ts, ftokens, markets };
    let path = dir.join("lending.json");
    std::fs::write(&path, serde_json::to_string_pretty(&file)?)?;
    let tvl: f64 = file.ftokens.iter().filter_map(|f| f.total_assets_usd).sum();
    eprintln!("      {} fTokens, {:.1} M$ deposited → {}", file.ftokens.len(), tvl / 1e6, path.display());

    // 2. History (archive calls), incremental.
    let archive_rpc = archive_rpc_url(&cfg, logs_rpc.as_deref())?;
    let archive = onchain::connect(&archive_rpc)?;
    let step = if chain_id == 1 { SAMPLE_STEP } else { DAILY_STEP };
    let hist_path = dir.join("lending-history.json");
    let mut hist: HistoryFile = std::fs::read_to_string(&hist_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|h: &HistoryFile| h.chain_id == chain_id && h.sample_step == step)
        .unwrap_or(HistoryFile { chain_id, sample_step: step, ftokens: BTreeMap::new(), m_tokens: vec![], points: vec![] });
    for ft in &file.ftokens {
        hist.ftokens.insert(ft.address.clone(), (ft.symbol.clone(), ft.asset.decimals));
    }
    let known: std::collections::HashSet<u64> = hist.points.iter().map(|p| p.block).collect();
    let grid: Vec<u64> = if chain_id == 1 {
        (HISTORY_START..=block).step_by(SAMPLE_STEP as usize).filter(|b| !known.contains(b)).collect()
    } else {
        // Midnight UTC of every day since the Liquidity launch that has no sample yet.
        let known_days: std::collections::HashSet<u64> = hist.points.iter().map(|p| p.ts / DAILY_STEP).collect();
        let headers = onchain::connect(cfg.default_logs_rpc.context("no header RPC")?)?;
        let start_ts = retry(|| block_timestamp(&headers, cfg.start_block)).await?;
        let times: Vec<u64> = (start_ts / DAILY_STEP + 1..=block_ts / DAILY_STEP)
            .filter(|d| !known_days.contains(d))
            .map(|d| d * DAILY_STEP)
            .collect();
        eprintln!("      locating {} daily blocks…", times.len());
        let mut found = blocks_at_times(http, &cfg, &headers, &times, (block, block_ts)).await;
        found.sort();
        found.into_iter().map(|(_, b)| b).filter(|b| !known.contains(b)).collect()
    };
    eprintln!("[2/3] history: {} new samples via {archive_rpc}…", grid.len());
    let addrs: Vec<(Address, String, u8)> = details
        .iter()
        .map(|d| (d.tokenAddress, lc(d.tokenAddress), d.decimals.saturating_to::<u8>()))
        .collect();
    let total = grid.len();
    let mut done = 0usize;
    for chunk in grid.chunks(100) {
        let results: Vec<Option<HistoryPoint>> = stream::iter(chunk.iter().copied())
            .map(|b| {
                let (archive, addrs) = (&archive, &addrs);
                async move {
                    match sample(archive, addrs, b).await {
                        Ok(p) => Some(p),
                        Err(e) => {
                            eprintln!("      sample at block {b} failed (retried next run): {e}");
                            None
                        }
                    }
                }
            })
            .buffer_unordered(4)
            .collect()
            .await;
        hist.points.extend(results.into_iter().flatten());
        hist.points.sort_by_key(|p| p.block);
        done += chunk.len();
        eprintln!("      {done}/{total} samples");
        std::fs::write(&hist_path, serde_json::to_string(&hist)?)?;
    }

    // 2b. Every Liquidity market (those behind the fTokens and all the others, for the vault pages), at every
    // sample that lacks them (backfill included). A market added since the last run is read at every sample.
    let mut mk: Vec<(Address, String, u8)> = vec![];
    for ft in &file.ftokens {
        if let (Ok(a), Some(m)) = (ft.market.parse::<Address>(), file.markets.iter().find(|m| m.token == ft.market)) {
            if !mk.iter().any(|x| x.0 == a) {
                mk.push((a, m.token.clone(), m.decimals));
            }
        }
    }
    for m in &chain.markets {
        if mk.iter().any(|x| x.0 == m.token) {
            continue;
        }
        let dec = if m.token == NATIVE_TOKEN { 18 } else { onchain::erc20_meta(provider, m.token).await.map(|x| x.1).unwrap_or(18) };
        mk.push((m.token, lc(m.token), dec));
    }
    let new_keys: Vec<(Address, String, u8)> = mk.iter().filter(|x| !hist.m_tokens.contains(&x.1)).cloned().collect();
    let todo: Vec<(usize, bool)> = (0..hist.points.len())
        .filter_map(|i| if hist.points[i].m.is_empty() { Some((i, true)) } else if !new_keys.is_empty() { Some((i, false)) } else { None })
        .collect();
    eprintln!("[2b/3] Liquidity markets ({} tokens, {} new): {} samples to read…", mk.len(), new_keys.len(), todo.len());
    let mut failed = false;
    // Sanity check of the slot layout against the resolver at the snapshot block.
    if let Ok(now) = sample_markets(&archive, &mk, block).await {
        for (_, key, _) in &mk {
            if let (Some(x), Some(m)) = (now.get(key), file.markets.iter().find(|m| &m.token == key)) {
                let borrow = x[2] * x[5] + x[3];
                if m.total_borrow > 0.0 && ((borrow / m.total_borrow) - 1.0).abs() > 0.01 {
                    eprintln!("      warning: {} borrow from storage {borrow:.2} ≠ resolver {:.2}", m.symbol, m.total_borrow);
                }
            }
        }
    }
    let total = todo.len();
    let mut done = 0usize;
    for chunk in todo.chunks(100) {
        let results: Vec<(usize, Option<BTreeMap<String, [f64; 6]>>)> = stream::iter(chunk.iter().copied())
            .map(|(i, all)| {
                let (archive, b) = (&archive, hist.points[i].block);
                let keys = if all { &mk } else { &new_keys };
                async move {
                    match sample_markets(archive, keys, b).await {
                        Ok(m) => (i, Some(m)),
                        Err(e) => {
                            eprintln!("      markets at block {b} failed (retried next run): {e}");
                            (i, None)
                        }
                    }
                }
            })
            .buffer_unordered(4)
            .collect()
            .await;
        for (i, m) in results {
            match m {
                Some(m) => hist.points[i].m.extend(m),
                None => failed = true,
            }
        }
        done += chunk.len();
        eprintln!("      {done}/{total} samples");
        std::fs::write(&hist_path, serde_json::to_string(&hist)?)?;
    }

    if !failed {
        hist.m_tokens = mk.iter().map(|x| x.1.clone()).collect();
        std::fs::write(&hist_path, serde_json::to_string(&hist)?)?;
    }

    // 3. USD prices of the samples that have none (DefiLlama, ±6 h).
    let asset_of: HashMap<String, String> = file.ftokens.iter().map(|f| (f.address.clone(), f.asset.address.clone())).collect();
    let mut wanted: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for p in &hist.points {
        for (ft, (assets, _, price)) in &p.v {
            if price.is_none() && *assets > 0.0 {
                if let Some(a) = asset_of.get(ft) {
                    wanted.entry(llama_id(&cfg, a)).or_default().push(p.ts);
                }
            }
        }
    }
    let n: usize = wanted.values().map(Vec::len).sum();
    eprintln!("[3/3] {n} historical prices (DefiLlama)…");
    if n > 0 {
        match llama_historical(http, wanted).await {
            Ok(found) => {
                for p in &mut hist.points {
                    for (ft, (_, _, price)) in p.v.iter_mut() {
                        if price.is_none() {
                            if let Some(a) = asset_of.get(ft) {
                                *price = found.get(&(llama_id(&cfg, a), p.ts)).copied();
                            }
                        }
                    }
                }
            }
            Err(e) => eprintln!("      warning: DefiLlama prices failed (retried next run): {e}"),
        }
    }
    std::fs::write(&hist_path, serde_json::to_string(&hist)?)?;
    eprintln!("      {} samples → {}", hist.points.len(), hist_path.display());
    Ok(())
}

/// totalAssets and totalSupply of every fToken at one block, plus the block timestamp, in one Multicall3 call.
/// fTokens not yet deployed return empty data and are left out of the sample.
async fn sample(p: &DynProvider, addrs: &[(Address, String, u8)], block: u64) -> Result<HistoryPoint> {
    let mut calls = vec![IMulticall3::Call3 {
        target: MULTICALL3,
        allowFailure: true,
        callData: Bytes::from(IMulticall3::getCurrentBlockTimestampCall {}.abi_encode()),
    }];
    for (a, _, _) in addrs {
        for data in [IERC4626View::totalAssetsCall {}.abi_encode(), IERC4626View::totalSupplyCall {}.abi_encode()] {
            calls.push(IMulticall3::Call3 { target: *a, allowFailure: true, callData: Bytes::from(data) });
        }
    }
    let mc = IMulticall3::new(MULTICALL3, p);
    let out = retry(|| {
        let call = mc.aggregate3(calls.clone()).block(BlockId::number(block));
        async move {
            match tokio::time::timeout(std::time::Duration::from_secs(20), call.call()).await {
                Ok(r) => r.map_err(|e| e.to_string()),
                Err(_) => Err("timed out".to_string()),
            }
        }
    })
    .await
    .map_err(anyhow::Error::msg)?;
    let word = |i: usize| -> Option<U256> {
        let r = out.get(i)?;
        (r.success && r.returnData.len() >= 32).then(|| U256::from_be_slice(&r.returnData[..32]))
    };
    let ts = word(0).context("no block timestamp")?.saturating_to::<u64>();
    let mut v = BTreeMap::new();
    for (i, (_, key, dec)) in addrs.iter().enumerate() {
        if let (Some(assets), Some(shares)) = (word(1 + 2 * i), word(2 + 2 * i)) {
            v.insert(key.clone(), (units(assets, *dec), units(shares, *dec), None));
        }
    }
    Ok(HistoryPoint { block, ts, v, m: BTreeMap::new() })
}

/// Storage slot of `mapping(address => uint256)` at `slot` for `key`.
fn mapping_slot(key: Address, slot: u64) -> B256 {
    let mut buf = [0u8; 64];
    buf[12..32].copy_from_slice(key.as_slice());
    buf[32..].copy_from_slice(&U256::from(slot).to_be_bytes::<32>());
    keccak256(buf)
}

/// BigMath (56-bit coefficient, 8-bit exponent) → number.
fn big_math(v: U256) -> U256 {
    let coef = v >> 8;
    let exp: usize = (v & U256::from(0xffu64)).saturating_to();
    if exp >= 200 { U256::MAX } else { coef << exp }
}

fn bits(v: U256, from: usize, len: usize) -> U256 {
    (v >> from) & ((U256::from(1u64) << len) - U256::from(1u64))
}

/// Raw totals and exchange prices of Liquidity markets at one block (one Multicall3 call). Markets not listed yet
/// (both words zero) are left out.
async fn sample_markets(p: &DynProvider, mk: &[(Address, String, u8)], block: u64) -> Result<BTreeMap<String, [f64; 6]>> {
    let mut calls = vec![];
    for (a, _, _) in mk {
        for slot in [SLOT_TOTAL_AMOUNTS, SLOT_EXCHANGE_PRICES] {
            calls.push(IMulticall3::Call3 {
                target: LIQUIDITY,
                allowFailure: true,
                callData: Bytes::from(ILiquidityStorage::readFromStorageCall::new((mapping_slot(*a, slot),)).abi_encode()),
            });
        }
    }
    let mc = IMulticall3::new(MULTICALL3, p);
    let out = retry(|| {
        let call = mc.aggregate3(calls.clone()).block(BlockId::number(block));
        async move {
            match tokio::time::timeout(std::time::Duration::from_secs(20), call.call()).await {
                Ok(r) => r.map_err(|e| e.to_string()),
                Err(_) => Err("timed out".to_string()),
            }
        }
    })
    .await
    .map_err(anyhow::Error::msg)?;
    let word = |i: usize| -> Option<U256> {
        let r = out.get(i)?;
        (r.success && r.returnData.len() >= 32).then(|| U256::from_be_slice(&r.returnData[..32]))
    };
    let mut res = BTreeMap::new();
    for (i, (_, key, dec)) in mk.iter().enumerate() {
        let (Some(t), Some(x)) = (word(2 * i), word(2 * i + 1)) else { continue };
        if t.is_zero() && x.is_zero() {
            continue;
        }
        let amt = |k: usize| units(big_math(bits(t, 64 * k, 64)), *dec);
        let ex = |from: usize| units(bits(x, from, 64), 12);
        res.insert(key.clone(), [amt(0), amt(1), amt(2), amt(3), ex(91), ex(155)]);
    }
    Ok(res)
}

// ---------- Merkl rewards from the Fluid API ----------

#[derive(Deserialize)]
struct RewardsResponse {
    data: Vec<RewardsFToken>,
}
#[derive(Deserialize)]
struct RewardsFToken {
    address: String,
    #[serde(default)]
    rewards: Option<Vec<ApiReward>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiReward {
    token: api::ApiToken,
    rate: serde_json::Value,
    #[serde(default)]
    end_time: Option<u64>,
    #[serde(default)]
    metadata: Option<ApiRewardMeta>,
}
#[derive(Deserialize)]
struct ApiRewardMeta {
    #[serde(default)]
    name: Option<String>,
}

impl ApiReward {
    fn to_out(&self) -> MerklRewardOut {
        let rate = match &self.rate {
            serde_json::Value::String(s) => s.parse().unwrap_or(0.0),
            v => v.as_f64().unwrap_or(0.0),
        };
        MerklRewardOut {
            token_symbol: self.token.symbol.clone().unwrap_or_default(),
            apr_pct: rate / 100.0,
            // The API gives milliseconds.
            end_time: self.end_time.map(|t| if t > 10_000_000_000 { t / 1000 } else { t }),
            name: self.metadata.as_ref().and_then(|m| m.name.clone()),
        }
    }
}

async fn fetch_api_rewards(http: &reqwest::Client, chain_id: u64) -> Result<HashMap<String, Vec<ApiReward>>> {
    let url = format!("https://api.fluid.instadapp.io/v2/lending/{chain_id}/tokens");
    let r: RewardsResponse = http.get(&url).send().await?.error_for_status()?.json().await?;
    Ok(r.data.into_iter().map(|f| (f.address.to_lowercase(), f.rewards.unwrap_or_default())).collect())
}
