//! Event scan of the Jupiter Lend programs: `getSignaturesForAddress` (newest first) then `getTransaction`,
//! Anchor events decoded from the `Program data:` log lines of our programs.
//!
//! Output, per scanned program, in `<out>/solana/events/`:
//!  - `<key>.jsonl.gz`: one JSON object per event, gzip members appended page by page
//!    `{ s: signature, t: block time, slot, ix: top-level instruction index, k: event index in the tx,
//!       p: emitting program key, n: event name, d: decoded fields }`
//!    A transaction touching several of our programs (a vault operate calls Liquidity) has all its events
//!    in the file of the program that was scanned; the same transaction can appear in two files.
//!  - `state.json`: per program, the newest and oldest signatures processed, so runs are incremental
//!    (catch-up to the newest signature, then backfill until `--days`).

use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use base64::Engine;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::idl::Idl;
use super::rpc::{Rpc, SigInfo};
use super::PROGRAMS;

#[derive(Default, Serialize, Deserialize, Clone)]
struct ProgState {
    newest: Option<String>,
    newest_t: Option<i64>,
    oldest: Option<String>,
    oldest_t: Option<i64>,
    /// The program's first transaction was reached: no older history exists.
    start_reached: bool,
    txs: u64,
    events: u64,
    failed_txs: u64,
    truncated_logs: u64,
    #[serde(default)]
    newest_slot: Option<u64>,
    #[serde(default)]
    oldest_slot: Option<u64>,
}

pub struct Decoders {
    by_program: HashMap<&'static str, (&'static str, Idl)>,
}

impl Decoders {
    pub fn load() -> Result<Self> {
        let mut by_program = HashMap::new();
        for p in PROGRAMS {
            by_program.insert(p.id, (p.key, Idl::parse(p.idl).with_context(|| format!("IDL {}", p.key))?));
        }
        Ok(Self { by_program })
    }

    /// Events of our programs in a `getTransaction` result. The emitting program is tracked with the
    /// invoke stack of the logs. Returns the events and whether the logs were truncated.
    pub fn tx_events(&self, tx: &Value) -> (Vec<(usize, &'static str, String, Value)>, bool) {
        let mut out = Vec::new();
        let mut stack: Vec<&str> = Vec::new();
        let mut ix: i64 = -1;
        let mut truncated = false;
        let logs = tx["meta"]["logMessages"].as_array();
        for l in logs.into_iter().flatten().filter_map(Value::as_str) {
            if let Some(rest) = l.strip_prefix("Program ") {
                if let Some((prog, tail)) = rest.split_once(' ') {
                    if tail.starts_with("invoke [") {
                        if tail == "invoke [1]" {
                            ix += 1;
                        }
                        stack.push(prog);
                        continue;
                    }
                    if tail == "success" || tail.starts_with("failed") {
                        stack.pop();
                        continue;
                    }
                }
                if let Some(b64) = l.strip_prefix("Program data: ") {
                    let Some(top) = stack.last() else { continue };
                    let Some((key, idl)) = self.by_program.get(top) else { continue };
                    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else { continue };
                    if let Some(Ok((name, data))) = idl.decode_event(&bytes) {
                        out.push((ix.max(0) as usize, *key, name, data));
                    }
                }
            } else if l.starts_with("Log truncated") {
                truncated = true;
            }
        }
        (out, truncated)
    }
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

fn load_state(path: &Path) -> BTreeMap<String, ProgState> {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_state(path: &Path, st: &BTreeMap<String, ProgState>) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(st)?)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// Decodes fetched transactions and appends their events as one gzip member.
fn emit(dec: &Decoders, txs: &[(String, u64, Option<i64>, Value)], file: &Path, st: &mut ProgState) -> Result<()> {
    let mut lines = Vec::new();
    for (sig, slot, block_time, tx) in txs {
        let (events, truncated) = dec.tx_events(tx);
        st.txs += 1;
        if truncated {
            st.truncated_logs += 1;
        }
        let t = tx["blockTime"].as_i64().or(*block_time);
        for (k, (ix, p, n, d)) in events.into_iter().enumerate() {
            let line = json!({ "s": sig, "t": t, "slot": slot, "ix": ix, "k": k, "p": p, "n": n, "d": d });
            serde_json::to_writer(&mut lines, &line)?;
            lines.push(b'\n');
            st.events += 1;
        }
    }
    if !lines.is_empty() {
        let f = OpenOptions::new().create(true).append(true).open(file)?;
        let mut gz = flate2::write::GzEncoder::new(f, flate2::Compression::default());
        gz.write_all(&lines)?;
        gz.finish()?.sync_all()?;
    }
    Ok(())
}

/// Fetches the transactions of `sigs` one by one (failed ones are skipped) and emits their events.
async fn process(rpc: &Rpc, dec: &Decoders, sigs: &[SigInfo], file: &Path, st: &mut ProgState) -> Result<()> {
    let ok: Vec<&SigInfo> = sigs.iter().filter(|s| s.err.is_none()).collect();
    let mut results = futures::stream::iter(ok.iter().map(|s| async move { (s, rpc.transaction(&s.signature).await) })).buffered(16);
    let mut txs = Vec::new();
    while let Some((s, res)) = results.next().await {
        match res {
            Ok(tx) if !tx.is_null() => txs.push((s.signature.clone(), s.slot, s.block_time, tx)),
            Ok(_) => st.failed_txs += 1,
            Err(e) => {
                eprintln!("  tx {}: {e:#}", s.signature);
                st.failed_txs += 1;
            }
        }
    }
    emit(dec, &txs, file, st)
}

/// Fast path (Helius `getTransactionsForAddress`): 100 full successful transactions per call, newest first,
/// bounded by slots. Calls `on_page` after each page with the oldest transaction of the page.
async fn fetch_range(
    rpc: &Rpc,
    dec: &Decoders,
    address: &str,
    slot_filter: Value,
    block_time_gte: Option<i64>,
    file: &Path,
    st: &mut ProgState,
    mut on_page: impl FnMut(&mut ProgState, &str, u64, Option<i64>) -> Result<()>,
) -> Result<bool> {
    let mut token: Option<String> = None;
    let started = now();
    let txs0 = st.txs;
    let mut pages = 0u64;
    loop {
        let mut filters = json!({ "status": "succeeded", "slot": slot_filter });
        if let Some(t) = block_time_gte {
            filters["blockTime"] = json!({ "gte": t });
        }
        let mut cfg = json!({ "transactionDetails": "full", "sortOrder": "desc", "limit": 100, "encoding": "json",
                              "maxSupportedTransactionVersion": 1, "filters": filters });
        if let Some(tk) = &token {
            cfg["paginationToken"] = json!(tk);
        }
        let res = rpc.call("getTransactionsForAddress", json!([address, cfg])).await?;
        let data = res["data"].as_array().cloned().unwrap_or_default();
        let txs: Vec<(String, u64, Option<i64>, Value)> = data
            .into_iter()
            .map(|tx| {
                let sig = tx["transaction"]["signatures"][0].as_str().unwrap_or_default().to_owned();
                let slot = tx["slot"].as_u64().unwrap_or(0);
                let t = tx["blockTime"].as_i64();
                (sig, slot, t, tx)
            })
            .collect();
        emit(dec, &txs, file, st)?;
        if let Some((sig, slot, t, _)) = txs.last() {
            on_page(st, sig, *slot, *t)?;
        }
        pages += 1;
        token = res["paginationToken"].as_str().map(str::to_owned);
        if pages % 20 == 0 || token.is_none() {
            let elapsed = (now() - started).max(1) as f64;
            let at = st.oldest_t.map(|t| format!(", reached {:.1} days back", (now() - t) as f64 / 86400.0)).unwrap_or_default();
            eprintln!("  {} txs, {} events, {} truncated logs{at}, {:.0} tx/s", st.txs, st.events, st.truncated_logs, (st.txs - txs0) as f64 / elapsed);
        }
        if token.is_none() || txs.is_empty() {
            return Ok(true);
        }
    }
}

async fn slot_of(rpc: &Rpc, sig: &str) -> Result<Option<u64>> {
    let r = rpc.call("getSignatureStatuses", json!([[sig], { "searchTransactionHistory": true }])).await?;
    Ok(r["value"][0]["slot"].as_u64())
}

/// Same as `scan` with `getTransactionsForAddress`: catch-up above the newest slot, then backfill below the
/// oldest slot down to `cutoff`. Shares the state format with `scan`, so both modes can alternate.
async fn scan_fast(rpc: &Rpc, dec: &Decoders, key: &str, file_key: &str, id: &str, cutoff: i64, dir: &Path, state_path: &Path, states: &mut BTreeMap<String, ProgState>) -> Result<()> {
    let file = dir.join(format!("{file_key}.jsonl.gz"));
    let mut st = states.get(key).cloned().unwrap_or_default();
    if st.newest_slot.is_none() {
        if let Some(s) = st.newest.clone() {
            st.newest_slot = slot_of(rpc, &s).await?;
        }
    }
    if st.oldest_slot.is_none() {
        if let Some(s) = st.oldest.clone() {
            st.oldest_slot = slot_of(rpc, &s).await?;
        }
    }

    // 1. catch-up, newest first: the newest bound only moves once the whole range is done
    if let Some(top) = st.newest_slot {
        eprintln!("{key}: catch-up above slot {top}");
        let mut first: Option<(String, u64, Option<i64>)> = None;
        let mut grab = |_: &mut ProgState, _: &str, _: u64, _: Option<i64>| Ok(());
        // remember the newest transaction seen (first page's first entry) through a probe call
        let probe = rpc
            .call("getTransactionsForAddress", json!([id, { "transactionDetails": "signatures", "sortOrder": "desc", "limit": 1, "filters": { "status": "succeeded", "slot": { "gt": top } } }]))
            .await?;
        if let Some(p) = probe["data"].as_array().and_then(|a| a.first()) {
            first = Some((p["signature"].as_str().unwrap_or_default().to_owned(), p["slot"].as_u64().unwrap_or(0), p["blockTime"].as_i64()));
        }
        if let Some((sig, slot, t)) = first {
            fetch_range(rpc, dec, id, json!({ "gt": top, "lte": slot }), None, &file, &mut st, &mut grab).await?;
            st.newest = Some(sig);
            st.newest_slot = Some(slot);
            st.newest_t = t;
            states.insert(key.to_owned(), st.clone());
            save_state(state_path, states)?;
        }
    }

    // 2. backfill below the oldest slot
    if !(st.start_reached || st.oldest_t.is_some_and(|t| t < cutoff)) {
        let below = st.oldest_slot;
        eprintln!("{key}: backfill {}", below.map(|b| format!("below slot {b}")).unwrap_or_else(|| "from the newest transaction".into()));
        let slot_filter = match below {
            Some(b) => json!({ "lt": b }),
            None => json!({ "gte": 0 }),
        };
        let states_ref = &mut *states;
        let reached = fetch_range(rpc, dec, id, slot_filter, Some(cutoff), &file, &mut st, |st, sig, slot, t| {
            if st.newest.is_none() {
                // first page of a fresh scan: its newest transaction is not known here, take the page's oldest
                // as a lower bound; the catch-up of the next run covers the rest
                st.newest = Some(sig.to_owned());
                st.newest_slot = Some(slot);
                st.newest_t = t;
            }
            st.oldest = Some(sig.to_owned());
            st.oldest_slot = Some(slot);
            st.oldest_t = t;
            states_ref.insert(key.to_owned(), st.clone());
            save_state(state_path, states_ref)
        })
        .await?;
        if reached {
            // the range ended: either the cutoff or the program's first transaction
            if st.oldest_t.is_none_or(|t| t >= cutoff + 86400) {
                st.start_reached = true;
            }
            st.oldest_t = Some(st.oldest_t.map_or(cutoff, |t| t.min(cutoff)));
        }
    }
    states.insert(key.to_owned(), st);
    save_state(state_path, states)?;
    Ok(())
}

/// Scans the signatures of one address (a program or an account): catch-up from the newest processed
/// signature, then backfill down to `cutoff`. `key` names the state entry, `file_key` the output file.
async fn scan(rpc: &Rpc, dec: &Decoders, key: &str, file_key: &str, id: &str, cutoff: i64, dir: &Path, state_path: &Path, states: &mut BTreeMap<String, ProgState>) -> Result<()> {
    let state_path = state_path.to_path_buf();
    let file = dir.join(format!("{file_key}.jsonl.gz"));
    let mut st = states.get(key).cloned().unwrap_or_default();

    // 1. catch-up: signatures newer than the newest processed one, processed oldest first
    if let Some(newest) = st.newest.clone() {
        let mut fresh: Vec<SigInfo> = Vec::new();
        let mut before: Option<String> = None;
        loop {
            let page = rpc.signatures(id, before.as_deref(), Some(&newest)).await?;
            if page.is_empty() {
                break;
            }
            before = page.last().map(|s| s.signature.clone());
            fresh.extend(page);
        }
        fresh.reverse();
        eprintln!("{key}: catch-up, {} new signatures", fresh.len());
        for chunk in fresh.chunks(1000) {
            process(rpc, dec, chunk, &file, &mut st).await?;
            let last = chunk.last().unwrap();
            st.newest = Some(last.signature.clone());
            st.newest_t = last.block_time;
            states.insert(key.to_owned(), st.clone());
            save_state(&state_path, states)?;
        }
    }

    // 2. backfill: older than the oldest processed signature, down to the cutoff
    let mut done = st.start_reached || st.oldest_t.is_some_and(|t| t < cutoff);
    let started = now();
    let txs0 = st.txs;
    let mut pages = 0u64;
    while !done {
        let page = rpc.signatures(id, st.oldest.as_deref(), None).await?;
        if page.is_empty() {
            st.start_reached = true;
            break;
        }
        if st.newest.is_none() {
            st.newest = Some(page[0].signature.clone());
            st.newest_t = page[0].block_time;
        }
        let keep: Vec<SigInfo> = page.iter().filter(|s| s.block_time.is_none_or(|t| t >= cutoff)).cloned().collect();
        done = keep.len() < page.len() || page.len() < 1000;
        if page.len() < 1000 && keep.len() == page.len() {
            st.start_reached = true;
        }
        process(rpc, dec, &keep, &file, &mut st).await?;
        let last = page.last().unwrap();
        st.oldest = Some(last.signature.clone());
        st.oldest_t = last.block_time;
        states.insert(key.to_owned(), st.clone());
        save_state(&state_path, states)?;
        pages += 1;
        if pages % 5 == 0 || done {
            let reached = st.oldest_t.unwrap_or(0);
            let span = (st.newest_t.unwrap_or(reached) - reached) as f64 / 86400.0;
            let target = (st.newest_t.unwrap_or(reached) - cutoff) as f64 / 86400.0;
            let elapsed = (now() - started).max(1) as f64;
            eprintln!(
                "{key}: {:.1}/{:.0} days, {} txs, {} events, {} failed, {} truncated logs, {:.1} tx/s",
                span, target, st.txs, st.events, st.failed_txs, st.truncated_logs, (st.txs - txs0) as f64 / elapsed
            );
        }
    }
    states.insert(key.to_owned(), st);
    save_state(&state_path, states)?;
    Ok(())
}

pub async fn run(rpc: &Rpc, keys: &[String], days: f64, out: &Path, fast: bool) -> Result<()> {
    let dir: PathBuf = out.join("solana").join("events");
    std::fs::create_dir_all(&dir)?;
    let dec = Decoders::load()?;
    let cutoff = now() - (days * 86400.0) as i64;
    let state_path = dir.join("state.json");
    let mut states = load_state(&state_path);
    for key in keys {
        let p = PROGRAMS.iter().find(|p| p.key == key).with_context(|| format!("unknown program {key}"))?;
        if fast {
            scan_fast(rpc, &dec, p.key, p.key, p.id, cutoff, &dir, &state_path, &mut states).await?;
        } else {
            scan(rpc, &dec, p.key, p.key, p.id, cutoff, &dir, &state_path, &mut states).await?;
        }
    }
    Ok(())
}

/// Targeted scans of sparse accounts (full history by default): `(file_key, address)` pairs. Events of all
/// our programs in their transactions go to `<file_key>.jsonl.gz`; the state key is `<file_key>:<address>`,
/// in `state-targets.json` (separate from `state.json` so a program scan can run at the same time).
pub async fn run_targets(rpc: &Rpc, targets: &[(String, String)], days: f64, out: &Path) -> Result<()> {
    let dir: PathBuf = out.join("solana").join("events");
    std::fs::create_dir_all(&dir)?;
    let dec = Decoders::load()?;
    let cutoff = now() - (days * 86400.0) as i64;
    let state_path = dir.join("state-targets.json");
    let mut states = load_state(&state_path);
    for (file_key, addr) in targets {
        scan(rpc, &dec, &format!("{file_key}:{addr}"), file_key, addr, cutoff, &dir, &state_path, &mut states).await?;
    }
    Ok(())
}
