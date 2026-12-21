//! `sol-accounts`: current on-chain state of every Jupiter Lend program, read with `getProgramAccounts`
//! (one call per account type, filtered on its 8-byte discriminator) and decoded with the IDLs.
//!
//! Large accounts are `bytemuck` packed `repr(C)`: no padding, so their layout is the same as Borsh for the
//! fixed-size fields they use, and the IDL decoder reads both.
//!
//! Writes in `<out>/solana/`:
//!  - `accounts.json`: Liquidity (singleton, TokenReserve, RateModel, UserSupplyPosition, UserBorrowPosition),
//!    Lending (Lending, LendingAdmin), Vaults (VaultAdmin, VaultConfig, VaultState, VaultMetadata),
//!    DEX (DexAdmin, Dex, DexMetadata, DexPosition), plus `revenue_collector_tokens` (token accounts owned by
//!    the Liquidity revenue collector, with balances). Each entry has `_pubkey`. TokenReserve entries get
//!    `vault_balance` (tokens held by the reserve's vault) and Lending entries `f_token_supply` (jlToken shares).
//!  - `positions.json`: vault Position, Tick and Branch accounts (tens of thousands, for liquidation distance).
//! TickIdLiquidation and TickHasDebtArray are not read (bookkeeping of liquidated ticks).

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use base64::Engine;
use serde_json::{Map, Value, json};

use super::idl::Idl;
use super::rpc::Rpc;
use super::PROGRAMS;

const SPL_TOKEN: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
const SPL_TOKEN_2022: &str = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";

async fn read_type(rpc: &Rpc, program: &str, idl: &Idl, name: &str) -> Result<Vec<Value>> {
    let disc = idl.account_discriminator(name).with_context(|| format!("no account {name}"))?;
    let res = rpc
        .call(
            "getProgramAccounts",
            json!([program, { "encoding": "base64", "filters": [{ "memcmp": { "offset": 0, "bytes": bs58::encode(disc).into_string() } }] }]),
        )
        .await
        .with_context(|| format!("getProgramAccounts {name}"))?;
    let mut out = Vec::new();
    let mut bad = 0;
    for a in res.as_array().into_iter().flatten() {
        let b64 = a["account"]["data"][0].as_str().unwrap_or_default();
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else {
            bad += 1;
            continue;
        };
        match idl.decode_account(name, &bytes) {
            Ok(mut v) => {
                if let Some(m) = v.as_object_mut() {
                    m.insert("_pubkey".into(), a["pubkey"].clone());
                }
                out.push(v);
            }
            Err(_) => bad += 1,
        }
    }
    eprintln!("  {name}: {} accounts{}", out.len(), if bad > 0 { format!(", {bad} undecodable") } else { String::new() });
    Ok(out)
}

/// Token accounts owned by `owner` (both token programs), as `{ account, mint, amount, decimals }`.
async fn token_accounts(rpc: &Rpc, owner: &str) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for prog in [SPL_TOKEN, SPL_TOKEN_2022] {
        let r = rpc.call("getTokenAccountsByOwner", json!([owner, { "programId": prog }, { "encoding": "jsonParsed" }])).await?;
        for a in r["value"].as_array().into_iter().flatten() {
            let info = &a["account"]["data"]["parsed"]["info"];
            out.push(json!({
                "account": a["pubkey"],
                "mint": info["mint"],
                "amount": info["tokenAmount"]["amount"],
                "decimals": info["tokenAmount"]["decimals"],
                "token_program": prog,
            }));
        }
    }
    Ok(out)
}

/// `jsonParsed` token accounts or mints, 100 per call: account → parsed `info`.
async fn parsed_accounts(rpc: &Rpc, keys: &[String]) -> Result<Vec<(String, Value)>> {
    let mut out = Vec::new();
    for chunk in keys.chunks(100) {
        let r = rpc.call("getMultipleAccounts", json!([chunk, { "encoding": "jsonParsed" }])).await?;
        for (k, a) in chunk.iter().zip(r["value"].as_array().into_iter().flatten()) {
            out.push((k.clone(), a["data"]["parsed"]["info"].clone()));
        }
    }
    Ok(out)
}

pub async fn run(rpc: &Rpc, out: &Path) -> Result<()> {
    let dir = out.join("solana");
    std::fs::create_dir_all(&dir)?;
    let wanted: [(&str, &[&str]); 4] = [
        ("liquidity", &["Liquidity", "TokenReserve", "RateModel", "UserSupplyPosition", "UserBorrowPosition"]),
        ("lending", &["Lending", "LendingAdmin"]),
        ("vaults", &["VaultAdmin", "VaultConfig", "VaultState", "VaultMetadata"]),
        ("dex", &["DexAdmin", "Dex", "DexMetadata", "DexPosition"]),
    ];
    let mut doc = Map::new();
    doc.insert("generated_at".into(), json!(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs()));
    for (key, names) in wanted {
        let p = PROGRAMS.iter().find(|p| p.key == key).unwrap();
        let idl = Idl::parse(p.idl)?;
        eprintln!("{key}:");
        let mut m = Map::new();
        for name in names {
            m.insert((*name).to_owned(), Value::Array(read_type(rpc, p.id, &idl, name).await?));
        }
        doc.insert(key.to_owned(), Value::Object(m));
    }

    // token balance held by each Liquidity reserve (revenue = balance + borrows - supply - claims)
    let vaults: Vec<String> = doc["liquidity"]["TokenReserve"].as_array().into_iter().flatten().filter_map(|r| r["vault"].as_str().map(str::to_owned)).collect();
    let bal: std::collections::HashMap<String, Value> = parsed_accounts(rpc, &vaults).await?.into_iter().map(|(k, i)| (k, i["tokenAmount"]["amount"].clone())).collect();
    for r in doc["liquidity"]["TokenReserve"].as_array_mut().into_iter().flatten() {
        let b = r["vault"].as_str().and_then(|v| bal.get(v)).cloned().unwrap_or(Value::Null);
        r["vault_balance"] = b;
    }
    // share supply of every Lending (jlToken) mint
    let mints: Vec<String> = doc["lending"]["Lending"].as_array().into_iter().flatten().filter_map(|l| l["f_token_mint"].as_str().map(str::to_owned)).collect();
    let sup: std::collections::HashMap<String, Value> = parsed_accounts(rpc, &mints).await?.into_iter().map(|(k, i)| (k, i["supply"].clone())).collect();
    for l in doc["lending"]["Lending"].as_array_mut().into_iter().flatten() {
        let s = l["f_token_mint"].as_str().and_then(|m| sup.get(m)).cloned().unwrap_or(Value::Null);
        l["f_token_supply"] = s;
    }
    eprintln!("reserve balances: {}, jlToken supplies: {}", bal.len(), sup.len());

    // treasury: what the Liquidity revenue collector holds
    let collector = doc["liquidity"]["Liquidity"][0]["revenue_collector"].as_str().map(str::to_owned);
    if let Some(c) = collector {
        match token_accounts(rpc, &c).await {
            Ok(toks) => {
                eprintln!("revenue collector {c}: {} token accounts", toks.len());
                doc.insert("revenue_collector_tokens".into(), Value::Array(toks));
            }
            Err(e) => eprintln!("revenue collector {c}: {e:#}"),
        }
    }
    std::fs::write(dir.join("accounts.json"), serde_json::to_vec(&Value::Object(doc))?)?;

    // positions, ticks and branches (large)
    let p = PROGRAMS.iter().find(|p| p.key == "vaults").unwrap();
    let idl = Idl::parse(p.idl)?;
    eprintln!("vault positions:");
    let mut pos = Map::new();
    pos.insert("generated_at".into(), json!(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs()));
    for name in ["Position", "Tick", "Branch"] {
        pos.insert(name.to_owned(), Value::Array(read_type(rpc, p.id, &idl, name).await?));
    }
    std::fs::write(dir.join("positions.json"), serde_json::to_vec(&Value::Object(pos))?)?;
    Ok(())
}
