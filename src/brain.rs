//! Strategy bank, online learner and the evolution loop. Everything is long/flat and causal: a position decided at the
//! close of bar i uses bars up to i and earns the return of bar i+1, less costs.
use crate::app::*;
use crate::db::{now_ms, Bar};
use crate::market::{symbols, Symbol, DAY};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

pub const FAMILIES: [&str; 6] = ["hold", "trend", "crossover", "breakout", "reversion", "vol-managed"];

#[derive(Clone, Copy, Debug)]
pub enum Rule {
    Hold,
    Momentum(usize),
    Cross(usize, usize),
    Donchian(usize),
    Rsi(usize, f64, usize),
    Bands(usize, f64),
    VolManaged(usize),
    MomVol(usize),
}

pub fn bank() -> Vec<(&'static str, usize, Rule)> {
    use Rule::*;
    vec![
        ("Hold", 0, Hold),
        ("Momentum 20", 1, Momentum(20)), ("Momentum 60", 1, Momentum(60)), ("Momentum 120", 1, Momentum(120)), ("Momentum 250", 1, Momentum(250)),
        ("SMA 10/50", 2, Cross(10, 50)), ("SMA 20/100", 2, Cross(20, 100)), ("SMA 50/200", 2, Cross(50, 200)),
        ("Donchian 20", 3, Donchian(20)), ("Donchian 55", 3, Donchian(55)), ("Donchian 100", 3, Donchian(100)),
        ("RSI-2 dip in uptrend", 4, Rsi(2, 10.0, 200)), ("RSI-14 oversold", 4, Rsi(14, 32.0, 0)), ("Band reversion 20", 4, Bands(20, 2.0)),
        ("Vol-managed 20", 5, VolManaged(20)), ("Vol-managed 60", 5, VolManaged(60)), ("Momentum 120 vol-managed", 5, MomVol(120)),
    ]
}

// ---- indicators (index i uses only bars 0..=i)

pub fn sma(c: &[f64], n: usize) -> Vec<f64> {
    let mut s = 0.0;
    (0..c.len()).map(|i| { s += c[i]; if i >= n { s -= c[i - n] } if i + 1 >= n { s / n as f64 } else { f64::NAN } }).collect()
}
pub fn rsi(c: &[f64], n: usize) -> Vec<f64> {
    let (mut u, mut d) = (0.0f64, 0.0f64);
    let k = 1.0 / n as f64;
    (0..c.len()).map(|i| {
        if i == 0 { return f64::NAN }
        let x = c[i] - c[i - 1];
        u += k * (x.max(0.0) - u);
        d += k * ((-x).max(0.0) - d);
        if i < n || u + d == 0.0 { f64::NAN } else { 100.0 * u / (u + d) }
    }).collect()
}
/// Exponentially weighted volatility per bar.
pub fn ewvol(r: &[f64], n: usize) -> Vec<f64> {
    let k = 2.0 / (n as f64 + 1.0);
    let mut v = 0.0f64;
    (0..r.len()).map(|i| {
        v = if i < 2 { v.max(r[i] * r[i]) } else { v + k * (r[i] * r[i] - v) };
        if i + 1 < n { f64::NAN } else { v.sqrt() }
    }).collect()
}

/// Target exposure 0..1 at each close.
pub fn positions(rule: Rule, b: &[Bar], r: &[f64]) -> Vec<f32> {
    let c: Vec<f64> = b.iter().map(|x| x.c).collect();
    let n = c.len();
    let on = |x: bool| if x { 1.0f32 } else { 0.0 };
    match rule {
        Rule::Hold => vec![1.0; n],
        Rule::Momentum(k) => (0..n).map(|i| on(i >= k && c[i] > c[i - k])).collect(),
        Rule::Cross(f, s) => {
            let (f, s) = (sma(&c, f), sma(&c, s));
            (0..n).map(|i| on(f[i] > s[i])).collect()
        }
        Rule::Donchian(k) => {
            let mut p = 0.0;
            (0..n).map(|i| {
                if i >= k {
                    if c[i] >= b[i - k..i].iter().map(|x| x.h).fold(f64::MIN, f64::max) { p = 1.0 }
                    if c[i] <= b[i - k / 2..i].iter().map(|x| x.l).fold(f64::MAX, f64::min) { p = 0.0 }
                }
                p
            }).collect()
        }
        Rule::Rsi(k, lo, filt) => {
            let (x, m) = (rsi(&c, k), if filt > 0 { sma(&c, filt) } else { vec![0.0; n] });
            let mut p = 0.0;
            (0..n).map(|i| {
                if x[i] < lo && c[i] > m[i] { p = 1.0 }
                if x[i] > 60.0 { p = 0.0 }
                p
            }).collect()
        }
        Rule::Bands(k, z) => {
            let m = sma(&c, k);
            let mut p = 0.0;
            (0..n).map(|i| {
                if i + 1 >= k {
                    let sd = (c[i + 1 - k..=i].iter().map(|x| (x - m[i]).powi(2)).sum::<f64>() / k as f64).sqrt();
                    if c[i] < m[i] - z * sd { p = 1.0 }
                    if c[i] >= m[i] { p = 0.0 }
                }
                p
            }).collect()
        }
        Rule::VolManaged(k) => vol_managed(r, k),
        Rule::MomVol(k) => vol_managed(r, 20).into_iter().enumerate().map(|(i, v)| if i >= k && c[i] > c[i - k] { v } else { 0.0 }).collect(),
    }
}
/// Exposure falls when current volatility is above its own running average (Moreira & Muir 2017).
fn vol_managed(r: &[f64], k: usize) -> Vec<f32> {
    let v = ewvol(r, k);
    let (mut s, mut n) = (0.0, 0.0);
    v.iter().map(|x| {
        if !x.is_finite() || *x == 0.0 { return 0.0 }
        s += x;
        n += 1.0;
        ((s / n) / x).min(1.0) as f32
    }).collect()
}

pub fn returns(b: &[Bar]) -> Vec<f64> {
    (0..b.len()).map(|i| if i == 0 || b[i - 1].c <= 0.0 { 0.0 } else { b[i].c / b[i - 1].c - 1.0 }).collect()
}

// ---- learner

/// Settings the evolution loop may change.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Genome {
    /// Learning rate of the multiplicative weight update.
    pub eta: f64,
    /// Share of weight redistributed each bar, so a strategy can come back.
    pub share: f64,
    /// Only trade when the target moves by more than this.
    pub band: f64,
    /// Exposure below this counts as flat.
    pub floor: f64,
    /// Prior weight per family.
    pub prior: [f64; 6],
}
impl Default for Genome {
    fn default() -> Self {
        Genome { eta: 0.05, share: 0.002, band: 0.10, floor: 0.15, prior: [1.0; 6] }
    }
}

pub struct Cache {
    pub t: Vec<i64>,
    pub r: Vec<f64>,
    pub vol: Vec<f64>,
    pub pos: Vec<Vec<f32>>,
    pub cost: f64,
}
pub fn cost_of(class: &str) -> f64 {
    match class { "crypto" => 0.0015, "equity" | "etf" => 0.0010, _ => 0.0008 }
}
pub fn cache(class: &str, b: &[Bar]) -> Cache {
    let r = returns(b);
    Cache { t: b.iter().map(|x| x.t).collect(), vol: ewvol(&r, 40), pos: bank().iter().map(|x| positions(x.2, b, &r)).collect(), r, cost: cost_of(class) }
}

pub struct Run {
    pub net: Vec<f64>,
    pub pos: Vec<f64>,
    pub w: Vec<f64>,
}

/// Runs the learner over a whole history. `net[i]` is earned by the position held into bar i.
pub fn run(c: &Cache, g: &Genome) -> Run {
    let bank_f: Vec<usize> = bank().iter().map(|x| x.1).collect();
    let m = bank_f.len();
    let mut prior: Vec<f64> = bank_f.iter().map(|&f| g.prior[f] / bank_f.iter().filter(|&&x| x == f).count() as f64).collect();
    let s: f64 = prior.iter().sum::<f64>().max(1e-9);
    prior.iter_mut().for_each(|x| *x /= s);
    let mut w = prior.clone();
    let (n, mut held) = (c.r.len(), 0.0);
    let (mut net, mut pos) = (vec![0.0; n], vec![0.0; n]);
    for i in 0..n {
        if i > 0 {
            net[i] += held * c.r[i];
            // Learn from bar i: reward each strategy for what its previous position earned after costs, in units of risk.
            let v = c.vol[i - 1];
            if v.is_finite() && v > 0.0 {
                let mut sum = 0.0;
                for k in 0..m {
                    let p1 = c.pos[k][i - 1] as f64;
                    let p0 = if i > 1 { c.pos[k][i - 2] as f64 } else { 0.0 };
                    let e = ((p1 * c.r[i] - c.cost * (p1 - p0).abs()) / v).clamp(-4.0, 4.0);
                    w[k] *= (g.eta * e).exp();
                    sum += w[k];
                }
                for k in 0..m {
                    w[k] = (1.0 - g.share) * w[k] / sum + g.share * prior[k];
                }
            }
        }
        let mut want: f64 = if c.vol[i].is_finite() { (0..m).map(|k| w[k] * c.pos[k][i] as f64).sum() } else { 0.0 };
        if want < g.floor { want = 0.0 }
        if (want - held).abs() > g.band || (want == 0.0 && held > 0.0) {
            // Paid at the close of bar i, booked against the next bar.
            if i + 1 < n { net[i + 1] -= c.cost * (want - held).abs() }
            held = want;
        }
        pos[i] = held;
    }
    Run { net, pos, w }
}

// ---- statistics

pub fn mean_sd(x: &[f64]) -> (f64, f64) {
    let n = x.len().max(1) as f64;
    let m = x.iter().sum::<f64>() / n;
    (m, (x.iter().map(|v| (v - m).powi(2)).sum::<f64>() / (n - 1.0).max(1.0)).sqrt())
}
pub fn sharpe(x: &[f64], per_year: f64) -> f64 {
    let (m, s) = mean_sd(x);
    if s > 0.0 { m / s * per_year.sqrt() } else { 0.0 }
}
pub fn stats(x: &[f64], per_year: f64) -> Value {
    let (mut e, mut top, mut dd) = (1.0f64, 1.0f64, 0.0f64);
    for r in x {
        e *= 1.0 + r;
        top = top.max(e);
        dd = dd.min(e / top - 1.0);
    }
    let years = x.len() as f64 / per_year;
    json!({"total": e - 1.0, "cagr": if years > 0.0 && e > 0.0 { e.powf(1.0 / years) - 1.0 } else { 0.0 }, "sharpe": sharpe(x, per_year), "maxdd": dd, "vol": mean_sd(x).1 * per_year.sqrt(), "years": years})
}
pub struct Rng(pub u64);
impl Rng {
    pub fn new() -> Rng { Rng(u64::from_le_bytes(crate::secure::random::<8>()) | 1) }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn f(&mut self) -> f64 { (self.next() >> 11) as f64 / (1u64 << 53) as f64 }
    pub fn below(&mut self, n: usize) -> usize { (self.next() % n.max(1) as u64) as usize }
}
fn norm_cdf(x: f64) -> f64 {
    let t = 1.0 / (1.0 + 0.2316419 * x.abs());
    let d = 0.3989423 * (-x * x / 2.0).exp();
    let p = d * t * (0.3193815 + t * (-0.3565638 + t * (1.781478 + t * (-1.821256 + t * 1.330274))));
    if x > 0.0 { 1.0 - p } else { p }
}
/// Probability that a Sharpe ratio is real after `trials` attempts (Bailey & López de Prado 2014), normal-return form.
pub fn deflated_sharpe(x: &[f64], trials: f64, sd_trials: f64) -> f64 {
    let (m, s) = mean_sd(x);
    if s == 0.0 || x.len() < 30 { return 0.0 }
    let sr = m / s;
    let n = trials.max(2.0);
    // Expected maximum of n standard normals.
    let a = (2.0 * n.ln()).sqrt();
    let emax = a - (n.ln().ln() + (4.0 * std::f64::consts::PI).ln()) / (2.0 * a);
    norm_cdf((sr - sd_trials * emax.max(0.0)) * ((x.len() as f64 - 1.0) / (1.0 + sr * sr / 2.0)).sqrt())
}
/// Share of paired block-bootstrap resamples in which `a` does not beat `b` on Sharpe ratio.
pub fn p_not_better(a: &[f64], b: &[f64], block: usize, n: usize, rng: &mut Rng) -> f64 {
    let len = a.len();
    if len < block * 4 { return 1.0 }
    let mut lose = 0;
    for _ in 0..n {
        let (mut sa, mut sa2, mut sb, mut sb2, mut k) = (0.0, 0.0, 0.0, 0.0, 0);
        while k < len {
            let s = rng.below(len);
            for j in 0..block.min(len - k) {
                let i = (s + j) % len;
                sa += a[i]; sa2 += a[i] * a[i]; sb += b[i]; sb2 += b[i] * b[i];
            }
            k += block;
        }
        let l = len as f64;
        let sh = |s: f64, s2: f64| { let m = s / l; let v = s2 / l - m * m; if v > 0.0 { m / v.sqrt() } else { 0.0 } };
        if sh(sa, sa2) <= sh(sb, sb2) { lose += 1 }
    }
    lose as f64 / n as f64
}

// ---- portfolio-level evaluation

pub struct Panel {
    pub caches: Vec<Cache>,
    pub idx: Vec<Vec<usize>>,
    pub dates: Vec<i64>,
    pub per_year: f64,
    pub split: usize,
}
pub fn tradeable(s: &Symbol, tf: &str) -> bool {
    if tf == "1h" { s.class == "crypto" } else { matches!(s.class.as_str(), "crypto" | "equity" | "etf") }
}
pub fn panel(app: &App, tf: &str) -> Option<Panel> {
    let limit = if tf == "1h" { 17_520 } else { 2600 };
    let caches: Vec<Cache> = symbols(app).iter().filter(|s| tradeable(s, tf)).map(|s| cache(&s.class, &app.db.bars(&s.sym, tf, limit))).filter(|c| c.t.len() > 400).collect();
    if caches.is_empty() { return None }
    Some(make_panel(caches))
}
pub fn make_panel(caches: Vec<Cache>) -> Panel {
    let mut m = BTreeMap::new();
    caches.iter().flat_map(|c| &c.t).for_each(|t| { m.insert(*t, 0usize); });
    m.iter_mut().enumerate().for_each(|(i, x)| *x.1 = i);
    let dates: Vec<i64> = m.keys().copied().collect();
    let years = (dates[dates.len() - 1] - dates[0]) as f64 / (365.25 * DAY as f64);
    Panel { idx: caches.iter().map(|c| c.t.iter().map(|t| m[t]).collect()).collect(), per_year: dates.len() as f64 / years.max(0.01), split: dates.len() * 7 / 10, caches, dates }
}
/// Equal-weight daily average over the symbols that traded that day.
pub fn average(p: &Panel, series: impl Fn(usize) -> Vec<f64>) -> Vec<f64> {
    let (mut s, mut n) = (vec![0.0; p.dates.len()], vec![0.0f64; p.dates.len()]);
    for k in 0..p.caches.len() {
        for (x, &i) in series(k).iter().zip(&p.idx[k]) {
            s[i] += x;
            n[i] += 1.0;
        }
    }
    s.iter().zip(&n).map(|(a, b)| a / b.max(1.0)).collect()
}
pub fn portfolio(p: &Panel, g: &Genome) -> Vec<f64> {
    average(p, |k| run(&p.caches[k], g).net)
}

fn mutate(g: &Genome, r: &mut Rng) -> Genome {
    let mut n = g.clone();
    let j = |x: f64, lo: f64, hi: f64, r: &mut Rng| (x * ((r.f() - 0.5) * 1.4).exp()).clamp(lo, hi);
    if r.f() < 0.5 { n.eta = j(n.eta, 0.002, 0.6, r) }
    if r.f() < 0.4 { n.share = j(n.share, 1e-5, 0.05, r) }
    if r.f() < 0.4 { n.band = j(n.band, 0.02, 0.5, r) }
    if r.f() < 0.4 { n.floor = j(n.floor, 0.02, 0.6, r) }
    for k in 0..6 {
        if r.f() < 0.35 { n.prior[k] = j(n.prior[k], 0.02, 20.0, r) }
    }
    n
}

pub fn champion(app: &App, tf: &str) -> (Genome, Value) {
    let v = app.db.get("genome", tf).unwrap_or(Value::Null);
    (serde_json::from_value(v["genome"].clone()).unwrap_or_default(), v)
}

/// At most this many looks at the held-out data in any 90 days; each must clear 10 % / 30 to keep the family-wise
/// false-promotion rate at or below 10 %.
const TESTS_90D: usize = 30;
pub const PROMOTE_P: f64 = 0.10 / TESTS_90D as f64;

/// Lets the web server, ingest and FLASH go first. On Linux this applies to the calling thread only.
fn background_thread() {
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 15) };
}

/// Both nodes search. Each publishes its best find ("elite"); the node in charge also starts from the other's elite,
/// and it alone looks at the held-out data and promotes.
///
/// A batch runs for a set time, so a fast processor tries more variants instead of waiting. With `far` the threads start
/// from distant random settings, which is how a settled search gets out of a local best. Returns whether the best find
/// improved and how many variants were tried; zero means the chip was too hot.
fn evolve_tf(app: &S, tf: &str, best: &mut Option<(Genome, f64)>, far: bool, secs: u64) -> anyhow::Result<(bool, usize)> {
    let Some(p) = panel(app, tf) else { anyhow::bail!("waiting for price history") };
    let p = Arc::new(p);
    let (champ, meta) = champion(app, tf);
    let score = |g: &Genome, p: &Panel| sharpe(&portfolio(p, g)[..p.split], p.per_year);
    let (role, other) = if app.cfg.role == "alpha" { ("alpha", "beta") } else { ("beta", "alpha") };
    let guest = app.db.get("elite", &format!("{tf}:{other}"));
    let mut starts = vec![champ.clone()];
    starts.extend(best.take().map(|x| x.0));
    starts.extend(guest.as_ref().and_then(|v| serde_json::from_value(v["genome"].clone()).ok()));
    // Scores are recomputed here: the other node's number may come from slightly different bars.
    let (start, s0) = starts.into_iter().map(|g| { let s = score(&g, &p); (g, s) }).max_by(|a, b| a.1.total_cmp(&b.1)).context("no start")?;
    let threads = app.cfg.threads.max(1);
    let end = std::time::Instant::now() + Duration::from_secs(secs);
    let count = std::sync::atomic::AtomicUsize::new(0);
    let count = &count;
    let (temp_pause, base) = (app.cfg.temp_pause, start.clone());
    let mut found: Vec<(Genome, f64)> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..threads).map(|_| {
            let (p, base) = (p.clone(), base.clone());
            sc.spawn(move || {
                background_thread();
                let mut r = Rng::new();
                let mut b = (base.clone(), s0);
                if far {
                    for _ in 0..25 { b.0 = mutate(&b.0, &mut r) }
                    b.1 = sharpe(&portfolio(&p, &b.0)[..p.split], p.per_year);
                }
                while std::time::Instant::now() < end {
                    if temp_c() >= temp_pause { std::thread::sleep(Duration::from_secs(4)); continue }
                    let g = mutate(if far || r.f() < 0.7 { &b.0 } else { &base }, &mut r);
                    count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let s = sharpe(&portfolio(&p, &g)[..p.split], p.per_year);
                    if s > b.1 { b = (g, s) }
                }
                b
            })
        }).collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    found.push((start, s0));
    let ran = count.load(std::sync::atomic::Ordering::Relaxed);
    found.sort_by(|a, b| b.1.total_cmp(&a.1));
    let improved = found[0].1 > s0 + 1e-3;
    *best = Some(found[0].clone());
    let tried = app.db.local(&format!("trials:{tf}")).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0) + ran as f64;
    app.db.set_local(&format!("trials:{tf}"), &tried.to_string())?;

    if improved || app.db.get("elite", &format!("{tf}:{role}")).is_none_or(|v| tried - v["trials"].as_f64().unwrap_or(0.0) > 50_000.0) {
        app.db.put("elite", &format!("{tf}:{role}"), now_ms(), json!({"genome": found[0].0, "train_sharpe": found[0].1, "trials": tried}))?;
    }
    if !app.active() {
        return Ok((improved, ran));
    }
    let tried = tried + guest.map(|v| v["trials"].as_f64().unwrap_or(0.0)).unwrap_or(0.0);

    // A look at the held-out part: at most one a day, only when the search has settled.
    let kind = format!("trial-{tf}");
    let looks = app.db.list(&kind, now_ms() - 90 * DAY, 100);
    let due = looks.first().is_none_or(|x| now_ms() - x.1 > DAY) && looks.len() < TESTS_90D;
    if !improved && due && found[0].0 != champ && found[0].1 > score(&champ, &p) + 0.02 {
        let (a, b) = (portfolio(&p, &found[0].0), portfolio(&p, &champ));
        let pv = p_not_better(&a[p.split..], &b[p.split..], 20, 6000, &mut Rng::new());
        let ok = pv <= PROMOTE_P;
        let generation = meta["generation"].as_i64().unwrap_or(0) + ok as i64;
        let rec = json!({"p": pv, "need": PROMOTE_P, "promoted": ok, "generation": generation, "genome": found[0].0, "trials": tried,
            "train_sharpe": found[0].1, "held_out_sharpe": sharpe(&a[p.split..], p.per_year), "champion_held_out_sharpe": sharpe(&b[p.split..], p.per_year)});
        app.db.put(&kind, &now_ms().to_string(), now_ms(), rec)?;
        if ok {
            app.db.put("genome", tf, now_ms(), json!({"genome": found[0].0, "generation": generation, "since": now_ms(), "trials": tried}))?;
        }
    }
    // Every report is written to both cards, so not after each batch.
    if app.db.get_ts("backtest", tf).is_none_or(|t| now_ms() - t > 15 * 60_000) || champion(app, tf).0 != champ {
        report(app, tf, &p, tried)?;
    }
    Ok((improved, ran))
}

/// Portfolio backtest summary shown on the BRAIN screen, always next to buy-and-hold.
fn report(app: &App, tf: &str, p: &Panel, trials: f64) -> anyhow::Result<()> {
    let (g, meta) = champion(app, tf);
    let net = portfolio(p, &g);
    let hold = average(p, |k| p.caches[k].r.clone());
    let solo: Vec<Value> = bank().iter().enumerate().map(|(s, x)| {
        let v = average(p, |k| { let c = &p.caches[k]; (0..c.r.len()).map(|i| if i < 2 { 0.0 } else { let (a, b) = (c.pos[s][i - 1] as f64, c.pos[s][i - 2] as f64); a * c.r[i] - c.cost * (a - b).abs() }).collect() });
        json!({"name": x.0, "family": FAMILIES[x.1], "held_out": sharpe(&v[p.split..], p.per_year), "all": sharpe(&v, p.per_year)})
    }).collect();
    let curve = |x: &[f64]| { let mut e = 1.0; let step = (x.len() / 400).max(1); x.iter().enumerate().filter_map(|(i, r)| { e *= 1.0 + r; (i % step == 0 || i + 1 == x.len()).then_some((e * 1e4f64).round() / 1e4) }).collect::<Vec<_>>() };
    let step = (net.len() / 400).max(1);
    let t: Vec<i64> = p.dates.iter().enumerate().filter(|(i, _)| i % step == 0 || i + 1 == net.len()).map(|x| *x.1).collect();
    let spread = 0.5 / p.per_year.sqrt();
    app.db.put("backtest", tf, now_ms(), json!({
        "generation": meta["generation"].as_i64().unwrap_or(0), "since": meta["since"], "genome": g, "symbols": p.caches.len(), "trials": trials,
        "split_at": p.dates[p.split], "strategy": stats(&net, p.per_year), "hold": stats(&hold, p.per_year),
        "strategy_held_out": stats(&net[p.split..], p.per_year), "hold_held_out": stats(&hold[p.split..], p.per_year),
        "deflated": deflated_sharpe(&net[p.split..], (bank().len() + app.db.list(&format!("trial-{tf}"), 0, 1000).len()) as f64, spread), "t": t, "curve": curve(&net), "hold_curve": curve(&hold), "bank": solo,
        "families": FAMILIES,
    }))
}

pub async fn evolve_loop(app: S) {
    let mut best: [Option<(Genome, f64)>; 2] = [None, None];
    let mut quiet = [0u32; 2];
    let mut day = 0;
    tokio::time::sleep(Duration::from_secs(20)).await;
    loop {
        // New data every day: start searching again.
        if now_ms() / DAY != day {
            day = now_ms() / DAY;
            quiet = [0; 2];
        }
        let mut wait = 60;
        for (i, tf) in ["1d", "1h"].into_iter().enumerate() {
            let far = quiet[i] >= 6;
            let (a, mut b) = (app.clone(), best[i].take());
            let r = tokio::task::spawn_blocking(move || { let r = evolve_tf(&a, tf, &mut b, far, 45); (r, b) }).await;
            let Ok((r, b)) = r else { continue };
            best[i] = b;
            match r {
                Ok((_, 0)) => { wait = 1; app.health(&format!("evolution {tf}"), Ok("paused, chip too hot".into())) }
                Ok((better, n)) => {
                    wait = 1;
                    quiet[i] = if better { 0 } else { quiet[i] + 1 };
                    app.health(&format!("evolution {tf}"), Ok(format!("{}, {n} variants in 45 s", if better { "improving" } else if far { "trying distant settings" } else { "searching" })));
                }
                Err(e) => { app.health(&format!("evolution {tf}"), Err(e)) }
            }
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

// ---- current signals and historical analogs

pub fn regime(c: &Cache) -> &'static str {
    let i = c.r.len() - 1;
    let v: Vec<f64> = c.vol[i.saturating_sub(500)..=i].iter().copied().filter(|x| x.is_finite()).collect();
    let hot = v.iter().filter(|x| **x < c.vol[i]).count() as f64 / v.len().max(1) as f64 > 0.7;
    let up = c.r[i.saturating_sub(60)..=i].iter().map(|r| (1.0 + r).ln()).sum::<f64>() > 0.0;
    match (up, hot) { (true, false) => "calm uptrend", (true, true) => "volatile uptrend", (false, false) => "calm downtrend", (false, true) => "volatile downtrend" }
}

pub fn signals(app: &App, tf: &str) -> anyhow::Result<usize> {
    let (g, _) = champion(app, tf);
    let names = bank();
    let mut n = 0;
    for s in symbols(app).into_iter().filter(|s| tradeable(s, tf)) {
        let b = app.db.bars(&s.sym, tf, if tf == "1h" { 4000 } else { 2600 });
        if b.len() < 300 { continue }
        let c = cache(&s.class, &b);
        let r = run(&c, &g);
        let i = c.r.len() - 1;
        let py = if tf == "1h" { 8766.0f64 } else if s.class == "crypto" { 365.25 } else { 252.0 };
        let mut contrib: Vec<(usize, f64)> = (0..names.len()).map(|k| (k, r.w[k] * c.pos[k][i] as f64)).collect();
        contrib.sort_by(|a, b| b.1.total_cmp(&a.1));
        // Name the rule behind the timing decision. "Hold" is always on, so it only leads when nothing else is.
        let lead = contrib.iter().find(|x| x.1 > 0.0 && names[x.0].1 != 0).or(contrib.first()).map(|x| x.0).unwrap_or(0);
        let mut w: Vec<(usize, f64)> = r.w.iter().copied().enumerate().collect();
        w.sort_by(|a, b| b.1.total_cmp(&a.1));
        let tail = c.r.len().min(py as usize * 2);
        let body = json!({
            "sym": s.sym, "tf": tf, "pos": r.pos[i], "prev": r.pos[i - 1], "vol": c.vol[i] * py.sqrt(), "regime": regime(&c), "bar": c.t[i],
            "lead": names[lead].0, "family": FAMILIES[names[lead].1],
            "weights": w.iter().take(6).map(|(k, x)| json!([names[*k].0, x, c.pos[*k][i]])).collect::<Vec<_>>(),
            "sharpe2y": sharpe(&r.net[c.r.len() - tail..], py), "hold2y": sharpe(&c.r[c.r.len() - tail..], py),
        });
        app.db.put("signal", &format!("{}@{tf}", s.sym), c.t[i], body)?;
        n += 1;
    }
    Ok(n)
}

/// Finds past days that looked like today and shows what followed, next to the unconditional distribution.
pub fn analogs(b: &[Bar], horizon: usize, k: usize) -> Option<Value> {
    let n = b.len();
    if n < 400 { return None }
    let c: Vec<f64> = b.iter().map(|x| x.c).collect();
    let r = returns(b);
    let (v20, v250, rs) = (ewvol(&r, 20), ewvol(&r, 250), rsi(&c, 14));
    let feat = |i: usize| -> [f64; 7] {
        let ret = |k: usize| (c[i] / c[i - k]).ln() / (v250[i] * (k as f64).sqrt()).max(1e-9);
        let hi = c[i - 250..=i].iter().copied().fold(f64::MIN, f64::max);
        [ret(5), ret(20), ret(60), ret(250), (v20[i] / v250[i]).ln() * 2.0, (c[i] / hi).ln() / (v250[i] * 10.0).max(1e-9), (rs[i] - 50.0) / 12.0]
    };
    let now = feat(n - 1);
    let mut d: Vec<(f64, usize)> = (260..n - horizon).map(|i| (feat(i).iter().zip(&now).map(|(a, b)| (a - b).powi(2)).sum::<f64>().sqrt(), i)).filter(|x| x.0.is_finite()).collect();
    d.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut pick: Vec<(f64, usize)> = vec![];
    for x in d {
        // Neighbouring days are nearly the same event.
        if pick.iter().all(|p| p.1.abs_diff(x.1) >= horizon) { pick.push(x) }
        if pick.len() >= k { break }
    }
    if pick.len() < 8 { return None }
    let q = |mut v: Vec<f64>| { v.sort_by(f64::total_cmp); let g = |p: f64| v[((v.len() - 1) as f64 * p) as usize]; json!({"n": v.len(), "p10": g(0.1), "p25": g(0.25), "median": g(0.5), "p75": g(0.75), "p90": g(0.9), "up": v.iter().filter(|x| **x > 0.0).count() as f64 / v.len() as f64}) };
    let fwd = |i: usize| c[i + horizon] / c[i] - 1.0;
    Some(json!({"horizon": horizon, "after_similar": q(pick.iter().map(|x| fwd(x.1)).collect()), "any_day": q((260..n - horizon).map(fwd).collect()),
        "nearest": pick.iter().take(6).map(|x| json!({"t": b[x.1].t, "dist": x.0, "fwd": fwd(x.1)})).collect::<Vec<_>>()}))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    pub fn series(n: usize, drift: f64, seed: u64) -> Vec<Bar> {
        let mut r = Rng(seed);
        let mut p = 100.0;
        (0..n).map(|i| {
            p *= 1.0 + drift + (r.f() - 0.5) * 0.04;
            Bar { t: i as i64 * DAY, o: p, h: p * 1.01, l: p * 0.99, c: p, v: 1.0 }
        }).collect()
    }

    /// Changing the future must not change any past decision.
    #[test]
    fn no_lookahead() {
        let a = series(900, 0.0003, 7);
        let mut b = a.clone();
        for x in &mut b[600..] {
            x.c *= 3.0; x.h *= 3.5; x.l *= 0.2; x.o *= 2.0;
        }
        let (ca, cb) = (cache("crypto", &a), cache("crypto", &b));
        for (k, (x, y)) in ca.pos.iter().zip(&cb.pos).enumerate() {
            assert_eq!(x[..600], y[..600], "strategy {k} looks ahead");
        }
        let (ra, rb) = (run(&ca, &Genome::default()), run(&cb, &Genome::default()));
        assert_eq!(ra.pos[..600], rb.pos[..600]);
        assert_eq!(ra.net[..600], rb.net[..600]);
    }

    #[test]
    fn learner_moves_weight_to_what_works() {
        // Strong steady uptrend: holding-type rules must end up with more weight than dip buying.
        let c = cache("etf", &series(1500, 0.004, 3));
        let r = run(&c, &Genome { eta: 0.1, ..Default::default() });
        let fam = |f: usize| bank().iter().zip(&r.w).filter(|x| x.0.1 == f).map(|x| x.1).sum::<f64>();
        assert!(fam(0) + fam(1) > 3.0 * fam(4), "{:?}", r.w);
        assert!((r.w.iter().sum::<f64>() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn costs_are_charged() {
        let mut c = cache("crypto", &series(900, 0.0, 11));
        let a: f64 = run(&c, &Genome::default()).net.iter().sum();
        c.cost = 0.02;
        assert!(run(&c, &Genome::default()).net.iter().sum::<f64>() < a);
    }

    /// Two random strategies must almost never pass the promotion gate; a clearly better one must.
    #[test]
    fn promotion_gate() {
        let mut r = Rng(99);
        let mut wrong = 0;
        for _ in 0..60 {
            let a: Vec<f64> = (0..700).map(|_| (r.f() - 0.5) * 0.02).collect();
            let b: Vec<f64> = (0..700).map(|_| (r.f() - 0.5) * 0.02).collect();
            wrong += (p_not_better(&a, &b, 20, 600, &mut r) <= PROMOTE_P) as i32;
        }
        assert!(wrong <= 2, "{wrong} of 60 false promotions");
        let b: Vec<f64> = (0..700).map(|_| (r.f() - 0.5) * 0.02).collect();
        let a: Vec<f64> = b.iter().map(|x| x + 0.002).collect();
        assert!(p_not_better(&a, &b, 20, 600, &mut r) <= PROMOTE_P);
    }

    #[test]
    fn analogs_shape() {
        let v = analogs(&series(1500, 0.0003, 5), 20, 40).unwrap();
        assert!(v["after_similar"]["n"].as_u64().unwrap() >= 8);
    }

    /// Near and distant search both do real work, never return something worse than the current settings, and leave the
    /// settings in use alone on a standby node.
    #[test]
    fn search_works_and_a_standby_node_never_promotes() {
        let app = crate::app::test_app("search");
        for (i, sym) in ["AAAUSDT", "BBBUSDT"].iter().enumerate() {
            app.db.put("symbol", sym, 0, json!({"sym": sym, "name": sym, "class": "crypto", "src": "binance", "ccy": "USDT"})).unwrap();
            app.db.put_bars(sym, "1d", series(900, 0.001, 7 + i as u64)).unwrap();
        }
        app.synced.store(false, std::sync::atomic::Ordering::Relaxed); // a node that has not taken charge
        assert!(!app.active());
        let mut best = None;
        // Each round is one second long, which can pass without a finished variant on a busy machine.
        let tried = |best: &mut _, far| (0..15).map(|_| evolve_tf(&app, "1d", best, far, 1).unwrap().1).find(|n| *n > 0).unwrap_or(0);
        let near = tried(&mut best, false);
        let s1 = best.as_ref().unwrap().1;
        let far = tried(&mut best, true);
        assert!(near > 0 && far > 0);
        assert!(best.as_ref().unwrap().1 >= s1);
        assert!(app.db.get("elite", "1d:alpha").is_some());
        assert!(app.db.get("genome", "1d").is_none() && app.db.list("trial-1d", 0, 10).is_empty());
    }
}
