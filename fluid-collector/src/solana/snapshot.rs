//! `sol-snapshot`: current state from the Jupiter Lend API (no key), `lite-api.jup.ag/lend/v1`.
//!
//! Writes `<out>/solana/tokens.json` (symbol, decimals, price and logo of every token in `accounts.json` and the
//! API, from the Jupiter tokens API), `<out>/solana/api-earn.json` and `api-vaults.json` (the API answers, with `generated_at`) and appends one
//! compact point per run to `api-history.json`, so per-market history at run resolution builds up from today
//! (the API has no history; DefiLlama gives the daily history, see `llama.rs`).

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde_json::{Value, json};

const BASE: &str = "https://lite-api.jup.ag/lend/v1";

async fn get(http: &reqwest::Client, path: &str) -> Result<Value> {
    let mut last = None;
    for i in 0..4 {
        match http.get(format!("{BASE}{path}")).send().await.and_then(|r| r.error_for_status()) {
            Ok(r) => return Ok(r.json().await?),
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(std::time::Duration::from_secs(2 << i)).await;
    }
    Err(last.unwrap()).with_context(|| format!("GET {path}"))
}

fn num(v: &Value) -> f64 {
    v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_f64()).unwrap_or(0.0)
}

fn usd(raw: &Value, token: &Value) -> f64 {
    let dec = token["decimals"].as_i64().unwrap_or(0) as i32;
    num(raw) / 10f64.powi(dec) * num(&token["price"])
}

pub async fn run(http: &reqwest::Client, out: &Path) -> Result<()> {
    let dir = out.join("solana");
    std::fs::create_dir_all(&dir)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let (earn, vaults) = tokio::try_join!(get(http, "/earn/tokens"), get(http, "/borrow/vaults"))?;
    let earn_list = earn.as_array().context("earn/tokens is not a list")?;
    let vault_list = vaults.as_array().context("borrow/vaults is not a list")?;

    std::fs::write(dir.join("api-earn.json"), serde_json::to_vec(&json!({ "generated_at": now, "data": earn }))?)?;
    std::fs::write(dir.join("api-vaults.json"), serde_json::to_vec(&json!({ "generated_at": now, "data": vaults }))?)?;

    // one compact point per run: [id, assets usd, supply rate, rewards rate] / [id, col usd, debt usd, supply rate, borrow rate, positions]
    let e: Vec<Value> = earn_list
        .iter()
        .map(|x| json!([x["id"], usd(&x["totalAssets"], &x["asset"]).round(), num(&x["supplyRate"]), num(&x["rewardsRate"])]))
        .collect();
    let v: Vec<Value> = vault_list
        .iter()
        .map(|x| {
            json!([
                x["id"],
                usd(&x["totalSupply"], &x["supplyToken"]).round(),
                usd(&x["totalBorrow"], &x["borrowToken"]).round(),
                num(&x["supplyRate"]),
                num(&x["borrowRate"]),
                num(&x["totalPositions"])
            ])
        })
        .collect();
    let hist_path = dir.join("api-history.json");
    let mut hist: Value = std::fs::read(&hist_path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_else(|| {
        json!({ "earn_fields": ["id", "assets_usd", "supply_rate_bps", "rewards_rate_bps"],
                "vault_fields": ["id", "col_usd", "debt_usd", "supply_rate_bps", "borrow_rate_bps", "positions"],
                "points": [] })
    });
    hist["points"].as_array_mut().context("api-history points")?.push(json!({ "t": now, "earn": e, "vaults": v }));
    std::fs::write(&hist_path, serde_json::to_vec(&hist)?)?;

    // metadata and prices of every token the protocol knows (Liquidity reserves, Earn, vaults), Jupiter tokens API
    let mut mints: Vec<String> = Vec::new();
    if let Ok(b) = std::fs::read(dir.join("accounts.json")) {
        let acc: Value = serde_json::from_slice(&b)?;
        for r in acc["liquidity"]["TokenReserve"].as_array().into_iter().flatten() {
            if let Some(m) = r["mint"].as_str() {
                mints.push(m.to_owned());
            }
        }
    }
    for x in earn_list {
        mints.extend(x["assetAddress"].as_str().map(str::to_owned));
    }
    for x in vault_list {
        mints.extend(x["supplyToken"]["address"].as_str().map(str::to_owned));
        mints.extend(x["borrowToken"]["address"].as_str().map(str::to_owned));
    }
    mints.sort();
    mints.dedup();
    let mut tokens = serde_json::Map::new();
    for chunk in mints.chunks(100) {
        let url = format!("https://lite-api.jup.ag/tokens/v2/search?query={}", chunk.join(","));
        let list: Value = http.get(&url).send().await.and_then(|r| r.error_for_status())?.json().await?;
        for t in list.as_array().into_iter().flatten() {
            let id = t["id"].as_str().unwrap_or_default().to_owned();
            tokens.insert(id.clone(), json!({ "address": id, "symbol": t["symbol"], "name": t["name"], "decimals": t["decimals"],
                                              "price_usd": t["usdPrice"], "logo_url": t["icon"] }));
        }
    }
    std::fs::write(dir.join("tokens.json"), serde_json::to_vec(&json!({ "generated_at": now, "tokens": tokens }))?)?;
    eprintln!("tokens.json: {} of {} tokens", tokens.len(), mints.len());

    let assets: f64 = earn_list.iter().map(|x| usd(&x["totalAssets"], &x["asset"])).sum();
    let col: f64 = vault_list.iter().map(|x| usd(&x["totalSupply"], &x["supplyToken"])).sum();
    let debt: f64 = vault_list.iter().map(|x| usd(&x["totalBorrow"], &x["borrowToken"])).sum();
    eprintln!(
        "Jupiter Lend: {} Earn markets ({:.1} M$), {} vaults ({:.1} M$ collateral, {:.1} M$ debt)",
        earn_list.len(),
        assets / 1e6,
        vault_list.len(),
        col / 1e6,
        debt / 1e6
    );
    Ok(())
}
