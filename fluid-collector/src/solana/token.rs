//! `sol-token`: the JUP token for the Jupiter Lend version of the dashboard (no key). Writes `<out>/solana/token.json`
//! with `kind: "jup"`:
//!  - `price_history`: daily USD price since January 2024 (coins.llama.fi, `coingecko:jupiter-exchange-solana`);
//!  - `supply`: circulating, total and max supply, market cap and FDV (CoinGecko);
//!  - `lend`: JUP in Jupiter Lend now (Liquidity market and vault collateral), from the files `sol-build` wrote;
//!  - `quotes`: Jupiter swap quotes (lite-api.jup.ag) buying and selling JUP against USDC from $1K to $2.5M,
//!    impact = 1 − USD out / USD in at the current price;
//!  - `pools`: the JUP pools GeckoTerminal lists on Solana (above $1K of TVL) with 90 days of daily volume.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

const JUP: &str = "JUPyiwrYJFskUPiHa7hkeR8VUtAeFoSYbKedZNsDvCN";
const USDC: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";

async fn get(http: &reqwest::Client, url: &str) -> Result<Value> {
    let mut last = None;
    for i in 0..5 {
        match http.get(url).header("accept", "application/json").send().await.and_then(|r| r.error_for_status()) {
            Ok(r) => return Ok(r.json().await?),
            Err(e) => last = Some(e),
        }
        tokio::time::sleep(Duration::from_secs(3 << i)).await;
    }
    Err(last.unwrap()).with_context(|| format!("GET {url}"))
}

fn num(v: &Value) -> f64 {
    v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_f64()).unwrap_or(0.0)
}

pub async fn run(http: &reqwest::Client, out: &Path) -> Result<()> {
    let dir = out.join("solana");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs() as i64;

    // Daily price since 2024-01-31 (JUP launch), 499 points per call.
    let coin = "coingecko:jupiter-exchange-solana";
    let mut history: Vec<(i64, f64)> = Vec::new();
    let mut start = 1_706_659_200i64;
    while start < now {
        let span = ((now - start) / 86400 + 1).min(499);
        let v = get(http, &format!("https://coins.llama.fi/chart/{coin}?start={start}&span={span}&period=1d")).await?;
        for p in v["coins"][coin]["prices"].as_array().into_iter().flatten() {
            if let (Some(t), Some(x)) = (p["timestamp"].as_i64(), p["price"].as_f64()) {
                history.push((t, x));
            }
        }
        start += span * 86400;
    }
    history.sort_by_key(|p| p.0);
    history.dedup_by_key(|p| p.0 / 86400);

    let cg = get(http, "https://api.coingecko.com/api/v3/coins/jupiter-exchange-solana?localization=false&tickers=false&community_data=false&developer_data=false&sparkline=false").await?;
    let m = &cg["market_data"];
    let price = m["current_price"]["usd"].as_f64().or(history.last().map(|p| p.1)).unwrap_or(0.0);
    let supply = json!({
        "circulating": m["circulating_supply"], "total_supply": m["total_supply"], "max_supply": m["max_supply"], "burned": 0.0,
        "market_cap": m["market_cap"]["usd"], "fdv": m["fully_diluted_valuation"]["usd"],
    });

    // JUP in Jupiter Lend, from the page files.
    let read = |n: &str| -> Value { std::fs::read(dir.join(n)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null) };
    let lending = read("lending.json");
    let vaults = read("vaults.json");
    let mkt = lending["markets"].as_array().into_iter().flatten().find(|x| x["token"] == JUP).cloned().unwrap_or(Value::Null);
    let jl = lending["ftokens"].as_array().into_iter().flatten().find(|x| x["asset"] == JUP).cloned();
    let col_vaults: Vec<Value> = vaults["vaults"].as_array().into_iter().flatten()
        .filter(|v| v["collateral"]["tokens"].as_array().is_some_and(|t| t.iter().any(|x| x == JUP)) && v["collateral"]["smart"] != true)
        .map(|v| json!({ "id": v["id"], "label": format!("{} / {}", v["collateral"]["label"].as_str().unwrap_or(""), v["debt"]["label"].as_str().unwrap_or("")),
                         "collateral": v["collateral"]["amount"], "debt_usd": v["debt"]["usd"], "positions": v["positions"] }))
        .collect();
    let lend = json!({
        "supplied": mkt["total_supply"], "borrowed": mkt["total_borrow"], "supply_apr_pct": mkt["supply_apr_pct"], "borrow_apr_pct": mkt["borrow_apr_pct"],
        "utilization_pct": mkt["utilization_pct"], "jltoken": jl.map(|f| json!({ "symbol": f["symbol"], "assets": f["total_assets"] })),
        "vault_collateral": col_vaults.iter().map(|v| num(&v["collateral"])).sum::<f64>(), "vaults": col_vaults,
    });

    // Jupiter quotes: buy JUP with USDC, sell JUP for USDC.
    let mut quotes = Vec::new();
    for size in [1e3, 1e4, 5e4, 1e5, 2.5e5, 5e5, 1e6, 2.5e6] {
        for side in ["buy", "sell"] {
            let (inp, outp, amount) = if side == "buy" { (USDC, JUP, size * 1e6) } else { (JUP, USDC, size / price * 1e6) };
            let url = format!("https://lite-api.jup.ag/swap/v1/quote?inputMint={inp}&outputMint={outp}&amount={:.0}&slippageBps=50", amount);
            let Ok(q) = get(http, &url).await else { continue };
            let out_amt = num(&q["outAmount"]) / 1e6;
            let (src, dest) = if side == "buy" { (size, out_amt * price) } else { (size, out_amt) };
            let mut route: Vec<String> = Vec::new();
            for r in q["routePlan"].as_array().into_iter().flatten() {
                if let Some(l) = r["swapInfo"]["label"].as_str() {
                    if !route.iter().any(|x| x == l) {
                        route.push(l.to_owned());
                    }
                }
            }
            quotes.push(json!({ "size_usd": size, "side": side, "src_usd": src, "dest_usd": dest, "impact_pct": (1.0 - dest / src) * 100.0, "route": route }));
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }

    // GeckoTerminal pools and their daily volume.
    let gt = get(http, &format!("https://api.geckoterminal.com/api/v2/networks/solana/tokens/{JUP}/pools?page=1")).await?;
    let mut pools = Vec::new();
    for p in gt["data"].as_array().into_iter().flatten() {
        let a = &p["attributes"];
        let tvl = num(&a["reserve_in_usd"]);
        if tvl < 1000.0 {
            continue;
        }
        let addr = a["address"].as_str().unwrap_or_default();
        tokio::time::sleep(Duration::from_millis(2200)).await; // 30 calls a minute
        let ohlcv = get(http, &format!("https://api.geckoterminal.com/api/v2/networks/solana/pools/{addr}/ohlcv/day?limit=90")).await.unwrap_or(Value::Null);
        let mut daily: Vec<Value> = ohlcv["data"]["attributes"]["ohlcv_list"].as_array().into_iter().flatten()
            .filter_map(|r| Some(json!([r[0].as_i64()?, r[5].as_f64()?]))).collect();
        daily.sort_by_key(|r| r[0].as_i64().unwrap_or(0));
        pools.push(json!({
            "network": "Solana", "dex": p["relationships"]["dex"]["data"]["id"], "name": a["name"], "address": addr,
            "fee_pct": a["pool_fee_percentage"].as_str().and_then(|s| s.parse::<f64>().ok()), "tvl_usd": tvl,
            "volume_24h_usd": num(&a["volume_usd"]["h24"]), "volume_daily": daily,
        }));
    }
    pools.sort_by(|a, b| num(&b["tvl_usd"]).total_cmp(&num(&a["tvl_usd"])));

    let file = json!({
        "generated_at": now, "chain_id": "solana", "kind": "jup", "token": JUP, "price_usd": price,
        "price_history": history.iter().map(|p| json!([p.0, p.1])).collect::<Vec<_>>(),
        "supply": supply, "lend": lend, "quotes": quotes, "pools": pools,
        "notes": [
            "Price: DefiLlama daily prices. Supply, market cap and FDV: CoinGecko.",
            "JUP is the token of Jupiter as a whole, not of Jupiter Lend alone: its value is not backed by Jupiter Lend revenue.",
            "Quotes: Jupiter aggregator routes between JUP and USDC at the snapshot, impact = 1 − USD out / USD in at the current price.",
            "Pools: GeckoTerminal, pools above $1K of TVL, with their daily volume.",
        ],
    });
    std::fs::write(dir.join("token.json"), serde_json::to_vec(&file)?)?;
    eprintln!("token.json: {} prices, {} quotes, {} pools", history.len(), file["quotes"].as_array().map_or(0, Vec::len), file["pools"].as_array().map_or(0, Vec::len));
    Ok(())
}
