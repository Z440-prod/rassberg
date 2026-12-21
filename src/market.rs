//! Prices: Binance public websocket and REST for crypto, Yahoo chart endpoints for everything else.
use crate::app::*;
use crate::db::{now_ms, Bar};
use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;

pub const DAY: i64 = 86_400_000;
const BINANCE: &str = "https://data-api.binance.vision";

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct Quote {
    pub px: f64,
    pub prev: f64,
    pub hi: f64,
    pub lo: f64,
    pub vol: f64,
    pub ccy: String,
    pub ts: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Symbol {
    pub sym: String,
    pub name: String,
    pub class: String,
    pub src: String,
    pub ccy: String,
}

const DEFAULTS: &[(&str, &str, &str, &str)] = &[
    ("BTCUSDT", "Bitcoin", "crypto", "USDT"), ("ETHUSDT", "Ethereum", "crypto", "USDT"), ("SOLUSDT", "Solana", "crypto", "USDT"),
    ("BNBUSDT", "BNB", "crypto", "USDT"), ("XRPUSDT", "XRP", "crypto", "USDT"), ("ADAUSDT", "Cardano", "crypto", "USDT"),
    ("LINKUSDT", "Chainlink", "crypto", "USDT"), ("AVAXUSDT", "Avalanche", "crypto", "USDT"), ("DOGEUSDT", "Dogecoin", "crypto", "USDT"),
    ("VWCE.DE", "Vanguard FTSE All-World", "etf", "EUR"), ("EUNL.DE", "iShares MSCI World", "etf", "EUR"), ("SPY", "S&P 500 ETF", "etf", "USD"),
    ("QQQ", "Nasdaq 100 ETF", "etf", "USD"), ("TLT", "US 20y+ Treasuries", "etf", "USD"), ("GLD", "Gold ETF", "etf", "USD"),
    ("AAPL", "Apple", "equity", "USD"), ("MSFT", "Microsoft", "equity", "USD"), ("NVDA", "Nvidia", "equity", "USD"), ("GOOGL", "Alphabet", "equity", "USD"),
    ("AMZN", "Amazon", "equity", "USD"), ("META", "Meta Platforms", "equity", "USD"), ("TSLA", "Tesla", "equity", "USD"), ("ASML.AS", "ASML", "equity", "EUR"),
    ("SAP.DE", "SAP", "equity", "EUR"), ("KRKG.VI", "Krka", "equity", "EUR"),
    ("^GSPC", "S&P 500", "index", "USD"), ("^IXIC", "Nasdaq Composite", "index", "USD"), ("^GDAXI", "DAX", "index", "EUR"), ("^STOXX50E", "Euro Stoxx 50", "index", "EUR"),
    ("^N225", "Nikkei 225", "index", "JPY"), ("^VIX", "VIX volatility", "index", "USD"), ("^TNX", "US 10y yield", "rate", "%"),
    ("EURUSD=X", "EUR/USD", "fx", "USD"), ("GBPUSD=X", "GBP/USD", "fx", "USD"), ("USDJPY=X", "USD/JPY", "fx", "JPY"), ("EURCHF=X", "EUR/CHF", "fx", "CHF"),
    ("GC=F", "Gold", "commodity", "USD"), ("SI=F", "Silver", "commodity", "USD"), ("CL=F", "Crude oil WTI", "commodity", "USD"), ("NG=F", "Natural gas", "commodity", "USD"),
];

pub fn seed(app: &S) -> Result<()> {
    if app.db.local("seeded").is_some() || !app.db.list("symbol", 0, 1).is_empty() {
        return Ok(());
    }
    for (i, (s, n, c, ccy)) in DEFAULTS.iter().enumerate() {
        let src = if *c == "crypto" { "binance" } else { "yahoo" };
        app.db.put("symbol", s, i as i64, json!({"sym": s, "name": n, "class": c, "src": src, "ccy": ccy}))?;
    }
    app.db.set_local("seeded", "1")
}

pub fn symbols(app: &App) -> Vec<Symbol> {
    let mut v: Vec<_> = app.db.list("symbol", i64::MIN, 500).into_iter().filter_map(|(_, _, b)| serde_json::from_value(b).ok()).collect();
    v.reverse();
    v
}

pub fn set_quote(app: &App, sym: &str, q: Quote) {
    let msg = json!({"s": sym, "p": q.px, "v": q.prev, "t": q.ts}).to_string();
    app.quotes.write().unwrap().insert(sym.into(), q);
    let _ = app.tx.send(msg);
}

/// Until live prices arrive after a start, show the last stored closes. Their timestamps are the bars' own, so
/// everything that needs a fresh price (paper trading, orders) still treats them as stale.
pub fn quotes_from_history(app: &App) {
    let mut g = app.quotes.write().unwrap();
    for s in symbols(app) {
        let b = app.db.bars(&s.sym, "1d", 2);
        let Some(l) = b.last() else { continue };
        let q = Quote { px: l.c, prev: b[0].c, hi: l.h, lo: l.l, vol: l.v, ccy: s.ccy, ts: l.t };
        g.entry(s.sym).or_insert(q);
    }
}

pub fn f(v: &Value) -> f64 {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok())).unwrap_or(0.0)
}

// ---- Binance

pub async fn binance_klines(app: &App, sym: &str, tf: &str, start: i64) -> Result<Vec<Bar>> {
    let v: Value = app.http.get(format!("{BINANCE}/api/v3/klines")).query(&[("symbol", sym), ("interval", tf), ("limit", "1000"), ("startTime", &start.max(0).to_string())]).send().await?.error_for_status()?.json().await?;
    Ok(v.as_array().context("klines")?.iter().map(|k| Bar { t: k[0].as_i64().unwrap_or(0), o: f(&k[1]), h: f(&k[2]), l: f(&k[3]), c: f(&k[4]), v: f(&k[5]) }).filter(|b| b.c > 0.0).collect())
}

async fn backfill_binance(app: &App, sym: &str) -> Result<()> {
    for (tf, step, span) in [("1d", DAY, 4000 * DAY), ("1h", 3_600_000, 730 * DAY)] {
        let mut from = app.db.last_bar_ts(sym, tf).unwrap_or(now_ms() - span);
        loop {
            let b = binance_klines(app, sym, tf, from).await?;
            let (n, last) = (b.len(), b.last().map(|b| b.t));
            app.db.put_bars(sym, tf, b)?;
            match last {
                Some(l) if n >= 1000 => from = l + step,
                _ => break,
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }
    Ok(())
}

pub async fn binance_loop(app: S) {
    loop {
        app.wait_active().await;
        let syms: Vec<String> = symbols(&app).into_iter().filter(|s| s.src == "binance").map(|s| s.sym).collect();
        if syms.is_empty() {
            tokio::select! { _ = app.resub.notified() => {}, _ = tokio::time::sleep(Duration::from_secs(60)) => {} }
            continue;
        }
        let bf = {
            let (app, syms) = (app.clone(), syms.clone());
            tokio::spawn(async move {
                for s in syms {
                    let r = backfill_binance(&app, &s).await;
                    app.health("crypto history", r.map(|_| s));
                }
                app.fresh_bars.notify_waiters();
            })
        };
        if let Err(e) = binance_ws(&app, &syms).await {
            app.health("crypto live", Err(e));
        }
        bf.abort();
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

async fn binance_ws(app: &S, syms: &[String]) -> Result<()> {
    let streams: Vec<String> = syms.iter().flat_map(|s| { let l = s.to_lowercase(); [format!("{l}@miniTicker"), format!("{l}@kline_1m"), format!("{l}@kline_1h"), format!("{l}@kline_1d")] }).collect();
    let url = format!("wss://data-stream.binance.vision/stream?streams={}", streams.join("/"));
    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(15), tokio_tungstenite::connect_async(url)).await??;
    let mut pend: HashMap<(String, String), Bar> = HashMap::new();
    let mut flush = tokio::time::interval(Duration::from_secs(60));
    flush.tick().await;
    loop {
        tokio::select! {
            m = tokio::time::timeout(Duration::from_secs(40), ws.next()) => {
                let m = m.context("no data for 40 s")?.context("stream closed")??;
                let tokio_tungstenite::tungstenite::Message::Text(t) = m else { continue };
                let v: Value = serde_json::from_str(&t)?;
                let d = &v["data"];
                let Some(s) = d["s"].as_str() else { continue };
                match d["e"].as_str() {
                    Some("24hrMiniTicker") => {
                        set_quote(app, s, Quote { px: f(&d["c"]), prev: f(&d["o"]), hi: f(&d["h"]), lo: f(&d["l"]), vol: f(&d["q"]), ccy: "USDT".into(), ts: d["E"].as_i64().unwrap_or(0) });
                        app.health("crypto live", Ok(format!("{} pairs", syms.len())));
                    }
                    Some("kline") => {
                        let k = &d["k"];
                        let tf = k["i"].as_str().unwrap_or("").to_string();
                        let b = Bar { t: k["t"].as_i64().unwrap_or(0), o: f(&k["o"]), h: f(&k["h"]), l: f(&k["l"]), c: f(&k["c"]), v: f(&k["v"]) };
                        if k["x"] == true {
                            pend.remove(&(s.to_string(), tf.clone()));
                            app.db.put_bars(s, &tf, vec![b])?;
                            if tf == "1h" { app.fresh_bars.notify_waiters(); }
                        } else if tf != "1m" {
                            pend.insert((s.to_string(), tf), b);
                        }
                    }
                    _ => {}
                }
            }
            _ = flush.tick() => {
                let u = now_ms();
                app.db.apply(vec![], pend.drain().map(|((s, tf), b)| (s, tf, b, u)).collect())?;
                if !app.active() { return Ok(()); }
            }
            _ = app.resub.notified() => return Ok(()),
        }
    }
}

// ---- Yahoo

/// One chart request. Daily bars are split/dividend adjusted and stamped at UTC midnight of the exchange date.
pub async fn yahoo_chart(app: &App, sym: &str, range: &str, interval: &str) -> Result<(Vec<Bar>, Value)> {
    let mut u = reqwest::Url::parse("https://query1.finance.yahoo.com/v8/finance/chart/")?;
    u.path_segments_mut().map_err(|_| anyhow!("url"))?.pop_if_empty().push(sym);
    let r = app.http.get(u).query(&[("range", range), ("interval", interval)]).send().await?;
    let status = r.status();
    let v: Value = r.json().await.map_err(|_| anyhow!("Yahoo answered {status}"))?;
    let r = &v["chart"]["result"][0];
    if r.is_null() {
        return Err(anyhow!("{sym}: {}", v["chart"]["error"]["description"].as_str().unwrap_or("no data")));
    }
    let off = r["meta"]["gmtoffset"].as_i64().unwrap_or(0);
    let q = &r["indicators"]["quote"][0];
    let adj = &r["indicators"]["adjclose"][0]["adjclose"];
    let empty = vec![];
    let ts = r["timestamp"].as_array().unwrap_or(&empty);
    let mut out: Vec<Bar> = Vec::with_capacity(ts.len());
    for (i, t) in ts.iter().enumerate() {
        let (Some(o), Some(h), Some(l), Some(c)) = (q["open"][i].as_f64(), q["high"][i].as_f64(), q["low"][i].as_f64(), q["close"][i].as_f64()) else { continue };
        if c <= 0.0 && sym != "CL=F" {
            continue;
        }
        let mut t = t.as_i64().unwrap_or(0);
        let mut k = 1.0;
        if interval == "1d" {
            t = (t + off).div_euclid(86400) * 86400;
            k = adj[i].as_f64().map(|a| a / c).filter(|k| k.is_finite() && *k > 0.0).unwrap_or(1.0);
        }
        let b = Bar { t: t * 1000, o: o * k, h: h * k, l: l * k, c: c * k, v: q["volume"][i].as_f64().unwrap_or(0.0) };
        match out.last_mut() {
            Some(p) if p.t == b.t => *p = b,
            _ => out.push(b),
        }
    }
    Ok((out, r["meta"].clone()))
}

fn quote_from_meta(m: &Value) -> Option<Quote> {
    let px = m["regularMarketPrice"].as_f64()?;
    let prev = m["previousClose"].as_f64().or(m["chartPreviousClose"].as_f64()).unwrap_or(px);
    Some(Quote {
        px,
        prev,
        hi: m["regularMarketDayHigh"].as_f64().unwrap_or(px),
        lo: m["regularMarketDayLow"].as_f64().unwrap_or(px),
        vol: m["regularMarketVolume"].as_f64().unwrap_or(0.0),
        ccy: m["currency"].as_str().unwrap_or("USD").into(),
        ts: m["regularMarketTime"].as_i64().unwrap_or(0) * 1000,
    })
}

pub async fn yahoo_quote_loop(app: S) {
    let mut wait = 30u64;
    loop {
        app.wait_active().await;
        let syms: Vec<String> = symbols(&app).into_iter().filter(|s| s.src == "yahoo").map(|s| s.sym).collect();
        let mut res: Result<usize> = Ok(0);
        for ch in syms.chunks(15) {
            let got: Result<usize> = async {
                let r = app.http.get("https://query1.finance.yahoo.com/v7/finance/spark").query(&[("symbols", ch.join(",").as_str()), ("range", "1d"), ("interval", "5m")]).send().await?.error_for_status()?;
                let v: Value = r.json().await?;
                let mut n = 0;
                for x in v["spark"]["result"].as_array().context("spark")? {
                    if let (Some(s), Some(q)) = (x["symbol"].as_str(), quote_from_meta(&x["response"][0]["meta"])) {
                        set_quote(&app, s, q);
                        n += 1;
                    }
                }
                Ok(n)
            }
            .await;
            match (got, &mut res) {
                (Ok(n), Ok(t)) => *t += n,
                (Err(e), _) => {
                    res = Err(e);
                    break;
                }
                _ => {}
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
        // Back off when the endpoint complains; it is unofficial and rate limited.
        wait = if res.is_ok() { 30 } else { (wait * 2).min(900) };
        app.health("market quotes", res.map(|n| format!("{n} of {} symbols", syms.len())));
        tokio::select! { _ = app.resub.notified() => {}, _ = tokio::time::sleep(Duration::from_secs(wait)) => {} }
    }
}

pub async fn yahoo_history_loop(app: S) {
    loop {
        app.wait_active().await;
        let now = now_ms();
        for s in symbols(&app).into_iter().filter(|s| s.src == "yahoo") {
            // Adjusted prices shift after dividends, so the full series is refetched weekly.
            let key = format!("full:{}", s.sym);
            let full_at: i64 = app.db.local(&key).and_then(|x| x.parse().ok()).unwrap_or(0);
            let last = app.db.last_bar_ts(&s.sym, "1d").unwrap_or(0);
            let full = now - full_at > 7 * DAY || last == 0;
            let r = yahoo_chart(&app, &s.sym, if full { "10y" } else { "5d" }, "1d").await;
            let r = r.and_then(|(b, _)| {
                app.db.put_bars(&s.sym, "1d", b)?;
                if full {
                    app.db.set_local(&key, &now.to_string())?;
                }
                Ok(s.sym.clone())
            });
            let bad = r.is_err();
            app.health("market history", r);
            tokio::time::sleep(Duration::from_millis(if bad { 5000 } else { 900 })).await;
        }
        app.fresh_bars.notify_waiters();
        tokio::select! { _ = app.resub.notified() => {}, _ = tokio::time::sleep(Duration::from_secs(1800)) => {} }
    }
}

/// Bars for the chart screen; intraday series for non-crypto symbols are fetched when someone looks at them.
/// Up to `n` stored bars, or everything the source gives for the short steps.
pub async fn chart(app: &App, sym: &str, tf: &str, n: usize) -> Result<Vec<Bar>> {
    let crypto = symbols(app).iter().any(|s| s.sym == sym && s.src == "binance");
    match (tf, crypto) {
        ("1d", _) => Ok(app.db.bars(sym, "1d", n)),
        ("1h", true) => Ok(app.db.bars(sym, "1h", n)),
        ("1m", true) => binance_klines(app, sym, "1m", now_ms() - 1000 * 60_000).await,
        ("5m", true) => binance_klines(app, sym, "5m", now_ms() - 1000 * 300_000).await,
        ("1m", false) => Ok(yahoo_chart(app, sym, "1d", "1m").await?.0),
        ("5m", false) => Ok(yahoo_chart(app, sym, "5d", "5m").await?.0),
        ("1h", false) => Ok(yahoo_chart(app, sym, "3mo", "60m").await?.0),
        _ => Err(anyhow!("unknown timeframe {tf}")),
    }
}

pub async fn depth(app: &App, sym: &str) -> Result<Value> {
    Ok(app.http.get(format!("{BINANCE}/api/v3/depth")).query(&[("symbol", sym), ("limit", "20")]).send().await?.error_for_status()?.json().await?)
}

pub async fn search(app: &App, q: &str) -> Result<Vec<Symbol>> {
    let mut out = vec![];
    let up = q.trim().to_uppercase();
    if (2..=10).contains(&up.len()) && up.chars().all(|c| c.is_ascii_alphanumeric()) {
        let pair = if up.ends_with("USDT") { up.clone() } else { format!("{up}USDT") };
        let r = app.http.get(format!("{BINANCE}/api/v3/ticker/price")).query(&[("symbol", &pair)]).send().await?;
        if r.status().is_success() {
            out.push(Symbol { name: format!("{} (Binance)", pair.trim_end_matches("USDT")), sym: pair, class: "crypto".into(), src: "binance".into(), ccy: "USDT".into() });
        }
    }
    let v: Value = app.http.get("https://query2.finance.yahoo.com/v1/finance/search").query(&[("q", q), ("quotesCount", "8"), ("newsCount", "0")]).send().await?.json().await?;
    for x in v["quotes"].as_array().into_iter().flatten() {
        let Some(s) = x["symbol"].as_str() else { continue };
        let class = match x["quoteType"].as_str().unwrap_or("") {
            "EQUITY" => "equity",
            "ETF" | "MUTUALFUND" => "etf",
            "INDEX" => "index",
            "CURRENCY" => "fx",
            "FUTURE" => "commodity",
            _ => continue,
        };
        let n = x["longname"].as_str().or(x["shortname"].as_str()).unwrap_or(s);
        out.push(Symbol { sym: s.into(), name: format!("{n} ({})", x["exchDisp"].as_str().unwrap_or("")), class: class.into(), src: "yahoo".into(), ccy: String::new() });
    }
    Ok(out)
}

pub async fn add_symbol(app: &App, mut s: Symbol) -> Result<()> {
    if app.db.get("symbol", &s.sym).is_some() {
        return Ok(());
    }
    if s.src == "yahoo" {
        let (_, m) = yahoo_chart(app, &s.sym, "5d", "1d").await?;
        s.ccy = m["currency"].as_str().unwrap_or("USD").into();
        if let Some(q) = quote_from_meta(&m) {
            set_quote(app, &s.sym, q);
        }
    } else {
        s.src = "binance".into();
        let k = binance_klines(app, &s.sym, "1d", now_ms() - 5 * DAY).await?;
        anyhow::ensure!(!k.is_empty(), "no such pair on Binance");
    }
    if let Some((n, _)) = s.name.rsplit_once(" (") {
        s.name = n.to_string();
    }
    app.db.put("symbol", &s.sym, now_ms(), serde_json::to_value(&s)?)?;
    app.resub.notify_waiters();
    Ok(())
}

// ---- currency conversion

/// Value of one unit of `ccy` in EUR, from the ECB reference rates.
pub fn eur_per(app: &App, ccy: &str) -> Option<f64> {
    let (c, k) = match ccy {
        "EUR" => return Some(1.0),
        "GBp" | "GBX" => ("GBP", 0.01),
        "USDT" | "USDC" | "FDUSD" | "BUSD" | "DAI" => ("USD", 1.0),
        c => (c, 1.0),
    };
    let fx = app.fx.read().unwrap();
    let r = fx.get(c).copied()?;
    (r > 0.0).then(|| k / r)
}
