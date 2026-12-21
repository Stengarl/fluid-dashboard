//! `sol-build`: turns the Jupiter Lend sources of `<out>/solana/` into the files the dashboard pages read, with the
//! same shapes as the EVM collector (`lending.json`, `lending-history.json`, …). Run after `sol-accounts`,
//! `sol-snapshot`, `sol-llama` and `sol-events`; it makes no network call.
//!
//! Units on Solana: exchange prices have 1e12 precision (as on EVM), rates and utilization are in 1e2 (465 = 4.65 %),
//! vault factors in 1e3 in the API (800 = 80 %) and 1e1 on-chain configs alike.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

const DAY: i64 = 86400;
const EX: f64 = 1e12;

pub fn num(v: &Value) -> f64 {
    v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_f64()).unwrap_or(0.0)
}

pub fn read_json(dir: &Path, name: &str) -> Result<Value> {
    let p = dir.join(name);
    serde_json::from_slice(&std::fs::read(&p).with_context(|| format!("{} missing", p.display()))?).with_context(|| format!("{} invalid", p.display()))
}

/// Events of the `.jsonl.gz` caches, filtered. A truncated last gzip member (scan stopped mid-write, or a file being
/// written) ends the read without error.
pub fn read_events(dir: &Path, files: &[&str], keep: impl Fn(&Value) -> bool) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for f in files {
        let Ok(file) = std::fs::File::open(dir.join("events").join(format!("{f}.jsonl.gz"))) else { continue };
        let r = BufReader::new(flate2::read::MultiGzDecoder::new(file));
        for line in r.lines() {
            let Ok(line) = line else { break };
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            if !keep(&v) {
                continue;
            }
            // the same transaction can be in several caches
            let key = format!("{}#{}", v["s"].as_str().unwrap_or_default(), v["k"]);
            if seen.insert(key) {
                out.push(v);
            }
        }
    }
    out
}

pub struct Tokens(HashMap<String, Value>);

impl Tokens {
    pub fn load(dir: &Path) -> Result<Self> {
        let t = read_json(dir, "tokens.json")?;
        Ok(Self(t["tokens"].as_object().cloned().unwrap_or_default().into_iter().collect()))
    }
    pub fn get(&self, mint: &str) -> Value {
        self.0.get(mint).cloned().unwrap_or_else(|| json!({ "address": mint, "symbol": &mint[..4.min(mint.len())], "decimals": 0, "price_usd": null, "logo_url": null }))
    }
    pub fn decimals(&self, mint: &str) -> i32 {
        self.0.get(mint).and_then(|t| t["decimals"].as_i64()).unwrap_or(0) as i32
    }
    pub fn price(&self, mint: &str) -> Option<f64> {
        self.0.get(mint).and_then(|t| t["price_usd"].as_f64())
    }
    pub fn symbol(&self, mint: &str) -> String {
        self.0.get(mint).and_then(|t| t["symbol"].as_str()).unwrap_or(&mint[..4.min(mint.len())]).to_owned()
    }
}

/// Piecewise-linear Liquidity rate model: borrow APR (1e2) at utilization `u` (1e2).
pub fn curve_points(rm: &Value) -> Vec<(f64, f64)> {
    let r0 = num(&rm["rate_at_zero"]);
    let (k1, r1) = (num(&rm["kink1_utilization"]), num(&rm["rate_at_kink1"]));
    let rmax = num(&rm["rate_at_max"]);
    if rm["version"].as_u64() == Some(2) {
        let (k2, r2) = (num(&rm["kink2_utilization"]), num(&rm["rate_at_kink2"]));
        vec![(0.0, r0), (k1, r1), (k2, r2), (10000.0, rmax)]
    } else {
        vec![(0.0, r0), (k1, r1), (10000.0, rmax)]
    }
}

pub fn curve_rate(pts: &[(f64, f64)], u: f64) -> f64 {
    let u = u.clamp(0.0, 10000.0);
    for w in pts.windows(2) {
        let ((x0, y0), (x1, y1)) = (w[0], w[1]);
        if u <= x1 {
            return if x1 > x0 { y0 + (y1 - y0) * (u - x0) / (x1 - x0) } else { y1 };
        }
    }
    pts.last().map_or(0.0, |p| p.1)
}

/// One Liquidity market from its TokenReserve, rate model and token metadata.
pub struct Market {
    pub mint: String,
    pub dec: i32,
    pub supply: f64,
    pub borrow: f64,
    pub supply_free: f64,
    pub borrow_free: f64,
    pub s_ex: f64,
    pub b_ex: f64,
    pub fee: f64,
    pub curve: Vec<(f64, f64)>,
    pub reserve: Value,
    pub rate_model: Value,
}

impl Market {
    /// Current Liquidity borrow and supply APR, %.
    pub fn aprs(&self) -> (f64, f64) {
        let b = num(&self.reserve["borrow_rate"]) / 1e4;
        let s = supply_apr(b, self.borrow - self.borrow_free, self.supply - self.supply_free, self.fee);
        (b * 100.0, s * 100.0)
    }
}

pub fn markets(acc: &Value, tok: &Tokens) -> Vec<Market> {
    let models: HashMap<&str, &Value> = acc["liquidity"]["RateModel"].as_array().into_iter().flatten().filter_map(|m| Some((m["mint"].as_str()?, m))).collect();
    let mut out = Vec::new();
    for r in acc["liquidity"]["TokenReserve"].as_array().into_iter().flatten() {
        let mint = r["mint"].as_str().unwrap_or_default().to_owned();
        let dec = tok.decimals(&mint);
        let scale = 10f64.powi(dec);
        let s_ex = num(&r["supply_exchange_price"]) / EX;
        let b_ex = num(&r["borrow_exchange_price"]) / EX;
        let supply_free = num(&r["total_supply_interest_free"]) / scale;
        let borrow_free = num(&r["total_borrow_interest_free"]) / scale;
        let supply = num(&r["total_supply_with_interest"]) * s_ex / scale + supply_free;
        let borrow = num(&r["total_borrow_with_interest"]) * b_ex / scale + borrow_free;
        let rm = models.get(mint.as_str()).map(|m| (*m).clone()).unwrap_or(Value::Null);
        out.push(Market {
            curve: if rm.is_null() { vec![(0.0, 0.0), (10000.0, 0.0)] } else { curve_points(&rm) },
            fee: num(&r["fee_on_interest"]) / 1e4,
            reserve: r.clone(),
            rate_model: rm,
            mint,
            dec,
            supply,
            borrow,
            supply_free,
            borrow_free,
            s_ex,
            b_ex,
        });
    }
    out
}

/// Supply APR (fraction) from the borrow APR (fraction): only with-interest amounts pay and earn.
fn supply_apr(borrow_apr: f64, borrow_wi: f64, supply_wi: f64, fee: f64) -> f64 {
    if supply_wi > 0.0 { borrow_apr * (borrow_wi / supply_wi).min(1.0) * (1.0 - fee) } else { 0.0 }
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

// ---------------------------------------------------------------------------------------------------------------
// lending.json

fn build_lending(dir: &Path, acc: &Value, earn: &Value, tok: &Tokens, mk: &[Market]) -> Result<Value> {
    let mut market_rows = Vec::new();
    for m in mk {
        let t = tok.get(&m.mint);
        let r = &m.reserve;
        let scale = 10f64.powi(m.dec);
        let borrow_apr = num(&r["borrow_rate"]) / 1e4;
        let s_wi = m.supply - m.supply_free;
        let b_wi = m.borrow - m.borrow_free;
        let balance = num(&r["vault_balance"]) / scale;
        let claims = num(&r["total_claim_amount"]) / scale;
        let revenue = balance + m.borrow - m.supply - claims;
        let curve: Vec<Value> = m.curve.iter().map(|(u, r)| json!({ "utilization_pct": u / 100.0, "rate_pct": r / 100.0 })).collect();
        market_rows.push(json!({
            "token": m.mint, "symbol": t["symbol"], "decimals": m.dec, "price_usd": t["price_usd"],
            "total_supply": m.supply, "total_borrow": m.borrow,
            "supply_interest_free": m.supply_free, "borrow_interest_free": m.borrow_free,
            "utilization_pct": if m.supply > 0.0 { (m.borrow / m.supply * 1e4).round() / 100.0 } else { 0.0 },
            "max_utilization_pct": num(&r["max_utilization"]) / 100.0,
            "supply_apr_pct": (supply_apr(borrow_apr, b_wi, s_wi, m.fee) * 1e4).round() / 100.0,
            "borrow_apr_pct": borrow_apr * 100.0,
            "fee_pct": m.fee * 100.0,
            "revenue": revenue.max(0.0),
            "rate_model_version": m.rate_model["version"],
            "rate_curve": curve,
            "last_update": num(&r["last_update_timestamp"]) as i64,
        }));
    }

    let lend_acc: Vec<&Value> = acc["lending"]["Lending"].as_array().into_iter().flatten().collect();
    let api: HashMap<&str, &Value> = earn["data"].as_array().into_iter().flatten().filter_map(|x| Some((x["address"].as_str()?, x))).collect();
    let mut ftokens = Vec::new();
    for l in &lend_acc {
        let addr = l["f_token_mint"].as_str().unwrap_or_default();
        let mint = l["mint"].as_str().unwrap_or_default();
        let at = tok.get(mint);
        let dec = num(&l["decimals"]) as i32;
        let scale = 10f64.powi(dec);
        let price = tok.price(mint);
        let sp = num(&l["token_exchange_price"]) / EX;
        let shares = num(&l["f_token_supply"]) / scale;
        let a = api.get(addr);
        let (assets, supply_apr, rewards_apr, rebal, withdrawal, symbol, name) = match a {
            Some(a) => {
                let ls = &a["liquiditySupplyData"];
                let w = json!({
                    "supply": num(&ls["supply"]) / scale,
                    "withdrawal_limit": num(&ls["withdrawalLimit"]) / scale,
                    "withdrawable_until_limit": num(&ls["withdrawableUntilLimit"]) / scale,
                    "withdrawable": num(&ls["withdrawable"]) / scale,
                    "base_withdrawal_limit": num(&ls["baseWithdrawalLimit"]) / scale,
                    "expand_pct": num(&ls["expandPercent"]) / 100.0,
                    "expand_duration_s": num(&ls["expandDuration"]),
                    "last_update": num(&ls["lastUpdateTimestamp"]),
                });
                (
                    num(&a["totalAssets"]) / scale,
                    num(&a["supplyRate"]) / 100.0,
                    num(&a["rewardsRate"]) / 100.0,
                    num(&a["rebalanceDifference"]) / scale,
                    w,
                    a["symbol"].as_str().unwrap_or_default().to_owned(),
                    a["name"].as_str().unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" "),
                )
            }
            None => {
                // hidden by the API: rebuild from the accounts and the market behind it
                let m = mk.iter().find(|m| m.mint == mint);
                let sapr = m.map_or(0.0, |m| supply_apr(num(&m.reserve["borrow_rate"]) / 1e4, m.borrow - m.borrow_free, m.supply - m.supply_free, m.fee) * 100.0);
                let assets = shares * sp;
                let w = json!({ "supply": assets, "withdrawal_limit": 0.0, "withdrawable_until_limit": assets, "withdrawable": assets.min(m.map_or(0.0, |m| m.supply - m.borrow)),
                                "base_withdrawal_limit": 0.0, "expand_pct": 0.0, "expand_duration_s": 0.0, "last_update": num(&l["last_update_timestamp"]) });
                (assets, sapr, 0.0, 0.0, w, format!("jl{}", tok.symbol(mint)), format!("jupiter lend {}", tok.symbol(mint)))
            }
        };
        ftokens.push(json!({
            "address": addr, "symbol": symbol, "name": name,
            "asset": { "address": mint, "symbol": at["symbol"], "decimals": dec, "price_usd": price, "logo_url": at["logo_url"] },
            "market": mint, "listed_in_api": a.is_some(),
            "total_assets": assets, "total_assets_usd": price.map(|p| assets * p),
            "total_shares": shares, "share_price": if shares > 0.0 { assets / shares } else { sp },
            "supply_apr_pct": supply_apr, "rewards_apr_pct": rewards_apr,
            "merkl_rewards": [], "rebalance_difference": rebal,
            "withdrawal": withdrawal, "rewards_model": null,
        }));
    }
    ftokens.sort_by(|a, b| num(&b["total_assets_usd"]).partial_cmp(&num(&a["total_assets_usd"])).unwrap_or(std::cmp::Ordering::Equal));
    let slot = read_json(dir, "events/state.json").ok().and_then(|s| s["vaults"]["newest_slot"].as_u64()).unwrap_or(0);
    Ok(json!({
        "generated_at": now(), "chain_id": "solana", "block": slot, "block_timestamp": acc["generated_at"],
        "ftokens": ftokens, "markets": market_rows,
    }))
}

// ---------------------------------------------------------------------------------------------------------------
// lending-history.json

/// Daily `{ day → { SYMBOL → amount } }` and `{ day → { SYMBOL → usd } }` of a DefiLlama series (last point of a day).
fn llama_days(series: &Value) -> (BTreeMap<i64, Map<String, Value>>, BTreeMap<i64, Map<String, Value>>) {
    let (mut amt, mut usd) = (BTreeMap::new(), BTreeMap::new());
    for p in series.as_array().into_iter().flatten() {
        let d = p["t"].as_i64().unwrap_or(0).div_euclid(DAY) * DAY;
        if let Some(a) = p["amt"].as_object() {
            amt.insert(d, a.clone());
        }
        if let Some(u) = p["usd"].as_object() {
            usd.insert(d, u.clone());
        }
    }
    (amt, usd)
}

fn build_lending_history(dir: &Path, acc: &Value, lending: &Value, tok: &Tokens, mk: &[Market]) -> Result<Value> {
    let llama = read_json(dir, "llama.json")?;
    let (held_amt, held_usd) = llama_days(&llama["supplied"]);
    let (bor_amt, _) = llama_days(&llama["borrowed"]);
    let today = now().div_euclid(DAY) * DAY;
    let days: Vec<i64> = held_amt.keys().copied().filter(|d| *d <= today).collect();

    // DefiLlama keys tokens by symbol: map each market to its symbol, the largest market wins a shared symbol
    let mut by_sym: HashMap<String, (usize, f64)> = HashMap::new();
    for (i, m) in mk.iter().enumerate() {
        let sym = tok.symbol(&m.mint).to_uppercase();
        let usd = m.supply * tok.price(&m.mint).unwrap_or(0.0);
        if by_sym.get(&sym).is_none_or(|(_, u)| usd > *u) {
            by_sym.insert(sym, (i, usd));
        }
    }
    let sym_of: HashMap<usize, String> = by_sym.into_iter().map(|(s, (i, _))| (i, s)).collect();

    // observed exchange prices: last Liquidity LogOperate of each token and day (scanned window)
    let ev = read_events(dir, &["vaults", "dex", "revenue", "rebalance"], |v| v["p"] == "liquidity" && v["n"] == "LogOperate");
    let mut seen: HashMap<(String, i64), (i64, f64, f64)> = HashMap::new();
    for e in &ev {
        let t = e["t"].as_i64().unwrap_or(0);
        let d = t.div_euclid(DAY) * DAY;
        let token = e["d"]["token"].as_str().unwrap_or_default().to_owned();
        let s = num(&e["d"]["supply_exchange_price"]) / EX;
        let b = num(&e["d"]["borrow_exchange_price"]) / EX;
        if s <= 0.0 || b <= 0.0 {
            continue;
        }
        let k = (token, d);
        if seen.get(&k).is_none_or(|(t0, _, _)| t > *t0) {
            seen.insert(k, (t, s, b));
        }
    }

    // per market: amounts per day, exchange prices walked backwards from today
    let mut m_rows: HashMap<usize, BTreeMap<i64, [f64; 6]>> = HashMap::new();
    let mut prices: HashMap<String, BTreeMap<i64, f64>> = HashMap::new();
    for (i, m) in mk.iter().enumerate() {
        let Some(sym) = sym_of.get(&i) else { continue };
        // 1. amounts per day and the pure model chain of exchange prices, walked back from today
        let mut daily: Vec<(i64, f64, f64, f64, f64)> = Vec::new(); // (day, supply, borrow, model s_ex, model b_ex)
        let (mut s_ex, mut b_ex) = (m.s_ex, m.b_ex);
        let mut next_util: Option<f64> = None;
        for &d in days.iter().rev() {
            let held = held_amt.get(&d).and_then(|a| a.get(sym)).map(num);
            let bor = bor_amt.get(&d).and_then(|a| a.get(sym)).map(num).unwrap_or(0.0);
            let Some(held) = held else { continue };
            let supply = held + bor;
            if supply <= 0.0 {
                continue;
            }
            if let Some(u_next) = next_util {
                // undo one day of interest at the next day's rates (model rates at its utilization)
                let b_apr = curve_rate(&m.curve, u_next) / 1e4;
                let s_apr = b_apr * (u_next / 1e4) * (1.0 - m.fee);
                b_ex /= 1.0 + b_apr / 365.0;
                s_ex /= 1.0 + s_apr / 365.0;
            }
            next_util = Some((bor / supply * 1e4).min(1e4));
            daily.push((d, supply, bor, s_ex, b_ex));
            if let Some(u) = held_usd.get(&d).and_then(|a| a.get(sym)).map(num) {
                if held > 0.0 && u > 0.0 {
                    prices.entry(m.mint.clone()).or_default().insert(d, u / held);
                }
            }
        }
        // 2. anchors: observed / model at days with events (today = 1); the log of that correction is interpolated
        //    linearly between anchors and held flat before the first one, so the series is smooth and exact on anchors
        let mut anchors: Vec<(i64, f64, f64)> = vec![(i64::MAX, 0.0, 0.0)];
        for &(d, _, _, ms, mb) in &daily {
            if let Some(&(_, s, b)) = seen.get(&(m.mint.clone(), d)) {
                anchors.push((d, (s / ms).ln(), (b / mb).ln()));
            }
        }
        anchors.sort_by_key(|a| a.0);
        let corr = |d: i64| -> (f64, f64) {
            let j = anchors.partition_point(|a| a.0 <= d);
            if j == 0 {
                return (anchors[0].1, anchors[0].2);
            }
            let a = anchors[j - 1];
            if a.0 == d || j == anchors.len() {
                return (a.1, a.2);
            }
            let b = anchors[j];
            if b.0 == i64::MAX {
                // between the last anchor and today: fade to 0 at today
                let w = (d - a.0) as f64 / (today - a.0).max(1) as f64;
                return (a.1 * (1.0 - w), a.2 * (1.0 - w));
            }
            let w = (d - a.0) as f64 / (b.0 - a.0) as f64;
            (a.1 + (b.1 - a.1) * w, a.2 + (b.2 - a.2) * w)
        };
        let mut rows = BTreeMap::new();
        for &(d, supply, bor, ms, mb) in &daily {
            let (cs, cb) = corr(d);
            let (s_ex, b_ex) = (ms * cs.exp(), mb * cb.exp());
            rows.insert(d, [supply / s_ex, 0.0, bor / b_ex, 0.0, s_ex, b_ex]);
        }
        m_rows.insert(i, rows);
    }

    // jlTokens: assets from the DefiLlama Earn pools, share price walked back with the pool APY
    let pools = llama["pools"].as_array().cloned().unwrap_or_default();
    let mut ft_meta = Map::new();
    let mut ft_rows: HashMap<String, BTreeMap<i64, [Value; 3]>> = HashMap::new();
    for f in lending["ftokens"].as_array().into_iter().flatten() {
        let addr = f["address"].as_str().unwrap_or_default().to_owned();
        let mint = f["market"].as_str().unwrap_or_default();
        ft_meta.insert(addr.clone(), json!([f["symbol"], f["asset"]["decimals"]]));
        let cur_usd = num(&f["total_assets_usd"]);
        let pool = pools
            .iter()
            .filter(|p| p["poolMeta"].as_str().is_some_and(|m| m.starts_with("Earn")) && p["underlyingTokens"].get(0).and_then(Value::as_str) == Some(mint))
            .min_by(|a, b| (num(&a["tvlUsd"]) - cur_usd).abs().partial_cmp(&(num(&b["tvlUsd"]) - cur_usd).abs()).unwrap_or(std::cmp::Ordering::Equal));
        let Some(pool) = pool else { continue };
        let chart: BTreeMap<i64, (f64, f64)> = pool["chart"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| (c[0].as_i64().unwrap_or(0).div_euclid(DAY) * DAY, (num(&c[1]), num(&c[2]) + num(&c[3]))))
            .collect();
        let cur_price = num(&f["asset"]["price_usd"]);
        let (Some(&first), Some(&last)) = (chart.keys().next(), chart.keys().next_back()) else { continue };
        // DefiLlama charts have holes (e.g. 2026-09-20 → 10-06 for the USDC pool): every day from the first point to
        // today gets a row, TVL interpolated linearly between known days, APY carried from the nearest later day
        let known: Vec<(i64, f64, f64)> = chart.iter().map(|(d, (t, a))| (*d, *t, *a)).collect();
        let at = |d: i64| -> (f64, f64) {
            let j = known.partition_point(|k| k.0 < d);
            if j < known.len() && known[j].0 == d {
                return (known[j].1, known[j].2);
            }
            if j == 0 {
                return (known[0].1, known[0].2);
            }
            if j == known.len() {
                let k = known[j - 1];
                return (k.1, k.2);
            }
            let (a, b) = (known[j - 1], known[j]);
            let w = (d - a.0) as f64 / (b.0 - a.0) as f64;
            (a.1 + (b.1 - a.1) * w, b.2)
        };
        let mut sp = num(&f["share_price"]);
        let mut next_apy: Option<f64> = None;
        let mut rows = BTreeMap::new();
        let mut d = today.min(last.max(today - DAY));
        while d >= first {
            let (tvl, apy) = at(d);
            if let Some(a) = next_apy {
                sp /= (1.0 + a / 100.0).powf(1.0 / 365.0);
            }
            next_apy = Some(apy);
            let price = prices.get(mint).and_then(|p| p.get(&d)).copied().unwrap_or(cur_price);
            if price > 0.0 && tvl > 0.0 {
                let assets = tvl / price;
                rows.insert(d, [json!(assets), json!(assets / sp), json!(price)]);
            }
            d -= DAY;
        }
        ft_rows.insert(addr, rows);
    }

    let m_tokens: Vec<String> = mk.iter().map(|m| m.mint.clone()).collect();
    let mut all_days: Vec<i64> = days.clone();
    for r in ft_rows.values() {
        all_days.extend(r.keys().copied());
    }
    all_days.sort();
    all_days.dedup();
    let points: Vec<Value> = all_days
        .iter()
        .map(|d| {
            let mut v = Map::new();
            for (addr, rows) in &ft_rows {
                if let Some(r) = rows.get(d) {
                    v.insert(addr.clone(), Value::Array(r.to_vec()));
                }
            }
            let mut m = Map::new();
            for (i, mkt) in mk.iter().enumerate() {
                if let Some(r) = m_rows.get(&i).and_then(|rows| rows.get(d)) {
                    m.insert(mkt.mint.clone(), json!(r));
                }
            }
            json!({ "block": 0, "ts": d, "v": v, "m": m })
        })
        .collect();
    let _ = acc;
    Ok(json!({ "chain_id": "solana", "sample_step": DAY, "ftokens": ft_meta, "m_tokens": m_tokens, "points": points,
               "source": "DefiLlama daily amounts and Earn pools; exchange prices from Liquidity LogOperate events where scanned, otherwise walked back with the rate model" }))
}

pub fn run(out: &Path, only: Option<&[String]>) -> Result<()> {
    let want = |page: &str| only.is_none_or(|o| o.iter().any(|x| x == page));
    let dir = out.join("solana");
    let acc = read_json(&dir, "accounts.json")?;
    let tok = Tokens::load(&dir)?;
    let mk = markets(&acc, &tok);

    if want("lending") {
        let earn = read_json(&dir, "api-earn.json")?;
        let lending = build_lending(&dir, &acc, &earn, &tok, &mk)?;
        std::fs::write(dir.join("lending.json"), serde_json::to_vec(&lending)?)?;
        eprintln!("lending.json: {} jlTokens, {} markets", lending["ftokens"].as_array().map_or(0, Vec::len), mk.len());
        // latest.json: the Summary only reads its market list (token, symbol, price).
        let latest = json!({ "generated_at": lending["block_timestamp"], "chain_id": "solana", "block": lending["block"],
                             "markets": lending["markets"], "ftokens": lending["ftokens"] });
        std::fs::write(dir.join("latest.json"), serde_json::to_vec(&latest)?)?;

        let hist = build_lending_history(&dir, &acc, &lending, &tok, &mk)?;
        std::fs::write(dir.join("lending-history.json"), serde_json::to_vec(&hist)?)?;
        eprintln!("lending-history.json: {} daily points", hist["points"].as_array().map_or(0, Vec::len));
    }
    if want("vaults") {
        let (vaults, flows, extra) = super::vaults::build(&dir, &acc, &tok, &mk)?;
        std::fs::write(dir.join("vaults.json"), serde_json::to_vec(&vaults)?)?;
        std::fs::write(dir.join("vaults-flows.json"), serde_json::to_vec(&flows)?)?;
        eprintln!("vaults.json: {} vaults, flows for {} vaults", vaults["vaults"].as_array().map_or(0, Vec::len), flows["days"].as_object().map_or(0, Map::len));
        let liq = super::liquidations::build(&dir, &vaults, &extra)?;
        std::fs::write(dir.join("liquidations.json"), serde_json::to_vec(&liq)?)?;
        eprintln!("liquidations.json: {} liquidations, {} absorbs, {} open positions", liq["events"].as_array().map_or(0, Vec::len), liq["absorbs"].as_array().map_or(0, Vec::len), liq["positions"].as_array().map_or(0, Vec::len));
    }
    if want("dex") {
        let vaults = read_json(&dir, "vaults.json")?;
        let (dex, hist) = super::dex::build(&dir, &acc, &tok, &mk, &vaults)?;
        std::fs::write(dir.join("dex.json"), serde_json::to_vec(&dex)?)?;
        std::fs::write(dir.join("dex-history.json"), serde_json::to_vec(&hist)?)?;
        eprintln!("dex.json: {} pools; dex-history.json: {} days", dex["dexes"].as_array().map_or(0, Vec::len), hist["days"].as_object().map_or(0, Map::len));
        let dp = super::dex_positions::build(&dir, &acc, &tok, &dex, &vaults)?;
        std::fs::write(dir.join("dex-positions.json"), serde_json::to_vec(&dp)?)?;
        eprintln!("dex-positions.json: {} samples, {} positions", dp["samples"].as_array().map_or(0, Vec::len), dp["positions"].as_array().map_or(0, Vec::len));
    }
    if want("financials") {
        let (vaults, lending) = (read_json(&dir, "vaults.json")?, read_json(&dir, "lending.json")?);
        let fin = super::financials::build(&dir, &acc, &tok, &mk, &vaults, &lending)?;
        std::fs::write(dir.join("financials.json"), serde_json::to_vec(&fin)?)?;
        eprintln!("financials.json: {} collects, {} rebalances, {} holdings", fin["collects"].as_array().map_or(0, Vec::len), fin["rebalances"].as_array().map_or(0, Vec::len), fin["holdings"].as_array().map_or(0, Vec::len));
    }
    Ok(())
}
