//! FLUID on a chain where it is bridged (Arbitrum), written to `<out>/<chainId>/token.json` with
//! `"kind": "bridged"` (read by `dashboard/token-bridged.html`).
//!
//! FLUID lives on Ethereum (supply rules, governance, treasury, buybacks). Other chains hold a CCIP-bridged
//! copy at `0x61e0…49cd`: the Chainlink token pool mints it when FLUID is locked on Ethereum and burns it on
//! the way back. This view covers what is specific to the chain:
//! - **Bridged supply**: `totalSupply()` now, and its history from `Transfer` mints (from 0x0) and burns (to 0x0)
//!   since the token deployment (`eth_getLogs` on the log RPC, cached and incremental).
//! - **Holders**: Blockscout (`arbitrum.blockscout.com`), top 100 with labels.
//! - **Pools**: GeckoTerminal pools holding FLUID on this chain (same filters as the Ethereum page).
//! - **Depth**: ParaSwap quotes FLUID ↔ USDC on this chain.
//! - **Price**: DefiLlama, Ethereum token (one market price).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use alloy::eips::BlockId;
use alloy::primitives::{Address, U256, address};
use alloy::providers::{DynProvider, Provider};
use alloy::rpc::types::Filter;
use alloy::sol_types::SolEvent;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::liquidations::{block_timestamp, chain_config, lc, retry, scan_filter};
use crate::onchain;
use crate::token::{PoolOut, QuoteOut, gecko_pools, num_value, s, units};

alloy::sol! {
    event Transfer(address indexed from, address indexed to, uint256 value);
    #[sol(rpc)]
    interface IErc20Supply {
        function totalSupply() external view returns (uint256);
        function balanceOf(address owner) external view returns (uint256);
    }
}

/// FLUID bridged with CCIP: same address on Arbitrum, Base and Plasma.
const TOKEN: Address = address!("0x61E030A56D33e8260FdD81f03B162A79Fe3449Cd");
const TOKEN_ETH: &str = "0x6f40d4a6237c257fff2db00fa0510deeecd303eb";
const LIQUIDITY: Address = address!("0x52Aa899454998Be5b000Ad077a46Bbe360F4e497");
const RESERVE: Address = address!("0x264786EF916af64a1DB19F513F24a3681734ce92");
const DEAD: Address = address!("0x000000000000000000000000000000000000dEaD");
const QUOTE_SIZES_USD: [f64; 9] = [1_000.0, 5_000.0, 10_000.0, 25_000.0, 50_000.0, 100_000.0, 250_000.0, 500_000.0, 1_000_000.0];
const PRICE_START: u64 = 1_704_067_200;
const DAY: u64 = 86_400;

struct ChainBits {
    /// Block of the token's creation (binary search on eth_getCode, 2026-12-19).
    deploy_block: u64,
    gecko_net: &'static str,
    blockscout: &'static str,
    explorer_name: &'static str,
}

fn chain_bits(chain_id: u64) -> Result<ChainBits> {
    Ok(match chain_id {
        42161 => ChainBits {
            deploy_block: 327_938_000,
            gecko_net: "arbitrum",
            blockscout: "https://arbitrum.blockscout.com/api/v2",
            explorer_name: "Arbitrum",
        },
        _ => bail!("token: chain {chain_id} has no bridged-FLUID configuration"),
    })
}

// ---------- Output format ----------

/// token-balances.json: net FLUID per address from every Transfer, valid up to `scanned_to_block`.
#[derive(Serialize, Deserialize, Default)]
struct BalanceCache {
    scanned_to_block: u64,
    balances: BTreeMap<String, f64>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct BridgeTx {
    pub ts: u64,
    pub block: u64,
    pub tx: String,
    /// "in" (minted: bridged from another chain) or "out" (burned: bridged away).
    pub dir: String,
    pub amount: f64,
    /// Recipient of a mint or sender of a burn.
    pub account: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct BridgedHolder {
    pub address: String,
    pub amount: f64,
    pub label: String,
    /// "protocol", "pool", "bridge", "rewards", "contract", "eoa" or "burn".
    pub kind: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct BridgedSupply {
    /// totalSupply() on this chain.
    pub bridged: f64,
    /// totalSupply() of FLUID on Ethereum (the whole supply, bridged copies included).
    pub global_total: Option<f64>,
    pub holders_count: Option<u64>,
    /// FLUID supplied to the Fluid Liquidity Layer on this chain (balance of the Liquidity contract).
    pub in_liquidity: f64,
}

#[derive(Serialize, Deserialize)]
pub struct BridgedTokenFile {
    pub generated_at: u64,
    pub chain_id: u64,
    pub kind: String,
    pub block: u64,
    pub block_ts: u64,
    pub token: String,
    pub token_ethereum: String,
    pub deploy_block: u64,
    pub price_usd: Option<f64>,
    /// Daily prices `[unix_ts, usd]` from DefiLlama.
    pub price_history: Vec<(u64, f64)>,
    pub supply: BridgedSupply,
    /// `[day_ts, minted, burned]` per UTC day with bridge activity.
    pub bridge_daily: Vec<(u64, f64, f64)>,
    /// Every mint and burn, newest first.
    pub bridge_txs: Vec<BridgeTx>,
    pub scanned_to_block: u64,
    pub holders: Vec<BridgedHolder>,
    pub quotes: Vec<QuoteOut>,
    pub pools: Vec<PoolOut>,
    pub notes: Vec<String>,
}

/// GET on a Blockscout v2 API with retries (one page).
async fn blockscout(http: &reqwest::Client, base: &str, path: &str, attempts: u32) -> Result<Value> {
    let url = format!("{base}/{path}");
    for attempt in 0..attempts {
        // A bare "Mozilla/5.0" gets 403 from Cloudflare on arbitrum.blockscout.com: send a full browser UA.
        let req = http
            .get(&url)
            .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36")
            .header("Accept", "application/json");
        match req.send().await.and_then(|r| r.error_for_status()) {
            Ok(r) => return Ok(r.json().await?),
            Err(e) => {
                eprintln!("      Blockscout retry {attempt}: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(1000 << attempt)).await;
            }
        }
    }
    bail!("Blockscout {url}: too many retries")
}

/// totalSupply() through a public JSON-RPC endpoint.
async fn rpc_total_supply(http: &reqwest::Client, rpc: &str, token: &str) -> Option<f64> {
    let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "eth_call", "params": [{"to": token, "data": "0x18160ddd"}, "latest"]});
    let r: Value = http.post(rpc).json(&body).send().await.ok()?.json().await.ok()?;
    let hex = r["result"].as_str()?.trim_start_matches("0x");
    Some(units(U256::from_str_radix(if hex.is_empty() { "0" } else { hex }, 16).ok()?))
}

fn label_of(addr: &Value, pools: &[PoolOut]) -> (String, String) {
    let hash = s(&addr["hash"]).to_lowercase();
    let a: Address = hash.parse().unwrap_or(Address::ZERO);
    if a == LIQUIDITY {
        return ("Fluid Liquidity Layer".into(), "protocol".into());
    }
    if a == RESERVE {
        return ("Fluid Reserve".into(), "protocol".into());
    }
    if a == DEAD {
        return ("Burn address".into(), "burn".into());
    }
    if let Some(p) = pools.iter().find(|p| p.address == hash) {
        return (format!("{} ({})", p.name, p.dex), "pool".into());
    }
    let name = addr["name"].as_str().unwrap_or("").to_string();
    let tag = addr["metadata"]["tags"].as_array().and_then(|t| t.first()).map(|t| s(&t["name"])).unwrap_or_default();
    let contract = addr["is_contract"].as_bool().unwrap_or(false);
    let shown = if !tag.is_empty() { tag.clone() } else { name.clone() };
    let low = format!("{name} {tag}").to_lowercase();
    if low.contains("merkle") || low.contains("reward") || low.contains("distributor") {
        return (if shown.is_empty() { "Rewards distributor".into() } else { shown }, "rewards".into());
    }
    if low.contains("ccip") || low.contains("tokenpool") || low.contains("bridge") {
        return (if shown.is_empty() { "Bridge".into() } else { shown }, "bridge".into());
    }
    if low.contains("pool") || low.contains("pair") || low.contains("vault") && low.contains("balancer") {
        return (shown, "pool".into());
    }
    match (shown.as_str(), contract) {
        ("", true) => ("Contract".into(), "contract".into()),
        ("", false) => ("EOA".into(), "eoa".into()),
        (n, _) if n.contains("Avocado") => ("Avocado wallet".into(), "contract".into()),
        ("SafeProxy" | "GnosisSafeProxy", _) => ("Safe multisig".into(), "contract".into()),
        (n, c) => (n.into(), if c { "contract".into() } else { "eoa".into() }),
    }
}

pub async fn run(http: &reqwest::Client, provider: &DynProvider, chain_id: u64, logs_rpc: Option<String>, out_dir: &Path) -> Result<()> {
    let cfg = chain_config(chain_id)?;
    let bits = chain_bits(chain_id)?;
    let dir = out_dir.join(chain_id.to_string());
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("token.json");
    let previous: Option<BridgedTokenFile> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|p: &BridgedTokenFile| p.chain_id == chain_id && p.deploy_block == bits.deploy_block);
    let block = provider.get_block_number().await.context("eth_blockNumber")?;
    let at = BlockId::number(block);
    let block_ts = retry(|| block_timestamp(provider, block)).await?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();

    // 1. Supply.
    eprintln!("[1/5] supply on {} and Ethereum…", bits.explorer_name);
    let t = IErc20Supply::new(TOKEN, provider);
    let bridged = units(retry(|| async { t.totalSupply().block(at).call().await }).await.context("totalSupply")?);
    let in_liquidity = units(retry(|| async { t.balanceOf(LIQUIDITY).block(at).call().await }).await.unwrap_or_default());
    let global_total = rpc_total_supply(http, "https://ethereum-rpc.publicnode.com", TOKEN_ETH).await;
    let info = blockscout(http, bits.blockscout, &format!("tokens/{}", lc(TOKEN)), 2).await.ok();
    let mut blockscout_up = info.is_some();
    let holders_count = info.as_ref().and_then(|v| s(&v["holders_count"]).parse().ok());

    // 2. Every Transfer since the deployment (incremental): mints and burns for the bridge history, net flows
    //    per address for the holder list (Blockscout's Arbitrum API answers 403 to scripts).
    let logs_rpc = logs_rpc.or(cfg.default_logs_rpc.map(str::to_owned)).context("no log RPC: pass --logs-rpc")?;
    let logs_provider = onchain::connect(&logs_rpc)?;
    let bal_path = dir.join("token-balances.json");
    let mut bal: BalanceCache = std::fs::read_to_string(&bal_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|c: &BalanceCache| previous.is_some() && c.scanned_to_block == previous.as_ref().map_or(0, |p| p.scanned_to_block))
        .unwrap_or_default();
    let mut txs: Vec<BridgeTx> =
        if bal.scanned_to_block > 0 { previous.as_ref().map(|p| p.bridge_txs.clone()).unwrap_or_default() } else { vec![] };
    let from = if bal.scanned_to_block > 0 { bal.scanned_to_block + 1 } else { bits.deploy_block };
    eprintln!("[2/5] FLUID transfers, blocks {from}..={block} via {logs_rpc}…");
    let f = Filter::new().address(TOKEN).event_signature(Transfer::SIGNATURE_HASH);
    let logs = scan_filter(&logs_provider, &f, from, block, cfg.logs_chunk).await?;
    let mut n_transfers = 0usize;
    let mut ts_cache: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
    for log in logs {
        let Ok(e) = log.log_decode::<Transfer>() else { continue };
        let e = e.inner.data;
        let amount = units(e.value);
        n_transfers += 1;
        if e.from != Address::ZERO {
            *bal.balances.entry(lc(e.from)).or_default() -= amount;
        }
        if e.to != Address::ZERO {
            *bal.balances.entry(lc(e.to)).or_default() += amount;
        }
        if e.from != Address::ZERO && e.to != Address::ZERO {
            continue;
        }
        let n = log.block_number.unwrap_or_default();
        let ts = match crate::liquidations::log_ts(&log) {
            Some(t) => t,
            None => crate::liquidations::interp_ts(&logs_provider, &mut ts_cache, n).await?,
        };
        let dir_ = if e.from == Address::ZERO { "in" } else { "out" };
        txs.push(BridgeTx {
            ts,
            block: n,
            tx: log.transaction_hash.map(|h| h.to_string()).unwrap_or_default(),
            dir: dir_.into(),
            amount,
            account: lc(if dir_ == "in" { e.to } else { e.from }),
        });
    }
    bal.balances.retain(|_, v| *v > 1e-9);
    bal.scanned_to_block = block;
    eprintln!("      {n_transfers} new transfers, {} holders", bal.balances.len());
    txs.sort_by(|a, b| (b.block, &b.tx).cmp(&(a.block, &a.tx)));
    let mut daily: BTreeMap<u64, (f64, f64)> = BTreeMap::new();
    for t in &txs {
        let d = daily.entry(t.ts / DAY * DAY).or_default();
        if t.dir == "in" { d.0 += t.amount } else { d.1 += t.amount }
    }
    let net: f64 = daily.values().map(|(m, b)| m - b).sum();
    if (net - bridged).abs() > 1.0 {
        eprintln!("      warning: Σ mints − burns = {net:.2} ≠ totalSupply {bridged:.2}");
    }
    let holders_count = holders_count.or(Some(bal.balances.len() as u64));

    // 3. Pools (GeckoTerminal), then holders (labels use the pool list).
    eprintln!("[3/5] pools holding FLUID on {}…", bits.explorer_name);
    let pools = gecko_pools(http, provider, at, Some(bits.gecko_net)).await.unwrap_or_else(|e| {
        eprintln!("      GeckoTerminal pools: {e}");
        Vec::new()
    });
    eprintln!("[4/5] top holders (balances from transfers, labels from Blockscout when it answers)…");
    let mut top: Vec<(String, f64)> = bal.balances.iter().map(|(a, v)| (a.clone(), *v)).collect();
    top.sort_by(|a, b| b.1.total_cmp(&a.1));
    top.truncate(100);
    let mut holders = Vec::new();
    for (a, amount) in top {
        let looked_up = if blockscout_up { blockscout(http, bits.blockscout, &format!("addresses/{a}"), 2).await.ok() } else { None };
        blockscout_up &= looked_up.is_some();
        let addr = match looked_up {
            Some(v) => v,
            None => {
                let code = provider.get_code_at(a.parse()?).await.map(|c| !c.is_empty()).unwrap_or(false);
                serde_json::json!({ "hash": a, "is_contract": code })
            }
        };
        let (label, kind) = label_of(&addr, &pools);
        holders.push(BridgedHolder { address: a, amount, label, kind });
    }

    // 5. Price and depth.
    eprintln!("[5/5] price history and ParaSwap quotes…");
    let coin = format!("ethereum:{TOKEN_ETH}");
    let mut price_history: Vec<(u64, f64)> = Vec::new();
    let mut start = PRICE_START;
    while start < now {
        let url = format!("https://coins.llama.fi/chart/{coin}?start={start}&span=200&period=1d");
        if let Ok(r) = http.get(&url).send().await.and_then(|r| r.error_for_status()) {
            let r: Value = r.json().await?;
            for p in r["coins"][&coin]["prices"].as_array().into_iter().flatten() {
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
    let mut quotes = Vec::new();
    if let Some(p) = price_usd {
        let usdc = cfg.usdc;
        for size in QUOTE_SIZES_USD {
            for side in ["sell", "buy"] {
                let (src, dst, sd, dd, amount) = if side == "sell" {
                    (TOKEN, usdc, 18, 6, U256::from((size / p * 1e6) as u128) * U256::from(10u64.pow(12)))
                } else {
                    (usdc, TOKEN, 6, 18, U256::from((size * 1e6) as u128))
                };
                let url = format!(
                    "https://api.paraswap.io/prices?srcToken={src}&destToken={dst}&amount={amount}&srcDecimals={sd}&destDecimals={dd}&side=SELL&network={chain_id}&maxImpact=100"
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
                for r in pr.and_then(|p| p["bestRoute"].as_array()).into_iter().flatten() {
                    for sw in r["swaps"].as_array().into_iter().flatten() {
                        for ex in sw["swapExchanges"].as_array().into_iter().flatten() {
                            let n = s(&ex["exchange"]);
                            if !route.contains(&n) {
                                route.push(n);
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

    let file = BridgedTokenFile {
        generated_at: now,
        chain_id,
        kind: "bridged".into(),
        block,
        block_ts,
        token: lc(TOKEN),
        token_ethereum: TOKEN_ETH.into(),
        deploy_block: bits.deploy_block,
        price_usd,
        price_history,
        supply: BridgedSupply { bridged, global_total, holders_count, in_liquidity },
        bridge_daily: daily.into_iter().map(|(d, (m, b))| (d, m, b)).collect(),
        bridge_txs: txs,
        scanned_to_block: block,
        holders,
        quotes,
        pools,
        notes: vec![],
    };
    std::fs::write(&path, serde_json::to_string(&file)?)?;
    std::fs::write(&bal_path, serde_json::to_string(&bal)?)?;
    eprintln!(
        "block {block}: {:.0} FLUID bridged ({} mints/burns), {} holders listed, {} pools → {}",
        bridged,
        file.bridge_txs.len(),
        file.holders.len(),
        file.pools.len(),
        path.display()
    );
    Ok(())
}
