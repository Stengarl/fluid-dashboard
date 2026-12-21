//! History and P&L of the positions on Fluid DEX, written to `<out>/<chainId>/dex-positions.json` (read by
//! `dashboard/dex-positions.html`). Run `dex` first: this command reads `dex.json`, `dex-history.json` and
//! `dex-hourly.json`.
//!
//! On Fluid nobody deposits into a DEX directly: the liquidity providers are the smart vaults (T2: smart collateral,
//! T3: smart debt, T4: both), and a position is a vault NFT. DEX events carry no user, so positions come from the
//! vaults' `LogOperate(user, nftId, colAmt, debtAmt, to)`: on a smart side the amount is in DEX shares.
//!
//! **Pool history** (one sample per day at noon UTC, plus the snapshot block), read from the pools themselves because
//! the DexResolver did not exist at old blocks, through archive `eth_call`s batched in Multicall3:
//! - `getPricesAndExchangePrices()` returns its result by reverting with `FluidDexPricesAndExchangeRates(pex)`;
//! - `getCollateralReserves(geometricMean, upperRange, lowerRange, supplyExPrice0, supplyExPrice1)` and
//!   `getDebtReserves(…, borrowExPrice0, borrowExPrice1)` take the pex values (amounts in 12 decimals);
//! - total shares: storage slots 2 (`_totalSupplyShares`) and 4 (`_totalBorrowShares`), lower 128 bits.
//!
//! **P&L per share of each pool side**, between two samples, in USD (DefiLlama prices at noon UTC):
//! - price: start token amounts per share × change in token prices (the rebalancing-free "hold" part);
//! - interest: Liquidity Layer supply (collateral) or borrow (debt) exchange price growth;
//! - fees: swap volume of the interval (hourly series) × current fee × (1 − revenue cut), split between the
//!   collateral and debt pools in proportion to the value of their imaginary reserves (the router fills a swap
//!   from both pools so that their prices stay equal, i.e. in proportion to their liquidity);
//! - LVR (Milionis et al.): σ²/8 × value of the imaginary reserves, σ² being the realized variance of the pool
//!   price over the interval (sum of squared hourly log returns of the fee-corrected swap price);
//! - residual: actual change in value per share minus the four terms above (model error, intraday rebalancing
//!   versus holding the start amounts, dynamic fees, center price moves).
//!
//! On the debt side the holder owes the tokens: price and interest count against him, fees reduce the debt,
//! and LVR is a cost as on the collateral side.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, Bytes, I256, U256};
use alloy::providers::DynProvider;
use alloy::sol_types::{SolCall, SolEvent};
use anyhow::{Context, Result, bail};
use futures::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};

use crate::liquidations::positions_abi::VaultPositionsResolverJ;
use crate::liquidations::{
    POSITIONS_RESOLVER, archive_rpc_url, block_at, block_timestamp, chain_config, f, lc, llama_current, llama_historical, llama_id, retry, scan_logs,
};
use crate::onchain;

alloy::sol! {
    #[sol(rpc)]
    interface IMulticall3P {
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
    }
    interface IDexPool {
        function getPricesAndExchangePrices() external;
        function getCollateralReserves(uint256 geometricMean_, uint256 upperRange_, uint256 lowerRange_, uint256 token0SupplyExchangePrice_, uint256 token1SupplyExchangePrice_) external view returns (uint256, uint256, uint256, uint256);
        function getDebtReserves(uint256 geometricMean_, uint256 upperRange_, uint256 lowerRange_, uint256 token0BorrowExchangePrice_, uint256 token1BorrowExchangePrice_) external view returns (uint256, uint256, uint256, uint256, uint256, uint256);
        function readFromStorage(bytes32 slot_) external view returns (uint256 result_);
    }
    event LogOperate(address user_, uint256 nftId_, int256 colAmt_, int256 debtAmt_, address to_);
}

const MULTICALL3: Address = alloy::primitives::address!("0xcA11bde05977b3631167028862bE2a173976CA11");
const DAY: u64 = 86_400;

// ---------- Cache of the daily pool samples ----------

/// Raw pool state at one sample, in token units: see `PoolRow` indices below.
type PoolRow = Vec<f64>;
mod ix {
    pub const PRICE: usize = 0;
    pub const CENTER: usize = 1;
    pub const UPPER: usize = 2;
    pub const LOWER: usize = 3;
    pub const SUP_EX0: usize = 4;
    pub const BOR_EX0: usize = 5;
    pub const SUP_EX1: usize = 6;
    pub const BOR_EX1: usize = 7;
    pub const COL_REAL0: usize = 8;
    pub const COL_REAL1: usize = 9;
    pub const COL_IMAG0: usize = 10;
    pub const COL_IMAG1: usize = 11;
    pub const DEBT0: usize = 12;
    pub const DEBT1: usize = 13;
    pub const DEBT_IMAG0: usize = 16;
    pub const DEBT_IMAG1: usize = 17;
    pub const COL_SHARES: usize = 18;
    pub const DEBT_SHARES: usize = 19;
    pub const LEN: usize = 20;
}

#[derive(Serialize, Deserialize, Clone)]
struct Sample {
    day: u64,
    block: u64,
    ts: u64,
    /// DEX address → raw row (absent when the pool did not exist yet or a call failed).
    pools: BTreeMap<String, PoolRow>,
}

#[derive(Serialize, Deserialize)]
struct PoolDaysFile {
    chain_id: u64,
    samples: Vec<Sample>,
    /// Token → UTC day → USD price at noon (DefiLlama), on top of the `dex-history.json` cache.
    prices: BTreeMap<String, BTreeMap<u64, f64>>,
    operate_scanned_to_block: u64,
    operates: Vec<OperateRow>,
}

/// (vault address, nft id, block, ts, colAmt, debtAmt) with amounts in raw units (as f64).
type OperateRow = (String, u64, u64, u64, f64, f64);

// ---------- Inputs from `dex` ----------

#[derive(Deserialize)]
struct DexIn {
    id: u64,
    address: String,
    token0: TokenIn,
    token1: TokenIn,
    fee_pct: f64,
    revenue_cut_pct: f64,
    vaults: Vec<VaultIn>,
}
#[derive(Deserialize, Clone)]
struct TokenIn {
    address: String,
    symbol: String,
    price_usd: Option<f64>,
}
#[derive(Deserialize, Clone)]
struct VaultIn {
    id: u64,
    address: String,
    vault_type: u8,
    side: String,
    other: String,
}
#[derive(Deserialize)]
struct DexFileIn {
    block: u64,
    block_timestamp: u64,
    dexes: Vec<DexIn>,
}
#[derive(Deserialize)]
struct HistIn {
    prices: BTreeMap<String, BTreeMap<u64, f64>>,
}
#[derive(Deserialize)]
struct HourlyIn {
    pools: BTreeMap<String, Vec<(u64, f64, f64, f64, u32)>>,
}

// ---------- Output ----------

/// Per-share series of one pool side, aligned with `samples` (null before the pool existed or with no shares).
/// `c[i]` = [price, interest, fees, lvr, residual] between samples i−1 and i, USD per share, as contributions to
/// the holder's P&L except `lvr`, a cost (P&L = price + interest + fees − lvr + residual).
#[derive(Serialize, Default)]
struct SideOut {
    /// Value per share (collateral) or debt per share (debt side), USD.
    v: Vec<Option<f64>>,
    /// Token amounts per share at each sample.
    a0: Vec<Option<f64>>,
    a1: Vec<Option<f64>>,
    shares: Vec<Option<f64>>,
    c: Vec<Option<[f64; 5]>>,
}

#[derive(Serialize)]
struct PoolOut {
    id: u64,
    address: String,
    token0: String,
    token1: String,
    fee_pct: f64,
    revenue_cut_pct: f64,
    /// Pool price (token1 per token0) at each sample.
    price: Vec<Option<f64>>,
    /// Realized variance of the pool price over each interval.
    rv: Vec<Option<f64>>,
    /// Swap volume of each interval, USD.
    volume: Vec<Option<f64>>,
    /// USD value of the imaginary reserves at each sample: [collateral, debt].
    vimag: Vec<Option<[f64; 2]>>,
    col: SideOut,
    debt: SideOut,
}

#[derive(Serialize)]
struct LegOut {
    /// "smart" (DEX shares) or "normal" (a token).
    kind: String,
    /// DEX address for a smart leg, token symbol for a normal one.
    dex: Option<String>,
    token: Option<String>,
    /// Current amount: shares (smart) or token units.
    current: f64,
}

#[derive(Serialize)]
struct PositionOut {
    nft: u64,
    vault_id: u64,
    vault: String,
    vault_type: u8,
    owner: String,
    col: LegOut,
    debt: LegOut,
    /// [sample index the op is valued at, ts, block, col delta, debt delta, kind (0 operate, 1 adjustment)],
    /// amounts in shares (smart leg) or token units (normal leg).
    ops: Vec<(usize, u64, u64, f64, f64, u8)>,
}

#[derive(Serialize)]
struct PositionsFile {
    generated_at: u64,
    chain_id: u64,
    block: u64,
    block_timestamp: u64,
    /// [day, block, ts] of every sample; the last one is the snapshot block.
    samples: Vec<(u64, u64, u64)>,
    pools: Vec<PoolOut>,
    positions: Vec<PositionOut>,
    notes: Vec<String>,
}

fn load<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let s = std::fs::read_to_string(path).with_context(|| format!("reading {} (run `dex` first)", path.display()))?;
    serde_json::from_str(&s).with_context(|| format!("parsing {}", path.display()))
}

fn word(data: &[u8], i: usize) -> Option<f64> {
    data.get(32 * i..32 * (i + 1)).map(|w| f(U256::from_be_slice(w)))
}

fn word_u(data: &[u8], i: usize) -> Option<U256> {
    data.get(32 * i..32 * (i + 1)).map(U256::from_be_slice)
}

/// 7 significant digits: enough for sums over thousands of positions, and the file stays small.
fn r7(x: f64) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return x;
    }
    format!("{x:.6e}").parse().unwrap_or(x)
}

fn r7o(x: Option<f64>) -> Option<f64> {
    x.map(r7)
}

fn i256f(v: I256) -> f64 {
    v.to_string().parse().unwrap_or(f64::NAN)
}


async fn multicall(p: &DynProvider, calls: Vec<IMulticall3P::Call3>, block: u64) -> Result<Vec<IMulticall3P::Result3>> {
    let mc = IMulticall3P::new(MULTICALL3, p);
    retry(|| {
        let call = mc.aggregate3(calls.clone()).block(BlockId::number(block));
        async move {
            match tokio::time::timeout(std::time::Duration::from_secs(30), call.call()).await {
                Ok(r) => r.map_err(|e| e.to_string()),
                Err(_) => Err("timed out".to_string()),
            }
        }
    })
    .await
    .map_err(anyhow::Error::msg)
}

/// State of every pool at one block (pools that do not exist yet or fail are left out). Pools go in batches
/// of 8: the reserve maths is heavy and a larger Multicall3 call runs out of the RPC's eth_call gas cap.
async fn sample_pools(p: &DynProvider, dexes: &[Address], block: u64) -> Result<BTreeMap<String, PoolRow>> {
    let mut out = BTreeMap::new();
    for chunk in dexes.chunks(8) {
        out.extend(sample_pool_batch(p, chunk, block).await?);
    }
    Ok(out)
}

async fn sample_pool_batch(p: &DynProvider, dexes: &[Address], block: u64) -> Result<BTreeMap<String, PoolRow>> {
    let pex_calls = dexes
        .iter()
        .map(|d| IMulticall3P::Call3 {
            target: *d,
            allowFailure: true,
            callData: Bytes::from(IDexPool::getPricesAndExchangePricesCall {}.abi_encode()),
        })
        .collect();
    let pex = multicall(p, pex_calls, block).await?;
    // The pex comes back as revert data: 4-byte selector + 9 words.
    let mut ok: Vec<(Address, Vec<U256>)> = vec![];
    for (d, r) in dexes.iter().zip(pex) {
        let data = r.returnData.as_ref();
        if r.success || data.len() < 4 + 9 * 32 {
            continue;
        }
        let w: Vec<U256> = (0..9).filter_map(|i| word_u(&data[4..], i)).collect();
        ok.push((*d, w));
    }
    let mut calls = vec![];
    for (d, w) in &ok {
        let (gm, up, lo) = (w[4], w[2], w[3]);
        calls.push(IMulticall3P::Call3 {
            target: *d,
            allowFailure: true,
            callData: Bytes::from(IDexPool::getCollateralReservesCall::new((gm, up, lo, w[5], w[7])).abi_encode()),
        });
        calls.push(IMulticall3P::Call3 {
            target: *d,
            allowFailure: true,
            callData: Bytes::from(IDexPool::getDebtReservesCall::new((gm, up, lo, w[6], w[8])).abi_encode()),
        });
        for slot in [2u64, 4] {
            calls.push(IMulticall3P::Call3 {
                target: *d,
                allowFailure: true,
                callData: Bytes::from(IDexPool::readFromStorageCall::new((B256::from(U256::from(slot)),)).abi_encode()),
            });
        }
    }
    let res = if calls.is_empty() { vec![] } else { multicall(p, calls, block).await? };
    let mask = (U256::from(1) << 128) - U256::from(1);
    let mut out = BTreeMap::new();
    for (k, (d, w)) in ok.iter().enumerate() {
        let r: Vec<&IMulticall3P::Result3> = res[4 * k..4 * k + 4].iter().collect();
        // Pools without smart debt revert getDebtReserves (FluidDexError 51053): no debt then.
        if !(r[0].success && r[2].success && r[3].success) {
            continue;
        }
        let (c, dr) = (r[0].returnData.as_ref(), r[1].returnData.as_ref());
        let shares = |x: &IMulticall3P::Result3| word_u(x.returnData.as_ref(), 0).map(|v| f(v & mask) / 1e18);
        let mut row = vec![0.0; ix::LEN];
        let px = |v: U256| f(v) / 1e27;
        row[ix::PRICE] = px(w[0]);
        row[ix::CENTER] = px(w[1]);
        row[ix::UPPER] = px(w[2]);
        row[ix::LOWER] = px(w[3]);
        // Exchange prices: 1e12 precision.
        row[ix::SUP_EX0] = f(w[5]) / 1e12;
        row[ix::BOR_EX0] = f(w[6]) / 1e12;
        row[ix::SUP_EX1] = f(w[7]) / 1e12;
        row[ix::BOR_EX1] = f(w[8]) / 1e12;
        // Reserves are in 12-decimal adjusted amounts: / 1e12 gives token units whatever the token decimals.
        for i in 0..4 {
            row[ix::COL_REAL0 + i] = word(c, i).unwrap_or(f64::NAN) / 1e12;
        }
        for i in 0..6 {
            row[ix::DEBT0 + i] = if r[1].success { word(dr, i).unwrap_or(f64::NAN) / 1e12 } else { 0.0 };
        }
        row[ix::COL_SHARES] = shares(r[2]).unwrap_or(0.0);
        row[ix::DEBT_SHARES] = shares(r[3]).unwrap_or(0.0);
        if row.iter().all(|x| x.is_finite()) {
            out.insert(lc(*d), row);
        }
    }
    Ok(out)
}

pub async fn run(
    http: &reqwest::Client,
    _provider: &DynProvider, // every read here is historical: the archive RPC is used throughout
    chain_id: u64,
    logs_rpc: Option<String>,
    out_dir: &Path,
) -> Result<()> {
    let cfg = chain_config(chain_id)?;
    let dir = out_dir.join(chain_id.to_string());
    let dex_file: DexFileIn = load(&dir.join("dex.json"))?;
    let hist: HistIn = load(&dir.join("dex-history.json"))?;
    let hourly: HourlyIn = load(&dir.join("dex-hourly.json"))?;
    let archive_rpc = archive_rpc_url(&cfg, logs_rpc.as_deref())?;
    let archive = onchain::connect(&archive_rpc)?;
    // Log scans and block headers: the log RPC (on Ethereum the same node as the archive RPC).
    let logs_rpc = logs_rpc.or(cfg.default_logs_rpc.map(str::to_owned)).context("no log RPC: pass --logs-rpc")?;
    let logs_provider = onchain::connect(&logs_rpc)?;
    let cache_path = dir.join("dex-pool-days.json");
    let mut cache: PoolDaysFile = std::fs::read_to_string(&cache_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|c: &PoolDaysFile| c.chain_id == chain_id)
        .unwrap_or(PoolDaysFile {
            chain_id,
            samples: vec![],
            prices: BTreeMap::new(),
            operate_scanned_to_block: cfg.dex_start_block - 1,
            operates: vec![],
        });
    let save = |c: &PoolDaysFile| -> Result<()> { Ok(std::fs::write(&cache_path, serde_json::to_string(c)?)?) };

    let block = dex_file.block;
    let block_ts = dex_file.block_timestamp;
    let dex_addrs: Vec<Address> = dex_file.dexes.iter().map(|d| d.address.parse().unwrap()).collect();
    if std::env::var("DEXPOS_CHECK").is_ok() {
        // Raw pool reads against the DexResolver values of `dex.json` (same block).
        #[derive(Deserialize)]
        struct C { address: String, col: CC, debt: CD, price: f64 }
        #[derive(Deserialize)]
        struct CC { real: [f64; 2], imaginary: [f64; 2], total_shares: f64 }
        #[derive(Deserialize)]
        struct CD { debt: [f64; 2], imaginary: [f64; 2], total_shares: f64 }
        #[derive(Deserialize)]
        struct F { dexes: Vec<C> }
        let fdx: F = load(&dir.join("dex.json"))?;
        let rows = sample_pools(&archive, &dex_addrs, block).await?;
        let mut worst = 0f64;
        for c in &fdx.dexes {
            let Some(r) = rows.get(&c.address) else { eprintln!("missing {}", c.address); continue };
            let pairs = [
                (r[ix::COL_REAL0], c.col.real[0]), (r[ix::COL_REAL1], c.col.real[1]),
                (r[ix::COL_IMAG0], c.col.imaginary[0]), (r[ix::COL_IMAG1], c.col.imaginary[1]),
                (r[ix::DEBT0], c.debt.debt[0]), (r[ix::DEBT1], c.debt.debt[1]),
                (r[ix::DEBT_IMAG0], c.debt.imaginary[0]), (r[ix::DEBT_IMAG1], c.debt.imaginary[1]),
                (r[ix::COL_SHARES], c.col.total_shares), (r[ix::DEBT_SHARES], c.debt.total_shares), (r[ix::PRICE], c.price),
            ];
            for (k, (a, b)) in pairs.iter().enumerate() {
                let rel = if b.abs() > 1e-9 { (a / b - 1.0).abs() } else { a.abs() };
                if rel > 1e-6 { eprintln!("{} field {k}: raw {a} resolver {b}", c.address); }
                worst = worst.max(rel);
            }
        }
        eprintln!("checked {} pools, worst relative gap {worst:e}", rows.len());
        return Ok(());
    }

    // 1. Daily pool samples at noon UTC (archive), cached.
    let start_ts = retry(|| block_timestamp(&logs_provider, cfg.dex_start_block)).await?;
    let first_day = start_ts / DAY;
    let last_day = (block_ts - 12 * 3600) / DAY;
    let known: std::collections::HashSet<u64> = cache.samples.iter().map(|s| s.day).collect();
    let todo: Vec<u64> = (first_day..=last_day).filter(|d| !known.contains(d)).collect();
    eprintln!("[1/5] pool samples: {} new days (noon UTC) via {archive_rpc}…", todo.len());
    let anchor = (block, block_ts);
    let total = todo.len();
    for (k, chunk) in todo.chunks(20).enumerate() {
        let got: Vec<Option<Sample>> = stream::iter(chunk.iter().copied())
            .map(|day| {
                let (archive, dex_addrs, headers, cfg) = (&archive, &dex_addrs, &logs_provider, &cfg);
                async move {
                    let one = async {
                        let ts_target = day * DAY + 12 * 3600;
                        let b = block_at(headers, cfg, ts_target, anchor).await?;
                        let ts = retry(|| block_timestamp(headers, b)).await?;
                        let pools = sample_pools(archive, dex_addrs, b).await?;
                        Ok::<_, anyhow::Error>(Sample { day, block: b, ts, pools })
                    };
                    // A failed day is skipped and retried on the next run.
                    one.await.inspect_err(|e| eprintln!("      day {day} failed (retried next run): {e}")).ok()
                }
            })
            .buffer_unordered(4)
            .collect()
            .await;
        cache.samples.extend(got.into_iter().flatten());
        cache.samples.sort_by_key(|s| s.day);
        save(&cache)?;
        eprintln!("      {}/{total} days", ((k + 1) * 20).min(total));
    }
    // The snapshot block as the last sample (not cached).
    let now_pools = sample_pools(&archive, &dex_addrs, block).await.context("pool state at the snapshot block")?;
    let mut samples = cache.samples.clone();
    samples.push(Sample { day: block_ts / DAY, block, ts: block_ts, pools: now_pools });
    if let Some(d) = dex_file.dexes.iter().find(|d| d.id == 1) {
        if let Some(r) = samples.last().unwrap().pools.get(&d.address) {
            eprintln!(
                "      check DEX 1 at the snapshot: col shares {:.2}, col real {:.2} / {:.2}, price {:.6}",
                r[ix::COL_SHARES], r[ix::COL_REAL0], r[ix::COL_REAL1], r[ix::PRICE]
            );
        }
    }

    // 2. LogOperate of the smart vaults (incremental).
    let mut vaults: BTreeMap<String, (VaultIn, Option<String>, Option<String>)> = BTreeMap::new();
    for d in &dex_file.dexes {
        for v in &d.vaults {
            let e = vaults.entry(v.address.clone()).or_insert((v.clone(), None, None));
            if v.side == "col" {
                e.1 = Some(d.address.clone());
            } else {
                e.2 = Some(d.address.clone());
            }
        }
    }
    let vault_addrs: Vec<Address> = vaults.keys().map(|a| a.parse().unwrap()).collect();
    let from = cache.operate_scanned_to_block + 1;
    eprintln!("[2/5] LogOperate of {} smart vaults, blocks {from}..={block}…", vault_addrs.len());
    let logs = scan_logs(&logs_provider, &vault_addrs, &[LogOperate::SIGNATURE_HASH], from, block, cfg.logs_chunk).await?;
    let mut ts_cache: HashMap<u64, u64> = HashMap::new();
    for log in logs {
        let Ok(e) = LogOperate::decode_log_data(log.data()) else { continue };
        let n = log.block_number.unwrap_or_default();
        let ts = match crate::liquidations::log_ts(&log) {
            Some(t) => t,
            None => crate::liquidations::interp_ts(&logs_provider, &mut ts_cache, n).await?,
        };
        cache.operates.push((lc(log.address()), e.nftId_.saturating_to(), n, ts, i256f(e.colAmt_), i256f(e.debtAmt_)));
    }
    cache.operates.sort_by_key(|o| (o.2, o.1));
    cache.operates.dedup();
    cache.operate_scanned_to_block = block;
    save(&cache)?;
    eprintln!("      {} operations in total", cache.operates.len());

    // 3. Current positions of the smart vaults.
    eprintln!("[3/5] current positions…");
    // The snapshot block is hours old by now: past publicnode's non-archive window, so use the archive RPC.
    let resolver = VaultPositionsResolverJ::new(POSITIONS_RESOLVER, archive.clone());
    let resolver = &resolver;
    let at = BlockId::number(block);
    let current: Vec<(String, Vec<(u64, String, f64, f64)>)> = stream::iter(vaults.keys().cloned())
        .map(|va| async move {
            let addr: Address = va.parse().unwrap();
            let mut ids = vec![];
            let mut page = 0u64;
            loop {
                let r = retry(|| async { resolver.getAllVaultNftIdsPaged(addr, U256::from(page)).block(at).call().await.map_err(|e| e.to_string()) })
                    .await
                    .map_err(anyhow::Error::msg)
                    .with_context(|| format!("getAllVaultNftIdsPaged {va}"))?;
                ids.extend(r.nftIds_);
                if !r.hasNextPage_ {
                    break;
                }
                page += 1;
            }
            let mut out = vec![];
            for chunk in ids.chunks(250) {
                let ps = retry(|| async {
                    resolver.getVaultPositionsForNftIds(chunk.to_vec(), addr).block(at).call().await.map_err(|e| e.to_string())
                })
                .await
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("getVaultPositionsForNftIds {va}"))?;
                for p in ps {
                    out.push((p.nftId.saturating_to(), lc(p.owner), f(p.supply), f(p.borrow)));
                }
            }
            Ok::<_, anyhow::Error>((va, out))
        })
        .buffer_unordered(4)
        .try_collect()
        .await?;

    // Liquidation blocks per vault (from `liquidations.json`, if present), to date the shares a position lost
    // without an operation of its own.
    // Also the token and decimals of the normal legs (T2 debt, T3 collateral).
    let mut liq_blocks: HashMap<String, Vec<(u64, u64)>> = HashMap::new();
    let mut normal_leg: HashMap<(String, bool), (String, u8)> = HashMap::new();
    if let Ok(s) = std::fs::read_to_string(dir.join("liquidations.json")) {
        #[derive(Deserialize)]
        struct L {
            tokens: BTreeMap<String, LT>,
            vaults: Vec<LV>,
            events: Vec<LE>,
        }
        #[derive(Deserialize)]
        struct LT {
            symbol: String,
            decimals: u8,
        }
        #[derive(Deserialize)]
        struct LS {
            tokens: Vec<String>,
            smart: bool,
        }
        #[derive(Deserialize)]
        struct LV {
            id: u64,
            address: String,
            collateral: LS,
            debt: LS,
        }
        #[derive(Deserialize)]
        struct LE {
            vault_id: u64,
            block: u64,
            ts: u64,
        }
        if let Ok(l) = serde_json::from_str::<L>(&s) {
            for v in &l.vaults {
                for (is_col, side) in [(true, &v.collateral), (false, &v.debt)] {
                    if let (false, Some(t)) = (side.smart, side.tokens.first().and_then(|a| l.tokens.get(a))) {
                        normal_leg.insert((v.address.clone(), is_col), (t.symbol.clone(), t.decimals));
                    }
                }
            }
            let addr_of: HashMap<u64, String> = l.vaults.iter().map(|v| (v.id, v.address.clone())).collect();
            for e in l.events {
                if let Some(a) = addr_of.get(&e.vault_id) {
                    liq_blocks.entry(a.clone()).or_default().push((e.block, e.ts));
                }
            }
            for v in liq_blocks.values_mut() {
                v.sort();
            }
        }
    }

    // 4. Prices: noon UTC of every sample day, for every token of a pool with shares.
    let mut tokens: BTreeMap<String, TokenIn> = BTreeMap::new();
    for d in &dex_file.dexes {
        tokens.insert(d.token0.address.clone(), d.token0.clone());
        tokens.insert(d.token1.address.clone(), d.token1.clone());
    }
    let price_of = |tok: &str, day: u64, cache: &PoolDaysFile| -> Option<f64> {
        hist.prices.get(tok).and_then(|m| m.get(&day)).or_else(|| cache.prices.get(tok).and_then(|m| m.get(&day))).copied()
    };
    let mut wanted: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut want_keys = vec![];
    for s in &cache.samples {
        for d in &dex_file.dexes {
            let Some(r) = s.pools.get(&d.address) else { continue };
            if r[ix::COL_SHARES] <= 0.0 && r[ix::DEBT_SHARES] <= 0.0 {
                continue;
            }
            for t in [&d.token0.address, &d.token1.address] {
                if price_of(t, s.day, &cache).is_none() && !want_keys.contains(&(t.clone(), s.day)) {
                    want_keys.push((t.clone(), s.day));
                    wanted.entry(llama_id(&cfg, t)).or_default().push(s.day * DAY + 12 * 3600);
                }
            }
        }
    }
    eprintln!("[4/5] {} missing daily prices (DefiLlama)…", want_keys.len());
    if !want_keys.is_empty() {
        match llama_historical(http, wanted).await {
            Ok(found) => {
                for (t, day) in &want_keys {
                    // Absent prices are stored as NaN-free misses: retried next run.
                    if let Some(p) = found.get(&(llama_id(&cfg, t), day * DAY + 12 * 3600)) {
                        cache.prices.entry(t.clone()).or_default().insert(*day, *p);
                    }
                }
                save(&cache)?;
            }
            Err(e) => eprintln!("      warning: DefiLlama prices failed (retried next run): {e}"),
        }
    }
    let missing_now: Vec<String> = tokens.values().filter(|t| t.price_usd.is_none()).map(|t| llama_id(&cfg, &t.address)).collect();
    let now_prices = if missing_now.is_empty() { HashMap::new() } else { llama_current(http, &missing_now).await.unwrap_or_default() };

    // 5. Per-share series and positions.
    eprintln!("[5/5] per-share P&L series and positions…");
    let n = samples.len();
    let mut pools_out = vec![];
    for d in &dex_file.dexes {
        let (t0, t1) = (&d.token0, &d.token1);
        // USD prices per sample, with fallbacks: the other token × pool price, then the last known price.
        let mut p0s: Vec<Option<f64>> = vec![None; n];
        let mut p1s: Vec<Option<f64>> = vec![None; n];
        for (i, s) in samples.iter().enumerate() {
            let is_now = i == n - 1;
            let get = |t: &TokenIn| {
                if is_now {
                    t.price_usd.or_else(|| now_prices.get(&llama_id(&cfg, &t.address)).copied())
                } else {
                    price_of(&t.address, s.day, &cache)
                }
            };
            let (mut a, mut b) = (get(t0), get(t1));
            if let Some(r) = s.pools.get(&d.address) {
                if a.is_none() {
                    a = b.map(|b| b * r[ix::PRICE]);
                }
                if b.is_none() && r[ix::PRICE] > 0.0 {
                    b = a.map(|a| a / r[ix::PRICE]);
                }
            }
            p0s[i] = a;
            p1s[i] = b;
        }
        for v in [&mut p0s, &mut p1s] {
            let mut last = None;
            for x in v.iter_mut() {
                if x.is_some() { last = *x } else { *x = last }
            }
            let mut next = None;
            for x in v.iter_mut().rev() {
                if x.is_some() { next = *x } else { *x = next }
            }
        }
        let hours = hourly.pools.get(&d.address).map(|v| v.as_slice()).unwrap_or(&[]);
        let fee = d.fee_pct / 100.0;
        let lp_share = 1.0 - d.revenue_cut_pct / 100.0;
        let mut out = PoolOut {
            id: d.id,
            address: d.address.clone(),
            token0: t0.symbol.clone(),
            token1: t1.symbol.clone(),
            fee_pct: d.fee_pct,
            revenue_cut_pct: d.revenue_cut_pct,
            price: vec![None; n],
            rv: vec![None; n],
            volume: vec![None; n],
            vimag: vec![None; n],
            col: SideOut::default(),
            debt: SideOut::default(),
        };
        for side in [&mut out.col, &mut out.debt] {
            side.v = vec![None; n];
            side.a0 = vec![None; n];
            side.a1 = vec![None; n];
            side.shares = vec![None; n];
            side.c = vec![None; n];
        }
        let mut h = 0usize;
        for i in 0..n {
            let Some(r) = samples[i].pools.get(&d.address) else { continue };
            let (Some(p0), Some(p1)) = (p0s[i], p1s[i]) else { continue };
            out.price[i] = Some(r[ix::PRICE]);
            let vimag = [r[ix::COL_IMAG0] * p0 + r[ix::COL_IMAG1] * p1, r[ix::DEBT_IMAG0] * p0 + r[ix::DEBT_IMAG1] * p1];
            out.vimag[i] = Some(vimag);
            for (k, side) in [&mut out.col, &mut out.debt].into_iter().enumerate() {
                let (sh, x0, x1) = if k == 0 {
                    (r[ix::COL_SHARES], r[ix::COL_REAL0], r[ix::COL_REAL1])
                } else {
                    (r[ix::DEBT_SHARES], r[ix::DEBT0], r[ix::DEBT1])
                };
                if sh > 0.0 {
                    side.shares[i] = Some(sh);
                    side.a0[i] = Some(x0 / sh);
                    side.a1[i] = Some(x1 / sh);
                    side.v[i] = Some((x0 * p0 + x1 * p1) / sh);
                }
            }
            // Interval (i−1, i]: hourly swaps and realized variance.
            let t_prev = if i > 0 { samples[i - 1].ts } else { 0 };
            let t_now = samples[i].ts;
            let (mut rv, mut vol) = (0.0, 0.0);
            while h < hours.len() && hours[h].0 * 3600 + 3599 <= t_prev {
                h += 1;
            }
            let mut j = h;
            while j < hours.len() && hours[j].0 * 3600 <= t_now {
                let row = hours[j];
                if row.0 * 3600 + 3599 > t_prev {
                    if j > 0 {
                        let r = (row.1 / hours[j - 1].1).ln();
                        if r.is_finite() {
                            rv += r * r;
                        }
                    }
                    vol += row.2 * p0 + row.3 * p1;
                }
                j += 1;
            }
            if i == 0 {
                continue;
            }
            let Some(rp) = samples[i - 1].pools.get(&d.address) else { continue };
            let (Some(q0), Some(q1)) = (p0s[i - 1], p1s[i - 1]) else { continue };
            out.rv[i] = Some(rv);
            out.volume[i] = Some(vol);
            let vimag_prev = [rp[ix::COL_IMAG0] * q0 + rp[ix::COL_IMAG1] * q1, rp[ix::DEBT_IMAG0] * q0 + rp[ix::DEBT_IMAG1] * q1];
            let vimag_tot = vimag_prev[0] + vimag_prev[1];
            let fees_lp = vol * fee * lp_share;
            for (k, side) in [&mut out.col, &mut out.debt].into_iter().enumerate() {
                let (sh, a0, a1, e0, e1, e0n, e1n) = if k == 0 {
                    (rp[ix::COL_SHARES], rp[ix::COL_REAL0], rp[ix::COL_REAL1], rp[ix::SUP_EX0], rp[ix::SUP_EX1], r[ix::SUP_EX0], r[ix::SUP_EX1])
                } else {
                    (rp[ix::DEBT_SHARES], rp[ix::DEBT0], rp[ix::DEBT1], rp[ix::BOR_EX0], rp[ix::BOR_EX1], r[ix::BOR_EX0], r[ix::BOR_EX1])
                };
                let (Some(v_prev), Some(v_now)) = (side.v[i - 1], side.v[i]) else { continue };
                if sh <= 0.0 {
                    continue;
                }
                let (a0, a1) = (a0 / sh, a1 / sh);
                let sign = if k == 0 { 1.0 } else { -1.0 };
                let price = sign * (a0 * (p0 - q0) + a1 * (p1 - q1));
                let growth = |e_new: f64, e_old: f64| if e_old > 0.0 { e_new / e_old - 1.0 } else { 0.0 };
                let interest = sign * (a0 * growth(e0n, e0) * p0 + a1 * growth(e1n, e1) * p1);
                let w = if vimag_tot > 0.0 { vimag_prev[k] / vimag_tot } else { 0.0 };
                let fees = fees_lp * w / sh;
                let lvr = rv / 8.0 * vimag_prev[k] / sh;
                let actual = sign * (v_now - v_prev);
                let resid = actual - price - interest - fees + lvr;
                let c = [price, interest, fees, lvr, resid];
                if c.iter().all(|x| x.is_finite()) {
                    side.c[i] = Some(c);
                }
            }
        }
        pools_out.push(out);
    }

    // Positions: operations per NFT, current amounts and adjustments (shares lost or gained without an operation).
    let sample_after = |ts: u64| samples.iter().position(|s| s.ts >= ts).unwrap_or(n - 1);
    let mut by_nft: BTreeMap<(String, u64), Vec<&OperateRow>> = BTreeMap::new();
    for o in &cache.operates {
        by_nft.entry((o.0.clone(), o.1)).or_default().push(o);
    }
    let mut positions = vec![];
    let mut n_adjust = 0;
    for (va, list) in &current {
        let Some((v, col_dex, debt_dex)) = vaults.get(va) else { continue };
        // Normal legs: token and decimals from `liquidations.json`, else the vault label and 18 decimals.
        let normal = |is_col: bool| -> (String, f64) {
            normal_leg.get(&(va.clone(), is_col)).map(|(s, d)| (s.clone(), *d as f64)).unwrap_or((v.other.clone(), 18.0))
        };
        let (col_label, col_scale) = if col_dex.is_some() { (None, 18.0) } else { let (s, d) = normal(true); (Some(s), d) };
        let (debt_label, debt_scale) = if debt_dex.is_some() { (None, 18.0) } else { let (s, d) = normal(false); (Some(s), d) };
        for (nft, owner, supply, borrow) in list {
            let ops_raw = by_nft.get(&(va.clone(), *nft)).cloned().unwrap_or_default();
            if ops_raw.is_empty() && *supply == 0.0 && *borrow == 0.0 {
                continue;
            }
            let mut ops: Vec<(usize, u64, u64, f64, f64, u8)> = ops_raw
                .iter()
                .map(|o| (sample_after(o.3), o.3, o.2, o.4 / 10f64.powf(col_scale), o.5 / 10f64.powf(debt_scale), 0u8))
                .collect();
            let cur_col = supply / 10f64.powf(col_scale);
            let cur_debt = borrow / 10f64.powf(debt_scale);
            let sum_col: f64 = ops.iter().map(|o| o.3).sum();
            let sum_debt: f64 = ops.iter().map(|o| o.4).sum();
            let (dc, dd) = (cur_col - sum_col, cur_debt - sum_debt);
            let tol = |cur: f64, sum: f64| 1e-6 * cur.abs().max(sum.abs()).max(1e-9);
            if dc.abs() > tol(cur_col, sum_col) || dd.abs() > tol(cur_debt, sum_debt) {
                n_adjust += 1;
                let last_block = ops.last().map(|o| o.2).unwrap_or(0);
                // Date it at the vault's first liquidation after the position's last operation, else at the snapshot.
                let (b, t) = liq_blocks
                    .get(va)
                    .and_then(|l| l.iter().find(|(b, _)| *b > last_block).copied())
                    .unwrap_or((block, block_ts));
                ops.push((sample_after(t), t, b, dc, dd, 1));
            }
            positions.push(PositionOut {
                nft: *nft,
                vault_id: v.id,
                vault: va.clone(),
                vault_type: v.vault_type,
                owner: owner.clone(),
                col: LegOut {
                    kind: if col_dex.is_some() { "smart" } else { "normal" }.into(),
                    dex: col_dex.clone(),
                    token: col_label.clone(),
                    current: cur_col,
                },
                debt: LegOut {
                    kind: if debt_dex.is_some() { "smart" } else { "normal" }.into(),
                    dex: debt_dex.clone(),
                    token: debt_label.clone(),
                    current: cur_debt,
                },
                ops,
            });
        }
    }
    positions.sort_by_key(|p| std::cmp::Reverse(p.nft));
    if positions.is_empty() {
        bail!("no position found on the smart vaults");
    }

    let generated_at = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let file = PositionsFile {
        generated_at,
        chain_id,
        block,
        block_timestamp: block_ts,
        samples: samples.iter().map(|s| (s.day, s.block, s.ts)).collect(),
        pools: pools_out,
        positions,
        notes: vec![
            "Positions: NFTs of the smart vaults (T2 smart collateral, T3 smart debt, T4 both), from their LogOperate events; a smart leg counts DEX shares. Only the DEX legs get a P&L: the normal leg of a T2 / T3 position (a plain token) is shown but not valued.".into(),
            "Pool samples: one per day at noon UTC plus the snapshot block, read from the pools with archive calls (getPricesAndExchangePrices, getCollateralReserves, getDebtReserves, total shares from storage). USD prices: DefiLlama at noon UTC.".into(),
            "P&L per share between two samples: price (start token amounts × price change), interest (Liquidity Layer exchange prices), fees (hourly swap volume × current fee × (1 − revenue cut), split between the collateral and debt pools by the value of their imaginary reserves), LVR (σ²/8 × value of the imaginary reserves, σ² = realized variance of the hourly fee-corrected swap price) and a residual that closes the gap with the actual change in value per share.".into(),
            "An operation is valued at the first sample after it. Shares a position lost or gained without an operation of its own (liquidations, vault-level rate effects) appear as an adjustment, dated at the vault's first liquidation after the position's last operation when there is one, otherwise at the snapshot.".into(),
            "Fees use the current fee of each pool: pools with a dynamic fee are approximated. LVR is an expected loss under a diffusion model, not measured trade by trade.".into(),
        ],
    };
    let mut file = file;
    for p in &mut file.pools {
        for v in [&mut p.price, &mut p.rv, &mut p.volume] {
            v.iter_mut().for_each(|x| *x = r7o(*x));
        }
        p.vimag.iter_mut().flatten().for_each(|x| x.iter_mut().for_each(|y| *y = r7(*y)));
        for side in [&mut p.col, &mut p.debt] {
            for v in [&mut side.v, &mut side.a0, &mut side.a1, &mut side.shares] {
                v.iter_mut().for_each(|x| *x = r7o(*x));
            }
            side.c.iter_mut().flatten().for_each(|x| x.iter_mut().for_each(|y| *y = r7(*y)));
        }
    }
    for pos in &mut file.positions {
        for o in &mut pos.ops {
            o.3 = r7(o.3);
            o.4 = r7(o.4);
        }
    }
    let path = dir.join("dex-positions.json");
    std::fs::write(&path, serde_json::to_string(&file)?)?;
    eprintln!(
        "      {} samples, {} pools, {} positions ({} with an adjustment) → {}",
        file.samples.len(),
        file.pools.len(),
        file.positions.len(),
        n_adjust,
        path.display()
    );
    Ok(())
}
