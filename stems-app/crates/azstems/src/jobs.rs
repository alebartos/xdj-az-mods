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
 out_path TEXT, kb REAL, residual_db REAL, offset INTEGER, force INTEGER DEFAULT 0);
CREATE TABLE IF NOT EXISTS archive(
 file TEXT PRIMARY KEY, sha256 TEXT UNIQUE, fp TEXT, size INTEGER, name TEXT, engine TEXT, created TEXT,
 kb REAL, added REAL);
CREATE INDEX IF NOT EXISTS archive_fp ON archive(fp)";

/// SHA-256 dell'intero file, in esadecimale.
pub fn sha256_file(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = fs::File::open(path).with_context(|| trf!("apertura {}", "opening {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let k = f.read(&mut buf)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Impronta e lunghezza scritte nell'header di un stems.azm (magic, versione 1), se valido.
fn azm_header_fp(data: &[u8]) -> Option<u64> {
    (data.len() >= 64 && data[..8] == *b"AZMASK\0\x01").then(|| u64::from_le_bytes(data[32..40].try_into().unwrap()))
}

/// `engine` e `created` dalla sezione META di un stems.azm.
fn azm_meta(data: &[u8]) -> (String, String) {
    let meta = azm::container::read_sections(data)
        .ok()
        .and_then(|v| v.into_iter().find(|(t, _)| t == b"META").map(|(_, d)| String::from_utf8_lossy(&d).into_owned()))
        .unwrap_or_default();
    let get = |k: &str| meta.lines().find_map(|l| l.strip_prefix(k).and_then(|r| r.strip_prefix('='))).unwrap_or("").to_owned();
    (get("engine"), get("created"))
}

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
        q.archive_seed();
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
        let src = Path::new(&stick_p).join(rel.trim_start_matches('/'));
        let force = job.get("force").and_then(Value::as_i64).unwrap_or(0) != 0;
        let mut src_sha = None;
        if !force && src.is_file() {
            let fp = azm::fingerprint(&src)?;
            let sha = sha256_file(&src)?;
            src_sha = Some(sha.clone());
            if let Some((data, engine, created)) = self.archive_get(&sha, fp) {
                let out = self.write_out(&stick_p, &name, &rel, &src, &data, fp)?;
                let day = created.get(..10).unwrap_or("");
                self.set(id, &[
                    ("state", "done".into()),
                    ("out_path", out.to_string_lossy().into_owned().into()),
                    ("kb", (data.len() as f64 / 1024.0).into()),
                    ("offset", 0.into()),
                    ("engine", engine.clone().into()),
                    ("message", trf!("dall'archivio in {:.1} s (fatto il {day})", "from the archive in {:.1} s (made on {day})", t0.elapsed().as_secs_f64()).into()),
                ])?;
                self.log(&trf!("job {id} {key}: dall'archivio ({engine}, {day}) -> {}", "job {id} {key}: from the archive ({engine}, {day}) -> {}", out.display()));
                return Ok(());
            }
        }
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

        let fp = azm::fingerprint(&track)?;
        let out = self.write_out(&stick_p, &name, &rel, &track, &data, fp)?;
        let sha = match src_sha {
            Some(s) => Ok(s),
            None => sha256_file(&track), // Rifai: la copia di lavoro è lo stesso file
        };
        if let Err(e) = sha.and_then(|sha| self.archive_put(Some(&sha), fp, &data, &key, prof.desc)) {
            self.log(&trf!("archivio: {e:#}", "archive: {e:#}"));
        }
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

    /// Scrive il set sulla chiavetta (o sul suo specchio in modalità prova).
    fn write_out(&self, stick_p: &str, name: &str, rel: &str, track: &Path, data: &[u8], fp: u64) -> Result<PathBuf> {
        if !Path::new(stick_p).is_dir() {
            bail!(tr!("chiavetta scollegata", "stick disconnected"));
        }
        let root = self.target_root(stick_p, name);
        fs::create_dir_all(&root)?;
        if !self.cfg.real_mode() && !root.join(".mirror").exists() {
            fs::write(root.join(".mirror"), format!("{stick_p}\n"))?;
        }
        let _ = stick::cleanup_staging(&root);
        stick::write_set(&root, rel, track, data, fp)
    }

    // ------------------------------------------------------------ archivio degli stem
    // Ogni stems.azm fatto resta in <data>/archive/<impronta>.azm, indicizzato nella tabella
    // `archive` di queue.db. Una traccia con la stessa impronta (stesso file, anche su un'altra
    // chiavetta) riusa il set senza separare di nuovo. Rifai (force) salta l'archivio e lo aggiorna.

    fn archive_dir(&self) -> PathBuf {
        self.dir.join("archive")
    }

    /// Il set archiviato per il file con SHA-256 `sha` (e impronta del deck `fp`): (dati, motore,
    /// data). Cerca per SHA-256; i set caricati senza SHA-256 (fatti prima dell'archivio) si
    /// trovano per impronta e ricevono lo SHA-256 al primo uso. Il file deve esserci e il suo
    /// header deve portare la stessa impronta.
    pub fn archive_get(&self, sha: &str, fp: u64) -> Option<(Vec<u8>, String, String)> {
        let fpk = format!("{fp:016x}");
        let row = |sql: &str, k: &str| -> Option<(String, String, String)> {
            self.db.lock().unwrap().query_row(sql, [k], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok()
        };
        let (file, engine, created, legacy) =
            match row("SELECT file, engine, created FROM archive WHERE sha256=?", sha) {
                Some((f, e, c)) => (f, e, c, false),
                None => {
                    let (f, e, c) = row("SELECT file, engine, created FROM archive WHERE fp=? AND sha256 IS NULL", &fpk)?;
                    (f, e, c, true)
                }
            };
        let data = fs::read(self.archive_dir().join(&file)).ok()?;
        if azm_header_fp(&data) != Some(fp) {
            return None;
        }
        if legacy {
            let _ = self.db.lock().unwrap().execute("UPDATE archive SET sha256=? WHERE file=?", params![sha, file]);
        }
        Some((data, engine, created))
    }

    /// Archivia un set. `sha`: SHA-256 del file audio (None = sconosciuto, solo impronta del deck).
    pub fn archive_put(&self, sha: Option<&str>, fp: u64, data: &[u8], name: &str, engine: &str) -> Result<()> {
        let fpk = format!("{fp:016x}");
        let file = match sha {
            Some(s) => format!("{s}.azm"),
            None => format!("fp-{fpk}.azm"),
        };
        let dir = self.archive_dir();
        fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!("{file}.tmp"));
        fs::write(&tmp, data)?;
        fs::rename(&tmp, dir.join(&file))?;
        let (meta_engine, created) = azm_meta(data);
        let engine = if meta_engine.is_empty() { engine.to_owned() } else { meta_engine };
        let c = self.db.lock().unwrap();
        if let Some(s) = sha {
            // set precedenti dello stesso file (anche quelli senza SHA-256): sostituiti da questo
            let old: Vec<String> = c
                .prepare("SELECT file FROM archive WHERE ((fp=? AND sha256 IS NULL) OR sha256=?) AND file!=?")?
                .query_map(params![fpk, s, file], |r| r.get(0))?
                .flatten()
                .collect();
            for f in old {
                c.execute("DELETE FROM archive WHERE file=?", [&f])?;
                let _ = fs::remove_file(dir.join(&f));
            }
        }
        c.execute(
            "INSERT OR REPLACE INTO archive(file, sha256, fp, size, name, engine, created, kb, added) VALUES (?,?,?,?,?,?,?,?,?)",
            params![file, sha, fpk, data.len() as i64, name, engine, created, data.len() as f64 / 1024.0, now()],
        )?;
        Ok(())
    }

    /// Numero di set nell'archivio.
    pub fn archive_count(&self) -> i64 {
        self.db.lock().unwrap().query_row("SELECT count(*) FROM archive", [], |r| r.get(0)).unwrap_or(0)
    }

    /// Prima apertura: mette nell'archivio i set già fatti in modalità prova
    /// (`<data>/test-sticks/*/STEMS/*/stems.azm`). Una volta sola (file `archive/.seeded`).
    fn archive_seed(&self) {
        let mark = self.archive_dir().join(".seeded");
        if mark.exists() {
            return;
        }
        let mut added = 0;
        for stick in fs::read_dir(self.dir.join("test-sticks")).into_iter().flatten().flatten() {
            let Some(stems) = crate::library::stems_dir(&stick.path()) else { continue };
            for set in fs::read_dir(stems).into_iter().flatten().flatten() {
                let Ok(data) = fs::read(set.path().join(stick::AZM_NAME)) else { continue };
                let Some(fp) = azm_header_fp(&data) else { continue };
                let known: bool = self
                    .db
                    .lock()
                    .unwrap()
                    .query_row("SELECT count(*) FROM archive WHERE fp=?", [format!("{fp:016x}")], |r| r.get::<_, i64>(0))
                    .map(|n| n > 0)
                    .unwrap_or(false);
                if known {
                    continue;
                }
                let name = set.file_name().to_string_lossy().into_owned();
                if self.archive_put(None, fp, &data, &name, "").is_ok() {
                    added += 1;
                }
            }
        }
        let _ = fs::create_dir_all(self.archive_dir()).and_then(|_| fs::write(&mark, b""));
        self.log(&trf!("archivio: aggiunti {added} set già fatti (totale {})", "archive: added {added} existing sets (total {})", self.archive_count()));
    }
}

pub fn estimate_kb(length_s: impl Iterator<Item = f64>) -> f64 {
    length_s.map(|l| l.max(0.0)).sum::<f64>() / 60.0 * KB_PER_MIN
}

#[cfg(test)]
mod archive_tests {
    use super::*;

    fn fake_azm(fp: u64, tag: u8) -> Vec<u8> {
        let mut d = vec![0u8; 80];
        d[..8].copy_from_slice(b"AZMASK\0\x01");
        d[32..40].copy_from_slice(&fp.to_le_bytes());
        d[79] = tag;
        d
    }

    #[test]
    fn sha_fp_and_legacy_sets() {
        let dir = crate::config::project_dir().join("target/test-tmp").join(format!("archive-{}", crate::rand_hex(4)));
        fs::create_dir_all(dir.join("logs")).unwrap();
        let q = Queue::open(Config::new(Some(&dir))).unwrap();
        // SHA-256 of "abc"
        fs::write(dir.join("abc"), b"abc").unwrap();
        assert_eq!(sha256_file(&dir.join("abc")).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");

        // a set loaded without SHA-256 is found by fingerprint once, then gets the SHA
        q.archive_put(None, 7, &fake_azm(7, 1), "old", "fast").unwrap();
        assert_eq!(q.archive_get("aa", 7).unwrap().0, fake_azm(7, 1));
        assert!(q.archive_get("bb", 7).is_none(), "same fingerprint, other file: no match once the SHA is known");
        assert!(q.archive_get("aa", 8).is_none(), "header fingerprint must match");

        // a new set for the same file replaces it
        q.archive_put(Some("aa"), 7, &fake_azm(7, 2), "new", "quality").unwrap();
        assert_eq!(q.archive_get("aa", 7).unwrap().0, fake_azm(7, 2));
        assert_eq!(q.archive_count(), 1);
        assert!(!dir.join("archive/fp-0000000000000007.azm").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
