//! Gas costs, for the Liquidations and DEX pages. Run after `liquidations` and `dex` (it reads their files).
//!
//! - **Liquidations**: the receipt of every liquidation transaction gives gas used × effective gas price (base fee
//!   and priority fee; on Arbitrum the L1 data cost is included in the gas used). Written to the `gas` field of each
//!   event of `liquidations.json`, which later `liquidations` runs keep. A transaction with several liquidations has
//!   its cost split evenly between them.
//! - **Swaps**: reading the receipt of every swap would take hours, so the DEX v1 swaps are sampled: one window of
//!   about 20 minutes every 18 hours (so the hour of the day rotates), at most `PER_WINDOW` transactions per window, spread over the pools. Written to
//!   `dex-gas.json`, incremental. The gas is that of the whole transaction, router and other venues included.
//!
//! Costs are valued with the ETH price (DefiLlama): at the event time for liquidations, at noon UTC for swaps.
//! Direct payments to block builders are not in the receipts, so they are not counted.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use alloy::primitives::U256;
use alloy::sol_types::SolEvent;
use anyhow::{Context, Result, bail};
use futures::{StreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::dex::{HistoryFile, Swap};
use crate::liquidations::{ChainConfig, archive_rpc_url, chain_config, llama_historical};
use crate::onchain::{NATIVE_TOKEN, to_units};

/// Receipts per JSON-RPC batch. Public RPCs count every item of a batch against their rate limit.
const BATCH: usize = 50;
/// Receipts between two saves of `liquidations.json`.
const RECEIPTS_PER_SAVE: usize = 2000;
/// Swap sampling: one window every 18 hours, 20 minutes long, at most 10 transactions kept.
const WINDOW_EVERY_SECS: u64 = 18 * 3600;
const WINDOW_SECS: u64 = 1200;
const PER_WINDOW: usize = 10;
/// Windows per batch (each one is a header and an `eth_getLogs`) and per checkpoint.
const WINDOWS_PER_BATCH: usize = 5;
const WINDOWS_PER_SAVE: usize = 100;

/// Gas of one liquidation (`gas` field of an event of `liquidations.json`).
#[derive(Serialize, Deserialize, Clone)]
pub struct GasOut {
    /// Gas used by the whole transaction.
    pub used: u64,
    /// Effective gas price, in gwei.
    pub gwei: f64,
    /// Liquidations in the transaction.
    pub n: u64,
    /// This liquidation's share of the transaction cost (absent = no ETH price yet, retried next run).
    pub usd: Option<f64>,
}

/// One sampled swap transaction: `[unix s, [pool index, …], gas used, gwei, cost in USD, USD sold into the pools]`.
type SampleRow = (u64, Vec<usize>, u64, f64, Option<f64>, Option<f64>);

#[derive(Serialize, Deserialize)]
struct DexGasFile {
    version: u32,
    chain_id: u64,
    generated_at: u64,
    /// Start of the next window to sample.
    next_block: u64,
    /// DEX addresses, referenced by index in `samples`.
    pools: Vec<String>,
    samples: Vec<SampleRow>,
}

const DEX_GAS_VERSION: u32 = 1;

fn hex_u64(v: &Value) -> Option<u64> {
    u64::from_str_radix(v.as_str()?.strip_prefix("0x")?, 16).ok()
}

/// Four significant digits: enough for a cost, and the file stays small.
fn sig4(x: f64) -> f64 {
    format!("{x:.3e}").parse().unwrap_or(x)
}

/// Batches in flight: arb1.arbitrum.io answers 429 for minutes when pushed, so Arbitrum goes one at a time.
fn parallel(cfg: &ChainConfig) -> usize {
    if cfg.block_time < 2.0 { 1 } else { 2 }
}

/// One JSON-RPC batch with retries; results in the order of `calls`. A call the node answers with an error or with
/// null counts as a failure of the batch: every item asked for here exists.
async fn batch(http: &reqwest::Client, url: &str, calls: &[(&str, Value)]) -> Result<Vec<Value>> {
    let body: Vec<Value> =
        calls.iter().enumerate().map(|(i, (m, p))| json!({ "jsonrpc": "2.0", "id": i, "method": m, "params": p })).collect();
    // MEV Blocker leaves about one request in ten hanging: give up early, then allow more time at each retry.
    let mut attempt = 0u32;
    loop {
        let res: Result<Vec<Value>> = async {
            let r: Value = http.post(url).timeout(Duration::from_secs(6 + 3 * attempt as u64)).json(&body).send().await?.error_for_status()?.json().await?;
            let mut out = vec![Value::Null; calls.len()];
            for x in r.as_array().with_context(|| format!("not a batch answer: {r}"))? {
                if let Some(slot) = x["id"].as_u64().and_then(|i| out.get_mut(i as usize)) {
                    if !x["error"].is_null() {
                        bail!("{}", x["error"]);
                    }
                    *slot = x["result"].clone();
                }
            }
            if let Some(i) = out.iter().position(Value::is_null) {
                bail!("no result for {} {}", calls[i].0, calls[i].1);
            }
            Ok(out)
        }
        .await;
        match res {
            Ok(v) => return Ok(v),
            Err(e) if attempt < 8 => {
                attempt += 1;
                let limited = format!("{e:#}").contains("429");
                if attempt == 4 {
                    eprintln!("      {} retried {attempt} times: {e:#}", calls[0].0);
                }
                let wait = if limited { 2000u64 << attempt } else { 250u64 << attempt };
                tokio::time::sleep(Duration::from_millis(wait.min(60_000))).await;
            }
            Err(e) => return Err(e.context(calls[0].0.to_owned())),
        }
    }
}

/// Transaction hash → (gas used, gas price in gwei). Failed batches are logged and left out (retried next run).
async fn receipts(http: &reqwest::Client, url: &str, txs: &[String], parallel: usize) -> HashMap<String, (u64, f64)> {
    let results: Vec<Vec<(String, (u64, f64))>> = stream::iter(txs.chunks(BATCH))
        .map(|chunk| async move {
            let calls: Vec<_> = chunk.iter().map(|t| ("eth_getTransactionReceipt", json!([t]))).collect();
            match batch(http, url, &calls).await {
                Ok(rs) => chunk
                    .iter()
                    .zip(rs)
                    .filter_map(|(t, r)| Some((t.clone(), (hex_u64(&r["gasUsed"])?, hex_u64(&r["effectiveGasPrice"])? as f64 / 1e9))))
                    .collect(),
                Err(e) => {
                    eprintln!("      warning: {} receipts skipped: {e:#}", chunk.len());
                    vec![]
                }
            }
        })
        .buffer_unordered(parallel)
        .collect()
        .await;
    results.into_iter().flatten().collect()
}

fn write_atomic(path: &Path, json: &str) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub async fn run(http: &reqwest::Client, chain_id: u64, logs_rpc: Option<String>, out_dir: &Path) -> Result<()> {
    let cfg = chain_config(chain_id)?;
    let url = logs_rpc.or(cfg.default_logs_rpc.map(str::to_owned)).context("no log RPC: pass --logs-rpc")?;
    // Receipts come from the archive RPC: on Arbitrum it is another provider, which spares the log RPC.
    let rc_url = archive_rpc_url(&cfg, Some(&url))?;
    let dir = out_dir.join(chain_id.to_string());
    // The two parts are independent: one failing must not lose the other.
    let liq = liquidation_gas(http, &cfg, &rc_url, &dir).await.context("liquidation gas");
    let swaps = swap_gas(http, &cfg, &url, &rc_url, chain_id, &dir).await.context("swap gas");
    if let (Err(a), Err(b)) = (&liq, &swaps) {
        bail!("{a:#}; {b:#}");
    }
    liq.and(swaps)
}

/// Works on the raw JSON rather than on `LiquidationsFile`, so that every other field is written back as it was read.
async fn liquidation_gas(http: &reqwest::Client, cfg: &ChainConfig, url: &str, dir: &Path) -> Result<()> {
    let path = dir.join("liquidations.json");
    let text = std::fs::read_to_string(&path).with_context(|| format!("{} (run `liquidations` first)", path.display()))?;
    let mut file: Value = serde_json::from_str(&text)?;
    let events = file["events"].as_array_mut().context("liquidations.json has no events")?;
    let tx_of = |e: &Value| e["tx"].as_str().unwrap_or_default().to_owned();
    let mut per_tx: HashMap<String, u64> = HashMap::new();
    for e in events.iter() {
        *per_tx.entry(tx_of(e)).or_default() += 1;
    }
    let todo: Vec<String> = events.iter().filter(|e| e["gas"].is_null()).map(tx_of).collect::<HashSet<_>>().into_iter().collect();
    eprintln!("[1/2] gas of {} liquidation transactions via {url}…", todo.len());
    let mut done = 0;
    for group in todo.chunks(RECEIPTS_PER_SAVE) {
        let found = receipts(http, url, group, parallel(cfg)).await;
        let events = file["events"].as_array_mut().context("events")?;
        for e in events.iter_mut().filter(|e| e["gas"].is_null()) {
            let tx = tx_of(e);
            if let Some((used, gwei)) = found.get(&tx) {
                e["gas"] = serde_json::to_value(GasOut { used: *used, gwei: sig4(*gwei), n: per_tx[&tx], usd: None })?;
            }
        }
        write_atomic(&path, &serde_json::to_string(&file)?)?;
        done += group.len();
        eprintln!("      {done}/{} receipts (saved)", todo.len());
    }
    let events = file["events"].as_array_mut().context("events")?;
    let unpriced: Vec<u64> =
        events.iter().filter(|e| e["gas"].is_object() && e["gas"]["usd"].is_null()).filter_map(|e| e["ts"].as_u64()).collect();
    if !unpriced.is_empty() {
        // Without prices the receipts are still saved, and priced by the next run.
        match llama_historical(http, BTreeMap::from([(cfg.llama_native.to_owned(), unpriced)])).await {
            Ok(px) => {
                for e in events.iter_mut().filter(|e| e["gas"].is_object() && e["gas"]["usd"].is_null()) {
                    let g: GasOut = serde_json::from_value(e["gas"].clone())?;
                    if let Some(p) = e["ts"].as_u64().and_then(|t| px.get(&(cfg.llama_native.to_owned(), t))) {
                        e["gas"]["usd"] = json!(sig4(g.used as f64 * g.gwei / 1e9 * p / g.n as f64));
                    }
                }
            }
            Err(e) => eprintln!("      warning: ETH prices failed (retried next run): {e:#}"),
        }
    }
    let costs: Vec<f64> = events.iter().filter_map(|e| e["gas"]["usd"].as_f64()).collect();
    let total = events.len();
    write_atomic(&path, &serde_json::to_string(&file)?)?;
    eprintln!("      {} of {total} liquidations with a gas cost, ${:.0} in total", costs.len(), costs.iter().sum::<f64>());
    Ok(())
}

/// A swap transaction seen in a window: pools it went through and USD sold into them.
struct Seen {
    tx: String,
    ts: u64,
    pools: Vec<usize>,
    size: Option<f64>,
}

async fn swap_gas(
    http: &reqwest::Client,
    cfg: &ChainConfig,
    url: &str,
    rc_url: &str,
    chain_id: u64,
    dir: &Path,
) -> Result<()> {
    let hist_path = dir.join("dex-history.json");
    let text = std::fs::read_to_string(&hist_path).with_context(|| format!("{} (run `dex` first)", hist_path.display()))?;
    let hist: HistoryFile = serde_json::from_str(&text)?;
    let path = dir.join("dex-gas.json");
    let mut file = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<DexGasFile>(&s).ok())
        .filter(|f| f.chain_id == chain_id && f.version == DEX_GAS_VERSION)
        .unwrap_or(DexGasFile {
            version: DEX_GAS_VERSION,
            chain_id,
            generated_at: 0,
            next_block: cfg.dex_start_block,
            pools: vec![],
            samples: vec![],
        });
    for a in hist.dex_tokens.keys() {
        if !file.pools.contains(a) {
            file.pools.push(a.clone());
        }
    }
    let index: HashMap<String, usize> = file.pools.iter().enumerate().map(|(i, a)| (a.clone(), i)).collect();
    // Daily price, else the closest earlier day within a week.
    let price = |token: &str, day: u64| {
        let m = hist.prices.get(token)?;
        (0..8).find_map(|i| m.get(&(day - i)).copied())
    };
    let native = NATIVE_TOKEN.to_string().to_lowercase();

    let step = cfg.blocks_in(WINDOW_EVERY_SECS);
    let len = cfg.blocks_in(WINDOW_SECS);
    let last = hist.scanned_to_block.saturating_sub(len);
    let windows: Vec<u64> = (file.next_block..=last).step_by(step as usize).collect();
    eprintln!("[2/2] swap gas: {} windows to sample via {url}…", windows.len());
    let topic = Swap::SIGNATURE_HASH.to_string();
    let mut done = 0;
    for group in windows.chunks(WINDOWS_PER_SAVE) {
        let pools = &file.pools;
        let answers: Vec<Result<Vec<Value>>> = stream::iter(group.chunks(WINDOWS_PER_BATCH))
            .map(|ws| {
                let calls: Vec<(&str, Value)> = ws
                    .iter()
                    .flat_map(|w| {
                        let filter = json!({ "address": pools, "topics": [topic], "fromBlock": format!("{w:#x}"), "toBlock": format!("{:#x}", w + len - 1) });
                        [("eth_getBlockByNumber", json!([format!("{w:#x}"), false])), ("eth_getLogs", json!([filter]))]
                    })
                    .collect();
                async move { batch(http, url, &calls).await }
            })
            .buffered(parallel(cfg))
            .collect()
            .await;
        let mut picked: Vec<Seen> = vec![];
        for a in answers {
            for w in a?.chunks(2) {
                let ts = hex_u64(&w[0]["timestamp"]).context("block without a timestamp")?;
                picked.extend(pick(&w[1], ts, &index, &hist, &price));
            }
        }
        let txs: Vec<String> = picked.iter().map(|s| s.tx.clone()).collect();
        let found = receipts(http, rc_url, &txs, parallel(cfg)).await;
        // A checkpoint moves past these windows for good, so it needs nearly all of their receipts.
        if found.len() * 10 < txs.len() * 9 {
            bail!("only {} of {} swap receipts: stopping at the last checkpoint", found.len(), txs.len());
        }
        for s in picked {
            let Some((used, gwei)) = found.get(&s.tx) else { continue };
            let cost = price(&native, s.ts / 86_400).map(|p| sig4(*used as f64 * gwei / 1e9 * p));
            file.samples.push((s.ts, s.pools, *used, sig4(*gwei), cost, s.size.map(sig4)));
        }
        file.next_block = group.last().unwrap() + step;
        file.generated_at = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        write_atomic(&path, &serde_json::to_string(&file)?)?;
        done += group.len();
        eprintln!("      {done}/{} windows, {} samples (saved)", windows.len(), file.samples.len());
    }
    Ok(())
}

/// Transactions kept from the `Swap` logs of one window: one per pool in turn, so that small pools are sampled too.
fn pick(
    logs: &Value,
    ts: u64,
    index: &HashMap<String, usize>,
    hist: &HistoryFile,
    price: &dyn Fn(&str, u64) -> Option<f64>,
) -> Vec<Seen> {
    let mut txs: Vec<Seen> = vec![];
    let mut at: HashMap<String, usize> = HashMap::new();
    for l in logs.as_array().into_iter().flatten() {
        let (Some(addr), Some(tx), Some(data)) = (l["address"].as_str(), l["transactionHash"].as_str(), l["data"].as_str()) else { continue };
        let addr = addr.to_lowercase();
        let Some(&pool) = index.get(&addr) else { continue };
        // Swap(bool swap0to1, uint256 amountIn, uint256 amountOut, address to)
        let word = |i: usize| data.get(2 + 64 * i..66 + 64 * i).and_then(|h| U256::from_str_radix(h, 16).ok());
        let (Some(dir), Some(amount)) = (word(0), word(1)) else { continue };
        let usd = hist.dex_tokens.get(&addr).and_then(|(t0, t1)| {
            let token = if dir.is_zero() { t1 } else { t0 };
            Some(to_units(amount, hist.tokens.get(token)?.decimals) * price(token, ts / 86_400)?)
        });
        let i = *at.entry(tx.to_owned()).or_insert_with(|| {
            txs.push(Seen { tx: tx.to_owned(), ts, pools: vec![], size: Some(0.0) });
            txs.len() - 1
        });
        let s = &mut txs[i];
        if !s.pools.contains(&pool) {
            s.pools.push(pool);
        }
        s.size = s.size.zip(usd).map(|(a, b)| a + b);
    }
    // Rank of each transaction within its first pool: all the firsts, then all the seconds…
    let mut seen_in: HashMap<usize, usize> = HashMap::new();
    let mut ranked: Vec<(usize, Seen)> = txs
        .into_iter()
        .map(|s| {
            let r = seen_in.entry(s.pools[0]).or_default();
            *r += 1;
            (*r, s)
        })
        .collect();
    ranked.sort_by_key(|(r, _)| *r);
    ranked.into_iter().take(PER_WINDOW).map(|(_, s)| s).collect()
}
