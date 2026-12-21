//! Protocol financials for the dashboard: revenue, incentive expenses, treasury flows and holdings,
//! written to `<out>/<chainId>/financials.json` (read by `dashboard/financials.html`).
//!
//! Where the money moves (checked against the deployed ABIs on Sourcify, 16/12/2026):
//! - **Liquidity Layer revenue**: the share of borrow interest kept by the protocol (`fee`). It accrues in the
//!   Liquidity contract (`revenue = balance + totalBorrow − totalSupply`) until `collectRevenue` sends it to the
//!   Reserve: `LogCollectRevenue(token, amount)` on the Liquidity contract.
//! - **Vault margins and rewards**: rate magnifiers make a vault's internal supply/borrow grow at a different
//!   pace than its Liquidity position. The Reserve settles the gap with `rebalanceVault`:
//!   `LogRebalanceVault(protocol, colAmount, debtAmount)` on the Reserve. colAmount < 0 (withdrawn to the Reserve)
//!   and debtAmount > 0 (borrowed to the Reserve) are revenue; colAmount > 0 and debtAmount < 0 are rewards paid.
//!   Smart vaults (T2–T4) count in DEX shares.
//! - **fToken rewards**: `LogRebalanceFToken(protocol, amount)` on the Reserve, assets paid in to fund rewards.
//! - **Reserve outflows**: `LogWithdrawFunds(token, amount, receiver, reason)`: to the treasury, the buyback
//!   contract or elsewhere.
//! - **FLUID buybacks**: `LogBuyback` / `LogTokenSwap` / `LogCollect*ToTreasury` on the buyback contract.
//! - **Merkle incentives**: token transfers out of the Merkle distributors listed by `merkle.api.fluid.instadapp.io`
//!   (claims). Some programs pay partner tokens (GHO, wstUSR…), likely funded by the partner.
//!
//! Live run-rates come from the resolvers at the current block: Liquidity fee × borrow interest per token,
//! vault rate magnifiers (vault rate vs Liquidity rate) and fToken rewards rates (Fluid API).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, I256, U256, address};
use alloy::providers::{DynProvider, Provider};
use alloy::rpc::types::Filter;
use alloy::sol_types::SolEvent;
use anyhow::{Context, Result};
use futures::{StreamExt, stream};
use serde::{Deserialize, Serialize};

use crate::api;
use crate::liquidations::{
    self, ChainConfig, TokenOut, chain_config, f, lc, llama_current, llama_historical, llama_id,
    retry, scan_filter,
};
use crate::liquidations::{dex_abi::DexResolverJ, vault_abi::VaultResolverJ};
use crate::onchain::{self, NATIVE_TOKEN};

alloy::sol! {
    event LogCollectRevenue(address indexed token, uint256 indexed amount);
    event LogRebalanceFToken(address indexed protocol, uint256 amount);
    event LogRebalanceVault(address indexed protocol, int256 colAmount, int256 debtAmount);
    event LogWithdrawFunds(address indexed token, uint256 indexed amount, address receiver, string reason);
    event LogBuyback(address indexed tokenIn, address indexed tokenOut, uint256 sellAmount, uint256 buyAmount);
    event LogTokenSwap(address indexed tokenIn, address indexed tokenOut, uint256 sellAmount, uint256 buyAmount);
    event LogCollectFluidTokensToTreasury(uint256 indexed amount);
    event LogCollectTokensToTreasury(address indexed token, uint256 indexed amount);
    event Transfer(address indexed from, address indexed to, uint256 value);

    #[sol(rpc)]
    interface IReserveAddresses {
        function TREASURY_ADDRESS() external view returns (address);
        function BUYBACK_CONTRACT_ADDRESS() external view returns (address);
    }
    #[sol(rpc)]
    interface IERC20Balance {
        function balanceOf(address owner) external view returns (uint256);
    }
    #[sol(rpc)]
    interface IFTokenView {
        function asset() external view returns (address);
        function convertToAssets(uint256 shares) external view returns (uint256);
    }
}

const LIQUIDITY: Address = address!("0x52Aa899454998Be5b000Ad077a46Bbe360F4e497");
/// ReserveContractProxy (same address on every chain). Revenue collector and vault/fToken rebalancer.
const RESERVE: Address = address!("0x264786EF916af64a1DB19F513F24a3681734ce92");
/// `TREASURY_ADDRESS()` and `BUYBACK_CONTRACT_ADDRESS()` of the Reserve on Ethereum (read 16/12/2026).
/// Other chains read them from their Reserve at run time.
const TREASURY_ETH: Address = address!("0x28849D2b63fA8D361e5fc15cB8aBB13019884d09");
const BUYBACK_ETH: Address = address!("0x9Afb8C1798B93a8E04a18553eE65bAFa41a012F1");
const FLUID_TOKEN_ETH: Address = address!("0x6f40d4A6237C257fff2dB00FA0510DeEECd303eb");
/// FLUID bridged with CCIP: same address on Arbitrum, Base and Plasma.
const FLUID_TOKEN_BRIDGED: Address = address!("0x61E030A56D33e8260FdD81f03B162A79Fe3449Cd");
const MERKLE_API: &str = "https://merkle.api.fluid.instadapp.io/programs";
const EXCHANGE_PRICE_PRECISION: f64 = 1e12;
const DAY: u64 = 86_400;

// ---------- Output format ----------

#[derive(Serialize, Deserialize, Clone)]
pub struct Addresses {
    pub liquidity: String,
    pub reserve: String,
    pub treasury: String,
    pub buyback: String,
}

/// Liquidity Layer market: live interest and protocol revenue run-rate.
#[derive(Serialize, Deserialize, Clone)]
pub struct MarketOut {
    pub token: String,
    pub supply_usd: Option<f64>,
    pub borrow_usd: Option<f64>,
    pub borrow_apr_pct: f64,
    pub supply_apr_pct: f64,
    /// Share of borrow interest kept as revenue.
    pub fee_pct: f64,
    /// Borrow interest paid per year at current rates (token units and USD).
    pub interest_year: f64,
    pub interest_usd_year: Option<f64>,
    /// Protocol revenue per year at current rates = interest × fee.
    pub revenue_year: f64,
    pub revenue_usd_year: Option<f64>,
    /// Revenue accrued in the Liquidity contract and not collected yet.
    pub uncollected: f64,
    pub uncollected_usd: Option<f64>,
}

/// One side of a vault (same shape as the liquidations file).
pub type SideOut = liquidations::SideOut;

#[derive(Serialize, Deserialize, Clone)]
pub struct VaultOut {
    pub id: u64,
    pub address: String,
    pub vault_type: u8,
    pub collateral: SideOut,
    pub debt: SideOut,
    pub supply_usd: Option<f64>,
    pub borrow_usd: Option<f64>,
    /// Magnifiers (10000 = neutral) and rates in % per year, as given by VaultResolver.
    pub supply_magnifier: u16,
    pub borrow_magnifier: u16,
    pub supply_rate_liquidity_pct: f64,
    pub supply_rate_vault_pct: f64,
    pub borrow_rate_liquidity_pct: f64,
    pub borrow_rate_vault_pct: f64,
    pub rewards_or_fee_supply_pct: f64,
    pub rewards_or_fee_borrow_pct: f64,
    /// Run-rate per year, USD, at current rates: positive = protocol margin, negative = rewards paid.
    pub supply_net_usd_year: Option<f64>,
    pub borrow_net_usd_year: Option<f64>,
    /// Gap not rebalanced yet (units of each side): positive = revenue owed to the Reserve, negative = rewards owed.
    pub pending_col: f64,
    pub pending_debt: f64,
    pub pending_usd: Option<f64>,
    pub listed: bool,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct FTokenOut {
    pub address: String,
    pub symbol: String,
    pub asset: String,
    pub total_assets_usd: Option<f64>,
    pub supply_apr_pct: f64,
    pub rewards_apr_pct: f64,
    /// Rewards paid per year at the current rewards rate (USD).
    pub rewards_usd_year: Option<f64>,
}

/// `LogCollectRevenue`: Liquidity revenue sent to the Reserve.
#[derive(Serialize, Deserialize, Clone)]
pub struct CollectOut {
    pub block: u64,
    pub ts: u64,
    pub tx: String,
    pub log_index: u64,
    pub token: String,
    pub amount: f64,
    pub usd: Option<f64>,
}

/// `LogRebalanceVault` / `LogRebalanceFToken`, from the protocol's point of view.
#[derive(Serialize, Deserialize, Clone)]
pub struct RebalanceOut {
    pub block: u64,
    pub ts: u64,
    pub tx: String,
    pub log_index: u64,
    /// "vault", "ftoken" or "other" (protocol not found among current vaults and fTokens).
    pub kind: String,
    pub protocol: String,
    pub vault_id: Option<u64>,
    /// Raw signed amounts from the event, in units (DEX shares for smart sides). For an fToken: assets paid in.
    pub col_amount: f64,
    pub debt_amount: f64,
    /// Margin collected by the Reserve (USD, ≥ 0) and rewards it paid (USD, ≥ 0).
    pub revenue_usd: Option<f64>,
    pub expense_usd: Option<f64>,
}

/// Token movements out of the Reserve or the buyback contract.
#[derive(Serialize, Deserialize, Clone)]
pub struct TransferOut {
    pub block: u64,
    pub ts: u64,
    pub tx: String,
    pub log_index: u64,
    /// "reserve_withdraw" or "buyback_to_treasury".
    pub kind: String,
    pub token: String,
    pub amount: f64,
    pub usd: Option<f64>,
    pub receiver: String,
    /// "treasury", "buyback" or "other".
    pub receiver_label: String,
    pub reason: String,
}

/// `LogBuyback` / `LogTokenSwap` on the buyback contract.
#[derive(Serialize, Deserialize, Clone)]
pub struct SwapOut {
    pub block: u64,
    pub ts: u64,
    pub tx: String,
    pub log_index: u64,
    /// "buyback" (bought FLUID) or "swap" (other conversion).
    pub kind: String,
    pub token_in: String,
    pub token_out: String,
    pub sell_amount: f64,
    pub buy_amount: f64,
    pub sell_usd: Option<f64>,
    pub buy_usd: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct MerkleProgram {
    pub id: String,
    pub contract: String,
    pub reward_token: String,
    pub start_block: u64,
    pub end_block: u64,
}

/// Merkle claims of one program on one UTC day.
#[derive(Serialize, Deserialize, Clone)]
pub struct ClaimDay {
    pub program: String,
    pub day: u64,
    pub token: String,
    pub amount: f64,
    pub usd: Option<f64>,
    pub claims: u64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct HoldingOut {
    /// "reserve", "treasury" or "buyback".
    pub holder: String,
    pub token: String,
    pub amount: f64,
    pub usd: Option<f64>,
    /// For an fToken: the underlying asset and its amount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub underlying: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct FinancialsFile {
    pub generated_at: u64,
    pub chain_id: u64,
    pub block: u64,
    pub scanned_to_block: u64,
    pub merkle_scanned_to_block: u64,
    pub addresses: Addresses,
    pub tokens: BTreeMap<String, TokenOut>,
    pub markets: Vec<MarketOut>,
    pub vaults: Vec<VaultOut>,
    pub ftokens: Vec<FTokenOut>,
    pub collects: Vec<CollectOut>,
    pub rebalances: Vec<RebalanceOut>,
    pub transfers: Vec<TransferOut>,
    pub swaps: Vec<SwapOut>,
    pub merkle_programs: Vec<MerkleProgram>,
    pub merkle_claims: Vec<ClaimDay>,
    pub holdings: Vec<HoldingOut>,
    pub notes: Vec<String>,
}

/// Scan progress, saved to `financials.partial.json` after every segment so an interrupted first run (≈ 760 log
/// queries) resumes where it stopped. The final file deserializes into the same struct (extra fields ignored).
#[derive(Serialize, Deserialize, Clone)]
pub struct Checkpoint {
    pub chain_id: u64,
    pub scanned_to_block: u64,
    /// None: the Merkle claims have not been scanned yet.
    #[serde(default)]
    pub merkle_scanned_to_block: Option<u64>,
    #[serde(default)]
    pub merkle_programs: Vec<MerkleProgram>,
    pub collects: Vec<CollectOut>,
    pub rebalances: Vec<RebalanceOut>,
    pub transfers: Vec<TransferOut>,
    pub swaps: Vec<SwapOut>,
    #[serde(default)]
    pub merkle_claims: Vec<ClaimDay>,
}

/// Seconds of chain time per checkpoint of the event scan (500 000 Ethereum blocks).
const SEGMENT_SECS: u64 = 6_000_000;

fn save_checkpoint(path: &Path, cp: &Checkpoint) -> Result<()> {
    std::fs::write(path, serde_json::to_string(cp)?).with_context(|| format!("writing {}", path.display()))
}

// ---------- Helpers ----------

fn i(v: I256) -> f64 {
    v.to_string().parse().unwrap_or(f64::NAN)
}

/// Rates from the resolvers: 1e2 precision (100 = 1 %).
fn pct(v: f64) -> f64 {
    v / 100.0
}

fn finite(x: f64) -> f64 {
    if x.is_finite() { x } else { 0.0 }
}

fn day_of(ts: u64) -> u64 {
    ts - ts % DAY
}

fn log_meta(log: &alloy::rpc::types::Log) -> (u64, String, u64) {
    (
        log.block_number.unwrap_or_default(),
        log.transaction_hash.map(|h| h.to_string()).unwrap_or_default(),
        log.log_index.unwrap_or_default(),
    )
}

struct VaultInfo {
    id: u64,
    col: SideOut,
    debt: SideOut,
    col_decimals: i32,
    debt_decimals: i32,
}

/// Token registry: metadata from the Fluid API, else ERC-20 calls; prices from the API, else DefiLlama.
struct Tokens<'a> {
    provider: &'a DynProvider,
    api: HashMap<String, api::ApiToken>,
    native_symbol: &'static str,
    map: BTreeMap<String, TokenOut>,
}

impl Tokens<'_> {
    async fn ensure(&mut self, t: Address) {
        let key = lc(t);
        if self.map.contains_key(&key) {
            return;
        }
        let from_api = self.api.get(&key);
        let (symbol, decimals) = match from_api.and_then(|a| Some((a.symbol.clone()?, a.decimals?))) {
            Some(sd) => sd,
            None if t == NATIVE_TOKEN => (self.native_symbol.to_string(), 18),
            None => onchain::erc20_meta(self.provider, t).await.unwrap_or_else(|| ("?".into(), 18)),
        };
        self.map.insert(
            key.clone(),
            TokenOut {
                address: key,
                symbol,
                decimals,
                price_usd: from_api.and_then(|a| a.price_usd()),
                logo_url: from_api.and_then(|a| a.logo_url.clone()),
            },
        );
    }
    fn decimals(&self, t: &str) -> i32 {
        self.map.get(t).map(|x| x.decimals as i32).unwrap_or(18)
    }
    fn price(&self, t: &str) -> Option<f64> {
        self.map.get(t).and_then(|x| x.price_usd)
    }
    fn units(&self, t: &str, raw: U256) -> f64 {
        f(raw) / 10f64.powi(self.decimals(t))
    }
}

/// Current USD value of one unit of a side (token or DEX share).
fn unit_usd(side: &SideOut, price: impl Fn(&str) -> Option<f64>) -> Option<f64> {
    match &side.per_share {
        Some(ps) if ps.len() == 2 => Some(ps[0] * price(&side.tokens[0])? + ps[1] * price(&side.tokens[1])?),
        Some(_) => None,
        None => price(&side.tokens[0]),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiProgram {
    id: String,
    chain_id: u64,
    contract: String,
    reward_token: ApiRewardToken,
    start_block: u64,
    end_block: u64,
}
#[derive(Deserialize)]
struct ApiRewardToken {
    address: String,
}

// ---------- Main entry ----------

pub async fn run(
    http: &reqwest::Client,
    provider: &DynProvider,
    chain_id: u64,
    logs_rpc: Option<String>,
    out_dir: &Path,
) -> Result<()> {
    let cfg: ChainConfig = chain_config(chain_id)?;
    // Treasury and buyback contract: constants on Ethereum (checked 16/12/2026), read from the Reserve elsewhere.
    let (treasury, buyback, fluid_token) = if chain_id == 1 {
        (TREASURY_ETH, BUYBACK_ETH, FLUID_TOKEN_ETH)
    } else {
        let r = IReserveAddresses::new(RESERVE, provider);
        // Older Reserve implementations (Arbitrum) have neither getter: withdrawals are then labelled by reason only.
        let t = r.TREASURY_ADDRESS().call().await.unwrap_or(Address::ZERO);
        let b = r.BUYBACK_CONTRACT_ADDRESS().call().await.unwrap_or(Address::ZERO);
        eprintln!("      Reserve: treasury {t}, buyback {b}");
        (t, b, FLUID_TOKEN_BRIDGED)
    };
    let res = onchain::resolvers(chain_id)?;
    let block = provider.get_block_number().await.context("eth_blockNumber")?;
    let at = BlockId::number(block);
    let dir = out_dir.join(chain_id.to_string());
    let path = dir.join("financials.json");
    let partial_path = dir.join("financials.partial.json");
    let load = |p: &Path| -> Option<Checkpoint> {
        std::fs::read_to_string(p).ok().and_then(|s| serde_json::from_str(&s).ok()).filter(|c: &Checkpoint| c.chain_id == chain_id)
    };
    // The partial file only exists while a run is unfinished: it is always ahead of the final file.
    let previous: Option<Checkpoint> = load(&partial_path).or_else(|| load(&path));
    if let Some(p) = previous.as_ref().filter(|_| partial_path.exists()) {
        eprintln!("resuming an interrupted run: events scanned to block {}", p.scanned_to_block);
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();

    // 1. Current state: Liquidity markets, vaults, DEX share composition, fTokens (API).
    eprintln!("[1/6] markets, vaults, fTokens at block {block}…");
    let (api_snap, chain) = tokio::join!(api::fetch(http, chain_id), onchain::fetch(provider, chain_id));
    let api_snap = api_snap.context("Fluid API")?;
    let chain = chain.context("Liquidity resolver")?;
    let mut tokens = Tokens { provider, api: api_snap.token_index(), native_symbol: cfg.native_symbol, map: BTreeMap::new() };

    let vault_res = VaultResolverJ::new(res.vault, provider);
    let all_vaults = async {
        // In chunks: with ~190 vaults the single call exceeds the 50M eth_call gas cap of publicnode.
        let addrs = vault_res.getAllVaultsAddresses().block(at).call().await.context("VaultResolver.getAllVaultsAddresses")?;
        let mut all = Vec::new();
        for chunk in addrs.chunks(40) {
            all.extend(vault_res.getVaultsEntireData_0(chunk.to_vec()).block(at).call().await.context("VaultResolver.getVaultsEntireData")?);
        }
        anyhow::Ok(all)
    }.await?;
    let dex_res = DexResolverJ::new(res.dex, provider);
    let dexes = dex_res.getAllDexEntireDatas().block(at).call().await.context("DexResolver.getAllDexEntireDatas")?;
    // DexResolver reserves are in native token decimals; shares have 18 decimals.
    let mut dex_shares: HashMap<Address, ([f64; 2], [f64; 2], f64, f64)> = HashMap::new();
    for d in &dexes {
        dex_shares.insert(
            d.dex,
            (
                [f(d.colReserves.token0RealReserves), f(d.colReserves.token1RealReserves)],
                [f(d.debtReserves.token0Debt), f(d.debtReserves.token1Debt)],
                f(d.dexState.totalSupplyShares) / 1e18,
                f(d.dexState.totalBorrowShares) / 1e18,
            ),
        );
    }

    for m in &chain.markets {
        tokens.ensure(m.token).await;
    }
    for v in &all_vaults {
        let c = &v.constantVariables;
        for t in [c.supplyToken.token0, c.supplyToken.token1, c.borrowToken.token0, c.borrowToken.token1] {
            if t != Address::ZERO {
                tokens.ensure(t).await;
            }
        }
    }
    tokens.ensure(fluid_token).await;

    // Vault sides.
    let listed: HashSet<String> = api_snap.vaults.iter().map(|v| v.address.to_lowercase()).collect();
    let mut vault_info: HashMap<Address, VaultInfo> = HashMap::new();
    let mut vaults_out = Vec::new();
    for v in &all_vaults {
        let c = &v.constantVariables;
        let side = |smart: bool, t0: Address, t1: Address, dex: Address, col: bool, tk: &Tokens| -> SideOut {
            let toks: Vec<Address> = if smart || t1 != Address::ZERO { vec![t0, t1] } else { vec![t0] };
            let syms: Vec<String> =
                toks.iter().map(|t| tk.map.get(&lc(*t)).map(|x| x.symbol.clone()).unwrap_or("?".into())).collect();
            let per_share = smart.then(|| {
                let Some((cr, dr, cs, ds)) = dex_shares.get(&dex) else { return vec![] };
                let (r, total) = if col { (cr, *cs) } else { (dr, *ds) };
                if total <= 0.0 {
                    return vec![];
                }
                (0..2).map(|i| r[i] / 10f64.powi(tk.decimals(&lc(toks[i]))) / total).collect()
            });
            let mut s = SideOut {
                label: syms.join("/"),
                tokens: toks.iter().map(|t| lc(*t)).collect(),
                smart,
                per_share,
                unit_usd: None,
            };
            s.unit_usd = unit_usd(&s, |t| tk.price(t));
            s
        };
        let col = side(v.isSmartCol, c.supplyToken.token0, c.supplyToken.token1, c.supply, true, &tokens);
        let debt = side(v.isSmartDebt, c.borrowToken.token0, c.borrowToken.token1, c.borrow, false, &tokens);
        let col_dec = if col.smart { 18 } else { tokens.decimals(&col.tokens[0]) };
        let debt_dec = if debt.smart { 18 } else { tokens.decimals(&debt.tokens[0]) };
        let t = &v.totalSupplyAndBorrow;
        let units = |raw: U256, d: i32| f(raw) / 10f64.powi(d);
        let (sup_v, sup_l) = (units(t.totalSupplyVault, col_dec), units(t.totalSupplyLiquidityOrDex, col_dec));
        let (bor_v, bor_l) = (units(t.totalBorrowVault, debt_dec), units(t.totalBorrowLiquidityOrDex, debt_dec));
        let r = &v.exchangePricesAndRates;
        let (srl, srv) = (pct(f(r.supplyRateLiquidity)), pct(i(r.supplyRateVault)));
        let (brl, brv) = (pct(f(r.borrowRateLiquidity)), pct(i(r.borrowRateVault)));
        let id: u64 = c.vaultId.saturating_to();
        // Margin per year: suppliers earn less than the Liquidity rate, borrowers pay more.
        let supply_net = col.unit_usd.map(|p| sup_v * (srl - srv) / 100.0 * p);
        let borrow_net = debt.unit_usd.map(|p| bor_v * (brv - brl) / 100.0 * p);
        let pending_col = sup_l - sup_v;
        let pending_debt = bor_v - bor_l;
        let pending_usd = match (col.unit_usd, debt.unit_usd) {
            (Some(a), Some(b)) => Some(pending_col * a + pending_debt * b),
            _ => None,
        };
        vaults_out.push(VaultOut {
            id,
            address: lc(v.vault),
            vault_type: (c.vaultType.saturating_to::<u64>() / 10_000).max(1) as u8,
            supply_usd: col.unit_usd.map(|p| p * sup_v),
            borrow_usd: debt.unit_usd.map(|p| p * bor_v),
            supply_magnifier: v.configs.supplyRateMagnifier,
            borrow_magnifier: v.configs.borrowRateMagnifier,
            supply_rate_liquidity_pct: srl,
            supply_rate_vault_pct: srv,
            borrow_rate_liquidity_pct: brl,
            borrow_rate_vault_pct: brv,
            rewards_or_fee_supply_pct: pct(i(r.rewardsOrFeeRateSupply)),
            rewards_or_fee_borrow_pct: pct(i(r.rewardsOrFeeRateBorrow)),
            supply_net_usd_year: supply_net.map(finite),
            borrow_net_usd_year: borrow_net.map(finite),
            pending_col: finite(pending_col),
            pending_debt: finite(pending_debt),
            pending_usd: pending_usd.map(finite),
            listed: listed.contains(&lc(v.vault)),
            collateral: col.clone(),
            debt: debt.clone(),
        });
        vault_info.insert(v.vault, VaultInfo { id, col, debt, col_decimals: col_dec, debt_decimals: debt_dec });
    }
    vaults_out.sort_by_key(|v| v.id);

    // Liquidity markets: revenue run-rate = borrow with interest × borrow rate × fee.
    let mut markets = Vec::new();
    for m in &chain.markets {
        let key = lc(m.token);
        let d = &m.data;
        let dec = tokens.decimals(&key);
        let scale = 10f64.powi(dec);
        let borrow_with_interest = f(d.borrowRawInterest) * f(d.borrowExchangePrice) / EXCHANGE_PRICE_PRECISION / scale;
        let borrow_apr = pct(f(d.borrowRate));
        let fee = pct(f(d.fee));
        let interest = borrow_with_interest * borrow_apr / 100.0;
        let revenue = interest * fee / 100.0;
        let uncollected = tokens.units(&key, d.revenue);
        let price = tokens.price(&key);
        markets.push(MarketOut {
            supply_usd: price.map(|p| tokens.units(&key, d.totalSupply) * p),
            borrow_usd: price.map(|p| tokens.units(&key, d.totalBorrow) * p),
            borrow_apr_pct: borrow_apr,
            supply_apr_pct: pct(f(d.supplyRate)),
            fee_pct: fee,
            interest_year: finite(interest),
            interest_usd_year: price.map(|p| finite(interest * p)),
            revenue_year: finite(revenue),
            revenue_usd_year: price.map(|p| finite(revenue * p)),
            uncollected: finite(uncollected),
            uncollected_usd: price.map(|p| finite(uncollected * p)),
            token: key,
        });
    }
    markets.sort_by(|a, b| b.revenue_usd_year.unwrap_or(0.0).total_cmp(&a.revenue_usd_year.unwrap_or(0.0)));

    // fTokens: rewards run-rate from the API rewards rate.
    let mut ftoken_asset: HashMap<Address, Address> = HashMap::new();
    let mut ftokens = Vec::new();
    for ft in &api_snap.ftokens {
        let addr: Address = ft.address.parse().context("fToken address")?;
        let asset: Address = ft.asset.address.parse().context("fToken asset")?;
        tokens.ensure(asset).await;
        tokens.ensure(addr).await;
        ftoken_asset.insert(addr, asset);
        let assets = f(ft.total_assets.parse().unwrap_or_default()) / 10f64.powi(ft.decimals as i32);
        let usd = ft.asset.price_usd().map(|p| assets * p);
        let rewards = ft.rewards_rate.parse::<f64>().unwrap_or(0.0) / 100.0;
        ftokens.push(FTokenOut {
            address: lc(addr),
            symbol: ft.symbol.clone(),
            asset: lc(asset),
            total_assets_usd: usd,
            supply_apr_pct: ft.supply_rate.parse::<f64>().unwrap_or(0.0) / 100.0,
            rewards_apr_pct: rewards,
            rewards_usd_year: usd.map(|u| u * rewards / 100.0),
        });
    }

    // 2. Events on the Liquidity, the Reserve and the buyback contract (incremental).
    let logs_rpc = logs_rpc.or(cfg.default_logs_rpc.map(str::to_owned)).context("no log RPC: pass --logs-rpc")?;
    let logs_provider = onchain::connect(&logs_rpc)?;
    let from = previous.as_ref().map(|p| p.scanned_to_block + 1).unwrap_or(cfg.start_block);
    eprintln!("[2/6] revenue, rebalance, withdrawal and buyback events, blocks {from}..={block} via {logs_rpc}…");
    let topics = vec![
        LogCollectRevenue::SIGNATURE_HASH,
        LogRebalanceFToken::SIGNATURE_HASH,
        LogRebalanceVault::SIGNATURE_HASH,
        LogWithdrawFunds::SIGNATURE_HASH,
        LogBuyback::SIGNATURE_HASH,
        LogTokenSwap::SIGNATURE_HASH,
        LogCollectFluidTokensToTreasury::SIGNATURE_HASH,
        LogCollectTokensToTreasury::SIGNATURE_HASH,
    ];
    let template = Filter::new().address({ let mut a = vec![LIQUIDITY, RESERVE]; if buyback != Address::ZERO { a.push(buyback); } a }).event_signature(topics);
    let merkle_done = previous.as_ref().and_then(|p| p.merkle_scanned_to_block);

    let mut collects = previous.as_ref().map(|p| p.collects.clone()).unwrap_or_default();
    let mut rebalances = previous.as_ref().map(|p| p.rebalances.clone()).unwrap_or_default();
    let mut transfers = previous.as_ref().map(|p| p.transfers.clone()).unwrap_or_default();
    let mut swaps = previous.as_ref().map(|p| p.swaps.clone()).unwrap_or_default();
    // Cached events keep their tokens: make sure they are in the registry.
    let cached_tokens: Vec<String> = collects
        .iter()
        .map(|c| c.token.clone())
        .chain(transfers.iter().map(|t| t.token.clone()))
        .chain(swaps.iter().flat_map(|s| [s.token_in.clone(), s.token_out.clone()]))
        .collect();
    for t in cached_tokens {
        if let Ok(a) = t.parse() {
            tokens.ensure(a).await;
        }
    }

    let mut ts_cache: HashMap<u64, u64> = HashMap::new();
    let mut undecoded = 0usize;
    let (mut n_new, mut n_unknown) = (0usize, 0usize);
    let mut seg_from = from;
    while seg_from <= block {
    let seg_to = (seg_from + cfg.blocks_in(SEGMENT_SECS) - 1).min(block);
    let logs = scan_filter(&logs_provider, &template, seg_from, seg_to, cfg.logs_chunk).await?;
    for log in &logs {
        let (n, tx, log_index) = log_meta(log);
        let ts = match crate::liquidations::log_ts(log) {
            Some(t) => t,
            None => crate::liquidations::interp_ts(&logs_provider, &mut ts_cache, n).await?,
        };
        let topic0 = log.topics().first().copied().unwrap_or(B256::ZERO);
        let src = log.address();
        n_new += 1;
        macro_rules! decode {
            ($e:ty) => {
                match log.log_decode::<$e>() {
                    Ok(l) => l.inner.data,
                    Err(_) => {
                        undecoded += 1;
                        continue;
                    }
                }
            };
        }
        if src == LIQUIDITY && topic0 == LogCollectRevenue::SIGNATURE_HASH {
            let e = decode!(LogCollectRevenue);
            tokens.ensure(e.token).await;
            let token = lc(e.token);
            collects.push(CollectOut { block: n, ts, tx, log_index, amount: tokens.units(&token, e.amount), token, usd: None });
        } else if src == RESERVE && topic0 == LogRebalanceVault::SIGNATURE_HASH {
            let e = decode!(LogRebalanceVault);
            let (kind, vault_id, col, debt) = match vault_info.get(&e.protocol) {
                Some(v) => (
                    "vault",
                    Some(v.id),
                    i(e.colAmount) / 10f64.powi(v.col_decimals),
                    i(e.debtAmount) / 10f64.powi(v.debt_decimals),
                ),
                None => {
                    n_unknown += 1;
                    ("other", None, i(e.colAmount), i(e.debtAmount))
                }
            };
            rebalances.push(RebalanceOut {
                block: n,
                ts,
                tx,
                log_index,
                kind: kind.into(),
                protocol: lc(e.protocol),
                vault_id,
                col_amount: col,
                debt_amount: debt,
                revenue_usd: None,
                expense_usd: None,
            });
        } else if src == RESERVE && topic0 == LogRebalanceFToken::SIGNATURE_HASH {
            let e = decode!(LogRebalanceFToken);
            let asset = match ftoken_asset.get(&e.protocol) {
                Some(a) => Some(*a),
                None => IFTokenView::new(e.protocol, provider).asset().call().await.ok(),
            };
            let (kind, amount) = match asset {
                Some(a) => {
                    tokens.ensure(a).await;
                    ftoken_asset.insert(e.protocol, a);
                    ("ftoken", tokens.units(&lc(a), e.amount))
                }
                None => ("other", f(e.amount)),
            };
            rebalances.push(RebalanceOut {
                block: n,
                ts,
                tx,
                log_index,
                kind: kind.into(),
                protocol: lc(e.protocol),
                vault_id: None,
                col_amount: amount,
                debt_amount: 0.0,
                revenue_usd: None,
                expense_usd: None,
            });
        } else if src == RESERVE && topic0 == LogWithdrawFunds::SIGNATURE_HASH {
            let e = decode!(LogWithdrawFunds);
            tokens.ensure(e.token).await;
            let token = lc(e.token);
            let label = match e.receiver {
                r if r == treasury => "treasury",
                r if r == buyback => "buyback",
                _ => "other",
            };
            transfers.push(TransferOut {
                block: n,
                ts,
                tx,
                log_index,
                kind: "reserve_withdraw".into(),
                amount: tokens.units(&token, e.amount),
                token,
                usd: None,
                receiver: lc(e.receiver),
                receiver_label: label.into(),
                reason: e.reason,
            });
        } else if src == buyback && (topic0 == LogBuyback::SIGNATURE_HASH || topic0 == LogTokenSwap::SIGNATURE_HASH) {
            let (kind, t_in, t_out, sell, buy) = if topic0 == LogBuyback::SIGNATURE_HASH {
                let e = decode!(LogBuyback);
                ("buyback", e.tokenIn, e.tokenOut, e.sellAmount, e.buyAmount)
            } else {
                let e = decode!(LogTokenSwap);
                let k = if e.tokenOut == fluid_token { "buyback" } else { "swap" };
                (k, e.tokenIn, e.tokenOut, e.sellAmount, e.buyAmount)
            };
            tokens.ensure(t_in).await;
            tokens.ensure(t_out).await;
            let (ti, to) = (lc(t_in), lc(t_out));
            swaps.push(SwapOut {
                block: n,
                ts,
                tx,
                log_index,
                kind: kind.into(),
                sell_amount: tokens.units(&ti, sell),
                buy_amount: tokens.units(&to, buy),
                token_in: ti,
                token_out: to,
                sell_usd: None,
                buy_usd: None,
            });
        } else if src == buyback
            && (topic0 == LogCollectFluidTokensToTreasury::SIGNATURE_HASH
                || topic0 == LogCollectTokensToTreasury::SIGNATURE_HASH)
        {
            let (token, amount) = if topic0 == LogCollectFluidTokensToTreasury::SIGNATURE_HASH {
                let e = decode!(LogCollectFluidTokensToTreasury);
                (fluid_token, e.amount)
            } else {
                let e = decode!(LogCollectTokensToTreasury);
                (e.token, e.amount)
            };
            tokens.ensure(token).await;
            let token = lc(token);
            transfers.push(TransferOut {
                block: n,
                ts,
                tx,
                log_index,
                kind: "buyback_to_treasury".into(),
                amount: tokens.units(&token, amount),
                token,
                usd: None,
                receiver: lc(treasury),
                receiver_label: "treasury".into(),
                reason: String::new(),
            });
        } else {
            n_new -= 1;
        }
    }
    save_checkpoint(
        &partial_path,
        &Checkpoint {
            chain_id,
            scanned_to_block: seg_to,
            merkle_scanned_to_block: merkle_done,
            merkle_programs: previous.as_ref().map(|p| p.merkle_programs.clone()).unwrap_or_default(),
            collects: collects.clone(),
            rebalances: rebalances.clone(),
            transfers: transfers.clone(),
            swaps: swaps.clone(),
            merkle_claims: previous.as_ref().map(|p| p.merkle_claims.clone()).unwrap_or_default(),
        },
    )?;
    eprintln!("      checkpoint: events scanned to block {seg_to}");
    seg_from = seg_to + 1;
    }
    eprintln!("      {n_new} new events ({undecoded} not decodable, {n_unknown} rebalances of unknown protocols)");

    // 3. Merkle incentives: transfers out of the distributors (claims), aggregated per program and day.
    eprintln!("[3/6] Merkle programs and claims…");
    let programs: Vec<MerkleProgram> = match http.get(MERKLE_API).send().await.and_then(|r| r.error_for_status()) {
        Ok(r) => r
            .json::<Vec<ApiProgram>>()
            .await
            .context("Merkle API JSON")?
            .into_iter()
            .filter(|p| p.chain_id == chain_id)
            .map(|p| MerkleProgram {
                id: p.id,
                contract: p.contract.to_lowercase(),
                reward_token: p.reward_token.address.to_lowercase(),
                start_block: p.start_block,
                end_block: p.end_block,
            })
            .collect(),
        Err(e) => {
            eprintln!("      warning: Merkle API failed ({e}), keeping cached programs");
            previous.as_ref().map(|p| p.merkle_programs.clone()).unwrap_or_default()
        }
    };
    let mut claims: Vec<ClaimDay> = previous.as_ref().map(|p| p.merkle_claims.clone()).unwrap_or_default();
    let merkle_from = merkle_done.map(|b| b + 1).unwrap_or_else(|| programs.iter().map(|p| p.start_block).min().unwrap_or(block));
    let distributors: Vec<Address> = programs.iter().filter_map(|p| p.contract.parse().ok()).collect();
    let reward_tokens: Vec<Address> = {
        let mut v: Vec<Address> = programs.iter().filter_map(|p| p.reward_token.parse().ok()).collect();
        v.sort();
        v.dedup();
        v
    };
    for t in &reward_tokens {
        tokens.ensure(*t).await;
    }
    if !distributors.is_empty() && merkle_from <= block {
        let template = Filter::new()
            .address(reward_tokens.clone())
            .event_signature(Transfer::SIGNATURE_HASH)
            .topic1(distributors.iter().map(|a| a.into_word()).collect::<Vec<B256>>());
        // Several programs can share a distributor: attribute a claim to the program whose window contains it.
        let mut idx: HashMap<(String, u64, String), usize> =
            claims.iter().enumerate().map(|(i, c)| ((c.program.clone(), c.day, c.token.clone()), i)).collect();
        let mut n_claims = 0usize;
        let mut seg_from = merkle_from;
        while seg_from <= block {
        let seg_to = (seg_from + cfg.blocks_in(SEGMENT_SECS) - 1).min(block);
        let logs = scan_filter(&logs_provider, &template, seg_from, seg_to, cfg.logs_chunk).await?;
        n_claims += logs.len();
        for log in &logs {
            let Ok(e) = log.log_decode::<Transfer>() else { continue };
            let e = e.inner.data;
            let (n, _, _) = log_meta(log);
            let token = lc(log.address());
            let from = lc(e.from);
            let program = programs
                .iter()
                .filter(|p| p.contract == from && p.reward_token == token)
                .min_by_key(|p| if (p.start_block..=p.end_block.max(p.start_block)).contains(&n) { 0 } else { 1 })
                .map(|p| p.id.clone())
                .unwrap_or_else(|| format!("unknown:{from}"));
            let ts = match crate::liquidations::log_ts(log) {
                Some(t) => t,
                None => crate::liquidations::interp_ts(&logs_provider, &mut ts_cache, n).await?,
            };
            let day = day_of(ts);
            let amount = tokens.units(&token, e.value);
            let key = (program.clone(), day, token.clone());
            match idx.get(&key) {
                Some(&i) => {
                    claims[i].amount += amount;
                    claims[i].claims += 1;
                    claims[i].usd = None; // reprice the whole day
                }
                None => {
                    idx.insert(key, claims.len());
                    claims.push(ClaimDay { program, day, token, amount, usd: None, claims: 1 });
                }
            }
        }
        save_checkpoint(
            &partial_path,
            &Checkpoint {
                chain_id,
                scanned_to_block: block,
                merkle_scanned_to_block: Some(seg_to),
                merkle_programs: programs.clone(),
                collects: collects.clone(),
                rebalances: rebalances.clone(),
                transfers: transfers.clone(),
                swaps: swaps.clone(),
                merkle_claims: claims.clone(),
            },
        )?;
        eprintln!("      checkpoint: claims scanned to block {seg_to}");
        seg_from = seg_to + 1;
        }
        eprintln!("      {n_claims} claim transfers");
    }

    // 4. Prices: DefiLlama current for tokens without an API price, then historical at noon UTC of each event day.
    eprintln!("[4/6] prices (DefiLlama)…");
    let missing: Vec<String> = tokens.map.values().filter(|t| t.price_usd.is_none()).map(|t| t.address.clone()).collect();
    if !missing.is_empty() {
        let ids: Vec<String> = missing.iter().map(|a| llama_id(&cfg, a)).collect();
        for chunk in ids.chunks(60).zip(missing.chunks(60)) {
            if let Ok(prices) = llama_current(http, chunk.0).await {
                for (id, addr) in chunk.0.iter().zip(chunk.1) {
                    if let Some(p) = prices.get(id) {
                        tokens.map.get_mut(addr).unwrap().price_usd = Some(*p);
                    }
                }
            }
        }
    }
    let price_ts = |ts: u64| (day_of(ts) + DAY / 2).min(now.saturating_sub(3600));
    let vault_by_id: HashMap<u64, &VaultInfo> = vault_info.values().map(|v| (v.id, v)).collect();
    let rebalance_tokens = |r: &RebalanceOut| -> Vec<String> {
        match (r.kind.as_str(), r.vault_id.and_then(|id| vault_by_id.get(&id))) {
            ("vault", Some(v)) => v.col.tokens.iter().chain(v.debt.tokens.iter()).cloned().collect(),
            ("ftoken", _) => r.protocol.parse::<Address>().ok().and_then(|a| ftoken_asset.get(&a)).map(|a| vec![lc(*a)]).unwrap_or_default(),
            _ => vec![],
        }
    };
    let mut wanted: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    let mut want = |t: &str, ts: u64| wanted.entry(llama_id(&cfg, t)).or_default().push(price_ts(ts));
    for c in collects.iter().filter(|c| c.usd.is_none()) {
        want(&c.token, c.ts);
    }
    for r in rebalances.iter().filter(|r| r.revenue_usd.is_none()) {
        for t in rebalance_tokens(r) {
            want(&t, r.ts);
        }
    }
    for t in transfers.iter().filter(|t| t.usd.is_none()) {
        want(&t.token, t.ts);
    }
    for s in swaps.iter().filter(|s| s.sell_usd.is_none() || s.buy_usd.is_none()) {
        want(&s.token_in, s.ts);
        want(&s.token_out, s.ts);
    }
    for c in claims.iter().filter(|c| c.usd.is_none()) {
        want(&c.token, c.day + DAY / 2);
    }
    let hist = llama_historical(http, wanted).await?;
    // Historical price, else the current price for very recent events (DefiLlama may not have the point yet).
    let price_at = |t: &str, ts: u64| -> Option<f64> {
        hist.get(&(llama_id(&cfg, t), price_ts(ts)))
            .copied()
            .or_else(|| if now.saturating_sub(ts) < 2 * DAY { tokens.price(t) } else { None })
    };
    let side_value = |side: &SideOut, amount: f64, ts: u64| -> Option<f64> {
        match &side.per_share {
            Some(ps) if ps.len() == 2 => {
                Some(amount * (ps[0] * price_at(&side.tokens[0], ts)? + ps[1] * price_at(&side.tokens[1], ts)?))
            }
            Some(_) => None,
            None => Some(amount * price_at(&side.tokens[0], ts)?),
        }
    };
    for c in collects.iter_mut().filter(|c| c.usd.is_none()) {
        c.usd = price_at(&c.token, c.ts).map(|p| p * c.amount);
    }
    for r in rebalances.iter_mut().filter(|r| r.revenue_usd.is_none()) {
        match r.kind.as_str() {
            "vault" => {
                let Some(v) = r.vault_id.and_then(|id| vault_by_id.get(&id)) else { continue };
                let (Some(col), Some(debt)) =
                    (side_value(&v.col, r.col_amount, r.ts), side_value(&v.debt, r.debt_amount, r.ts))
                else {
                    continue;
                };
                // col < 0: withdrawn to the Reserve (margin); debt > 0: borrowed to the Reserve (margin).
                r.revenue_usd = Some(finite((-col).max(0.0) + debt.max(0.0)));
                r.expense_usd = Some(finite(col.max(0.0) + (-debt).max(0.0)));
            }
            "ftoken" => {
                let Some(a) = r.protocol.parse().ok().and_then(|a: Address| ftoken_asset.get(&a).copied()) else {
                    continue;
                };
                let Some(p) = price_at(&lc(a), r.ts) else { continue };
                r.revenue_usd = Some(0.0);
                r.expense_usd = Some(finite(r.col_amount * p));
            }
            _ => {}
        }
    }
    for t in transfers.iter_mut().filter(|t| t.usd.is_none()) {
        t.usd = price_at(&t.token, t.ts).map(|p| p * t.amount);
    }
    for s in swaps.iter_mut() {
        if s.sell_usd.is_none() {
            s.sell_usd = price_at(&s.token_in, s.ts).map(|p| p * s.sell_amount);
        }
        if s.buy_usd.is_none() {
            s.buy_usd = price_at(&s.token_out, s.ts).map(|p| p * s.buy_amount);
        }
    }
    for c in claims.iter_mut().filter(|c| c.usd.is_none()) {
        c.usd = price_at(&c.token, c.day + DAY / 2).map(|p| p * c.amount);
    }

    // 5. Holdings of the Reserve, the treasury and the buyback contract.
    eprintln!("[5/6] holdings…");
    // The first run scans for ~25 minutes: by now the start block is too old for a non-archive RPC
    // ("missing trie node"), so balances are read at a fresh block.
    let at = BlockId::number(provider.get_block_number().await.context("eth_blockNumber")?);
    let holders: Vec<(&str, Address)> =
        [("reserve", RESERVE), ("treasury", treasury), ("buyback", buyback)].into_iter().filter(|h| h.1 != Address::ZERO).collect();
    let token_list: Vec<Address> = tokens.map.keys().filter_map(|k| k.parse().ok()).collect();
    let queries: Vec<(&str, Address, Address)> =
        holders.iter().flat_map(|(l, h)| token_list.iter().map(move |t| (*l, *h, *t))).collect();
    let balances: Vec<(&str, Address, Result<U256, String>)> = stream::iter(queries)
        .map(|(label, holder, token)| async move {
            let bal = if token == NATIVE_TOKEN {
                retry(|| async { provider.get_balance(holder).block_id(at).await.map_err(|e| e.to_string()) }).await
            } else {
                retry(|| async {
                    IERC20Balance::new(token, provider).balanceOf(holder).block(at).call().await.map_err(|e| e.to_string())
                })
                .await
            };
            (label, token, bal)
        })
        .buffer_unordered(6)
        .collect()
        .await;
    let failed = balances.iter().filter(|b| b.2.is_err()).count();
    if failed > 0 {
        eprintln!("      warning: {failed} balance calls failed, those balances are left out");
    }
    let mut holdings = Vec::new();
    for (label, token, bal) in balances.into_iter().filter_map(|(l, t, b)| Some((l, t, b.ok()?))).filter(|b| !b.2.is_zero()) {
        let key = lc(token);
        let amount = tokens.units(&key, bal);
        let (usd, underlying) = match ftoken_asset.get(&token) {
            Some(asset) => {
                let assets = retry(|| async {
                    IFTokenView::new(token, provider).convertToAssets(bal).block(at).call().await.map_err(|e| e.to_string())
                })
                .await
                .ok();
                let a = lc(*asset);
                let usd = assets.and_then(|x| Some(tokens.units(&a, x) * tokens.price(&a)?));
                (usd, Some(a))
            }
            None => (tokens.price(&key).map(|p| p * amount), None),
        };
        holdings.push(HoldingOut { holder: label.into(), token: key, amount, usd: usd.map(finite), underlying });
    }
    holdings.sort_by(|a, b| b.usd.unwrap_or(0.0).total_cmp(&a.usd.unwrap_or(0.0)));

    // 6. Write.
    eprintln!("[6/6] writing…");
    let key = |b: u64, l: u64| (std::cmp::Reverse(b), std::cmp::Reverse(l));
    collects.sort_by_key(|e| key(e.block, e.log_index));
    collects.dedup_by(|a, b| a.tx == b.tx && a.log_index == b.log_index);
    rebalances.sort_by_key(|e| key(e.block, e.log_index));
    rebalances.dedup_by(|a, b| a.tx == b.tx && a.log_index == b.log_index);
    transfers.sort_by_key(|e| key(e.block, e.log_index));
    transfers.dedup_by(|a, b| a.tx == b.tx && a.log_index == b.log_index);
    swaps.sort_by_key(|e| key(e.block, e.log_index));
    swaps.dedup_by(|a, b| a.tx == b.tx && a.log_index == b.log_index);
    claims.sort_by(|a, b| (a.day, &a.program).cmp(&(b.day, &b.program)));

    let notes = vec![
        "Liquidity revenue is counted when collected to the Reserve (LogCollectRevenue); the part not collected yet is shown separately.".into(),
        "Vault margins and rewards are counted when the Reserve rebalances the vault (LogRebalanceVault); smart vault amounts are DEX shares valued with the current share composition.".into(),
        "USD values use DefiLlama prices at noon UTC of the event day.".into(),
        "Merkle incentives are token transfers out of the distributors listed by the Fluid Merkle API; programs paying partner tokens may be funded by the partner.".into(),
        "Run-rates use current rates and balances: Liquidity fee × borrow interest, vault rate magnifiers, fToken rewards rates.".into(),
    ];
    let file = FinancialsFile {
        generated_at: now,
        chain_id,
        block,
        scanned_to_block: block,
        merkle_scanned_to_block: block,
        addresses: Addresses { liquidity: lc(LIQUIDITY), reserve: lc(RESERVE), treasury: lc(treasury), buyback: lc(buyback) },
        tokens: tokens.map,
        markets,
        vaults: vaults_out,
        ftokens,
        collects,
        rebalances,
        transfers,
        swaps,
        merkle_programs: programs,
        merkle_claims: claims,
        holdings,
        notes,
    };
    std::fs::create_dir_all(&dir)?;
    std::fs::write(&path, serde_json::to_string(&file)?)?;
    // The final file now holds everything the checkpoint had.
    let _ = std::fs::remove_file(&partial_path);

    let sum = |it: &mut dyn Iterator<Item = Option<f64>>| it.flatten().sum::<f64>();
    let collected = sum(&mut file.collects.iter().map(|c| c.usd));
    let vault_rev = sum(&mut file.rebalances.iter().map(|r| r.revenue_usd));
    let vault_exp = sum(&mut file.rebalances.iter().map(|r| r.expense_usd));
    let run_rate = sum(&mut file.markets.iter().map(|m| m.revenue_usd_year));
    eprintln!(
        "block {block}: {} collects (${:.1}M), rebalances revenue ${:.1}M / rewards ${:.1}M, {} transfers, {} swaps, {} claim-days; Liquidity revenue run-rate ${:.1}M/yr → {}",
        file.collects.len(),
        collected / 1e6,
        vault_rev / 1e6,
        vault_exp / 1e6,
        file.transfers.len(),
        file.swaps.len(),
        file.merkle_claims.len(),
        run_rate / 1e6,
        path.display()
    );
    Ok(())
}
