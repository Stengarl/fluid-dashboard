//! Jupiter Lend vaults for `sol-build`: `vaults.json` and `vaults-flows.json`, in the shapes the EVM collector writes
//! for the Vaults page.
//!
//! Sources: `accounts.json` (VaultConfig, VaultState, Liquidity positions, DEX pools), `positions.json` (Position,
//! Tick), `api-vaults.json` (oracle prices, limits and metadata of the vaults the Jupiter API lists) and the vault
//! events of `events/vaults.jsonl.gz`.
//!
//! Units: vault totals and positions are raw amounts normalized to 9 decimals (multiply by the vault exchange price
//! / 1e12, divide by 1e9); vault LogOperate amounts are in the token's own decimals (9 for DEX shares); Liquidity
//! positions are raw amounts in the token's decimals. A position's debt is `collateral × 1.0015^tick − dust debt`.
//! Rate magnifiers are additive on Solana: 110 adds 1.10 points to the Liquidity rate.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use anyhow::Result;
use serde_json::{Map, Value, json};

use super::build::{Market, Tokens, num, read_events, read_json};

const DAY: i64 = 86400;
const EX: f64 = 1e12;
const NORM: f64 = 1e9;

fn r2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// One DEX pool as a vault side: its two tokens and the token amounts behind one supply share and one borrow share.
struct Dex {
    tokens: [String; 2],
    label: String,
    sup: [f64; 2],
    bor: [f64; 2],
}

fn dexes(acc: &Value, tok: &Tokens, mk: &HashMap<&str, &Market>) -> HashMap<String, Dex> {
    let mut sup: HashMap<(String, String), f64> = HashMap::new();
    let mut bor: HashMap<(String, String), f64> = HashMap::new();
    for (list, out, borrow) in [("UserSupplyPosition", &mut sup, false), ("UserBorrowPosition", &mut bor, true)] {
        for p in acc["liquidity"][list].as_array().into_iter().flatten() {
            let (Some(prot), Some(mint)) = (p["protocol"].as_str(), p["mint"].as_str()) else { continue };
            let Some(m) = mk.get(mint) else { continue };
            let ex = if num(&p["with_interest"]) > 0.0 { if borrow { m.b_ex } else { m.s_ex } } else { 1.0 };
            *out.entry((prot.to_owned(), mint.to_owned())).or_default() += num(&p["amount"]) * ex / 10f64.powi(m.dec);
        }
    }
    let mut out = HashMap::new();
    for d in acc["dex"]["Dex"].as_array().into_iter().flatten() {
        let key = d["_pubkey"].as_str().unwrap_or_default().to_owned();
        let t = [d["token_0"].as_str().unwrap_or_default().to_owned(), d["token_1"].as_str().unwrap_or_default().to_owned()];
        let (ss, bs) = (num(&d["total_supply_shares"]) / NORM, num(&d["total_borrow_shares"]) / NORM);
        let per = |m: &HashMap<(String, String), f64>, shares: f64| {
            let f = |i: usize| if shares > 0.0 { m.get(&(key.clone(), t[i].clone())).copied().unwrap_or(0.0) / shares } else { 0.0 };
            [f(0), f(1)]
        };
        out.insert(key.clone(), Dex { label: format!("{}/{}", tok.symbol(&t[0]), tok.symbol(&t[1])), sup: per(&sup, ss), bor: per(&bor, bs), tokens: t });
    }
    out
}

/// A vault side (collateral or debt) as the page reads it, plus the current rates behind it.
struct Side {
    label: String,
    tokens: Vec<String>,
    smart: bool,
    per_share: Option<Vec<f64>>,
    unit_usd: Option<f64>,
    amount: f64,
    /// Decimals of the side's LogOperate amounts.
    dec: i32,
    base: f64,
    staking: f64,
}

impl Side {
    fn usd(&self) -> Option<f64> {
        self.unit_usd.map(|u| u * self.amount)
    }
    fn json(&self) -> Value {
        json!({ "label": self.label, "tokens": self.tokens, "smart": self.smart, "per_share": self.per_share,
                "unit_usd": self.unit_usd, "amount": self.amount, "usd": self.usd() })
    }
}

/// Both sides move together (loops): every token pair within 0.8× to 1.5× in price, and no euro against a non-euro.
fn pegged(tok: &Tokens, a: &[String], b: &[String]) -> Option<bool> {
    let all: Vec<&String> = a.iter().chain(b).collect();
    let eur = |m: &str| tok.symbol(m).to_uppercase().contains("EUR");
    for x in &all {
        for y in &all {
            let (px, py) = (tok.price(x)?, tok.price(y)?);
            let r = px / py;
            if !(0.8..=1.5).contains(&r) || eur(x) != eur(y) {
                return Some(false);
            }
        }
    }
    Some(true)
}

fn oracle_description(o: &Value) -> String {
    let parts: Vec<String> = o["oracleSources"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            let kind = s["sourceType"].as_object().and_then(|m| m.keys().next().cloned()).unwrap_or_else(|| "source".into());
            let name = match kind.as_str() {
                "stakePool" => "stake pool rate".to_owned(),
                "chainlink" => "Chainlink".to_owned(),
                "pyth" => "Pyth".to_owned(),
                "redstone" => "RedStone".to_owned(),
                "msolPool" => "Marinade pool rate".to_owned(),
                "singlePool" => "single-validator pool rate".to_owned(),
                k if k.ends_with("Pool") => format!("{} pool rate", &k[..k.len() - 4]),
                k => k.to_owned(),
            };
            if s["invert"].as_bool() == Some(true) { format!("1 / {name}") } else { name }
        })
        .collect();
    if parts.is_empty() { String::new() } else { format!("Jupiter oracle: {}", parts.join(" × ")) }
}

#[derive(Default, Clone, Copy)]
struct Flow {
    col_net: f64,
    debt_net: f64,
    ops: f64,
}

/// Returns `vaults.json`, `vaults-flows.json` and the per-position, tick and branch rows the Liquidations page needs.
pub fn build(dir: &Path, acc: &Value, tok: &Tokens, markets: &[Market]) -> Result<(Value, Value, Value)> {
    let mk: HashMap<&str, &Market> = markets.iter().map(|m| (m.mint.as_str(), m)).collect();
    let api_doc = read_json(dir, "api-vaults.json").unwrap_or(Value::Null);
    let api: HashMap<i64, &Value> = api_doc["data"].as_array().into_iter().flatten().filter_map(|x| Some((x["id"].as_i64()?, x))).collect();
    let pos_doc = read_json(dir, "positions.json").unwrap_or(Value::Null);
    let state_doc = read_json(&dir.join("events"), "state.json").unwrap_or(Value::Null);
    let generated_at = acc["generated_at"].as_i64().unwrap_or_else(super::build::now);
    let block = state_doc["vaults"]["newest_slot"].as_i64().unwrap_or(0);
    let flows_from = state_doc["vaults"]["oldest_t"].as_i64().unwrap_or(generated_at);

    // Staking APR of LSTs and yield tokens, as the API gives it (1e2).
    let mut staking: HashMap<String, f64> = HashMap::new();
    for o in api.values() {
        for side in ["supplyToken", "borrowToken"] {
            if let (Some(a), Some(s)) = (o[side]["address"].as_str(), o[side]["stakingApr"].as_f64()) {
                staking.insert(a.to_owned(), s / 100.0);
            }
        }
    }
    let dex = dexes(acc, tok, &mk);
    let aprs = |m: &str| mk.get(m).map(|x| x.aprs()).unwrap_or((0.0, 0.0));

    let states: HashMap<i64, &Value> = acc["vaults"]["VaultState"].as_array().into_iter().flatten().filter_map(|s| Some((s["vault_id"].as_i64()?, s))).collect();
    let bpos: HashMap<&str, &Value> = acc["liquidity"]["UserBorrowPosition"].as_array().into_iter().flatten().filter_map(|p| Some((p["protocol"].as_str()?, p))).collect();

    // Positions and ticks by vault.
    let mut ticks: HashMap<(i64, i64), &Value> = HashMap::new();
    for t in pos_doc["Tick"].as_array().into_iter().flatten() {
        ticks.insert((t["vault_id"].as_i64().unwrap_or(-1), t["tick"].as_i64().unwrap_or(0)), t);
    }
    let mut tick_list: HashMap<i64, Vec<&Value>> = HashMap::new();
    for t in pos_doc["Tick"].as_array().into_iter().flatten() {
        if num(&t["raw_debt"]) > 0.0 && num(&t["is_liquidated"]) == 0.0 {
            tick_list.entry(t["vault_id"].as_i64().unwrap_or(-1)).or_default().push(t);
        }
    }
    let mut branch_list: HashMap<i64, Vec<&Value>> = HashMap::new();
    for b in pos_doc["Branch"].as_array().into_iter().flatten() {
        branch_list.entry(b["vault_id"].as_i64().unwrap_or(-1)).or_default().push(b);
    }
    let mut positions: HashMap<i64, Vec<&Value>> = HashMap::new();
    for p in pos_doc["Position"].as_array().into_iter().flatten() {
        positions.entry(p["vault_id"].as_i64().unwrap_or(-1)).or_default().push(p);
    }

    // Daily user flows from vault LogOperate, whose vault comes from the LogUserPosition just before it.
    let ev = read_events(dir, &["vaults"], |v| v["p"] == "vaults" && (v["n"] == "LogOperate" || v["n"] == "LogUserPosition"));
    let mut owner: HashMap<(String, i64), Vec<(i64, i64)>> = HashMap::new();
    for e in ev.iter().filter(|e| e["n"] == "LogUserPosition") {
        let key = (e["s"].as_str().unwrap_or_default().to_owned(), e["ix"].as_i64().unwrap_or(0));
        owner.entry(key).or_default().push((e["k"].as_i64().unwrap_or(0), e["d"]["vault_id"].as_i64().unwrap_or(-1)));
    }
    for v in owner.values_mut() {
        v.sort();
    }
    // vault id -> day -> raw [col in, col out, debt in, debt out, ops] (raw amounts, scaled once decimals are known)
    let mut raw_days: HashMap<i64, BTreeMap<i64, [f64; 5]>> = HashMap::new();
    for e in ev.iter().filter(|e| e["n"] == "LogOperate") {
        let key = (e["s"].as_str().unwrap_or_default().to_owned(), e["ix"].as_i64().unwrap_or(0));
        let Some(list) = owner.get(&key) else { continue };
        let k = e["k"].as_i64().unwrap_or(0);
        let vid = list.iter().rev().find(|(kk, _)| *kk < k).or(list.first()).map(|x| x.1).unwrap_or(-1);
        let (c, d) = (num(&e["d"]["new_col"]), num(&e["d"]["new_debt"]));
        if c.abs() > 1e30 || d.abs() > 1e30 {
            continue;
        }
        let x = raw_days.entry(vid).or_default().entry(e["t"].as_i64().unwrap_or(0).div_euclid(DAY)).or_default();
        if c > 0.0 { x[0] += c } else { x[1] -= c }
        if d > 0.0 { x[2] += d } else { x[3] -= d }
        x[4] += 1.0;
    }

    let mut rows = Vec::new();
    let (mut pos_rows, mut tick_rows, mut branch_rows, mut meta) = (Vec::new(), Map::new(), Map::new(), Map::new());
    let mut flow_days = Map::new();
    let mut used_tokens: Vec<String> = Vec::new();
    let mut configs: Vec<&Value> = acc["vaults"]["VaultConfig"].as_array().into_iter().flatten().collect();
    configs.sort_by_key(|c| c["vault_id"].as_i64().unwrap_or(0));
    for cfg in configs {
        let id = cfg["vault_id"].as_i64().unwrap_or(0);
        let Some(st) = states.get(&id) else { continue };
        let address = cfg["_pubkey"].as_str().unwrap_or_default();
        let o = api.get(&id).copied();
        let listed = o.is_some_and(|o| o["metadata"]["hidden"].as_bool() != Some(true));
        let s_mag = num(&cfg["supply_rate_magnifier"]) / 100.0;
        let b_mag = num(&cfg["borrow_rate_magnifier"]) / 100.0;

        let side = |mint: &str, total: f64, vault_ex: f64, liq_ex: f64, debt: bool| -> Side {
            if let Some(d) = dex.get(mint) {
                let per = if debt { d.bor } else { d.sup };
                let vals: Vec<Option<f64>> = (0..2).map(|i| tok.price(&d.tokens[i]).map(|p| p * per[i])).collect();
                let unit = if vals.iter().all(Option::is_some) { Some(vals.iter().flatten().sum::<f64>()) } else { None };
                let w: Vec<f64> = vals.iter().map(|v| match (v, unit) { (Some(v), Some(u)) if u > 0.0 => v / u, _ => 0.5 }).collect();
                let base = (0..2).map(|i| w[i] * if debt { aprs(&d.tokens[i]).0 } else { aprs(&d.tokens[i]).1 }).sum();
                let stk = (0..2).map(|i| w[i] * staking.get(&d.tokens[i]).copied().unwrap_or(0.0)).sum();
                return Side { label: d.label.clone(), tokens: d.tokens.to_vec(), smart: true, per_share: Some(per.to_vec()), unit_usd: unit,
                              amount: total * vault_ex / EX / NORM, dec: 9, base, staking: stk };
            }
            let m = mk.get(mint);
            let ex_now = match m {
                Some(m) if liq_ex > 0.0 => vault_ex * (if debt { m.b_ex } else { m.s_ex }) * EX / liq_ex,
                _ => vault_ex,
            };
            let (b, s) = aprs(mint);
            Side { label: tok.symbol(mint), tokens: vec![mint.to_owned()], smart: false, per_share: None, unit_usd: tok.price(mint),
                   amount: total * ex_now / EX / NORM, dec: tok.decimals(mint), base: if debt { b + b_mag } else { s + s_mag },
                   staking: staking.get(mint).copied().unwrap_or(0.0) }
        };
        let col_mint = cfg["supply_token"].as_str().unwrap_or_default();
        let debt_mint = cfg["borrow_token"].as_str().unwrap_or_default();
        let col = side(col_mint, num(&st["total_supply"]), num(&st["vault_supply_exchange_price"]), num(&st["liquidity_supply_exchange_price"]), false);
        let debt = side(debt_mint, num(&st["total_borrow"]), num(&st["vault_borrow_exchange_price"]), num(&st["liquidity_borrow_exchange_price"]), true);
        for t in col.tokens.iter().chain(&debt.tokens) {
            if !used_tokens.contains(t) {
                used_tokens.push(t.clone());
            }
        }
        let vault_type = match (col.smart, debt.smart) { (true, true) => 4, (true, false) => 2, (false, true) => 3, _ => 1 };
        let cf = num(&cfg["collateral_factor"]) / 10.0;
        let lt = num(&cfg["liquidation_threshold"]) / 10.0;
        let (col_usd, debt_usd) = (col.usd().unwrap_or(0.0), debt.usd().unwrap_or(0.0));

        // Rates: collateral earns its Liquidity supply rate (+ spread) and staking; debt pays borrow rate + staking.
        let rewards: f64 = o.map(|o| o["rewards"].as_array().into_iter().flatten().map(|r| num(&r["rate"]) / 100.0).sum()).unwrap_or(0.0);
        let c_tot = col.base + col.staking + rewards;
        let d_tot = debt.base + debt.staking;
        let lev = if cf < 100.0 { 1.0 / (1.0 - cf / 100.0) } else { 1.0 };

        // Oracle: debt tokens per collateral token (normalized units), 1e15 precision in the API.
        let market_ratio = match (col.unit_usd, debt.unit_usd) { (Some(c), Some(d)) if d > 0.0 => Some(c / d), _ => None };
        let oracle_liq = o.map(|o| num(&o["oraclePriceLiquidate"]) / 1e15).filter(|x| *x > 0.0);
        let oracle_op = o.map(|o| num(&o["oraclePriceOperate"]) / 1e15).filter(|x| *x > 0.0);
        let ratio = oracle_liq.or(market_ratio);

        // Health from the positions. Positions of liquidated ticks share what is left of the vault totals.
        let s_ex_now = if col.amount > 0.0 && num(&st["total_supply"]) > 0.0 { col.amount * NORM / num(&st["total_supply"]) } else { 0.0 };
        let b_ex_now = if debt.amount > 0.0 && num(&st["total_borrow"]) > 0.0 { debt.amount * NORM / num(&st["total_borrow"]) } else { 0.0 };
        let mut list: Vec<(f64, f64, bool)> = Vec::new();
        let (mut ok_c, mut ok_d, mut liq_c) = (0.0, 0.0, 0.0);
        for p in positions.get(&id).into_iter().flatten() {
            let c = num(&p["supply_amount"]);
            if num(&p["is_supply_only_position"]) > 0.0 {
                ok_c += c;
                list.push((c, 0.0, false));
                continue;
            }
            let tick = p["tick"].as_i64().unwrap_or(0);
            let d = (c * 1.0015f64.powi(tick as i32) - num(&p["dust_debt_amount"])).max(0.0);
            let t = ticks.get(&(id, tick));
            let hit = t.is_none_or(|t| num(&t["is_liquidated"]) > 0.0 || num(&t["total_ids"]) > num(&p["tick_id"]));
            if hit { liq_c += c } else { ok_c += c; ok_d += d }
            list.push((c, d, hit));
        }
        // They end at their branch's minima tick, which this file does not read: each keeps its share of the
        // leftover collateral and gets the leftover's average debt ratio.
        let (rest_c, rest_d) = ((num(&st["total_supply"]) - ok_c).max(0.0), (num(&st["total_borrow"]) - ok_d).max(0.0));
        let sc = if liq_c > 0.0 { (rest_c / liq_c).min(1.0) } else { 0.0 };
        let rest_ratio = if rest_c > 0.0 { rest_d / rest_c } else { 0.0 };
        let mut with_debt = 0u64;
        let (mut liq_now, mut w2, mut w5, mut w10, mut c10, mut ltv_w) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        let mut debts: Vec<f64> = Vec::new();
        for (c, d, hit) in list {
            let (c, d) = if hit { (c * sc, c * sc * rest_ratio * (d > 0.0) as u8 as f64) } else { (c, d) };
            let (ca, da) = (c * s_ex_now / NORM, d * b_ex_now / NORM);
            let du = da * debt.unit_usd.unwrap_or(0.0);
            if du < 0.01 {
                continue;
            }
            with_debt += 1;
            debts.push(du);
            let Some(r) = ratio else { continue };
            let ltv = if ca > 0.0 { da / (ca * r) * 100.0 } else { f64::INFINITY };
            pos_rows.push(json!([id, (ltv.min(1e6) * 1e4).round() / 1e4, du, ca * col.unit_usd.unwrap_or(0.0)]));
            ltv_w += ltv.min(1000.0) * du;
            if ltv >= lt { liq_now += du }
            if ltv >= lt - 2.0 { w2 += du }
            if ltv >= lt - 5.0 { w5 += du }
            if ltv >= lt - 10.0 {
                w10 += du;
                c10 += ca * col.unit_usd.unwrap_or(0.0);
            }
        }
        // Debt per tick and per branch, with the LTV of the tick (raw debt/collateral ratio 1.0015^tick).
        let du_unit = debt.unit_usd.unwrap_or(0.0);
        let tick_ltv = |tick: i64| match ratio {
            Some(r) if s_ex_now > 0.0 && r > 0.0 => Some(1.0015f64.powi(tick as i32) * b_ex_now / s_ex_now / r * 100.0),
            _ => None,
        };
        let mut tr: Vec<Value> = tick_list.get(&id).into_iter().flatten().map(|t| {
            let tick = t["tick"].as_i64().unwrap_or(0);
            let dusd = num(&t["raw_debt"]) * b_ex_now / NORM * du_unit;
            let l = tick_ltv(tick);
            json!([tick, l.map(|x| (x * 1e4).round() / 1e4), dusd, l.filter(|x| *x > 0.0).map(|x| dusd / (x / 100.0))])
        }).collect();
        tr.sort_by_key(|r| -r[0].as_i64().unwrap_or(0));
        if !tr.is_empty() {
            tick_rows.insert(id.to_string(), Value::Array(tr));
        }
        let mut br: Vec<Value> = branch_list.get(&id).into_iter().flatten().map(|b| {
            let mt = b["minima_tick"].as_i64().unwrap_or(0);
            let tick = if mt <= i32::MIN as i64 { 0 } else { mt };
            let dusd = num(&b["debt_liquidity"]) * b_ex_now / NORM * du_unit;
            let l = if tick != 0 { tick_ltv(tick) } else { None };
            json!([b["branch_id"], b["status"], tick, dusd, l.filter(|x| *x > 0.0).map(|x| dusd / (x / 100.0)).unwrap_or(0.0)])
        }).collect();
        br.sort_by_key(|r| -r[0].as_i64().unwrap_or(0));
        if !br.is_empty() {
            branch_rows.insert(id.to_string(), Value::Array(br));
        }
        meta.insert(id.to_string(), json!({ "top_tick": st["topmost_tick"], "current_branch": st["current_branch_id"], "total_branches": st["total_branch_id"],
                                            "absorbed_col": num(&st["absorbed_col_amount"]) / NORM, "absorbed_debt": num(&st["absorbed_debt_amount"]) / NORM }));
        debts.sort_by(|a, b| b.total_cmp(a));
        let dsum: f64 = debts.iter().sum();
        let health = json!({
            "positions_with_debt": with_debt,
            "liquidatable_debt_usd": liq_now, "debt_within_2_usd": w2, "debt_within_5_usd": w5, "debt_within_10_usd": w10,
            "col_within_10_usd": c10,
            "top1_share_pct": if dsum > 0.0 { r2(debts[0] / dsum * 100.0) } else { 0.0 },
            "top10_share_pct": if dsum > 0.0 { r2(debts.iter().take(10).sum::<f64>() / dsum * 100.0) } else { 0.0 },
            "avg_ltv_pct": if dsum > 0.0 && ratio.is_some() { r2(ltv_w / dsum) } else { 0.0 },
        });

        // Limits: from the API when listed, else from the vault's Liquidity borrow position.
        let du = |x: f64| debt.unit_usd.map(|u| x / 10f64.powi(debt.dec) * u);
        let limits = if let Some(o) = o.filter(|_| !debt.smart) {
            let lb = &o["liquidityBorrowData"];
            let limit = num(&o["borrowLimit"]);
            let until = num(&o["borrowableUntilLimit"]);
            let borrowable = num(&o["borrowable"]);
            let max_bl = num(&lb["maxBorrowLimit"]);
            let closed = debt.amount > 0.0 && limit / 10f64.powi(debt.dec) < 1.0;
            let wd = num(&o["withdrawable"]) / 10f64.powi(col.dec);
            json!({
                "borrow_limit_usd": du(limit), "borrowable_until_limit_usd": du(until), "borrowable_usd": du(borrowable),
                "borrow_limit_use_pct": if closed { Some(100.0) } else if limit > 0.0 { Some(r2((limit - until).max(0.0) / limit * 100.0)) } else { None },
                "max_borrow_limit_usd": (max_bl > 0.0).then(|| du(max_bl)).flatten(),
                "max_borrow_limit_use_pct": (max_bl > 0.0).then(|| r2(num(&lb["borrow"]) / max_bl * 100.0)),
                "base_borrow_limit_usd": du(num(&lb["baseBorrowLimit"])),
                "expand_pct": num(&lb["expandPercent"]) / 100.0, "expand_duration_h": num(&lb["expandDuration"]) / 3600.0,
                "binding": if closed { "closed" } else if borrowable + 1.0 < until { "liquidity" } else if limit > 0.0 && until <= limit * 0.02 { "limit" } else { "none" },
                "withdrawable_usd": col.unit_usd.map(|u| wd * u),
                "withdrawable_pct": (col.amount > 0.0).then(|| r2((wd / col.amount * 100.0).min(100.0))),
                "min_borrow_usd": du(num(&o["minimumBorrowing"])),
            })
        } else if let (Some(bp), Some(m), false) = (bpos.get(address), mk.get(debt_mint), debt.smart) {
            let scale = m.b_ex / 10f64.powi(m.dec);
            let u = debt.unit_usd.unwrap_or(0.0);
            let limit = num(&bp["debt_ceiling"]) * scale;
            let borrow = num(&bp["amount"]) * scale;
            let until = (limit - borrow).max(0.0);
            let avail = (m.supply * num(&m.reserve["max_utilization"]) / 1e4 - m.borrow).max(0.0);
            let max_bl = num(&bp["max_debt_ceiling"]) * scale;
            let closed = debt.amount > 0.0 && limit < 1.0;
            json!({
                "borrow_limit_usd": limit * u, "borrowable_until_limit_usd": until * u, "borrowable_usd": until.min(avail) * u,
                "borrow_limit_use_pct": if closed { Some(100.0) } else if limit > 0.0 { Some(r2((borrow / limit * 100.0).min(100.0))) } else { None },
                "max_borrow_limit_usd": (max_bl > 0.0).then_some(max_bl * u),
                "max_borrow_limit_use_pct": (max_bl > 0.0).then(|| r2(borrow / max_bl * 100.0)),
                "base_borrow_limit_usd": num(&bp["base_debt_ceiling"]) * scale * u,
                "expand_pct": num(&bp["expand_pct"]) / 100.0, "expand_duration_h": num(&bp["expand_duration"]) / 3600.0,
                "binding": if closed { "closed" } else if until.min(avail) + 1.0 < until { "liquidity" } else if limit > 0.0 && until <= limit * 0.02 { "limit" } else { "none" },
                "withdrawable_usd": null, "withdrawable_pct": null, "min_borrow_usd": null,
            })
        } else {
            json!({ "borrow_limit_usd": null, "borrowable_until_limit_usd": null, "borrowable_usd": null, "borrow_limit_use_pct": null,
                    "max_borrow_limit_usd": null, "max_borrow_limit_use_pct": null, "base_borrow_limit_usd": null,
                    "expand_pct": null, "expand_duration_h": null, "binding": "none",
                    "withdrawable_usd": null, "withdrawable_pct": null, "min_borrow_usd": null })
        };

        let debt_util = debt.tokens.iter().filter_map(|t| mk.get(t.as_str())).map(|m| {
            (if m.supply > 0.0 { m.borrow / m.supply * 100.0 } else { 0.0 }, num(&m.reserve["max_utilization"]) / 100.0)
        }).max_by(|a, b| a.0.total_cmp(&b.0));

        // Flows, scaled to token units (DEX shares: 9 decimals).
        let mut days = Map::new();
        let (mut f7, mut f30) = (Flow::default(), Flow::default());
        if let Some(rd) = raw_days.get(&id) {
            let (cs, ds) = (10f64.powi(col.dec), 10f64.powi(debt.dec));
            for (d, x) in rd {
                let y = [x[0] / cs, x[1] / cs, x[2] / ds, x[3] / ds, x[4]];
                for (f, span) in [(&mut f7, 7), (&mut f30, 30)] {
                    if d * DAY >= generated_at - span * DAY {
                        f.col_net += (y[0] - y[1]) * col.unit_usd.unwrap_or(0.0);
                        f.debt_net += (y[2] - y[3]) * debt.unit_usd.unwrap_or(0.0);
                        f.ops += y[4];
                    }
                }
                days.insert(d.to_string(), json!(y));
            }
        }
        if !days.is_empty() {
            flow_days.insert(id.to_string(), Value::Object(days));
        }

        let absorbed_col = num(&st["absorbed_col_amount"]) / NORM * col.unit_usd.unwrap_or(0.0);
        let absorbed_debt = num(&st["absorbed_debt_amount"]) / NORM * debt.unit_usd.unwrap_or(0.0);
        let peg = o.and_then(|o| o["metadata"]["pegged"].as_bool()).or_else(|| pegged(tok, &col.tokens, &debt.tokens));
        rows.push(json!({
            "id": id, "address": address, "vault_type": vault_type, "listed": listed, "pegged": peg,
            "collateral": col.json(), "debt": debt.json(),
            "positions": num(&st["total_positions"]) as u64,
            "collateral_factor_pct": cf, "liquidation_threshold_pct": lt,
            "liquidation_max_limit_pct": num(&cfg["liquidation_max_limit"]) / 10.0,
            "liquidation_penalty_pct": num(&cfg["liquidation_penalty"]) / 100.0,
            "withdrawal_gap_pct": num(&cfg["withdraw_gap"]) / 10.0,
            "borrow_fee_pct": num(&cfg["borrow_fee"]) / 100.0,
            "supply_magnifier_pct": 100.0, "borrow_magnifier_pct": 100.0,
            "supply_rate_spread_pct": s_mag, "borrow_rate_spread_pct": b_mag,
            "col_rates": { "base_pct": r2(col.base), "trading_pct": 0.0, "staking_pct": r2(col.staking), "rewards_pct": r2(rewards), "total_pct": r2(c_tot) },
            "debt_rates": { "base_pct": r2(debt.base), "trading_pct": 0.0, "staking_pct": r2(debt.staking), "rewards_pct": 0.0, "total_pct": r2(d_tot) },
            "spread_pct": r2(c_tot - d_tot),
            "max_loop_apy_pct": r2(c_tot * lev - d_tot * (lev - 1.0)),
            "limits": limits,
            "debt_utilization_pct": debt_util.map(|x| r2(x.0)), "debt_max_utilization_pct": debt_util.map(|x| x.1),
            "oracle": cfg["oracle"], "oracle_description": o.map(oracle_description).unwrap_or_default(),
            "oracle_price_operate": oracle_op, "oracle_price_liquidate": oracle_liq, "market_price": market_ratio,
            "oracle_vs_market_pct": match (oracle_liq, market_ratio) { (Some(a), Some(b)) if !col.smart && !debt.smart => Some((a / b - 1.0) * 100.0), _ => None },
            "operate_vs_liquidate_pct": match (oracle_op, oracle_liq) { (Some(a), Some(b)) => Some((a / b - 1.0) * 100.0), _ => None },
            "absorbed_col_usd": absorbed_col, "absorbed_debt_usd": absorbed_debt, "bad_debt_usd": (absorbed_debt - absorbed_col).max(0.0),
            "health": health, "depth": null,
            "flows_7d": { "col_net_usd": f7.col_net, "debt_net_usd": f7.debt_net, "ops": f7.ops },
            "flows_30d": { "col_net_usd": f30.col_net, "debt_net_usd": f30.debt_net, "ops": f30.ops },
            "_col_usd": col_usd, "_debt_usd": debt_usd,
        }));
    }

    // Totals.
    let sum = |f: &dyn Fn(&Value) -> f64| rows.iter().map(f).sum::<f64>();
    let totals = json!({
        "vaults_onchain": rows.len(), "vaults_listed": rows.iter().filter(|r| r["listed"] == true).count(),
        "vaults_with_debt": rows.iter().filter(|r| num(&r["_debt_usd"]) > 1.0).count(),
        "collateral_usd": sum(&|r| num(&r["_col_usd"])), "debt_usd": sum(&|r| num(&r["_debt_usd"])),
        "positions": sum(&|r| num(&r["positions"])),
        "liquidatable_debt_usd": sum(&|r| num(&r["health"]["liquidatable_debt_usd"])),
        "debt_within_5_usd": sum(&|r| num(&r["health"]["debt_within_5_usd"])),
        "bad_debt_usd": sum(&|r| num(&r["bad_debt_usd"])),
        "flows_7d": { "col_net_usd": sum(&|r| num(&r["flows_7d"]["col_net_usd"])), "debt_net_usd": sum(&|r| num(&r["flows_7d"]["debt_net_usd"])), "ops": sum(&|r| num(&r["flows_7d"]["ops"])) },
        "flows_30d": { "col_net_usd": sum(&|r| num(&r["flows_30d"]["col_net_usd"])), "debt_net_usd": sum(&|r| num(&r["flows_30d"]["debt_net_usd"])), "ops": sum(&|r| num(&r["flows_30d"]["ops"])) },
    });
    for r in rows.iter_mut() {
        let m = r.as_object_mut().unwrap();
        m.remove("_col_usd");
        m.remove("_debt_usd");
    }

    // Tokens of the vault sides.
    let mut tokens = Map::new();
    for t in &used_tokens {
        let info = tok.get(t);
        let m = mk.get(t.as_str());
        let (b, s) = aprs(t);
        tokens.insert(t.clone(), json!({
            "address": t, "symbol": info["symbol"], "decimals": info["decimals"], "price_usd": info["price_usd"], "logo_url": info["logo_url"],
            "staking_apr_pct": staking.get(t).copied().unwrap_or(0.0),
            "utilization_pct": m.map(|m| if m.supply > 0.0 { r2(m.borrow / m.supply * 100.0) } else { 0.0 }),
            "max_utilization_pct": m.map(|m| num(&m.reserve["max_utilization"]) / 100.0),
            "liquidity_supply_apr_pct": r2(s), "liquidity_borrow_apr_pct": r2(b),
        }));
    }

    // Parameter changes between runs.
    let previous = read_json(dir, "vaults.json").ok();
    let mut changes: Vec<Value> = previous.as_ref().and_then(|p| p["changes"].as_array().cloned()).unwrap_or_default();
    if let Some(p) = &previous {
        let old: HashMap<i64, &Value> = p["vaults"].as_array().into_iter().flatten().filter_map(|v| Some((v["id"].as_i64()?, v))).collect();
        let mut fresh = Vec::new();
        let mut push = |id: i64, field: &str, from: String, to: String| fresh.push(json!({ "ts": generated_at, "block": block, "vault_id": id, "field": field, "from": from, "to": to }));
        for r in &rows {
            let id = r["id"].as_i64().unwrap_or(0);
            let Some(o) = old.get(&id) else {
                push(id, "new vault", String::new(), format!("{} / {}", r["collateral"]["label"].as_str().unwrap_or(""), r["debt"]["label"].as_str().unwrap_or("")));
                continue;
            };
            for (field, key) in [
                ("collateral factor %", "collateral_factor_pct"), ("liquidation threshold %", "liquidation_threshold_pct"),
                ("liquidation max limit %", "liquidation_max_limit_pct"), ("liquidation penalty %", "liquidation_penalty_pct"),
                ("withdrawal gap %", "withdrawal_gap_pct"), ("borrow fee %", "borrow_fee_pct"),
                ("supply rate spread %", "supply_rate_spread_pct"), ("borrow rate spread %", "borrow_rate_spread_pct"),
            ] {
                let (a, b) = (num(&o[key]), num(&r[key]));
                if (a - b).abs() > 1e-9 {
                    push(id, field, format!("{a}"), format!("{b}"));
                }
            }
            for (field, key) in [("oracle", "oracle"), ("listed in API", "listed")] {
                if o[key] != r[key] {
                    let s = |v: &Value| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string());
                    push(id, field, s(&o[key]), s(&r[key]));
                }
            }
            let unit = |v: &Value| num(&v["limits"]["max_borrow_limit_usd"]) / num(&v["debt"]["unit_usd"]).max(1e-18);
            let (ua, ub) = (unit(o), unit(r));
            if ua > 0.0 && ub > 0.0 && (ub / ua - 1.0).abs() > 0.01 {
                push(id, "max borrow limit (units)", format!("{ua:.0}"), format!("{ub:.0}"));
            }
        }
        fresh.extend(changes);
        changes = fresh;
    }

    let vaults = json!({
        "generated_at": generated_at, "chain_id": "solana", "block": block, "positions_block": null, "flows_from_ts": flows_from,
        "totals": totals, "tokens": tokens, "vaults": rows, "depth": [], "changes": changes,
        "notes": [
            "All vaults come from the VaultConfig and VaultState accounts of the Vaults program, including those the Jupiter API hides (listed = false). Smart sides count DEX shares, valued with the current token composition of a share (the DEX's Liquidity positions over its total shares).",
            "Rates: a normal side uses the Liquidity rate of its token plus the vault's rate spread (Solana magnifiers add points to the rate instead of multiplying it); a smart side weights the Liquidity rates of its two tokens by the share composition. Staking APR comes from the Jupiter API. DEX trading APR is not included.",
            "Max loop APY assumes a position looped up to the collateral factor and constant rates; it only makes sense for pegged pairs.",
            "Health uses every Position account (debt = collateral × 1.0015^tick − dust debt) and the API liquidation oracle price, or the market price for vaults the API hides. Positions in liquidated ticks share what is left of the vault totals.",
            "Exit liquidity is not quoted on Solana yet.",
            "Flows: vault LogOperate events (user deposits, withdrawals, borrows, repayments; liquidations excluded), valued at current prices, over the scanned window.",
            "Parameter changes are detected between runs of sol-build, so the log starts with the first run.",
        ],
    });
    let flows = json!({ "scanned_to_block": block, "days": flow_days });
    let extra = json!({ "positions": pos_rows, "ticks": tick_rows, "branches": branch_rows, "meta": meta });
    Ok((vaults, flows, extra))
}
