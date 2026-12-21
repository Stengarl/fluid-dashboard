//! Generic Borsh decoder driven by Anchor IDLs (format 0.30+: `events[].discriminator`, `types[]`).
//!
//! Integers wider than 32 bits are written as strings so no precision is lost in JSON.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

pub struct Idl {
    events: HashMap<[u8; 8], String>,
    accounts: HashMap<String, [u8; 8]>,
    types: HashMap<String, Value>,
}

struct Reader<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.p + n > self.b.len() {
            bail!("buffer too short");
        }
        let s = &self.b[self.p..self.p + n];
        self.p += n;
        Ok(s)
    }
    fn arr<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into().unwrap())
    }
}

impl Idl {
    pub fn parse(src: &str) -> Result<Self> {
        let v: Value = serde_json::from_str(src)?;
        let mut events = HashMap::new();
        for e in v["events"].as_array().into_iter().flatten() {
            let d: Vec<u8> = serde_json::from_value(e["discriminator"].clone())?;
            let d: [u8; 8] = d.try_into().ok().context("discriminator is not 8 bytes")?;
            events.insert(d, e["name"].as_str().unwrap_or_default().to_owned());
        }
        let mut accounts = HashMap::new();
        for a in v["accounts"].as_array().into_iter().flatten() {
            let d: Vec<u8> = serde_json::from_value(a["discriminator"].clone())?;
            let d: [u8; 8] = d.try_into().ok().context("discriminator is not 8 bytes")?;
            accounts.insert(a["name"].as_str().unwrap_or_default().to_owned(), d);
        }
        let mut types = HashMap::new();
        for t in v["types"].as_array().into_iter().flatten() {
            types.insert(t["name"].as_str().unwrap_or_default().to_owned(), t["type"].clone());
        }
        Ok(Self { events, accounts, types })
    }

    /// Decodes `discriminator ‖ borsh(event)`; `None` when the discriminator is not an event of this IDL.
    pub fn decode_event(&self, data: &[u8]) -> Option<Result<(String, Value)>> {
        let d: [u8; 8] = data.get(..8)?.try_into().ok()?;
        let name = self.events.get(&d)?;
        let mut r = Reader { b: data, p: 8 };
        Some(self.defined(name, &mut r).map(|v| (name.clone(), v)))
    }

    /// Discriminator of an account type (first 8 bytes of its data).
    pub fn account_discriminator(&self, name: &str) -> Option<[u8; 8]> {
        self.accounts.get(name).copied()
    }

    /// Decodes an account's data (discriminator included) as the named account type.
    pub fn decode_account(&self, name: &str, data: &[u8]) -> Result<Value> {
        let d = self.account_discriminator(name).with_context(|| format!("unknown account {name}"))?;
        if data.get(..8) != Some(&d[..]) {
            bail!("{name}: discriminator mismatch");
        }
        self.defined(name, &mut Reader { b: data, p: 8 })
    }

    fn defined(&self, name: &str, r: &mut Reader) -> Result<Value> {
        let t = self.types.get(name).with_context(|| format!("unknown type {name}"))?;
        match t["kind"].as_str() {
            Some("struct") => self.fields(&t["fields"], r),
            Some("enum") => {
                let i = r.arr::<1>()?[0] as usize;
                let var = t["variants"].get(i).with_context(|| format!("{name}: variant {i}"))?;
                let vname = var["name"].as_str().unwrap_or_default();
                if var.get("fields").is_some_and(|f| f.as_array().is_some_and(|a| !a.is_empty())) {
                    Ok(json!({ vname: self.fields(&var["fields"], r)? }))
                } else {
                    Ok(json!(vname))
                }
            }
            k => bail!("{name}: unsupported kind {k:?}"),
        }
    }

    fn fields(&self, fields: &Value, r: &mut Reader) -> Result<Value> {
        let Some(list) = fields.as_array() else { return Ok(Value::Null) };
        // named fields → object, tuple fields → array
        if list.first().is_some_and(|f| f.get("name").is_some()) {
            let mut m = Map::new();
            for f in list {
                m.insert(f["name"].as_str().unwrap_or_default().to_owned(), self.value(&f["type"], r)?);
            }
            Ok(Value::Object(m))
        } else {
            Ok(Value::Array(list.iter().map(|t| self.value(t, r)).collect::<Result<_>>()?))
        }
    }

    fn value(&self, ty: &Value, r: &mut Reader) -> Result<Value> {
        if let Some(s) = ty.as_str() {
            return Ok(match s {
                "bool" => json!(r.arr::<1>()?[0] != 0),
                "u8" => json!(r.arr::<1>()?[0]),
                "i8" => json!(r.arr::<1>()?[0] as i8),
                "u16" => json!(u16::from_le_bytes(r.arr()?)),
                "i16" => json!(i16::from_le_bytes(r.arr()?)),
                "u32" => json!(u32::from_le_bytes(r.arr()?)),
                "i32" => json!(i32::from_le_bytes(r.arr()?)),
                "u64" => json!(u64::from_le_bytes(r.arr()?).to_string()),
                "i64" => json!(i64::from_le_bytes(r.arr()?).to_string()),
                "u128" => json!(u128::from_le_bytes(r.arr()?).to_string()),
                "i128" => json!(i128::from_le_bytes(r.arr()?).to_string()),
                "f32" => json!(f32::from_le_bytes(r.arr()?)),
                "f64" => json!(f64::from_le_bytes(r.arr()?)),
                "pubkey" | "publicKey" => json!(bs58::encode(r.take(32)?).into_string()),
                "string" => {
                    let n = u32::from_le_bytes(r.arr()?) as usize;
                    json!(String::from_utf8_lossy(r.take(n)?))
                }
                "bytes" => {
                    let n = u32::from_le_bytes(r.arr()?) as usize;
                    json!(r.take(n)?.to_vec())
                }
                other => bail!("unsupported primitive {other}"),
            });
        }
        if let Some(inner) = ty.get("vec") {
            let n = u32::from_le_bytes(r.arr()?) as usize;
            return Ok(Value::Array((0..n).map(|_| self.value(inner, r)).collect::<Result<_>>()?));
        }
        if let Some(inner) = ty.get("option") {
            return if r.arr::<1>()?[0] == 0 { Ok(Value::Null) } else { self.value(inner, r) };
        }
        if let Some(a) = ty.get("array") {
            let n = a[1].as_u64().context("array length")? as usize;
            return Ok(Value::Array((0..n).map(|_| self.value(&a[0], r)).collect::<Result<_>>()?));
        }
        if let Some(d) = ty.get("defined") {
            let name = d.as_str().or_else(|| d["name"].as_str()).context("defined name")?;
            return self.defined(name, r);
        }
        bail!("unsupported type {ty}")
    }
}
