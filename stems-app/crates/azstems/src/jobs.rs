//! Coda persistente (SQLite, stesso schema e stesso file `queue.db` dell'app Python) e pipeline
//! per traccia: copia dalla chiavetta → decodifica come il deck → separazione nel processo figlio
//! → stems.azm → scrittura atomica (modalità prova: specchio in `<data>/test-sticks/<nome>`).
//!
//! Stati: queued → working → done | error. Dopo un riavvio i "working" tornano in coda.
//! Chiavetta scollegata = coda in pausa (non errori), anche se si scollega a metà traccia.
//! Gli originali non vengono mai letti sul posto né scritti: si lavora su una copia in
//! `<data>/tmp/job<id>/`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use azm::{tr, trf};
use rusqlite::{Connection, params};
use serde_json::{Map, Value};

use crate::config::Config;
use crate::stick;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS jobs(
 id INTEGER PRIMARY KEY, stick TEXT, stick_name TEXT, track_rel TEXT, key TEXT, title TEXT,
 duration REAL, engine TEXT, state TEXT, message TEXT, created REAL, updated REAL,
 out_path TEXT, kb REAL, residual_db REAL, offset INTEGER, force INTEGER DEFAULT 0)";

pub const KB_PER_MIN: f64 = 330.0;
/// Profilo di separazione: (nome nel campo `engine` della coda, descrizione, modello).
pub struct Profile {
    pub engine: &'static str,
    pub desc: &'static str,
    pub model: &'static str,
}
pub const FAST: Profile = Profile { engine: "stemd_fast", desc: "stemd htdemucs (fast)", model: azsep::child::MODEL_FAST };
pub const QUALITY: Profile = Profile { engine: "stemd_quality", desc: "stemd BS-RoFormer (quality)", model: azsep::child::MODEL_QUALITY };

/// Profilo scelto nelle impostazioni (`profile`: "fast" | "quality").
pub fn profile(cfg: &Config) -> &'static Profile {
    if cfg.get_str("profile") == "quality" { &QUALITY } else { &FAST }
}
/// Stop/Continua: condiviso tra finestra e worker (stesso processo), salvato come `paused`.
static PAUSED: std::sync::LazyLock<Arc<AtomicBool>> = std::sync::LazyLock::new(|| Arc::new(AtomicBool::new(false)));

pub fn is_paused() -> bool {
    PAUSED.load(Ordering::SeqCst)
}

/// Stop (true) ferma subito anche la traccia in corso; Continua (false) riparte.
pub fn set_paused(cfg: &Config, on: bool) {
    PAUSED.store(on, Ordering::SeqCst);
    let _ = cfg.save(&serde_json::json!({ "paused": on }));
}

/// Dopo quanto tempo senza lavoro si chiude il processo di separazione (libera ~2 GB).
const IDLE_STOP: Duration = Duration::from_secs(60);

pub struct NewTrack {
    pub path: String,
    pub key: String,
    pub title: String,
    pub length_s: f64,
}

#[derive(Clone)]
pub struct Queue {
    pub cfg: Config,
    pub dir: PathBuf,
    db: Arc<Mutex<Connection>>,
    stop: Arc<AtomicBool>,
    log_lock: Arc<Mutex<()>>,
    /// lock del worker (solo per `open_worker`)
    _lock: Option<Arc<std::fs::File>>,
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn local_time() -> String {
    // SAFETY: localtime_r scrive nella struttura passata.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

fn db_level(x: impl Iterator<Item = f64>) -> f64 {
    let (mut s, mut n) = (0f64, 0usize);
    for v in x {
        s += v * v;
        n += 1;
    }
    10.0 * (s / n.max(1) as f64 + 1e-20).log10()
}

fn basename(p: &str) -> String {
    p.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_owned()
}

impl Queue {
    pub fn open(cfg: Config) -> Result<Self> {
        let dir = cfg.data_dir();
        let c = Connection::open(dir.join("queue.db"))?;
        c.execute_batch(SCHEMA)?;
        let has_exported: bool = c
            .prepare("PRAGMA table_info(jobs)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .flatten()
            .any(|n| n == "exported");
        if !has_exported {
            c.execute_batch("ALTER TABLE jobs ADD COLUMN exported REAL")?;
        }
        c.busy_timeout(Duration::from_secs(5))?;
        Ok(Self {
            cfg,
            dir,
            db: Arc::new(Mutex::new(c)),
            stop: Arc::new(AtomicBool::new(false)),
            log_lock: Arc::new(Mutex::new(())),
            _lock: None,
        })
    }

    /// Apre la coda come worker: un solo worker per cartella dati (lock esclusivo su
    /// `<data>/queue.lock`), poi i job rimasti "working" da un'esecuzione interrotta tornano in coda.
    pub fn open_worker(cfg: Config) -> Result<Self> {
        let mut q = Self::open(cfg)?;
        let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(q.dir.join("queue.lock"))?;
        // SAFETY: flock su un descrittore valido; il lock dura finché il file resta aperto.
        if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&f), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            bail!(trf!("un'altra istanza dell'app sta già lavorando su {}", "another instance of the app is already working on {}", q.dir.display()));
        }
        q._lock = Some(Arc::new(f));
        PAUSED.store(q.cfg.load().get("paused").and_then(Value::as_bool).unwrap_or(false), Ordering::SeqCst);
        q.db.lock().unwrap().execute(
            "UPDATE jobs SET state='queued', message=? WHERE state IN ('working','waiting')",
            [tr!("ripreso dopo un riavvio", "resumed after a restart")],
        )?;
        Ok(q)
    }

    // ------------------------------------------------------------ log
    pub fn log(&self, msg: &str) {
        let _g = self.log_lock.lock();
        let line = format!("{} {msg}\n", local_time());
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(self.dir.join("logs/app.log")) {
            let _ = f.write_all(line.as_bytes());
        }
        eprint!("{line}");
    }

    pub fn read_log(&self, n: usize) -> Vec<String> {
        let s = fs::read_to_string(self.dir.join("logs/app.log")).unwrap_or_default();
        let lines: Vec<&str> = s.lines().collect();
        lines[lines.len().saturating_sub(n)..].iter().map(|l| format!("{l}\n")).collect()
    }

    // ------------------------------------------------------------ API della coda
    pub fn add(&self, stick: &str, stick_name: &str, tracks: &[NewTrack], force: bool) -> Result<usize> {
        let t = now();
        let mut added = 0;
        {
            let c = self.db.lock().unwrap();
            for tr in tracks {
                let exists: bool = c
                    .prepare_cached("SELECT 1 FROM jobs WHERE stick=? AND track_rel=? AND state NOT IN ('done','error')")?
                    .exists(params![stick, tr.path])?;
                if exists {
                    continue;
                }
                c.execute(
                    "INSERT INTO jobs(stick, stick_name, track_rel, key, title, duration, engine, state, message, created, updated, force)
                     VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
                    params![stick, stick_name, tr.path, tr.key, tr.title, tr.length_s, profile(&self.cfg).engine, "queued", "", t, t, i64::from(force)],
                )?;
                added += 1;
            }
        }
        self.log(&trf!("accodate {added} tracce da {stick_name} (motore {}, rifai={force})", "queued {added} tracks from {stick_name} (engine {}, redo={force})", profile(&self.cfg).engine));
        Ok(added)
    }

    fn rows(&self, sql: &str, p: impl rusqlite::Params) -> Result<Vec<Map<String, Value>>> {
        let c = self.db.lock().unwrap();
        let mut st = c.prepare(sql)?;
        let names: Vec<String> = st.column_names().iter().map(|s| (*s).to_owned()).collect();
        let rows = st.query_map(p, |r| {
            let mut m = Map::new();
            for (i, n) in names.iter().enumerate() {
                let v = match r.get_ref(i)? {
                    rusqlite::types::ValueRef::Null => Value::Null,
                    rusqlite::types::ValueRef::Integer(x) => Value::from(x),
                    rusqlite::types::ValueRef::Real(x) => Value::from(x),
                    rusqlite::types::ValueRef::Text(t) => Value::from(String::from_utf8_lossy(t).into_owned()),
                    rusqlite::types::ValueRef::Blob(_) => Value::Null,
                };
                m.insert(n.clone(), v);
            }
            Ok(m)
        })?;
        Ok(rows.flatten().collect())
    }

    pub fn list(&self) -> Result<Vec<Map<String, Value>>> {
        self.rows("SELECT * FROM jobs ORDER BY id DESC LIMIT 500", [])
    }

    pub fn retry(&self, ids: &[i64]) -> Result<()> {
        let c = self.db.lock().unwrap();
        for id in ids {
            c.execute("UPDATE jobs SET state='queued', message='', updated=? WHERE id=?", params![now(), id])?;
        }
        Ok(())
    }

    pub fn remove(&self, ids: &[i64]) -> Result<()> {
        let c = self.db.lock().unwrap();
        for id in ids {
            c.execute("DELETE FROM jobs WHERE id=? AND state!='working'", params![id])?;
        }
        Ok(())
    }

    fn set(&self, id: i64, kv: &[(&str, Value)]) -> Result<()> {
        let mut sql = String::from("UPDATE jobs SET updated=?");
        let mut vals: Vec<rusqlite::types::Value> = vec![now().into()];
        for (k, v) in kv {
            sql.push_str(&format!(", {k}=?"));
            vals.push(match v {
                Value::Null => rusqlite::types::Value::Null,
                Value::Number(n) if n.is_i64() => n.as_i64().unwrap().into(),
                Value::Number(n) => n.as_f64().unwrap_or(0.0).into(),
                Value::String(s) => s.clone().into(),
                other => other.to_string().into(),
            });
        }
        sql.push_str(" WHERE id=?");
        vals.push(id.into());
        self.db.lock().unwrap().execute(&sql, rusqlite::params_from_iter(vals))?;
        Ok(())
    }

    // ------------------------------------------------------------ percorsi
    pub fn target_root(&self, stick: &str, stick_name: &str) -> PathBuf {
        if self.cfg.real_mode() {
            PathBuf::from(stick)
        } else {
            self.dir.join("test-sticks").join(if stick_name.is_empty() { "stick" } else { stick_name })
        }
    }

    fn tmp(&self, id: i64) -> PathBuf {
        self.dir.join("tmp").join(format!("job{id}"))
    }

    fn copy_track(&self, id: i64, stick: &str, rel: &str) -> Result<PathBuf> {
        let src = Path::new(stick).join(rel.trim_start_matches('/'));
        let d = self.tmp(id);
        fs::create_dir_all(&d)?;
        let dst = d.join(src.file_name().context(tr!("nome della traccia", "track name"))?);
        if dst.exists() && fs::metadata(&dst)?.len() == fs::metadata(&src)?.len() {
            return Ok(dst);
        }
        let part = d.join(format!("{}.part", dst.file_name().unwrap().to_string_lossy()));
        fs::copy(&src, &part).with_context(|| trf!("copia della traccia fallita: {}", "copying the track failed: {}", src.display()))?;
        // data di modifica come l'originale (va in source.json; come shutil.copy2 in Python)
        if let Ok(mt) = fs::metadata(&src).and_then(|m| m.modified()) {
            let _ = fs::File::options().write(true).open(&part).and_then(|f| f.set_modified(mt));
        }
        fs::rename(&part, &dst)?;
        Ok(dst)
    }

    // ------------------------------------------------------------ worker
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Ciclo di lavoro (bloccante). `once`: esce quando non c'è più niente da fare.
    pub fn run(&self, models: &Path, once: bool) {
        let log = {
            let q = self.clone();
            move |m: &str| q.log(m)
        };
        let mut worker = azsep::Worker::new(models, log);
        worker.cancel = Some(PAUSED.clone());
        let mut idle_since = Instant::now();
        while !self.stop.load(Ordering::SeqCst) {
            if is_paused() {
                if worker.child_pid().is_some() {
                    worker.stop(); // in pausa: libera GPU e memoria
                    self.log(tr!("coda in pausa (Stop)", "queue paused (Stop)"));
                }
                if once {
                    break;
                }
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
            match self.step(&mut worker) {
                Ok(true) => idle_since = Instant::now(),
                Ok(false) => {
                    if worker.child_pid().is_some() && idle_since.elapsed() > IDLE_STOP {
                        worker.stop();
                    }
                    if once {
                        break;
                    }
                    std::thread::sleep(Duration::from_secs(2));
                }
                Err(e) => {
                    self.log(&trf!("ERRORE worker: {e:#}", "worker ERROR: {e:#}"));
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
        }
        worker.stop();
    }

    /// Una traccia. Ritorna true se ha lavorato.
    fn step(&self, worker: &mut azsep::Worker) -> Result<bool> {
        let rows = self.rows("SELECT * FROM jobs WHERE state IN ('queued','waiting') ORDER BY id", [])?;
        let s = |r: &Map<String, Value>, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        let mounted = |r: &Map<String, Value>| Path::new(&s(r, "stick")).is_dir();
        {
            let c = self.db.lock().unwrap();
            let mut seen = std::collections::HashSet::new();
            for r in &rows {
                let st = s(r, "stick");
                if !seen.insert(st.clone()) {
                    continue;
                }
                if mounted(r) {
                    c.execute(
                        "UPDATE jobs SET message='' WHERE stick=? AND state IN ('queued','waiting') AND (message LIKE 'in pausa%' OR message LIKE 'paused%')",
                        params![st],
                    )?;
                } else {
                    c.execute(
                        "UPDATE jobs SET message=? WHERE stick=? AND state IN ('queued','waiting')",
                        params![trf!("in pausa: chiavetta {} non collegata", "paused: stick {} not connected", basename(&st)), st],
                    )?;
                }
            }
        }
        let Some(job) = rows.iter().find(|r| mounted(r)) else {
            return Ok(false);
        };
        let id = job.get("id").and_then(Value::as_i64).unwrap_or(0);
        self.set(id, &[("state", "working".into()), ("message", trf!("separazione con {}", "separating with {}", profile(&self.cfg).desc).into())])?;
        if let Err(e) = self.process(job, worker) {
            let stick = s(job, "stick");
            if e.is::<azsep::Cancelled>() || is_paused() {
                self.set(id, &[("state", "queued".into()), ("message", tr!("fermata (Stop): riparte con Continua", "stopped (Stop): resumes with Continue").into())])?;
                self.log(&trf!("job {id} {}: fermata dall'utente", "job {id} {}: stopped by the user", s(job, "key")));
            } else if !Path::new(&stick).is_dir() {
                // chiavetta tolta durante il lavoro: in pausa, non errore
                self.set(id, &[
                    ("state", "queued".into()),
                    ("message", trf!("in pausa: chiavetta {} non collegata", "paused: stick {} not connected", basename(&stick)).into()),
                ])?;
                self.log(&trf!("job {id} {}: chiavetta scollegata, in pausa", "job {id} {}: stick disconnected, paused", s(job, "key")));
            } else {
                let msg: String = format!("{e:#}").chars().take(300).collect();
                self.set(id, &[("state", "error".into()), ("message", msg.into())])?;
                self.log(&trf!("job {id} {}: ERRORE {e:#}", "job {id} {}: ERROR {e:#}", s(job, "key")));
            }
            let _ = fs::remove_dir_all(self.tmp(id));
        }
        Ok(true)
    }

    fn process(&self, job: &Map<String, Value>, worker: &mut azsep::Worker) -> Result<()> {
        let s = |k: &str| job.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        let id = job.get("id").and_then(Value::as_i64).unwrap_or(0);
        let (stick_p, rel, key, name) = (s("stick"), s("track_rel"), s("key"), s("stick_name"));
        let prof = profile(&self.cfg);
        if worker.model != prof.model {
            worker.stop(); // profilo cambiato: il prossimo figlio carica l'altro modello
            worker.model = prof.model.into();
        }
        let t0 = Instant::now();
        let track = self.copy_track(id, &stick_p, &rel)?;
        let deck = azsep::deck_decode(&track, Some(44_100))?;
        let n = deck.len() / 2;
        let t1 = Instant::now();
        let sep = worker.separate(&deck)?;
        let t2 = Instant::now();
        let st: [&[f32]; 4] = [&sep.stems[0], &sep.stems[1], &sep.stems[2], &sep.stems[3]];
        let (data, _info) = azm::encode(&track, n, st, n, prof.desc)?;
        let resid = db_level((0..n * 2).map(|i| {
            f64::from(deck[i]) - st.iter().map(|x| f64::from(x[i])).sum::<f64>()
        })) - db_level(deck.iter().map(|&v| f64::from(v)));
        drop(sep);

        if !Path::new(&stick_p).is_dir() {
            bail!(tr!("chiavetta scollegata", "stick disconnected"));
        }
        let root = self.target_root(&stick_p, &name);
        fs::create_dir_all(&root)?;
        if !self.cfg.real_mode() && !root.join(".mirror").exists() {
            fs::write(root.join(".mirror"), format!("{stick_p}\n"))?;
        }
        let _ = stick::cleanup_staging(&root);
        let fp = azm::fingerprint(&track)?;
        let out = stick::write_set(&root, &rel, &track, &data, fp)?;
        let _ = fs::remove_dir_all(self.tmp(id));

        let dur = n as f64 / 44_100.0;
        let sep_s = (t2 - t1).as_secs_f64();
        let kb = data.len() as f64 / 1024.0;
        self.set(id, &[
            ("state", "done".into()),
            ("out_path", out.to_string_lossy().into_owned().into()),
            ("kb", kb.into()),
            ("residual_db", ((resid * 10.0).round() / 10.0).into()),
            ("offset", 0.into()),
            ("engine", prof.engine.into()),
            ("message", trf!(
                "ok in {:.0} s (separazione {sep_s:.0} s = {:.1}x tempo reale)",
                "ok in {:.0} s (separation {sep_s:.0} s = {:.1}x real time)",
                t0.elapsed().as_secs_f64(),
                dur / sep_s.max(1e-3)
            ).into()),
        ])?;
        let mode = if self.cfg.real_mode() { "real" } else { "test" };
        self.log(&trf!(
            "job {id} {key}: scritto {} ({} KB, {}, separazione {sep_s:.1} s per {dur:.0} s di audio, residuo {resid:.1} dB, modo {mode})",
            "job {id} {key}: wrote {} ({} KB, {}, separation {sep_s:.1} s for {dur:.0} s of audio, residual {resid:.1} dB, mode {mode})",
            out.display(),
            data.len() / 1024,
            prof.desc
        ));
        Ok(())
    }
}

pub fn estimate_kb(length_s: impl Iterator<Item = f64>) -> f64 {
    length_s.map(|l| l.max(0.0)).sum::<f64>() / 60.0 * KB_PER_MIN
}
