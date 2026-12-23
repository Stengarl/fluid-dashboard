//! Liquidation data for the dashboard: liquidation history (vault `LogLiquidate` events, valued in USD)
//! and a risk snapshot (every open position with its LTV), written to `<out>/<chainId>/liquidations.json`.
//!
//! Sources:
//! - **Vault metadata**: `VaultResolver.getVaultsEntireData()` (all vaults, including those the API hides).
//! - **Smart vault shares**: `DexResolver.getAllDexEntireDatas()` gives token amounts per DEX share.
//! - **Events**: `eth_getLogs` on all vault addresses, in fixed block chunks. publicnode refuses
//!   archive log queries and Blockscout rate-limits hard, so the default log RPC is MEV Blocker
//!   (10 000 blocks per call, no address limit). The scan is incremental: the previous file is the cache.
//! - **Historical prices**: DefiLlama `batchHistorical`, at the exact timestamp of each event.
//! - **Positions**: `VaultPositionsResolver` (paged NFT ids, then positions in chunks, to stay under the
//!   eth_call gas cap of public RPCs).
//!
//! Approximation: smart vault amounts (DEX shares) are valued with the **current** token composition of a
//! share times the token prices at the event time. Smart vaults pair correlated assets, so the error is small.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::IntoFuture;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, U256, address, b256};
use alloy::providers::{DynProvider, Provider};
use alloy::rpc::types::Filter;
use anyhow::{Context, Result, bail};
use futures::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};

use crate::api;
use crate::onchain::{self, NATIVE_TOKEN};

// One module per ABI: each JSON ABI declares its own `Structs` namespace.
pub(crate) mod vault_abi {
    alloy::sol!(#[sol(rpc)] VaultResolverJ, "abi/VaultResolver.json");
}
pub(crate) mod positions_abi {
    alloy::sol!(#[sol(rpc)] VaultPositionsResolverJ, "abi/VaultPositionsResolver.json");
}
pub(crate) mod dex_abi {
    alloy::sol!(#[sol(rpc)] DexResolverJ, "abi/DexResolver.json");
}
mod ticks_abi {
    alloy::sol!(#[sol(rpc)] VaultTicksBranchesResolverJ, "abi/VaultTicksBranchesResolver.json");
}
alloy::sol! {
    #[sol(rpc)]
    interface IFluidOracleInfo {
        function infoName() external view returns (string memory);
    }
    #[sol(rpc)]
    interface IFluidOracleRates {
        function getExchangeRateLiquidate() external view returns (uint256);
        function getExchangeRate() external view returns (uint256);
    }
}
use dex_abi::DexResolverJ;
use positions_abi::VaultPositionsResolverJ;
use ticks_abi::VaultTicksBranchesResolverJ;
use vault_abi::VaultResolverJ;

/// keccak256("LogLiquidate(address,uint256,uint256,address)"): same event on vault types T1 to T4.
const LOG_LIQUIDATE: B256 = b256!("0x80fd9cc6b1821f4a510e45ffce6852ea3404807b5d3d833ffa85664408afcb66");
/// keccak256("LogAbsorb(uint256,uint256)"): `colAbsorbedRaw_`, `debtAbsorbedRaw_` (raw amounts, before exchange price).
const LOG_ABSORB: B256 = b256!("0x115609402b8e0707cb9654c5da38e5c0790ccad443a92f71160fe645aa342d04");

pub(crate) const POSITIONS_RESOLVER: Address = address!("0xaA21a86030EAa16546A759d2d10fd3bF9D053Bc7");
/// VaultTicksBranchesResolver on Ethereum (fluid-contracts-public/deployments/deployments.md).
const TICKS_RESOLVER: Address = address!("0x8F31451Afa539cAfB92CBd5cdA41DC026f9CDc62");
/// Vault exchange prices have 12 decimals.
const EXCHANGE_PRICE_PRECISION: f64 = 1e12;

pub struct ChainConfig {
    /// DefiLlama chain prefix (`ethereum:0x…`).
    pub(crate) llama_chain: &'static str,
    /// DefiLlama id of the native token.
    pub(crate) llama_native: &'static str,
    pub(crate) native_symbol: &'static str,
    /// First block to scan: just before the Fluid vault launch.
    pub(crate) start_block: u64,
    /// First block worth scanning for DEX v1 events: just before the DexFactory deployment.
    pub(crate) dex_start_block: u64,
    pub(crate) default_logs_rpc: Option<&'static str>,
    /// RPC for historical state reads (`eth_call` / `eth_getStorageAt` at old blocks). On Ethereum the log
    /// RPC (mevblocker) also serves archive state; on Arbitrum the log RPC (arb1) has no old state.
    pub(crate) default_archive_rpc: Option<&'static str>,
    /// Blocks per `eth_getLogs` call (ranges with too many logs are split automatically).
    pub(crate) logs_chunk: u64,
    /// Average seconds per block, for block ↔ time estimates (refined with real timestamps where it matters).
    pub(crate) block_time: f64,
    pub(crate) ticks_resolver: Address,
    pub(crate) wrapped_native: Address,
    pub(crate) usdc: Address,
}

impl ChainConfig {
    /// Approximate number of blocks in `secs` seconds.
    pub(crate) fn blocks_in(&self, secs: u64) -> u64 {
        ((secs as f64) / self.block_time).round().max(1.0) as u64
    }
}

/// Override of the archive RPC (`--archive-rpc` or `ARCHIVE_RPC`), set once by `main`.
pub(crate) static ARCHIVE_RPC: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Archive RPC URL: `--archive-rpc`, else `--logs-rpc` on chains where the log RPC is also an archive node,
/// else the chain default.
pub(crate) fn archive_rpc_url(cfg: &ChainConfig, logs_rpc: Option<&str>) -> Result<String> {
    if let Some(u) = ARCHIVE_RPC.get() {
        return Ok(u.clone());
    }
    if cfg.default_archive_rpc.is_none() || cfg.default_archive_rpc == cfg.default_logs_rpc {
        if let Some(u) = logs_rpc {
            return Ok(u.to_owned());
        }
    }
    cfg.default_archive_rpc.or(cfg.default_logs_rpc).map(str::to_owned).context("no archive RPC: pass --archive-rpc")
}

pub(crate) fn chain_config(chain_id: u64) -> Result<ChainConfig> {
    let cfg = chain_config_inner(chain_id)?;
    BLOCK_TIME.get_or_init(|| cfg.block_time);
    Ok(cfg)
}

fn chain_config_inner(chain_id: u64) -> Result<ChainConfig> {
    Ok(match chain_id {
        1 => ChainConfig {
            llama_chain: "ethereum",
            llama_native: "coingecko:ethereum",
            native_symbol: "ETH",
            start_block: 19_000_000,
            dex_start_block: 21_000_000,
            default_logs_rpc: Some("https://rpc.mevblocker.io"),
            default_archive_rpc: Some("https://rpc.mevblocker.io"),
            logs_chunk: 10_000,
            block_time: 12.0,
            ticks_resolver: TICKS_RESOLVER,
            wrapped_native: address!("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"),
            usdc: address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"),
        },
        // Arbitrum One. Liquidity, Reserve and VaultFactory were deployed at blocks 220.38M–220.39M
        // (2024-06-10), the DexFactory at 269.53M (2024-10-31). arb1.arbitrum.io serves eth_getLogs over up to
        // 10M blocks and 10 000 logs per call but has no old state; the Blast public endpoint is an archive node
        // (about 5 requests/s, then HTTP 429). Blocks come about every 0.25 s.
        42161 => ChainConfig {
            llama_chain: "arbitrum",
            llama_native: "coingecko:ethereum",
            native_symbol: "ETH",
            start_block: 220_370_000,
            dex_start_block: 269_520_000,
            default_logs_rpc: Some("https://arb1.arbitrum.io/rpc"),
            default_archive_rpc: Some("https://arbitrum-one.public.blastapi.io"),
            logs_chunk: 2_000_000,
            block_time: 0.25,
            ticks_resolver: address!("0xc7c0E6658F9716ffC248636Db76Ef3d99E83f7B4"),
            wrapped_native: address!("0x82aF49447D8a07e3bd95BD0d56f35241523fBab1"),
            usdc: address!("0xaf88d065e77c8cC2239327C5EDb3A432268e5831"),
        },
        _ => bail!("chain {chain_id} is not configured yet (start blocks, log and archive RPCs)"),
    })
}

/// Block at (or just before) each timestamp, for chains whose block time drifts (L2s): DefiLlama's block
/// index (`coins.llama.fi/block/{chain}/{ts}`), else `block_at` on `headers` (any full node).
pub(crate) async fn blocks_at_times(
    http: &reqwest::Client,
    cfg: &ChainConfig,
    headers: &DynProvider,
    times: &[u64],
    anchor: (u64, u64),
) -> Vec<(u64, u64)> {
    #[derive(Deserialize)]
    struct LlamaBlock {
        height: u64,
    }
    stream::iter(times.iter().copied())
        .map(|ts| async move {
            let url = format!("https://coins.llama.fi/block/{}/{ts}", cfg.llama_chain);
            let llama = retry(|| async {
                http.get(&url).send().await?.error_for_status()?.json::<LlamaBlock>().await
            })
            .await
            .ok()
            .map(|b| b.height)
            .filter(|h| *h > 0 && *h <= anchor.0);
            let n = match llama {
                Some(h) => Some(h),
                None => block_at(headers, cfg, ts, anchor).await.ok(),
            };
            n.map(|n| (ts, n))
        })
        .buffer_unordered(4)
        .filter_map(|x| async move { x })
        .collect()
        .await
}

/// First block at or after `ts`: estimate from `anchor` (block, timestamp) and the average block time, then
/// refine with real timestamps (secant steps, then a short walk). Block headers only: any full node works.
pub(crate) async fn block_at(p: &DynProvider, cfg: &ChainConfig, ts: u64, anchor: (u64, u64)) -> Result<u64> {
    let est = |n: u64, t: u64| -> u64 {
        let d = (t as f64 - ts as f64) / cfg.block_time;
        (n as f64 - d).round().clamp(1.0, anchor.0 as f64) as u64
    };
    let mut n = est(anchor.0, anchor.1);
    // Blocks per second drift on L2s: a secant between two probes converges in a few steps.
    let mut prev: Option<(u64, u64)> = None;
    for _ in 0..12 {
        let t = retry(|| block_timestamp(p, n)).await?;
        if t == ts {
            break;
        }
        let next = match prev {
            Some((pn, pt)) if pt != t => {
                let slope = (n as f64 - pn as f64) / (t as f64 - pt as f64);
                (n as f64 + (ts as f64 - t as f64) * slope).round().clamp(1.0, anchor.0 as f64) as u64
            }
            _ => est(n, t),
        };
        prev = Some((n, t));
        if next.abs_diff(n) <= cfg.blocks_in(3).max(3) {
            n = next;
            break;
        }
        n = next;
    }
    // Walk to the exact first block with timestamp ≥ ts (several blocks share one second on L2s).
    let step = cfg.blocks_in(1).max(1);
    while retry(|| block_timestamp(p, n)).await? < ts {
        n += step;
    }
    // n is at or after ts; back off while the previous block is still at or after ts, by halving steps.
    let mut s = step;
    loop {
        while n > s && retry(|| block_timestamp(p, n - s)).await? >= ts {
            n -= s;
        }
        if s == 1 {
            break;
        }
        s = (s / 2).max(1);
    }
    Ok(n.min(anchor.0))
}

// ---------- Output format (read by dashboard/liquidations.html) ----------

#[derive(Serialize, Deserialize, Clone)]
pub struct TokenOut {
    pub address: String,
    pub symbol: String,
    pub decimals: u8,
    pub price_usd: Option<f64>,
    pub logo_url: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct SideOut {
    /// "ETH" or "wstETH/ETH" for a smart side.
    pub label: String,
    /// One token (normal side) or two (smart side, DEX shares).
    pub tokens: Vec<String>,
    pub smart: bool,
    /// For a smart side: token amounts per share (current), aligned with `tokens`.
    pub per_share: Option<Vec<f64>>,
    /// Current USD value of one unit (token or share).
    pub unit_usd: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct VaultMeta {
    pub id: u64,
    pub address: String,
    pub vault_type: u8,
    pub collateral: SideOut,
    pub debt: SideOut,
    pub collateral_factor_pct: f64,
    pub liquidation_threshold_pct: f64,
    pub liquidation_max_limit_pct: f64,
    pub liquidation_penalty_pct: f64,
    /// Max share of the collateral that can be withdrawn at once, in % (protection against flash withdrawals).
    #[serde(default)]
    pub withdrawal_gap_pct: f64,
    /// One-off fee on new borrowing, in %.
    #[serde(default)]
    pub borrow_fee_pct: f64,
    /// Listed by the Fluid API (false = hidden or deprecated vault).
    pub listed: bool,
    pub total_positions: u64,
    pub total_collateral_usd: Option<f64>,
    pub total_debt_usd: Option<f64>,
    #[serde(default)]
    pub oracle: String,
    /// Fluid API description of the oracle, or the on-chain `infoName()` for vaults the API hides.
    #[serde(default)]
    pub oracle_description: Option<String>,
    /// Oracle prices in debt units per collateral unit (raw 1e27 value adjusted for decimals).
    #[serde(default)]
    pub oracle_price_operate: f64,
    #[serde(default)]
    pub oracle_price_liquidate: f64,
    /// Bad debt socialised by the vault: collateral and debt absorbed beyond the liquidation max limit (units).
    #[serde(default)]
    pub absorbed_col: f64,
    #[serde(default)]
    pub absorbed_debt: f64,
    #[serde(default)]
    pub absorbed_col_usd: Option<f64>,
    #[serde(default)]
    pub absorbed_debt_usd: Option<f64>,
    /// Highest tick with debt (ratio = 1.0015^tick).
    #[serde(default)]
    pub top_tick: i64,
    #[serde(default)]
    pub current_branch: u64,
    #[serde(default)]
    pub total_branches: u64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct AbsorbOut {
    pub block: u64,
    pub ts: u64,
    pub tx: String,
    pub log_index: u64,
    pub vault_id: u64,
    /// Units of the collateral and debt sides, converted from raw with the current vault exchange prices.
    pub col_amount: f64,
    pub debt_amount: f64,
    pub col_usd: Option<f64>,
    pub debt_usd: Option<f64>,
}

/// One tick with debt: `[tick, ltv_pct, debt_usd, collateral_usd]`.
type TickRow = (i64, f64, f64, f64);
/// One branch: `[branch_id, status, tick, debt_usd, collateral_usd]`.
/// Status: 0 = not liquidated, 1 = liquidated, 2 = merged into a base branch, 3 = closed (fully liquidated).
type BranchRow = (u64, u8, i64, f64, f64);

#[derive(Serialize, Deserialize, Clone)]
pub struct EventOut {
    pub block: u64,
    pub ts: u64,
    pub tx: String,
    pub log_index: u64,
    pub vault_id: u64,
    pub liquidator: String,
    /// Units of the collateral side (tokens, or DEX shares for a smart side).
    pub col_amount: f64,
    pub debt_amount: f64,
    pub col_usd: Option<f64>,
    pub debt_usd: Option<f64>,
    /// Time from the top tick crossing the liquidation threshold to this liquidation (absent = not measured yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<DelayOut>,
    /// Gas cost, filled by the `gas` step (absent = not collected yet).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gas: Option<crate::gas::GasOut>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct DelayOut {
    /// Seconds between the first block where the top tick was liquidatable and the liquidation block.
    pub s: Option<u64>,
    /// "ok", "same_block" (the oracle moved in the liquidation block), "beyond" (liquidatable for longer than
    /// the search window, `s` is then the window), or "unknown" (state or oracle not readable at that block).
    pub status: String,
    /// Liquidation factor c (liquidatable when 1.0015^tick > oracle price × c), measured at this block; reused to
    /// calibrate nearby liquidations of the same vault whose top tick did not move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c: Option<f64>,
}

/// One open position with debt: `[vault_id, ltv_pct, debt_usd, collateral_usd]`.
type PositionRow = (u64, f64, f64, f64);

#[derive(Serialize, Deserialize)]
pub struct LiquidationsFile {
    pub generated_at: u64,
    pub chain_id: u64,
    pub block: u64,
    /// Highest block whose logs have been scanned.
    pub scanned_to_block: u64,
    pub tokens: BTreeMap<String, TokenOut>,
    pub vaults: Vec<VaultMeta>,
    pub events: Vec<EventOut>,
    /// `LogAbsorb` events (bad debt moved to the vault).
    #[serde(default)]
    pub absorbs: Vec<AbsorbOut>,
    /// Highest block scanned for `LogAbsorb` (absent in files written before absorbs were collected).
    #[serde(default)]
    pub absorbs_scanned_to_block: Option<u64>,
    pub positions: Vec<PositionRow>,
    /// Debt per tick, per vault id (VaultTicksBranchesResolver.getTicksDebt).
    #[serde(default)]
    pub ticks: BTreeMap<u64, Vec<TickRow>>,
    /// Branches, per vault id (VaultTicksBranchesResolver.getVaultsBranchesDebt).
    #[serde(default)]
    pub branches: BTreeMap<u64, Vec<BranchRow>>,
    pub notes: Vec<String>,
}

// ---------- Helpers ----------

pub(crate) fn f(v: U256) -> f64 {
    v.to_string().parse().unwrap_or(f64::NAN)
}

pub(crate) fn lc(a: Address) -> String {
    a.to_string().to_lowercase()
}

fn is_zero(a: Address) -> bool {
    a == Address::ZERO
}

struct Side {
    tokens: Vec<Address>,
    smart: bool,
    dex: Address,
}

struct Vault {
    meta_id: u64,
    address: Address,
    vault_type: u8,
    col: Side,
    debt: Side,
    cf: f64,
    lt: f64,
    lml: f64,
    penalty: f64,
    withdrawal_gap: f64,
    borrow_fee: f64,
    oracle: Address,
    oracle_price_operate: f64,
    oracle_price_liquidate: f64,
    total_positions: u64,
    total_supply_raw: f64,
    total_borrow_raw: f64,
    absorbed_supply: f64,
    absorbed_borrow: f64,
    supply_ex_price: f64,
    borrow_ex_price: f64,
    top_tick: i64,
    current_branch: u64,
    total_branches: u64,
}

/// Raw token amounts behind all the shares of a DEX (native token decimals) and share totals (18 decimals).
struct DexShares {
    col_reserves: [f64; 2],
    debt_reserves: [f64; 2],
    total_col_shares: f64,
    total_debt_shares: f64,
}

// ---------- Main entry ----------

pub async fn run(
    http: &reqwest::Client,
    provider: &DynProvider,
    chain_id: u64,
    logs_rpc: Option<String>,
    delay_budget: usize,
    out_dir: &Path,
) -> Result<()> {
    let cfg = chain_config(chain_id)?;
    let res = onchain::resolvers(chain_id)?;
    let block = provider.get_block_number().await.context("eth_blockNumber")?;
    let at = BlockId::number(block);
    let dir = out_dir.join(chain_id.to_string());
    let path = dir.join("liquidations.json");

    let previous: Option<LiquidationsFile> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|p: &LiquidationsFile| p.chain_id == chain_id);

    // 1. Vaults (on-chain, complete list) and DEX share composition.
    eprintln!("[1/5] vaults and DEX data at block {block}…");
    let vault_res = VaultResolverJ::new(res.vault, provider);
    let all = async {
        // In chunks: with ~190 vaults the single call exceeds the 50M eth_call gas cap of publicnode.
        let addrs = vault_res.getAllVaultsAddresses().block(at).call().await.context("VaultResolver.getAllVaultsAddresses")?;
        let mut all = Vec::new();
        for chunk in addrs.chunks(40) {
            all.extend(vault_res.getVaultsEntireData_0(chunk.to_vec()).block(at).call().await.context("VaultResolver.getVaultsEntireData")?);
        }
        anyhow::Ok(all)
    }.await?;
    let mut vaults = Vec::new();
    for v in all {
        let c = &v.constantVariables;
        let side = |smart: bool, t0: Address, t1: Address, dex: Address| Side {
            tokens: if smart || !is_zero(t1) { vec![t0, t1] } else { vec![t0] },
            smart,
            dex,
        };
        vaults.push(Vault {
            meta_id: c.vaultId.saturating_to(),
            address: v.vault,
            // vaultType is 10000 for T1, 20000 for T2…
            vault_type: (c.vaultType.saturating_to::<u64>() / 10_000).max(1) as u8,
            col: side(v.isSmartCol, c.supplyToken.token0, c.supplyToken.token1, c.supply),
            debt: side(v.isSmartDebt, c.borrowToken.token0, c.borrowToken.token1, c.borrow),
            cf: v.configs.collateralFactor as f64 / 100.0,
            lt: v.configs.liquidationThreshold as f64 / 100.0,
            lml: v.configs.liquidationMaxLimit as f64 / 100.0,
            penalty: v.configs.liquidationPenalty as f64 / 100.0,
            withdrawal_gap: v.configs.withdrawalGap as f64 / 100.0,
            borrow_fee: v.configs.borrowFee as f64 / 100.0,
            oracle: v.configs.oracle,
            oracle_price_operate: f(v.configs.oraclePriceOperate) / 1e27,
            oracle_price_liquidate: f(v.configs.oraclePriceLiquidate) / 1e27,
            total_positions: v.vaultState.totalPositions.saturating_to(),
            total_supply_raw: f(v.totalSupplyAndBorrow.totalSupplyVault),
            total_borrow_raw: f(v.totalSupplyAndBorrow.totalBorrowVault),
            absorbed_supply: f(v.totalSupplyAndBorrow.absorbedSupply),
            absorbed_borrow: f(v.totalSupplyAndBorrow.absorbedBorrow),
            supply_ex_price: f(v.exchangePricesAndRates.vaultSupplyExchangePrice) / EXCHANGE_PRICE_PRECISION,
            borrow_ex_price: f(v.exchangePricesAndRates.vaultBorrowExchangePrice) / EXCHANGE_PRICE_PRECISION,
            top_tick: v.vaultState.topTick.try_into().unwrap_or(0),
            current_branch: v.vaultState.currentBranch.saturating_to(),
            total_branches: v.vaultState.totalBranch.saturating_to(),
        });
    }
    vaults.sort_by_key(|v| v.meta_id);

    let dex_res = DexResolverJ::new(res.dex, provider);
    let dexes = dex_res.getAllDexEntireDatas().block(at).call().await.context("DexResolver.getAllDexEntireDatas")?;
    let mut shares: HashMap<Address, DexShares> = HashMap::new();
    for d in dexes {
        // Unlike the API (12 decimals), DexResolver returns reserves in native token decimals.
        // Checked on 15/12/2026 against the API's token0PerShare/token1PerShare.
        shares.insert(
            d.dex,
            DexShares {
                col_reserves: [f(d.colReserves.token0RealReserves), f(d.colReserves.token1RealReserves)],
                debt_reserves: [f(d.debtReserves.token0Debt), f(d.debtReserves.token1Debt)],
                total_col_shares: f(d.dexState.totalSupplyShares) / 1e18,
                total_debt_shares: f(d.dexState.totalBorrowShares) / 1e18,
            },
        );
    }

    // 2. Token metadata and current prices (Fluid API, then ERC-20 for missing tokens).
    eprintln!("[2/5] token metadata…");
    let api_snapshot = api::fetch(http, chain_id).await.context("Fluid API")?;
    let api_tokens = api_snapshot.token_index();
    let listed: HashSet<String> = api_snapshot.vaults.iter().map(|v| v.address.to_lowercase()).collect();
    let mut token_set: Vec<Address> =
        vaults.iter().flat_map(|v| v.col.tokens.iter().chain(v.debt.tokens.iter()).copied()).collect();
    token_set.sort();
    token_set.dedup();
    let mut tokens: BTreeMap<String, TokenOut> = BTreeMap::new();
    for t in token_set {
        let key = lc(t);
        let from_api = api_tokens.get(&key);
        let (symbol, decimals) = match from_api.and_then(|a| Some((a.symbol.clone()?, a.decimals?))) {
            Some(sd) => sd,
            None if t == NATIVE_TOKEN => (cfg.native_symbol.to_string(), 18),
            None => onchain::erc20_meta(provider, t).await.unwrap_or_else(|| ("?".into(), 18)),
        };
        tokens.insert(
            key,
            TokenOut {
                address: lc(t),
                symbol,
                decimals,
                price_usd: from_api.and_then(|a| a.price_usd()),
                logo_url: from_api.and_then(|a| a.logo_url.clone()),
            },
        );
    }
    // Tokens without an API price: DefiLlama current price.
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

    let side_out = |s: &Side, col: bool| -> SideOut {
        let syms: Vec<String> = s.tokens.iter().map(|t| tokens.get(&lc(*t)).map(|x| x.symbol.clone()).unwrap_or("?".into())).collect();
        let dec = |t: &Address| tokens.get(&lc(*t)).map(|x| x.decimals as i32).unwrap_or(18);
        let per_share = s.smart.then(|| {
            let Some(d) = shares.get(&s.dex) else { return vec![] };
            let (res, total) = if col { (d.col_reserves, d.total_col_shares) } else { (d.debt_reserves, d.total_debt_shares) };
            if total <= 0.0 {
                return vec![];
            }
            (0..2).map(|i| res[i] / 10f64.powi(dec(&s.tokens[i])) / total).collect()
        });
        let price = |t: &Address| tokens.get(&lc(*t)).and_then(|x| x.price_usd);
        let unit_usd = match &per_share {
            Some(ps) if ps.len() == 2 => price(&s.tokens[0]).zip(price(&s.tokens[1])).map(|(p0, p1)| ps[0] * p0 + ps[1] * p1),
            Some(_) => None,
            None => price(&s.tokens[0]),
        };
        SideOut { label: syms.join("/"), tokens: s.tokens.iter().map(|t| lc(*t)).collect(), smart: s.smart, per_share, unit_usd }
    };
    let decimals_of = |s: &Side| -> i32 {
        if s.smart { 18 } else { tokens.get(&lc(s.tokens[0])).map(|t| t.decimals as i32).unwrap_or(18) }
    };

    // Oracle descriptions: Fluid API, else the oracle's own infoName() (vaults the API hides).
    let api_oracle: HashMap<String, String> = api_snapshot
        .vaults
        .iter()
        .filter_map(|v| Some((v.address.to_lowercase(), v.oracle_description.clone()?.trim().to_string())))
        .filter(|(_, d)| !d.is_empty())
        .collect();
    let info_names: HashMap<Address, String> = stream::iter(
        vaults.iter().filter(|v| !api_oracle.contains_key(&lc(v.address)) && !is_zero(v.oracle)).map(|v| v.oracle),
    )
    .map(|o| async move {
        let r = IFluidOracleInfo::new(o, provider).infoName().block(at).call().await.ok();
        (o, r)
    })
    .buffer_unordered(6)
    .filter_map(|(o, r)| async move { Some((o, r?)) })
    .collect()
    .await;

    let mut metas = Vec::new();
    for v in &vaults {
        let collateral = side_out(&v.col, true);
        let debt = side_out(&v.debt, false);
        let col_units = v.total_supply_raw / 10f64.powi(decimals_of(&v.col));
        let debt_units = v.total_borrow_raw / 10f64.powi(decimals_of(&v.debt));
        // Raw debt per raw collateral → debt units per collateral unit.
        let price_scale = 10f64.powi(decimals_of(&v.col) - decimals_of(&v.debt));
        let absorbed_col = v.absorbed_supply / 10f64.powi(decimals_of(&v.col));
        let absorbed_debt = v.absorbed_borrow / 10f64.powi(decimals_of(&v.debt));
        let oracle_description =
            api_oracle.get(&lc(v.address)).cloned().or_else(|| info_names.get(&v.oracle).map(|n| format!("infoName: {n}")));
        metas.push(VaultMeta {
            withdrawal_gap_pct: v.withdrawal_gap,
            borrow_fee_pct: v.borrow_fee,
            oracle: lc(v.oracle),
            oracle_description,
            oracle_price_operate: v.oracle_price_operate * price_scale,
            oracle_price_liquidate: v.oracle_price_liquidate * price_scale,
            absorbed_col_usd: collateral.unit_usd.map(|p| p * absorbed_col),
            absorbed_debt_usd: debt.unit_usd.map(|p| p * absorbed_debt),
            absorbed_col,
            absorbed_debt,
            top_tick: v.top_tick,
            current_branch: v.current_branch,
            total_branches: v.total_branches,
            id: v.meta_id,
            address: lc(v.address),
            vault_type: v.vault_type,
            total_collateral_usd: collateral.unit_usd.map(|p| p * col_units),
            total_debt_usd: debt.unit_usd.map(|p| p * debt_units),
            collateral,
            debt,
            collateral_factor_pct: v.cf,
            liquidation_threshold_pct: v.lt,
            liquidation_max_limit_pct: v.lml,
            liquidation_penalty_pct: v.penalty,
            listed: listed.contains(&lc(v.address)),
            total_positions: v.total_positions,
        });
    }

    // 3. Liquidation events (incremental).
    let logs_rpc = logs_rpc.or(cfg.default_logs_rpc.map(str::to_owned)).context("no log RPC: pass --logs-rpc")?;
    let logs_provider = onchain::connect(&logs_rpc)?;
    let mut events: Vec<EventOut> = previous.as_ref().map(|p| p.events.clone()).unwrap_or_default();
    let from = previous.as_ref().map(|p| p.scanned_to_block + 1).unwrap_or(cfg.start_block);
    let by_addr: HashMap<Address, &Vault> = vaults.iter().map(|v| (v.address, v)).collect();
    let addrs: Vec<Address> = vaults.iter().map(|v| v.address).collect();
    let mut absorbs: Vec<AbsorbOut> = previous.as_ref().map(|p| p.absorbs.clone()).unwrap_or_default();
    let mut new_logs = Vec::new();
    // Files written before absorbs were collected: scan LogAbsorb alone over the blocks already covered.
    let absorbed_to = previous.as_ref().and_then(|p| p.absorbs_scanned_to_block);
    if absorbed_to.is_none() && from > cfg.start_block {
        eprintln!("[3/5] LogAbsorb back-scan, blocks {}..={} via {logs_rpc}…", cfg.start_block, from - 1);
        new_logs.extend(scan_logs(&logs_provider, &addrs, &[LOG_ABSORB], cfg.start_block, from - 1, cfg.logs_chunk).await?);
    }
    eprintln!("[3/5] LogLiquidate and LogAbsorb events, blocks {from}..={block} via {logs_rpc}…");
    new_logs.extend(scan_logs(&logs_provider, &addrs, &[LOG_LIQUIDATE, LOG_ABSORB], from, block, cfg.logs_chunk).await?);
    let mut new_events = Vec::new();
    let mut new_absorbs = Vec::new();
    let mut ts_cache: HashMap<u64, u64> = HashMap::new();
    for log in new_logs {
        let Some(v) = by_addr.get(&log.address()) else { continue };
        let data = log.data().data.as_ref();
        let topic0 = log.topics().first().copied();
        let word = |i: usize| U256::from_be_slice(&data[32 * i..32 * (i + 1)]);
        let n = log.block_number.unwrap_or_default();
        let ts = match log_ts(&log) {
            Some(ts) => ts,
            None => match ts_cache.get(&n) {
                Some(t) => *t,
                None => {
                    let t = block_timestamp(&logs_provider, n).await?;
                    ts_cache.insert(n, t);
                    t
                }
            },
        };
        if topic0 == Some(LOG_ABSORB) {
            if data.len() < 64 {
                continue;
            }
            new_absorbs.push(AbsorbOut {
                block: n,
                ts,
                tx: log.transaction_hash.map(|h| h.to_string()).unwrap_or_default(),
                log_index: log.log_index.unwrap_or_default(),
                vault_id: v.meta_id,
                col_amount: f(word(0)) * v.supply_ex_price / 10f64.powi(decimals_of(&v.col)),
                debt_amount: f(word(1)) * v.borrow_ex_price / 10f64.powi(decimals_of(&v.debt)),
                col_usd: None,
                debt_usd: None,
            });
            continue;
        }
        if data.len() < 128 {
            continue;
        }
        let liquidator = Address::from_slice(&data[12..32]);
        new_events.push(EventOut {
            block: log.block_number.unwrap_or_default(),
            ts,
            tx: log.transaction_hash.map(|h| h.to_string()).unwrap_or_default(),
            log_index: log.log_index.unwrap_or_default(),
            vault_id: v.meta_id,
            liquidator: lc(liquidator),
            col_amount: f(word(1)) / 10f64.powi(decimals_of(&v.col)),
            debt_amount: f(word(2)) / 10f64.powi(decimals_of(&v.debt)),
            col_usd: None,
            debt_usd: None,
            delay: None,
            gas: None,
        });
    }
    eprintln!(
        "      {} new liquidations ({} cached), {} new absorbs ({} cached)",
        new_events.len(),
        events.len(),
        new_absorbs.len(),
        absorbs.len()
    );
    events.extend(new_events);
    absorbs.extend(new_absorbs);

    // 4. USD values at event time (only events not priced yet).
    eprintln!("[4/5] historical prices (DefiLlama)…");
    let meta_by_id: HashMap<u64, &VaultMeta> = metas.iter().map(|m| (m.id, m)).collect();
    let mut wanted: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let unpriced_ev = events.iter().filter(|e| e.col_usd.is_none() || e.debt_usd.is_none()).map(|e| (e.vault_id, e.ts));
    let unpriced_ab = absorbs.iter().filter(|e| e.col_usd.is_none() || e.debt_usd.is_none()).map(|e| (e.vault_id, e.ts));
    for (vault_id, ts) in unpriced_ev.chain(unpriced_ab) {
        let m = meta_by_id[&vault_id];
        for t in m.collateral.tokens.iter().chain(m.debt.tokens.iter()) {
            wanted.entry(llama_id(&cfg, t)).or_default().push(ts);
        }
    }
    let hist = llama_historical(http, wanted).await?;
    let price_at = |token: &str, ts: u64| hist.get(&(llama_id(&cfg, token), ts)).copied();
    let value = |side: &SideOut, amount: f64, ts: u64| -> Option<f64> {
        match &side.per_share {
            Some(ps) if ps.len() == 2 => {
                Some(amount * (ps[0] * price_at(&side.tokens[0], ts)? + ps[1] * price_at(&side.tokens[1], ts)?))
            }
            Some(_) => None,
            None => Some(amount * price_at(&side.tokens[0], ts)?),
        }
    };
    let mut unpriced = 0;
    for e in events.iter_mut() {
        let m = meta_by_id[&e.vault_id];
        if e.col_usd.is_none() {
            e.col_usd = value(&m.collateral, e.col_amount, e.ts);
        }
        if e.debt_usd.is_none() {
            e.debt_usd = value(&m.debt, e.debt_amount, e.ts);
        }
        if e.col_usd.is_none() || e.debt_usd.is_none() {
            unpriced += 1;
        }
    }
    for e in absorbs.iter_mut() {
        let m = meta_by_id[&e.vault_id];
        if e.col_usd.is_none() {
            e.col_usd = value(&m.collateral, e.col_amount, e.ts);
        }
        if e.debt_usd.is_none() {
            e.debt_usd = value(&m.debt, e.debt_amount, e.ts);
        }
    }
    events.sort_by(|a, b| (b.block, b.log_index).cmp(&(a.block, a.log_index)));
    events.dedup_by(|a, b| a.tx == b.tx && a.log_index == b.log_index);
    absorbs.sort_by(|a, b| (b.block, b.log_index).cmp(&(a.block, a.log_index)));
    absorbs.dedup_by(|a, b| a.tx == b.tx && a.log_index == b.log_index);

    // 4b. Delay between the LT crossing and the liquidation (archive calls, cached).
    let archive_rpc = archive_rpc_url(&cfg, Some(&logs_rpc))?;
    let archive_provider = onchain::connect(&archive_rpc)?;
    measure_delays(&archive_provider, &vaults, &mut events, delay_budget, block, &dir.join("liquidation-delays.json")).await;

    // 5. Open positions and their LTV, debt per tick, branches.
    eprintln!("[5/5] open positions, ticks and branches…");
    // The delay step can take hours: the start block is then past the default RPC's
    // non-archive window (publicnode answers 403), so read the open book at the latest block.
    // On fast chains (Arbitrum: 0.25 s blocks) publicnode keeps the state of the last few seconds only,
    // so the reads at one fixed block go to the archive RPC.
    let state_provider = if cfg.block_time < 2.0 { &archive_provider } else { provider };
    let at = BlockId::number(state_provider.get_block_number().await.context("eth_blockNumber")?);
    let positions = fetch_positions(state_provider, at, &vaults, &metas, &decimals_of).await?;
    let (ticks, branches) = fetch_ticks_and_branches(state_provider, cfg.ticks_resolver, at, &vaults, &metas, &decimals_of).await;

    let mut notes = vec![
        "Liquidation counts are liquidate() calls: one call can liquidate every position at the liquidated ticks.".into(),
        "Smart vault amounts (DEX shares) are valued with the current token composition of a share and the token prices at event time.".into(),
        "Liquidator bonus = collateral value received − debt value repaid, in USD at event time.".into(),
        "Absorbed amounts (LogAbsorb) are raw amounts converted with the current vault exchange prices, so slightly overstated for old events.".into(),
    ];
    if unpriced > 0 {
        notes.push(format!("{unpriced} events have no USD price and are left out of USD totals."));
    }

    let generated_at = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let file = LiquidationsFile {
        generated_at,
        chain_id,
        block,
        scanned_to_block: block,
        tokens,
        vaults: metas,
        events,
        absorbs,
        absorbs_scanned_to_block: Some(block),
        positions,
        ticks,
        branches,
        notes,
    };
    std::fs::create_dir_all(&dir)?;
    std::fs::write(&path, serde_json::to_string(&file)?)?;
    let col: f64 = file.events.iter().filter_map(|e| e.col_usd).sum();
    let debt: f64 = file.positions.iter().map(|p| p.2).sum();
    eprintln!(
        "block {block}: {} liquidations (${:.1}M collateral), {} open positions (${:.1}M debt) → {}",
        file.events.len(),
        col / 1e6,
        file.positions.len(),
        debt / 1e6,
        path.display()
    );
    Ok(())
}

// ---------- Logs ----------

pub(crate) async fn scan_logs(
    provider: &DynProvider,
    addrs: &[Address],
    topics: &[B256],
    from: u64,
    to: u64,
    chunk: u64,
) -> Result<Vec<alloy::rpc::types::Log>> {
    let template = Filter::new().address(addrs.to_vec()).event_signature(topics.to_vec());
    scan_filter(provider, &template, from, to, chunk).await
}

/// Same as `scan_logs` with any filter (addresses and topics); the block range is set per chunk.
pub(crate) async fn scan_filter(
    provider: &DynProvider,
    template: &Filter,
    from: u64,
    to: u64,
    chunk: u64,
) -> Result<Vec<alloy::rpc::types::Log>> {
    if from > to {
        return Ok(vec![]);
    }
    let ranges: Vec<(u64, u64)> = (from..=to).step_by(chunk as usize).map(|s| (s, (s + chunk - 1).min(to))).collect();
    let total = ranges.len();
    let done = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<Vec<alloy::rpc::types::Log>> = stream::iter(ranges)
        .map(|(s, e)| {
            let done = &done;
            async move {
                // Sub-ranges still to fetch: a range with too many logs for one call is split in halves.
                let mut todo = vec![(s, e)];
                let mut out = Vec::new();
                while let Some((a, b)) = todo.pop() {
                    out.extend(fetch_range(provider, template, a, b, &mut todo).await?);
                }
                let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n % 100 == 0 || n == total {
                    eprintln!("      {n}/{total} chunks");
                }
                Ok::<_, anyhow::Error>(out)
            }
        })
        .buffer_unordered(3)
        .try_collect()
        .await?;
    Ok(results.into_iter().flatten().collect())
}

/// One `eth_getLogs` call with retries. When the RPC refuses the range for returning too many logs
/// (mevblocker: "query returned more than 10000 results", arb1: "logs matched by query exceeds limit of 10000"), pushes its two halves to `todo` and returns nothing.
async fn fetch_range(
    provider: &DynProvider,
    template: &Filter,
    s: u64,
    e: u64,
    todo: &mut Vec<(u64, u64)>,
) -> Result<Vec<alloy::rpc::types::Log>> {
    let filter = template.clone().from_block(s).to_block(e);
    let mut attempt = 0;
    loop {
        // Some calls hang until a 504 after 60 s: give up early and retry.
        let call = tokio::time::timeout(std::time::Duration::from_secs(12), provider.get_logs(&filter)).await;
        let res = match call {
            Ok(r) => r.map_err(|e| e.to_string()),
            Err(_) => Err("timeout".to_string()),
        };
        match res {
            Ok(l) => return Ok(l),
            // arb1: a filter with several addresses or topics may span at most N blocks ("query spans 2000000
            // blocks (…), but only 100000 are allowed for this request"): split into ranges of N.
            Err(err) if e > s && err.contains("but only ") && err.contains("are allowed") => {
                let allowed: u64 = err
                    .split("but only ")
                    .nth(1)
                    .and_then(|x| x.split_whitespace().next())
                    .and_then(|x| x.parse().ok())
                    .filter(|n: &u64| *n > 0 && *n < e - s + 1)
                    .unwrap_or((e - s + 1) / 2);
                let mut a = s;
                let mut parts = vec![];
                while a <= e {
                    let b = (a + allowed - 1).min(e);
                    parts.push((a, b));
                    a = b + 1;
                }
                todo.extend(parts.into_iter().rev());
                return Ok(vec![]);
            }
            Err(err) if e > s && (err.contains("more than 10000 results") || err.contains("exceeds limit of 10000") || err.contains("-32005")) => {
                let mid = s + (e - s) / 2;
                todo.push((mid + 1, e));
                todo.push((s, mid));
                return Ok(vec![]);
            }
            // Cloudflare rate limits (HTTP 429, "error code: 1015") last a few minutes: keep waiting
            // up to ~10 minutes instead of losing the whole scan.
            Err(err) if attempt < 10 || (err.contains("429") && attempt < 22) => {
                attempt += 1;
                if attempt >= 6 {
                    eprintln!("      retry {attempt} for blocks {s}..{e}: {}", err.trim());
                }
                let cap = if err.contains("429") { 60_000 } else { 20_000 };
                tokio::time::sleep(std::time::Duration::from_millis((400u64 << attempt.min(10)).min(cap))).await;
            }
            Err(err) => bail!("eth_getLogs {s}..{e}: {err}"),
        }
    }
}

/// The log's own block timestamp, when the RPC fills it: arb1.arbitrum.io sends `"blockTimestamp": "0x0"`.
pub(crate) fn log_ts(log: &alloy::rpc::types::Log) -> Option<u64> {
    log.block_timestamp.filter(|t| *t > 0)
}

/// Blocks between two anchors of `interp_ts`: about 3.5 hours on Arbitrum, about 7 days on Ethereum.
const TS_ANCHOR_STEP: u64 = 50_000;

/// Timestamp of block `n` interpolated between the anchor blocks around it (cached), for scans with many
/// events where an exact lookup per block would cost one call each. Exact at the anchors; on an L2 the
/// error is a few minutes at most, below the daily and hourly buckets it feeds. Near the head, exact.
pub(crate) async fn interp_ts(provider: &DynProvider, cache: &mut HashMap<u64, u64>, n: u64) -> Result<u64> {
    let a = n / TS_ANCHOR_STEP * TS_ANCHOR_STEP;
    let b = a + TS_ANCHOR_STEP;
    let get = |k: u64| {
        let cached = cache.get(&k).copied();
        async move {
            match cached {
                Some(t) => Ok::<_, anyhow::Error>((k, t, false)),
                None => Ok((k, retry(|| block_timestamp(provider, k)).await?, true)),
            }
        }
    };
    let (_, ta, new_a) = get(a.max(1)).await?;
    let tb = match get(b).await {
        Ok((_, t, new_b)) => {
            if new_b {
                cache.insert(b, t);
            }
            t
        }
        // past the head: exact lookup
        Err(_) => return retry(|| block_timestamp(provider, n)).await,
    };
    if new_a {
        cache.insert(a.max(1), ta);
    }
    Ok(ta + ((tb.saturating_sub(ta)) as f64 * (n - a) as f64 / TS_ANCHOR_STEP as f64).round() as u64)
}

pub(crate) async fn block_timestamp(provider: &DynProvider, n: u64) -> Result<u64> {
    let b = provider.get_block_by_number(n.into()).await?.with_context(|| format!("block {n} not found"))?;
    Ok(b.header.timestamp)
}

// ---------- DefiLlama prices ----------

pub(crate) fn llama_id(cfg: &ChainConfig, token: &str) -> String {
    if token.eq_ignore_ascii_case(&NATIVE_TOKEN.to_string()) {
        cfg.llama_native.to_string()
    } else {
        format!("{}:{}", cfg.llama_chain, token.to_lowercase())
    }
}

#[derive(Deserialize)]
struct LlamaPrice {
    timestamp: u64,
    price: f64,
}
#[derive(Deserialize)]
struct LlamaCoin {
    #[serde(default)]
    prices: Vec<LlamaPrice>,
    #[serde(default)]
    price: Option<f64>,
}
#[derive(Deserialize)]
struct LlamaResponse {
    coins: HashMap<String, LlamaCoin>,
}

pub(crate) async fn llama_current(http: &reqwest::Client, ids: &[String]) -> Result<HashMap<String, f64>> {
    let url = format!("https://coins.llama.fi/prices/current/{}", ids.join(","));
    let r: LlamaResponse = http.get(&url).send().await?.error_for_status()?.json().await?;
    Ok(r.coins.into_iter().filter_map(|(k, c)| Some((k, c.price?))).collect())
}

/// Prices at the requested timestamps, keyed by (coin id, requested timestamp).
/// DefiLlama returns the closest stored point; we keep it if it is within 6 hours.
pub(crate) async fn llama_historical(
    http: &reqwest::Client,
    wanted: BTreeMap<String, Vec<u64>>,
) -> Result<HashMap<(String, u64), f64>> {
    // Requests of at most ~100 timestamps (URL length).
    let mut batches: Vec<BTreeMap<String, Vec<u64>>> = vec![];
    let mut cur: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut n = 0;
    for (coin, mut ts) in wanted {
        ts.sort();
        ts.dedup();
        for t in ts {
            cur.entry(coin.clone()).or_default().push(t);
            n += 1;
            if n == 100 {
                batches.push(std::mem::take(&mut cur));
                n = 0;
            }
        }
    }
    if !cur.is_empty() {
        batches.push(cur);
    }
    let total = batches.len();
    let out: Vec<Vec<((String, u64), f64)>> = stream::iter(batches.into_iter().enumerate())
        .map(|(i, batch)| async move {
            let coins = serde_json::to_string(&batch)?;
            let mut attempt = 0;
            let resp: LlamaResponse = loop {
                let r = http
                    .get("https://coins.llama.fi/batchHistorical")
                    .query(&[("coins", coins.as_str()), ("searchWidth", "6h")])
                    .send()
                    .await
                    .and_then(|r| r.error_for_status());
                match r {
                    Ok(r) => break r.json().await?,
                    Err(e) if attempt < 4 => {
                        attempt += 1;
                        tokio::time::sleep(std::time::Duration::from_secs(2 << attempt)).await;
                        if attempt == 4 {
                            eprintln!("      retrying DefiLlama batch: {e}");
                        }
                    }
                    Err(e) => return Err(anyhow::Error::new(e).context("DefiLlama batchHistorical")),
                }
            };
            if (i + 1) % 20 == 0 || i + 1 == total {
                eprintln!("      {}/{total} price batches", i + 1);
            }
            let mut res = vec![];
            for (coin, ts_list) in batch {
                let Some(c) = resp.coins.get(&coin) else { continue };
                for t in ts_list {
                    let best = c.prices.iter().min_by_key(|p| p.timestamp.abs_diff(t));
                    if let Some(p) = best.filter(|p| p.timestamp.abs_diff(t) <= 6 * 3600) {
                        res.push(((coin.clone(), t), p.price));
                    }
                }
            }
            Ok::<_, anyhow::Error>(res)
        })
        .buffer_unordered(3)
        .try_collect()
        .await?;
    Ok(out.into_iter().flatten().collect())
}

// ---------- Delay between LT crossing and liquidation ----------

/// Average block time of the chain being collected, set by `chain_config`.
static BLOCK_TIME: std::sync::OnceLock<f64> = std::sync::OnceLock::new();

/// Search window back from the liquidation block: a power of two of blocks covering about 9 days
/// (2^16 blocks on Ethereum, 2^22 on Arbitrum).
fn delay_window() -> u64 {
    let bt = *BLOCK_TIME.get().unwrap_or(&12.0);
    ((9.0 * 86_400.0 / bt).ceil() as u64).next_power_of_two()
}

/// One archive call with a 12 s timeout, retried on rate limits and timeouts.
async fn archive<T, E: std::fmt::Display, Fut>(f: impl Fn() -> Fut) -> Result<T, String>
where
    Fut: std::future::Future<Output = Result<T, E>>,
{
    retry(|| async {
        match tokio::time::timeout(std::time::Duration::from_secs(12), f()).await {
            Ok(r) => r.map_err(|e| e.to_string()),
            Err(_) => Err("timed out".to_string()),
        }
    })
    .await
}

/// Top tick from vault storage slot 0 (`vaultVariables`): bit 2 = sign (1 = positive), bits 3–21 = absolute value.
/// Same layout on T1 to T4 (checked on 16/12/2026 against VaultResolver.topTick for vaults 1, 11, 13, 44, 46, 52, 141).
async fn top_tick_at(p: &DynProvider, vault: Address, n: u64) -> Result<i64, String> {
    let w = archive(|| p.get_storage_at(vault, U256::ZERO).block_id(BlockId::number(n)).into_future()).await?;
    let x = w.as_limbs()[0];
    let abs = ((x >> 3) & ((1 << 19) - 1)) as i64;
    Ok(if (x >> 2) & 1 == 1 { abs } else { -abs })
}

/// An oracle reader valid at the liquidation block: the oracle address stored in slot 1 (T1 vaults) or the
/// current oracle, with `getExchangeRateLiquidate()` or, on old oracles, `getExchangeRate()`.
#[derive(Clone, Copy)]
struct OracleReader {
    oracle: Address,
    legacy: bool,
}

async fn oracle_price(p: &DynProvider, r: OracleReader, n: u64) -> Result<f64, String> {
    let c = IFluidOracleRates::new(r.oracle, p);
    let at = BlockId::number(n);
    let v = if r.legacy {
        archive(|| async { c.getExchangeRate().block(at).call().await }).await?
    } else {
        archive(|| async { c.getExchangeRateLiquidate().block(at).call().await }).await?
    };
    let v = f(v);
    if v > 0.0 { Ok(v) } else { Err("zero price".into()) }
}

async fn find_oracle(p: &DynProvider, vault: Address, current: Address, n: u64) -> Option<OracleReader> {
    let slot1 = archive(|| p.get_storage_at(vault, U256::from(1)).block_id(BlockId::number(n)).into_future()).await.ok()?;
    let stored = Address::from_word(B256::from(slot1 >> 96));
    let mut candidates = vec![];
    if !is_zero(stored) {
        candidates.push(stored);
    }
    if !candidates.contains(&current) {
        candidates.push(current);
    }
    for oracle in candidates {
        for legacy in [false, true] {
            let r = OracleReader { oracle, legacy };
            if oracle_price(p, r, n).await.is_ok() {
                return Some(r);
            }
        }
    }
    None
}

/// Liquidations further than this many blocks from a calibration point are left unknown (about 4 weeks:
/// 200 000 blocks on Ethereum).
fn calibration_span() -> u64 {
    (2_400_000.0 / *BLOCK_TIME.get().unwrap_or(&12.0)) as u64
}

fn delay_unknown() -> DelayOut {
    DelayOut { s: None, status: "unknown".into(), c: None }
}

/// First step for one liquidation block of one vault.
///
/// A position at tick t is liquidatable when 1.0015^t > P × c, with P the oracle liquidation price and
/// c = LT × colExchangePrice / debtExchangePrice (raw amounts vs normal amounts), which drifts only with interest.
/// The top tick read just before the block (`tb`) is the first tick to have crossed. A liquidation moves the
/// liquidated ticks to just under the liquidation tick, so when the top tick moved, the top tick right after it
/// (`ta`) gives c = 1.0015^ta / P(B). When it did not move (cascade, or a liquidator capping the amount),
/// c comes from a nearby calibration in phase 2.
enum Step {
    Done(DelayOut),
    NeedC { tb: i64, reader: OracleReader },
}

async fn delay_step(p: &DynProvider, v: &Vault, block: u64, ts: u64) -> Step {
    let (Ok(tb), Ok(ta)) = (top_tick_at(p, v.address, block - 1).await, top_tick_at(p, v.address, block).await) else {
        return Step::Done(delay_unknown());
    };
    let Some(reader) = find_oracle(p, v.address, v.oracle, block).await else { return Step::Done(delay_unknown()) };
    if tb <= ta {
        return Step::NeedC { tb, reader };
    }
    let Ok(p_b) = oracle_price(p, reader, block).await else { return Step::Done(delay_unknown()) };
    let c = 1.0015f64.powi(ta as i32) / p_b;
    let mut d = search_crossing(p, reader, block, ts, 1.0015f64.powi(tb as i32) / c).await;
    d.c = Some(c);
    Step::Done(d)
}

/// Searches back from `block` for the first block of the last run where the oracle price stayed under `threshold`.
async fn search_crossing(p: &DynProvider, reader: OracleReader, block: u64, ts: u64, threshold: f64) -> DelayOut {
    let liquidatable = |n: u64| async move { oracle_price(p, reader, n).await.map(|x| x < threshold) };
    match liquidatable(block - 1).await {
        Ok(false) => return DelayOut { s: Some(0), status: "same_block".into(), c: None },
        Ok(true) => {}
        Err(_) => return delay_unknown(),
    }
    // Exponential search back, then bisection between the last safe block and the first liquidatable one.
    let (mut hi, mut lo) = (block - 1, None);
    let mut k = 1u64;
    while k <= delay_window() {
        let n = block.saturating_sub(1 + k);
        match liquidatable(n).await {
            Ok(true) => hi = n,
            Ok(false) => {
                lo = Some(n);
                break;
            }
            Err(_) => return delay_unknown(),
        }
        k *= 2;
    }
    let Some(mut lo) = lo else {
        let start = archive(|| block_timestamp(p, block.saturating_sub(delay_window()))).await.ok();
        return DelayOut { s: start.map(|t| ts.saturating_sub(t)), status: "beyond".into(), c: None };
    };
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        match liquidatable(mid).await {
            Ok(true) => hi = mid,
            Ok(false) => lo = mid,
            Err(_) => return delay_unknown(),
        }
    }
    match archive(|| block_timestamp(p, hi)).await {
        Ok(t) => DelayOut { s: Some(ts.saturating_sub(t)), status: "ok".into(), c: None },
        Err(_) => delay_unknown(),
    }
}

/// Vault-blocks measured between two checkpoints of the delay cache.
const DELAY_CHUNK: usize = 100;

/// Delay cache, written after every chunk so a killed run keeps its work: `[[vault_id, block, delay], …]`.
type DelayCache = Vec<(u64, u64, DelayOut)>;

fn save_delay_cache(path: &Path, events: &[EventOut]) {
    let mut seen = HashSet::new();
    let rows: DelayCache = events
        .iter()
        .filter_map(|e| Some((e.vault_id, e.block, e.delay.clone()?)))
        .filter(|(id, b, _)| seen.insert((*id, *b)))
        .collect();
    let tmp = path.with_extension("json.tmp");
    let ok = serde_json::to_string(&rows).ok().and_then(|s| std::fs::write(&tmp, s).ok()).and_then(|_| std::fs::rename(&tmp, path).ok());
    if ok.is_none() {
        eprintln!("      could not write the delay cache {}", path.display());
    }
}

/// Measures the delay for liquidations without one yet, largest debt first, at most `budget` vault-blocks per run.
/// Results from earlier (possibly interrupted) runs are read back from `cache_path` first.
async fn measure_delays(
    p: &DynProvider,
    vaults: &[Vault],
    events: &mut [EventOut],
    budget: usize,
    now_block: u64,
    cache_path: &Path,
) {
    if let Some(cache) = std::fs::read_to_string(cache_path).ok().and_then(|s| serde_json::from_str::<DelayCache>(&s).ok()) {
        let map: HashMap<(u64, u64), DelayOut> = cache.into_iter().map(|(id, b, d)| ((id, b), d)).collect();
        let mut restored = 0;
        for e in events.iter_mut().filter(|e| e.delay.is_none()) {
            if let Some(d) = map.get(&(e.vault_id, e.block)) {
                e.delay = Some(d.clone());
                restored += 1;
            }
        }
        if restored > 0 {
            eprintln!("[4b] {restored} liquidation delays restored from {}", cache_path.display());
        }
    }
    let by_id: HashMap<u64, &Vault> = vaults.iter().map(|v| (v.meta_id, v)).collect();
    let mut groups: HashMap<(u64, u64), (u64, f64)> = HashMap::new();
    for e in events.iter().filter(|e| e.delay.is_none()) {
        let g = groups.entry((e.vault_id, e.block)).or_insert((e.ts, 0.0));
        g.1 += e.debt_usd.unwrap_or(0.0);
    }
    let mut todo: Vec<((u64, u64), (u64, f64))> = groups.into_iter().collect();
    todo.sort_by(|a, b| b.1.1.total_cmp(&a.1.1));
    let left = todo.len().saturating_sub(budget);
    todo.truncate(budget);
    if todo.is_empty() {
        save_delay_cache(cache_path, events);
        return;
    }
    eprintln!("[4b] LT → liquidation delay for {} vault-blocks ({left} left for later runs)…", todo.len());
    let total = todo.len();
    let todo: Vec<(&Vault, u64, u64)> =
        todo.into_iter().filter_map(|((id, block), (ts, _))| Some((*by_id.get(&id)?, block, ts))).collect();
    let mut done = 0;
    for chunk in todo.chunks(DELAY_CHUNK) {
        let results = delay_chunk(p, &by_id, events, chunk.to_vec(), now_block).await;
        for e in events.iter_mut() {
            if let Some(d) = results.get(&(e.vault_id, e.block)) {
                e.delay = Some(d.clone());
            }
        }
        save_delay_cache(cache_path, events);
        done += chunk.len();
        eprintln!("      {done}/{total} (saved)");
    }
}

/// One chunk: phase 1 (top tick moved: self-calibrated), then phase 2 (calibrated from neighbours).
async fn delay_chunk(
    p: &DynProvider,
    by_id: &HashMap<u64, &Vault>,
    events: &[EventOut],
    todo: Vec<(&Vault, u64, u64)>,
    now_block: u64,
) -> HashMap<(u64, u64), DelayOut> {
    // Phase 1: liquidations where the top tick moved give their own calibration.
    let steps: Vec<(&Vault, u64, u64, Step)> = stream::iter(todo)
        .map(|(v, block, ts)| async move { (v, block, ts, delay_step(p, v, block, ts).await) })
        .buffer_unordered(4)
        .collect()
        .await;
    let mut results: HashMap<(u64, u64), DelayOut> = HashMap::new();
    let mut need = vec![];
    // Calibration points: (vault, block) → c, from this run and from earlier runs.
    let mut calib: HashMap<u64, Vec<(u64, f64)>> = HashMap::new();
    for e in events.iter() {
        if let Some(c) = e.delay.as_ref().and_then(|d| d.c) {
            calib.entry(e.vault_id).or_default().push((e.block, c));
        }
    }
    for (v, block, ts, s) in steps {
        match s {
            Step::Done(d) => {
                if let Some(c) = d.c {
                    calib.entry(v.meta_id).or_default().push((block, c));
                }
                results.insert((v.meta_id, block), d);
            }
            Step::NeedC { tb, reader } => need.push((v, block, ts, tb, reader)),
        }
    }
    // Check of the tick model: c from liquidations close to now vs c from today's exchange prices.
    // Oracle prices are 1e27-scaled.
    let c_now = |v: &Vault| v.lt / 100.0 * v.supply_ex_price / v.borrow_ex_price / 1e27;
    let mut check: Vec<f64> = calib
        .iter()
        .flat_map(|(id, pts)| pts.iter().filter(|(b, _)| now_block - b < calibration_span() / 4).map(move |(_, c)| (*id, *c)))
        .filter_map(|(id, c)| Some(c / c_now(by_id.get(&id)?)))
        .filter(|x| x.is_finite())
        .collect();
    if !check.is_empty() {
        check.sort_by(f64::total_cmp);
        eprintln!(
            "      tick model check: c(liquidation) / c(today's exchange prices) median {:.4} over {} points",
            check[check.len() / 2],
            check.len()
        );
    }
    // Phase 2: the top tick did not move; take c from the nearest calibration of the vault, or from today's
    // exchange prices for recent liquidations.
    let phase2: Vec<((u64, u64), DelayOut)> = stream::iter(need)
        .map(|(v, block, ts, tb, reader)| {
            let near = calib
                .get(&v.meta_id)
                .and_then(|pts| pts.iter().min_by_key(|(b, _)| b.abs_diff(block)))
                .filter(|(b, _)| b.abs_diff(block) <= calibration_span())
                .map(|(_, c)| *c);
            let c = near.or_else(|| (now_block - block <= calibration_span()).then(|| c_now(v))).filter(|c| c.is_finite() && *c > 0.0);
            async move {
                let d = match c {
                    Some(c) => search_crossing(p, reader, block, ts, 1.0015f64.powi(tb as i32) / c).await,
                    None => delay_unknown(),
                };
                ((v.meta_id, block), d)
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;
    results.extend(phase2);
    results
}


// ---------- Ticks and branches ----------

/// NaN (token without a price) would be written as `null` and break the reload of the cache file: use 0.
fn finite(x: f64) -> f64 {
    if x.is_finite() { x } else { 0.0 }
}

/// Retries an RPC call on rate limits (HTTP 429) and timeouts, with exponential backoff.
pub(crate) async fn retry<T, E: std::fmt::Display, F, Fut>(mut call: F) -> Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let mut attempt = 0u32;
    loop {
        match call().await {
            Err(e) if attempt < 6 && {
                let m = e.to_string();
                ["429", "ate limit", "timed out", "502", "503", "504", "-32603", "nternal error"].iter().any(|k| m.contains(k))
            } => {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(500u64 << attempt)).await;
            }
            r => return r,
        }
    }
}

/// Debt per tick (top ticks first) and branch history of every vault with debt.
/// Failures on one vault are logged and leave that vault out: this data is a complement, not the core file.
async fn fetch_ticks_and_branches(
    provider: &DynProvider,
    ticks_resolver: Address,
    at: BlockId,
    vaults: &[Vault],
    metas: &[VaultMeta],
    decimals_of: &(dyn Fn(&Side) -> i32 + Sync),
) -> (BTreeMap<u64, Vec<TickRow>>, BTreeMap<u64, Vec<BranchRow>>) {
    const TICKS_PER_CALL: u64 = 200;
    const MAX_PAGES: usize = 15;
    let resolver = VaultTicksBranchesResolverJ::new(ticks_resolver, provider);
    let resolver = &resolver;
    let work: Vec<(&Vault, &VaultMeta)> =
        vaults.iter().zip(metas).filter(|(v, _)| v.total_borrow_raw > 0.0 && v.total_positions > 0).collect();
    let results: Vec<(u64, Vec<TickRow>, Vec<BranchRow>)> = stream::iter(work)
        .map(|(v, m)| async move {
            let col_dec = 10f64.powi(decimals_of(&v.col));
            let debt_dec = 10f64.powi(decimals_of(&v.debt));
            let usd = |raw: f64, unit: Option<f64>, dec: f64| unit.map(|p| p * raw / dec).unwrap_or(f64::NAN);
            // Ticks, from the top tick down.
            let mut ticks: Vec<TickRow> = vec![];
            let mut seen = HashSet::new();
            let mut from = alloy::primitives::I256::try_from(v.top_tick).unwrap_or_default();
            for _ in 0..MAX_PAGES {
                let r = match retry(|| async { resolver.getTicksDebt(v.address, from, U256::from(TICKS_PER_CALL)).block(at).call().await }).await {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("      getTicksDebt vault {}: {e}", v.meta_id);
                        break;
                    }
                };
                let before = ticks.len();
                for t in &r.ticksDebt_ {
                    let tick: i64 = t.tick.try_into().unwrap_or(0);
                    let (debt, col) = (f(t.debtNormal), f(t.collateralNormal));
                    if debt <= 0.0 || !seen.insert(tick) {
                        continue;
                    }
                    let ltv = if col > 0.0 { debt / (col * v.oracle_price_liquidate) * 100.0 } else { f64::INFINITY };
                    let debt_usd = usd(debt, m.debt.unit_usd, debt_dec);
                    if !ltv.is_finite() || !debt_usd.is_finite() {
                        continue;
                    }
                    ticks.push((tick, (ltv * 1e4).round() / 1e4, debt_usd, finite(usd(col, m.collateral.unit_usd, col_dec))));
                }
                if (r.ticksDebt_.len() as u64) < TICKS_PER_CALL || ticks.len() == before || r.toTick_ >= from {
                    break;
                }
                from = r.toTick_;
            }
            // Branches.
            let mut branches: Vec<BranchRow> = vec![];
            match retry(|| async { resolver.getVaultsBranchesDebt(vec![v.address]).block(at).call().await }).await {
                Ok(r) => {
                    for b in r.into_iter().flat_map(|x| x.branchDebt) {
                        branches.push((
                            b.branchId.saturating_to(),
                            b.status.saturating_to::<u64>() as u8,
                            b.tick.try_into().unwrap_or(0),
                            finite(usd(f(b.debtNormal), m.debt.unit_usd, debt_dec)),
                            finite(usd(f(b.collateralNormal), m.collateral.unit_usd, col_dec)),
                        ));
                    }
                }
                Err(e) => eprintln!("      getVaultsBranchesDebt vault {}: {e}", v.meta_id),
            }
            (v.meta_id, ticks, branches)
        })
        .buffer_unordered(3)
        .collect()
        .await;
    let mut ticks = BTreeMap::new();
    let mut branches = BTreeMap::new();
    for (id, t, b) in results {
        if !t.is_empty() {
            ticks.insert(id, t);
        }
        if !b.is_empty() {
            branches.insert(id, b);
        }
    }
    eprintln!("      ticks for {} vaults, branches for {} vaults", ticks.len(), branches.len());
    (ticks, branches)
}

// ---------- Positions ----------

async fn fetch_positions(
    provider: &DynProvider,
    at: BlockId,
    vaults: &[Vault],
    metas: &[VaultMeta],
    decimals_of: &(dyn Fn(&Side) -> i32 + Sync),
) -> Result<Vec<PositionRow>> {
    let resolver = VaultPositionsResolverJ::new(POSITIONS_RESOLVER, provider);
    let resolver = &resolver;
    let work: Vec<(&Vault, &VaultMeta)> =
        vaults.iter().zip(metas).filter(|(v, _)| v.total_borrow_raw > 0.0 && v.total_positions > 0).collect();
    let total = work.len();
    let rows: Vec<Vec<PositionRow>> = stream::iter(work.into_iter().enumerate())
        .map(|(i, (v, m))| async move {
            // NFT ids, page by page.
            let mut ids: Vec<U256> = vec![];
            let mut page = 0u64;
            loop {
                let r = retry(|| async {
                    resolver.getAllVaultNftIdsPaged(v.address, U256::from(page)).block(at).call().await.map_err(|e| e.to_string())
                })
                .await
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("getAllVaultNftIdsPaged vault {}", v.meta_id))?;
                ids.extend(r.nftIds_);
                if !r.hasNextPage_ {
                    break;
                }
                page += 1;
            }
            let mut out = vec![];
            for chunk in ids.chunks(250) {
                let ps = retry(|| async {
                    resolver.getVaultPositionsForNftIds(chunk.to_vec(), v.address).block(at).call().await.map_err(|e| e.to_string())
                })
                .await
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("getVaultPositionsForNftIds vault {}", v.meta_id))?;
                for p in ps {
                    let (supply, borrow) = (f(p.supply), f(p.borrow));
                    if borrow <= 0.0 {
                        continue;
                    }
                    // oraclePriceLiquidate: raw debt units per raw collateral unit.
                    let ltv = if supply > 0.0 { borrow / (supply * v.oracle_price_liquidate) * 100.0 } else { f64::INFINITY };
                    let debt_units = borrow / 10f64.powi(decimals_of(&v.debt));
                    let col_units = supply / 10f64.powi(decimals_of(&v.col));
                    let debt_usd = m.debt.unit_usd.map(|p| p * debt_units).unwrap_or(f64::NAN);
                    let col_usd = m.collateral.unit_usd.map(|p| p * col_units).unwrap_or(f64::NAN);
                    if !debt_usd.is_finite() || !ltv.is_finite() {
                        continue;
                    }
                    out.push((v.meta_id, (ltv * 1e4).round() / 1e4, debt_usd, finite(col_usd)));
                }
            }
            if (i + 1) % 25 == 0 || i + 1 == total {
                eprintln!("      {}/{total} vaults", i + 1);
            }
            Ok::<_, anyhow::Error>(out)
        })
        .buffer_unordered(6)
        .try_collect()
        .await?;
    Ok(rows.into_iter().flatten().collect())
}
