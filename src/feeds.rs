//! Text and macro feeds: news RSS, central banks, arXiv quantitative finance, ECB rates, US Treasury curve, sentiment, weather.
use crate::app::*;
use crate::db::now_ms;
use crate::market::{f, symbols, DAY};
use crate::secure::sha_hex;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::time::Duration;

const NEWS: &[(&str, &str)] = &[
    ("CNBC", "https://search.cnbc.com/rs/search/combinedcms/view.xml?partnerId=wrss01&id=100003114"),
    ("CNBC Markets", "https://search.cnbc.com/rs/search/combinedcms/view.xml?partnerId=wrss01&id=15839069"),
    ("Decrypt", "https://decrypt.co/feed"),
    ("Cointelegraph", "https://cointelegraph.com/rss"),
    ("ECB", "https://www.ecb.europa.eu/rss/press.html"),
    ("Federal Reserve", "https://www.federalreserve.gov/feeds/press_all.xml"),
    ("Yahoo Finance", "https://feeds.finance.yahoo.com/rss/2.0/headline?s=%5EGSPC,BTC-USD,AAPL,NVDA,MSFT&region=US&lang=en-US"),
];

pub fn plain(html: &str) -> String {
    let mut out = String::new();
    let mut tag = false;
    for c in html.chars() {
        match c {
            '<' => tag = true,
            '>' if tag => {
                tag = false;
                out.push(' ');
            }
            c if !tag => out.push(c),
            _ => {}
        }
    }
    let out = out.replace("&amp;", "&").replace("&quot;", "\"").replace("&#39;", "'").replace("&nbsp;", " ").replace("&lt;", "<").replace("&gt;", ">");
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

const UP: &[&str] = &["surge", "surges", "soar", "soars", "rally", "rallies", "gain", "gains", "jump", "jumps", "beat", "beats", "record", "upgrade", "upgraded", "rise", "rises", "rebound", "growth", "bullish", "outperform", "approval", "approved", "profit", "strong", "boost", "climb", "climbs"];
const DOWN: &[&str] = &["plunge", "plunges", "fall", "falls", "drop", "drops", "slump", "slumps", "crash", "crashes", "loss", "losses", "miss", "misses", "downgrade", "downgraded", "lawsuit", "probe", "fraud", "hack", "hacked", "bearish", "weak", "recession", "default", "bankruptcy", "layoffs", "warning", "selloff", "sell-off", "tumble", "tumbles", "decline", "declines", "cut", "cuts", "sink", "sinks", "outflows"];
/// Word-count tone, -1..1. Crude on purpose: labelled as such in the UI.
pub fn tone(t: &str) -> f64 {
    let (mut u, mut d) = (0.0, 0.0);
    for w in t.to_lowercase().split(|c: char| !(c.is_alphanumeric() || c == '-')) {
        if UP.contains(&w) { u += 1.0 }
        if DOWN.contains(&w) { d += 1.0 }
    }
    if u + d == 0.0 { 0.0 } else { (u - d) / (u + d) }
}

fn tags(text: &str, syms: &[(String, String)]) -> Vec<String> {
    let words: std::collections::HashSet<&str> = text.split(|c: char| !c.is_alphanumeric()).collect();
    syms.iter()
        .filter(|(s, n)| {
            let base = s.trim_end_matches("USDT").split('.').next().unwrap_or(s);
            (base.len() >= 3 && base.chars().all(|c| c.is_ascii_uppercase()) && words.contains(base)) || (n.len() >= 4 && !n.contains(' ') && words.contains(n.as_str()))
        })
        .map(|x| x.0.clone())
        .collect()
}

async fn pull_feed(app: &App, src: &str, url: &str, kind: &str) -> Result<usize> {
    let r = app.http.get(url).send().await?.error_for_status()?;
    let raw = r.bytes().await?;
    let syms: Vec<(String, String)> = symbols(app).into_iter().map(|s| (s.sym, s.name)).collect();
    let feed = feed_rs::parser::parse(&raw[..])?;
    let mut n = 0;
    for e in feed.entries {
        let title = plain(&e.title.map(|t| t.content).unwrap_or_default());
        let link = e.links.first().map(|l| l.href.clone()).unwrap_or_default();
        if title.is_empty() || !(link.starts_with("https://") || link.starts_with("http://")) {
            continue;
        }
        let id = sha_hex(link.split('?').next().unwrap_or(&link).as_bytes())[..20].to_string();
        if app.db.has(kind, &id) {
            continue;
        }
        let text: String = plain(&e.summary.map(|s| s.content).unwrap_or_default()).chars().take(2500).collect();
        let ts = e.published.or(e.updated).map(|d| d.timestamp().as_millisecond()).unwrap_or_else(now_ms).min(now_ms());
        let all = format!("{title}. {text}");
        let authors: Vec<String> = e.authors.into_iter().filter_map(|a| a.name).take(4).collect();
        app.db.put(kind, &id, ts, json!({"title": title, "text": text, "link": link, "src": src, "tone": tone(&all), "tags": tags(&all, &syms), "authors": authors}))?;
        n += 1;
    }
    Ok(n)
}

pub async fn news_loop(app: S) {
    loop {
        app.wait_active().await;
        for (src, url) in NEWS {
            let r = pull_feed(&app, src, url, "news").await;
            app.health(&format!("news: {src}"), r.map(|n| format!("{n} new")));
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        tokio::time::sleep(Duration::from_secs(420)).await;
    }
}

pub async fn research_loop(app: S) {
    loop {
        app.wait_active().await;
        let url = "https://export.arxiv.org/api/query?search_query=cat:q-fin.PM+OR+cat:q-fin.TR+OR+cat:q-fin.ST+OR+cat:q-fin.RM&sortBy=submittedDate&sortOrder=descending&max_results=150";
        let r = pull_feed(&app, "arXiv q-fin", url, "paper").await;
        let ok = r.is_ok();
        app.health("research: arXiv", r.map(|n| format!("{n} new papers")));
        tokio::time::sleep(Duration::from_secs(if ok { 12 * 3600 } else { 1800 })).await;
    }
}

fn attrs<'a>(x: &'a str, key: &str) -> Vec<&'a str> {
    x.split(key).skip(1).filter_map(|p| p.split(|c| c == '\'' || c == '"' || c == '<').next()).collect()
}

async fn ecb(app: &App) -> Result<String> {
    let x = app.http.get("https://www.ecb.europa.eu/stats/eurofxref/eurofxref-daily.xml").send().await?.error_for_status()?.text().await?.replace('"', "'");
    let c = attrs(&x, "currency='");
    let r = attrs(&x, "rate='");
    anyhow::ensure!(c.len() > 20 && c.len() == r.len(), "unexpected ECB format");
    let m: serde_json::Map<String, Value> = c.iter().zip(&r).filter_map(|(c, r)| Some((c.to_string(), json!(r.parse::<f64>().ok()?)))).collect();
    let day = attrs(&x, "time='").first().unwrap_or(&"").to_string();
    app.db.put("fx", "latest", now_ms(), json!({"date": day, "rates": m}))?;
    app.load_fx();
    Ok(format!("{} rates, {day}", c.len()))
}

async fn treasury(app: &App) -> Result<String> {
    let ym = chrono::Utc::now().format("%Y%m").to_string();
    let prev = (chrono::Utc::now() - chrono::Duration::days(28)).format("%Y%m").to_string();
    let mut last = String::new();
    for m in [prev, ym] {
        let x = app.http.get("https://home.treasury.gov/resource-center/data-chart-center/interest-rates/pages/xml").query(&[("data", "daily_treasury_yield_curve"), ("field_tdr_date_value_month", &m)]).send().await?.error_for_status()?.text().await?;
        for e in x.split("<m:properties>").skip(1) {
            let tag = |t: &str| e.split(&format!("<d:{t} ")).nth(1).and_then(|p| p.split('>').nth(1)).and_then(|p| p.split('<').next()).map(str::to_string);
            let Some(d) = tag("NEW_DATE") else { continue };
            let d = d[..10.min(d.len())].to_string();
            let mut o = serde_json::Map::new();
            for t in ["1MONTH", "3MONTH", "6MONTH", "1YEAR", "2YEAR", "3YEAR", "5YEAR", "7YEAR", "10YEAR", "20YEAR", "30YEAR"] {
                if let Some(v) = tag(&format!("BC_{t}")).and_then(|v| v.parse::<f64>().ok()) {
                    o.insert(t.into(), json!(v));
                }
            }
            let ts = chrono::NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok().and_then(|x| x.and_hms_opt(0, 0, 0)).map(|x| x.and_utc().timestamp_millis()).unwrap_or(0);
            if !app.db.has("yield", &d) {
                app.db.put("yield", &d, ts, Value::Object(o))?;
            }
            last = d;
        }
    }
    anyhow::ensure!(!last.is_empty(), "no curve in answer");
    Ok(last)
}

async fn fear(app: &App) -> Result<String> {
    let v: Value = app.http.get("https://api.alternative.me/fng/?limit=60").send().await?.error_for_status()?.json().await?;
    for x in v["data"].as_array().context("data")? {
        let ts = f(&x["timestamp"]) as i64 * 1000;
        let id = (ts / DAY).to_string();
        if !app.db.has("fng", &id) {
            app.db.put("fng", &id, ts, json!({"v": f(&x["value"]), "label": x["value_classification"]}))?;
        }
    }
    Ok(format!("{} ({})", v["data"][0]["value"].as_str().unwrap_or("?"), v["data"][0]["value_classification"].as_str().unwrap_or("")))
}

/// Only runs once the owner has set a location. Coordinates are rounded to 0.1° (about 10 km) before they leave the node.
async fn weather(app: &App) -> Result<String> {
    let set = app.db.get("setting", "life").unwrap_or_default();
    let (Some(lat), Some(lon)) = (set["lat"].as_f64(), set["lon"].as_f64()) else { return Ok("off (no location set)".into()) };
    let r = |x: f64| format!("{:.1}", x);
    let v: Value = app.http.get("https://api.open-meteo.com/v1/forecast").query(&[("latitude", r(lat).as_str()), ("longitude", r(lon).as_str()), ("current", "temperature_2m,relative_humidity_2m,wind_speed_10m,weather_code"), ("daily", "temperature_2m_max,temperature_2m_min,precipitation_sum,sunshine_duration,weather_code"), ("timezone", "auto"), ("past_days", "1")]).send().await?.error_for_status()?.json().await?;
    app.db.put("weather", "latest", now_ms(), v.clone())?;
    if let Some(d) = v["daily"]["time"][0].as_str() {
        let ts = now_ms() / DAY * DAY - DAY;
        for (m, k, u) in [("temp_max", "temperature_2m_max", "°C"), ("rain", "precipitation_sum", "mm"), ("sunshine", "sunshine_duration", "h")] {
            if let Some(mut x) = v["daily"][k][0].as_f64() {
                if m == "sunshine" { x /= 3600.0 }
                app.db.put("life", &format!("wx:{m}:{d}"), ts, json!({"metric": m, "value": (x * 10.0).round() / 10.0, "unit": u, "src": "weather"}))?;
            }
        }
    }
    Ok(format!("{} °C", v["current"]["temperature_2m"]))
}

pub async fn macro_loop(app: S) {
    loop {
        app.wait_active().await;
        let r = ecb(&app).await;
        app.health("FX: ECB", r);
        let r = treasury(&app).await;
        app.health("rates: US Treasury", r);
        let r = fear(&app).await;
        app.health("crypto fear & greed", r);
        let r = weather(&app).await;
        app.health("weather", r);
        tokio::select! { _ = app.reload.notified() => {}, _ = tokio::time::sleep(Duration::from_secs(3 * 3600)) => {} }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn text_cleanup_and_tags() {
        assert_eq!(plain("<p>A &amp; B</p>  c"), "A & B c");
        assert!(tone("Stocks plunge as losses mount") < 0.0 && tone("Shares surge to record") > 0.0);
        let s = vec![("BTCUSDT".into(), "Bitcoin".into()), ("AAPL".into(), "Apple".into()), ("KRKG.VI".into(), "Krka".into())];
        assert_eq!(tags("Bitcoin and AAPL rally, applesauce does not", &s), vec!["BTCUSDT", "AAPL"]);
    }
}
