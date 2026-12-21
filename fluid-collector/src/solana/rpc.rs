//! Rate-limited Solana JSON-RPC client.
//!
//! The URL usually carries an API key (`?api-key=`): errors are built with `without_url()` so the key
//! never reaches the console or a file.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Semaphore};
use tokio::time::Instant;

pub struct Rpc {
    http: reqwest::Client,
    url: String,
    gap: Duration,
    next: Mutex<Instant>,
    sem: Semaphore,
}

/// JSON-RPC error codes worth retrying: rate limits and transient node errors.
fn retryable(code: i64) -> bool {
    matches!(code, -32429 | -32005 | -32603 | -32000 | -32004 | -32007 | -32014 | 429)
}

impl Rpc {
    pub fn new(url: String, rps: f64, concurrency: usize) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent("fluid-collector/0.1")
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self {
            http,
            url,
            gap: Duration::from_secs_f64(1.0 / rps.max(0.1)),
            next: Mutex::new(Instant::now()),
            sem: Semaphore::new(concurrency.max(1)),
        })
    }

    /// Waits for the next request slot (global spacing of `1 / rps`).
    async fn slot(&self) {
        let at = {
            let mut n = self.next.lock().await;
            let at = (*n).max(Instant::now());
            *n = at + self.gap;
            at
        };
        tokio::time::sleep_until(at).await;
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let _permit = self.sem.acquire().await?;
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let mut delay = Duration::from_millis(500);
        let mut last = String::new();
        for _ in 0..10 {
            self.slot().await;
            match self.http.post(&self.url).json(&body).send().await {
                Ok(r) => {
                    let status = r.status();
                    if status.as_u16() == 429 || status.is_server_error() {
                        last = format!("HTTP {status}");
                    } else if !status.is_success() {
                        bail!("RPC {method}: HTTP {status}");
                    } else {
                        // A body cut by a timeout or a reset is transient: retry it like a 5xx.
                        let mut v: Value = match r.json().await {
                            Ok(v) => v,
                            Err(e) if e.is_timeout() || e.is_body() || e.is_decode() => {
                                last = format!("invalid JSON ({})", e.without_url());
                                tokio::time::sleep(delay).await;
                                delay = (delay * 2).min(Duration::from_secs(30));
                                continue;
                            }
                            Err(e) => return Err(e.without_url()).context("RPC: invalid JSON"),
                        };
                        match v.get("error") {
                            Some(e) => {
                                let code = e.get("code").and_then(Value::as_i64).unwrap_or(0);
                                if !retryable(code) {
                                    bail!("RPC {method}: {e}");
                                }
                                last = e.to_string();
                            }
                            None => return Ok(v["result"].take()),
                        }
                    }
                }
                Err(e) => last = e.without_url().to_string(),
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(30));
        }
        bail!("RPC {method}: giving up after retries ({last})")
    }

    /// One page of signatures (newest first), at most 1000.
    pub async fn signatures(&self, address: &str, before: Option<&str>, until: Option<&str>) -> Result<Vec<SigInfo>> {
        let mut cfg = json!({ "limit": 1000 });
        if let Some(b) = before {
            cfg["before"] = json!(b);
        }
        if let Some(u) = until {
            cfg["until"] = json!(u);
        }
        let v = self.call("getSignaturesForAddress", json!([address, cfg])).await?;
        Ok(serde_json::from_value(v)?)
    }

    pub async fn transaction(&self, sig: &str) -> Result<Value> {
        self.call("getTransaction", json!([sig, { "maxSupportedTransactionVersion": 1, "encoding": "json" }])).await
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SigInfo {
    pub signature: String,
    pub slot: u64,
    #[serde(default)]
    pub block_time: Option<i64>,
    #[serde(default)]
    pub err: Option<Value>,
}
