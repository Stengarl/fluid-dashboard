//! `sol-llama`: daily history of Jupiter Lend from DefiLlama (no key). Writes `<out>/solana/llama.json`:
//!  - `supplied` / `borrowed`: per day `{ t, usd: { SYMBOL: usd }, amt: { SYMBOL: amount } }`. DefiLlama's "Solana"
//!    TVL is what the protocol holds (supply minus borrows); deposits = supplied + borrowed. Since 2025-08.
//!  - `dex_volume`, `fees`, `revenue`: `[[t, usd], ...]` daily (Lend DEX volume; protocol fees and revenue).
//!  - `pools`: the `jupiter-lend` pools of yields.llama.fi (Earn markets and vault collateral pools) with their
//!    daily `chart` (`[t, tvl usd, apy base, apy reward]`) and, when DefiLlama has it, `borrow`
//!    (`[t, supply usd, borrow usd, borrow apy base, borrow apy reward]`).
//! A pool whose chart fails is kept with an empty chart so a rerun fills it.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

async fn get(http: &reqwest::Client, url: &str) -> Result<Value> {
    let mut last = None;
    for i in 0..5 {
        match http.get(url).send().await.and_then(|r| r.error_for_status()) {
            Ok(r) => return Ok(r.json().await?),
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(Duration::from_secs(2 << i)).await;
    }
    Err(last.unwrap()).with_context(|| format!("GET {url}"))
}

/// DefiLlama date (seconds, sometimes a string) of a chart point.
fn ts(v: &Value) -> i64 {
    if let Some(n) = v.as_i64() {
        return n;
    }
    // ISO date "2025-08-19T00:00:00.000Z" → seconds (days since epoch via civil date)
    let s = v.as_str().unwrap_or_default();
    let (y, m, d) = (s.get(0..4).and_then(|x| x.parse::<i64>().ok()), s.get(5..7).and_then(|x| x.parse::<i64>().ok()), s.get(8..10).and_then(|x| x.parse::<i64>().ok()));
    let (Some(y), Some(m), Some(d)) = (y, m, d) else { return 0 };
    let (y2, m2) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146097 + doe - 719468) * 86400
}

fn day_series(chain: &Value) -> Vec<Value> {
    let usd = chain["tokensInUsd"].as_array().cloned().unwrap_or_default();
    let amt = chain["tokens"].as_array().cloned().unwrap_or_default();
    let amt_by_t: std::collections::HashMap<i64, Value> = amt.into_iter().map(|p| (ts(&p["date"]), p["tokens"].clone())).collect();
    usd.into_iter()
        .map(|p| {
            let t = ts(&p["date"]);
            json!({ "t": t, "usd": p["tokens"], "amt": amt_by_t.get(&t).cloned().unwrap_or(Value::Null) })
        })
        .collect()
}

fn chart(v: &Value) -> Vec<Value> {
    v["totalDataChart"].as_array().cloned().unwrap_or_default()
}

pub async fn run(http: &reqwest::Client, out: &Path) -> Result<()> {
    let dir = out.join("solana");
    std::fs::create_dir_all(&dir)?;
    let base = "https://api.llama.fi";
    let urls = [
        format!("{base}/protocol/jupiter-lend"),
        format!("{base}/summary/dexs/jupiter-lend-dex?excludeTotalDataChartBreakdown=true"),
        format!("{base}/summary/fees/jupiter-lend?excludeTotalDataChartBreakdown=true"),
        format!("{base}/summary/fees/jupiter-lend?dataType=dailyRevenue&excludeTotalDataChartBreakdown=true"),
    ];
    let (proto, vol, fees, rev, pools) =
        tokio::try_join!(get(http, &urls[0]), get(http, &urls[1]), get(http, &urls[2]), get(http, &urls[3]), get(http, "https://yields.llama.fi/pools"))?;

    let mut list: Vec<Value> = pools["data"].as_array().cloned().unwrap_or_default().into_iter().filter(|p| p["project"] == "jupiter-lend").collect();
    list.sort_by(|a, b| b["tvlUsd"].as_f64().partial_cmp(&a["tvlUsd"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
    eprintln!("DefiLlama: {} Jupiter Lend pools, fetching their charts…", list.len());
    let mut out_pools = Vec::new();
    for p in &list {
        let id = p["pool"].as_str().unwrap_or_default();
        let ch = match get(http, &format!("https://yields.llama.fi/chart/{id}")).await {
            Ok(c) => c["data"].as_array().cloned().unwrap_or_default().iter().map(|x| json!([ts(&x["timestamp"]), x["tvlUsd"], x["apyBase"], x["apyReward"]])).collect(),
            Err(e) => {
                eprintln!("  chart {id}: {e:#}");
                vec![]
            }
        };
        // borrow side only exists for pools with a debt token
        let borrow: Vec<Value> = if p["poolMeta"].as_str().is_some_and(|m| m.contains('/')) || p.get("apyBaseBorrow").is_some_and(|v| !v.is_null()) {
            match get(http, &format!("https://yields.llama.fi/chartLendBorrow/{id}")).await {
                Ok(c) => c["data"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|x| json!([ts(&x["timestamp"]), x["totalSupplyUsd"], x["totalBorrowUsd"], x["apyBaseBorrow"], x["apyRewardBorrow"]]))
                    .collect(),
                Err(_) => vec![],
            }
        } else {
            vec![]
        };
        let mut m = Map::new();
        for k in ["pool", "symbol", "poolMeta", "underlyingTokens", "tvlUsd", "apyBase", "apyReward", "rewardTokens", "stablecoin", "exposure"] {
            m.insert(k.to_owned(), p[k].clone());
        }
        m.insert("chart".into(), Value::Array(ch));
        m.insert("borrow".into(), Value::Array(borrow));
        out_pools.push(Value::Object(m));
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    let ct = &proto["chainTvls"];
    let doc = json!({
        "generated_at": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs(),
        "source": "api.llama.fi protocol/jupiter-lend, summary/dexs/jupiter-lend-dex, summary/fees/jupiter-lend, yields.llama.fi",
        "supplied": day_series(&ct["Solana"]),
        "borrowed": day_series(&ct["Solana-borrowed"]),
        "dex_volume": chart(&vol),
        "fees": chart(&fees),
        "revenue": chart(&rev),
        "pools": out_pools,
    });
    std::fs::write(dir.join("llama.json"), serde_json::to_vec(&doc)?)?;
    eprintln!(
        "llama.json: {} days of balances, {} days of DEX volume, {} days of fees, {} pools",
        doc["supplied"].as_array().map_or(0, Vec::len),
        doc["dex_volume"].as_array().map_or(0, Vec::len),
        doc["fees"].as_array().map_or(0, Vec::len),
        doc["pools"].as_array().map_or(0, Vec::len)
    );
    Ok(())
}

/// `sol-prices`: daily USD prices of every token of `tokens.json` from coins.llama.fi (no key), since Jupiter Lend
/// launched (August 2025). Writes `<out>/solana/prices.json`: `{ generated_at, prices: { mint: { day: usd } } }`
/// with `day` = unix seconds / 86400, and `hourly: { mint: { hour: usd } }` (unix / 3600) for the last 92 days. The
/// chart endpoint returns at most 500 points per call.
pub async fn prices(http: &reqwest::Client, out: &Path) -> Result<()> {
    let dir = out.join("solana");
    let tokens: Value = serde_json::from_slice(&std::fs::read(dir.join("tokens.json")).context("tokens.json missing: run sol-snapshot")?)?;
    let start = 1_755_216_000i64; // 2025-08-15
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() as i64;
    let span = ((now - start) / 86400 + 1).min(499);
    let start = now - span * 86400;
    let mut out_map = Map::new();
    let mut hourly = Map::new();
    let mints: Vec<String> = tokens["tokens"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    for mint in &mints {
        let coin = format!("solana:{mint}");
        let url = format!("https://coins.llama.fi/chart/{coin}?start={start}&span={span}&period=1d");
        let Ok(v) = get(http, &url).await else { eprintln!("prices: {mint} failed"); continue };
        let mut days = Map::new();
        for p in v["coins"][&coin]["prices"].as_array().into_iter().flatten() {
            if let (Some(t), Some(px)) = (p["timestamp"].as_i64(), p["price"].as_f64()) {
                days.insert((t / 86400).to_string(), json!(px));
            }
        }
        if days.is_empty() {
            continue;
        }
        out_map.insert(mint.clone(), Value::Object(days));
        tokio::time::sleep(Duration::from_millis(250)).await;
        // Hourly prices over the scanned event window (liquidations happen in fast moves), 500 hours per call.
        let mut hours = Map::new();
        let h_end = now / 3600;
        let mut h = h_end - 24 * 92;
        while h < h_end {
            let n = (h_end - h).min(499);
            let url = format!("https://coins.llama.fi/chart/{coin}?start={}&span={n}&period=1h", h * 3600);
            if let Ok(v) = get(http, &url).await {
                for p in v["coins"][&coin]["prices"].as_array().into_iter().flatten() {
                    if let (Some(t), Some(px)) = (p["timestamp"].as_i64(), p["price"].as_f64()) {
                        hours.insert((t / 3600).to_string(), json!(px));
                    }
                }
            }
            h += n;
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        hourly.insert(mint.clone(), Value::Object(hours));
    }
    eprintln!("prices.json: {} of {} tokens priced", out_map.len(), mints.len());
    std::fs::write(dir.join("prices.json"), serde_json::to_vec(&json!({ "generated_at": now, "prices": out_map, "hourly": hourly }))?)?;
    Ok(())
}
