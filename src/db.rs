//! Storage: one JSON object table, one bar table, one semantic index. Every replicated row carries
//! `upd` (wall-clock ms, last writer wins) and `rev` (local change counter used as the replication cursor).
use crate::embed::{Embedder, DIM};
use anyhow::Result;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, RwLock};

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Bar {
    pub t: i64,
    pub o: f64,
    pub h: f64,
    pub l: f64,
    pub c: f64,
    pub v: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Obj {
    pub kind: String,
    pub id: String,
    pub ts: i64,
    pub upd: i64,
    pub del: bool,
    pub body: Value,
}

/// A bar as replicated: symbol, timeframe, bar, upd.
pub type BarRow = (String, String, Bar, i64);

#[derive(Serialize, Deserialize, Default)]
pub struct Changes {
    pub objs: Vec<Obj>,
    pub bars: Vec<BarRow>,
    pub next: i64,
    pub more: bool,
}

struct VecRow {
    kind: String,
    id: String,
    ts: i64,
    v: [i8; DIM],
}

pub struct Db {
    w: Mutex<Connection>,
    r: Vec<Mutex<Connection>>,
    turn: AtomicUsize,
    rev: AtomicI64,
    clock: AtomicI64,
    vecs: RwLock<Vec<VecRow>>,
    emb: Option<Arc<Embedder>>,
}

/// Kinds whose text goes into the semantic index.
pub const SEMANTIC: &[&str] = &["news", "paper", "lesson", "note", "insight", "tx"];
/// Kinds that never leave the node.
const LOCAL_KINDS: &[&str] = &["session"];

fn text_of(kind: &str, b: &Value) -> Option<(String, String)> {
    if !SEMANTIC.contains(&kind) {
        return None;
    }
    let s = |k: &str| b[k].as_str().unwrap_or("").to_string();
    let title = s("title");
    let body = if kind == "tx" { format!("{} {}", s("desc"), s("category")) } else { s("text") };
    (!(title.is_empty() && body.trim().is_empty())).then_some((title, body))
}

impl Db {
    pub fn open(path: &Path, emb: Option<Arc<Embedder>>) -> Result<Db> {
        let w = Connection::open(path)?;
        w.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-65536; PRAGMA mmap_size=1073741824;
             PRAGMA temp_store=MEMORY; PRAGMA wal_autocheckpoint=4000;
             CREATE TABLE IF NOT EXISTS obj(kind TEXT, id TEXT, ts INT, upd INT, rev INT, del INT DEFAULT 0, body TEXT, PRIMARY KEY(kind,id)) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS obj_ts ON obj(kind, ts);
             CREATE INDEX IF NOT EXISTS obj_rev ON obj(rev);
             CREATE TABLE IF NOT EXISTS bar(sym TEXT, tf TEXT, ts INT, o REAL, h REAL, l REAL, c REAL, v REAL, upd INT, rev INT, PRIMARY KEY(sym,tf,ts)) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS bar_rev ON bar(rev);
             CREATE TABLE IF NOT EXISTS vec(kind TEXT, id TEXT, ts INT, v BLOB, PRIMARY KEY(kind,id)) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS local(k TEXT PRIMARY KEY, v TEXT);
             CREATE VIRTUAL TABLE IF NOT EXISTS doc_fts USING fts5(kind UNINDEXED, id UNINDEXED, title, body, tokenize='unicode61 remove_diacritics 2');",
        )?;
        let rev: i64 = w.query_row("SELECT max(coalesce((SELECT max(rev) FROM obj),0), coalesce((SELECT max(rev) FROM bar),0))", [], |r| r.get(0))?;
        let mut vecs = Vec::new();
        {
            let mut q = w.prepare("SELECT kind,id,ts,v FROM vec")?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let b: Vec<u8> = r.get(3)?;
                if b.len() == DIM {
                    let mut v = [0i8; DIM];
                    v.iter_mut().zip(&b).for_each(|(a, b)| *a = *b as i8);
                    vecs.push(VecRow { kind: r.get(0)?, id: r.get(1)?, ts: r.get(2)?, v });
                }
            }
        }
        let mut r = Vec::new();
        for _ in 0..3 {
            let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
            c.execute_batch("PRAGMA cache_size=-32768; PRAGMA mmap_size=1073741824; PRAGMA busy_timeout=4000;")?;
            r.push(Mutex::new(c));
        }
        Ok(Db { w: Mutex::new(w), r, turn: AtomicUsize::new(0), rev: AtomicI64::new(rev), clock: AtomicI64::new(0), vecs: RwLock::new(vecs), emb })
    }

    fn read<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        let i = self.turn.fetch_add(1, Relaxed) % self.r.len();
        let c = self.r[i].lock().unwrap_or_else(|e| e.into_inner());
        Ok(f(&c)?)
    }

    /// Write time that is strictly later than every earlier local write and every row received from the other node.
    /// Plain milliseconds are not enough: two saves of one row within a millisecond would drop the second.
    fn stamp(&self) -> i64 {
        let now = now_ms();
        self.clock.try_update(SeqCst, SeqCst, |l| Some(now.max(l + 1))).map(|l| now.max(l + 1)).unwrap_or(now)
    }

    // ---- objects

    pub fn put(&self, kind: &str, id: &str, ts: i64, body: Value) -> Result<()> {
        self.apply(vec![Obj { kind: kind.into(), id: id.into(), ts, upd: self.stamp(), del: false, body }], vec![]).map(|_| ())
    }
    /// Several rows in one transaction: after a power cut either all of them are there or none.
    pub fn put_all(&self, rows: Vec<(&str, String, Value)>) -> Result<()> {
        let ts = now_ms();
        self.apply(rows.into_iter().map(|(k, id, body)| Obj { kind: k.into(), id, ts, upd: self.stamp(), del: false, body }).collect(), vec![]).map(|_| ())
    }
    pub fn put_many(&self, objs: Vec<Obj>) -> Result<usize> {
        self.apply(objs, vec![])
    }
    pub fn del(&self, kind: &str, id: &str) -> Result<()> {
        self.apply(vec![Obj { kind: kind.into(), id: id.into(), ts: now_ms(), upd: self.stamp(), del: true, body: Value::Null }], vec![]).map(|_| ())
    }

    /// Writes rows that are newer than what is stored. Returns how many were applied.
    pub fn apply(&self, objs: Vec<Obj>, bars: Vec<BarRow>) -> Result<usize> {
        if let Some(m) = objs.iter().map(|o| o.upd).chain(bars.iter().map(|b| b.3)).max() {
            self.clock.fetch_max(m, SeqCst);
        }
        // Embed before taking the write lock.
        let docs: Vec<Option<(String, String, Option<[i8; DIM]>)>> = objs
            .iter()
            .map(|o| if o.del { None } else { text_of(&o.kind, &o.body).map(|(t, b)| {
                let v = self.emb.as_ref().map(|e| e.embed_i8(&format!("{t}. {b}")));
                (t, b, v)
            }) })
            .collect();
        let mut n = 0;
        let mut new_vecs = Vec::new();
        let mut gone = Vec::new();
        {
            let mut w = self.w.lock().unwrap_or_else(|e| e.into_inner());
            let tx = w.transaction()?;
            {
                let mut put = tx.prepare_cached(
                    "INSERT INTO obj(kind,id,ts,upd,rev,del,body) VALUES(?1,?2,?3,?4,?5,?6,?7)
                     ON CONFLICT(kind,id) DO UPDATE SET ts=excluded.ts,upd=excluded.upd,rev=excluded.rev,del=excluded.del,body=excluded.body WHERE excluded.upd>obj.upd",
                )?;
                let mut had = tx.prepare_cached("SELECT 1 FROM vec WHERE kind=?1 AND id=?2")?;
                for (o, d) in objs.iter().zip(&docs) {
                    let rev = self.rev.fetch_add(1, SeqCst) + 1;
                    if put.execute(params![o.kind, o.id, o.ts, o.upd, rev, o.del, o.body.to_string()])? == 0 {
                        continue;
                    }
                    n += 1;
                    if !SEMANTIC.contains(&o.kind.as_str()) {
                        continue;
                    }
                    if had.exists(params![o.kind, o.id])? {
                        tx.execute("DELETE FROM doc_fts WHERE rowid IN (SELECT rowid FROM doc_fts WHERE kind=?1 AND id=?2)", params![o.kind, o.id])?;
                        tx.execute("DELETE FROM vec WHERE kind=?1 AND id=?2", params![o.kind, o.id])?;
                        gone.push((o.kind.clone(), o.id.clone()));
                    }
                    if let Some((t, b, v)) = d {
                        tx.prepare_cached("INSERT INTO doc_fts(kind,id,title,body) VALUES(?1,?2,?3,?4)")?.execute(params![o.kind, o.id, t, b])?;
                        let v = v.unwrap_or([0; DIM]);
                        let raw: Vec<u8> = v.iter().map(|x| *x as u8).collect();
                        tx.prepare_cached("INSERT OR REPLACE INTO vec(kind,id,ts,v) VALUES(?1,?2,?3,?4)")?.execute(params![o.kind, o.id, o.ts, raw])?;
                        new_vecs.push(VecRow { kind: o.kind.clone(), id: o.id.clone(), ts: o.ts, v });
                    }
                }
                let mut putb = tx.prepare_cached(
                    "INSERT INTO bar(sym,tf,ts,o,h,l,c,v,upd,rev) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)
                     ON CONFLICT(sym,tf,ts) DO UPDATE SET o=excluded.o,h=excluded.h,l=excluded.l,c=excluded.c,v=excluded.v,upd=excluded.upd,rev=excluded.rev
                     WHERE excluded.upd>bar.upd AND (excluded.c<>bar.c OR excluded.v<>bar.v OR excluded.h<>bar.h OR excluded.l<>bar.l OR excluded.o<>bar.o)",
                )?;
                for (s, tf, b, upd) in &bars {
                    let rev = self.rev.fetch_add(1, SeqCst) + 1;
                    n += putb.execute(params![s, tf, b.t, b.o, b.h, b.l, b.c, b.v, upd, rev])?;
                }
            }
            tx.commit()?;
        }
        if !new_vecs.is_empty() || !gone.is_empty() {
            let mut g = self.vecs.write().unwrap_or_else(|e| e.into_inner());
            if !gone.is_empty() {
                let set: std::collections::HashSet<_> = gone.into_iter().collect();
                g.retain(|r| !set.contains(&(r.kind.clone(), r.id.clone())));
            }
            g.extend(new_vecs);
        }
        Ok(n)
    }

    pub fn get(&self, kind: &str, id: &str) -> Option<Value> {
        self.read(|c| c.prepare_cached("SELECT body FROM obj WHERE kind=?1 AND id=?2 AND del=0")?.query_row(params![kind, id], |r| r.get::<_, String>(0)).optional())
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
    }
    pub fn get_ts(&self, kind: &str, id: &str) -> Option<i64> {
        self.read(|c| c.prepare_cached("SELECT ts FROM obj WHERE kind=?1 AND id=?2 AND del=0")?.query_row(params![kind, id], |r| r.get(0)).optional()).ok().flatten()
    }
    /// Newest first.
    /// Newest entries whose stored text contains `needle`. The database filters, so only matches are parsed.
    pub fn list_with(&self, kind: &str, since: i64, needle: &str, limit: usize) -> Vec<(String, i64, Value)> {
        self.read(|c| {
            let mut q = c.prepare_cached("SELECT id,ts,body FROM obj WHERE kind=?1 AND ts>=?2 AND del=0 AND instr(body,?3)>0 ORDER BY ts DESC LIMIT ?4")?;
            let v = q.query_map(params![kind, since, needle, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(v)
        })
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(a, b, s): (String, i64, String)| Some((a, b, serde_json::from_str(&s).ok()?)))
        .collect()
    }
    pub fn list(&self, kind: &str, since: i64, limit: usize) -> Vec<(String, i64, Value)> {
        self.read(|c| {
            let mut q = c.prepare_cached("SELECT id,ts,body FROM obj WHERE kind=?1 AND ts>=?2 AND del=0 ORDER BY ts DESC LIMIT ?3")?;
            let v = q.query_map(params![kind, since, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(v)
        })
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(a, b, s): (String, i64, String)| Some((a, b, serde_json::from_str(&s).ok()?)))
        .collect()
    }
    pub fn has(&self, kind: &str, id: &str) -> bool {
        self.read(|c| c.prepare_cached("SELECT 1 FROM obj WHERE kind=?1 AND id=?2")?.exists(params![kind, id])).unwrap_or(false)
    }

    // ---- bars

    pub fn put_bars(&self, sym: &str, tf: &str, bars: Vec<Bar>) -> Result<usize> {
        let u = self.stamp();
        self.apply(vec![], bars.into_iter().map(|b| (sym.to_string(), tf.to_string(), b, u)).collect())
    }
    /// The latest `limit` bars, oldest first.
    pub fn bars(&self, sym: &str, tf: &str, limit: usize) -> Vec<Bar> {
        let mut v = self
            .read(|c| {
                c.prepare_cached("SELECT ts,o,h,l,c,v FROM bar WHERE sym=?1 AND tf=?2 ORDER BY ts DESC LIMIT ?3")?
                    .query_map(params![sym, tf, limit as i64], |r| Ok(Bar { t: r.get(0)?, o: r.get(1)?, h: r.get(2)?, l: r.get(3)?, c: r.get(4)?, v: r.get(5)? }))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap_or_default();
        v.reverse();
        v
    }
    pub fn last_bar_ts(&self, sym: &str, tf: &str) -> Option<i64> {
        self.read(|c| c.prepare_cached("SELECT max(ts) FROM bar WHERE sym=?1 AND tf=?2")?.query_row(params![sym, tf], |r| r.get(0))).ok().flatten()
    }

    // ---- local settings, replication, maintenance

    pub fn local(&self, k: &str) -> Option<String> {
        self.read(|c| c.query_row("SELECT v FROM local WHERE k=?1", [k], |r| r.get(0)).optional()).ok().flatten()
    }
    pub fn set_local(&self, k: &str, v: &str) -> Result<()> {
        self.w.lock().unwrap_or_else(|e| e.into_inner()).execute("INSERT OR REPLACE INTO local(k,v) VALUES(?1,?2)", [k, v])?;
        Ok(())
    }

    pub fn changes(&self, since: i64, limit: usize) -> Result<Changes> {
        // The write lock is held so that no half-assigned revision can be skipped by the cursor.
        let top = {
            let _g = self.w.lock().unwrap_or_else(|e| e.into_inner());
            self.rev.load(SeqCst)
        };
        let lim = limit as i64;
        let objs: Vec<(Obj, i64)> = self.read(|c| {
            c.prepare_cached("SELECT kind,id,ts,upd,del,body,rev FROM obj WHERE rev>?1 AND rev<=?2 ORDER BY rev LIMIT ?3")?
                .query_map(params![since, top, lim], |r| {
                    Ok((Obj { kind: r.get(0)?, id: r.get(1)?, ts: r.get(2)?, upd: r.get(3)?, del: r.get(4)?, body: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or(Value::Null) }, r.get(6)?))
                })?
                .collect()
        })?;
        let bars: Vec<(BarRow, i64)> = self.read(|c| {
            c.prepare_cached("SELECT sym,tf,ts,o,h,l,c,v,upd,rev FROM bar WHERE rev>?1 AND rev<=?2 ORDER BY rev LIMIT ?3")?
                .query_map(params![since, top, lim], |r| {
                    Ok(((r.get(0)?, r.get(1)?, Bar { t: r.get(2)?, o: r.get(3)?, h: r.get(4)?, l: r.get(5)?, c: r.get(6)?, v: r.get(7)? }, r.get(8)?), r.get(9)?))
                })?
                .collect()
        })?;
        // If either list was cut off, only advance to the lower of the two cut points.
        let mut next = top;
        if objs.len() == limit {
            next = next.min(objs[limit - 1].1);
        }
        if bars.len() == limit {
            next = next.min(bars[limit - 1].1);
        }
        Ok(Changes {
            objs: objs.into_iter().filter(|x| x.1 <= next && !LOCAL_KINDS.contains(&x.0.kind.as_str())).map(|x| x.0).collect(),
            bars: bars.into_iter().filter(|x| x.1 <= next).map(|x| x.0).collect(),
            next,
            more: next < top,
        })
    }

    pub fn prune(&self) -> Result<usize> {
        let day = 86_400_000i64;
        let n = now_ms();
        let w = self.w.lock().unwrap_or_else(|e| e.into_inner());
        let mut k = 0;
        for (tf, days) in [("1m", 7), ("5m", 60), ("1h", 1100)] {
            k += w.execute("DELETE FROM bar WHERE tf=?1 AND ts<?2", params![tf, n - days * day])?;
        }
        k += w.execute("DELETE FROM obj WHERE kind='news' AND ts<?1", [n - 400 * day])?;
        w.execute("DELETE FROM doc_fts WHERE rowid IN (SELECT f.rowid FROM doc_fts f JOIN vec v ON v.kind=f.kind AND v.id=f.id WHERE v.kind='news' AND v.ts<?1)", [n - 400 * day])?;
        w.execute("DELETE FROM vec WHERE kind='news' AND ts<?1", [n - 400 * day])?;
        w.execute_batch("PRAGMA optimize; PRAGMA wal_checkpoint(PASSIVE);")?;
        drop(w);
        self.vecs.write().unwrap_or_else(|e| e.into_inner()).retain(|r| r.kind != "news" || r.ts >= n - 400 * day);
        Ok(k)
    }

    pub fn backup(&self, to: &Path) -> Result<()> {
        let _ = std::fs::remove_file(to);
        self.read(|c| c.execute("VACUUM INTO ?1", [to.to_string_lossy()]))?;
        Ok(())
    }

    pub fn stats(&self) -> Value {
        let kinds: Vec<(String, i64)> = self
            .read(|c| c.prepare_cached("SELECT kind,count(*) FROM obj WHERE del=0 GROUP BY kind ORDER BY 2 DESC")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .unwrap_or_default();
        let bars: i64 = self.read(|c| c.query_row("SELECT count(*) FROM bar", [], |r| r.get(0))).unwrap_or(0);
        serde_json::json!({"kinds": kinds, "bars": bars, "vectors": self.vecs.read().map(|v| v.len()).unwrap_or(0), "rev": self.rev.load(SeqCst), "embedder": self.emb.is_some()})
    }

    // ---- hybrid search

    /// Reciprocal-rank fusion of BM25 and embedding similarity. Empty `kinds` means all.
    pub fn search(&self, query: &str, kinds: &[String], limit: usize) -> Vec<Value> {
        let ok = |k: &str| kinds.is_empty() || kinds.iter().any(|x| x == k);
        let mut score: std::collections::HashMap<(String, String), (f64, f64)> = Default::default();
        let terms: Vec<String> = query.split(|c: char| !c.is_alphanumeric()).filter(|t| !t.is_empty()).map(|t| format!("\"{t}\"")).collect();
        if !terms.is_empty() {
            let hits: Vec<(String, String)> = self
                .read(|c| {
                    c.prepare_cached("SELECT kind,id FROM doc_fts WHERE doc_fts MATCH ?1 ORDER BY bm25(doc_fts,0,0,3,1) LIMIT 300")?
                        .query_map([terms.join(" OR ")], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect()
                })
                .unwrap_or_default();
            for (i, h) in hits.into_iter().filter(|h| ok(&h.0)).enumerate() {
                score.entry(h).or_default().0 += 1.0 / (60.0 + i as f64);
            }
        }
        if let Some(e) = &self.emb {
            let q = e.embed_i8(query);
            let g = self.vecs.read().unwrap_or_else(|e| e.into_inner());
            let mut sims: Vec<(i32, usize)> = g.iter().enumerate().filter(|(_, r)| ok(&r.kind)).map(|(i, r)| (crate::embed::dot(&q, &r.v), i)).collect();
            let k = 200.min(sims.len());
            if k > 0 {
                sims.select_nth_unstable_by(k - 1, |a, b| b.0.cmp(&a.0));
                sims.truncate(k);
                sims.sort_unstable_by(|a, b| b.0.cmp(&a.0));
            }
            for (rank, (s, i)) in sims.into_iter().enumerate() {
                let sim = s as f64 / (127.0 * 127.0);
                if sim < 0.2 {
                    break;
                }
                let r = &g[i];
                let e = score.entry((r.kind.clone(), r.id.clone())).or_default();
                e.0 += 1.0 / (60.0 + rank as f64);
                e.1 = sim;
            }
        }
        let mut v: Vec<_> = score.into_iter().collect();
        v.sort_by(|a, b| b.1.0.total_cmp(&a.1.0));
        v.truncate(limit);
        v.into_iter()
            .filter_map(|((kind, id), (_, sim))| {
                let body = self.get(&kind, &id)?;
                Some(serde_json::json!({"kind": kind, "id": id, "sim": (sim * 1000.0).round() / 1000.0, "body": body}))
            })
            .collect()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use serde_json::json;
    pub fn tmp(name: &str) -> Db {
        let p = std::env::temp_dir().join(format!("rassberg-test-{}-{name}.db", std::process::id()));
        for s in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{s}", p.display()));
        }
        Db::open(&p, None).unwrap()
    }
    fn sync(from: &Db, to: &Db, cur: &mut i64) -> usize {
        let mut n = 0;
        loop {
            let c = from.changes(*cur, 7).unwrap();
            *cur = c.next;
            let more = c.more;
            n += to.apply(c.objs, c.bars).unwrap();
            if !more {
                return n;
            }
        }
    }

    #[test]
    fn replication_converges_and_stops() {
        let (a, b) = (tmp("ra"), tmp("rb"));
        for i in 0..50 {
            a.put("life", &format!("a{i}"), i, json!({"v": i})).unwrap();
            b.put("life", &format!("b{i}"), i, json!({"v": i})).unwrap();
        }
        a.put_bars("X", "1d", (0..33).map(|i| Bar { t: i, o: 1., h: 2., l: 0.5, c: 1.5, v: i as f64 }).collect()).unwrap();
        a.del("life", "a3").unwrap();
        let (mut ca, mut cb) = (0, 0);
        sync(&a, &b, &mut ca);
        sync(&b, &a, &mut cb);
        // The echo of what was just received must not be applied again.
        assert_eq!(sync(&a, &b, &mut ca), 0);
        assert_eq!(sync(&b, &a, &mut cb), 0);
        assert_eq!(a.list("life", 0, 999).len(), 99);
        assert_eq!(b.list("life", 0, 999).len(), 99);
        assert_eq!(b.bars("X", "1d", 99).len(), 33);
        assert!(b.get("life", "a3").is_none());
    }

    #[test]
    fn rapid_saves_of_one_row_all_count() {
        let a = tmp("rapid");
        // A row from a node whose clock runs ahead must not block later local writes either.
        a.put_many(vec![Obj { kind: "ledger".into(), id: "core".into(), ts: 0, upd: now_ms() + 5000, del: false, body: json!({"n": -1}) }]).unwrap();
        for i in 0..500 {
            a.put("ledger", "core", i, json!({"n": i})).unwrap();
            assert_eq!(a.get("ledger", "core").unwrap()["n"], i);
        }
    }

    #[test]
    fn newer_write_wins_both_ways() {
        let (a, b) = (tmp("wa"), tmp("wb"));
        let o = |v: i32, upd: i64| Obj { kind: "life".into(), id: "x".into(), ts: 1, upd, del: false, body: json!({"v": v}) };
        a.put_many(vec![o(1, 100)]).unwrap();
        b.put_many(vec![o(2, 200)]).unwrap();
        let (mut ca, mut cb) = (0, 0);
        sync(&a, &b, &mut ca);
        sync(&b, &a, &mut cb);
        assert_eq!(a.get("life", "x").unwrap()["v"], 2);
        assert_eq!(b.get("life", "x").unwrap()["v"], 2);
    }
}
