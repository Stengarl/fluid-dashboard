//! Jupiter Lend financials for `sol-build`: `financials.json` in the shape of the EVM collector.
//!
//! - Liquidity revenue: `LogCollectRevenue(token, revenue_amount)` on the Liquidity program, sent to the revenue
//!   collector `Cvnta5…`. Uncollected revenue = vault balance + borrows − supply − claims, per token reserve.
//! - Vault margins and rewards: the rebalancer (the same `Cvnta5…`) settles each vault's gap with its Liquidity
//!   position: vault `LogRebalance(supply_amt, borrow_amt)`. Its vault is the `user` of the Liquidity `LogOperate`
//!   in the same instruction. Supply withdrawn and debt borrowed are revenue; supply added and debt repaid are
//!   rewards paid (same rule as `LogRebalanceVault` on Ethereum).
//! - jlToken rewards: Lending `LogRebalance`; the Liquidity `LogOperate` of the same instruction gives the assets
//!   paid in by the rebalancer (an expense).
//! The events come from the full history of the revenue collector and rebalancer (`sol-targets`). There is no
//! reserve contract, no buyback contract and no Merkle distributor on Jupiter Lend: those lists are empty.

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use serde_json::{Map, Value, json};

use super::build::{Market, Tokens, num, read_events};
use super::liquidations::Prices;

pub fn build(dir: &Path, acc: &Value, tok: &Tokens, mk: &[Market], vaults: &Value, lending: &Value) -> Result<Value> {
    let px = Prices::load(dir);
    let mkm: HashMap<&str, &Market> = mk.iter().map(|m| (m.mint.as_str(), m)).collect();
    let price_at = |mint: &str, t: i64| px.at(mint, t).or_else(|| tok.price(mint));

    // Markets: run-rate = borrow with interest × borrow rate × fee.
    let mut markets = Vec::new();
    for m in mk {
        let (b_apr, s_apr) = m.aprs();
        let scale = 10f64.powi(m.dec);
        let interest = (m.borrow - m.borrow_free) * b_apr / 100.0;
        let revenue = interest * m.fee;
        let unc = (num(&m.reserve["vault_balance"]) / scale + m.borrow - m.supply - num(&m.reserve["total_claim_amount"]) / scale).max(0.0);
        let p = tok.price(&m.mint);
        markets.push(json!({
            "token": m.mint, "supply_usd": p.map(|p| m.supply * p), "borrow_usd": p.map(|p| m.borrow * p),
            "borrow_apr_pct": (b_apr * 100.0).round() / 100.0, "supply_apr_pct": (s_apr * 100.0).round() / 100.0, "fee_pct": m.fee * 100.0,
            "interest_year": interest, "interest_usd_year": p.map(|p| interest * p),
            "revenue_year": revenue, "revenue_usd_year": p.map(|p| revenue * p),
            "uncollected": unc, "uncollected_usd": p.map(|p| unc * p),
        }));
    }
    markets.sort_by(|a, b| num(&b["revenue_usd_year"]).total_cmp(&num(&a["revenue_usd_year"])));

    // Vault run-rates: the rate spread is the margin (borrowers pay more than the Liquidity rate).
    let positions = |list: &str| -> HashMap<String, f64> {
        let mut out = HashMap::new();
        for p in acc["liquidity"][list].as_array().into_iter().flatten() {
            let (Some(prot), Some(mint)) = (p["protocol"].as_str(), p["mint"].as_str()) else { continue };
            let Some(m) = mkm.get(mint) else { continue };
            let ex = if num(&p["with_interest"]) > 0.0 { if list == "UserBorrowPosition" { m.b_ex } else { m.s_ex } } else { 1.0 };
            *out.entry(prot.to_owned()).or_insert(0.0) += num(&p["amount"]) * ex / 10f64.powi(m.dec);
        }
        out
    };
    let (sup_l, bor_l) = (positions("UserSupplyPosition"), positions("UserBorrowPosition"));
    let mut vault_rows = Vec::new();
    let mut vault_by_addr: HashMap<String, &Value> = HashMap::new();
    for v in vaults["vaults"].as_array().into_iter().flatten() {
        let addr = v["address"].as_str().unwrap_or_default().to_owned();
        vault_by_addr.insert(addr.clone(), v);
        let (c, d) = (&v["collateral"], &v["debt"]);
        let (cu, du) = (c["unit_usd"].as_f64(), d["unit_usd"].as_f64());
        let (sv, bv) = (num(&c["amount"]), num(&d["amount"]));
        let (s_spread, b_spread) = (num(&v["supply_rate_spread_pct"]), num(&v["borrow_rate_spread_pct"]));
        let srv = num(&v["col_rates"]["base_pct"]);
        let brv = num(&v["debt_rates"]["base_pct"]);
        let pend_c = if c["smart"] == true { 0.0 } else { sup_l.get(&addr).copied().unwrap_or(sv) - sv };
        let pend_d = if d["smart"] == true { 0.0 } else { bv - bor_l.get(&addr).copied().unwrap_or(bv) };
        vault_rows.push(json!({
            "id": v["id"], "address": addr, "vault_type": v["vault_type"],
            "collateral": { "label": c["label"], "tokens": c["tokens"], "smart": c["smart"], "per_share": c["per_share"], "unit_usd": cu },
            "debt": { "label": d["label"], "tokens": d["tokens"], "smart": d["smart"], "per_share": d["per_share"], "unit_usd": du },
            "supply_usd": c["usd"], "borrow_usd": d["usd"],
            "supply_magnifier": 10000, "borrow_magnifier": 10000,
            "supply_rate_liquidity_pct": srv - s_spread, "supply_rate_vault_pct": srv,
            "borrow_rate_liquidity_pct": brv - b_spread, "borrow_rate_vault_pct": brv,
            "rewards_or_fee_supply_pct": -s_spread, "rewards_or_fee_borrow_pct": b_spread,
            "supply_net_usd_year": cu.map(|p| sv * (-s_spread) / 100.0 * p), "borrow_net_usd_year": du.map(|p| bv * b_spread / 100.0 * p),
            "pending_col": pend_c, "pending_debt": pend_d,
            "pending_usd": match (cu, du) { (Some(a), Some(b)) => Some(pend_c * a + pend_d * b), _ => None },
            "listed": v["listed"],
        }));
    }

    // jlTokens.
    let ftokens: Vec<Value> = lending["ftokens"].as_array().into_iter().flatten().map(|f| {
        let usd = num(&f["total_assets_usd"]);
        let r = num(&f["rewards_apr_pct"]);
        json!({ "address": f["address"], "symbol": f["symbol"], "asset": f["asset"], "total_assets_usd": usd,
                "supply_apr_pct": f["supply_apr_pct"], "rewards_apr_pct": r, "rewards_usd_year": usd * r / 100.0 })
    }).collect();
    let lending_by_mint: HashMap<&str, &str> = acc["lending"]["Lending"].as_array().into_iter().flatten()
        .filter_map(|l| Some((l["mint"].as_str()?, l["f_token_mint"].as_str()?))).collect();

    // Events of the revenue collector and rebalancer.
    let ev = read_events(dir, &["revenue", "rebalance"], |v| {
        matches!((v["p"].as_str(), v["n"].as_str()), (Some("liquidity"), Some("LogCollectRevenue" | "LogOperate")) | (Some("vaults" | "lending"), Some("LogRebalance")))
    });
    let mut ops: HashMap<(String, i64), Vec<&Value>> = HashMap::new();
    for e in ev.iter().filter(|e| e["n"] == "LogOperate") {
        ops.entry((e["s"].as_str().unwrap_or_default().to_owned(), e["ix"].as_i64().unwrap_or(0))).or_default().push(e);
    }
    let base = |e: &Value| json!({ "block": e["slot"], "ts": e["t"], "tx": e["s"], "log_index": e["k"] });
    let mut collects = Vec::new();
    let mut rebalances = Vec::new();
    for e in &ev {
        let t = e["t"].as_i64().unwrap_or(0);
        match (e["p"].as_str(), e["n"].as_str()) {
            (Some("liquidity"), Some("LogCollectRevenue")) => {
                let mint = e["d"]["token"].as_str().unwrap_or_default();
                let amount = num(&e["d"]["revenue_amount"]) / 10f64.powi(tok.decimals(mint));
                let mut r = base(e);
                r["token"] = json!(mint);
                r["amount"] = json!(amount);
                r["usd"] = json!(price_at(mint, t).map(|p| p * amount));
                collects.push(r);
            }
            (Some(prog), Some("LogRebalance")) => {
                let key = (e["s"].as_str().unwrap_or_default().to_owned(), e["ix"].as_i64().unwrap_or(0));
                let list = ops.get(&key).cloned().unwrap_or_default();
                if prog == "vaults" {
                    let Some(v) = list.iter().find_map(|o| vault_by_addr.get(o["d"]["user"].as_str().unwrap_or_default())) else { continue };
                    let (c, d) = (&v["collateral"], &v["debt"]);
                    let dec = |s: &Value| if s["smart"] == true { 9 } else { tok.decimals(s["tokens"][0].as_str().unwrap_or_default()) };
                    let col = num(&e["d"]["supply_amt"]) / 10f64.powi(dec(c));
                    let debt = num(&e["d"]["borrow_amt"]) / 10f64.powi(dec(d));
                    let unit = |s: &Value| -> Option<f64> {
                        if s["smart"] == true { s["unit_usd"].as_f64() } else { price_at(s["tokens"][0].as_str().unwrap_or_default(), t) }
                    };
                    let (pc, pd) = (unit(c).unwrap_or(0.0), unit(d).unwrap_or(0.0));
                    let mut r = base(e);
                    for (k, x) in [("kind", json!("vault")), ("protocol", v["address"].clone()), ("vault_id", v["id"].clone()), ("col_amount", json!(col)), ("debt_amount", json!(debt)),
                                   ("revenue_usd", json!((-col).max(0.0) * pc + debt.max(0.0) * pd)), ("expense_usd", json!(col.max(0.0) * pc + (-debt).max(0.0) * pd))] {
                        r[k] = x;
                    }
                    rebalances.push(r);
                } else {
                    // jlToken: the assets the rebalancer deposited in this instruction.
                    let Some(o) = list.iter().find(|o| num(&o["d"]["supply_amount"]) > 0.0 && lending_by_mint.contains_key(o["d"]["token"].as_str().unwrap_or_default())) else { continue };
                    let mint = o["d"]["token"].as_str().unwrap_or_default();
                    let amount = num(&o["d"]["supply_amount"]) / 10f64.powi(tok.decimals(mint));
                    let mut r = base(e);
                    for (k, x) in [("kind", json!("ftoken")), ("protocol", json!(lending_by_mint[mint])), ("vault_id", Value::Null), ("col_amount", json!(amount)), ("debt_amount", json!(0.0)),
                                   ("revenue_usd", json!(0.0)), ("expense_usd", json!(price_at(mint, t).unwrap_or(0.0) * amount))] {
                        r[k] = x;
                    }
                    rebalances.push(r);
                }
            }
            _ => {}
        }
    }
    collects.sort_by_key(|r| -r["ts"].as_i64().unwrap_or(0));
    rebalances.sort_by_key(|r| -r["ts"].as_i64().unwrap_or(0));

    // Holdings of the revenue collector.
    let treasury = acc["lending"]["LendingAdmin"][0]["rebalancer"].as_str().unwrap_or("Cvnta5ecoiCgNbLEXYm6kvhJMmRv3JM3ksKgTLVPg4hk").to_owned();
    let mut holdings: Vec<Value> = acc["revenue_collector_tokens"].as_array().into_iter().flatten().filter_map(|h| {
        let mint = h["mint"].as_str()?;
        let amount = num(&h["amount"]) / 10f64.powi(h["decimals"].as_i64().unwrap_or(0) as i32);
        (amount > 0.0).then(|| json!({ "holder": "treasury", "token": mint, "amount": amount, "usd": tok.price(mint).map(|p| p * amount) }))
    }).collect();
    holdings.sort_by(|a, b| num(&b["usd"]).total_cmp(&num(&a["usd"])));

    // Tokens used anywhere in the file.
    let mut tokens = Map::new();
    let mut add = |m: &str| {
        if !m.is_empty() && !tokens.contains_key(m) {
            let t = tok.get(m);
            tokens.insert(m.to_owned(), json!({ "address": m, "symbol": t["symbol"], "decimals": t["decimals"], "price_usd": t["price_usd"], "logo_url": t["logo_url"] }));
        }
    };
    for m in mk {
        add(&m.mint);
    }
    for h in &holdings {
        add(h["token"].as_str().unwrap_or_default());
    }
    for f in &ftokens {
        add(f["address"].as_str().unwrap_or_default());
    }

    Ok(json!({
        "generated_at": vaults["generated_at"], "chain_id": "solana", "block": vaults["block"], "scanned_to_block": vaults["block"], "merkle_scanned_to_block": vaults["block"],
        "addresses": { "liquidity": "jupeiUmn818Jg1ekPURTpr4mFo29p46vygyykFJ3wZC", "reserve": treasury, "treasury": treasury },
        "tokens": tokens, "markets": markets, "vaults": vault_rows, "ftokens": ftokens,
        "collects": collects, "rebalances": rebalances, "transfers": [], "swaps": [], "merkle_programs": [], "merkle_claims": [], "holdings": holdings,
        "notes": [
            "Liquidity revenue is counted when collected to the revenue collector (LogCollectRevenue); the part not collected yet is shown separately.",
            "Vault margins and rewards are counted when the rebalancer settles the vault (vault LogRebalance); jlToken rewards when it pays assets into a jlToken (Lending LogRebalance). The revenue collector and the rebalancer are the same account, Cvnta5…Pg4hk.",
            "USD values use DefiLlama hourly or daily prices at the event time, else the current price.",
            "Jupiter Lend has no reserve contract, buyback contract or Merkle distributor: those parts of the page stay empty.",
            "Run-rates use current rates and balances: Liquidity fee × borrow interest, vault rate spreads (Solana magnifiers add points to the rate), jlToken rewards rates.",
        ],
    }))
}
