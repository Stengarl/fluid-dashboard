//! Jupiter Lend DEX (Lend DEX, the Solana port of the Fluid DEX) for `sol-build`: `dex.json` and `dex-history.json`
//! in the shapes of the EVM collector.
//!
//! Pool state comes from the Dex accounts (prices with 1e15 precision, token1 per token0 in whole tokens; range
//! and threshold percents in millionths; fee in millionths, 50 = 0.005%; revenue cut in %). Real reserves are the
//! pool's Liquidity positions (supply for collateral, borrow for debt). Imaginary reserves follow the concentrated
//! liquidity of the range: (x + L/√pu)(y + L·√pl) = L², solved for L from the two real reserves.
//!
//! History: `LogSwap` (amounts in the tokens' decimals) and `LogSwapInfo` (the fee actually paid, in the input
//! token) per UTC day over the scanned window, `LogArbitrage` counted as arbitrages. Daily USD prices come from
//! `prices.json`.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use anyhow::Result;
use serde_json::{Map, Value, json};

use super::build::{Market, Tokens, num, read_events};
use super::liquidations::Prices;

const DAY: i64 = 86400;
const PX: f64 = 1e15;
const NORM: f64 = 1e9;

/// Imaginary reserves of a concentrated range [pl, pu] holding real reserves (x, y).
pub fn imaginary(x: f64, y: f64, pl: f64, pu: f64) -> [f64; 2] {
    if pl <= 0.0 || pu <= pl {
        return [x, y];
    }
    let (sl, su) = (pl.sqrt(), pu.sqrt());
    let a = 1.0 - sl / su;
    let b = -(x * sl + y / su);
    let c = -x * y;
    let l = (-b + (b * b - 4.0 * a * c).max(0.0).sqrt()) / (2.0 * a);
    [x + l / su, y + l * sl]
}

pub fn build(dir: &Path, acc: &Value, tok: &Tokens, mk: &[Market], vaults: &Value) -> Result<(Value, Value)> {
    let px = Prices::load(dir);
    let mkm: HashMap<&str, &Market> = mk.iter().map(|m| (m.mint.as_str(), m)).collect();
    let state = super::build::read_json(&dir.join("events"), "state.json").unwrap_or(Value::Null);
    let generated_at = acc["generated_at"].as_i64().unwrap_or_else(super::build::now);

    // Liquidity positions of each pool, per token.
    let mut sup: HashMap<(String, String), &Value> = HashMap::new();
    let mut bor: HashMap<(String, String), &Value> = HashMap::new();
    for (list, out) in [("UserSupplyPosition", &mut sup), ("UserBorrowPosition", &mut bor)] {
        for p in acc["liquidity"][list].as_array().into_iter().flatten() {
            if let (Some(a), Some(m)) = (p["protocol"].as_str(), p["mint"].as_str()) {
                out.insert((a.to_owned(), m.to_owned()), p);
            }
        }
    }
    let amount = |p: Option<&&Value>, field: &str, mint: &str, borrow: bool| -> f64 {
        let (Some(p), Some(m)) = (p, mkm.get(mint)) else { return 0.0 };
        let ex = if num(&p["with_interest"]) > 0.0 { if borrow { m.b_ex } else { m.s_ex } } else { 1.0 };
        num(&p[field]) * ex / 10f64.powi(m.dec)
    };

    // Vault sides that hold the pool's shares.
    let cfgs: HashMap<i64, &Value> = acc["vaults"]["VaultConfig"].as_array().into_iter().flatten().filter_map(|c| Some((c["vault_id"].as_i64()?, c))).collect();
    let mut on_dex: HashMap<String, Vec<Value>> = HashMap::new();
    for v in vaults["vaults"].as_array().into_iter().flatten() {
        let Some(c) = v["id"].as_i64().and_then(|i| cfgs.get(&i)) else { continue };
        for (side, key, other) in [("col", "supply_token", &v["debt"]), ("debt", "borrow_token", &v["collateral"])] {
            let s = if side == "col" { &v["collateral"] } else { &v["debt"] };
            if s["smart"] != true {
                continue;
            }
            let dex = c[key].as_str().unwrap_or_default().to_owned();
            on_dex.entry(dex).or_default().push(json!({ "id": v["id"], "address": v["address"], "vault_type": v["vault_type"], "side": side,
                                                       "shares": s["amount"], "share_pct": null, "other": other["label"] }));
        }
    }

    // Swaps per pool and day, and fees over the last 7 days for the trading APR.
    let ev = read_events(dir, &["dex"], |v| v["p"] == "dex" && matches!(v["n"].as_str(), Some("LogSwap" | "LogSwapInfo" | "LogArbitrage")));
    let dex_by_id: HashMap<i64, &Value> = acc["dex"]["Dex"].as_array().into_iter().flatten().filter_map(|d| Some((d["dex_id"].as_i64()?, d))).collect();
    let mut days: BTreeMap<i64, BTreeMap<String, [f64; 6]>> = BTreeMap::new(); // swaps, in0, in1, arbs, fee0, fee1
    let mut fees7: HashMap<String, f64> = HashMap::new();
    let t7 = generated_at - 7 * DAY;
    for e in &ev {
        let Some(d) = e["d"]["dex_id"].as_i64().and_then(|i| dex_by_id.get(&i)) else { continue };
        let addr = d["_pubkey"].as_str().unwrap_or_default().to_owned();
        let t = e["t"].as_i64().unwrap_or(0);
        let x = days.entry(t.div_euclid(DAY)).or_default().entry(addr.clone()).or_default();
        let (t0, t1) = (d["token_0"].as_str().unwrap_or_default(), d["token_1"].as_str().unwrap_or_default());
        let zero_to_one = e["d"]["swap_0_to_1"] == true;
        let (mint_in, slot) = if zero_to_one { (t0, 1usize) } else { (t1, 2usize) };
        let scale = 10f64.powi(tok.decimals(mint_in));
        match e["n"].as_str() {
            Some("LogSwap") => {
                x[0] += 1.0;
                x[slot] += num(&e["d"]["amount_in"]) / scale;
            }
            Some("LogSwapInfo") => {
                let fee = num(&e["d"]["fee_amount_in"]) / scale;
                x[3 + slot] += fee;
                if t >= t7 {
                    *fees7.entry(addr).or_default() += fee * px.at(mint_in, t).or_else(|| tok.price(mint_in)).unwrap_or(0.0);
                }
            }
            _ => x[3] += 1.0,
        }
    }

    let mut dexes = Vec::new();
    let mut dex_tokens = Map::new();
    let mut used: Vec<String> = Vec::new();
    let mut list: Vec<&Value> = acc["dex"]["Dex"].as_array().into_iter().flatten().collect();
    list.sort_by_key(|d| d["dex_id"].as_i64().unwrap_or(0));
    for d in list {
        let addr = d["_pubkey"].as_str().unwrap_or_default().to_owned();
        let t = [d["token_0"].as_str().unwrap_or_default().to_owned(), d["token_1"].as_str().unwrap_or_default().to_owned()];
        for x in &t {
            if !used.contains(x) {
                used.push(x.clone());
            }
        }
        dex_tokens.insert(addr.clone(), json!([t[0], t[1]]));
        let tinfo = |m: &str| { let i = tok.get(m); json!({ "address": m, "symbol": i["symbol"], "decimals": i["decimals"], "price_usd": i["price_usd"], "logo_url": i["logo_url"] }) };
        let center = num(&d["center_price"]) / PX;
        let price = num(&d["last_stored_price"]) / PX;
        let (up, lp) = (num(&d["upper_percent"]) / 1e6, num(&d["lower_percent"]) / 1e6);
        let upper = if up < 1.0 { center / (1.0 - up) } else { center };
        let lower = center * (1.0 - lp);
        let market = match (tok.price(&t[0]), tok.price(&t[1])) { (Some(a), Some(b)) if b > 0.0 => Some(a / b), _ => None };

        let real: Vec<f64> = (0..2).map(|i| amount(sup.get(&(addr.clone(), t[i].clone())), "amount", &t[i], false)).collect();
        let debt: Vec<f64> = (0..2).map(|i| amount(bor.get(&(addr.clone(), t[i].clone())), "amount", &t[i], true)).collect();
        let (ss, bs) = (num(&d["total_supply_shares"]) / NORM, num(&d["total_borrow_shares"]) / NORM);
        let col_im = imaginary(real[0], real[1], lower, upper);
        let debt_im = imaginary(debt[0], debt[1], lower, upper);
        let per = |v: &[f64], s: f64| if s > 0.0 { json!([v[0] / s, v[1] / s]) } else { json!([0.0, 0.0]) };

        let liquidity: Vec<Value> = (0..2).map(|i| {
            let m = mkm.get(t[i].as_str());
            let (b_apr, s_apr) = m.map(|m| m.aprs()).unwrap_or((0.0, 0.0));
            let (ms, mb) = m.map(|m| (m.supply, m.borrow)).unwrap_or((0.0, 0.0));
            let util = if ms > 0.0 { mb / ms * 100.0 } else { 0.0 };
            let max_util = m.map(|m| num(&m.reserve["max_utilization"]) / 100.0).unwrap_or(100.0);
            let sp = sup.get(&(addr.clone(), t[i].clone()));
            let bp = bor.get(&(addr.clone(), t[i].clone()));
            let wl = amount(sp, "withdrawal_limit", &t[i], false);
            let bl = amount(bp, "debt_ceiling", &t[i], true);
            let avail = (ms * max_util / 100.0 - mb).max(0.0);
            let lim_pct = num(&d[if i == 0 { "token_0_max_utilization" } else { "token_1_max_utilization" }]) / 10.0;
            json!({
                "supply_apr_pct": (s_apr * 100.0).round() / 100.0, "borrow_apr_pct": (b_apr * 100.0).round() / 100.0,
                "utilization_pct": (util * 100.0).round() / 100.0, "max_utilization_pct": max_util,
                "market_supply": ms, "market_borrow": mb, "dex_supply": real[i], "withdrawal_limit": wl,
                "withdrawable": (real[i] - wl).max(0.0).min(avail.max(0.0) + (ms - mb).max(0.0)),
                "dex_borrow": debt[i], "borrow_limit": bl, "max_borrow_limit": amount(bp, "max_debt_ceiling", &t[i], true),
                "borrowable": (bl - debt[i]).max(0.0).min(avail),
                "expand_pct": num(&sp.map(|p| p["expand_pct"].clone()).unwrap_or(Value::Null)) / 100.0,
                "expand_duration_s": num(&sp.map(|p| p["expand_duration"].clone()).unwrap_or(Value::Null)),
                "utilization_limit_pct": lim_pct,
                "withdrawable_until_utilization_limit": (ms - mb / (lim_pct.max(1.0) / 100.0)).max(0.0),
                "borrowable_until_utilization_limit": (ms * lim_pct / 100.0 - mb).max(0.0),
            })
        }).collect();

        let tvl: f64 = (0..2).map(|i| (real[i] - debt[i]).max(0.0) * tok.price(&t[i]).unwrap_or(0.0)).sum();
        let trading_apr = (tvl > 0.0).then(|| fees7.get(&addr).copied().unwrap_or(0.0) * (1.0 - num(&d["revenue_cut"]) / 100.0) / tvl * 365.0 / 7.0 * 100.0);
        let mut vs = on_dex.remove(&addr).unwrap_or_default();
        for v in vs.iter_mut() {
            let total = if v["side"] == "col" { ss } else { bs };
            v["share_pct"] = json!(if total > 0.0 { num(&v["shares"]) / total * 100.0 } else { 0.0 });
        }
        let active = |k: &str| num(&d[k]) > 0.0;
        dexes.push(json!({
            "id": d["dex_id"], "address": addr, "listed_in_api": true, "token0": tinfo(&t[0]), "token1": tinfo(&t[1]),
            "smart_col_enabled": active("is_smart_collateral_enabled"), "smart_debt_enabled": active("is_smart_debt_enabled"),
            "paused": active("swap_and_arbitrage_paused"), "hook": null,
            "fee_pct": num(&d["fee"]) / 1e4, "revenue_cut_pct": num(&d["revenue_cut"]),
            "price": price, "last_to_last_price": num(&d["last_to_last_stored_price"]) / PX, "center_price": center,
            "upper_price": upper, "lower_price": lower, "geometric_mean": (upper * lower).sqrt(), "market_price": market,
            "last_update": num(&d["last_update_timestamp"]) as i64,
            "upper_range_pct": up * 100.0, "lower_range_pct": lp * 100.0,
            "upper_threshold_pct": num(&d["upper_shift_threshold_percent"]) / 1e4, "lower_threshold_pct": num(&d["lower_shift_threshold_percent"]) / 1e4,
            "shifting_time_s": num(&d["shifting_time"]) as i64,
            "center_price_address": d["center_price_address"].as_str().filter(|a| !a.starts_with("1111111111")),
            "min_center_price": num(&d["min_center_price"]) / PX, "max_center_price": num(&d["max_center_price"]) / PX,
            "shifts": { "range": null, "threshold": null, "center_price": null },
            "col": { "real": real, "imaginary": col_im, "total_shares": ss, "max_shares": num(&d["max_supply_shares"]) / NORM, "per_share": per(&real, ss) },
            "debt": { "debt": debt, "real": debt, "imaginary": debt_im, "total_shares": bs, "max_shares": num(&d["max_borrow_shares"]) / NORM, "per_share": per(&debt, bs) },
            "liquidity": liquidity, "trading_apr_pct": trading_apr, "vaults": vs,
        }));
    }

    let tokens: Map<String, Value> = used.iter().map(|m| {
        let i = tok.get(m);
        (m.clone(), json!({ "address": m, "symbol": i["symbol"], "decimals": i["decimals"], "price_usd": i["price_usd"], "logo_url": i["logo_url"] }))
    }).collect();
    let mut prices = Map::new();
    for m in &used {
        let mut pm = Map::new();
        for day in days.keys() {
            if let Some(p) = px.on(m, *day) {
                pm.insert(day.to_string(), json!(p));
            }
        }
        prices.insert(m.clone(), Value::Object(pm));
    }
    let days_out: Map<String, Value> = days.iter().map(|(d, per)| {
        (d.to_string(), Value::Object(per.iter().map(|(a, x)| (a.clone(), json!({ "swaps": x[0], "in0": x[1], "in1": x[2], "arbs": x[3], "fee0": x[4], "fee1": x[5] }))).collect()))
    }).collect();

    let block = state["dex"]["newest_slot"].as_i64().unwrap_or(0);
    let dex = json!({
        "generated_at": generated_at, "chain_id": "solana", "block": block, "block_timestamp": generated_at, "dexes": dexes,
        "notes": [
            "Reserves, prices and limits: the Dex accounts of the Lend DEX program and the pools' Liquidity positions (every pool; there is no DEX endpoint in the Jupiter API).",
            "Imaginary reserves are rebuilt from the real reserves and the price range (concentrated liquidity), so depth is an estimate.",
            "Trading APR: fees paid in the last 7 days (LogSwapInfo), minus the revenue cut, over the pool's net value, annualised.",
            "Volume: LogSwap events (amount sold into the pool), per UTC day, over the scanned window, valued with DefiLlama daily prices. Solana truncates the logs of some long transactions, so a share of the swaps is missing.",
        ],
    });
    let hist = json!({ "version": 3, "chain_id": "solana", "scanned_to_block": block, "dex_tokens": dex_tokens, "tokens": tokens, "days": days_out, "prices": prices });
    Ok((dex, hist))
}
