//! HTTPS server: sessions, JSON API, live stream, node-to-node endpoints and the embedded interface.
use crate::app::*;
use crate::db::{now_ms, Bar};
use crate::market::{self, DAY};
use crate::secure::*;
use crate::{accounts, brain, paper};
use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;

pub struct Fail(anyhow::Error);
impl<E: Into<anyhow::Error>> From<E> for Fail {
    fn from(e: E) -> Self { Fail(e.into()) }
}
impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (StatusCode::BAD_REQUEST, Json(json!({"error": format!("{:#}", self.0)}))).into_response()
    }
}
type R = Result<Json<Value>, Fail>;
macro_rules! need { ($c:expr, $($m:tt)*) => { if !$c { return Err(Fail(anyhow::anyhow!($($m)*))) } } }
type Q = Query<HashMap<String, String>>;

const SESSION_DAYS: i64 = 30;
/// Replay protection for node-to-node calls.
static SEEN: Mutex<Vec<(i64, String)>> = Mutex::new(Vec::new());

fn local_net(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_private() || a.is_loopback() || a.is_link_local() || (a.octets()[0] == 100 && (64..128).contains(&a.octets()[1])),
        IpAddr::V6(a) => match a.to_ipv4_mapped() { Some(m) => local_net(IpAddr::V4(m)), None => a.is_loopback() || (a.segments()[0] & 0xfe00) == 0xfc00 || (a.segments()[0] & 0xffc0) == 0xfe80 },
    }
}
fn cookie(h: &HeaderMap) -> Option<&str> {
    h.get(header::COOKIE)?.to_str().ok()?.split(';').find_map(|c| c.trim().strip_prefix("rb="))
}
fn sid(token: &str) -> String { sha_hex(token.as_bytes()) }

async fn guard(State(app): State<S>, ConnectInfo(peer): ConnectInfo<SocketAddr>, req: Request, next: Next) -> Response {
    if !local_net(peer.ip()) {
        return (StatusCode::FORBIDDEN, "This terminal only answers on the local network or VPN.").into_response();
    }
    let p = req.uri().path().to_string();
    let h = req.headers();
    if p.starts_with("/sync/") {
        let g = |k: &str| h.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let (ts, sig) = (g("x-rb-ts"), g("x-rb-sig"));
        let pq = req.uri().path_and_query().map(|x| x.as_str()).unwrap_or("");
        let fresh = ts.parse::<i64>().is_ok_and(|t| (now_ms() - t).abs() < 60_000);
        if !fresh || !app.cluster.verify(&format!("{ts}|{pq}"), &sig) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        {
            let mut s = SEEN.lock().unwrap();
            s.retain(|x| now_ms() - x.0 < 130_000);
            if s.iter().any(|x| x.1 == sig) { return StatusCode::UNAUTHORIZED.into_response() }
            s.push((now_ms(), sig));
        }
        return next.run(req).await;
    }
    let is_api = p.starts_with("/api/");
    if is_api && p != "/api/login" && p != "/api/ingest" {
        let ok = cookie(h).and_then(|t| app.db.get("session", &sid(t))).is_some_and(|s| s["until"].as_i64().unwrap_or(0) > now_ms());
        if !ok { return (StatusCode::UNAUTHORIZED, Json(json!({"error": "sign in"}))).into_response() }
    }
    if req.method() != axum::http::Method::GET && p != "/api/ingest" {
        // Browsers always send Origin on cross-site writes; it must be this server.
        let host = h.get(header::HOST).and_then(|v| v.to_str().ok()).map(str::to_string).or_else(|| req.uri().authority().map(|a| a.to_string())).unwrap_or_default();
        let same = h.get(header::ORIGIN).and_then(|v| v.to_str().ok()).is_none_or(|o| o.trim_start_matches("https://") == host);
        if !same || h.get("x-rassberg").is_none() { return (StatusCode::FORBIDDEN, "cross-site request refused").into_response() }
    }
    let mut r = next.run(req).await;
    let o = r.headers_mut();
    let mut set = |k: header::HeaderName, v: &'static str| { o.insert(k, v.parse().unwrap()); };
    set(header::CONTENT_SECURITY_POLICY, "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'");
    set(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(header::REFERRER_POLICY, "no-referrer");
    set(header::STRICT_TRANSPORT_SECURITY, "max-age=86400");
    if is_api { set(header::CACHE_CONTROL, "no-store") }
    r
}

async fn login(State(app): State<S>, ConnectInfo(peer): ConnectInfo<SocketAddr>, Json(b): Json<Value>) -> Response {
    {
        let mut g = app.logins.lock().unwrap();
        let e = g.entry(peer.ip()).or_insert((0, 0));
        if now_ms() - e.1 > 600_000 { *e = (0, 0) }
        if e.0 >= 8 { return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error": "Too many attempts. Wait ten minutes."}))).into_response() }
        *e = (e.0 + 1, now_ms());
    }
    let pw = b["password"].as_str().unwrap_or("").to_string();
    let stored = app.db.get("setting", "password").and_then(|v| v["hash"].as_str().map(str::to_string)).unwrap_or_default();
    if !tokio::task::spawn_blocking(move || check_password(&pw, &stored)).await.unwrap_or(false) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "Wrong password."}))).into_response();
    }
    app.logins.lock().unwrap().remove(&peer.ip());
    let t = hex::encode(random::<32>());
    let _ = app.db.put("session", &sid(&t), now_ms(), json!({"until": now_ms() + SESSION_DAYS * DAY}));
    // Lax, because the bank sends the browser back here from its own site.
    ([(header::SET_COOKIE, format!("rb={t}; Path=/; Max-Age={}; HttpOnly; Secure; SameSite=Lax", SESSION_DAYS * 86400))], Json(json!({"ok": true}))).into_response()
}
async fn logout(State(app): State<S>, h: HeaderMap) -> R {
    if let Some(t) = cookie(&h) { app.db.del("session", &sid(t))? }
    Ok(Json(json!({"ok": true})))
}
async fn password(State(app): State<S>, Json(b): Json<Value>) -> R {
    let (old, new) = (b["old"].as_str().unwrap_or("").to_string(), b["new"].as_str().unwrap_or("").to_string());
    need!(new.chars().count() >= 10, "use at least 10 characters");
    let stored = app.db.get("setting", "password").and_then(|v| v["hash"].as_str().map(str::to_string)).unwrap_or_default();
    let h = tokio::task::spawn_blocking(move || check_password(&old, &stored).then(|| hash_password(&new))).await?.context("the current password is wrong")?;
    app.db.put("setting", "password", now_ms(), json!({"hash": h}))?;
    for (id, _, _) in app.db.list("session", 0, 1000) { app.db.del("session", &id)? }
    Ok(Json(json!({"ok": true})))
}

async fn boot(State(app): State<S>) -> R {
    let q = app.quotes.read().unwrap().clone();
    // Each symbol gets a month of closes for its sparkline.
    let spark: HashMap<String, Vec<f64>> = market::symbols(&app).iter().map(|s| (s.sym.clone(), app.db.bars(&s.sym, "1d", 30).iter().map(|b| b.c).collect())).collect();
    Ok(Json(json!({"symbols": market::symbols(&app), "quotes": q, "spark": spark, "node": app.cfg.role, "active": app.active(),
        "redirect": accounts::redirect_url(&app), "catalogue": accounts::catalogue(), "live": app.cfg.live_trading, "live_max": app.cfg.live_max_order,
        "ingest": app.db.get("setting", "ingest").is_some(), "life": app.db.get("setting", "life")})))
}
/// Adds the paper accounts up hour by hour; each keeps its last value until its next point.
fn total_line(parts: &[(f64, Vec<Bar>)]) -> Vec<(i64, f64)> {
    let mut times: Vec<i64> = parts.iter().flat_map(|p| p.1.iter().map(|b| b.t)).collect();
    times.sort_unstable();
    times.dedup();
    let mut at = vec![0usize; parts.len()];
    thin(times.into_iter().map(|t| {
        let sum: f64 = parts.iter().zip(&mut at).map(|((start, b), i)| {
            while *i < b.len() && b[*i].t <= t { *i += 1 }
            if *i > 0 { b[*i - 1].c } else { *start }
        }).sum();
        (t, tidy(sum))
    }).collect(), 400)
}
/// Keeps at most `max` evenly spaced points, always including the newest.
fn thin(v: Vec<(i64, f64)>, max: usize) -> Vec<(i64, f64)> {
    let (n, step) = (v.len(), v.len().div_ceil(max).max(1));
    v.into_iter().enumerate().filter(|(i, _)| (n - 1 - i).is_multiple_of(step)).map(|x| x.1).collect()
}
async fn home(State(app): State<S>) -> R {
    let l = |k: &str, n: usize| app.db.list(k, 0, n).into_iter().map(|(id, ts, mut v)| { v["id"] = json!(id); v["ts"] = json!(ts); v }).collect::<Vec<_>>();
    let news: Vec<Value> = l("news", 14).into_iter().map(|v| json!({"title": v["title"], "link": v["link"], "src": v["src"], "tone": v["tone"], "ts": v["ts"]})).collect();
    let last = |s: &str| app.db.bars(s, "1h", 24 * 90);
    let (mut own, mut held, mut sleeves) = (vec![], vec![], vec![]);
    for s in ["core", "swing"] {
        let g = paper::ledger(&app, s);
        let hold = last(&format!("PAPER:{s}:hold"));
        sleeves.push(json!({"name": s, "start": g.start, "equity": g.equity(|x| paper::px_eur(&app, x)), "hold": hold.last().map(|b| b.c)}));
        own.push((g.start, last(&format!("PAPER:{s}"))));
        held.push((g.start, hold));
    }
    let worth = thin(last("WORTH").iter().map(|b| (b.t, tidy(b.c))).collect(), 400);
    Ok(Json(json!({"trades": l("trade", 8), "insights": l("insight", 14), "news": news, "portfolio": paper::portfolio(&app), "sleeves": sleeves, "line": total_line(&own), "held": total_line(&held), "worth": worth, "fng": l("fng", 1), "weather": app.db.get("weather", "latest")})))
}
async fn stream(State(app): State<S>) -> impl IntoResponse {
    let s = tokio_stream::wrappers::BroadcastStream::new(app.tx.subscribe()).filter_map(|m| async move { Some(Ok::<_, std::convert::Infallible>(Event::default().data(m.ok()?))) });
    ([("x-accel-buffering", "no")], Sse::new(s).keep_alive(KeepAlive::default()))
}
fn arg<'a>(q: &'a HashMap<String, String>, k: &str) -> &'a str { q.get(k).map(String::as_str).unwrap_or("") }

/// Prices with the digits a chart can show. Some sources send 141.44000244140625, which triples the size of the answer.
fn tidy(v: f64) -> f64 {
    let k = if v.abs() >= 1000.0 { 1e2 } else if v.abs() >= 1.0 { 1e4 } else { 1e8 };
    (v * k).round() / k
}
#[derive(serde::Serialize)]
struct Chart { bars: Vec<(i64, f64, f64, f64, f64, f64)>, more: bool, signal: Option<Value>, signal1h: Option<Value>, news: Vec<Value>, analogs: Option<Value> }

/// The newest 700 bars and everything around them. `all=1` sends the full history, which the chart asks for when someone zooms out.
async fn chart(State(app): State<S>, Query(q): Q) -> Result<Json<Chart>, Fail> {
    const FIRST: usize = 700;
    let (s, tf, all) = (arg(&q, "sym"), arg(&q, "tf"), arg(&q, "all") == "1");
    let mut b = market::chart(&app, s, tf, if all { 2600 } else { FIRST + 1 }).await?;
    let more = !all && b.len() > FIRST;
    if more { b.drain(..b.len() - FIRST); }
    let bars = b.iter().map(|b| (b.t, tidy(b.o), tidy(b.h), tidy(b.l), tidy(b.c), tidy(b.v))).collect();
    if all { return Ok(Json(Chart { bars, more, signal: None, signal1h: None, news: vec![], analogs: None })) }
    let news: Vec<Value> = app.db.list_with("news", now_ms() - 60 * DAY, &json!(s).to_string(), 60).into_iter().filter(|n| n.2["tags"].as_array().is_some_and(|t| t.iter().any(|t| t == s))).take(20).map(|(id, ts, v)| json!({"id": id, "ts": ts, "title": v["title"], "link": v["link"], "src": v["src"], "tone": v["tone"]})).collect();
    let analogs = similar_days(&app, s).await?;
    Ok(Json(Chart { bars, more, signal: app.db.get("signal", &format!("{s}@1d")), signal1h: app.db.get("signal", &format!("{s}@1h")), news, analogs }))
}
/// The comparison with similar past days reads ten years of history, so each answer is kept for five minutes.
async fn similar_days(app: &S, sym: &str) -> Result<Option<Value>, Fail> {
    static KEPT: std::sync::LazyLock<std::sync::Mutex<HashMap<String, (i64, Option<Value>)>>> = std::sync::LazyLock::new(Default::default);
    if let Some((t, v)) = KEPT.lock().unwrap().get(sym) && now_ms() - t < 5 * 60_000 { return Ok(v.clone()) }
    let (a, s) = (app.clone(), sym.to_string());
    let v = tokio::task::spawn_blocking(move || brain::analogs(&a.db.bars(&s, "1d", 2600), 20, 40)).await?;
    let mut k = KEPT.lock().unwrap();
    if k.len() > 200 { k.clear() }
    k.insert(sym.to_string(), (now_ms(), v.clone()));
    Ok(v)
}
async fn depth(State(app): State<S>, Query(q): Q) -> R { Ok(Json(market::depth(&app, arg(&q, "sym")).await?)) }
async fn find(State(app): State<S>, Query(q): Q) -> R { Ok(Json(serde_json::to_value(market::search(&app, arg(&q, "q")).await?)?)) }
async fn watch(State(app): State<S>, Json(b): Json<Value>) -> R {
    market::add_symbol(&app, serde_json::from_value(b)?).await?;
    Ok(Json(json!({"ok": true})))
}
async fn unwatch(State(app): State<S>, Json(b): Json<Value>) -> R {
    app.db.del("symbol", b["sym"].as_str().context("sym")?)?;
    app.resub.notify_waiters();
    Ok(Json(json!({"ok": true})))
}
async fn search(State(app): State<S>, Query(q): Q) -> R {
    let kinds: Vec<String> = arg(&q, "kinds").split(',').filter(|s| !s.is_empty()).map(str::to_string).collect();
    let text = arg(&q, "q").chars().take(400).collect::<String>();
    let t = std::time::Instant::now();
    let r = tokio::task::spawn_blocking(move || app.db.search(&text, &kinds, 40)).await?;
    Ok(Json(json!({"hits": r, "ms": t.elapsed().as_secs_f64() * 1000.0})))
}
async fn list(State(app): State<S>, Query(q): Q) -> R {
    let k = arg(&q, "kind");
    need!(["news", "paper", "lesson", "insight", "trade", "life", "note", "fng", "yield", "skill", "signal", "trial-1d", "trial-1h"].contains(&k), "unknown list");
    let n = arg(&q, "n").parse().unwrap_or(100usize).min(5000);
    Ok(Json(json!(app.db.list(k, 0, n).into_iter().map(|(id, ts, mut v)| { v["id"] = json!(id); v["ts"] = json!(ts); v }).collect::<Vec<_>>())))
}
async fn port(State(app): State<S>) -> R {
    let p = paper::portfolio(&app);
    let w: Vec<(String, f64)> = p["rows"].as_array().into_iter().flatten().filter_map(|r| Some((r["sym"].as_str().filter(|s| !s.is_empty())?.to_string(), r["eur"].as_f64()?))).fold(HashMap::<String, f64>::new(), |mut m, (s, e)| { *m.entry(s).or_default() += e; m }).into_iter().collect();
    let r = paper::risk(&app, &w);
    Ok(Json(json!({"portfolio": p, "risk": r, "accounts": accounts::list(&app)})))
}
async fn plan(State(app): State<S>, Json(b): Json<Value>) -> R {
    let s: Vec<String> = serde_json::from_value(b["symbols"].clone())?;
    let g = |k: &str, d: f64| b[k].as_f64().unwrap_or(d);
    let (a, m, y, c) = (g("start", 0.0), g("monthly", 100.0), g("years", 10.0) as usize, g("crypto_cap", 0.1).clamp(0.0, 1.0));
    Ok(Json(tokio::task::spawn_blocking(move || paper::plan(&app, &s, a, m, y, c)).await??))
}
async fn brain_view(State(app): State<S>) -> R {
    let l = |k: &str, n: usize| app.db.list(k, 0, n).into_iter().map(|(id, ts, mut v)| { v["id"] = json!(id); v["ts"] = json!(ts); v }).collect::<Vec<_>>();
    let led: Vec<Value> = ["core", "swing", "manual"].iter().map(|s| {
        let g = paper::ledger(&app, s);
        let pos: Vec<Value> = g.pos.iter().map(|(k, p)| { let x = paper::px_eur(&app, k); json!({"sym": k, "qty": p.qty, "avg": p.avg, "px": x, "eur": x.map(|x| x * p.qty), "pnl": x.map(|x| (x - p.avg) * p.qty), "pct": x.map(|x| x / p.avg - 1.0), "lead": p.lead, "regime": p.regime, "opened": p.opened}) }).collect();
        json!({"name": s, "equity": g.equity(|x| paper::px_eur(&app, x)), "cash": g.cash, "start": g.start, "since": g.since, "fees": g.fees, "realised": g.realised, "trades": g.trades, "wins": g.wins, "pos": pos})
    }).collect();
    Ok(Json(json!({"d": app.db.get("backtest", "1d"), "h": app.db.get("backtest", "1h"), "elites": l("elite", 8), "trials_d": l("trial-1d", 30), "trials_h": l("trial-1h", 30), "skills": l("skill", 60), "ledgers": led, "trades": l("trade", 80), "lessons": l("lesson", 40), "signals": l("signal", 200)})))
}
async fn order(State(app): State<S>, Json(b): Json<Value>) -> R {
    let s = |k: &str| b[k].as_str().unwrap_or("").to_string();
    let amt = b["amount"].as_f64().context("enter an amount")?;
    if b["real"] == true {
        return Ok(Json(accounts::live_order(&app, &s("account"), &s("sym"), &s("side").to_uppercase(), amt, &s("confirm")).await?));
    }
    need!(app.active(), "this node is on standby; use the main one");
    Ok(Json(paper::manual(&app, &s("sym"), &s("side"), amt)?))
}
async fn money(State(app): State<S>) -> R { Ok(Json(tokio::task::spawn_blocking(move || accounts::money(&app)).await?)) }
async fn connect(State(app): State<S>, Json(b): Json<Value>) -> R {
    need!(app.active(), "this node is on standby; connect accounts on the main one");
    Ok(Json(accounts::connect(&app, b["type"].as_str().unwrap_or(""), b["label"].as_str().unwrap_or(""), &b["fields"]).await?))
}
async fn phantom(State(app): State<S>, Json(b): Json<Value>) -> R {
    let (a, m) = (b["address"].as_str().unwrap_or(""), b["message"].as_str().unwrap_or(""));
    let ts: i64 = m.rsplit(' ').next().and_then(|x| x.parse().ok()).unwrap_or(0);
    need!(m.starts_with("Rassberg read-only link ") && (now_ms() - ts).abs() < 300_000, "the link request expired, try again");
    need!(accounts::verify_solana(a, m, b["signature"].as_str().unwrap_or("")), "the wallet signature does not match the address");
    Ok(Json(accounts::connect(&app, "solana", "Phantom", &json!({"address": a})).await?))
}
async fn disconnect(State(app): State<S>, Json(b): Json<Value>) -> R { accounts::remove(&app, b["id"].as_str().context("id")?)?; Ok(Json(json!({"ok": true}))) }
async fn resync(State(app): State<S>, Json(b): Json<Value>) -> R { accounts::sync_one(&app, b["id"].as_str().context("id")?).await?; Ok(Json(json!({"ok": true}))) }
async fn csv(State(app): State<S>, Json(b): Json<Value>) -> R { Ok(Json(accounts::import_csv(&app, b["label"].as_str().unwrap_or(""), b["text"].as_str().context("no file")?).await?)) }
async fn holding(State(app): State<S>, Json(b): Json<Value>) -> R { accounts::manual_holding(&app, b["sym"].as_str().context("symbol")?, b["qty"].as_f64().context("enter a quantity")?, b["cost"].as_f64()).await?; Ok(Json(json!({"ok": true}))) }

async fn bank_cb(State(app): State<S>, Query(q): Q) -> Response {
    if let Some(e) = q.get("error") { eprintln!("bank approval ended: {e}"); return Redirect::to("/#CONN").into_response() }
    match accounts::bank_callback(&app, arg(&q, "state"), arg(&q, "code")).await {
        Ok(_) => Redirect::to("/#CONN").into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, format!("The bank link could not be completed: {e:#}")).into_response(),
    }
}

// ---- life data

fn put_life(app: &App, v: &Value, src: &str) -> Result<()> {
    let m: String = v["metric"].as_str().context("metric")?.trim().to_lowercase().chars().take(40).collect();
    anyhow::ensure!(!m.is_empty(), "name the metric");
    let x = v["value"].as_f64().filter(|x| x.is_finite()).context("value must be a number")?;
    let ts = v["ts"].as_i64().or_else(|| v["date"].as_str().and_then(accounts::day_ms)).unwrap_or_else(now_ms);
    let id = format!("{m}:{}:{ts}", src);
    app.db.put("life", &id, ts, json!({"metric": m, "value": x, "unit": v["unit"].as_str().unwrap_or("").chars().take(12).collect::<String>(), "src": src}))
}
async fn life_add(State(app): State<S>, Json(b): Json<Value>) -> R { put_life(&app, &b, "you")?; Ok(Json(json!({"ok": true}))) }
async fn note_add(State(app): State<S>, Json(b): Json<Value>) -> R {
    let t: String = b["text"].as_str().unwrap_or("").trim().chars().take(20_000).collect();
    need!(!t.is_empty(), "the note is empty");
    let id = b["id"].as_str().map(str::to_string).unwrap_or_else(|| now_ms().to_string());
    app.db.put("note", &id, now_ms(), json!({"title": t.lines().next().unwrap_or("").chars().take(90).collect::<String>(), "text": t}))?;
    Ok(Json(json!({"ok": true})))
}
async fn del(State(app): State<S>, Json(b): Json<Value>) -> R {
    let k = b["kind"].as_str().unwrap_or("");
    need!(["life", "note", "tx"].contains(&k), "cannot delete that");
    app.db.del(k, b["id"].as_str().context("id")?)?;
    Ok(Json(json!({"ok": true})))
}
async fn settings(State(app): State<S>, Json(b): Json<Value>) -> R {
    if let Some(l) = b.get("life") {
        app.db.put("setting", "life", now_ms(), json!({"lat": l["lat"].as_f64(), "lon": l["lon"].as_f64()}))?;
        app.reload.notify_waiters();
    }
    if b["new_ingest"] == true {
        let t = hex::encode(random::<20>());
        app.db.put("setting", "ingest", now_ms(), json!({"hash": sid(&t)}))?;
        return Ok(Json(json!({"token": t})));
    }
    Ok(Json(json!({"ok": true})))
}
/// For phone shortcuts and scripts: `Authorization: Bearer <token>`, body {"metric","value","unit","ts"} or an array of them.
async fn ingest(State(app): State<S>, h: HeaderMap, Json(b): Json<Value>) -> Response {
    let t = h.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).unwrap_or("");
    let ok = app.db.get("setting", "ingest").is_some_and(|s| s["hash"] == sid(t));
    if !ok { return StatusCode::UNAUTHORIZED.into_response() }
    let v = if let Value::Array(a) = b { a } else { vec![b] };
    let mut n = 0;
    for x in v.iter().take(5000) {
        if let Err(e) = put_life(&app, x, "phone") { return (StatusCode::BAD_REQUEST, format!("item {n}: {e}")).into_response() }
        n += 1;
    }
    Json(json!({"stored": n})).into_response()
}
async fn life(State(app): State<S>) -> R {
    let mut m: std::collections::BTreeMap<String, (String, std::collections::BTreeMap<i64, Vec<f64>>)> = Default::default();
    for (_, ts, v) in app.db.list("life", now_ms() - 400 * DAY, 50_000) {
        let e = m.entry(v["metric"].as_str().unwrap_or("").into()).or_default();
        if e.0.is_empty() { e.0 = v["unit"].as_str().unwrap_or("").into() }
        e.1.entry(ts / DAY).or_default().push(v["value"].as_f64().unwrap_or(0.0));
    }
    for (_, ts, t) in app.db.list("tx", now_ms() - 400 * DAY, 50_000) {
        if let Some(x) = t["eur"].as_f64().filter(|x| *x < 0.0) {
            if t["category"] != "investing" { let e = m.entry("spending".into()).or_default(); e.0 = "€".into(); e.1.entry(ts / DAY).or_default().push(-x) }
        }
    }
    let sum = ["steps", "spending", "rain", "water", "workout", "calories"];
    let daily: Vec<(String, String, std::collections::BTreeMap<i64, f64>)> = m.into_iter().map(|(k, (u, d))| { let add = sum.contains(&k.as_str()); (k, u, d.into_iter().map(|(t, v)| (t, if add { v.iter().sum() } else { v.iter().sum::<f64>() / v.len() as f64 })).collect()) }).collect();
    let mut links = vec![];
    for i in 0..daily.len() {
        for j in i + 1..daily.len() {
            let (a, b): (Vec<f64>, Vec<f64>) = daily[i].2.iter().filter_map(|(d, x)| Some((*x, *daily[j].2.get(d)?))).unzip();
            if a.len() >= 14 {
                let r = paper::pearson(&a, &b);
                // |r| beyond about 2/√n is unlikely by chance for a single pair.
                links.push(json!({"a": daily[i].0, "b": daily[j].0, "r": r, "n": a.len(), "strong": r.abs() > 2.6 / (a.len() as f64).sqrt()}));
            }
        }
    }
    links.sort_by(|a, b| b["r"].as_f64().unwrap_or(0.0).abs().total_cmp(&a["r"].as_f64().unwrap_or(0.0).abs()));
    links.truncate(12);
    let notes: Vec<Value> = app.db.list("note", 0, 60).into_iter().map(|(id, ts, mut v)| { v["id"] = json!(id); v["ts"] = json!(ts); v }).collect();
    Ok(Json(json!({"series": daily.iter().map(|(k, u, d)| json!({"metric": k, "unit": u, "days": d.iter().map(|(t, v)| json!([t * DAY, v])).collect::<Vec<_>>()})).collect::<Vec<_>>(), "links": links, "notes": notes, "weather": app.db.get("weather", "latest")})))
}
async fn system(State(app): State<S>) -> R {
    let a = app.clone();
    let me = tokio::task::spawn_blocking(move || node_stats(&a)).await?;
    let h = |r: &str, k: &str| app.db.bars(&format!("SYS:{r}:{k}"), "5m", 288).into_iter().map(|b| json!([b.t, b.c])).collect::<Vec<_>>();
    let hist: Value = ["alpha", "beta"].iter().map(|r| (r.to_string(), json!({"temp": h(r, "temp"), "load": h(r, "load"), "mem": h(r, "mem")}))).collect::<serde_json::Map<_, _>>().into();
    Ok(Json(json!({"me": me, "peer": *app.peer_status.lock().unwrap(), "peer_seen": app.peer_ok.load(std::sync::atomic::Ordering::Relaxed), "history": hist})))
}

// ---- node to node

async fn sync_changes(State(app): State<S>, Query(q): Q) -> Response {
    let since = arg(&q, "since").parse().unwrap_or(0);
    match tokio::task::spawn_blocking(move || app.db.changes(since, 4000)).await {
        Ok(Ok(c)) => Json(c).into_response(),
        _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn sync_status(State(app): State<S>) -> Response {
    let a = app.clone();
    let s = tokio::task::spawn_blocking(move || node_stats(&a)).await.unwrap_or(Value::Null);
    let q = app.quotes.read().unwrap().clone();
    Json(json!({"stats": s, "quotes": q})).into_response()
}

// ---- interface files

fn asset(ct: &'static str, b: &'static [u8], cache: &'static str) -> Response {
    ([(header::CONTENT_TYPE, ct), (header::CACHE_CONTROL, cache)], Body::from(b)).into_response()
}
fn gzip(b: &[u8], level: u32) -> Vec<u8> {
    use std::io::Write;
    let mut e = flate2::write::GzEncoder::new(Vec::with_capacity(b.len() / 3), flate2::Compression::new(level));
    e.write_all(b).and_then(|_| e.finish()).unwrap_or_default()
}
fn takes_gzip(h: &HeaderMap) -> bool { h.get(header::ACCEPT_ENCODING).and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains("gzip")) }

/// An interface file, compressed once, with a fingerprint so an unchanged file costs the browser one empty answer.
struct Packed { etag: String, gz: Vec<u8> }
fn page(ct: &'static str, b: &'static [u8], cell: &'static std::sync::OnceLock<Packed>, h: &HeaderMap) -> Response {
    let p = cell.get_or_init(|| Packed { etag: format!("\"{}\"", &sha_hex(b)[..16]), gz: gzip(b, 9) });
    let head = [(header::CACHE_CONTROL, "no-cache"), (header::VARY, "accept-encoding"), (header::ETAG, p.etag.as_str())];
    if h.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains(&p.etag)) {
        return (StatusCode::NOT_MODIFIED, head).into_response();
    }
    if takes_gzip(h) {
        return (head, [(header::CONTENT_TYPE, ct), (header::CONTENT_ENCODING, "gzip")], Body::from(p.gz.as_slice())).into_response();
    }
    (head, [(header::CONTENT_TYPE, ct)], Body::from(b)).into_response()
}
/// Compresses larger data answers. The live stream and the link between the nodes are left alone.
async fn squeeze(req: Request, next: Next) -> Response {
    let on = req.uri().path().starts_with("/api/") && takes_gzip(req.headers());
    let r = next.run(req).await;
    if !on || r.headers().get(header::CONTENT_TYPE).is_none_or(|v| v != "application/json") { return r }
    let (mut parts, body) = r.into_parts();
    let Ok(b) = axum::body::to_bytes(body, 64 << 20).await else { return StatusCode::INTERNAL_SERVER_ERROR.into_response() };
    if b.len() < 1400 { return Response::from_parts(parts, Body::from(b)) }
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(header::CONTENT_ENCODING, header::HeaderValue::from_static("gzip"));
    Response::from_parts(parts, Body::from(gzip(&b, 3)))
}
macro_rules! ui { ($f:literal, $ct:literal) => { get(|h: HeaderMap| async move { static P: std::sync::OnceLock<Packed> = std::sync::OnceLock::new(); page($ct, include_bytes!(concat!("../ui/", $f)), &P, &h) }) } }
macro_rules! font { ($r:expr, $($f:literal),*) => { $r$(.route(concat!("/fonts/", $f), get(|| async { asset("font/woff2", include_bytes!(concat!("../ui/fonts/", $f)), "max-age=31536000, immutable") })))* } }

pub fn router(app: S) -> Router {
    let r = Router::new()
        .route("/", ui!("index.html", "text/html; charset=utf-8"))
        .route("/app.js", ui!("app.js", "text/javascript; charset=utf-8"))
        .route("/style.css", ui!("style.css", "text/css; charset=utf-8"))
        .route("/icon.svg", ui!("icon.svg", "image/svg+xml"))
        .route("/manifest.json", ui!("manifest.json", "application/manifest+json"))
        .route("/ca.crt", get(|State(a): State<S>| async move { ([(header::CONTENT_TYPE, "application/x-x509-ca-cert"), (header::CONTENT_DISPOSITION, "attachment; filename=\"rassberg-ca.crt\"")], a.cluster.ca_cert.clone()) }))
        .route("/healthz", get(|State(a): State<S>| async move { Json(json!({"ok": true, "role": a.cfg.role, "active": a.active()})) }))
        .route("/bank/callback", get(bank_cb))
        .route("/sync/changes", get(sync_changes)).route("/sync/status", get(sync_status))
        .route("/api/login", post(login)).route("/api/logout", post(logout)).route("/api/password", post(password))
        .route("/api/boot", get(boot)).route("/api/home", get(home)).route("/api/stream", get(stream))
        .route("/api/chart", get(chart)).route("/api/depth", get(depth)).route("/api/find", get(find)).route("/api/watch", post(watch)).route("/api/unwatch", post(unwatch))
        .route("/api/search", get(search)).route("/api/list", get(list)).route("/api/port", get(port)).route("/api/plan", post(plan))
        .route("/api/brain", get(brain_view)).route("/api/order", post(order)).route("/api/money", get(money))
        .route("/api/connect", post(connect)).route("/api/phantom", post(phantom)).route("/api/disconnect", post(disconnect)).route("/api/resync", post(resync))
        .route("/api/csv", post(csv)).route("/api/holding", post(holding))
        .route("/api/life", get(life).post(life_add)).route("/api/note", post(note_add)).route("/api/delete", post(del)).route("/api/settings", post(settings))
        .route("/api/ingest", post(ingest)).route("/api/system", get(system));
    font!(r, "figtree-latin.woff2", "figtree-latin-ext.woff2")
        .layer(DefaultBodyLimit::max(12 << 20))
        .layer(axum::middleware::from_fn(squeeze))
        .layer(from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

pub async fn serve(app: S) -> Result<()> {
    let (cert, key) = app.cluster.leaf(&app.cfg.names)?;
    let tls = axum_server::tls_rustls::RustlsConfig::from_pem(cert.into_bytes(), key.into_bytes()).await?;
    let addr: SocketAddr = app.cfg.bind.parse().context("bind address")?;
    println!("rassberg {} ({}) on https://{addr}", env!("CARGO_PKG_VERSION"), app.cfg.role);
    axum_server::bind_rustls(addr, tls).serve(router(app).into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paper_accounts_add_up_to_one_line() {
        let bar = |t: i64, c: f64| Bar { t, o: c, h: c, l: c, c, v: 0.0 };
        // The second account starts later: until then it counts with its starting money.
        let l = total_line(&[(100.0, vec![bar(1, 110.0), bar(2, 120.0), bar(3, 130.0)]), (50.0, vec![bar(2, 60.0)])]);
        assert_eq!(l, [(1, 160.0), (2, 180.0), (3, 190.0)]);
        assert!(total_line(&[]).is_empty());
        let t = thin((0..1000).map(|i| (i, i as f64)).collect(), 400);
        assert!(t.len() <= 400 && t.last() == Some(&(999, 999.0)));
    }
    #[test]
    fn chart_numbers_lose_only_noise() {
        assert_eq!(tidy(141.44000244140625), 141.44);
        assert_eq!(tidy(45021.49), 45021.49);
        assert_eq!(tidy(0.04773), 0.04773);
        assert_eq!(tidy(-7349.16015625), -7349.16);
    }
    #[test]
    fn interface_files_are_compressed_and_cached() {
        static P: std::sync::OnceLock<Packed> = std::sync::OnceLock::new();
        let src = include_bytes!("../ui/app.js");
        let mut h = HeaderMap::new();
        let plain = page("text/javascript", src, &P, &h);
        assert!(plain.headers().get(header::CONTENT_ENCODING).is_none());
        h.insert(header::ACCEPT_ENCODING, "gzip, br".parse().unwrap());
        let r = page("text/javascript", src, &P, &h);
        assert_eq!(r.headers()[header::CONTENT_ENCODING], "gzip");
        let gz = &P.get().unwrap().gz;
        let mut back = vec![];
        std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&gz[..]), &mut back).unwrap();
        assert!(back == src && gz.len() * 2 < src.len());
        h.insert(header::IF_NONE_MATCH, r.headers()[header::ETAG].clone());
        assert_eq!(page("text/javascript", src, &P, &h).status(), StatusCode::NOT_MODIFIED);
    }
    #[test]
    fn only_local_addresses() {
        for ok in ["192.168.1.5", "10.0.0.1", "127.0.0.1", "100.101.1.1", "fe80::1", "::ffff:192.168.1.9"] { assert!(local_net(ok.parse().unwrap()), "{ok}") }
        for no in ["8.8.8.8", "100.200.1.1", "2a00:1450::1", "::ffff:1.1.1.1"] { assert!(!local_net(no.parse().unwrap()), "{no}") }
    }
}
