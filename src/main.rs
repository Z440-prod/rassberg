//! Rassberg: a private market, portfolio and life-data terminal for two Raspberry Pi 5.
mod accounts;
mod app;
mod brain;
mod db;
mod embed;
mod feeds;
mod market;
mod paper;
mod secure;
mod web;

use anyhow::{Context, Result};
use app::*;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{atomic::*, Arc, Mutex, RwLock};
use std::time::Duration;

const HELP: &str = "rassberg <command> [--dir DIR]
  run              start the node (reads DIR/rassberg.toml)
  init             create a new cluster identity in DIR
  export-cluster   print the cluster identity for the other node (secret)
  import-cluster   read a cluster identity from standard input
  set-password     read a new website password from standard input
  bench            measure this machine";

fn load_embedder(dir: &Path) -> Option<Arc<embed::Embedder>> {
    match embed::Embedder::load(&dir.join("model")) {
        Ok(e) => Some(Arc::new(e)),
        Err(e) => {
            eprintln!("semantic search is off, keyword search only: {e:#}");
            None
        }
    }
}

fn main() -> Result<()> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let dir = a.iter().position(|x| x == "--dir").and_then(|i| a.get(i + 1)).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    #[allow(deprecated)] // ring cross-compiles without cmake; both ends of the node link are ours
    rustls::crypto::ring::default_provider().install_default().ok();
    let stdin = || -> Result<String> {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        Ok(s.trim().to_string())
    };
    match a.first().map(String::as_str) {
        Some("run") => {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
            let r = rt.block_on(run(dir));
            // Lets a running database write finish, but does not wait for a search batch or a long simulation.
            rt.shutdown_timeout(Duration::from_secs(3));
            r
        }
        Some("init") => {
            anyhow::ensure!(!dir.join("cluster.json").exists(), "cluster.json already exists");
            secure::Cluster::create()?.save(&dir)
        }
        Some("export-cluster") => Ok(std::io::stdout().write_all(&serde_json::to_vec(&secure::Cluster::load(&dir)?)?)?),
        Some("import-cluster") => serde_json::from_str::<secure::Cluster>(&stdin()?)?.save(&dir),
        Some("set-password") => {
            let p = stdin()?;
            anyhow::ensure!(p.chars().count() >= 10, "use at least 10 characters");
            db::Db::open(&dir.join("rassberg.db"), None)?.put("setting", "password", db::now_ms(), serde_json::json!({"hash": secure::hash_password(&p)}))
        }
        Some("bench") => bench(&dir),
        _ => {
            println!("{HELP}");
            Ok(())
        }
    }
}

async fn run(dir: PathBuf) -> Result<()> {
    let mut cfg: Cfg = toml::from_str(&std::fs::read_to_string(dir.join("rassberg.toml")).context("rassberg.toml")?)?;
    anyhow::ensure!(cfg.role == "alpha" || cfg.role == "beta", "role must be alpha or beta");
    cfg.dir = dir.clone();
    let cluster = secure::Cluster::load(&dir)?;
    let db = db::Db::open(&dir.join("rassberg.db"), load_embedder(&dir))?;
    let agent = concat!("Mozilla/5.0 (compatible; rassberg/", env!("CARGO_PKG_VERSION"), "; personal terminal)");
    let base = || reqwest::Client::builder().user_agent(agent).connect_timeout(Duration::from_secs(10)).timeout(Duration::from_secs(30));
    let http = base().redirect(reqwest::redirect::Policy::limited(5)).build()?;
    // The other node must present a certificate from our own CA; public CAs do not count.
    let peer_http = base().timeout(Duration::from_secs(20)).tls_certs_only([reqwest::Certificate::from_pem(cluster.ca_cert.as_bytes())?]).build()?;
    let (tx, _) = tokio::sync::broadcast::channel(512);
    let app: S = Arc::new(App {
        cfg, db, cluster, http, peer_http, tx,
        quotes: RwLock::new(HashMap::new()), fx: RwLock::new(HashMap::new()), feeds: Mutex::new(Default::default()),
        resub: Default::default(), reload: Default::default(), fresh_bars: Default::default(),
        peer_ok: AtomicI64::new(0), peer_status: Mutex::new(serde_json::Value::Null), synced: AtomicBool::new(false),
        started: db::now_ms(), logins: Mutex::new(HashMap::new()),
    });
    app.load_fx();
    market::quotes_from_history(&app);
    tokio::spawn(sync_loop(app.clone()));
    if app.cfg.role == "alpha" {
        let a = app.clone();
        tokio::spawn(async move {
            // Catch up from the standby before deciding that this is a first start.
            a.wait_active().await;
            if let Err(e) = market::seed(&a) { eprintln!("seeding the watchlist failed: {e:#}") }
            a.resub.notify_waiters();
        });
    }
    tokio::spawn(market::binance_loop(app.clone()));
    tokio::spawn(market::yahoo_quote_loop(app.clone()));
    tokio::spawn(market::yahoo_history_loop(app.clone()));
    tokio::spawn(feeds::news_loop(app.clone()));
    tokio::spawn(feeds::research_loop(app.clone()));
    tokio::spawn(feeds::macro_loop(app.clone()));
    tokio::spawn(accounts::account_loop(app.clone()));
    tokio::spawn(paper::trade_loop(app.clone()));
    tokio::spawn(brain::evolve_loop(app.clone()));
    tokio::spawn(telemetry_loop(app.clone()));
    tokio::spawn(maintenance_loop(app.clone()));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        r = web::serve(app) => r,
        _ = term.recv() => Ok(()),
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}

/// Synthetic load only: prints what the hardware can do for the three hot paths.
fn bench(dir: &Path) -> Result<()> {
    use std::time::Instant;
    let mut r = brain::Rng(42);
    if let Some(e) = load_embedder(dir) {
        let t = Instant::now();
        for i in 0..5000 { std::hint::black_box(e.embed_i8(&format!("Central bank holds rates as inflation cools, item {i} of the news stream"))); }
        println!("embeddings        {:>10.0} texts/s (1 core)", 5000.0 / t.elapsed().as_secs_f64());
    }
    let v: Vec<[i8; embed::DIM]> = (0..200_000).map(|_| { let mut a = [0i8; embed::DIM]; a.iter_mut().for_each(|x| *x = r.next() as i8); a }).collect();
    let t = Instant::now();
    for i in 0..10 { std::hint::black_box(v.iter().map(|x| embed::dot(&v[i], x)).max()); }
    println!("vector search     {:>10.1} ms per query over 200,000 documents (1 core)", t.elapsed().as_secs_f64() * 100.0);
    let mut p = 100.0;
    let bars: Vec<db::Bar> = (0..2600).map(|i| { p *= 1.0 + (r.f() - 0.5) * 0.03; db::Bar { t: i * market::DAY, o: p, h: p * 1.01, l: p * 0.99, c: p, v: 1.0 } }).collect();
    let c = brain::cache("crypto", &bars);
    let n = std::thread::available_parallelism()?.get();
    let t = Instant::now();
    std::thread::scope(|s| { for _ in 0..n { s.spawn(|| for _ in 0..200 { std::hint::black_box(brain::run(&c, &Default::default()).net.len()); }); } });
    println!("strategy search   {:>10.0} ten-year learner runs/s ({n} cores)", (200 * n) as f64 / t.elapsed().as_secs_f64());
    println!("temperature       {:>10.1} °C", temp_c());
    Ok(())
}
