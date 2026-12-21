//! Client de l'API REST Fluid (`api.fluid.instadapp.io`).
//!
//! L'API renvoie les nombres sous forme de chaînes en unités brutes. On ne type que les champs
//! utilisés par le dashboard ; le reste du JSON est ignoré.

use std::collections::HashMap;

use anyhow::{Context, Result};
use serde::Deserialize;

const BASE: &str = "https://api.fluid.instadapp.io";

/// Métadonnées d'un token telles que l'API les donne (prix en USD).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiToken {
    pub address: String,
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(default)]
    pub decimals: Option<u8>,
    #[serde(default)]
    pub price: Option<String>,
    #[serde(default)]
    pub logo_url: Option<String>,
}

impl ApiToken {
    pub fn price_usd(&self) -> Option<f64> {
        self.price.as_deref()?.parse().ok()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LendingResponse {
    pub data: Vec<FToken>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FToken {
    pub address: String,
    pub symbol: String,
    pub decimals: u8,
    pub asset: ApiToken,
    pub total_assets: String,
    pub supply_rate: String,
    pub rewards_rate: String,
    pub total_rate: String,
}

/// Paire token0/token1 : pour un vault T1, seul token0 est renseigné
/// (token1 vaut l'adresse zéro). Pour un vault smart, ce sont les deux tokens du DEX.
#[derive(Debug, Deserialize)]
pub struct TokenPair {
    pub token0: ApiToken,
    pub token1: ApiToken,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Vault {
    pub id: String,
    #[serde(rename = "type")]
    pub vault_type: String,
    pub address: String,
    pub supply_token: TokenPair,
    pub borrow_token: TokenPair,
    pub total_supply: String,
    pub total_borrow: String,
    pub collateral_factor: u32,
    pub liquidation_threshold: u32,
    pub liquidation_max_limit: u32,
    pub liquidation_penalty: u32,
    pub total_positions: String,
    /// Free-text description of the vault oracle (e.g. "Uses wstETH to ETH contract pricing…").
    #[serde(default)]
    pub oracle_description: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DexApy {
    #[serde(default)]
    pub trading_apy: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Dex {
    pub id: String,
    pub address: String,
    pub token0: ApiToken,
    pub token1: ApiToken,
    pub total_supply_shares: String,
    pub total_borrow_shares: String,
    pub apy: DexApy,
}

pub struct ApiSnapshot {
    pub ftokens: Vec<FToken>,
    pub vaults: Vec<Vault>,
    pub dexes: Vec<Dex>,
}

impl ApiSnapshot {
    /// Tous les tokens vus dans l'API, indexés par adresse en minuscules.
    pub fn token_index(&self) -> HashMap<String, ApiToken> {
        let mut map = HashMap::new();
        let mut add = |t: &ApiToken| {
            if t.price.is_some() {
                map.entry(t.address.to_lowercase()).or_insert_with(|| t.clone());
            }
        };
        for f in &self.ftokens {
            add(&f.asset);
        }
        for v in &self.vaults {
            for t in [&v.supply_token.token0, &v.supply_token.token1, &v.borrow_token.token0, &v.borrow_token.token1] {
                add(t);
            }
        }
        for d in &self.dexes {
            add(&d.token0);
            add(&d.token1);
        }
        map
    }
}

async fn get<T: for<'de> Deserialize<'de>>(client: &reqwest::Client, path: &str) -> Result<T> {
    let url = format!("{BASE}{path}");
    let resp = client.get(&url).send().await.with_context(|| format!("GET {url}"))?;
    let resp = resp.error_for_status().with_context(|| format!("GET {url}"))?;
    resp.json::<T>().await.with_context(|| format!("décodage JSON de {url}"))
}

pub async fn fetch(client: &reqwest::Client, chain_id: u64) -> Result<ApiSnapshot> {
    let (lending_path, vaults_path, dexes_path) = (
        format!("/v2/lending/{chain_id}/tokens"),
        format!("/v2/borrowing/{chain_id}/vaults"),
        format!("/v2/{chain_id}/dexes"),
    );
    let (lending, vaults, dexes) = tokio::try_join!(
        get::<LendingResponse>(client, &lending_path),
        get::<Vec<Vault>>(client, &vaults_path),
        get::<Vec<Dex>>(client, &dexes_path),
    )?;
    Ok(ApiSnapshot { ftokens: lending.data, vaults, dexes })
}
