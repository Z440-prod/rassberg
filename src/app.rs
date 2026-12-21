//! Shared state, configuration, node health and the link to the other node.
use crate::db::{now_ms, Bar, Changes, Db};
use crate::market::Quote;
use crate::secure::Cluster;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::*};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{broadcast, Notify};

fn d_bind() -> String { "0.0.0.0:9443".into() }
fn d_cap() -> f64 { 50.0 }
fn d_temp() -> f64 { 78.0 }
fn d_threads() -> usize { 2 }

#[derive(Clone, Deserialize, Serialize)]
pub struct Cfg {
    /// "alpha" ingests and serves; "beta" replicates, evolves strategies and stands by.
    pub role: String,
    #[serde(default = "d_bind")]
    pub bind: String,
    /// The other node, e.g. "https://192.168.1.237:9443". Empty for a single-node setup.
    #[serde(default)]
    pub peer: String,
    /// DNS names and addresses that go into this node's certificate.
    #[serde(default)]
    pub names: Vec<String>,
    /// Real Binance orders are impossible unless this is true on the node itself.
    #[serde(default)]
    pub live_trading: bool,
    #[serde(default = "d_cap")]
    pub live_max_order: f64,
    /// Strategy evolution pauses at this SoC temperature (°C).
    #[serde(default = "d_temp")]
    pub temp_pause: f64,
    #[serde(default = "d_threads")]
    pub threads: usize,
    #[serde(skip)]
    pub dir: PathBuf,
}

#[derive(Clone, Serialize)]
pub struct Health {
    pub ok: bool,
    pub msg: String,
    pub at: i64,
    pub ok_at: i64,
}

pub struct App {
    pub cfg: Cfg,
    pub db: Db,
    pub cluster: Cluster,
    pub http: reqwest::Client,
    pub peer_http: reqwest::Client,
    pub quotes: RwLock<HashMap<String, Quote>>,
    pub fx: RwLock<HashMap<String, f64>>,
    pub tx: broadcast::Sender<String>,
    pub feeds: Mutex<BTreeMap<String, Health>>,
    /// Symbol list changed.
    pub resub: Notify,
    /// Settings changed.
    pub reload: Notify,
    pub fresh_bars: Notify,
    pub peer_ok: AtomicI64,
    pub peer_status: Mutex<Value>,
    pub synced: AtomicBool,
    pub started: i64,
    pub logins: Mutex<HashMap<std::net::IpAddr, (u32, i64)>>,
}
pub type S = Arc<App>;

const TAKEOVER_MS: i64 = 90_000;

impl App {
    /// Exactly one node ingests: alpha always, beta only while alpha has been unreachable for 90 s.
    pub fn active(&self) -> bool {
        if self.cfg.role == "alpha" {
            return self.synced.load(Relaxed) || now_ms() - self.started > 60_000;
        }
        let since = self.peer_ok.load(Relaxed).max(self.started);
        now_ms() - since > TAKEOVER_MS
    }
    pub async fn wait_active(&self) {
        while !self.active() {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    pub fn health(&self, k: &str, r: Result<String>) {
        let mut g = self.feeds.lock().unwrap();
        let now = now_ms();
        let was = g.get(k).map(|h| (h.ok, h.ok_at)).unwrap_or((true, 0));
        let h = match r {
            Ok(m) => Health { ok: true, msg: m, at: now, ok_at: now },
            Err(e) => {
                // Query strings can carry signed parameters; never keep them.
                let m = format!("{e:#}");
                let m = m.split('?').next().unwrap_or("").chars().take(200).collect();
                if was.0 {
                    eprintln!("{k}: {m}");
                }
                Health { ok: false, msg: m, at: now, ok_at: was.1 }
            }
        };
        g.insert(k.into(), h);
    }
    pub fn load_fx(&self) {
        if let Some(Value::Object(m)) = self.db.get("fx", "latest").map(|v| v["rates"].clone()) {
            *self.fx.write().unwrap() = m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_f64()?))).collect();
        }
    }
    pub fn quote(&self, s: &str) -> Option<Quote> {
        self.quotes.read().unwrap().get(s).cloned()
    }
}

// ---- hardware telemetry

fn rd(p: &str) -> Option<String> {
    std::fs::read_to_string(p).ok()
}
pub fn temp_c() -> f64 {
    rd("/sys/class/thermal/thermal_zone0/temp").and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0) / 1000.0
}
/// Fan speed in rpm, where the kernel drives one.
fn fan_rpm() -> Option<f64> {
    std::fs::read_dir("/sys/class/hwmon").ok()?.flatten().find_map(|e| rd(&format!("{}/fan1_input", e.path().display()))?.trim().parse().ok())
}
pub fn node_stats(app: &App) -> Value {
    let mem = rd("/proc/meminfo").unwrap_or_default();
    let m = |k: &str| mem.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0) / 1048576.0;
    let rss = rd("/proc/self/status").and_then(|s| s.lines().find(|l| l.starts_with("VmRSS")).and_then(|l| l.split_whitespace().nth(1)?.parse::<f64>().ok())).unwrap_or(0.0) / 1024.0;
    let load = rd("/proc/loadavg").unwrap_or_default();
    let up = rd("/proc/uptime").and_then(|s| s.split(' ').next()?.parse::<f64>().ok()).unwrap_or(0.0);
    let hz = rd("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq").and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0) / 1000.0;
    let size = |n: &str| std::fs::metadata(app.cfg.dir.join(n)).map(|m| m.len()).unwrap_or(0) as f64 / 1e6;
    json!({
        "node": rd("/proc/sys/kernel/hostname").unwrap_or_default().trim(), "role": app.cfg.role, "active": app.active(),
        "temp": temp_c(), "fan": fan_rpm(), "load": load.split(' ').take(3).filter_map(|x| x.parse::<f64>().ok()).collect::<Vec<_>>(),
        "cores": std::thread::available_parallelism().map(|x| x.get()).unwrap_or(1),
        "mem_total": m("MemTotal"), "mem_avail": m("MemAvailable"), "rss_mb": rss, "mhz": hz, "uptime": up,
        "service_uptime": (now_ms() - app.started) / 1000, "db_mb": size("rassberg.db") + size("rassberg.db-wal"),
        "db": app.db.stats(), "feeds": *app.feeds.lock().unwrap(), "version": env!("CARGO_PKG_VERSION"), "at": now_ms(),
    })
}

pub async fn telemetry_loop(app: S) {
    loop {
        let t = now_ms() / 300_000 * 300_000;
        let s = node_stats(&app);
        let g = |v: f64| Bar { t, o: v, h: v, l: v, c: v, v: 0.0 };
        let r = &app.cfg.role;
        let _ = app.db.put_bars(&format!("SYS:{r}:temp"), "5m", vec![g(s["temp"].as_f64().unwrap_or(0.0))]);
        let _ = app.db.put_bars(&format!("SYS:{r}:load"), "5m", vec![g(s["load"][0].as_f64().unwrap_or(0.0))]);
        let _ = app.db.put_bars(&format!("SYS:{r}:mem"), "5m", vec![g(s["mem_total"].as_f64().unwrap_or(0.0) - s["mem_avail"].as_f64().unwrap_or(0.0))]);
        tokio::time::sleep(Duration::from_secs(300)).await;
    }
}

pub async fn maintenance_loop(app: S) {
    loop {
        tokio::time::sleep(Duration::from_secs(6 * 3600)).await;
        let a = app.clone();
        let r = tokio::task::spawn_blocking(move || -> Result<String> {
            let n = a.db.prune()?;
            let dir = a.cfg.dir.join("backups");
            std::fs::create_dir_all(&dir)?;
            // Two alternating daily files: one is always complete.
            let p = dir.join(format!("rassberg-{}.db", now_ms() / 86_400_000 % 2));
            let old = std::fs::metadata(&p).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_none_or(|e| e.as_secs() > 86_400);
            if old {
                a.db.backup(&p)?;
            }
            Ok(format!("{n} old rows pruned, backup {}", if old { "written" } else { "current" }))
        })
        .await;
        app.health("maintenance", r.unwrap_or_else(|e| Err(e.into())));
    }
}

// ---- replication

pub async fn peer_get(app: &App, path: &str) -> Result<Vec<u8>> {
    let ts = now_ms();
    let sig = app.cluster.sign(&format!("{ts}|{path}"));
    let r = app.peer_http.get(format!("{}{path}", app.cfg.peer)).header("x-rb-ts", ts.to_string()).header("x-rb-sig", sig).send().await?.error_for_status()?;
    Ok(r.bytes().await?.to_vec())
}

async fn pull(app: &S) -> Result<usize> {
    let key = "peer_rev";
    let mut cur: i64 = app.db.local(key).and_then(|x| x.parse().ok()).unwrap_or(0);
    let mut n = 0;
    loop {
        let raw = peer_get(app, &format!("/sync/changes?since={cur}")).await?;
        app.peer_ok.store(now_ms(), Relaxed);
        let c: Changes = serde_json::from_slice(&raw).context("sync payload")?;
        let (a, more) = (app.clone(), c.more);
        // A rebuilt peer starts counting again; begin from zero then.
        if c.next < cur {
            app.db.set_local(key, "0")?;
            return Ok(n);
        }
        let changed = c.next != cur;
        cur = c.next;
        let syms = c.objs.iter().any(|o| o.kind == "symbol");
        let fx = c.objs.iter().any(|o| o.kind == "fx");
        n += tokio::task::spawn_blocking(move || a.db.apply(c.objs, c.bars)).await??;
        if changed {
            app.db.set_local(key, &cur.to_string())?;
        }
        if syms { app.resub.notify_waiters() }
        if fx { app.load_fx() }
        if !more {
            return Ok(n);
        }
    }
}

pub async fn sync_loop(app: S) {
    if app.cfg.peer.is_empty() {
        app.synced.store(true, Relaxed);
        return;
    }
    let mut i = 0u32;
    loop {
        let r = pull(&app).await;
        if r.is_ok() {
            app.synced.store(true, Relaxed);
        }
        app.health("replication", r.map(|n| format!("in step, {n} rows this pass")));
        if let Ok(b) = peer_get(&app, "/sync/status").await {
            if let Ok(v) = serde_json::from_slice::<Value>(&b) {
                // The standby shows the active node's quotes.
                if !app.active() {
                    app.feeds.lock().unwrap().retain(|k, _| k == "replication" || k == "maintenance" || k.starts_with("evolution"));
                    if let Ok(q) = serde_json::from_value::<HashMap<String, Quote>>(v["quotes"].clone()) {
                        for (s, q) in q {
                            crate::market::set_quote(&app, &s, q);
                        }
                    }
                }
                *app.peer_status.lock().unwrap() = v["stats"].clone();
            }
        }
        i += 1;
        tokio::time::sleep(Duration::from_secs(if i < 3 { 2 } else { 10 })).await;
    }
}

#[cfg(test)]
pub fn test_app(name: &str) -> S {
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider().install_default().ok();
    let (tx, _) = broadcast::channel(16);
    Arc::new(App {
        cfg: toml::from_str("role = \"alpha\"").unwrap(),
        db: crate::db::tests::tmp(name),
        cluster: Cluster::create().unwrap(),
        http: reqwest::Client::new(),
        peer_http: reqwest::Client::new(),
        quotes: Default::default(), fx: Default::default(), tx, feeds: Default::default(), resub: Default::default(), reload: Default::default(), fresh_bars: Default::default(),
        peer_ok: AtomicI64::new(0), peer_status: Mutex::new(Value::Null), synced: AtomicBool::new(true), started: now_ms(), logins: Default::default(),
    })
}
