//! DEX v2 (D3 / D4 concentrated-liquidity pools on the FluidDexV2 singleton), written to
//! `<out>/<chainId>/dex-v2.json` and read by `dashboard/dex-v2.html`.
//!
//! Sources (Ethereum only for now):
//! - **Pools**: `FluidDexV2Resolver.getAllPermissionedDexesEntireData()`: pool key (pair, LP fee, tick spacing,
//!   controller), tick, sqrt price, active liquidity, fee config (static / dynamic, protocol fee, protocol cut) and
//!   the singleton's base state of each token (float, Liquidity supply and borrow with their limits, payout headroom).
//! - **Liquidity profile**: `FluidDexV2D3D4PositionResolver.getLiquidityAmounts()` from the current tick up and down.
//!   Each returned `(tick, liquidity)` is the active liquidity from that tick to the next one in the scan direction.
//! - **Activity**: `LogSwapIn` / `LogSwapOut` / `LogDeposit` / `LogWithdraw` / `LogBorrow` / `LogPayback` on the
//!   proxy since its deployment (block 26,243,693), via `eth_getLogs`. The swap events have no indexed field.
//! - **USD prices**: DefiLlama (current and noon UTC of each day).
//!
//! Units (see `constantVariables.sol` of the D3/D4 modules): pool math runs in "raw adjusted" amounts, i.e. 9-decimal
//! amounts divided by the token's Liquidity exchange price (supply price for D3, borrow price for D4, 1e12 precision).
//! So the tick price is `P_market * ep0 / ep1`. Fees are 1e6 based (100 = 0.01 %), the protocol cut is a whole
//! percent of the LP fee. Event amounts are in token decimals; swapIn fees are in the output token, swapOut fees in
//! the input token.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, U256, address};
use alloy::providers::DynProvider;
use alloy::sol_types::SolEvent;
use anyhow::{Context, Result};
use futures::{StreamExt, stream};
use serde::Serialize;

use crate::liquidations::{block_timestamp, chain_config, f, lc, llama_current, llama_historical, llama_id, scan_logs};
use crate::onchain::{self, NATIVE_TOKEN};

pub(crate) mod abi {
    // Hand-written from the verified ABI (abi/DexV2Resolver.json): `DexVariables2` has 25 fields, one more than
    // alloy's tuple limit. All its fields are static, so splitting it into two nested structs keeps the same encoding.
    alloy::sol! {
        #[derive(Debug)]
        struct DexKey { address token0; address token1; uint24 fee; uint24 tickSpacing; address controller; }
        struct D1D2Key { address token0; address token1; bytes32 salt; }
        struct DexConfig { uint256 dexType; bytes32 dexId; DexKey d3d4Key; D1D2Key d1d2Key; }
        struct DexVariables { int256 currentTick; uint256 currentSqrtPriceX96; uint256 feeGrowthGlobal0X102; uint256 feeGrowthGlobal1X102; }
        struct DexVariables2a {
            uint256 protocolFee0To1; uint256 protocolFee1To0; uint256 protocolCutFee; uint256 token0Decimals;
            uint256 token1Decimals; uint256 activeLiquidity; bool poolAccountingFlag; bool fetchDynamicFeeFlag;
            uint256 feeVersion; uint256 lpFee; uint256 maxDecayTime; uint256 priceImpactToFeeDivisionFactor;
        }
        struct DexVariables2b {
            uint256 minFee; uint256 maxFee; int256 netPriceImpact; uint256 lastUpdateTimestamp; uint256 decayTimeRemaining;
            int256 netPriceImpactNow; uint256 decayTimeRemainingNow; uint256 zeroPriceImpactPrice0To1X96;
            uint256 minFeeKinkPrice0To1X96; uint256 maxFeeKinkPrice0To1X96; uint256 zeroPriceImpactPrice1To0X96;
            uint256 minFeeKinkPrice1To0X96; uint256 maxFeeKinkPrice1To0X96;
        }
        struct DexPoolStateRaw { uint256 dexVariablesPacked; uint256 dexVariables2Packed; DexVariables dexVariablesUnpacked; DexVariables2a v2a; DexVariables2b v2b; }
        struct DexPoolState { bytes32 dexId; uint256 dexPriceParsed; DexPoolStateRaw dexPoolStateRaw; }
        struct UserSupplyData {
            bool modeWithInterest; bool isSupplyPaused; bool isWithdrawPaused; bool isPaused; uint256 supply; uint256 withdrawalLimit;
            uint256 lastUpdateTimestamp; uint256 expandPercent; uint256 expandDuration; uint256 baseWithdrawalLimit;
            uint256 withdrawableUntilLimit; uint256 withdrawable; uint256 decayEndTimestamp; uint256 decayAmount;
        }
        struct UserBorrowData {
            bool modeWithInterest; bool isBorrowPaused; bool isPaybackPaused; bool isPaused; uint256 borrow; uint256 borrowLimit;
            uint256 lastUpdateTimestamp; uint256 expandPercent; uint256 expandDuration; uint256 baseBorrowLimit;
            uint256 maxBorrowLimit; uint256 borrowableUntilLimit; uint256 borrowable; uint256 borrowLimitUtilization;
        }
        struct RateDataV1 { address token; uint256 kink; uint256 rateAtUtilizationZero; uint256 rateAtUtilizationKink; uint256 rateAtUtilizationMax; }
        struct RateDataV2 { address token; uint256 kink1; uint256 kink2; uint256 rateAtUtilizationZero; uint256 rateAtUtilizationKink1; uint256 rateAtUtilizationKink2; uint256 rateAtUtilizationMax; }
        struct RateData { uint256 version; RateDataV1 rateDataV1; RateDataV2 rateDataV2; }
        struct OverallTokenDataV2 {
            uint256 borrowRate; uint256 supplyRate; uint256 fee; bool isSupplyPaused; bool isWithdrawPaused; bool isBorrowPaused;
            bool isPaybackPaused; bool isPaused; uint256 lastStoredUtilization; uint256 storageUpdateThreshold;
            uint256 lastUpdateTimestamp; uint256 supplyExchangePrice; uint256 borrowExchangePrice; uint256 supplyRawInterest;
            uint256 supplyInterestFree; uint256 borrowRawInterest; uint256 borrowInterestFree; uint256 totalSupply;
            uint256 totalBorrow; uint256 revenue; uint256 maxUtilization; RateData rateData;
        }
        struct TokenBaseState {
            uint256 floatBalance; uint256 maxCap; int256 unaccountedBorrow; UserSupplyData dexSupplyAtLiquidity;
            UserBorrowData dexBorrowAtLiquidity; OverallTokenDataV2 liquidityTokenData; uint256 availableForSwapOut;
            uint256 availableForSwapOutWithdraw; uint256 availableForSwapOutBorrow;
        }
        struct DexEntireData { DexConfig dexConfig; DexPoolState dexPoolState; TokenBaseState token0BaseState; TokenBaseState token1BaseState; }
        struct TickLiquidity { int24 tick; uint256 liquidity; }

        #[sol(rpc)]
        interface IDexV2Resolver {
            function getAllPermissionedDexesEntireData() external view returns (DexEntireData[] memory infos_);
        }
        #[sol(rpc)]
        interface IDexV2PositionResolver {
            function getLiquidityAmounts(uint256 dexType_, DexKey memory dexKey_, int24 startTick_, int24 endTick_, uint256 startLiquidity_) external view returns (TickLiquidity[] memory);
        }

        event LogSwapIn(uint256 dexType, bytes32 dexId, address user, bool is0to1, uint256 amountIn, uint256 amountOut, uint256 protocolFee, uint256 lpFee);
        event LogSwapOut(uint256 dexType, bytes32 dexId, address user, bool is0to1, uint256 amountIn, uint256 amountOut, uint256 protocolFee, uint256 lpFee);
        event LogDeposit(uint256 indexed dexType, bytes32 indexed dexId, address indexed user, int24 tickLower, int24 tickUpper, bytes32 positionSalt, uint256 amount0, uint256 amount1, uint256 feeAccruedToken0, uint256 feeAccruedToken1, uint256 liquidityIncreaseRaw);
        event LogWithdraw(uint256 indexed dexType, bytes32 indexed dexId, address indexed user, int24 tickLower, int24 tickUpper, bytes32 positionSalt, uint256 amount0, uint256 amount1, uint256 feeAccruedToken0, uint256 feeAccruedToken1, uint256 liquidityDecreaseRaw);
        event LogBorrow(uint256 indexed dexType, bytes32 indexed dexId, address indexed user, int24 tickLower, int24 tickUpper, bytes32 positionSalt, uint256 amount0, uint256 amount1, uint256 feeAccruedToken0, uint256 feeAccruedToken1, uint256 liquidityIncreaseRaw);
        event LogPayback(uint256 indexed dexType, bytes32 indexed dexId, address indexed user, int24 tickLower, int24 tickUpper, bytes32 positionSalt, uint256 amount0, uint256 amount1, uint256 feeAccruedToken0, uint256 feeAccruedToken1, uint256 liquidityDecreaseRaw);
    }
}
use abi::{IDexV2PositionResolver, IDexV2Resolver};

/// FluidDexV2 proxy and periphery on Ethereum (docs.fluid.instadapp.io/contracts/contract-addresses.html,
/// ABIs verified on Sourcify).
const DEX_V2: Address = address!("0xaBE4D5AA1Bb188f4B5d3a1aE3B8ec5e300A78261");
const RESOLVER: Address = address!("0x143c3927EaF0e50a59b1651C2Eb1e37FB62Aa2a9");
const POS_RESOLVER: Address = address!("0x985d815a6aA7aD9c4c52E008CbC84577B8efe8f5");
const MONEY_MARKET: Address = address!("0x92fC6445a6d57fCA94c3B847E80504B95e2D9e2F");
const ROUTER: Address = address!("0xF10EF09D71eF87cC2a63DE6B130CC150Ae3c56B4");
/// Block of the proxy's creation transaction.
const DEPLOY_BLOCK: u64 = 26_243_693;
const MIN_TICK: i32 = -887_272;
const MAX_TICK: i32 = 887_272;
/// `fee` of a DexKey whose LP fee is set by the controller.
const DYNAMIC_FEE_KEY: u32 = 0xFF_FFFF;
/// Bands (±%) around the pool price for the "liquidity near the price" figures.
const BANDS: [f64; 5] = [0.1, 0.5, 1.0, 2.0, 5.0];

// ---------- Output format (read by dashboard/dex-v2.html) ----------

#[derive(Serialize, Clone)]
struct TokenOut {
    address: String,
    symbol: String,
    decimals: u8,
    price_usd: Option<f64>,
}

/// The singleton's view of one token: one Liquidity position for all D3/D4 pools (and the Money Market's use of them).
#[derive(Serialize)]
struct TokenStateOut {
    token: String,
    symbol: String,
    supply_apr_pct: f64,
    borrow_apr_pct: f64,
    utilization_pct: f64,
    max_utilization_pct: f64,
    /// DEX v2 supply at Liquidity (D3 side) and its withdrawal limit, token units.
    supply: f64,
    withdrawal_limit: f64,
    withdrawable: f64,
    /// DEX v2 borrow at Liquidity (D4 side) and its limits, token units.
    borrow: f64,
    borrow_limit: f64,
    max_borrow_limit: f64,
    borrowable: f64,
    /// Borrow cap set by the market's max utilization (token units), not a percentage.
    borrow_limit_utilization: f64,
    expand_pct: f64,
    expand_duration_s: u64,
    float_balance: f64,
    max_cap: f64,
    unaccounted_borrow: f64,
    /// Largest payout of one swap: D3 (supply leg), D4 (borrow leg), any pool type.
    swap_out_d3: f64,
    swap_out_d4: f64,
    swap_out_any: f64,
    paused: Vec<String>,
}

#[derive(Serialize)]
struct SegmentOut {
    /// Market prices (token1 per token0) at the segment bounds.
    p_lo: f64,
    p_hi: f64,
    amount0: f64,
    amount1: f64,
    usd: f64,
}

#[derive(Serialize)]
struct BandOut {
    pct: f64,
    usd: f64,
    share_pct: f64,
}

#[derive(Serialize, Default, Clone)]
struct Stats {
    swaps: u64,
    volume_usd: f64,
    lp_fees_usd: f64,
    protocol_fees_usd: f64,
}

#[derive(Serialize)]
struct PositionOut {
    owner: String,
    owner_label: String,
    p_lo: f64,
    p_hi: f64,
    in_range: bool,
    amount0: f64,
    amount1: f64,
    usd: f64,
    share_pct: f64,
    opened: u64,
}

#[derive(Serialize)]
struct PoolOut {
    key: String,
    dex_type: u8,
    dex_id: String,
    token0: String,
    token1: String,
    pair: String,
    /// LP fee of the key in % (`null` for a dynamic-fee key).
    fee_tier_pct: Option<f64>,
    tick_spacing: u32,
    controller: Option<String>,
    lp_fee_pct: f64,
    fee_version: u8,
    fetch_dynamic_fee: bool,
    min_fee_pct: f64,
    max_fee_pct: f64,
    max_decay_time_s: u64,
    impact_divisor: u64,
    net_price_impact_now_pct: f64,
    protocol_fee_0to1_pct: f64,
    protocol_fee_1to0_pct: f64,
    protocol_cut_pct: f64,
    pool_accounting: bool,
    current_tick: i64,
    /// Pool price and market price (DefiLlama), token1 per token0.
    price: f64,
    market_price: Option<f64>,
    deviation_pct: Option<f64>,
    /// Drift of the tick price from the exchange prices alone: ep0 / ep1 − 1 (%), see the module docs.
    ep_drift_pct: f64,
    active_liquidity: f64,
    in_range: bool,
    reserves: [f64; 2],
    tvl_usd: f64,
    /// Lowest and highest prices with liquidity.
    p_min: Option<f64>,
    p_max: Option<f64>,
    bands: Vec<BandOut>,
    segments: Vec<SegmentOut>,
    stats_24h: Stats,
    stats_7d: Stats,
    stats_30d: Stats,
    stats_all: Stats,
    /// LP fees of the last 7 / 30 days, annualised, over the current TVL (%).
    fee_apr_7d_pct: Option<f64>,
    fee_apr_30d_pct: Option<f64>,
    /// Interest side of an LP: supply APR (D3 earns both tokens' supply rates) or borrow APR (D4 pays them), averaged by value.
    lending_apr_pct: f64,
    swappers: usize,
    lps: usize,
    open_positions: usize,
    positions_in_range: usize,
    money_market_share_pct: f64,
    positions: Vec<PositionOut>,
    initialized_block: Option<u64>,
}

#[derive(Serialize, Default, Clone)]
struct DayRow {
    swaps: u64,
    vol: f64,
    lp_fee: f64,
    proto_fee: f64,
    /// Liquidity added and removed (deposit + borrow, withdraw + payback), USD.
    added: f64,
    removed: f64,
}

#[derive(Serialize)]
struct EventOut {
    ts: u64,
    block: u64,
    tx: String,
    pool: String,
    kind: String,
    user: String,
    user_label: String,
    /// Swap: token in / token out amounts; liquidity: token0 / token1 amounts.
    a0: f64,
    a1: f64,
    usd: f64,
    detail: String,
}

#[derive(Serialize)]
struct AnomalyOut {
    tx: String,
    block: u64,
    ts: u64,
    pool: String,
    pools: Vec<String>,
    /// `operate` caller (the contract that drove the transaction).
    caller: String,
    swaps: usize,
    liquidity_ops: usize,
    reasons: Vec<String>,
}

#[derive(Serialize)]
struct Contracts {
    dex_v2: String,
    resolver: String,
    position_resolver: String,
    money_market: String,
    router: String,
}

#[derive(Serialize)]
struct FileOut {
    version: u32,
    generated_at: u64,
    chain_id: u64,
    block: u64,
    block_ts: u64,
    deploy_block: u64,
    first_day: u64,
    contracts: Contracts,
    tokens: Vec<TokenOut>,
    token_states: Vec<TokenStateOut>,
    pools: Vec<PoolOut>,
    /// pool key → day (unix day) → totals.
    daily: BTreeMap<String, BTreeMap<u64, DayRow>>,
    events: Vec<EventOut>,
    anomalies: Vec<AnomalyOut>,
    /// Threshold above which an event is anomalous (USD).
    anomaly_cap_usd: f64,
    notes: Vec<String>,
}

// ---------- Helpers ----------

fn units(v: U256, dec: u8) -> f64 {
    onchain::to_units(v, dec)
}

fn i256_f(v: alloy::primitives::I256) -> f64 {
    v.to_string().parse().unwrap_or(0.0)
}

fn finite(x: f64) -> f64 {
    if x.is_finite() { x } else { 0.0 }
}

/// sqrt of the raw tick price.
fn sqrt_at(tick: f64) -> f64 {
    1.0001f64.powf(tick / 2.0)
}

/// Token amounts (raw adjusted space) of liquidity `l` between sqrt prices `sa < sb`, with the pool at `sp`.
/// D3 (collateral): the Uniswap v3 reserves. D4 (debt): the debt is the mirror image, since a 0→1 swap repays token0
/// debt and borrows token1 while it lowers the price: debt0 = L(1/sa − 1/sp), debt1 = L(sb − sp). Checked against
/// the DEX's borrow at Liquidity (USDC/USDT D4, Dec 2026).
fn amounts_raw(l: f64, sa: f64, sb: f64, sp: f64, debt: bool) -> (f64, f64) {
    if debt {
        let p = sp.clamp(sa, sb);
        return (l * (1.0 / sa - 1.0 / p), l * (sb - p));
    }
    if sp <= sa {
        (l * (1.0 / sa - 1.0 / sb), 0.0)
    } else if sp >= sb {
        (0.0, l * (sb - sa))
    } else {
        (l * (1.0 / sp - 1.0 / sb), l * (sp - sa))
    }
}

struct PoolCtx {
    sp: f64,
    debt: bool,
    /// Raw adjusted → token units: × ep / 1e12 / 1e9.
    k0: f64,
    k1: f64,
    /// Raw tick price → market price (token1 per token0): × ep1 / ep0.
    pk: f64,
    usd0: f64,
    usd1: f64,
}

impl PoolCtx {
    fn amounts(&self, l: f64, ta: f64, tb: f64) -> (f64, f64) {
        let (a0, a1) = amounts_raw(l, sqrt_at(ta), sqrt_at(tb), self.sp, self.debt);
        (a0 * self.k0, a1 * self.k1)
    }
    fn price_at(&self, t: f64) -> f64 {
        1.0001f64.powf(t) * self.pk
    }
    fn tick_of(&self, market_price: f64) -> f64 {
        (market_price / self.pk).ln() / 1.0001f64.ln()
    }
    fn usd(&self, a0: f64, a1: f64) -> f64 {
        a0 * self.usd0 + a1 * self.usd1
    }
}

fn day_of(ts: u64) -> u64 {
    ts / 86_400
}

// ---------- Run ----------

struct Swap {
    key: String,
    day: u64,
    ts: u64,
    block: u64,
    tx: B256,
    user: Address,
    zero_to_one: bool,
    exact_in: bool,
    amount_in: U256,
    amount_out: U256,
    protocol_fee: U256,
    lp_fee: U256,
}

struct LiqOp {
    key: String,
    day: u64,
    ts: u64,
    block: u64,
    tx: B256,
    kind: &'static str,
    user: Address,
    tick_lower: i32,
    tick_upper: i32,
    salt: B256,
    amount0: U256,
    amount1: U256,
    fee0: U256,
    fee1: U256,
    liquidity: f64,
}

pub async fn run(
    http: &reqwest::Client,
    provider: &DynProvider,
    chain_id: u64,
    logs_rpc: Option<String>,
    out_dir: &Path,
) -> Result<()> {
    anyhow::ensure!(chain_id == 1, "dex-v2: Ethereum only for now");
    let cfg = chain_config(chain_id)?;
    let dir = out_dir.join(chain_id.to_string());
    std::fs::create_dir_all(&dir)?;
    let mut notes = vec![];

    // 1. Current state, all at one block.
    let logs_rpc = logs_rpc.or(cfg.default_logs_rpc.map(str::to_owned)).context("no log RPC: pass --logs-rpc")?;
    let lp = onchain::connect(&logs_rpc)?;
    let block = alloy::providers::Provider::get_block_number(provider).await.context("eth_blockNumber")?;
    let at = BlockId::number(block);
    let block_ts = block_timestamp(provider, block).await.unwrap_or(0);
    eprintln!("[1/4] DEX v2 pools at block {block}…");
    let res = IDexV2Resolver::new(RESOLVER, provider);
    let pos_res = IDexV2PositionResolver::new(POS_RESOLVER, provider);
    let all = res.getAllPermissionedDexesEntireData().block(at).call().await.context("DexV2Resolver.getAllPermissionedDexesEntireData")?;
    // Types 1 and 2 (v1-style pools on the singleton) are not live.
    let all: Vec<_> = all.into_iter().filter(|d| matches!(d.dexConfig.dexType.saturating_to::<u64>(), 3 | 4)).collect();

    // Tokens and prices.
    let mut tokens: BTreeMap<String, TokenOut> = BTreeMap::new();
    for d in &all {
        let k = &d.dexConfig.d3d4Key;
        let v = &d.dexPoolState.dexPoolStateRaw.v2a;
        for (t, dec) in [(k.token0, v.token0Decimals), (k.token1, v.token1Decimals)] {
            let key = lc(t);
            if tokens.contains_key(&key) {
                continue;
            }
            let (symbol, decimals) = if t == NATIVE_TOKEN {
                (cfg.native_symbol.to_string(), 18)
            } else {
                onchain::erc20_meta(provider, t).await.unwrap_or_else(|| ("?".into(), dec.saturating_to()))
            };
            tokens.insert(key.clone(), TokenOut { address: key, symbol, decimals, price_usd: None });
        }
    }
    let addrs: Vec<String> = tokens.keys().cloned().collect();
    let ids: Vec<String> = addrs.iter().map(|a| llama_id(&cfg, a)).collect();
    match llama_current(http, &ids).await {
        Ok(found) => {
            for (a, id) in addrs.iter().zip(&ids) {
                tokens.get_mut(a).unwrap().price_usd = found.get(id).copied();
            }
        }
        Err(e) => notes.push(format!("DefiLlama current prices failed: {e}")),
    }
    let tok = |a: Address| tokens[&lc(a)].clone();

    // Token base states (the same for every pool of a token).
    let mut token_states: BTreeMap<String, TokenStateOut> = BTreeMap::new();
    for d in &all {
        let k = &d.dexConfig.d3d4Key;
        for (t, s) in [(k.token0, &d.token0BaseState), (k.token1, &d.token1BaseState)] {
            let tk = tok(t);
            if token_states.contains_key(&tk.address) {
                continue;
            }
            let dec = tk.decimals;
            let (us, ub, td) = (&s.dexSupplyAtLiquidity, &s.dexBorrowAtLiquidity, &s.liquidityTokenData);
            let mut paused = vec![];
            for (flag, name) in [
                (td.isSupplyPaused || us.isSupplyPaused, "supply"),
                (td.isWithdrawPaused || us.isWithdrawPaused, "withdraw"),
                (td.isBorrowPaused || ub.isBorrowPaused, "borrow"),
                (td.isPaybackPaused || ub.isPaybackPaused, "payback"),
                (td.isPaused || us.isPaused || ub.isPaused, "token"),
            ] {
                if flag {
                    paused.push(name.to_string());
                }
            }
            token_states.insert(
                tk.address.clone(),
                TokenStateOut {
                    token: tk.address.clone(),
                    symbol: tk.symbol.clone(),
                    supply_apr_pct: f(td.supplyRate) / 100.0,
                    borrow_apr_pct: f(td.borrowRate) / 100.0,
                    utilization_pct: f(td.lastStoredUtilization) / 100.0,
                    max_utilization_pct: f(td.maxUtilization) / 100.0,
                    supply: units(us.supply, dec),
                    withdrawal_limit: units(us.withdrawalLimit, dec),
                    withdrawable: units(us.withdrawable, dec),
                    borrow: units(ub.borrow, dec),
                    borrow_limit: units(ub.borrowLimit, dec),
                    max_borrow_limit: units(ub.maxBorrowLimit, dec),
                    borrowable: units(ub.borrowable, dec),
                    borrow_limit_utilization: units(ub.borrowLimitUtilization, dec),
                    expand_pct: f(us.expandPercent.max(ub.expandPercent)) / 100.0,
                    expand_duration_s: us.expandDuration.max(ub.expandDuration).saturating_to(),
                    float_balance: units(s.floatBalance, dec),
                    max_cap: units(s.maxCap, dec),
                    unaccounted_borrow: i256_f(s.unaccountedBorrow) / 10f64.powi(dec as i32),
                    swap_out_d3: units(s.availableForSwapOutWithdraw, dec),
                    swap_out_d4: units(s.availableForSwapOutBorrow, dec),
                    swap_out_any: units(s.availableForSwapOut, dec),
                    paused,
                },
            );
        }
    }

    // 2. Liquidity profiles: (tick_lo, tick_hi, liquidity raw), the first segment of each side starting at the exact price.
    eprintln!("[2/4] liquidity profiles of {} pools…", all.len());
    let mut profiles: Vec<Vec<(f64, f64, f64)>> = vec![];
    for d in &all {
        let c = &d.dexConfig;
        let raw = &d.dexPoolState.dexPoolStateRaw;
        let tick: i32 = raw.dexVariablesUnpacked.currentTick.try_into().unwrap_or(0);
        let sp_tick = (f(raw.dexVariablesUnpacked.currentSqrtPriceX96) / 2f64.powi(96)).ln() * 2.0 / 1.0001f64.ln();
        let active = raw.v2a.activeLiquidity;
        let mut segs = vec![];
        let spacing = c.d3d4Key.tickSpacing.to::<u32>() as i32;
        for up in [true, false] {
            // The full tick range runs out of gas on small tick spacings: shrink the window until the call passes.
            let mut list = None;
            let mut last_err = String::new();
            for window in [i32::MAX, 200_000, 50_000, 10_000] {
                let end = if up { tick.saturating_add(window).min(MAX_TICK) } else { tick.saturating_sub(window).max(MIN_TICK) };
                let end = end / spacing * spacing;
                match pos_res.getLiquidityAmounts(c.dexType, c.d3d4Key.clone(), tick.try_into()?, end.try_into()?, active).block(at).call().await {
                    Ok(l) => {
                        if window < 200_000 {
                            notes.push(format!("{}: liquidity profile limited to {window} ticks {} the price (gas)", c.dexId, if up { "above" } else { "below" }));
                        }
                        list = Some(l);
                        break;
                    }
                    Err(e) => last_err = e.to_string(),
                }
            }
            let Some(list) = list else {
                notes.push(format!("getLiquidityAmounts failed for {} ({}): {last_err}", c.dexId, if up { "up" } else { "down" }));
                continue;
            };
            for w in list.windows(2) {
                let (t_a, t_b) = (w[0].tick.as_i32(), w[1].tick.as_i32());
                let l = f(w[0].liquidity);
                if l <= 0.0 {
                    continue;
                }
                let start = if t_a == tick { sp_tick } else { t_a as f64 };
                let (lo, hi) = if up { (start, t_b as f64) } else { (t_b as f64, start) };
                if hi > lo {
                    segs.push((lo, hi, l));
                }
            }
        }
        segs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
        profiles.push(segs);
    }

    // 3. Events since deployment.
    eprintln!("[3/4] DEX v2 events, blocks {DEPLOY_BLOCK}..={block} via {logs_rpc}…");
    let topics = vec![
        abi::LogSwapIn::SIGNATURE_HASH,
        abi::LogSwapOut::SIGNATURE_HASH,
        abi::LogDeposit::SIGNATURE_HASH,
        abi::LogWithdraw::SIGNATURE_HASH,
        abi::LogBorrow::SIGNATURE_HASH,
        abi::LogPayback::SIGNATURE_HASH,
    ];
    let logs = scan_logs(&lp, &[DEX_V2], &topics, DEPLOY_BLOCK, block, 10_000).await?;
    let blocks: BTreeSet<u64> = logs.iter().filter(|l| l.block_timestamp.is_none()).filter_map(|l| l.block_number).collect();
    let ts_list: Vec<(u64, u64)> = stream::iter(blocks)
        .map(|b| {
            let lp = &lp;
            async move {
                let mut attempt = 0;
                loop {
                    match block_timestamp(lp, b).await {
                        Ok(t) => return (b, t),
                        Err(_) if attempt < 5 => {
                            attempt += 1;
                            tokio::time::sleep(std::time::Duration::from_millis(500 << attempt)).await;
                        }
                        Err(_) => return (b, 0),
                    }
                }
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;
    let ts_of: HashMap<u64, u64> = ts_list.into_iter().collect();
    let pool_key = |dex_type: U256, id: B256| format!("{}:{}", dex_type, id);
    let mut swaps = vec![];
    let mut ops = vec![];
    for l in &logs {
        let (Some(bn), Some(tx)) = (l.block_number, l.transaction_hash) else { continue };
        let ts = l.block_timestamp.unwrap_or_else(|| ts_of.get(&bn).copied().unwrap_or(0));
        let t0 = l.topics().first().copied().unwrap_or_default();
        if t0 == abi::LogSwapIn::SIGNATURE_HASH || t0 == abi::LogSwapOut::SIGNATURE_HASH {
            // Same data layout for both events.
            let e = abi::LogSwapIn::abi_decode_data(&l.data().data)?;
            swaps.push(Swap {
                key: pool_key(e.0, e.1),
                day: day_of(ts),
                ts,
                block: bn,
                tx,
                user: e.2,
                zero_to_one: e.3,
                exact_in: t0 == abi::LogSwapIn::SIGNATURE_HASH,
                amount_in: e.4,
                amount_out: e.5,
                protocol_fee: e.6,
                lp_fee: e.7,
            });
            continue;
        }
        macro_rules! liq {
            ($ev:ty, $kind:expr, $sign:expr, $field:ident) => {{
                let e = <$ev>::decode_log_data(l.data())?;
                LiqOp {
                    key: pool_key(e.dexType, e.dexId),
                    day: day_of(ts),
                    ts,
                    block: bn,
                    tx,
                    kind: $kind,
                    user: e.user,
                    tick_lower: e.tickLower.as_i32(),
                    tick_upper: e.tickUpper.as_i32(),
                    salt: e.positionSalt,
                    amount0: e.amount0,
                    amount1: e.amount1,
                    fee0: e.feeAccruedToken0,
                    fee1: e.feeAccruedToken1,
                    liquidity: $sign * f(e.$field),
                }
            }};
        }
        let op = if t0 == abi::LogDeposit::SIGNATURE_HASH {
            liq!(abi::LogDeposit, "deposit", 1.0, liquidityIncreaseRaw)
        } else if t0 == abi::LogBorrow::SIGNATURE_HASH {
            liq!(abi::LogBorrow, "borrow", 1.0, liquidityIncreaseRaw)
        } else if t0 == abi::LogWithdraw::SIGNATURE_HASH {
            liq!(abi::LogWithdraw, "withdraw", -1.0, liquidityDecreaseRaw)
        } else if t0 == abi::LogPayback::SIGNATURE_HASH {
            liq!(abi::LogPayback, "payback", -1.0, liquidityDecreaseRaw)
        } else {
            continue;
        };
        ops.push(op);
    }
    eprintln!("      {} swaps, {} liquidity operations", swaps.len(), ops.len());

    // Daily prices of every token (noon UTC), for the USD value of events.
    let today = day_of(block_ts);
    let first_day = swaps.iter().map(|s| s.day).chain(ops.iter().map(|o| o.day)).filter(|d| *d > 0).min().unwrap_or(today);
    let mut wanted: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for a in tokens.keys() {
        wanted.insert(llama_id(&cfg, a), (first_day..=today).map(|d| d * 86_400 + 43_200).collect());
    }
    eprintln!("[4/4] daily prices (DefiLlama)…");
    let hist = match llama_historical(http, wanted).await {
        Ok(h) => h,
        Err(e) => {
            notes.push(format!("DefiLlama historical prices failed, current prices used: {e}"));
            HashMap::new()
        }
    };
    let price_on = |token: &str, day: u64| -> f64 {
        hist.get(&(llama_id(&cfg, token), day * 86_400 + 43_200)).copied().or(tokens[token].price_usd).unwrap_or(0.0)
    };

    let mut pool_tokens: HashMap<String, (TokenOut, TokenOut)> = HashMap::new();
    for d in &all {
        let c = &d.dexConfig;
        pool_tokens.insert(pool_key(c.dexType, c.dexId), (tok(c.d3d4Key.token0), tok(c.d3d4Key.token1)));
    }
    let label = |a: Address| -> String {
        if a == MONEY_MARKET {
            "Money Market".into()
        } else if a == ROUTER {
            "DexV2 Router".into()
        } else {
            String::new()
        }
    };

    // Anomalous transactions: events whose amounts cannot be real trades (on 2026-12-02 three transactions logged
    // swaps and withdrawals of hundreds of billions of USD while moving a few thousand USD out of Liquidity).
    // A swap is anomalous when it is worth more than `cap` or when its output is worth less than 1/5 or more than
    // 5 times its input; a liquidity operation when it is worth more than `cap`. Every event of such a transaction
    // is left out of the volume, fees and positions, and listed under `anomalies`.
    let liq_usd: f64 = token_states
        .values()
        .map(|t| (t.supply + t.borrow + t.float_balance) * tokens[&t.token].price_usd.unwrap_or(0.0))
        .sum();
    let cap = (liq_usd * 20.0).max(1e6);
    let mut flagged: BTreeMap<B256, Vec<String>> = BTreeMap::new();
    for s in &swaps {
        let Some((t0, t1)) = pool_tokens.get(&s.key) else { continue };
        let (tin, tout) = if s.zero_to_one { (t0, t1) } else { (t1, t0) };
        let vin = units(s.amount_in, tin.decimals) * price_on(&tin.address, s.day);
        let vout = units(s.amount_out, tout.decimals) * price_on(&tout.address, s.day);
        let ratio = if vin > 0.0 { vout / vin } else { 1.0 };
        if vin > cap || vout > cap {
            flagged.entry(s.tx).or_default().push(format!("swap worth {:.3e} USD in, {:.3e} USD out", vin, vout));
        } else if vin > 1.0 && !(0.2..=5.0).contains(&ratio) {
            flagged.entry(s.tx).or_default().push(format!("swap output worth {:.0} % of its input", ratio * 100.0));
        }
    }
    for o in &ops {
        let Some((t0, t1)) = pool_tokens.get(&o.key) else { continue };
        let usd = units(o.amount0, t0.decimals) * price_on(&t0.address, o.day) + units(o.amount1, t1.decimals) * price_on(&t1.address, o.day);
        let fees = units(o.fee0, t0.decimals) * price_on(&t0.address, o.day) + units(o.fee1, t1.decimals) * price_on(&t1.address, o.day);
        if usd > cap || fees > cap {
            flagged.entry(o.tx).or_default().push(format!("{} worth {:.3e} USD (fees {:.3e} USD)", o.kind, usd, fees));
        }
    }
    let mut anomalies = vec![];
    for (tx, reasons) in &flagged {
        let (sw, op): (Vec<&Swap>, Vec<&LiqOp>) = (swaps.iter().filter(|s| s.tx == *tx).collect(), ops.iter().filter(|o| o.tx == *tx).collect());
        let (block_n, ts, key, user) = match (sw.first(), op.first()) {
            (Some(s), _) => (s.block, s.ts, s.key.clone(), s.user),
            (None, Some(o)) => (o.block, o.ts, o.key.clone(), o.user),
            _ => continue,
        };
        let mut pools: Vec<String> = sw.iter().map(|s| s.key.clone()).chain(op.iter().map(|o| o.key.clone())).collect();
        pools.sort();
        pools.dedup();
        anomalies.push(AnomalyOut {
            tx: tx.to_string(),
            block: block_n,
            ts,
            pool: key,
            pools,
            caller: lc(user),
            swaps: sw.len(),
            liquidity_ops: op.len(),
            reasons: reasons.clone(),
        });
    }
    anomalies.sort_by(|a, b| b.block.cmp(&a.block));
    if !anomalies.is_empty() {
        eprintln!("      {} anomalous transactions left out of the statistics", anomalies.len());
    }
    let swaps: Vec<Swap> = swaps.into_iter().filter(|s| !flagged.contains_key(&s.tx)).collect();
    let ops: Vec<LiqOp> = ops.into_iter().filter(|o| !flagged.contains_key(&o.tx)).collect();

    let mut daily: BTreeMap<String, BTreeMap<u64, DayRow>> = BTreeMap::new();
    let mut stats: HashMap<String, [Stats; 4]> = HashMap::new();
    let mut swappers: HashMap<String, BTreeSet<Address>> = HashMap::new();
    let mut events = vec![];
    for s in &swaps {
        let Some((t0, t1)) = pool_tokens.get(&s.key) else { continue };
        let (tin, tout) = if s.zero_to_one { (t0, t1) } else { (t1, t0) };
        let a_in = units(s.amount_in, tin.decimals);
        let a_out = units(s.amount_out, tout.decimals);
        let fee_tok = if s.exact_in { tout } else { tin };
        let (p_in, p_fee) = (price_on(&tin.address, s.day), price_on(&fee_tok.address, s.day));
        let vol = a_in * p_in;
        let lp_fee = units(s.lp_fee, fee_tok.decimals) * p_fee;
        let pf = units(s.protocol_fee, fee_tok.decimals) * p_fee;
        let row = daily.entry(s.key.clone()).or_default().entry(s.day).or_default();
        row.swaps += 1;
        row.vol += vol;
        row.lp_fee += lp_fee;
        row.proto_fee += pf;
        let st = stats.entry(s.key.clone()).or_default();
        for (i, days) in [1u64, 7, 30, u64::MAX].iter().enumerate() {
            if block_ts.saturating_sub(s.ts) < days.saturating_mul(86_400) {
                st[i].swaps += 1;
                st[i].volume_usd += vol;
                st[i].lp_fees_usd += lp_fee;
                st[i].protocol_fees_usd += pf;
            }
        }
        swappers.entry(s.key.clone()).or_default().insert(s.user);
        events.push(EventOut {
            ts: s.ts,
            block: s.block,
            tx: s.tx.to_string(),
            pool: s.key.clone(),
            kind: "swap".into(),
            user: lc(s.user),
            user_label: label(s.user),
            a0: a_in,
            a1: a_out,
            usd: vol,
            detail: format!("{} → {}", tin.symbol, tout.symbol),
        });
    }

    // Positions: net liquidity per (pool, owner, range, salt).
    let mut positions: BTreeMap<(String, Address, i32, i32, B256), (f64, u64)> = BTreeMap::new();
    let mut lps: HashMap<String, BTreeSet<Address>> = HashMap::new();
    for o in &ops {
        let Some((t0, t1)) = pool_tokens.get(&o.key) else { continue };
        let a0 = units(o.amount0, t0.decimals);
        let a1 = units(o.amount1, t1.decimals);
        let usd = a0 * price_on(&t0.address, o.day) + a1 * price_on(&t1.address, o.day);
        let row = daily.entry(o.key.clone()).or_default().entry(o.day).or_default();
        if o.liquidity >= 0.0 {
            row.added += usd;
        } else {
            row.removed += usd;
        }
        let p = positions.entry((o.key.clone(), o.user, o.tick_lower, o.tick_upper, o.salt)).or_insert((0.0, o.ts));
        p.0 += o.liquidity;
        lps.entry(o.key.clone()).or_default().insert(o.user);
        let (f0, f1) = (units(o.fee0, t0.decimals), units(o.fee1, t1.decimals));
        events.push(EventOut {
            ts: o.ts,
            block: o.block,
            tx: o.tx.to_string(),
            pool: o.key.clone(),
            kind: o.kind.into(),
            user: lc(o.user),
            user_label: label(o.user),
            a0,
            a1,
            usd,
            detail: if f0 + f1 > 0.0 { format!("fees {f0:.6} {} + {f1:.6} {}", t0.symbol, t1.symbol) } else { String::new() },
        });
    }
    events.sort_by(|a, b| b.block.cmp(&a.block));
    events.truncate(300);

    // Pools.
    let mut pools_out = vec![];
    for (d, segs) in all.iter().zip(&profiles) {
        let c = &d.dexConfig;
        let k = &c.d3d4Key;
        let key = pool_key(c.dexType, c.dexId);
        let dex_type = c.dexType.saturating_to::<u8>();
        let raw = &d.dexPoolState.dexPoolStateRaw;
        let (v1, a, b) = (&raw.dexVariablesUnpacked, &raw.v2a, &raw.v2b);
        let (t0, t1) = (tok(k.token0), tok(k.token1));
        let (td0, td1) = (&d.token0BaseState.liquidityTokenData, &d.token1BaseState.liquidityTokenData);
        let (ep0, ep1) = if dex_type == 3 {
            (f(td0.supplyExchangePrice), f(td1.supplyExchangePrice))
        } else {
            (f(td0.borrowExchangePrice), f(td1.borrowExchangePrice))
        };
        let ctx = PoolCtx {
            sp: f(v1.currentSqrtPriceX96) / 2f64.powi(96),
            debt: dex_type == 4,
            k0: ep0 / 1e12 / 1e9,
            k1: ep1 / 1e12 / 1e9,
            pk: ep1 / ep0,
            usd0: t0.price_usd.unwrap_or(0.0),
            usd1: t1.price_usd.unwrap_or(0.0),
        };
        let price = f(d.dexPoolState.dexPriceParsed) / 1e18;
        let market_price = match (t0.price_usd, t1.price_usd) {
            (Some(p0), Some(p1)) if p1 > 0.0 => Some(p0 / p1),
            _ => None,
        };
        let sp_tick = ctx.sp.ln() * 2.0 / 1.0001f64.ln();

        let mut reserves = [0.0, 0.0];
        let mut segments = vec![];
        for &(lo, hi, l) in segs {
            let (a0, a1) = ctx.amounts(l, lo, hi);
            reserves[0] += a0;
            reserves[1] += a1;
            segments.push(SegmentOut { p_lo: ctx.price_at(lo), p_hi: ctx.price_at(hi), amount0: a0, amount1: a1, usd: ctx.usd(a0, a1) });
        }
        let tvl = ctx.usd(reserves[0], reserves[1]);
        let bands = BANDS
            .iter()
            .map(|pct| {
                let (blo, bhi) = (ctx.tick_of(price * (1.0 - pct / 100.0)), ctx.tick_of(price * (1.0 + pct / 100.0)));
                let usd: f64 = segs
                    .iter()
                    .filter_map(|&(lo, hi, l)| {
                        let (x, y) = (lo.max(blo), hi.min(bhi));
                        (y > x).then(|| {
                            let (a0, a1) = ctx.amounts(l, x, y);
                            ctx.usd(a0, a1)
                        })
                    })
                    .sum();
                BandOut { pct: *pct, usd, share_pct: if tvl > 0.0 { usd / tvl * 100.0 } else { 0.0 } }
            })
            .collect();

        // Open positions of this pool, valued at the current price.
        let mut pos: Vec<PositionOut> = positions
            .iter()
            .filter(|((pk, ..), (l, _))| *pk == key && *l > 1.0)
            .map(|((_, owner, tl, tu, _), (l, opened))| {
                let (a0, a1) = ctx.amounts(*l, *tl as f64, *tu as f64);
                PositionOut {
                    owner: lc(*owner),
                    owner_label: label(*owner),
                    p_lo: ctx.price_at(*tl as f64),
                    p_hi: ctx.price_at(*tu as f64),
                    in_range: (*tl as f64) <= sp_tick && sp_tick < (*tu as f64),
                    amount0: a0,
                    amount1: a1,
                    usd: ctx.usd(a0, a1),
                    share_pct: 0.0,
                    opened: *opened,
                }
            })
            .collect();
        let pos_total: f64 = pos.iter().map(|p| p.usd).sum();
        for p in &mut pos {
            p.share_pct = if pos_total > 0.0 { p.usd / pos_total * 100.0 } else { 0.0 };
        }
        pos.sort_by(|a, b| b.usd.partial_cmp(&a.usd).unwrap());
        let mm_share = if pos_total > 0.0 {
            pos.iter().filter(|p| p.owner_label == "Money Market").map(|p| p.usd).sum::<f64>() / pos_total * 100.0
        } else {
            0.0
        };
        if tvl > 0.0 && ((pos_total - tvl) / tvl).abs() > 0.02 {
            notes.push(format!("{key}: positions rebuilt from events sum to {pos_total:.0} USD vs {tvl:.0} USD from the tick profile"));
        }

        let st = stats.get(&key).cloned().unwrap_or_default();
        let apr = |s: &Stats, days: f64| (tvl > 0.0 && s.lp_fees_usd > 0.0).then(|| s.lp_fees_usd / tvl * 365.0 / days * 100.0);
        let (r0, r1) = if dex_type == 3 { (f(td0.supplyRate), f(td1.supplyRate)) } else { (f(td0.borrowRate), f(td1.borrowRate)) };
        let (u0, u1) = (reserves[0] * ctx.usd0, reserves[1] * ctx.usd1);
        let lending_apr = if u0 + u1 > 0.0 { (r0 * u0 + r1 * u1) / (u0 + u1) / 100.0 } else { (r0 + r1) / 200.0 };
        let fee_key: u32 = k.fee.to::<u32>();
        pools_out.push(PoolOut {
            key: key.clone(),
            dex_type,
            dex_id: c.dexId.to_string(),
            token0: t0.address.clone(),
            token1: t1.address.clone(),
            pair: format!("{}/{}", t0.symbol, t1.symbol),
            fee_tier_pct: (fee_key != DYNAMIC_FEE_KEY).then(|| fee_key as f64 / 1e4),
            tick_spacing: k.tickSpacing.to::<u32>(),
            controller: (k.controller != Address::ZERO).then(|| lc(k.controller)),
            lp_fee_pct: f(a.lpFee) / 1e4,
            fee_version: a.feeVersion.saturating_to(),
            fetch_dynamic_fee: a.fetchDynamicFeeFlag,
            min_fee_pct: f(b.minFee) / 1e4,
            max_fee_pct: f(b.maxFee) / 1e4,
            max_decay_time_s: a.maxDecayTime.saturating_to(),
            impact_divisor: a.priceImpactToFeeDivisionFactor.saturating_to(),
            net_price_impact_now_pct: i256_f(b.netPriceImpactNow) / 1e4,
            protocol_fee_0to1_pct: f(a.protocolFee0To1) / 1e4,
            protocol_fee_1to0_pct: f(a.protocolFee1To0) / 1e4,
            protocol_cut_pct: f(a.protocolCutFee),
            pool_accounting: a.poolAccountingFlag,
            current_tick: v1.currentTick.try_into().unwrap_or(0),
            price,
            market_price,
            deviation_pct: market_price.map(|m| finite((price / m - 1.0) * 100.0)),
            ep_drift_pct: (ep0 / ep1 - 1.0) * 100.0,
            active_liquidity: f(a.activeLiquidity),
            in_range: a.activeLiquidity > U256::ZERO,
            reserves,
            tvl_usd: tvl,
            p_min: segs.first().map(|s| ctx.price_at(s.0)),
            p_max: segs.last().map(|s| ctx.price_at(s.1)),
            bands,
            segments,
            fee_apr_7d_pct: apr(&st[1], 7.0),
            fee_apr_30d_pct: apr(&st[2], 30.0),
            stats_24h: st[0].clone(),
            stats_7d: st[1].clone(),
            stats_30d: st[2].clone(),
            stats_all: st[3].clone(),
            lending_apr_pct: lending_apr,
            swappers: swappers.get(&key).map(|s| s.len()).unwrap_or(0),
            lps: lps.get(&key).map(|s| s.len()).unwrap_or(0),
            open_positions: pos.len(),
            positions_in_range: pos.iter().filter(|p| p.in_range).count(),
            money_market_share_pct: mm_share,
            positions: pos,
            initialized_block: ops.iter().filter(|o| o.key == key).map(|o| o.block).min(),
        });
    }

    let file = FileOut {
        version: 1,
        generated_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        chain_id,
        block,
        block_ts,
        deploy_block: DEPLOY_BLOCK,
        first_day,
        contracts: Contracts {
            dex_v2: lc(DEX_V2),
            resolver: lc(RESOLVER),
            position_resolver: lc(POS_RESOLVER),
            money_market: lc(MONEY_MARKET),
            router: lc(ROUTER),
        },
        tokens: tokens.into_values().collect(),
        token_states: token_states.into_values().collect(),
        pools: pools_out,
        daily,
        events,
        anomalies,
        anomaly_cap_usd: cap,
        notes,
    };
    let path = dir.join("dex-v2.json");
    std::fs::write(&path, serde_json::to_string_pretty(&file)?)?;
    for p in &file.pools {
        eprintln!(
            "      D{} {} {:?}%: TVL {:.0} USD, price {:.6} (market {:?}), in range {}, volume {:.0} USD, {} open positions (MM {:.0} %)",
            p.dex_type, p.pair, p.fee_tier_pct, p.tvl_usd, p.price, p.market_price, p.in_range, p.stats_all.volume_usd, p.open_positions, p.money_market_share_pct
        );
    }
    for n in &file.notes {
        eprintln!("      note: {n}");
    }
    eprintln!("wrote {}", path.display());
    Ok(())
}
