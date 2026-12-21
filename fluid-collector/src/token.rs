//! FLUID token data for the dashboard: supply and where it sits, vesting, treasury and foundation flows,
//! FLUID reward emissions, market depth, price history and governance. Written to `<out>/<chainId>/token.json`
//! (read by `dashboard/token.html`, which also reads `financials.json` for buybacks and revenue, and `dex.json`).
//!
//! Contracts checked on-chain and on Sourcify (17/12/2026):
//! - Token `0x6f40…03eb`: `InstaTokenDelegator` proxy (ex-INST, renamed FLUID) → `InstaTokenDelegate`.
//!   100 M supply. Minting is possible: at most `mintCap` % (2 %) of the supply once per `minimumTimeBetweenMints`
//!   (365 days), after `mintingAllowedAfter`, by the `instaIndex` master (the governance Timelock). No burn function.
//! - Governance: `InstaGovernorBravoDelegator` `0x0204…fa1b` (Compound Bravo) with the Timelock `0x2386…1f4c`.
//! - Vesting: `InstaVestingFactory` `0x3b05…f029`, 50 `InstaTokenVesting` clones (`LogVestingStarted`). They all
//!   ended in June 2025; what is left in them is claimable, not locked.
//! - Treasury `0x2884…4d09` (DSA, `InstaAccountV2`) and buyback contract `0x9afb…12f1` (`FluidBuyback`) are read on
//!   the Reserve. The buyback sends the FLUID it buys to the treasury (`LogCollectFluidTokensToTreasury`).
//! - The treasury funds an Avocado wallet `0x4f6f…9e` ("FOUNDATION GRANT" in Reserve withdrawals). That wallet
//!   provides Uniswap v3 and Fluid liquidity and funds the Merkle distributors that pay FLUID rewards.
//!
//! Sources: RPC for state reads; `eth_getLogs` on the log RPC (mevblocker) for reward claims (cached, incremental);
//! the Blockscout v2 API for sparse history (token transfers of the treasury and foundation, vesting factory and
//! proposal events, top holders and their names); DefiLlama for prices; ParaSwap for executable quotes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use alloy::eips::BlockId;
use alloy::primitives::{Address, B256, U256, address};
use alloy::providers::{DynProvider, Provider};
use alloy::rpc::types::Filter;
use alloy::sol_types::SolEvent;
use anyhow::{Context, Result, bail};
use futures::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::liquidations::{block_timestamp, chain_config, lc, retry, scan_filter};
use crate::onchain;

alloy::sol! {
    event Transfer(address indexed from, address indexed to, uint256 value);
    event DelegateChanged(address indexed delegator, address indexed fromDelegate, address indexed toDelegate);
    event ProposalCreated(uint256 id, address proposer, address[] targets, uint256[] values, string[] signatures,
        bytes[] calldatas, uint256 startBlock, uint256 endBlock, string description);
    event VoteCast(address indexed voter, uint256 proposalId, uint8 support, uint256 votes, string reason);

    #[sol(rpc)]
    interface IFluidToken {
        function totalSupply() external view returns (uint256);
        function balanceOf(address owner) external view returns (uint256);
        function mintCap() external view returns (uint8);
        function minimumTimeBetweenMints() external view returns (uint32);
        function mintingAllowedAfter() external view returns (uint256);
        function transferPaused() external view returns (bool);
        function implementation() external view returns (address);
        function getCurrentVotes(address account) external view returns (uint96);
        function delegates(address account) external view returns (address);
    }
    #[sol(rpc)]
    interface IGovernorBravo {
        function proposalCount() external view returns (uint256);
        function quorumVotes() external view returns (uint256);
        function proposalThreshold() external view returns (uint256);
        function votingPeriod() external view returns (uint256);
        function votingDelay() external view returns (uint256);
        function state(uint256 proposalId) external view returns (uint8);
        function proposals(uint256 id) external view returns (
            uint256 id, address proposer, uint256 eta, uint256 startBlock, uint256 endBlock,
            uint256 forVotes, uint256 againstVotes, uint256 abstainVotes, bool canceled, bool executed
        );
    }
    #[sol(rpc)]
    interface ITimelock {
        function delay() external view returns (uint256);
    }
    #[sol(rpc)]
    interface IVesting {
        function recipient() external view returns (address);
        function vestingAmount() external view returns (uint256);
        function vestingBegin() external view returns (uint32);
        function vestingCliff() external view returns (uint32);
        function vestingEnd() external view returns (uint32);
        function terminateTime() external view returns (uint32);
    }
}

const TOKEN: Address = address!("0x6f40d4A6237C257fff2dB00FA0510DeEECd303eb");
const GOVERNOR: Address = address!("0x0204Cd037B2ec03605CFdFe482D8e257C765fA1B");
const TIMELOCK: Address = address!("0x2386DC45AdDed673317eF068992F19421B481F4c");
const VESTING_FACTORY: Address = address!("0x3b05a5295Aa749D78858E33ECe3b97bB3Ef4F029");
const RESERVE: Address = address!("0x264786EF916af64a1DB19F513F24a3681734ce92");
const TREASURY: Address = address!("0x28849D2b63fA8D361e5fc15cB8aBB13019884d09");
const BUYBACK: Address = address!("0x9Afb8C1798B93a8E04a18553eE65bAFa41a012F1");
const FOUNDATION: Address = address!("0x4F6F977aCDD1177DCD81aB83074855EcB9C2D49e");
const LIQUIDITY: Address = address!("0x52Aa899454998Be5b000Ad077a46Bbe360F4e497");
const UNIV3_POOL: Address = address!("0xc1cd3D0913f4633b43FcdDBCd7342bC9b71C676f");
const CCIP_POOL: Address = address!("0x639f35C5E212D61Fe14Bd5CD8b66aAe4df11A50c");
const POLYGON_BRIDGE: Address = address!("0x40ec5B33f54e0E8A33A975908C5BA1c14e5BbbDf");
const DEAD: Address = address!("0x000000000000000000000000000000000000dEaD");
const USDC: Address = address!("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
/// Deployment block of the token (INST, June 2021): start of the DelegateChanged scan.
const TOKEN_DEPLOY_BLOCK: u64 = 12_600_000;
/// FLUID bridged with CCIP: same address on Base, Arbitrum and Plasma.
const FLUID_BRIDGED: &str = "0x61e030a56d33e8260fdd81f03b162a79fe3449cd";
/// GeckoTerminal network id, display name, FLUID address there, public RPC (None: use the main provider).
const POOL_NETWORKS: [(&str, &str, &str, Option<&str>); 4] = [
    ("eth", "Ethereum", "0x6f40d4a6237c257fff2db00fa0510deeecd303eb", None),
    ("base", "Base", FLUID_BRIDGED, Some("https://base-rpc.publicnode.com")),
    ("arbitrum", "Arbitrum", FLUID_BRIDGED, Some("https://arbitrum-one-rpc.publicnode.com")),
    ("plasma", "Plasma", FLUID_BRIDGED, Some("https://rpc.plasma.to")),
];
/// Pools below this TVL (USD) are left out.
const POOL_MIN_TVL_USD: f64 = 1_000.0;
const GECKO: &str = "https://api.geckoterminal.com/api/v2";
const BLOCKSCOUT: &str = "https://eth.blockscout.com/api/v2";
/// Trade sizes (USD) quoted on ParaSwap to measure depth.
const QUOTE_SIZES_USD: [f64; 9] = [1_000.0, 5_000.0, 10_000.0, 25_000.0, 50_000.0, 100_000.0, 250_000.0, 500_000.0, 1_000_000.0];
/// Price history starts here (2024-01-01, before the rename to FLUID).
const PRICE_START: u64 = 1_704_067_200;
const DAY: u64 = 86_400;

// ---------- Output format ----------

#[derive(Serialize, Deserialize, Clone)]
pub struct Addresses {
    pub token: String,
    pub implementation: String,
    pub governor: String,
    pub timelock: String,
    pub vesting_factory: String,
    pub reserve: String,
    pub treasury: String,
    pub buyback: String,
    pub foundation: String,
    pub uniswap_v3_pool: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct SupplyOut {
    pub total_supply: f64,
    pub burned: f64,
    /// Total supply minus burned, treasury, foundation, buyback, unclaimed vesting and unclaimed rewards.
    pub circulating: f64,
    /// Mint rule of the token: `mint_cap_pct` % of the supply at most, once per `min_time_between_mints` seconds,
    /// not before `minting_allowed_after` (updated by each mint). Only the governance Timelock can mint.
    pub mint_cap_pct: f64,
    pub min_time_between_mints: u64,
    pub minting_allowed_after: u64,
    pub transfer_paused: bool,
    pub holders_count: Option<u64>,
}

/// One slice of the supply: where FLUID sits.
#[derive(Serialize, Deserialize, Clone)]
pub struct BucketOut {
    pub key: String,
    pub label: String,
    pub amount: f64,
    /// Counted out of the circulating supply.
    pub locked: bool,
    pub addresses: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct HolderOut {
    pub address: String,
    pub amount: f64,
    pub label: String,
    /// "treasury", "foundation", "protocol", "pool", "bridge", "vesting", "rewards", "contract" or "eoa".
    pub kind: String,
    /// Voting power (own balance + delegations received).
    pub votes: Option<f64>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct VestingOut {
    pub address: String,
    pub recipient: String,
    pub amount: f64,
    pub begin: u64,
    pub cliff: u64,
    pub end: u64,
    pub terminated_at: Option<u64>,
    /// FLUID still in the contract (vested but not claimed once `end` is past).
    pub balance: f64,
}

/// A FLUID transfer in or out of a tracked wallet (treasury, foundation, buyback).
#[derive(Serialize, Deserialize, Clone)]
pub struct FlowOut {
    pub ts: u64,
    pub block: u64,
    pub tx: String,
    /// The tracked wallet: "treasury", "foundation" or "buyback".
    pub wallet: String,
    /// "in" or "out".
    pub dir: String,
    pub amount: f64,
    pub counterparty: String,
    pub counterparty_label: String,
    /// "treasury", "foundation", "buyback", "rewards", "pool", "protocol", "bridge", "team" (other Avocado wallets),
    /// "contract" or "eoa".
    pub counterparty_kind: String,
}

/// A contract that pays FLUID rewards (Merkle distributor or staking rewards), found among foundation outflows.
#[derive(Serialize, Deserialize, Clone)]
pub struct DistributorOut {
    pub address: String,
    pub name: String,
    pub funded: f64,
    /// FLUID sent back to the foundation or treasury.
    pub returned: f64,
    pub claimed: f64,
    pub balance: f64,
}

/// FLUID claimed from the reward distributors on one UTC day.
#[derive(Serialize, Deserialize, Clone)]
pub struct ClaimDay {
    pub day: u64,
    pub amount: f64,
    pub claims: u64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct QuoteOut {
    pub size_usd: f64,
    /// "sell" (FLUID → USDC) or "buy" (USDC → FLUID).
    pub side: String,
    pub src_usd: Option<f64>,
    pub dest_usd: Option<f64>,
    /// 1 − dest_usd / src_usd, in %.
    pub impact_pct: Option<f64>,
    pub route: Vec<String>,
}

/// A pool holding FLUID on a DEX (GeckoTerminal), with its daily USD volume.
#[derive(Serialize, Deserialize, Clone)]
pub struct PoolOut {
    /// "Ethereum", "Base", "Arbitrum" or "Plasma".
    pub network: String,
    /// GeckoTerminal DEX id, e.g. "uniswap_v3", "uniswap-v4-base".
    pub dex: String,
    pub name: String,
    /// Pool address (Uniswap v4: the pool id).
    pub address: String,
    /// LP fee tier in % (from the pool name; Uniswap v2 forks 0.3 %).
    pub fee_pct: Option<f64>,
    pub tvl_usd: f64,
    /// FLUID held by the pool contract (None for Uniswap v4, whose tokens sit in the PoolManager).
    pub fluid: Option<f64>,
    pub volume_24h_usd: f64,
    /// `[day_ts, usd]`, GeckoTerminal daily OHLCV volume.
    pub volume_daily: Vec<(u64, f64)>,
    pub url: String,
}

/// token-governance.json: Governor and delegation events read with eth_getLogs (Blockscout times out or
/// returns 500 on these topic filters), rescanned from the last block only.
#[derive(Serialize, Deserialize, Default)]
struct GovCache {
    scanned_to_block: u64,
    /// ProposalCreated: (id, title, comma-separated tags, timestamp).
    created: Vec<(u64, String, String, u64)>,
    votes: Vec<VoteOut>,
    /// Current delegate of every address that ever delegated.
    delegate_of: BTreeMap<String, String>,
}

/// Title (first non-empty line) and tags of a proposal description.
fn proposal_meta(desc: &str) -> (String, String) {
    let title = desc
        .lines()
        .map(|x| x.trim().trim_start_matches('#').trim())
        .find(|x| !x.is_empty())
        .unwrap_or("")
        .chars()
        .take(160)
        .collect::<String>();
    let low = desc.to_lowercase();
    let mut tags = Vec::new();
    for (k, words) in [
        ("buyback", &["buyback", "buy back", "buy-back"][..]),
        ("treasury", &["treasury", "reserve contract", "withdraw"][..]),
        ("token", &["fluid token", "$fluid", "mint", "vesting", "emission"][..]),
        ("rewards", &["reward", "incentive", "merkle"][..]),
    ] {
        if words.iter().any(|w| low.contains(w)) {
            tags.push(k.to_string());
        }
    }
    (title, tags.join(","))
}

/// One VoteCast on the Governor.
#[derive(Serialize, Deserialize, Clone)]
pub struct VoteOut {
    pub proposal: u64,
    pub voter: String,
    /// 0 against, 1 for, 2 abstain.
    pub support: u8,
    pub votes: f64,
}

/// An address with voting power now.
#[derive(Serialize, Deserialize, Clone)]
pub struct DelegateOut {
    pub address: String,
    pub label: Option<String>,
    /// getCurrentVotes: own balance if self-delegated + balances delegated to it.
    pub votes: f64,
    pub balance: f64,
    pub self_delegated: bool,
    /// Other addresses whose current delegate it is (DelegateChanged).
    pub delegators: u64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct GovernanceOut {
    pub proposal_count: u64,
    pub quorum_votes: f64,
    pub proposal_threshold: f64,
    pub voting_period_blocks: u64,
    pub voting_delay_blocks: u64,
    pub timelock_delay_s: u64,
    pub proposals: Vec<ProposalOut>,
    pub votes: Vec<VoteOut>,
    /// Top addresses by voting power.
    pub delegates: Vec<DelegateOut>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ProposalOut {
    pub id: u64,
    pub title: String,
    pub proposer: String,
    pub created_ts: u64,
    pub start_block: u64,
    pub end_block: u64,
    pub for_votes: f64,
    pub against_votes: f64,
    pub abstain_votes: f64,
    /// Bravo states: Pending, Active, Canceled, Defeated, Succeeded, Queued, Expired, Executed.
    pub state: String,
    pub eta: u64,
    /// The description mentions buybacks, the token or the treasury.
    pub tags: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub struct TokenFile {
    pub generated_at: u64,
    pub chain_id: u64,
    pub block: u64,
    pub block_ts: u64,
    pub addresses: Addresses,
    pub price_usd: Option<f64>,
    /// Daily prices `[unix_ts, usd]` from DefiLlama.
    pub price_history: Vec<(u64, f64)>,
    pub supply: SupplyOut,
    pub buckets: Vec<BucketOut>,
    pub holders: Vec<HolderOut>,
    pub vesting: Vec<VestingOut>,
    pub flows: Vec<FlowOut>,
    pub distributors: Vec<DistributorOut>,
    pub claims_scanned_to_block: u64,
    pub claims_daily: Vec<ClaimDay>,
    pub quotes: Vec<QuoteOut>,
    pub pools: Vec<PoolOut>,
    pub governance: GovernanceOut,
    pub notes: Vec<String>,
}

// ---------- Helpers ----------

/// A contract view call with `retry` (the call builder is moved into the future it returns).
macro_rules! rcall {
    ($e:expr) => {
        retry(|| {
            let b = $e;
            async move { b.call().await }
        })
    };
}

pub(crate) fn units(v: U256) -> f64 {
    crate::liquidations::f(v) / 1e18
}

pub(crate) fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

pub(crate) fn iso_ts(v: &Value) -> u64 {
    // Blockscout timestamps: "2026-08-07T09:44:11.000000Z".
    let t = v.as_str().unwrap_or_default();
    let p = |a: usize, b: usize| t.get(a..b).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
    let (y, m, d, hh, mm, ss) = (p(0, 4), p(5, 7), p(8, 10), p(11, 13), p(14, 16), p(17, 19));
    if y == 0 {
        return 0;
    }
    // Days from civil date (Howard Hinnant's algorithm).
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    (days * 86_400 + hh * 3600 + mm * 60 + ss) as u64
}

pub(crate) fn num_value(v: &Value) -> f64 {
    match v {
        Value::String(x) => x.parse().unwrap_or(0.0),
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// GET on the Blockscout v2 API, following `next_page_params` up to `max_pages`.
async fn blockscout_all(http: &reqwest::Client, path: &str, max_pages: usize) -> Result<Vec<Value>> {
    let mut items = Vec::new();
    let mut next: Option<Value> = None;
    for _ in 0..max_pages {
        let mut url = format!("{BLOCKSCOUT}/{path}");
        if let Some(Value::Object(p)) = &next {
            let sep = if url.contains('?') { '&' } else { '?' };
            let q: Vec<String> = p
                .iter()
                .map(|(k, v)| format!("{k}={}", v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())))
                .collect();
            url = format!("{url}{sep}{}", q.join("&"));
        }
        let mut attempt = 0;
        let page: Value = loop {
            let r = http.get(&url).header("User-Agent", "Mozilla/5.0").send().await.and_then(|r| r.error_for_status());
            match r {
                Ok(r) => break r.json().await?,
                Err(e) if attempt < 5 => {
                    attempt += 1;
                    eprintln!("      Blockscout retry {attempt}: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(1000 << attempt)).await;
                }
                Err(e) => bail!("Blockscout {url}: {e}"),
            }
        };
        if let Some(arr) = page["items"].as_array() {
            items.extend(arr.iter().cloned());
        }
        match &page["next_page_params"] {
            Value::Null => return Ok(items),
            p => next = Some(p.clone()),
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    Ok(items)
}

async fn balance(provider: &DynProvider, at: BlockId, who: Address) -> Result<f64> {
    let t = IFluidToken::new(TOKEN, provider);
    Ok(units(rcall!(t.balanceOf(who).block(at)).await.with_context(|| format!("balanceOf {who}"))?))
}

/// Labels the dashboard shows for known addresses.
fn known_label(a: Address) -> Option<(&'static str, &'static str)> {
    Some(match a {
        TREASURY => ("DAO treasury", "treasury"),
        FOUNDATION => ("Foundation wallet (Avocado)", "foundation"),
        BUYBACK => ("Buyback contract", "buyback"),
        RESERVE => ("Fluid Reserve", "protocol"),
        LIQUIDITY => ("Fluid Liquidity Layer", "protocol"),
        UNIV3_POOL => ("Uniswap v3 FLUID/WETH 1 %", "pool"),
        CCIP_POOL => ("Chainlink CCIP bridge pool", "bridge"),
        POLYGON_BRIDGE => ("Polygon PoS bridge", "bridge"),
        TIMELOCK => ("Governance Timelock", "treasury"),
        DEAD => ("Burn address", "burn"),
        _ => return None,
    })
}

/// Label and kind of an address from Blockscout's address object (name, is_contract).
fn label_of(addr: &Value, vesting: &HashSet<String>, distributors: &HashSet<String>) -> (String, String) {
    let hash = s(&addr["hash"]).to_lowercase();
    if let Some((l, k)) = hash.parse::<Address>().ok().and_then(known_label) {
        return (l.into(), k.into());
    }
    if vesting.contains(&hash) {
        return ("Vesting contract".into(), "vesting".into());
    }
    let name = addr["name"].as_str().unwrap_or("").to_string();
    if distributors.contains(&hash) || name.contains("MerkleDistributor") || name.contains("StakingRewards") {
        return (if name.is_empty() { "Rewards distributor".into() } else { name }, "rewards".into());
    }
    let contract = addr["is_contract"].as_bool().unwrap_or(false);
    match name.as_str() {
        "" if contract => ("Contract".into(), "contract".into()),
        "" => ("EOA".into(), "eoa".into()),
        n if n.contains("Pool") || n.contains("Pair") => (n.into(), "pool".into()),
        n if n.contains("Avocado") => ("Avocado wallet".into(), "avocado".into()),
        "SafeProxy" | "GnosisSafeProxy" => ("Safe multisig".into(), "contract".into()),
        n => (n.into(), if contract { "contract".into() } else { "eoa".into() }),
    }
}

// ---------- Collection ----------

/// GET on GeckoTerminal (30 calls/min without key): throttled, retried on 429.
pub(crate) async fn gecko(http: &reqwest::Client, path: &str) -> Result<Value> {
    let url = format!("{GECKO}/{path}");
    for attempt in 0..6u32 {
        tokio::time::sleep(std::time::Duration::from_millis(2_100)).await;
        match http.get(&url).header("Accept", "application/json").send().await {
            Ok(r) if r.status().is_success() => return Ok(r.json().await?),
            Ok(r) if r.status().as_u16() == 404 => bail!("GeckoTerminal {path}: 404"),
            Ok(r) => eprintln!("      GeckoTerminal {} retry {attempt}: {}", path, r.status()),
            Err(e) => eprintln!("      GeckoTerminal {} retry {attempt}: {e}", path),
        }
        tokio::time::sleep(std::time::Duration::from_secs(10 << attempt.min(3))).await;
    }
    bail!("GeckoTerminal {path}: too many retries")
}

/// ERC-20 balanceOf through a public JSON-RPC endpoint (other chains).
async fn rpc_balance(http: &reqwest::Client, rpc: &str, token: &str, who: &str) -> Option<f64> {
    let data = format!("0x70a08231000000000000000000000000{}", who.trim_start_matches("0x"));
    let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "eth_call", "params": [{"to": token, "data": data}, "latest"]});
    let r: Value = http.post(rpc).json(&body).send().await.ok()?.json().await.ok()?;
    let hex = r["result"].as_str()?.trim_start_matches("0x");
    let v = U256::from_str_radix(if hex.is_empty() { "0" } else { hex }, 16).ok()?;
    Some(units(v))
}

/// Pools holding FLUID on every chain where it trades (GeckoTerminal), with daily volume and FLUID balance.
pub(crate) async fn gecko_pools(http: &reqwest::Client, provider: &DynProvider, at: BlockId, only: Option<&str>) -> Result<Vec<PoolOut>> {
    let mut out = Vec::new();
    for (net, net_name, token, rpc) in POOL_NETWORKS {
        // `only`: one GeckoTerminal network, read with `provider` (the bridged token on that chain).
        if only.is_some_and(|o| o != net) {
            continue;
        }
        let list = match gecko(http, &format!("networks/{net}/tokens/{token}/pools?page=1")).await {
            Ok(v) => v,
            Err(e) => {
                eprintln!("      {net_name}: {e}");
                continue;
            }
        };
        for p in list["data"].as_array().into_iter().flatten() {
            let a = &p["attributes"];
            let tvl = num_value(&a["reserve_in_usd"]);
            let dex = s(&p["relationships"]["dex"]["data"]["id"]);
            // Fluid DEX: GeckoTerminal counts imaginary reserves; the real ones are in dex.json.
            if tvl < POOL_MIN_TVL_USD || dex.starts_with("fluid") {
                continue;
            }
            let name = s(&a["name"]);
            let address = s(&a["address"]).to_lowercase();
            let fee_pct = name
                .rsplit(' ')
                .next()
                .and_then(|x| x.strip_suffix('%'))
                .and_then(|x| x.parse::<f64>().ok())
                .or_else(|| (dex.contains("v2") || dex.contains("sushiswap")).then_some(0.3));
            let fluid = if address.len() != 42 {
                None
            } else if let Some(rpc) = rpc {
                rpc_balance(http, rpc, token, &address).await
            } else {
                balance(provider, at, address.parse()?).await.ok()
            };
            let ohlcv = gecko(http, &format!("networks/{net}/pools/{address}/ohlcv/day?limit=1000&currency=usd")).await;
            let mut volume_daily: Vec<(u64, f64)> = ohlcv
                .ok()
                .and_then(|v| v["data"]["attributes"]["ohlcv_list"].as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(|r| Some((r.get(0)?.as_u64()?, num_value(r.get(5)?))))
                .collect();
            volume_daily.sort_by_key(|x| x.0);
            eprintln!("      {net_name} {name}: TVL ${tvl:.0}, {} days of volume", volume_daily.len());
            out.push(PoolOut {
                network: net_name.into(),
                dex,
                name,
                url: format!("https://www.geckoterminal.com/{net}/pools/{address}"),
                address,
                fee_pct,
                tvl_usd: tvl,
                fluid,
                volume_24h_usd: num_value(&a["volume_usd"]["h24"]),
                volume_daily,
            });
        }
    }
    out.sort_by(|a, b| b.tvl_usd.total_cmp(&a.tvl_usd));
    Ok(out)
}

pub async fn run(
    http: &reqwest::Client,
    provider: &DynProvider,
    chain_id: u64,
    logs_rpc: Option<String>,
    out_dir: &Path,
) -> Result<()> {
    if chain_id != 1 {
        bail!("token: FLUID governance and treasury live on Ethereum (chain 1)");
    }
    let cfg = chain_config(chain_id)?;
    let logs_provider = onchain::connect(logs_rpc.as_deref().or(cfg.default_logs_rpc).context("no log RPC")?)?;
    let dir = out_dir.join(chain_id.to_string());
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("token.json");
    let previous: Option<TokenFile> = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok());
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();

    // Snapshot block a few blocks behind the head so the log RPC already has it.
    let block = provider.get_block_number().await.context("eth_blockNumber")?.saturating_sub(3);
    let at = BlockId::number(block);
    let block_ts = block_timestamp(provider, block).await?;
    let token = IFluidToken::new(TOKEN, provider);

    // 1. Token parameters.
    eprintln!("[1/8] token parameters at block {block}…");
    let total_supply = units(rcall!(token.totalSupply().block(at)).await?);
    let mint_cap = rcall!(token.mintCap().block(at)).await? as f64;
    let min_time = rcall!(token.minimumTimeBetweenMints().block(at)).await? as u64;
    let allowed_after: u64 = rcall!(token.mintingAllowedAfter().block(at)).await?.to();
    let paused = rcall!(token.transferPaused().block(at)).await?;
    let implementation = rcall!(token.implementation().block(at)).await?;
    let mut token_info = Value::Null;
    for attempt in 0..6u64 {
        let r = http.get(format!("{BLOCKSCOUT}/tokens/{TOKEN}")).header("User-Agent", "Mozilla/5.0").send().await;
        match r.and_then(|r| r.error_for_status()) {
            Ok(r) => {
                token_info = r.json().await?;
                break;
            }
            Err(e) if attempt < 5 => {
                eprintln!("      Blockscout token info retry {}: {e}", attempt + 1);
                tokio::time::sleep(std::time::Duration::from_secs(2 << attempt)).await;
            }
            Err(e) => return Err(e).context("Blockscout token info"),
        }
    }
    let holders_count = token_info["holders_count"].as_str().and_then(|x| x.parse().ok());

    // 2. Vesting contracts from the factory events.
    eprintln!("[2/8] vesting contracts…");
    let logs = blockscout_all(http, &format!("addresses/{VESTING_FACTORY}/logs"), 20).await?;
    let mut vesting_addrs: Vec<Address> = Vec::new();
    for l in &logs {
        if l["decoded"]["method_call"].as_str().is_some_and(|m| m.starts_with("LogVestingStarted")) {
            if let Some(p) = l["decoded"]["parameters"].as_array() {
                if let Some(v) = p.iter().find(|x| x["name"] == "vesting").and_then(|x| s(&x["value"]).parse().ok()) {
                    vesting_addrs.push(v);
                }
            }
        }
    }
    let vesting: Vec<VestingOut> = stream::iter(vesting_addrs.clone())
        .map(|v| async move {
            let c = IVesting::new(v, provider);
            let terminated = rcall!(c.terminateTime().block(at)).await? as u64;
            Ok::<_, anyhow::Error>(VestingOut {
                address: lc(v),
                recipient: lc(rcall!(c.recipient().block(at)).await?),
                amount: units(rcall!(c.vestingAmount().block(at)).await?),
                begin: rcall!(c.vestingBegin().block(at)).await? as u64,
                cliff: rcall!(c.vestingCliff().block(at)).await? as u64,
                end: rcall!(c.vestingEnd().block(at)).await? as u64,
                terminated_at: (terminated > 0).then_some(terminated),
                balance: balance(provider, at, v).await?,
            })
        })
        .buffer_unordered(6)
        .try_collect()
        .await?;
    let vesting_set: HashSet<String> = vesting.iter().map(|v| v.address.clone()).collect();

    // 3. FLUID flows of the treasury, the foundation wallet and the buyback contract.
    eprintln!("[3/8] treasury, foundation and buyback flows…");
    let mut raw_flows: Vec<(String, Value)> = Vec::new();
    for (wallet, a) in [("treasury", TREASURY), ("foundation", FOUNDATION), ("buyback", BUYBACK)] {
        for t in blockscout_all(http, &format!("addresses/{a}/token-transfers?token={TOKEN}"), 100).await? {
            raw_flows.push((wallet.to_string(), t));
        }
    }
    // Reward distributors: contracts funded by the foundation or treasury whose verified name says so.
    let mut distributor_names: BTreeMap<String, String> = BTreeMap::new();
    for (_, t) in &raw_flows {
        let name = t["to"]["name"].as_str().unwrap_or("");
        if name.contains("MerkleDistributor") || name.contains("StakingRewards") {
            distributor_names.insert(s(&t["to"]["hash"]).to_lowercase(), name.to_string());
        }
    }
    let distributor_set: HashSet<String> = distributor_names.keys().cloned().collect();
    let mut flows: Vec<FlowOut> = Vec::new();
    let mut seen: HashSet<(String, u64, String)> = HashSet::new();
    for (wallet, t) in &raw_flows {
        let me = match wallet.as_str() {
            "treasury" => TREASURY,
            "foundation" => FOUNDATION,
            _ => BUYBACK,
        };
        let from: Address = s(&t["from"]["hash"]).parse().unwrap_or_default();
        let dir = if from == me { "out" } else { "in" };
        let other = if dir == "out" { &t["to"] } else { &t["from"] };
        let tx = s(&t["transaction_hash"]);
        let log_index = t["log_index"].as_u64().unwrap_or(0);
        if !seen.insert((tx.clone(), log_index, wallet.clone())) {
            continue;
        }
        let (mut label, mut kind) = label_of(other, &vesting_set, &distributor_set);
        if kind == "avocado" {
            label = "Other Avocado wallet".into();
            kind = "team".into();
        }
        flows.push(FlowOut {
            ts: iso_ts(&t["timestamp"]),
            block: t["block_number"].as_u64().unwrap_or(0),
            tx,
            wallet: wallet.clone(),
            dir: dir.into(),
            amount: num_value(&t["total"]["value"]) / 1e18,
            counterparty: s(&other["hash"]).to_lowercase(),
            counterparty_label: label,
            counterparty_kind: kind,
        });
    }
    flows.sort_by_key(|f| (f.ts, f.block));

    // 4. Reward claims: FLUID transfers out of the distributors (log scan, incremental).
    eprintln!("[4/8] reward claims from {} distributor(s)…", distributor_names.len());
    let dist_addrs: Vec<Address> = distributor_names.keys().filter_map(|a| a.parse().ok()).collect();
    let first_funding = flows
        .iter()
        .filter(|f| f.counterparty_kind == "rewards" && f.dir == "out")
        .map(|f| f.block)
        .min()
        .unwrap_or(block);
    let prev_dists: HashSet<String> =
        previous.as_ref().map(|p| p.distributors.iter().map(|d| d.address.clone()).collect()).unwrap_or_default();
    // A new distributor forces a full rescan; otherwise only the new blocks are scanned.
    let resume = previous.as_ref().filter(|_| distributor_set.is_subset(&prev_dists) && !prev_dists.is_empty());
    let mut claims: BTreeMap<u64, (f64, u64)> = resume
        .map(|p| p.claims_daily.iter().map(|c| (c.day, (c.amount, c.claims))).collect())
        .unwrap_or_default();
    let mut claimed_by: HashMap<String, f64> =
        resume.map(|p| p.distributors.iter().map(|d| (d.address.clone(), d.claimed)).collect()).unwrap_or_default();
    let from_block = resume.map(|p| p.claims_scanned_to_block + 1).unwrap_or(first_funding);
    if !dist_addrs.is_empty() && from_block <= block {
        let topics: Vec<B256> = dist_addrs.iter().map(|a| a.into_word()).collect();
        let filter = Filter::new().address(TOKEN).event_signature(Transfer::SIGNATURE_HASH).topic1(topics);
        let logs = scan_filter(&logs_provider, &filter, from_block, block, cfg.logs_chunk).await?;
        // Block timestamps: one call per distinct block would be slow; claims are aggregated per day, so the
        // timestamp is interpolated between sampled blocks (12 s per block since the merge).
        let ref_ts = block_ts as i64;
        for l in logs {
            let Ok(ev) = Transfer::decode_log_data(&l.inner.data) else { continue };
            let to = lc(ev.to);
            if to == lc(FOUNDATION) || to == lc(TREASURY) || distributor_set.contains(&to) {
                continue; // returns of unused budget, counted from the flows
            }
            let amount = units(ev.value);
            let ts = l.block_timestamp.map(|t| t as i64).unwrap_or_else(|| {
                ref_ts - (block as i64 - l.block_number.unwrap_or(block) as i64) * 12
            }) as u64;
            let e = claims.entry(ts / DAY * DAY).or_default();
            e.0 += amount;
            e.1 += 1;
            *claimed_by.entry(lc(ev.from)).or_default() += amount;
        }
    }
    let mut distributors = Vec::new();
    for (a, name) in &distributor_names {
        let addr: Address = a.parse()?;
        let funded: f64 = flows.iter().filter(|f| &f.counterparty == a && f.dir == "out").map(|f| f.amount).sum();
        let returned: f64 = flows.iter().filter(|f| &f.counterparty == a && f.dir == "in").map(|f| f.amount).sum();
        distributors.push(DistributorOut {
            address: a.clone(),
            name: name.clone(),
            funded,
            returned,
            claimed: claimed_by.get(a).copied().unwrap_or(0.0),
            balance: balance(provider, at, addr).await?,
        });
    }

    // 5. Supply buckets and top holders.
    eprintln!("[5/8] supply buckets and top holders…");
    let b = |key: &str, label: &str, amount: f64, locked: bool, addrs: Vec<String>| BucketOut {
        key: key.into(),
        label: label.into(),
        amount,
        locked,
        addresses: addrs,
    };
    let treasury = balance(provider, at, TREASURY).await?;
    let foundation = balance(provider, at, FOUNDATION).await?;
    let buyback = balance(provider, at, BUYBACK).await?;
    let burned = balance(provider, at, DEAD).await? + balance(provider, at, Address::ZERO).await?;
    let liquidity = balance(provider, at, LIQUIDITY).await?;
    let univ3 = balance(provider, at, UNIV3_POOL).await?;
    let ccip = balance(provider, at, CCIP_POOL).await?;
    let polygon = balance(provider, at, POLYGON_BRIDGE).await?;
    let vesting_left: f64 = vesting.iter().map(|v| v.balance).sum();
    let rewards_left: f64 = distributors.iter().map(|d| d.balance).sum();
    let mut buckets = vec![
        b("treasury", "DAO treasury", treasury, true, vec![lc(TREASURY)]),
        b("foundation", "Foundation wallet", foundation, true, vec![lc(FOUNDATION)]),
        b("buyback", "Buyback contract", buyback, true, vec![lc(BUYBACK)]),
        b("vesting", "Vesting contracts (claimable)", vesting_left, true, vesting.iter().map(|v| v.address.clone()).collect()),
        b("rewards", "Reward distributors (unclaimed)", rewards_left, true, distributor_names.keys().cloned().collect()),
        b("burned", "Burned", burned, true, vec![lc(DEAD)]),
        b("liquidity", "Fluid Liquidity Layer (lending + DEX)", liquidity, false, vec![lc(LIQUIDITY)]),
        b("univ3", "Uniswap v3 FLUID/WETH", univ3, false, vec![lc(UNIV3_POOL)]),
        b("bridges", "Bridged to other chains (CCIP, Polygon)", ccip + polygon, false, vec![lc(CCIP_POOL), lc(POLYGON_BRIDGE)]),
    ];
    let listed: f64 = buckets.iter().map(|x| x.amount).sum();
    buckets.push(b("others", "Other holders", total_supply - listed, false, vec![]));
    let locked: f64 = buckets.iter().filter(|x| x.locked).map(|x| x.amount).sum();
    let circulating = total_supply - locked;

    let top = blockscout_all(http, &format!("tokens/{TOKEN}/holders"), 2).await?;
    let mut holders: Vec<HolderOut> = Vec::new();
    for h in top.iter().take(100) {
        let (mut label, mut kind) = label_of(&h["address"], &vesting_set, &distributor_set);
        if kind == "avocado" {
            kind = "contract".into();
            label = "Avocado wallet".into();
        }
        holders.push(HolderOut {
            address: s(&h["address"]["hash"]).to_lowercase(),
            amount: num_value(&h["value"]) / 1e18,
            label,
            kind,
            votes: None,
        });
    }
    let votes: Vec<Option<f64>> = stream::iter(holders.iter().map(|h| h.address.clone()))
        .map(|a| {
            let token = &token;
            async move {
            let a: Address = a.parse().ok()?;
            rcall!(token.getCurrentVotes(a).block(at)).await.ok().map(|v| v.to::<u128>() as f64 / 1e18)
        }})
        .buffered(8)
        .collect()
        .await;
    for (h, v) in holders.iter_mut().zip(votes) {
        h.votes = v;
    }

    // 6. Prices: DefiLlama daily history.
    eprintln!("[6/8] price history…");
    let coin = format!("ethereum:{}", lc(TOKEN));
    let mut price_history: Vec<(u64, f64)> = Vec::new();
    let mut start = PRICE_START;
    while start < now {
        let url = format!("https://coins.llama.fi/chart/{coin}?start={start}&span=200&period=1d");
        let r: Value = http.get(&url).send().await?.error_for_status()?.json().await?;
        if let Some(arr) = r["coins"][&coin]["prices"].as_array() {
            for p in arr {
                if let (Some(t), Some(v)) = (p["timestamp"].as_u64(), p["price"].as_f64()) {
                    price_history.push((t, v));
                }
            }
        }
        start += 200 * DAY;
    }
    price_history.sort_by_key(|p| p.0);
    price_history.dedup_by_key(|p| p.0 / DAY);
    let price_usd = crate::liquidations::llama_current(http, &[coin.clone()]).await.ok().and_then(|m| m.get(&coin).copied());

    // 7. Depth: ParaSwap quotes and pool reserves.
    eprintln!("[7/8] market depth (ParaSwap)…");
    let mut quotes = Vec::new();
    if let Some(p) = price_usd {
        for size in QUOTE_SIZES_USD {
            for side in ["sell", "buy"] {
                let (src, dst, sd, dd, amount) = if side == "sell" {
                    (TOKEN, USDC, 18, 6, U256::from((size / p * 1e6) as u128) * U256::from(10u64.pow(12)))
                } else {
                    (USDC, TOKEN, 6, 18, U256::from((size * 1e6) as u128))
                };
                let url = format!(
                    "https://api.paraswap.io/prices?srcToken={src}&destToken={dst}&amount={amount}&srcDecimals={sd}&destDecimals={dd}&side=SELL&network=1&maxImpact=100"
                );
                let r: Option<Value> = match http.get(&url).send().await.and_then(|r| r.error_for_status()) {
                    Ok(r) => r.json().await.ok(),
                    Err(e) => {
                        eprintln!("      ParaSwap {side} {size}: {e}");
                        None
                    }
                };
                let pr = r.as_ref().map(|r| &r["priceRoute"]);
                let src_usd = pr.map(|p| num_value(&p["srcUSD"])).filter(|x| *x > 0.0);
                let dest_usd = pr.map(|p| num_value(&p["destUSD"])).filter(|x| *x > 0.0);
                let mut route: Vec<String> = Vec::new();
                if let Some(best) = pr.and_then(|p| p["bestRoute"].as_array()) {
                    for r in best {
                        for sw in r["swaps"].as_array().into_iter().flatten() {
                            for ex in sw["swapExchanges"].as_array().into_iter().flatten() {
                                let n = s(&ex["exchange"]);
                                if !route.contains(&n) {
                                    route.push(n);
                                }
                            }
                        }
                    }
                }
                quotes.push(QuoteOut {
                    size_usd: size,
                    side: side.into(),
                    src_usd,
                    dest_usd,
                    impact_pct: src_usd.zip(dest_usd).map(|(a, b)| (1.0 - b / a) * 100.0),
                    route,
                });
                tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            }
        }
    }
    let pools = gecko_pools(http, provider, at, None).await.unwrap_or_else(|e| {
        eprintln!("      GeckoTerminal pools: {e}");
        Vec::new()
    });

    // 8. Governance.
    eprintln!("[8/8] governance…");
    let gov = IGovernorBravo::new(GOVERNOR, provider);
    let proposal_count: u64 = rcall!(gov.proposalCount().block(at)).await?.to();
    // Governor and delegation events: eth_getLogs on the log RPC, cached and incremental.
    let gov_path = path.with_file_name("token-governance.json");
    let mut gc: GovCache = std::fs::read(&gov_path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let from = if gc.scanned_to_block == 0 { TOKEN_DEPLOY_BLOCK } else { gc.scanned_to_block + 1 };
    if from <= block {
        let f = Filter::new().address(GOVERNOR).event_signature(vec![ProposalCreated::SIGNATURE_HASH, VoteCast::SIGNATURE_HASH]);
        let mut logs = scan_filter(&logs_provider, &f, from, block, cfg.logs_chunk).await?;
        let f = Filter::new().address(TOKEN).event_signature(DelegateChanged::SIGNATURE_HASH);
        logs.extend(scan_filter(&logs_provider, &f, from, block, cfg.logs_chunk).await?);
        logs.sort_by_key(|l| (l.block_number.unwrap_or(0), l.log_index.unwrap_or(0)));
        for l in logs {
            if let Ok(ev) = ProposalCreated::decode_log_data(&l.inner.data) {
                let (title, tags) = proposal_meta(&ev.description);
                let bn = l.block_number.unwrap_or(block);
                let ts = match l.block_timestamp {
                    Some(t) => t,
                    None => block_timestamp(provider, bn).await.unwrap_or(0),
                };
                gc.created.push((ev.id.to(), title, tags, ts));
            } else if let Ok(ev) = VoteCast::decode_log_data(&l.inner.data) {
                gc.votes.push(VoteOut { proposal: ev.proposalId.to(), voter: lc(ev.voter), support: ev.support, votes: units(ev.votes) });
            } else if let Ok(ev) = DelegateChanged::decode_log_data(&l.inner.data) {
                gc.delegate_of.insert(lc(ev.delegator), lc(ev.toDelegate));
            }
        }
        gc.scanned_to_block = block;
        std::fs::write(&gov_path, serde_json::to_string(&gc)?)?;
    }
    let meta: HashMap<u64, (String, String, u64)> =
        gc.created.iter().map(|(id, t, g, ts)| (*id, (t.clone(), g.clone(), *ts))).collect();
    const STATES: [&str; 8] = ["Pending", "Active", "Canceled", "Defeated", "Succeeded", "Queued", "Expired", "Executed"];
    let first_id = meta.keys().min().copied().unwrap_or(1).max(1);
    let proposals: Vec<ProposalOut> = stream::iter(first_id..=proposal_count)
        .map(|id| {
            let gov = &gov;
            let meta = &meta;
            async move {
                let p = rcall!(gov.proposals(U256::from(id)).block(at)).await?;
                let st = rcall!(gov.state(U256::from(id)).block(at)).await.map(|x| x as usize).unwrap_or(99);
                let (title, tags, created_ts) = meta.get(&id).cloned().unwrap_or_default();
                Ok::<_, anyhow::Error>(ProposalOut {
                    id,
                    title,
                    proposer: lc(p.proposer),
                    created_ts,
                    start_block: p.startBlock.to(),
                    end_block: p.endBlock.to(),
                    for_votes: units(p.forVotes),
                    against_votes: units(p.againstVotes),
                    abstain_votes: units(p.abstainVotes),
                    state: STATES.get(st).unwrap_or(&"?").to_string(),
                    eta: p.eta.to(),
                    tags: tags.split(',').filter(|x| !x.is_empty()).map(str::to_string).collect(),
                })
            }
        })
        .buffered(6)
        .try_collect()
        .await?;
    eprintln!("      votes and delegates…");
    let votes = gc.votes.clone();
    let delegate_of = &gc.delegate_of;
    let mut delegators: HashMap<String, u64> = HashMap::new();
    for (from, to) in delegate_of {
        if from != to {
            *delegators.entry(to.clone()).or_default() += 1;
        }
    }
    let mut cands: HashSet<String> = votes.iter().map(|v| v.voter.clone()).collect();
    cands.extend(delegate_of.values().cloned());
    cands.extend(holders.iter().map(|h| h.address.clone()));
    let labels: HashMap<String, String> =
        holders.iter().filter(|h| h.kind != "eoa").map(|h| (h.address.clone(), h.label.clone())).collect();
    let mut delegates: Vec<DelegateOut> = stream::iter(cands.into_iter().filter_map(|a| a.parse::<Address>().ok()))
        .map(|a| {
            let token = &token;
            async move {
                let v = rcall!(token.getCurrentVotes(a).block(at)).await.ok()?.to::<u128>() as f64 / 1e18;
                if v <= 0.0 {
                    return None;
                }
                let bal = units(rcall!(token.balanceOf(a).block(at)).await.ok()?);
                let d = rcall!(token.delegates(a).block(at)).await.ok()?;
                Some((a, v, bal, d == a))
            }
        })
        .buffered(8)
        .filter_map(|x| async move { x })
        .map(|(a, v, bal, me)| DelegateOut {
            address: lc(a),
            label: labels.get(&lc(a)).cloned(),
            votes: v,
            balance: bal,
            self_delegated: me,
            delegators: delegators.get(&lc(a)).copied().unwrap_or(0),
        })
        .collect()
        .await;
    delegates.sort_by(|a, b| b.votes.total_cmp(&a.votes));
    delegates.truncate(100);
    eprintln!("      {} votes, {} delegations, {} addresses with voting power kept", votes.len(), delegate_of.len(), delegates.len());

    let timelock = ITimelock::new(TIMELOCK, provider);
    let timelock_delay: u64 = rcall!(timelock.delay().block(at)).await?.to();
    let governance = GovernanceOut {
        proposal_count,
        quorum_votes: units(rcall!(gov.quorumVotes().block(at)).await?),
        proposal_threshold: units(rcall!(gov.proposalThreshold().block(at)).await?),
        voting_period_blocks: rcall!(gov.votingPeriod().block(at)).await?.to(),
        voting_delay_blocks: rcall!(gov.votingDelay().block(at)).await?.to(),
        timelock_delay_s: timelock_delay,
        proposals,
        votes,
        delegates,
    };

    let file = TokenFile {
        generated_at: now,
        chain_id,
        block,
        block_ts,
        addresses: Addresses {
            token: lc(TOKEN),
            implementation: lc(implementation),
            governor: lc(GOVERNOR),
            timelock: lc(TIMELOCK),
            vesting_factory: lc(VESTING_FACTORY),
            reserve: lc(RESERVE),
            treasury: lc(TREASURY),
            buyback: lc(BUYBACK),
            foundation: lc(FOUNDATION),
            uniswap_v3_pool: lc(UNIV3_POOL),
        },
        price_usd,
        price_history,
        supply: SupplyOut {
            total_supply,
            burned,
            circulating,
            mint_cap_pct: mint_cap,
            min_time_between_mints: min_time,
            minting_allowed_after: allowed_after,
            transfer_paused: paused,
            holders_count,
        },
        buckets,
        holders,
        vesting,
        flows,
        distributors,
        claims_scanned_to_block: block,
        claims_daily: claims.into_iter().map(|(day, (amount, claims))| ClaimDay { day, amount, claims }).collect(),
        quotes,
        pools,
        governance,
        notes: vec![
            "Circulating supply = total supply − burned − DAO treasury − foundation wallet − buyback contract − FLUID left in vesting contracts and reward distributors. FLUID the foundation put in pools or in Fluid counts as circulating.".into(),
            "All vesting contracts ended in June 2025: their balances are claimable now, not future unlocks.".into(),
            "Emissions are FLUID claimed from the reward distributors funded by the foundation (Merkle distributors, staking rewards). Budget returned to the foundation is not counted.".into(),
            "Buybacks come from financials.json (LogBuyback on the buyback contract); bought FLUID goes to the treasury.".into(),
            "Depth comes from ParaSwap quotes against USDC (all venues ParaSwap routes through), at collection time.".into(),
        ],
    };
    std::fs::write(&path, serde_json::to_string_pretty(&file)?)?;
    eprintln!(
        "FLUID: circulating {:.1} M of {:.0} M, treasury {:.1} M, {} vesting, {} distributors, {} proposals → {}",
        circulating / 1e6,
        total_supply / 1e6,
        treasury / 1e6,
        file.vesting.len(),
        file.distributors.len(),
        file.governance.proposals.len(),
        path.display()
    );
    Ok(())
}
