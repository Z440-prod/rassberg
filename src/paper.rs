//! Paper trading ledger, learning from closed trades, insights, portfolio risk and the long-term plan.
use crate::app::*;
use crate::brain::{self, Rng};
use crate::db::{now_ms, Bar};
use crate::market::{eur_per, symbols, DAY};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Position {
    pub qty: f64,
    /// Average cost in EUR per unit, costs included.
    pub avg: f64,
    pub opened: i64,
    pub family: String,
    pub lead: String,
    pub regime: String,
    /// Per-bar volatility at entry, to judge the result in units of risk.
    pub vol: f64,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Ledger {
    pub cash: f64,
    pub start: f64,
    pub since: i64,
    pub pos: HashMap<String, Position>,
    pub fees: f64,
    pub realised: f64,
    pub trades: u32,
    pub wins: u32,
    /// Equal-weight buy-and-hold bought at the same moment, in units per symbol.
    pub bench: HashMap<String, f64>,
}
impl Ledger {
    pub fn new(start: f64) -> Ledger {
        Ledger { cash: start, start, since: now_ms(), pos: HashMap::new(), fees: 0.0, realised: 0.0, trades: 0, wins: 0, bench: HashMap::new() }
    }
    pub fn buy(&mut self, sym: &str, eur: f64, px: f64, cost: f64, meta: Position) -> Result<f64> {
        ensure!(px > 0.0 && eur > 0.0 && eur.is_finite(), "invalid order");
        ensure!(eur <= self.cash + 1e-6, "not enough paper cash (€{:.2} left)", self.cash);
        let fee = eur * cost;
        let qty = (eur - fee) / px;
        self.cash -= eur;
        self.fees += fee;
        let p = self.pos.entry(sym.into()).or_insert(Position { qty: 0.0, avg: 0.0, ..meta });
        p.avg = (p.avg * p.qty + eur) / (p.qty + qty);
        p.qty += qty;
        Ok(qty)
    }
    /// Sells a fraction. Returns (quantity, profit in EUR, profit %, the position before the sale).
    pub fn sell(&mut self, sym: &str, frac: f64, px: f64, cost: f64) -> Result<(f64, f64, f64, Position)> {
        let p = self.pos.get_mut(sym).context("no such paper position")?;
        ensure!(px > 0.0 && frac > 0.0, "invalid order");
        let before = p.clone();
        let q = if frac > 0.98 { p.qty } else { p.qty * frac };
        let gross = q * px;
        let got = gross * (1.0 - cost);
        let pnl = got - q * p.avg;
        p.qty -= q;
        let done = p.qty <= 1e-12;
        if done { self.pos.remove(sym); }
        self.cash += got;
        self.fees += gross * cost;
        self.realised += pnl;
        self.trades += 1;
        self.wins += (pnl > 0.0) as u32;
        Ok((q, pnl, got / (q * before.avg) - 1.0, before))
    }
    pub fn equity(&self, px: impl Fn(&str) -> Option<f64>) -> f64 {
        self.cash + self.pos.iter().map(|(s, p)| p.qty * px(s).unwrap_or(p.avg)).sum::<f64>()
    }
}

pub fn ledger(app: &App, sleeve: &str) -> Ledger {
    app.db.get("ledger", sleeve).and_then(|v| serde_json::from_value(v).ok()).unwrap_or_else(|| Ledger::new(10_000.0))
}
fn save(app: &App, sleeve: &str, l: &Ledger) -> Result<()> {
    app.db.put("ledger", sleeve, now_ms(), serde_json::to_value(l)?)
}

/// EUR price per unit from the live quote.
pub fn px_eur(app: &App, sym: &str) -> Option<f64> {
    let q = app.quote(sym)?;
    Some(q.px * eur_per(app, &q.ccy)?)
}

/// Size multiplier learned from closed trades of one family in one regime: shrunk to 1 until there is evidence, bounded.
pub fn multiplier(app: &App, family: &str, regime: &str) -> f64 {
    app.db.get("skill", &format!("{family}|{regime}")).and_then(|v| v["mult"].as_f64()).unwrap_or(1.0)
}
pub fn learn(old: Option<Value>, z: f64) -> Value {
    let o = old.unwrap_or(json!({"n": 0, "sum": 0.0}));
    let (n, sum) = (o["n"].as_f64().unwrap_or(0.0) + 1.0, o["sum"].as_f64().unwrap_or(0.0) + z.clamp(-3.0, 3.0));
    let shrunk = sum / (n + 10.0);
    json!({"n": n, "sum": sum, "edge": shrunk, "mult": (1.0 + 0.5 * shrunk).clamp(0.5, 1.25)})
}

struct Fill<'a> { sleeve: &'a str, sym: &'a str, side: &'a str, qty: f64, px: f64, why: String }
/// Saves a fill with everything that follows from it (ledger, lesson, learned size) in one transaction.
fn record(app: &App, l: &Ledger, f: Fill, closed: Option<(f64, f64, &Position)>) -> Result<()> {
    let id = format!("{}-{}-{}", now_ms(), f.sleeve, f.sym);
    let mut rows = vec![("ledger", f.sleeve.to_string(), serde_json::to_value(l)?)];
    let mut o = json!({"sleeve": f.sleeve, "sym": f.sym, "side": f.side, "qty": f.qty, "px": f.px, "eur": f.qty * f.px, "why": f.why});
    if let Some((pnl, pct, p)) = closed {
        o["pnl"] = json!(pnl);
        o["pct"] = json!(pct);
        o["held_h"] = json!((now_ms() - p.opened) as f64 / 3.6e6);
        let bar = if f.sleeve == "swing" { 3.6e6 } else { DAY as f64 };
        let bars = ((now_ms() - p.opened) as f64 / bar).max(1.0);
        let z = pct / (p.vol.max(1e-4) * bars.sqrt());
        if !p.family.is_empty() {
            let k = format!("{}|{}", p.family, p.regime);
            let s = learn(app.db.get("skill", &k), z);
            rows.push(("lesson", id.clone(), json!({
                "title": format!("{} {} {:+.2}%", f.sym, if pnl > 0.0 { "gained" } else { "lost" }, pct * 100.0),
                "text": format!("{} {} trade led by {} ({}) entered in a {}. Held {:.1} hours, result {:+.2} EUR after costs, {:+.2} units of risk. Exit: {}. Size for {} in a {} is now x{:.2} after {} closed trades.",
                    f.sleeve, f.sym, p.lead, p.family, p.regime, bars * bar / 3.6e6, pnl, z, f.why, p.family, p.regime, s["mult"].as_f64().unwrap_or(1.0), s["n"]),
                "sym": f.sym, "pnl": pnl, "pct": pct, "z": z, "family": p.family, "regime": p.regime})));
            rows.push(("skill", k, s));
        }
    }
    rows.push(("trade", id, o));
    app.db.put_all(rows)
}

fn rebalance(app: &App, sleeve: &str, tf: &str) -> Result<String> {
    let cap = if sleeve == "swing" { 0.25 } else { 0.12 };
    let mut l = ledger(app, sleeve);
    let now = now_ms();
    struct Want { sym: String, class: String, w: f64, sig: Value }
    let mut wants = vec![];
    for s in symbols(app).into_iter().filter(|s| brain::tradeable(s, tf)) {
        let Some(sig) = app.db.get("signal", &format!("{}@{tf}", s.sym)) else { continue };
        // Only trade on a live price; exchanges that are closed simply wait.
        let Some(q) = app.quote(&s.sym) else { continue };
        if now - q.ts > if s.class == "crypto" { 120_000 } else { 25 * 60_000 } { continue }
        let vol = sig["vol"].as_f64().unwrap_or(1.0).max(0.03);
        let m = multiplier(app, sig["family"].as_str().unwrap_or(""), sig["regime"].as_str().unwrap_or(""));
        wants.push(Want { w: (sig["pos"].as_f64().unwrap_or(0.0) * m * 0.12 / vol / 3.0).min(cap), sym: s.sym, class: s.class, sig });
    }
    let eq = l.equity(|s| px_eur(app, s));
    if l.bench.is_empty() && wants.len() >= 5 {
        let e = l.start / wants.len() as f64;
        l.bench = wants.iter().filter_map(|w| Some((w.sym.clone(), e / px_eur(app, &w.sym)?))).collect();
        save(app, sleeve, &l)?;
    }
    // Scale down if the targets add up to more than the account, counting positions whose market is closed.
    let idle: f64 = l.pos.iter().filter(|(s, _)| !wants.iter().any(|w| w.sym == **s)).map(|(s, p)| p.qty * px_eur(app, s).unwrap_or(p.avg)).sum::<f64>() / eq;
    let sum: f64 = wants.iter().map(|w| w.w).sum();
    let k = ((0.98 - idle).max(0.0) / sum.max(1e-9)).min(1.0);
    let mut n = 0;
    // Sells first, so their cash is available.
    for buying in [false, true] {
        for w in &wants {
            let Some(px) = px_eur(app, &w.sym) else { continue };
            let have = l.pos.get(&w.sym).map(|p| p.qty * px / eq).unwrap_or(0.0);
            let (t, c) = (w.w * k, brain::cost_of(&w.class));
            let diff = t - have;
            let act = (t == 0.0 && have > 0.0) || diff.abs() > 0.25 * t.max(have) && diff.abs() > 0.01;
            if !act || (diff > 0.0) != buying { continue }
            let g = |k: &str| w.sig[k].as_str().unwrap_or("").to_string();
            if buying {
                let eur = (diff * eq).min(l.cash);
                if eur < 20.0 { continue }
                let py = if tf == "1h" { 8766.0f64 } else if w.class == "crypto" { 365.25 } else { 252.0 };
                let meta = Position { qty: 0.0, avg: 0.0, opened: now, family: g("family"), lead: g("lead"), regime: g("regime"), vol: w.sig["vol"].as_f64().unwrap_or(0.5) / py.sqrt() };
                let q = l.buy(&w.sym, eur, px, c, meta)?;
                record(app, &l, Fill { sleeve, sym: &w.sym, side: "buy", qty: q, px, why: format!("{} in a {}", g("lead"), g("regime")) }, None)?;
            } else {
                let (q, pnl, pct, p) = l.sell(&w.sym, if t == 0.0 { 1.0 } else { -diff / have }, px, c)?;
                let why = if t == 0.0 { format!("signal went flat in a {}", g("regime")) } else { "target size fell".into() };
                record(app, &l, Fill { sleeve, sym: &w.sym, side: "sell", qty: q, px, why }, Some((pnl, pct, &p)))?;
            }
            n += 1;
        }
    }
    let eq = l.equity(|s| px_eur(app, s));
    let bench: f64 = l.bench.iter().filter_map(|(s, q)| Some(q * px_eur(app, s)?)).sum();
    let b = |v: f64| vec![Bar { t: now / 3_600_000 * 3_600_000, o: v, h: v, l: v, c: v, v: 0.0 }];
    app.db.put_bars(&format!("PAPER:{sleeve}"), "1h", b(eq))?;
    if bench > 0.0 && l.bench.keys().all(|s| px_eur(app, s).is_some()) {
        app.db.put_bars(&format!("PAPER:{sleeve}:hold"), "1h", b(bench))?;
    }
    Ok(format!("€{eq:.2}, {n} orders"))
}

/// Manual paper orders from the TRADE screen.
pub fn manual(app: &App, sym: &str, side: &str, eur: f64) -> Result<Value> {
    let class = symbols(app).into_iter().find(|s| s.sym == sym).context("add the symbol first")?.class;
    let q = app.quote(sym).context("no live price yet")?;
    ensure!(now_ms() - q.ts < 4 * DAY, "no live price yet");
    let px = px_eur(app, sym).context("no exchange rate yet")?;
    let c = brain::cost_of(&class);
    let mut l = ledger(app, "manual");
    let sig = app.db.get("signal", &format!("{sym}@1d")).unwrap_or(Value::Null);
    let r = match side {
        "buy" => {
            let vol = sig["vol"].as_f64().unwrap_or(0.5) / 365.25f64.sqrt();
            let q = l.buy(sym, eur, px, c, Position { qty: 0.0, avg: 0.0, opened: now_ms(), family: String::new(), lead: "you".into(), regime: sig["regime"].as_str().unwrap_or("").into(), vol })?;
            record(app, &l, Fill { sleeve: "manual", sym, side, qty: q, px, why: "your order".into() }, None)?;
            json!({"qty": q, "px": px})
        }
        "sell" => {
            let have = l.pos.get(sym).context("no such paper position")?.qty * px;
            let (q, pnl, pct, p) = l.sell(sym, (eur / have).min(1.0), px, c)?;
            record(app, &l, Fill { sleeve: "manual", sym, side, qty: q, px, why: "your order".into() }, Some((pnl, pct, &p)))?;
            json!({"qty": q, "px": px, "pnl": pnl})
        }
        _ => bail!("side must be buy or sell"),
    };
    Ok(r)
}

pub async fn trade_loop(app: S) {
    tokio::time::sleep(Duration::from_secs(25)).await;
    let mut last_sig = [0i64; 2];
    loop {
        app.wait_active().await;
        let a = app.clone();
        let due = [now_ms() - last_sig[0] > 1_800_000, now_ms() - last_sig[1] > 600_000];
        let r = tokio::task::spawn_blocking(move || -> Result<String> {
            if due[0] { brain::signals(&a, "1d")?; }
            if due[1] { brain::signals(&a, "1h")?; }
            let c = rebalance(&a, "core", "1d")?;
            let s = rebalance(&a, "swing", "1h")?;
            if due[0] { insights(&a)?; }
            // One point an hour of what the connected accounts are worth, only when every holding has a price.
            let p = portfolio(&a);
            let v = p["total"].as_f64().unwrap_or(0.0);
            if v > 0.0 && p["unpriced"].as_i64().unwrap_or(1) == 0 {
                a.db.put_bars("WORTH", "1h", vec![Bar { t: now_ms() / 3_600_000 * 3_600_000, o: v, h: v, l: v, c: v, v: 0.0 }])?;
            }
            Ok(format!("core {c}; swing {s}"))
        })
        .await;
        for i in 0..2 { if due[i] { last_sig[i] = now_ms() } }
        app.health("paper trading", r.unwrap_or_else(|e| Err(e.into())));
        tokio::select! { _ = app.fresh_bars.notified() => { last_sig = [0; 2]; tokio::time::sleep(Duration::from_secs(8)).await }, _ = tokio::time::sleep(Duration::from_secs(120)) => {} }
    }
}

// ---- insights

fn insight(app: &App, rule: &str, key: &str, sev: u8, title: String, text: String, link: &str) -> Result<()> {
    let id = format!("{rule}:{key}:{}", now_ms() / DAY);
    if app.db.has("insight", &id) { return Ok(()) }
    app.db.put("insight", &id, now_ms(), json!({"title": title, "text": text, "rule": rule, "sev": sev, "go": link}))
}

pub fn insights(app: &App) -> Result<()> {
    for s in symbols(app) {
        let b = app.db.bars(&s.sym, "1d", 300);
        let (Some(q), true) = (app.quote(&s.sym), b.len() > 260) else { continue };
        let r = brain::returns(&b);
        let v = brain::ewvol(&r, 40);
        let sd = v[v.len() - 2];
        let ch = q.px / q.prev - 1.0;
        let go = format!("CHART {}", s.sym);
        if sd > 0.0 && ch.abs() > 2.5 * sd {
            insight(app, "move", &s.sym, 2, format!("{} moved {:+.1}% today", s.name, ch * 100.0), format!("That is {:.1} times its usual daily move of {:.1}%.", ch.abs() / sd, sd * 100.0), &go)?;
        }
        let past = &b[b.len() - 253..b.len() - 1];
        let (hi, lo) = (past.iter().map(|x| x.h).fold(f64::MIN, f64::max), past.iter().map(|x| x.l).fold(f64::MAX, f64::min));
        if q.px > hi { insight(app, "high", &s.sym, 1, format!("{} is at a 52-week high", s.name), format!("Price {:.2} is above the previous 12-month high of {hi:.2}.", q.px), &go)?; }
        if q.px < lo { insight(app, "low", &s.sym, 2, format!("{} is at a 52-week low", s.name), format!("Price {:.2} is below the previous 12-month low of {lo:.2}.", q.px), &go)?; }
        for tf in ["1d"] {
            if let Some(g) = app.db.get("signal", &format!("{}@{tf}", s.sym)) {
                let (a, z) = (g["prev"].as_f64().unwrap_or(0.0), g["pos"].as_f64().unwrap_or(0.0));
                if (a == 0.0) != (z == 0.0) {
                    insight(app, "signal", &s.sym, 1, format!("{}: model went {}", s.name, if z > 0.0 { "long" } else { "flat" }), format!("Daily exposure changed from {:.0}% to {:.0}%, led by {} in a {}.", a * 100.0, z * 100.0, g["lead"].as_str().unwrap_or(""), g["regime"].as_str().unwrap_or("")), &go)?;
                }
            }
        }
    }
    let y = app.db.list("yield", now_ms() - 20 * DAY, 2);
    if let Some((_, _, c)) = y.first() {
        if let (Some(a), Some(b)) = (c["2YEAR"].as_f64(), c["10YEAR"].as_f64()) {
            if a > b { insight(app, "curve", "us", 2, "US yield curve is inverted".into(), format!("2-year {a:.2}% is above 10-year {b:.2}%. Inversions have preceded most US recessions, with long and variable delays."), "MACRO")?; }
        }
    }
    let p = portfolio(app);
    let total = p["total"].as_f64().unwrap_or(0.0);
    if total > 0.0 {
        for h in p["rows"].as_array().into_iter().flatten() {
            let w = h["eur"].as_f64().unwrap_or(0.0) / total;
            if w > 0.35 && h["class"] != "cash" {
                let n = h["asset"].as_str().unwrap_or("?");
                insight(app, "concentration", n, 2, format!("{n} is {:.0}% of your portfolio", w * 100.0), "One holding above 35% dominates the risk of the whole portfolio.".into(), "PORT")?;
            }
        }
    }
    // Spending in one category well above its own monthly average.
    let mut cat: HashMap<String, [f64; 4]> = HashMap::new();
    for (_, ts, t) in app.db.list("tx", now_ms() - 120 * DAY, 20_000) {
        let a = t["eur"].as_f64().unwrap_or(0.0);
        if a < 0.0 { cat.entry(t["category"].as_str().unwrap_or("other").into()).or_default()[((now_ms() - ts) / (30 * DAY)).clamp(0, 3) as usize] -= a; }
    }
    for (c, m) in cat {
        let avg = (m[1] + m[2] + m[3]) / 3.0;
        if m[1] > 0.0 && m[2] > 0.0 && m[3] > 0.0 && m[0] > 1.5 * avg && m[0] - avg > 50.0 {
            insight(app, "spending", &c, 1, format!("Spending on {c} is up"), format!("€{:.0} in the last 30 days against a €{avg:.0} monthly average.", m[0]), "MONEY")?;
        }
    }
    Ok(())
}

// ---- real holdings

pub fn portfolio(app: &App) -> Value {
    let names: HashMap<String, (String, String)> = symbols(app).into_iter().map(|s| (s.sym, (s.name, s.class))).collect();
    let accts: HashMap<String, Value> = app.db.list("account", i64::MIN, 200).into_iter().map(|(i, _, v)| (i, v["label"].clone())).collect();
    let mut rows = vec![];
    let (mut total, mut unpriced) = (0.0, 0);
    for (id, _, h) in app.db.list("holding", i64::MIN, 5000) {
        let q = h["qty"].as_f64().unwrap_or(0.0);
        let sym = h["sym"].as_str().unwrap_or("");
        let asset = h["asset"].as_str().unwrap_or("");
        let px = if sym.is_empty() { None } else { px_eur(app, sym) }.or_else(|| eur_per(app, asset)).or_else(|| Some(h["usd"].as_f64()? * eur_per(app, "USD")?));
        let day = app.quote(sym).map(|q| q.px / q.prev - 1.0);
        let eur = px.map(|p| p * q);
        match eur { Some(e) => total += e, None => unpriced += 1 }
        let class = names.get(sym).map(|x| x.1.clone()).unwrap_or_else(|| if eur_per(app, asset).is_some() { "cash".into() } else { "other".into() });
        rows.push(json!({"id": id, "asset": asset, "sym": sym, "name": names.get(sym).map(|x| x.0.clone()), "class": class, "qty": q, "px": px, "eur": eur, "day": day,
            "cost": h["cost"], "account": h["account"], "label": accts.get(h["account"].as_str().unwrap_or("")).cloned().unwrap_or(h["account"].clone())}));
    }
    rows.sort_by(|a, b| b["eur"].as_f64().unwrap_or(0.0).total_cmp(&a["eur"].as_f64().unwrap_or(0.0)));
    json!({"total": total, "unpriced": unpriced, "rows": rows})
}

/// Historical-simulation risk of a set of weights, from daily closes.
pub fn risk(app: &App, w: &[(String, f64)]) -> Option<Value> {
    let hist: Vec<(String, f64, HashMap<i64, f64>)> = w.iter().filter_map(|(s, w)| {
        let b = app.db.bars(s, "1d", 800);
        (b.len() > 120).then(|| (s.clone(), *w, returns_by_day(&b)))
    }).collect();
    if hist.is_empty() { return None }
    let tot: f64 = hist.iter().map(|h| h.1).sum();
    let mut days: Vec<i64> = hist[0].2.keys().copied().filter(|d| hist.iter().all(|h| h.2.contains_key(d))).collect();
    days.sort();
    if days.len() < 100 { return None }
    let r: Vec<f64> = days.iter().map(|d| hist.iter().map(|h| h.1 / tot * h.2[d]).sum()).collect();
    let mut s = r.clone();
    s.sort_by(f64::total_cmp);
    let k = (s.len() as f64 * 0.05) as usize;
    let span = years_between(days[0], days[days.len() - 1]);
    let py = days.len() as f64 / span;
    let corr: Vec<Vec<f64>> = hist.iter().take(12).map(|a| hist.iter().take(12).map(|b| pearson(&days.iter().map(|d| a.2[d]).collect::<Vec<_>>(), &days.iter().map(|d| b.2[d]).collect::<Vec<_>>())).collect()).collect();
    Some(json!({"stats": brain::stats(&r, py), "var95": -s[k], "es95": -s[..k.max(1)].iter().sum::<f64>() / k.max(1) as f64, "days": days.len(), "names": hist.iter().take(12).map(|h| h.0.clone()).collect::<Vec<_>>(), "corr": corr}))
}
fn returns_by_day(b: &[Bar]) -> HashMap<i64, f64> {
    b.iter().zip(brain::returns(b)).skip(1).map(|(b, r)| (b.t / DAY, r)).collect()
}
/// Both arguments are day numbers, not milliseconds.
fn years_between(a: i64, b: i64) -> f64 { ((b - a) as f64 / 365.25).max(1e-3) }
pub fn pearson(a: &[f64], b: &[f64]) -> f64 {
    let ((ma, sa), (mb, sb)) = (brain::mean_sd(a), brain::mean_sd(b));
    if sa == 0.0 || sb == 0.0 { return 0.0 }
    a.iter().zip(b).map(|(x, y)| (x - ma) * (y - mb)).sum::<f64>() / (a.len() as f64 - 1.0) / sa / sb
}

/// Long-term plan: inverse-volatility weights within the chosen mix and a block-bootstrap projection of monthly saving.
pub fn plan(app: &App, syms: &[String], start: f64, monthly: f64, years: usize, crypto_cap: f64) -> Result<Value> {
    ensure!((1..=40).contains(&years) && monthly >= 0.0 && start >= 0.0 && start.is_finite() && monthly.is_finite(), "check the inputs");
    let class: HashMap<String, String> = symbols(app).into_iter().map(|s| (s.sym, s.class)).collect();
    let mut w = vec![];
    let mut hist = vec![];
    for s in syms {
        let b = app.db.bars(s, "1d", 2600);
        if b.len() < 500 { continue }
        let r = returns_by_day(&b);
        let sd = brain::mean_sd(&r.values().copied().collect::<Vec<_>>()).1;
        w.push((s.clone(), 1.0 / sd));
        hist.push(r);
    }
    ensure!(!w.is_empty(), "pick at least one symbol with two years of history");
    let sum: f64 = w.iter().map(|x| x.1).sum();
    w.iter_mut().for_each(|x| x.1 /= sum);
    let is_c = |s: &str| class.get(s).is_some_and(|c| c == "crypto");
    let c: f64 = w.iter().filter(|x| is_c(&x.0)).map(|x| x.1).sum();
    if c > crypto_cap && c < 1.0 {
        w.iter_mut().for_each(|x| x.1 *= if is_c(&x.0) { crypto_cap / c } else { (1.0 - crypto_cap) / (1.0 - c) });
    }
    let mut days: Vec<i64> = hist[0].keys().copied().filter(|d| hist.iter().all(|h| h.contains_key(d))).collect();
    days.sort();
    ensure!(days.len() > 250, "not enough overlapping history");
    let r: Vec<f64> = days.iter().map(|d| w.iter().zip(&hist).map(|(w, h)| w.1 * h[d]).sum()).collect();
    let span = years_between(days[0], days[days.len() - 1]);
    let per_month = (days.len() as f64 / span / 12.0).round() as usize;
    // The past decade was unusually good. Recentre to a modest expected return so the projection does not extrapolate it.
    let hist_mean = brain::mean_sd(&r).0;
    let assumed = (hist_mean * per_month as f64 * 12.0).min(0.06);
    let adj = assumed / (per_month as f64 * 12.0) - hist_mean;
    let mut rng = Rng::new();
    let months = years * 12;
    let mut paths = vec![Vec::with_capacity(1500); years + 1];
    for _ in 0..1500 {
        let mut v = start;
        paths[0].push(v);
        for m in 1..=months {
            let s = rng.below(r.len());
            for j in 0..per_month { v *= 1.0 + r[(s + j) % r.len()] + adj }
            v += monthly;
            if m % 12 == 0 { paths[m / 12].push(v) }
        }
    }
    let q: Vec<Value> = paths.into_iter().enumerate().map(|(y, mut p)| { p.sort_by(f64::total_cmp); let g = |x: f64| p[((p.len() - 1) as f64 * x) as usize]; json!({"year": y, "paid": start + monthly * 12.0 * y as f64, "p10": g(0.1), "p50": g(0.5), "p90": g(0.9)}) }).collect();
    Ok(json!({"weights": w, "projection": q, "assumed_return": assumed, "historical_return": hist_mean * per_month as f64 * 12.0, "vol": brain::mean_sd(&r).1 * (per_month as f64 * 12.0).sqrt(), "history_years": span, "risk": risk(app, &w)}))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn p() -> Position { Position { qty: 0.0, avg: 0.0, opened: 0, family: "trend".into(), lead: "x".into(), regime: "calm uptrend".into(), vol: 0.02 } }

    #[test]
    fn ledger_conserves_money() {
        let mut l = Ledger::new(1000.0);
        l.buy("A", 500.0, 10.0, 0.001, p()).unwrap();
        l.buy("A", 200.0, 20.0, 0.001, p()).unwrap();
        assert!(l.buy("A", 5000.0, 10.0, 0.001, p()).is_err());
        l.sell("A", 0.5, 15.0, 0.001).unwrap();
        let (_, _, _, _) = l.sell("A", 1.0, 12.0, 0.001).unwrap();
        assert!(l.pos.is_empty());
        // With nothing held, all profit must be in cash.
        assert!((l.cash - l.start - l.realised).abs() < 1e-9, "{l:?}");
        assert_eq!(l.trades, 2);
    }
    #[test]
    fn year_length() {
        let b = crate::brain::tests::series(1462, 0.0, 5);
        let mut d: Vec<i64> = returns_by_day(&b).into_keys().collect();
        d.sort();
        assert!((years_between(d[0], d[d.len() - 1]) - 4.0).abs() < 0.01);
    }
    #[test]
    fn learning_is_bounded_and_directional() {
        let mut s = None;
        for _ in 0..200 { s = Some(learn(s, -9.0)) }
        assert_eq!(s.unwrap()["mult"], 0.5);
        let one = learn(None, 1.0);
        assert!(one["mult"].as_f64().unwrap() > 1.0 && one["mult"].as_f64().unwrap() < 1.06);
    }

    /// The whole loop through the real code path: signal, buy, price falls, signal goes flat, sell, lesson, smaller size.
    #[test]
    fn a_closed_losing_trade_changes_the_next_one() {
        let app = crate::app::test_app("learn");
        let sym = "BTCUSDT";
        app.db.put("symbol", sym, 0, json!({"sym": sym, "name": "Bitcoin", "class": "crypto", "src": "binance", "ccy": "USDT"})).unwrap();
        app.fx.write().unwrap().insert("USD".into(), 1.0);
        let price = |p: f64| crate::market::set_quote(&app, sym, crate::market::Quote { px: p, prev: p, hi: p, lo: p, vol: 0.0, ccy: "USDT".into(), ts: now_ms() });
        let signal = |pos: f64| app.db.put("signal", "BTCUSDT@1h", now_ms(), json!({"pos": pos, "vol": 0.6, "family": "trend", "lead": "Momentum 60", "regime": "volatile downtrend"})).unwrap();
        let mut sizes = vec![];
        for _ in 0..12 {
            price(100.0);
            signal(1.0);
            rebalance(&app, "swing", "1h").unwrap();
            let l = ledger(&app, "swing");
            sizes.push(l.pos[sym].qty * 100.0 / l.equity(|s| px_eur(&app, s)));
            price(97.0);
            signal(0.0);
            rebalance(&app, "swing", "1h").unwrap();
            assert!(ledger(&app, "swing").pos.is_empty());
        }
        assert!(sizes.windows(2).all(|w| w[1] <= w[0] + 1e-9), "size must never grow after losses: {sizes:?}");
        assert!(sizes[11] < 0.75 * sizes[0], "{sizes:?}");
        let skill = app.db.get("skill", "trend|volatile downtrend").unwrap();
        assert_eq!(skill["n"], 12.0);
        // Another family in the same market is not punished for it.
        assert_eq!(multiplier(&app, "breakout", "volatile downtrend"), 1.0);
        // Twelve lessons, all findable, and money adds up.
        assert_eq!(app.db.list("lesson", 0, 100).len(), 12);
        assert!(!app.db.search("momentum lost in a volatile downtrend", &["lesson".into()], 5).is_empty());
        let l = ledger(&app, "swing");
        assert!((l.cash - l.start - l.realised).abs() < 1e-6 && l.wins == 0 && l.trades == 12);
    }
}
