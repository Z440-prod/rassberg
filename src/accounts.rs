//! Account connections. All are read-only except the explicitly enabled Binance order ticket at the bottom.
use crate::app::*;
use crate::db::{now_ms, Obj};
use crate::market::{eur_per, f, symbols, DAY};
use crate::secure::*;
use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

pub struct Holding {
    pub asset: String,
    pub qty: f64,
    /// Quote symbol used for pricing; empty means fiat or `usd`.
    pub sym: String,
    pub usd: Option<f64>,
    pub cost: Option<f64>,
}
fn coin(asset: &str, qty: f64) -> Holding {
    // Binance shows flexible-earn balances as LDxxx.
    let a = asset.strip_prefix("LD").filter(|x| x.len() >= 3).unwrap_or(asset);
    let fiat = matches!(a, "USDT" | "USDC" | "FDUSD" | "DAI" | "EUR" | "USD" | "GBP" | "CHF" | "TRY" | "PLN" | "BRL");
    Holding { asset: a.into(), qty, sym: if fiat { String::new() } else { format!("{a}USDT") }, usd: None, cost: None }
}

/// (type, label, fields the user fills in, short help). Field names starting with `secret` are masked in the UI.
pub fn catalogue() -> Value {
    json!([
        {"type": "binance", "name": "Binance", "mode": "Official API, read-only key", "fields": [["key", "API key"], ["secret", "Secret key"]],
         "help": "Binance → API Management → create an HMAC key with only “Enable Reading”. Keys that can withdraw are refused."},
        {"type": "revolutx", "name": "Revolut X", "mode": "Official API, crypto exchange", "fields": [["key", "API key"], ["secret", "Ed25519 private key (PEM)"]],
         "help": "Revolut X web app → API keys → read-only. Covers the crypto exchange only; use “Bank” for the Revolut current account."},
        {"type": "robinhood", "name": "Robinhood Crypto", "mode": "Official API, US accounts, crypto only", "fields": [["key", "API key"], ["secret", "Private key (base64)"]],
         "help": "Robinhood has an official API for crypto. No official one was found for stocks: import those by CSV."},
        {"type": "solana", "name": "Phantom / Solana", "mode": "Public address", "fields": [["address", "Solana address"]],
         "help": "Use “Connect Phantom”, or paste an address. Only the public address is stored. It is looked up on public Solana servers."},
        {"type": "evm", "name": "Ethereum address", "mode": "Public address, ETH only", "fields": [["address", "0x address"]], "help": "ETH balance through a public node. Tokens are not read."},
        {"type": "bitcoin", "name": "Bitcoin address", "mode": "Public address", "fields": [["address", "Address"]], "help": "Balance through mempool.space. One address, not an xpub."},
        {"type": "bank", "name": "Bank: OTP, Revolut and others", "mode": "Open banking through Enable Banking", "fields": [["app_id", "Application ID"], ["secret", "Application private key (PEM)"], ["country", "Country code, e.g. SI"], ["bank", "Bank name as listed"]],
         "help": "Free for your own accounts. Register a production application at enablebanking.com with the redirect address shown below, link your accounts there, then fill this in. Access is read-only and the bank asks you to renew it, usually every 90 to 180 days."}
    ])
}

pub fn list(app: &App) -> Vec<Value> {
    app.db.list("account", i64::MIN, 200).into_iter().map(|(id, _, mut v)| {
        v.as_object_mut().map(|o| o.remove("sealed"));
        v["id"] = json!(id);
        v
    }).collect()
}

fn secrets(app: &App, v: &Value) -> Result<Value> {
    Ok(serde_json::from_slice(&app.cluster.open(v["sealed"].as_str().context("no credentials")?)?)?)
}

pub async fn connect(app: &S, kind: &str, label: &str, fields: &Value) -> Result<Value> {
    let cat = catalogue();
    let c = cat.as_array().unwrap().iter().find(|c| c["type"] == kind).context("unknown account type")?;
    let mut clean = serde_json::Map::new();
    for x in c["fields"].as_array().unwrap() {
        let k = x[0].as_str().unwrap();
        let v = fields[k].as_str().unwrap_or("").trim();
        ensure!(!v.is_empty(), "{} is missing", x[1].as_str().unwrap_or(k));
        ensure!(v.len() < 8000, "{k} is too long");
        clean.insert(k.into(), json!(v));
    }
    for a in app.db.list("account", i64::MIN, 200) {
        if a.2["type"] == kind && kind != "bank" && secrets(app, &a.2).is_ok_and(|s| s == Value::Object(clean.clone())) {
            bail!("this is already connected as “{}”", a.2["label"].as_str().unwrap_or(""));
        }
    }
    let id = hex::encode(random::<6>());
    let label = if label.trim().is_empty() { c["name"].as_str().unwrap().to_string() } else { label.trim().chars().take(60).collect() };
    let mut acct = json!({"type": kind, "label": label, "status": "connected", "sealed": app.cluster.seal(&serde_json::to_vec(&clean)?)?});
    if kind == "bank" {
        let url = bank_start(app, &id, &Value::Object(clean)).await?;
        acct["status"] = json!("waiting for you to approve at the bank");
        app.db.put("account", &id, now_ms(), acct)?;
        return Ok(json!({"id": id, "open": url}));
    }
    // Prove the credentials work before saving anything.
    let h = fetch(app, &acct).await?;
    app.db.put("account", &id, now_ms(), acct)?;
    store(app, &id, h).await?;
    Ok(json!({"id": id}))
}

pub fn remove(app: &App, id: &str) -> Result<()> {
    for k in ["holding", "tx"] {
        for (i, _, v) in app.db.list(k, i64::MIN, 100_000) {
            if v["account"] == id { app.db.del(k, &i)? }
        }
    }
    app.db.del("account", id)
}

async fn store(app: &App, id: &str, hs: Vec<Holding>) -> Result<()> {
    let mut m: HashMap<String, Holding> = HashMap::new();
    for h in hs.into_iter().filter(|h| h.qty.abs() > 1e-12) {
        match m.get_mut(&h.asset) { Some(x) => x.qty += h.qty, None => { m.insert(h.asset.clone(), h); } }
    }
    let known: HashSet<String> = symbols(app).into_iter().map(|s| s.sym).collect();
    for (oid, _, v) in app.db.list("holding", i64::MIN, 5000) {
        if v["account"] == id && !m.contains_key(v["asset"].as_str().unwrap_or("")) { app.db.del("holding", &oid)? }
    }
    for h in m.into_values() {
        // Held coins join the watchlist so they get live prices; unknown pairs are kept but shown unpriced.
        if !h.sym.is_empty() && !known.contains(&h.sym) && h.sym.ends_with("USDT") && h.usd.is_none() {
            let s = crate::market::Symbol { sym: h.sym.clone(), name: h.asset.clone(), class: "crypto".into(), src: "binance".into(), ccy: "USDT".into() };
            let _ = crate::market::add_symbol(app, s).await;
        }
        app.db.put("holding", &format!("{id}:{}", h.asset), now_ms(), json!({"account": id, "asset": h.asset, "sym": h.sym, "qty": h.qty, "usd": h.usd, "cost": h.cost}))?;
    }
    Ok(())
}

pub async fn sync_one(app: &S, id: &str) -> Result<()> {
    let mut a = app.db.get("account", id).context("no such account")?;
    if a["type"] == "csv" || a["type"] == "manual" || a["status"].as_str().is_some_and(|s| s.starts_with("waiting")) { return Ok(()) }
    let r: Result<()> = async {
        if a["type"] == "bank" { bank_sync(app, id, &a).await } else { store(app, id, fetch(app, &a).await?).await }
    }.await;
    // The user may have removed the account while we were waiting on the network.
    if app.db.get("account", id).is_none() { return remove(app, id) }
    a["last_sync"] = json!(now_ms());
    a["status"] = json!(match &r { Ok(_) => "connected".to_string(), Err(e) => format!("{e:#}").split('?').next().unwrap_or("").chars().take(180).collect() });
    a["ok"] = json!(r.is_ok());
    app.db.put("account", id, now_ms(), a)?;
    r
}

pub async fn account_loop(app: S) {
    tokio::time::sleep(Duration::from_secs(40)).await;
    loop {
        app.wait_active().await;
        let v = list(&app);
        let (mut ok, n) = (0, v.len());
        for a in &v {
            let every = if a["type"] == "bank" { 6 * 3_600_000 } else { 300_000 };
            if now_ms() - a["last_sync"].as_i64().unwrap_or(0) > every {
                ok += sync_one(&app, a["id"].as_str().unwrap_or("")).await.is_ok() as usize;
                tokio::time::sleep(Duration::from_secs(1)).await;
            } else {
                ok += (a["ok"] != false) as usize;
            }
        }
        if n > 0 { app.health("accounts", if ok == n { Ok(format!("{n} connected")) } else { Err(anyhow!("{} of {n} need attention", n - ok)) }) }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

/// Debug builds can send connector traffic to a local mock server (tests/mock_connectors.py). Release builds cannot.
fn at(url: &str) -> String {
    #[cfg(debug_assertions)]
    if let Ok(m) = std::env::var("RASSBERG_MOCK") {
        return format!("{m}/{}", url.trim_start_matches("https://"));
    }
    url.into()
}

async fn js(r: reqwest::RequestBuilder) -> Result<Value> {
    let r = r.send().await.map_err(|e| e.without_url())?;
    let s = r.status();
    let t = r.text().await.map_err(|e| e.without_url())?;
    ensure!(s.is_success(), "answered {s}: {}", t.chars().take(160).collect::<String>());
    Ok(serde_json::from_str(&t)?)
}

const BINANCE: &str = "https://api.binance.com";
fn binance_signed(key: &str, secret: &str, app: &App, m: reqwest::Method, path: &str, q: &str) -> reqwest::RequestBuilder {
    let q = format!("{q}{}recvWindow=10000&timestamp={}", if q.is_empty() { "" } else { "&" }, now_ms());
    app.http.request(m, format!("{}{path}?{q}&signature={}", at(BINANCE), hmac_hex(secret, &q))).header("X-MBX-APIKEY", key)
}

async fn fetch(app: &S, a: &Value) -> Result<Vec<Holding>> {
    let c = secrets(app, a)?;
    let g = |k: &str| c[k].as_str().unwrap_or("").to_string();
    let get = reqwest::Method::GET;
    match a["type"].as_str().unwrap_or("") {
        "binance" => {
            let p = js(binance_signed(&g("key"), &g("secret"), app, get.clone(), "/sapi/v1/account/apiRestrictions", "")).await.context("Binance")?;
            ensure!(p["enableWithdrawals"] != true, "this key can withdraw funds. Create one without withdrawal permission");
            let v = js(binance_signed(&g("key"), &g("secret"), app, get, "/api/v3/account", "omitZeroBalances=true")).await.context("Binance")?;
            Ok(v["balances"].as_array().context("balances")?.iter().map(|b| coin(b["asset"].as_str().unwrap_or(""), f(&b["free"]) + f(&b["locked"]))).collect())
        }
        "revolutx" => {
            let (ts, path) = (now_ms().to_string(), "/api/1.0/balances");
            let sig = B64.encode(ed25519(&g("secret"))?.sign(format!("{ts}GET{path}").as_bytes()));
            let v = js(app.http.get(at(&format!("https://revx.revolut.com{path}"))).header("X-Revx-API-Key", g("key")).header("X-Revx-Timestamp", ts).header("X-Revx-Signature", sig)).await.context("Revolut X")?;
            Ok(v.as_array().context("balances")?.iter().map(|b| coin(b["currency"].as_str().unwrap_or(""), f(&b["total"]))).collect())
        }
        "robinhood" => {
            let key = ed25519(&g("secret"))?;
            let mut path = "/api/v1/crypto/trading/holdings/".to_string();
            let mut out = vec![];
            for _ in 0..50 {
                let ts = (now_ms() / 1000).to_string();
                let sig = B64.encode(key.sign(format!("{}{ts}{path}GET", g("key")).as_bytes()));
                let v = js(app.http.get(at(&format!("https://trading.robinhood.com{path}"))).header("x-api-key", g("key")).header("x-timestamp", ts).header("x-signature", sig)).await.context("Robinhood")?;
                out.extend(v["results"].as_array().context("holdings")?.iter().map(|b| coin(b["asset_code"].as_str().unwrap_or(""), f(&b["total_quantity"]))));
                // Results are paged; only ever follow the path on Robinhood's own host.
                match v["next"].as_str().and_then(|n| n.find("/api/v1/").map(|i| n[i..].to_string())) { Some(n) => path = n, None => break }
            }
            Ok(out)
        }
        "solana" => {
            let ad = g("address");
            ensure!(bs58::decode(&ad).into_vec().is_ok_and(|v| v.len() == 32), "that is not a Solana address");
            let rpc = |m: &str, p: Value| app.http.post("https://api.mainnet-beta.solana.com").json(&json!({"jsonrpc": "2.0", "id": 1, "method": m, "params": p}));
            let mut out = vec![coin("SOL", f(&js(rpc("getBalance", json!([ad]))).await.context("Solana")?["result"]["value"]) / 1e9)];
            let mut mints: Vec<(String, f64)> = vec![];
            for prog in ["TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA", "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb"] {
                let v = js(rpc("getTokenAccountsByOwner", json!([ad, {"programId": prog}, {"encoding": "jsonParsed"}]))).await.context("Solana tokens")?;
                for t in v["result"]["value"].as_array().into_iter().flatten() {
                    let i = &t["account"]["data"]["parsed"]["info"];
                    let q = f(&i["tokenAmount"]["uiAmountString"]);
                    if q > 0.0 { mints.push((i["mint"].as_str().unwrap_or("").into(), q)) }
                }
            }
            for ch in mints.chunks(40) {
                let ids = ch.iter().map(|m| m.0.as_str()).collect::<Vec<_>>().join(",");
                let px = js(app.http.get("https://lite-api.jup.ag/price/v3").query(&[("ids", &ids)])).await.unwrap_or_default();
                let nm = js(app.http.get("https://lite-api.jup.ag/tokens/v2/search").query(&[("query", &ids)])).await.unwrap_or_default();
                for (m, q) in ch {
                    let s = nm.as_array().into_iter().flatten().find(|t| t["id"] == m.as_str()).and_then(|t| t["symbol"].as_str()).unwrap_or(&m[..6.min(m.len())]).to_string();
                    // Thinly traded tokens show fantasy prices; leave them unpriced.
                    let usd = px[m]["usdPrice"].as_f64().filter(|_| f(&px[m]["liquidity"]) > 50_000.0);
                    out.push(Holding { asset: s, qty: *q, sym: String::new(), usd, cost: None });
                }
            }
            Ok(out)
        }
        "evm" => {
            let ad = g("address");
            ensure!(ad.len() == 42 && ad.starts_with("0x") && hex::decode(&ad[2..]).is_ok(), "that is not an Ethereum address");
            let v = js(app.http.post("https://ethereum-rpc.publicnode.com").json(&json!({"jsonrpc": "2.0", "id": 1, "method": "eth_getBalance", "params": [ad, "latest"]}))).await.context("Ethereum")?;
            Ok(vec![coin("ETH", u128::from_str_radix(v["result"].as_str().context("balance")?.trim_start_matches("0x"), 16)? as f64 / 1e18)])
        }
        "bitcoin" => {
            let ad = g("address");
            ensure!((26..=90).contains(&ad.len()) && ad.chars().all(|c| c.is_ascii_alphanumeric()), "that is not a Bitcoin address");
            let v = js(app.http.get(format!("https://mempool.space/api/address/{ad}"))).await.context("Bitcoin")?;
            let s = &v["chain_stats"];
            Ok(vec![coin("BTC", (f(&s["funded_txo_sum"]) - f(&s["spent_txo_sum"])) / 1e8)])
        }
        t => bail!("{t} has nothing to fetch"),
    }
}

/// Phantom proves ownership of the address by signing a one-time message.
pub fn verify_solana(address: &str, message: &str, sig_b64: &str) -> bool {
    let (Ok(pk), Ok(sig)) = (bs58::decode(address).into_vec(), B64.decode(sig_b64)) else { return false };
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, pk).verify(message.as_bytes(), &sig).is_ok()
}

// ---- banks through Enable Banking

const EB: &str = "https://api.enablebanking.com";
pub fn redirect_url(app: &App) -> String {
    let port = app.cfg.bind.rsplit(':').next().unwrap_or("9443");
    format!("https://{}:{port}/bank/callback", app.cfg.names.first().map(String::as_str).unwrap_or("localhost"))
}
fn eb(app: &App, c: &Value, m: reqwest::Method, path: &str) -> Result<reqwest::RequestBuilder> {
    let t = enable_banking_jwt(c["app_id"].as_str().unwrap_or(""), c["secret"].as_str().unwrap_or(""), now_ms() / 1000)?;
    Ok(app.http.request(m, at(&format!("{EB}{path}"))).bearer_auth(t))
}

async fn bank_start(app: &App, id: &str, c: &Value) -> Result<String> {
    let country = c["country"].as_str().unwrap_or("").to_uppercase();
    let want = c["bank"].as_str().unwrap_or("").to_lowercase();
    let v = js(eb(app, c, reqwest::Method::GET, "/aspsps")?.query(&[("country", &country)])).await.context("Enable Banking")?;
    let banks: Vec<&Value> = v["aspsps"].as_array().context("bank list")?.iter().collect();
    let b = banks.iter().find(|b| b["name"].as_str().unwrap_or("").to_lowercase() == want).or_else(|| banks.iter().find(|b| b["name"].as_str().unwrap_or("").to_lowercase().contains(&want)));
    let Some(b) = b else {
        bail!("no bank called “{want}” in {country}. Available: {}", banks.iter().filter_map(|b| b["name"].as_str()).take(40).collect::<Vec<_>>().join(", "))
    };
    let max = b["maximum_consent_validity"].as_i64().unwrap_or(90 * 86400).min(180 * 86400);
    let until = (chrono::Utc::now() + chrono::Duration::seconds(max - 3600)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let state = format!("{id}.{}", app.cluster.sign(&format!("bank|{id}")));
    let r = js(eb(app, c, reqwest::Method::POST, "/auth")?.json(&json!({"access": {"valid_until": until}, "aspsp": {"name": b["name"], "country": country}, "state": state, "redirect_url": redirect_url(app), "psu_type": "personal"}))).await.context("Enable Banking")?;
    let u = r["url"].as_str().context("no approval address in the answer")?;
    ensure!(u.starts_with("https://"), "unexpected approval address");
    Ok(u.into())
}

pub async fn bank_callback(app: &S, state: &str, code: &str) -> Result<()> {
    let (id, sig) = state.split_once('.').context("bad state")?;
    ensure!(app.cluster.verify(&format!("bank|{id}"), sig), "bad state");
    let mut a = app.db.get("account", id).context("no such account")?;
    let mut c = secrets(app, &a)?;
    let s = js(eb(app, &c, reqwest::Method::POST, "/sessions")?.json(&json!({"code": code}))).await.context("Enable Banking")?;
    c["accounts"] = json!(s["accounts"].as_array().context("accounts")?.iter().map(|x| json!({"uid": x["uid"], "name": x["name"].as_str().or(x["product"].as_str()), "currency": x["currency"]})).collect::<Vec<_>>());
    a["sealed"] = json!(app.cluster.seal(&serde_json::to_vec(&c)?)?);
    a["status"] = json!("connected");
    a["valid_until"] = s["access"]["valid_until"].clone();
    app.db.put("account", id, now_ms(), a)?;
    let (app, id) = (app.clone(), id.to_string());
    tokio::spawn(async move { let _ = sync_one(&app, &id).await; });
    Ok(())
}

async fn bank_sync(app: &App, id: &str, a: &Value) -> Result<()> {
    let c = secrets(app, a)?;
    let mut hs = vec![];
    for ac in c["accounts"].as_array().context("not approved yet")? {
        let uid = ac["uid"].as_str().context("uid")?;
        let v = js(eb(app, &c, reqwest::Method::GET, &format!("/accounts/{uid}/balances"))?).await.context("bank balances")?;
        let bs = v["balances"].as_array().cloned().unwrap_or_default();
        let pick = ["ITAV", "CLAV", "ITBD", "CLBD", "XPCD"].iter().find_map(|t| bs.iter().find(|b| b["balance_type"] == *t)).or(bs.first());
        if let Some(b) = pick {
            hs.push(Holding { asset: b["balance_amount"]["currency"].as_str().unwrap_or("EUR").into(), qty: f(&b["balance_amount"]["amount"]), sym: String::new(), usd: None, cost: None });
        }
        let from = (chrono::Utc::now() - chrono::Duration::days(if a["last_sync"].is_null() { 89 } else { 14 })).format("%Y-%m-%d").to_string();
        let mut key = String::new();
        let mut rows = vec![];
        for _ in 0..40 {
            let mut r = eb(app, &c, reqwest::Method::GET, &format!("/accounts/{uid}/transactions"))?.query(&[("date_from", &from)]);
            if !key.is_empty() { r = r.query(&[("continuation_key", &key)]) }
            let v = js(r).await.context("bank transactions")?;
            for t in v["transactions"].as_array().into_iter().flatten().filter(|t| t["status"] == "BOOK") {
                let sign = if t["credit_debit_indicator"] == "DBIT" { -1.0 } else { 1.0 };
                let day = t["booking_date"].as_str().or(t["value_date"].as_str()).unwrap_or("");
                let who = if sign < 0.0 { &t["creditor"]["name"] } else { &t["debtor"]["name"] };
                let info = t["remittance_information"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" ");
                let desc = format!("{} {info}", who.as_str().unwrap_or("")).trim().to_string();
                rows.push(Tx { ts: day_ms(day).unwrap_or_else(now_ms), amount: sign * f(&t["transaction_amount"]["amount"]).abs(), ccy: t["transaction_amount"]["currency"].as_str().unwrap_or("EUR").into(), desc, uid: t["entry_reference"].as_str().unwrap_or("").into(), trade: false });
            }
            key = v["continuation_key"].as_str().unwrap_or("").into();
            if key.is_empty() { break }
        }
        put_tx(app, id, rows)?;
    }
    store(app, id, hs).await
}

// ---- transactions

pub struct Tx { pub ts: i64, pub amount: f64, pub ccy: String, pub desc: String, pub uid: String, pub trade: bool }

pub fn categorise(d: &str, amount: f64) -> &'static str {
    let d = d.to_lowercase();
    const M: &[(&str, &[&str])] = &[
        ("groceries", &["mercator", "spar", "hofer", "lidl", "tuš", "tus ", "aldi", "tesco", "eurospin", "supermarket", "billa", "dm drogerie", "müller"]),
        ("eating out", &["restavra", "restaurant", "pizz", "mcdonald", "burger", "kebab", "wolt", "glovo", "cafe", "kavarna", "gostil", "bar "]),
        ("transport", &["petrol", "omv", "mol ", "shell", "uber", "bolt", "dars", "parking", "parkir", "slovenske zeleznice", "lpp", "arriva", "ryanair", "wizz", "flixbus"]),
        ("home and bills", &["elektr", "vodovod", "najem", "rent", "telekom", "a1 slov", "telemach", "t-2", "energ", "plinarn", "komunal", "zavarov", "insurance", "triglav"]),
        ("subscriptions", &["netflix", "spotify", "youtube", "apple.com", "google", "openai", "anthropic", "claude", "icloud", "hbo", "disney", "github", "patreon", "twitch", "prime"]),
        ("shopping", &["amazon", "aliexpress", "temu", "zalando", "ikea", "big bang", "mimovrste", "ebay", "h&m", "zara", "decathlon"]),
        ("health", &["lekarna", "pharmacy", "zdrav", "dental", "zobozdr", "fitnes", "gym"]),
        ("investing", &["binance", "trade republic", "robinhood", "coinbase", "kraken", "revolut x", "degiro", "interactive brokers", "savings plan", "sparplan"]),
        ("cash", &["atm", "bankomat", "dvig", "cash withdrawal"]),
    ];
    for (c, w) in M { if w.iter().any(|w| d.contains(w)) { return c } }
    if amount > 0.0 { if ["salary", "plača", "placa", "payroll", "gehalt"].iter().any(|w| d.contains(w)) { "salary" } else { "income" } } else { "other" }
}

fn put_tx(app: &App, acct: &str, rows: Vec<Tx>) -> Result<usize> {
    let mut seen: HashMap<String, u32> = HashMap::new();
    let mut out = vec![];
    for t in rows {
        // Two identical coffees on one day are two transactions: number the repeats.
        let base = if t.uid.is_empty() { format!("{}|{:.4}|{}|{}", t.ts, t.amount, t.ccy, t.desc) } else { t.uid.clone() };
        let n = seen.entry(base.clone()).or_default();
        *n += 1;
        let id = format!("{acct}:{}", &sha_hex(format!("{base}|{n}").as_bytes())[..18]);
        if app.db.has("tx", &id) { continue }
        let eur = eur_per(app, &t.ccy).map(|k| k * t.amount);
        out.push(Obj { kind: "tx".into(), id, ts: t.ts, upd: now_ms(), del: false, body: json!({"account": acct, "amount": t.amount, "ccy": t.ccy, "eur": eur, "desc": t.desc, "category": if t.trade { "investing" } else { categorise(&t.desc, t.amount) }}) });
    }
    app.db.put_many(out)
}

// ---- CSV import

pub fn number(s: &str) -> Option<f64> {
    let s: String = s.chars().filter(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | '-')).collect();
    let (d, c) = (s.rfind('.'), s.rfind(','));
    let s = match (d, c) {
        (Some(d), Some(c)) if c > d => s.replace('.', "").replace(',', "."),
        (Some(_), Some(_)) => s.replace(',', ""),
        (None, Some(_)) => s.replace(',', "."),
        _ => s,
    };
    s.parse().ok()
}
pub fn day_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    let d = s.split(|c| c == ' ' || c == 'T').next()?;
    let d = d.trim_end_matches('.');
    ["%Y-%m-%d", "%d.%m.%Y", "%d/%m/%Y", "%d-%m-%Y", "%Y/%m/%d"].iter().find_map(|f| chrono::NaiveDate::parse_from_str(d, f).ok()).and_then(|d| d.and_hms_opt(0, 0, 0)).map(|d| d.and_utc().timestamp_millis())
}
pub fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let text = text.trim_start_matches('\u{feff}');
    let head = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let sep = [';', '\t', ','].into_iter().max_by_key(|c| head.matches(*c).count()).unwrap_or(',');
    let (mut rows, mut row, mut cur, mut q) = (vec![], vec![], String::new(), false);
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' if q && it.peek() == Some(&'"') => { cur.push('"'); it.next(); }
            '"' => q = !q,
            c if c == sep && !q => row.push(std::mem::take(&mut cur)),
            '\r' if !q => {}
            '\n' if !q => { row.push(std::mem::take(&mut cur)); rows.push(std::mem::take(&mut row)); }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() || !row.is_empty() { row.push(cur); rows.push(row) }
    rows.retain(|r| r.iter().any(|c| !c.trim().is_empty()));
    rows
}

const COLS: &[(&str, &[&str])] = &[
    ("date", &["completed date", "date", "datum", "booking date", "datum knjiženja", "datum valute", "started date", "datetime", "buchungstag", "datum transakcije"]),
    ("amount", &["amount", "znesek", "betrag", "value", "znesek v eur"]),
    ("debit", &["debit", "breme", "odliv", "v breme", "withdrawal"]),
    ("credit", &["credit", "dobro", "priliv", "v dobro", "deposit"]),
    ("ccy", &["currency", "valuta", "währung"]),
    ("desc", &["description", "opis", "namen", "naziv", "name", "prejemnik", "prejemnik/plačnik", "beschreibung", "payee", "counterparty_name", "namen plačila"]),
    ("shares", &["shares", "quantity", "qty", "količina", "stück", "anzahl"]),
    ("symbol", &["symbol", "isin", "ticker", "instrument"]),
    ("type", &["type", "tip", "typ", "trans code", "vrsta"]),
    ("fee", &["fee", "fees", "provizija", "gebühr"]),
    ("state", &["state", "status"]),
];

/// Reads bank and broker exports. Returns a summary; buys and sells also build a position list.
pub async fn import_csv(app: &S, label: &str, text: &str) -> Result<Value> {
    let rows = parse_csv(text);
    // Some banks put address lines above the table.
    let hit = |r: &Vec<String>, names: &[&str]| r.iter().position(|c| names.contains(&c.trim().to_lowercase().as_str()));
    let (h, col) = rows.iter().take(25).enumerate().find_map(|(i, r)| {
        let m: HashMap<&str, usize> = COLS.iter().filter_map(|(k, n)| n.iter().find_map(|x| hit(r, &[x])).map(|p| (*k, p))).collect();
        (m.contains_key("date") && (m.contains_key("amount") || m.contains_key("debit") || m.contains_key("credit"))).then_some((i, m))
    }).context("no header row with a date and an amount column was found")?;
    let label = if label.trim().is_empty() { "CSV import" } else { label.trim() };
    let id = format!("csv-{}", &sha_hex(label.to_lowercase().as_bytes())[..10]);
    let (mut txs, mut bad) = (vec![], 0);
    let mut pos: HashMap<String, (f64, f64, String)> = HashMap::new();
    for r in &rows[h + 1..] {
        let g = |k: &str| col.get(k).and_then(|i| r.get(*i)).map(|s| s.trim().to_string()).unwrap_or_default();
        if ["reverted", "declined", "failed", "pending", "cancelled"].contains(&g("state").to_lowercase().as_str()) { continue }
        let amt = number(&g("amount")).or_else(|| {
            let (d, c) = (number(&g("debit")), number(&g("credit")));
            (d.is_some() || c.is_some()).then(|| c.unwrap_or(0.0).abs() - d.unwrap_or(0.0).abs())
        });
        let (Some(ts), Some(amt)) = (day_ms(&g("date")), amt) else { bad += 1; continue };
        let ty = g("type").to_lowercase();
        let desc = if g("desc").is_empty() { g("type") } else { g("desc") };
        let (sh, sym) = (number(&g("shares")).unwrap_or(0.0), g("symbol"));
        if sh != 0.0 && !sym.is_empty() {
            let sell = ty.contains("sell") || ty.contains("verkauf") || ty.contains("prodaj") || sh < 0.0;
            let e = pos.entry(sym.to_uppercase()).or_insert((0.0, 0.0, desc.clone()));
            if sell { let k = (sh.abs() / e.0.max(1e-12)).min(1.0); e.1 *= 1.0 - k; e.0 -= sh.abs() } else { e.0 += sh; e.1 += amt.abs() }
        }
        let ccy = g("ccy").to_uppercase();
        txs.push(Tx { ts, amount: amt - number(&g("fee")).unwrap_or(0.0).abs(), ccy: if ccy.is_empty() { "EUR".into() } else { ccy }, desc, uid: String::new(), trade: sh != 0.0 });
    }
    ensure!(!txs.is_empty(), "the table was found but no row could be read");
    let seen = txs.len();
    let new = put_tx(app, &id, txs)?;
    let mut hs = vec![];
    for (s, (q, cost, _)) in pos.into_iter().filter(|x| x.1.0 > 1e-6) {
        // ISINs become a quotable symbol through search.
        let known = symbols(app).into_iter().find(|x| x.sym == s);
        let sym = match known { Some(k) => k.sym, None => {
            let c = crate::market::search(app, &s).await.unwrap_or_default().into_iter().find(|c| c.src == "yahoo" && matches!(c.class.as_str(), "equity" | "etf"));
            match c { Some(c) => { let n = c.sym.clone(); if crate::market::add_symbol(app, c).await.is_ok() { n } else { String::new() } } None => String::new() }
        } };
        hs.push(Holding { asset: s, qty: q, sym, usd: None, cost: Some(cost) });
    }
    let n = hs.len();
    app.db.put("account", &id, now_ms(), json!({"type": "csv", "label": label, "status": format!("imported, {seen} rows"), "last_sync": now_ms(), "ok": true}))?;
    if n > 0 { store(app, &id, hs).await? }
    Ok(json!({"rows": seen, "new": new, "skipped": bad, "positions": n}))
}

pub async fn manual_holding(app: &S, sym: &str, qty: f64, cost: Option<f64>) -> Result<()> {
    ensure!(qty.is_finite() && qty >= 0.0, "quantity must be a positive number");
    app.db.put("account", "manual", now_ms(), json!({"type": "manual", "label": "Entered by hand", "status": "manual", "ok": true, "last_sync": now_ms()}))?;
    let id = format!("manual:{sym}");
    if qty == 0.0 { return app.db.del("holding", &id) }
    let is_sym = symbols(app).iter().any(|s| s.sym == sym);
    ensure!(is_sym || eur_per(app, sym).is_some(), "add {sym} to the watchlist first");
    app.db.put("holding", &id, now_ms(), json!({"account": "manual", "asset": sym, "sym": if is_sym { sym } else { "" }, "qty": qty, "cost": cost}))
}

/// Cash flow by month and category, plus payments that look recurring.
pub fn money(app: &App) -> Value {
    let tx = app.db.list("tx", now_ms() - 400 * DAY, 50_000);
    let mut months: std::collections::BTreeMap<String, (f64, f64)> = Default::default();
    let mut cats: HashMap<String, f64> = HashMap::new();
    let mut rec: HashMap<String, Vec<(i64, f64)>> = HashMap::new();
    for (_, ts, t) in &tx {
        let Some(e) = t["eur"].as_f64() else { continue };
        let c = t["category"].as_str().unwrap_or("other");
        if c == "investing" { continue }
        let m = chrono::DateTime::from_timestamp_millis(*ts).map(|d| d.format("%Y-%m").to_string()).unwrap_or_default();
        let x = months.entry(m).or_default();
        if e > 0.0 { x.0 += e } else {
            x.1 -= e;
            if now_ms() - ts < 30 * DAY { *cats.entry(c.into()).or_default() -= e }
            let who: String = t["desc"].as_str().unwrap_or("").to_lowercase().chars().filter(|c| c.is_alphabetic() || *c == ' ').take(22).collect();
            rec.entry(who.trim().to_string()).or_default().push((*ts, -e));
        }
    }
    let mut recurring: Vec<Value> = rec.into_iter().filter_map(|(who, mut v)| {
        v.sort_by_key(|x| x.0);
        if v.len() < 3 || who.is_empty() { return None }
        let gaps: Vec<f64> = v.windows(2).map(|w| (w[1].0 - w[0].0) as f64 / DAY as f64).collect();
        let (g, avg) = (gaps.iter().sum::<f64>() / gaps.len() as f64, v.iter().map(|x| x.1).sum::<f64>() / v.len() as f64);
        (gaps.iter().all(|x| (25.0..36.0).contains(x)) && v.iter().all(|x| (x.1 - avg).abs() < 0.25 * avg)).then(|| json!({"who": who, "eur": avg, "every": g, "last": v[v.len() - 1].0}))
    }).collect();
    recurring.sort_by(|a, b| b["eur"].as_f64().unwrap_or(0.0).total_cmp(&a["eur"].as_f64().unwrap_or(0.0)));
    let mut cats: Vec<_> = cats.into_iter().collect();
    cats.sort_by(|a, b| b.1.total_cmp(&a.1));
    json!({"months": months.into_iter().map(|(m, (i, o))| json!({"m": m, "in": i, "out": o})).collect::<Vec<_>>(), "categories": cats, "recurring": recurring,
        "recent": tx.iter().take(250).map(|(id, ts, t)| { let mut t = t.clone(); t["id"] = json!(id); t["ts"] = json!(ts); t }).collect::<Vec<_>>()})
}

// ---- the only code path that can touch real money

pub async fn live_order(app: &S, acct: &str, sym: &str, side: &str, quote: f64, confirm: &str) -> Result<Value> {
    ensure!(app.cfg.live_trading, "real orders are switched off on this node (live_trading = false in rassberg.toml)");
    ensure!(app.active(), "this node is on standby");
    ensure!(quote > 0.0 && quote <= app.cfg.live_max_order, "the limit per order is {} USDT", app.cfg.live_max_order);
    ensure!(side == "BUY" || side == "SELL", "side");
    ensure!(sym.len() < 20 && sym.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()), "symbol");
    ensure!(confirm == format!("{side} {sym}"), "type “{side} {sym}” to confirm");
    let a = app.db.get("account", acct).filter(|a| a["type"] == "binance").context("choose a Binance account")?;
    let c = secrets(app, &a)?;
    let (k, s) = (c["key"].as_str().unwrap_or(""), c["secret"].as_str().unwrap_or(""));
    let q = format!("symbol={sym}&side={side}&type=MARKET&quoteOrderQty={quote:.2}&newClientOrderId=rb{}", hex::encode(random::<8>()));
    js(binance_signed(k, s, app, reqwest::Method::POST, "/api/v3/order/test", &q)).await.context("Binance rejected the test order")?;
    let r = js(binance_signed(k, s, app, reqwest::Method::POST, "/api/v3/order", &q)).await.context("Binance rejected the order")?;
    let (qty, cq) = (f(&r["executedQty"]), f(&r["cummulativeQuoteQty"]));
    app.db.put("trade", &format!("live-{}", r["orderId"]), now_ms(), json!({"sleeve": "REAL", "sym": sym, "side": side.to_lowercase(), "qty": qty, "px": if qty > 0.0 { cq / qty } else { 0.0 }, "eur": cq * eur_per(app, "USD").unwrap_or(1.0), "why": "your real order on Binance"}))?;
    Ok(json!({"status": r["status"], "qty": qty, "quote": cq}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numbers_and_dates() {
        for (s, v) in [("1.234,56", 1234.56), ("1,234.56", 1234.56), ("-12,5 €", -12.5), ("7", 7.0), ("0.00012", 0.00012)] { assert_eq!(number(s), Some(v), "{s}") }
        for d in ["2026-12-21 10:11:12", "21.12.2026", "21/12/2026", "2026-12-21T01:02:03Z"] { assert_eq!(day_ms(d), Some(1797811200000), "{d}") }
    }
    #[test]
    fn csv_quotes_and_separators() {
        let r = parse_csv("Datum;Znesek;Opis\n21.12.2026;\"-1.200,50\";\"Mercator; Ljubljana \"\"A\"\"\"\n");
        assert_eq!(r[1], vec!["21.12.2026", "-1.200,50", "Mercator; Ljubljana \"A\""]);
        assert_eq!(categorise("MERCATOR LJ", -3.0), "groceries");
    }
    #[test]
    fn phantom_signature() {
        use ring::signature::KeyPair;
        let k = ed25519(&B64.encode([7u8; 32])).unwrap();
        let ad = bs58::encode(k.public_key().as_ref()).into_string();
        let sig = B64.encode(k.sign(b"hello"));
        assert!(verify_solana(&ad, "hello", &sig) && !verify_solana(&ad, "hullo", &sig));
    }
}
