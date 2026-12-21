//! Jupiter Lend liquidations for `sol-build`: `liquidations.json` in the shape of the EVM collector.
//!
//! Events: a vault `LogLiquidate` (collateral and debt amounts in the tokens' decimals, 9 for DEX shares, and the
//! signer) has no vault id; the `LogLiquidateInfo` logged before it in the same instruction carries it. `LogAbsorb`
//! moves bad debt into the vault. Amounts are valued with DefiLlama hourly prices (`prices.json`), else the daily or
//! the current price. Open positions, ticks and branches come from `vaults::build`.

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use serde_json::{Map, Value, json};

use super::build::{num, read_events, read_json};

const DAY: i64 = 86400;

/// Daily prices of `prices.json`, with the current price as fallback.
pub struct Prices(HashMap<String, Map<String, Value>>, HashMap<String, Map<String, Value>>);

impl Prices {
    pub fn load(dir: &Path) -> Self {
        let v = read_json(dir, "prices.json").unwrap_or(Value::Null);
        let maps = |k: &str| v[k].as_object().map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_object()?.clone()))).collect()).unwrap_or_default();
        Self(maps("prices"), maps("hourly"))
    }
    /// Price of `mint` at unix time `t`: interpolated between the hourly points around it, else the day's price.
    pub fn at(&self, mint: &str, t: i64) -> Option<f64> {
        if let Some(h) = self.1.get(mint) {
            let (h0, f) = (t.div_euclid(3600), t.rem_euclid(3600) as f64 / 3600.0);
            let get = |x: i64| h.get(&x.to_string()).and_then(Value::as_f64);
            match (get(h0), get(h0 + 1)) {
                (Some(a), Some(b)) => return Some(a + (b - a) * f),
                (Some(a), None) | (None, Some(a)) => return Some(a),
                _ => {}
            }
        }
        self.on(mint, t.div_euclid(DAY))
    }
    /// Price of `mint` on day `day` (unix / 86400): that day, else the closest earlier day within a week.
    pub fn on(&self, mint: &str, day: i64) -> Option<f64> {
        let m = self.0.get(mint)?;
        (0..8).find_map(|i| m.get(&(day - i).to_string()).and_then(Value::as_f64))
    }
}

/// USD value of one unit of a vault side on `day`: token price, or the token amounts of one DEX share × prices.
fn unit_at(side: &Value, px: &Prices, t: i64) -> Option<f64> {
    let tokens: Vec<&str> = side["tokens"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    match side["per_share"].as_array() {
        Some(per) if side["smart"] == true => {
            let mut s = 0.0;
            for (i, tok) in tokens.iter().enumerate() {
                s += num(&per[i]) * px.at(tok, t)?;
            }
            Some(s)
        }
        _ => tokens.first().and_then(|tok| px.at(tok, t)),
    }
    .or_else(|| side["unit_usd"].as_f64())
}

pub fn build(dir: &Path, vaults: &Value, extra: &Value) -> Result<Value> {
    let px = Prices::load(dir);
    let by_id: HashMap<i64, &Value> = vaults["vaults"].as_array().into_iter().flatten().filter_map(|v| Some((v["id"].as_i64()?, v))).collect();
    let tokens = &vaults["tokens"];
    let dec = |side: &Value| -> i32 {
        if side["smart"] == true { 9 } else { side["tokens"][0].as_str().and_then(|t| tokens[t]["decimals"].as_i64()).unwrap_or(9) as i32 }
    };

    let ev = read_events(dir, &["vaults"], |v| v["p"] == "vaults" && matches!(v["n"].as_str(), Some("LogLiquidate" | "LogLiquidateInfo" | "LogAbsorb")));
    let mut info: HashMap<(String, i64), Vec<(i64, i64)>> = HashMap::new();
    for e in ev.iter().filter(|e| e["n"] == "LogLiquidateInfo") {
        info.entry((e["s"].as_str().unwrap_or_default().to_owned(), e["ix"].as_i64().unwrap_or(0))).or_default().push((e["k"].as_i64().unwrap_or(0), e["d"]["vault_id"].as_i64().unwrap_or(-1)));
    }
    let vault_of = |e: &Value| -> Option<i64> {
        let list = info.get(&(e["s"].as_str().unwrap_or_default().to_owned(), e["ix"].as_i64().unwrap_or(0)))?;
        let k = e["k"].as_i64().unwrap_or(0);
        let mut l = list.clone();
        l.sort();
        l.iter().rev().find(|(kk, _)| *kk < k).or(l.first()).map(|x| x.1)
    };

    let mut events = Vec::new();
    let mut absorbs = Vec::new();
    for e in &ev {
        let is_liq = e["n"] == "LogLiquidate";
        if !is_liq && e["n"] != "LogAbsorb" {
            continue;
        }
        let vid = if is_liq { vault_of(e) } else { e["d"]["vault_id"].as_i64().or_else(|| vault_of(e)) };
        let Some(v) = vid.and_then(|id| by_id.get(&id)) else { continue };
        let (cs, ds) = (&v["collateral"], &v["debt"]);
        let t = e["t"].as_i64().unwrap_or(0);
        let col = num(&e["d"]["col_amount"]) / 10f64.powi(dec(cs));
        let debt = num(&e["d"]["debt_amount"]) / 10f64.powi(dec(ds));
        let (cu, du) = (unit_at(cs, &px, t), unit_at(ds, &px, t));
        let mut row = json!({
            "block": e["slot"], "ts": t, "tx": e["s"], "log_index": e["k"], "vault_id": v["id"],
            "col_amount": col, "debt_amount": debt, "col_usd": cu.map(|u| u * col), "debt_usd": du.map(|u| u * debt),
        });
        if is_liq {
            row["liquidator"] = e["d"]["signer"].clone();
            events.push(row);
        } else {
            absorbs.push(row);
        }
    }
    events.sort_by_key(|e| -e["ts"].as_i64().unwrap_or(0));
    absorbs.sort_by_key(|e| -e["ts"].as_i64().unwrap_or(0));

    let meta = &extra["meta"];
    let vault_rows: Vec<Value> = vaults["vaults"].as_array().into_iter().flatten().map(|v| {
        let m = &meta[v["id"].to_string()];
        json!({
            "id": v["id"], "address": v["address"], "vault_type": v["vault_type"],
            "collateral": { "label": v["collateral"]["label"], "tokens": v["collateral"]["tokens"], "smart": v["collateral"]["smart"], "per_share": v["collateral"]["per_share"], "unit_usd": v["collateral"]["unit_usd"] },
            "debt": { "label": v["debt"]["label"], "tokens": v["debt"]["tokens"], "smart": v["debt"]["smart"], "per_share": v["debt"]["per_share"], "unit_usd": v["debt"]["unit_usd"] },
            "collateral_factor_pct": v["collateral_factor_pct"], "liquidation_threshold_pct": v["liquidation_threshold_pct"],
            "liquidation_max_limit_pct": v["liquidation_max_limit_pct"], "liquidation_penalty_pct": v["liquidation_penalty_pct"],
            "withdrawal_gap_pct": v["withdrawal_gap_pct"], "borrow_fee_pct": v["borrow_fee_pct"], "listed": v["listed"],
            "total_positions": v["positions"], "total_collateral_usd": v["collateral"]["usd"], "total_debt_usd": v["debt"]["usd"],
            "oracle": v["oracle"], "oracle_description": v["oracle_description"],
            "oracle_price_operate": v["oracle_price_operate"].as_f64().or(v["market_price"].as_f64()).unwrap_or(0.0),
            "oracle_price_liquidate": v["oracle_price_liquidate"].as_f64().or(v["market_price"].as_f64()).unwrap_or(0.0),
            "absorbed_col": m["absorbed_col"], "absorbed_debt": m["absorbed_debt"],
            "absorbed_col_usd": v["absorbed_col_usd"], "absorbed_debt_usd": v["absorbed_debt_usd"],
            "top_tick": m["top_tick"], "current_branch": m["current_branch"], "total_branches": m["total_branches"],
        })
    }).collect();

    let toks: Map<String, Value> = tokens.as_object().map(|m| m.iter().map(|(k, t)| (k.clone(), json!({
        "address": t["address"], "symbol": t["symbol"], "decimals": t["decimals"], "price_usd": t["price_usd"], "logo_url": t["logo_url"] })))
        .collect()).unwrap_or_default();
    Ok(json!({
        "generated_at": vaults["generated_at"], "chain_id": "solana", "block": vaults["block"], "scanned_to_block": vaults["block"],
        "tokens": toks, "vaults": vault_rows, "events": events, "absorbs": absorbs, "absorbs_scanned_to_block": vaults["block"],
        "positions": extra["positions"], "ticks": extra["ticks"], "branches": extra["branches"],
        "notes": [
            "Liquidation counts are LogLiquidate events: one liquidate instruction can liquidate every position at the liquidated ticks.",
            "Only the last 90 days of vault events are scanned on Jupiter Lend, so counts and volumes cover that window.",
            "Amounts are valued with DefiLlama hourly prices interpolated to the event time (daily, then current price where DefiLlama has none). In fast moves the price inside the hour can differ, so bonuses are approximate. Smart vault amounts (DEX shares) use the current token composition of a share.",
            "Liquidator bonus = collateral value received − debt value repaid, in USD at the event time.",
            "Liquidation delays are not measured on Jupiter Lend.",
        ],
    }))
}
