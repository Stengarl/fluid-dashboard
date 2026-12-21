//! Jupiter Lend DEX positions for `sol-build`: `dex-positions.json` in the shape of the EVM collector (daily pool
//! samples with a per-share P&L, and the operations of every smart vault position), over the scanned window.
//!
//! Solana has no archive state reads, so the samples are rebuilt from events:
//! - token amounts: the real reserves of the last `LogSwapInfo` before the sample (collateral and debt reserves
//!   together, in the tokens' decimals). The debt side's real reserves follow its shares from today's value and
//!   the collateral takes the rest; debt per share keeps today's composition and grows with the borrow exchange prices. On the pools that only have smart
//!   collateral the amounts are exact. A side with under 1% of today's shares is left out of that sample;
//! - total shares: today's shares minus the share changes logged after the sample (deposit, withdraw, borrow and
//!   payback events of the DEX, read from the DEX and vault caches);
//! - pool price and realized variance: `pool_price` of the swaps, last one of each hour;
//! - fees: the fees actually paid (`fee_amount_in`) × (1 − revenue cut), split between the collateral and debt
//!   pools by the value of their imaginary reserves (today's price range);
//! - interest: Liquidity exchange prices of `lending-history.json`; USD prices: `prices.json` (hourly, then daily).
//! The P&L split follows the EVM collector: price, interest, fees, LVR (σ²/8 × imaginary reserves) and residual.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use anyhow::Result;
use serde_json::{Value, json};

use super::build::{Tokens, num, read_events, read_json};
use super::liquidations::Prices;

const DAY: i64 = 86400;
const PX: f64 = 1e15;
const NORM: f64 = 1e9;

fn r7(x: f64) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return if x.is_finite() { 0.0 } else { f64::NAN };
    }
    let m = 10f64.powi(6 - x.abs().log10().floor() as i32);
    (x * m).round() / m
}

pub fn build(dir: &Path, acc: &Value, tok: &Tokens, dex_doc: &Value, vaults: &Value) -> Result<Value> {
    let px = Prices::load(dir);
    let lh = read_json(dir, "lending-history.json").unwrap_or(Value::Null);
    let state = read_json(&dir.join("events"), "state.json").unwrap_or(Value::Null);
    let generated_at = acc["generated_at"].as_i64().unwrap_or_else(super::build::now);
    let start = state["dex"]["oldest_t"].as_i64().unwrap_or(generated_at - 30 * DAY).max(state["vaults"]["oldest_t"].as_i64().unwrap_or(0));
    let first_day = start.div_euclid(DAY) + 1;
    let last_day = generated_at.div_euclid(DAY) - 1;
    let block = state["dex"]["newest_slot"].as_i64().unwrap_or(0);

    // Samples: end of each full day of the window, then the snapshot.
    let mut samples: Vec<(i64, i64, i64)> = (first_day..=last_day).map(|d| (d, 0, (d + 1) * DAY - 1)).collect();
    samples.push((generated_at.div_euclid(DAY), block, generated_at));
    let n = samples.len();
    let sample_after = |ts: i64| samples.iter().position(|s| s.2 >= ts).unwrap_or(n - 1);

    // Liquidity exchange prices per token and day (lending-history: m[token] = [.., .., .., .., supply ex, borrow ex]).
    let mut exs: HashMap<String, BTreeMap<i64, (f64, f64)>> = HashMap::new();
    for p in lh["points"].as_array().into_iter().flatten() {
        let day = p["ts"].as_i64().unwrap_or(0).div_euclid(DAY);
        for (t, a) in p["m"].as_object().into_iter().flatten() {
            exs.entry(t.clone()).or_default().insert(day, (num(&a[4]), num(&a[5])));
        }
    }
    let ex_at = |mint: &str, ts: i64| -> (f64, f64) {
        exs.get(mint).and_then(|m| m.range(..=ts.div_euclid(DAY)).next_back().map(|x| *x.1)).unwrap_or((1.0, 1.0))
    };

    // DEX events: swaps (reserves, price, volume, fees) and share changes.
    let dex_by_id: HashMap<i64, &Value> = acc["dex"]["Dex"].as_array().into_iter().flatten().filter_map(|d| Some((d["dex_id"].as_i64()?, d))).collect();
    let ev = read_events(dir, &["dex", "vaults"], |v| v["p"] == "dex" && v["n"] != "LogSwap" && v["n"] != "LogArbitrage");
    struct Swap {
        t: i64,
        r0: f64,
        r1: f64,
        price: f64,
        vol_usd: f64,
        fee_usd: f64,
    }
    let mut swaps: HashMap<i64, Vec<Swap>> = HashMap::new();
    let mut share_moves: HashMap<i64, Vec<(i64, f64, f64)>> = HashMap::new(); // t, col shares delta, debt shares delta
    for e in &ev {
        let Some(id) = e["d"]["dex_id"].as_i64() else { continue };
        let Some(d) = dex_by_id.get(&id) else { continue };
        let t = e["t"].as_i64().unwrap_or(0);
        let sh = num(&e["d"]["shares"]) / NORM;
        let name = e["n"].as_str().unwrap_or_default();
        match name {
            "LogSwapInfo" => {
                let (t0, t1) = (d["token_0"].as_str().unwrap_or_default(), d["token_1"].as_str().unwrap_or_default());
                let (s0, s1) = (10f64.powi(tok.decimals(t0)), 10f64.powi(tok.decimals(t1)));
                let mint_in = if e["d"]["swap_0_to_1"] == true { t0 } else { t1 };
                let s_in = if mint_in == t0 { s0 } else { s1 };
                let p_in = px.at(mint_in, t).or_else(|| tok.price(mint_in)).unwrap_or(0.0);
                swaps.entry(id).or_default().push(Swap {
                    t,
                    r0: num(&e["d"]["reserves_token_0"]) / s0,
                    r1: num(&e["d"]["reserves_token_1"]) / s1,
                    price: num(&e["d"]["pool_price"]) / PX,
                    vol_usd: num(&e["d"]["amount_in"]) / s_in * p_in,
                    fee_usd: num(&e["d"]["fee_amount_in"]) / s_in * p_in,
                });
            }
            "LogDepositColLiquidity" | "LogDepositPerfectColLiquidity" => share_moves.entry(id).or_default().push((t, sh, 0.0)),
            "LogWithdrawColLiquidity" | "LogWithdrawPerfectColLiquidity" | "LogWithdrawColInOneToken" => share_moves.entry(id).or_default().push((t, -sh, 0.0)),
            "LogBorrowDebtLiquidity" | "LogBorrowPerfectDebtLiquidity" => share_moves.entry(id).or_default().push((t, 0.0, sh)),
            "LogPaybackDebtLiquidity" | "LogPaybackPerfectDebtLiquidity" | "LogPaybackDebtInOneToken" => share_moves.entry(id).or_default().push((t, 0.0, -sh)),
            _ => {}
        }
    }
    for v in swaps.values_mut() {
        v.sort_by_key(|s| s.t);
    }

    let mut pools = Vec::new();
    for d in dex_doc["dexes"].as_array().into_iter().flatten() {
        let id = d["id"].as_i64().unwrap_or(0);
        let (t0, t1) = (d["token0"]["address"].as_str().unwrap_or_default(), d["token1"]["address"].as_str().unwrap_or_default());
        let fee_cut = 1.0 - num(&d["revenue_cut_pct"]) / 100.0;
        let (pl, pu) = (num(&d["lower_price"]), num(&d["upper_price"]));
        let col_now = [num(&d["col"]["real"][0]), num(&d["col"]["real"][1])];
        let debt_now = [num(&d["debt"]["debt"][0]), num(&d["debt"]["debt"][1])];
        let (cs_now, ds_now) = (num(&d["col"]["total_shares"]), num(&d["debt"]["total_shares"]));
        let sw = swaps.get(&id).map(Vec::as_slice).unwrap_or(&[]);
        let moves = share_moves.get(&id).cloned().unwrap_or_default();
        let r_now = sw.last().map(|s| [s.r0, s.r1]).unwrap_or([col_now[0] + debt_now[0], col_now[1] + debt_now[1]]);

        // Hourly pool price, volume and LP fees.
        let mut hours: BTreeMap<i64, (f64, f64, f64)> = BTreeMap::new();
        for s in sw {
            let h = hours.entry(s.t.div_euclid(3600)).or_insert((s.price, 0.0, 0.0));
            h.0 = s.price;
            h.1 += s.vol_usd;
            h.2 += s.fee_usd * fee_cut;
        }
        let hours: Vec<(i64, (f64, f64, f64))> = hours.into_iter().collect();

        let mut price = vec![Value::Null; n];
        let mut rv = vec![Value::Null; n];
        let mut volume = vec![Value::Null; n];
        let mut vimag = vec![Value::Null; n];
        let mut sides: [[Vec<Value>; 5]; 2] = Default::default();
        for s in sides.iter_mut() {
            for v in s.iter_mut() {
                *v = vec![Value::Null; n];
            }
        }
        struct Row {
            a: [[f64; 2]; 2],
            sh: [f64; 2],
            p: [f64; 2],
            ex: [[f64; 2]; 2],
            vim: [f64; 2],
        }
        let mut prev: Option<Row> = None;
        let mut h = 0usize;
        for i in 0..n {
            let ts = samples[i].2;
            // Reserves at the sample: last swap before it, else the first one after it.
            let idx = sw.partition_point(|s| s.t <= ts);
            let sref = if idx > 0 { sw.get(idx - 1) } else { sw.first() };
            let (r, pool_price) = match sref {
                Some(s) if i + 1 < n => ([s.r0, s.r1], s.price),
                _ => (r_now, num(&d["price"])),
            };
            let later: (f64, f64) = moves.iter().filter(|m| m.0 > ts).fold((0.0, 0.0), |a, m| (a.0 + m.1, a.1 + m.2));
            let sh = [(cs_now - later.0).max(0.0), (ds_now - later.1).max(0.0)];
            // The swap reserves hold both sides: the debt side's real reserves follow its shares, the collateral
            // takes the rest (a pool without collateral shares is all debt).
            let mut col = [0.0; 2];
            let mut debt = [0.0; 2];
            for k in 0..2 {
                let dr_now = if ds_now > 0.0 { (r_now[k] - col_now[k]).max(0.0) } else { 0.0 };
                let dr = if cs_now <= 0.0 { r[k] } else if ds_now > 0.0 { dr_now * sh[1] / ds_now } else { 0.0 };
                col[k] = if cs_now > 0.0 { (r[k] - dr).max(0.0) } else { 0.0 };
                // Debt per share keeps today's composition: only the number of debt shares moves.
                let tk = if k == 0 { t0 } else { t1 };
                let bex_now = ex_at(tk, generated_at).1;
                let growth = if bex_now > 0.0 { ex_at(tk, ts).1 / bex_now } else { 1.0 };
                debt[k] = if ds_now > 0.0 { debt_now[k] * sh[1] / ds_now * growth } else { 0.0 };
            }
            // A side with almost no shares carries the estimation error of the other side: left out.
            let sh = [if sh[0] < 0.01 * cs_now { 0.0 } else { sh[0] }, if sh[1] < 0.01 * ds_now { 0.0 } else { sh[1] }];
            let (Some(p0), Some(p1)) = (px.at(t0, ts).or_else(|| tok.price(t0)), px.at(t1, ts).or_else(|| tok.price(t1))) else { continue };
            price[i] = json!(r7(pool_price));
            let im_c = super::dex::imaginary(col[0], col[1], pl, pu);
            let im_d = super::dex::imaginary(debt[0], debt[1], pl, pu);
            let vim = [im_c[0] * p0 + im_c[1] * p1, im_d[0] * p0 + im_d[1] * p1];
            vimag[i] = json!([r7(vim[0]), r7(vim[1])]);
            let (e0, e1) = (ex_at(t0, ts), ex_at(t1, ts));
            let row = Row { a: [col, debt], sh, p: [p0, p1], ex: [[e0.0, e1.0], [e0.1, e1.1]], vim };
            for k in 0..2 {
                if row.sh[k] > 0.0 {
                    let (a0, a1) = (row.a[k][0] / row.sh[k], row.a[k][1] / row.sh[k]);
                    sides[k][0][i] = json!(r7(a0 * p0 + a1 * p1));
                    sides[k][1][i] = json!(r7(a0));
                    sides[k][2][i] = json!(r7(a1));
                    sides[k][3][i] = json!(r7(row.sh[k]));
                }
            }
            // Interval (previous sample, this one]: realized variance, volume and LP fees.
            let t_prev = if i > 0 { samples[i - 1].2 } else { i64::MIN / 2 };
            let (mut var, mut vol, mut fees) = (0.0, 0.0, 0.0);
            while h < hours.len() && hours[h].0 * 3600 + 3599 <= t_prev {
                h += 1;
            }
            let mut j = h;
            while j < hours.len() && hours[j].0 * 3600 <= ts {
                if j > 0 {
                    let x = (hours[j].1.0 / hours[j - 1].1.0).ln();
                    if x.is_finite() {
                        var += x * x;
                    }
                }
                vol += hours[j].1.1;
                fees += hours[j].1.2;
                j += 1;
            }
            if let Some(q) = &prev {
                rv[i] = json!(r7(var));
                volume[i] = json!(r7(vol));
                let vtot = q.vim[0] + q.vim[1];
                for k in 0..2 {
                    if q.sh[k] <= 0.0 || row.sh[k] <= 0.0 {
                        continue;
                    }
                    let (a0, a1) = (q.a[k][0] / q.sh[k], q.a[k][1] / q.sh[k]);
                    let sign = if k == 0 { 1.0 } else { -1.0 };
                    let pr = sign * (a0 * (row.p[0] - q.p[0]) + a1 * (row.p[1] - q.p[1]));
                    let g = |new: f64, old: f64| if old > 0.0 { new / old - 1.0 } else { 0.0 };
                    let int = sign * (a0 * g(row.ex[k][0], q.ex[k][0]) * row.p[0] + a1 * g(row.ex[k][1], q.ex[k][1]) * row.p[1]);
                    let w = if vtot > 0.0 { q.vim[k] / vtot } else { 0.0 };
                    let fe = fees * w / q.sh[k];
                    let lvr = var / 8.0 * q.vim[k] / q.sh[k];
                    let v_prev = (q.a[k][0] * q.p[0] + q.a[k][1] * q.p[1]) / q.sh[k];
                    let v_now = (row.a[k][0] * row.p[0] + row.a[k][1] * row.p[1]) / row.sh[k];
                    let resid = sign * (v_now - v_prev) - pr - int - fe + lvr;
                    let c = [pr, int, fe, lvr, resid];
                    if c.iter().all(|x| x.is_finite()) {
                        sides[k][4][i] = json!(c.map(r7));
                    }
                }
            }
            prev = Some(row);
        }
        let side = |k: usize| json!({ "v": sides[k][0], "a0": sides[k][1], "a1": sides[k][2], "shares": sides[k][3], "c": sides[k][4] });
        pools.push(json!({
            "id": id, "address": d["address"], "token0": d["token0"]["symbol"], "token1": d["token1"]["symbol"],
            "fee_pct": d["fee_pct"], "revenue_cut_pct": d["revenue_cut_pct"],
            "price": price, "rv": rv, "volume": volume, "vimag": vimag, "col": side(0), "debt": side(1),
        }));
    }

    // Positions of the smart vaults: operations from vault LogOperate (vault and NFT from LogUserPosition).
    let cfgs: HashMap<i64, &Value> = acc["vaults"]["VaultConfig"].as_array().into_iter().flatten().filter_map(|c| Some((c["vault_id"].as_i64()?, c))).collect();
    let states: HashMap<i64, &Value> = acc["vaults"]["VaultState"].as_array().into_iter().flatten().filter_map(|c| Some((c["vault_id"].as_i64()?, c))).collect();
    let smart: HashMap<i64, &Value> = vaults["vaults"].as_array().into_iter().flatten()
        .filter(|v| v["collateral"]["smart"] == true || v["debt"]["smart"] == true).filter_map(|v| Some((v["id"].as_i64()?, v))).collect();
    let vev = read_events(dir, &["vaults"], |v| v["p"] == "vaults" && (v["n"] == "LogOperate" || v["n"] == "LogUserPosition"));
    let mut up: HashMap<(String, i64), Vec<(i64, i64, i64, String)>> = HashMap::new();
    for e in vev.iter().filter(|e| e["n"] == "LogUserPosition") {
        let d = &e["d"];
        up.entry((e["s"].as_str().unwrap_or_default().to_owned(), e["ix"].as_i64().unwrap_or(0))).or_default()
            .push((e["k"].as_i64().unwrap_or(0), d["vault_id"].as_i64().unwrap_or(-1), d["nft_id"].as_i64().unwrap_or(-1), d["user"].as_str().unwrap_or_default().to_owned()));
    }
    let dec_of = |v: &Value, side: &str| -> f64 {
        let s = &v[side];
        if s["smart"] == true { 9.0 } else { tok.decimals(s["tokens"][0].as_str().unwrap_or_default()) as f64 }
    };
    let mut ops: BTreeMap<(i64, i64), Vec<(usize, i64, i64, f64, f64, u8)>> = BTreeMap::new();
    let mut owner: HashMap<(i64, i64), String> = HashMap::new();
    let mut opevs: Vec<&Value> = vev.iter().filter(|e| e["n"] == "LogOperate").collect();
    opevs.sort_by_key(|e| (e["t"].as_i64().unwrap_or(0), e["k"].as_i64().unwrap_or(0)));
    for e in opevs {
        let Some(list) = up.get(&(e["s"].as_str().unwrap_or_default().to_owned(), e["ix"].as_i64().unwrap_or(0))) else { continue };
        let k = e["k"].as_i64().unwrap_or(0);
        let Some((_, vid, nft, user)) = list.iter().filter(|x| x.0 < k).max_by_key(|x| x.0).or(list.first()) else { continue };
        let Some(v) = smart.get(vid) else { continue };
        let (c, dd) = (num(&e["d"]["new_col"]), num(&e["d"]["new_debt"]));
        if c.abs() > 1e30 || dd.abs() > 1e30 {
            continue;
        }
        let t = e["t"].as_i64().unwrap_or(0);
        ops.entry((*vid, *nft)).or_default().push((sample_after(t), t, e["slot"].as_i64().unwrap_or(0), c / 10f64.powf(dec_of(v, "collateral")), dd / 10f64.powf(dec_of(v, "debt")), 0));
        owner.insert((*vid, *nft), user.clone());
    }
    let pos_doc = read_json(dir, "positions.json").unwrap_or(Value::Null);
    let mut positions = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for p in pos_doc["Position"].as_array().into_iter().flatten() {
        let vid = p["vault_id"].as_i64().unwrap_or(-1);
        let Some(v) = smart.get(&vid) else { continue };
        let (Some(cfg), Some(st)) = (cfgs.get(&vid), states.get(&vid)) else { continue };
        let nft = p["nft_id"].as_i64().unwrap_or(0);
        seen.insert((vid, nft));
        let c_raw = num(&p["supply_amount"]);
        let d_raw = if num(&p["is_supply_only_position"]) > 0.0 { 0.0 } else { (c_raw * 1.0015f64.powi(p["tick"].as_i64().unwrap_or(0) as i32) - num(&p["dust_debt_amount"])).max(0.0) };
        let cur_c = c_raw * num(&st["vault_supply_exchange_price"]) / 1e12 / NORM;
        let cur_d = d_raw * num(&st["vault_borrow_exchange_price"]) / 1e12 / NORM;
        let mut list = ops.remove(&(vid, nft)).unwrap_or_default();
        if list.is_empty() && cur_c == 0.0 && cur_d == 0.0 {
            continue;
        }
        // Balance held before the window (or changed without an operation): one opening entry at the first sample.
        let (sc, sd): (f64, f64) = list.iter().fold((0.0, 0.0), |a, o| (a.0 + o.3, a.1 + o.4));
        let (dc, ddb) = (cur_c - sc, cur_d - sd);
        let tol = |a: f64, b: f64| 1e-6 * a.abs().max(b.abs()).max(1e-9);
        if dc.abs() > tol(cur_c, sc) || ddb.abs() > tol(cur_d, sd) {
            list.insert(0, (0, samples[0].2, 0, dc, ddb, 1));
        }
        let leg = |side: &str, key: &str, cur: f64| {
            let s = &v[side];
            if s["smart"] == true {
                json!({ "kind": "smart", "dex": cfg[key], "token": null, "current": r7(cur) })
            } else {
                json!({ "kind": "normal", "dex": null, "token": s["label"], "current": r7(cur) })
            }
        };
        positions.push(json!({
            "nft": nft, "vault_id": vid, "vault": v["address"], "vault_type": v["vault_type"],
            "owner": owner.get(&(vid, nft)).cloned().unwrap_or_else(|| p["position_mint"].as_str().unwrap_or_default().to_owned()),
            "col": leg("collateral", "supply_token", cur_c), "debt": leg("debt", "borrow_token", cur_d),
            "ops": list.iter().map(|o| json!([o.0, o.1, o.2, r7(o.3), r7(o.4), o.5])).collect::<Vec<_>>(),
        }));
    }
    positions.sort_by_key(|p| (-p["vault_id"].as_i64().unwrap_or(0), -p["nft"].as_i64().unwrap_or(0)));

    Ok(json!({
        "generated_at": generated_at, "chain_id": "solana", "block": block, "block_timestamp": generated_at,
        "samples": samples.iter().map(|s| json!([s.0, s.1, s.2])).collect::<Vec<_>>(),
        "pools": pools, "positions": positions,
        "notes": [
            "Positions: position NFTs of the smart vaults (smart collateral or smart debt), from vault LogOperate events over the scanned window; a smart leg counts DEX shares. Only the DEX legs get a P&L.",
            "Pool samples: one per day at the end of the UTC day plus the snapshot, rebuilt from events because Solana has no archive state: token amounts from the reserves of the last swap (LogSwapInfo), the debt side following its shares (debt per share keeps today's composition and grows with the borrow exchange prices), a side with under 1% of today's shares left out, total shares from today's shares minus the later deposit, withdraw, borrow and payback events. USD prices: DefiLlama hourly, else daily.",
            "P&L per share between two samples: price (start token amounts × price change), interest (Liquidity exchange prices), fees (fees actually paid × (1 − revenue cut), split between the collateral and debt pools by the value of their imaginary reserves), LVR (σ²/8 × value of the imaginary reserves, σ² = realized variance of the hourly swap price) and a residual that closes the gap with the actual change in value per share.",
            "A position held before the window starts with an adjustment at the first sample: its P&L is measured from the window start. Shares gained or lost without an operation (liquidations) fall into the same entry.",
            "Imaginary reserves use today's price range of each pool. LVR is an expected loss under a diffusion model, not measured trade by trade.",
        ],
    }))
}
