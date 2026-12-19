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
 kb REAL, added REAL, keep INTEGER DEFAULT 0);
CREATE INDEX IF NOT EXISTS archive_fp ON archive(fp);
CREATE INDEX IF NOT EXISTS jobs_track ON jobs(stick, track_rel);
CREATE TABLE IF NOT EXISTS archive_link(
 file TEXT, stick TEXT, track_rel TEXT, size INTEGER, misses INTEGER DEFAULT 0, PRIMARY KEY(file, stick));
CREATE TABLE IF NOT EXISTS archive_stick(stick TEXT PRIMARY KEY, name TEXT, visits INTEGER, last REAL)";

/// Collegamenti di fila in cui una canzone manca da una chiavetta che l'aveva: raggiunto su
/// tutte le chiavette che l'hanno avuta, il set viene proposto per l'eliminazione (pagina Archivio).
pub const ARCHIVE_MISSES: i64 = 5;

/// Oltre questa durata la traccia non si separa: un mix di 99 min faceva morire il figlio (RAM).
pub const MAX_TRACK_S: usize = 20 * 60;

/// Traccia saltata di proposito (stato `skipped`, non errore).
#[derive(Debug)]
pub struct Skipped(pub String);
impl std::fmt::Display for Skipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Skipped {}

/// Identità di una chiavetta: l'UUID del volume (due chiavette possono avere lo stesso nome),
/// altrimenti il nome. Messa in cache per percorso di montaggio.
pub fn stick_id(root: &Path) -> String {
    static CACHE: std::sync::LazyLock<Mutex<std::collections::HashMap<PathBuf, String>>> =
        std::sync::LazyLock::new(Default::default);
    if let Some(v) = CACHE.lock().unwrap().get(root) {
        return v.clone();
    }
    use std::os::unix::fs::MetadataExt;
    let dev = |p: &Path| fs::metadata(p).map(|m| m.dev()).ok();
    let mount_point = root.parent().is_some_and(|up| dev(root).is_some() && dev(root) != dev(up));
    let uuid = (!mount_point).then_some(None).unwrap_or_else(|| std::process::Command::new("/usr/sbin/diskutil")
        .arg("info")
        .arg(root)
        .output()
        .ok()
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .find_map(|l| l.trim().strip_prefix("Volume UUID:").map(|u| u.trim().to_owned()))
        })
        .filter(|u| !u.is_empty()));
    let id = match uuid {
        Some(u) => format!("uuid:{u}"),
        None => format!("name:{}", root.file_name().unwrap_or_default().to_string_lossy()),
    };
    CACHE.lock().unwrap().insert(root.to_path_buf(), id.clone());
    id
}

/// Una traccia della libreria di una chiavetta, per [`Queue::archive_visit`].
/// Un set proposto per l'eliminazione: canzone assente da tutte le chiavette che l'hanno avuta.
#[derive(Debug, Clone)]
pub struct UnusedSet {
    pub file: String,
    pub name: String,
    pub kb: f64,
    /// nomi delle chiavette che l'hanno avuta
    pub sticks: String,
}

pub struct SeenTrack {
    /// relativo alla chiavetta, con o senza `/` iniziale
    pub rel: String,
    pub size: i64,
    /// cartella di stem della traccia (se il nome può averne)
    pub folder: Option<String>,
}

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
/// Stesso modello di FAST, ma la rete gira sul Neural Engine (GPU libera).
pub const NEURAL: Profile = Profile { engine: "neural_engine", desc: "htdemucs (Neural Engine)", model: azsep::child::MODEL_NEURAL };
pub const QUALITY: Profile = Profile { engine: "stemd_quality", desc: "stemd BS-RoFormer (quality)", model: azsep::child::MODEL_QUALITY };

/// Velocità della coda da (ora di fine, durata) delle ultime tracce, la più recente per prima. Salta gli
/// intervalli che contengono una pausa (più lenti del tempo reale) e le tracce prese dall'archivio.
fn speed_of(done: &[(f64, f64)]) -> Option<f64> {
    let (audio, secs) = done
        .windows(2)
        .map(|w| (w[0].1, w[0].0 - w[1].0))
        .filter(|(d, t)| *t > 0.0 && *d / *t > 1.0 && *d / *t < 60.0)
        .fold((0.0, 0.0), |a, x| (a.0 + x.0, a.1 + x.1));
    (secs > 0.0).then(|| audio / secs)
}

/// Profilo scelto nelle impostazioni (`profile`: "fast" | "neural" | "quality").
pub fn profile(cfg: &Config) -> &'static Profile {
    match cfg.get_str("profile").as_str() {
        "quality" => &QUALITY,
        "neural" => &NEURAL,
        _ => &FAST,
    }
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

/// Finché esiste, macOS non frena l'app in secondo piano (App Nap: 16 s invece di 4 per
/// comprimere e scrivere una traccia). Il Mac può comunque andare in stop come prima.
struct Awake(objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_foundation::NSObjectProtocol>>);

impl Awake {
    fn begin() -> Self {
        use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
        Self(NSProcessInfo::processInfo().beginActivityWithOptions_reason(
            NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
            &NSString::from_str("AZ Stem queue"),
        ))
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        // SAFETY: il token viene da beginActivity e si chiude una volta sola.
        unsafe { objc2_foundation::NSProcessInfo::processInfo().endActivity(&self.0) }
    }
}

/// Traccia separata, da comprimere e scrivere.
struct Ready {
    track: PathBuf,
    deck: Vec<f32>,
    sep: azsep::Separated,
    sha: Option<String>,
    prof: &'static Profile,
    t0: Instant,
    sep_s: f64,
}

/// Compressione e scrittura in corso, mentre la GPU separa la traccia dopo. Mai più di una.
struct Saving {
    job: Map<String, Value>,
    sha: Option<String>,
    thread: std::thread::JoinHandle<()>,
}

/// Oltre questa durata si salva prima di separare la prossima: gli stem in RAM sono
/// ~85 MB al minuto e il Mac ha 8 GB.
const MAX_OVERLAP_S: usize = 10 * 60;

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
        let has_keep = c
            .prepare("PRAGMA table_info(archive)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .flatten()
            .any(|n| n == "keep");
        if !has_keep {
            c.execute_batch("ALTER TABLE archive ADD COLUMN keep INTEGER DEFAULT 0")?;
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
            // una sola transazione: un commit per traccia bloccava la finestra ~5 s con 5000 tracce
            let mut c = self.db.lock().unwrap();
            let c = c.transaction()?;
            for tr in tracks {
                let exists: bool = c
                    .prepare_cached("SELECT 1 FROM jobs WHERE stick=? AND track_rel=? AND state NOT IN ('done','error','skipped')")?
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
            c.commit()?;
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

    /// Per la vista: in corso, errori, prossimi in coda (in ordine di lavoro), poi le ultime fatte.
    /// Con migliaia di tracce in coda le ultime aggiunte non nascondono più quella in corso.
    pub fn list(&self) -> Result<Vec<Map<String, Value>>> {
        self.rows(
            "SELECT * FROM jobs ORDER BY CASE state WHEN 'working' THEN 0 WHEN 'waiting' THEN 1 WHEN 'error' THEN 2
             WHEN 'queued' THEN 3 ELSE 4 END, CASE WHEN state IN ('done', 'skipped') THEN -updated ELSE id END LIMIT 500",
            [],
        )
    }

    /// Lavori per stato (tutta la coda, non solo la lista) e ora dell'ultimo per stato.
    pub fn counts(&self) -> std::collections::HashMap<String, (usize, f64)> {
        let c = self.db.lock().unwrap();
        let Ok(mut st) = c.prepare("SELECT state, count(*), coalesce(max(updated), 0) FROM jobs GROUP BY state") else {
            return Default::default();
        };
        st.query_map([], |r| Ok((r.get::<_, String>(0)?, (r.get::<_, i64>(1)? as usize, r.get::<_, f64>(2)?))))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    /// Stima per la coda: (secondi di audio da fare, velocità misurata sulle ultime tracce fatte con
    /// il motore attuale, in multipli del tempo reale; `None` se non ce ne sono).
    pub fn forecast(&self) -> (f64, Option<f64>) {
        let c = self.db.lock().unwrap();
        let todo = c
            .query_row("SELECT coalesce(sum(duration), 0) FROM jobs WHERE state IN ('queued','waiting','working')", [], |r| r.get(0))
            .unwrap_or(0.0);
        let recent = || -> rusqlite::Result<Vec<(f64, f64)>> {
            c.prepare("SELECT updated, duration FROM jobs WHERE state='done' AND engine=? ORDER BY updated DESC LIMIT 12")?
                .query_map([profile(&self.cfg).engine], |r| Ok((r.get(0)?, r.get::<_, Option<f64>>(1)?.unwrap_or(0.0))))?
                .collect()
        };
        (todo, speed_of(&recent().unwrap_or_default()))
    }

    pub fn ids_in(&self, state: &str) -> Vec<i64> {
        let c = self.db.lock().unwrap();
        let Ok(mut st) = c.prepare("SELECT id FROM jobs WHERE state=?") else { return Vec::new() };
        st.query_map([state], |r| r.get(0)).map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    pub fn retry(&self, ids: &[i64]) -> Result<()> {
        let mut c = self.db.lock().unwrap();
        let c = c.transaction()?;
        for id in ids {
            c.execute("UPDATE jobs SET state='queued', message='', updated=? WHERE id=?", params![now(), id])?;
        }
        Ok(c.commit()?)
    }

    pub fn remove(&self, ids: &[i64]) -> Result<()> {
        let mut c = self.db.lock().unwrap();
        let c = c.transaction()?;
        for id in ids {
            c.execute("DELETE FROM jobs WHERE id=? AND state!='working'", params![id])?;
        }
        Ok(c.commit()?)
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
        worker.cache = Some(self.dir.join("coreml")); // accanto ai dati dell'app, non sul disco interno
        let mut idle_since = Instant::now();
        let mut saving = None;
        let mut awake = None;
        while !self.stop.load(Ordering::SeqCst) {
            if is_paused() {
                self.wait_saved(&mut saving);
                awake = None;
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
            match self.step(&mut worker, &mut saving, &mut awake) {
                Ok(true) => idle_since = Instant::now(),
                Ok(false) => {
                    self.wait_saved(&mut saving);
                    awake = None;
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
        self.wait_saved(&mut saving);
    }

    fn wait_saved(&self, saving: &mut Option<Saving>) {
        if let Some(s) = saving.take()
            && s.thread.join().is_err()
        {
            let _ = self.settle(&s.job, Err(anyhow::anyhow!("panic")));
        }
    }

    /// Una traccia. Ritorna true se ha lavorato.
    fn step(&self, worker: &mut azsep::Worker, saving: &mut Option<Saving>, awake: &mut Option<Awake>) -> Result<bool> {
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
        // riletto a ogni traccia: l'opzione vale dalla prossima
        if self.cfg.load().get("full_speed").and_then(Value::as_bool).unwrap_or(true) {
            awake.get_or_insert_with(Awake::begin);
        } else {
            *awake = None;
        }
        let id = job.get("id").and_then(Value::as_i64).unwrap_or(0);
        self.set(id, &[("state", "working".into()), ("message", tr!("lettura dalla chiavetta; se macOS chiede il permesso, premi Consenti", "reading from the stick; if macOS asks for permission, press Allow").into())])?;
        match self.separate(job, worker, saving) {
            Ok(None) => {} // dall'archivio
            Ok(Some(ready)) => {
                self.wait_saved(saving);
                let long = ready.sep.frames > MAX_OVERLAP_S * 44_100;
                let (q, j, sha) = (self.clone(), job.clone(), ready.sha.clone());
                let thread = std::thread::Builder::new().name("save".into()).spawn(move || {
                    let res = q.save(&j, ready);
                    if let Err(e) = q.settle(&j, res) {
                        q.log(&trf!("ERRORE worker: {e:#}", "worker ERROR: {e:#}"));
                    }
                })?;
                *saving = Some(Saving { job: job.clone(), sha, thread });
                if long {
                    self.wait_saved(saving);
                }
            }
            Err(e) => self.settle(job, Err(e))?,
        }
        Ok(true)
    }

    /// Stato finale di un job non riuscito (niente da fare se è riuscito).
    fn settle(&self, job: &Map<String, Value>, res: Result<()>) -> Result<()> {
        let s = |r: &Map<String, Value>, k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        let id = job.get("id").and_then(Value::as_i64).unwrap_or(0);
        if let Err(e) = res {
            let stick = s(job, "stick");
            if e.is::<azsep::Cancelled>() || is_paused() {
                self.set(id, &[("state", "queued".into()), ("message", tr!("fermata (Stop): riparte con Continua", "stopped (Stop): resumes with Continue").into())])?;
                self.log(&trf!("job {id} {}: fermata dall'utente", "job {id} {}: stopped by the user", s(job, "key")));
            } else if let Some(Skipped(why)) = e.downcast_ref::<Skipped>() {
                self.set(id, &[("state", "skipped".into()), ("message", why.clone().into())])?;
                self.log(&trf!("job {id} {}: saltata, {why}", "job {id} {}: skipped, {why}", s(job, "key")));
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
        Ok(())
    }

    /// Copia, decodifica e separa. `None`: il set era già nell'archivio ed è stato scritto.
    fn separate(&self, job: &Map<String, Value>, worker: &mut azsep::Worker, saving: &mut Option<Saving>) -> Result<Option<Ready>> {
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
            // stesso file della traccia che si sta salvando: fra poco è nell'archivio
            if saving.as_ref().is_some_and(|p| p.sha.as_ref() == Some(&sha)) {
                self.wait_saved(saving);
            }
            if let Some((data, engine, created)) = self.archive_get(&sha, fp) {
                self.wait_saved(saving); // una scrittura alla volta: write_out pulisce le cartelle provvisorie
                let out = self.write_out(&stick_p, &name, &rel, &src, &data, fp)?;
                self.archive_link_job(&sha, &stick_p, &rel, &src);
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
                return Ok(None);
            }
        }
        let too_long = |secs: f64| {
            anyhow::Error::new(Skipped(trf!(
                "troppo lunga ({:.0} min, massimo {} min)",
                "too long ({:.0} min, max {} min)",
                secs / 60.0,
                MAX_TRACK_S / 60
            )))
        };
        let dur = job.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
        if dur > MAX_TRACK_S as f64 {
            return Err(too_long(dur));
        }
        let track = self.copy_track(id, &stick_p, &rel)?;
        let deck = azsep::deck_decode(&track, Some(44_100))?;
        let n = deck.len() / 2;
        if n > MAX_TRACK_S * 44_100 {
            return Err(too_long(n as f64 / 44_100.0)); // durata nel DB di rekordbox sbagliata
        }
        self.set(id, &[("message", trf!("separazione con {}", "separating with {}", prof.desc).into())])?;
        let t1 = Instant::now();
        let sep = worker.separate(&deck)?;
        let sep_s = t1.elapsed().as_secs_f64();
        Ok(Some(Ready { track, deck, sep, sha: src_sha, prof, t0, sep_s }))
    }

    /// Comprime in stems.azm, scrive il set e lo mette nell'archivio.
    fn save(&self, job: &Map<String, Value>, r: Ready) -> Result<()> {
        let s = |k: &str| job.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        let id = job.get("id").and_then(Value::as_i64).unwrap_or(0);
        let (stick_p, rel, key, name) = (s("stick"), s("track_rel"), s("key"), s("stick_name"));
        let Ready { track, deck, sep, sha: src_sha, prof, t0, sep_s } = r;
        let n = deck.len() / 2;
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
        if let Err(e) = sha.and_then(|sha| {
            self.archive_put(Some(&sha), fp, &data, &key, prof.desc)?;
            self.archive_link_job(&sha, &stick_p, &rel, &track);
            Ok(())
        }) {
            self.log(&trf!("archivio: {e:#}", "archive: {e:#}"));
        }
        let _ = fs::remove_dir_all(self.tmp(id));

        let dur = n as f64 / 44_100.0;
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

    /// La traccia `rel` della chiavetta `stick_p` usa il set archiviato con SHA-256 `sha`.
    fn archive_link_job(&self, sha: &str, stick_p: &str, rel: &str, track: &Path) {
        let size = fs::metadata(track).map(|m| m.len() as i64).unwrap_or(0);
        let sid = stick_id(Path::new(stick_p));
        let c = self.db.lock().unwrap();
        let _ = c.execute(
            "INSERT OR REPLACE INTO archive_link(file, stick, track_rel, size, misses)
             SELECT file, ?, ?, ?, 0 FROM archive WHERE sha256=?",
            params![sid, rel.trim_start_matches('/'), size, sha],
        );
    }

    /// Un collegamento della chiavetta `root` (da chiamare una volta per collegamento, con la sua
    /// libreria). Collega all'archivio le tracce che hanno già un set sulla chiavetta o nel suo
    /// specchio di prova `mirror` (impronta da source.json) e segna presenti/assenti le tracce già
    /// collegate. Non cancella niente: i set assenti da [`ARCHIVE_MISSES`] collegamenti di fila su
    /// tutte le chiavette che li hanno avuti vanno in [`Queue::archive_unused`], e l'utente decide.
    /// Ritorna (collegati ora, set proposti per l'eliminazione).
    pub fn archive_visit(&self, root: &Path, mirror: &Path, tracks: &[SeenTrack]) -> Result<(usize, usize)> {
        let sid = stick_id(root);
        let name = root.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let norm = |r: &str| r.trim_start_matches('/').to_owned();
        // solo il percorso: fileSize nel DB di rekordbox può restare vecchio dopo una modifica ai tag
        let present: std::collections::HashSet<String> = tracks.iter().map(|t| norm(&t.rel)).collect();
        let (found, _) = self.archive_import(root, mirror, tracks);
        let mut c = self.db.lock().unwrap();
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO archive_stick(stick, name, visits, last) VALUES (?, ?, 1, ?)
             ON CONFLICT(stick) DO UPDATE SET name=excluded.name, visits=visits+1, last=excluded.last",
            params![sid, name, now()],
        )?;
        // presenti / assenti fra le tracce già collegate a questa chiavetta
        let links: Vec<(String, String, i64)> = tx
            .prepare("SELECT file, track_rel, size FROM archive_link WHERE stick=?")?
            .query_map([&sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .flatten()
            .collect();
        for (file, rel, _) in &links {
            let here = present.contains(rel);
            tx.execute(
                if here { "UPDATE archive_link SET misses=0 WHERE file=? AND stick=?" } else { "UPDATE archive_link SET misses=misses+1 WHERE file=? AND stick=?" },
                params![file, sid],
            )?;
        }
        let mut linked = 0;
        for (fp, rel, size) in &found {
            linked += tx.execute(
                "INSERT OR REPLACE INTO archive_link(file, stick, track_rel, size, misses)
                 SELECT file, ?, ?, ?, 0 FROM archive WHERE fp=?",
                params![sid, rel, size, fp],
            )?;
        }
        tx.commit()?;
        drop(c);
        Ok((linked, self.archive_unused().len()))
    }

    /// Set già sulla chiavetta `root` o nel suo specchio `mirror` (impronta da source.json, che deve
    /// corrispondere al percorso della traccia nella libreria; la dimensione no, perché fileSize nel
    /// DB di rekordbox può restare vecchio dopo una modifica ai tag). Quelli della chiavetta
    /// che l'archivio non ha vengono copiati nell'archivio (senza SHA-256: lo ricevono al primo
    /// riuso). Ritorna (impronta, percorso, dimensione) dei set trovati e quanti ne ha importati.
    pub fn archive_import(&self, root: &Path, mirror: &Path, tracks: &[SeenTrack]) -> (Vec<(String, String, i64)>, usize) {
        let norm = |r: &str| r.trim_start_matches('/').to_owned();
        let mut found: Vec<(String, String, i64)> = Vec::new(); // (fp, rel, size)
        let mut imported = 0;
        for t in tracks {
            let Some(folder) = &t.folder else { continue };
            for base in [root, mirror] {
                let Some(stems) = crate::library::stems_dir(base) else { continue };
                let Ok(b) = fs::read(stems.join(folder).join("source.json")) else { continue };
                let Ok(v) = serde_json::from_slice::<Value>(&b) else { continue };
                let file = v.get("file").and_then(Value::as_str).unwrap_or("");
                let size = v.get("size").and_then(Value::as_i64).unwrap_or(-1);
                let fp = v.get("fp").and_then(Value::as_str).and_then(|s| s.strip_prefix("fnv1a64:"));
                if let Some(fp) = fp
                    && norm(file) == norm(&t.rel)
                {
                    let known: bool = self
                        .db
                        .lock()
                        .unwrap()
                        .query_row("SELECT count(*) FROM archive WHERE fp=?", [fp], |r| r.get::<_, i64>(0))
                        .map(|n| n > 0)
                        .unwrap_or(true);
                    if !known
                        && let Ok(data) = fs::read(stems.join(folder).join(stick::AZM_NAME))
                        && azm_header_fp(&data).map(|h| format!("{h:016x}")).as_deref() == Some(fp)
                        && self.archive_put(None, u64::from_str_radix(fp, 16).unwrap_or(0), &data, folder, "").is_ok()
                    {
                        imported += 1;
                    }
                    found.push((fp.to_owned(), norm(&t.rel), size));
                    break;
                }
            }
        }
        if imported > 0 {
            self.log(&trf!(
                "archivio: importati {imported} set già fatti da {}",
                "archive: imported {imported} existing sets from {}",
                root.display()
            ));
        }
        (found, imported)
    }

    /// Importa nell'archivio i set già sulla chiavetta e li collega a lei, senza contare un
    /// collegamento (riga di comando `archive-import`). Ritorna (importati, collegati).
    pub fn archive_import_stick(&self, root: &Path, mirror: &Path, tracks: &[SeenTrack]) -> Result<(usize, usize)> {
        let sid = stick_id(root);
        let (found, imported) = self.archive_import(root, mirror, tracks);
        let name = root.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let mut c = self.db.lock().unwrap();
        let tx = c.transaction()?;
        tx.execute(
            "INSERT INTO archive_stick(stick, name, visits, last) VALUES (?, ?, 0, ?) ON CONFLICT(stick) DO UPDATE SET name=excluded.name",
            params![sid, name, now()],
        )?;
        let mut linked = 0;
        for (fp, rel, size) in &found {
            linked += tx.execute(
                "INSERT OR REPLACE INTO archive_link(file, stick, track_rel, size, misses)
                 SELECT file, ?, ?, ?, 0 FROM archive WHERE fp=?",
                params![sid, rel, size, fp],
            )?;
        }
        tx.commit()?;
        Ok((imported, linked))
    }

    /// Set proposti per l'eliminazione (non tenuti dall'utente), dal più grande.
    pub fn archive_unused(&self) -> Vec<UnusedSet> {
        let c = self.db.lock().unwrap();
        let Ok(mut st) = c.prepare(
            "SELECT a.file, a.name, a.kb, group_concat(DISTINCT coalesce(s.name, l.stick))
             FROM archive a JOIN archive_link l ON l.file = a.file LEFT JOIN archive_stick s ON s.stick = l.stick
             WHERE coalesce(a.keep, 0) = 0 GROUP BY a.file HAVING min(l.misses) >= ? ORDER BY a.kb DESC",
        ) else {
            return Vec::new();
        };
        st.query_map([ARCHIVE_MISSES], |r| {
            Ok(UnusedSet { file: r.get(0)?, name: r.get(1)?, kb: r.get(2)?, sticks: r.get::<_, Option<String>>(3)?.unwrap_or_default() })
        })
        .map(|it| it.flatten().collect())
        .unwrap_or_default()
    }

    /// Elimina dall'archivio i set `files` (scelta dell'utente).
    pub fn archive_remove(&self, files: &[String]) -> Result<usize> {
        let mut c = self.db.lock().unwrap();
        let tx = c.transaction()?;
        for f in files {
            tx.execute("DELETE FROM archive_link WHERE file=?", [f])?;
            tx.execute("DELETE FROM archive WHERE file=?", [f])?;
        }
        tx.commit()?;
        drop(c);
        for f in files {
            let _ = fs::remove_file(self.archive_dir().join(f));
        }
        self.log(&trf!("archivio: eliminati {} set non più usati", "archive: deleted {} sets no longer used", files.len()));
        Ok(files.len())
    }

    /// Tiene i set `files`: non vengono più proposti per l'eliminazione.
    pub fn archive_keep(&self, files: &[String]) -> Result<()> {
        let c = self.db.lock().unwrap();
        for f in files {
            c.execute("UPDATE archive SET keep=1 WHERE file=?", [f])?;
        }
        Ok(())
    }

    /// Set e KB nell'archivio.
    pub fn archive_size(&self) -> (i64, f64) {
        self.db
            .lock()
            .unwrap()
            .query_row("SELECT count(*), coalesce(sum(kb), 0) FROM archive", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap_or((0, 0.0))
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
    fn queue_speed_skips_pauses_and_archive() {
        // 200 s in 20 s; poi una pausa di un'ora; poi una traccia dall'archivio (0,1 s); poi 100 s in 10 s
        let done = [(5000.0, 200.0), (4980.0, 180.0), (1380.0, 300.0), (1379.9, 100.0), (1369.9, 50.0)];
        assert!((super::speed_of(&done).unwrap() - 10.0).abs() < 1e-6);
        assert_eq!(super::speed_of(&done[..1]), None);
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

#[cfg(test)]
mod visit_tests {
    use super::*;

    fn fake_azm(fp: u64) -> Vec<u8> {
        let mut d = vec![0u8; 80];
        d[..8].copy_from_slice(b"AZMASK\0\x01");
        d[32..40].copy_from_slice(&fp.to_le_bytes());
        d
    }

    fn stick_with_set(root: &Path, folder: &str, rel: &str, size: i64, fp: u64) {
        let d = root.join("STEMS").join(folder);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("source.json"), format!(r#"{{"file": "{rel}", "size": {size}, "mtime": 0, "fp": "fnv1a64:{fp:016x}"}}"#)).unwrap();
    }

    #[test]
    fn proposed_only_when_missing_from_every_stick() {
        let dir = crate::config::project_dir().join("target/test-tmp").join(format!("visit-{}", crate::rand_hex(4)));
        fs::create_dir_all(dir.join("logs")).unwrap();
        let q = Queue::open(Config::new(Some(&dir))).unwrap();
        let (a, b) = (dir.join("STICK_A"), dir.join("STICK_B"));
        q.archive_put(Some("s1"), 1, &fake_azm(1), "song1", "fast").unwrap();
        q.archive_put(Some("s2"), 2, &fake_azm(2), "song2", "fast").unwrap();
        // song1 on both sticks, song2 only on A
        stick_with_set(&a, "song1", "Contents/song1.mp3", 100, 1);
        stick_with_set(&a, "song2", "Contents/song2.mp3", 200, 2);
        stick_with_set(&b, "song1", "Contents/song1.mp3", 100, 1);
        let t = |rel: &str, size: i64, folder: &str| SeenTrack { rel: format!("/{rel}"), size, folder: Some(folder.into()) };
        assert_eq!(q.archive_visit(&a, &a, &[t("Contents/song1.mp3", 100, "song1"), t("Contents/song2.mp3", 200, "song2")]).unwrap(), (2, 0));
        assert_eq!(q.archive_visit(&b, &b, &[t("Contents/song1.mp3", 100, "song1")]).unwrap(), (1, 0));
        // both songs deleted from A; B still has song1: only song2 is proposed, nothing is deleted
        for k in 1..=ARCHIVE_MISSES {
            let (_, unused) = q.archive_visit(&a, &a, &[]).unwrap();
            assert_eq!(unused, usize::from(k == ARCHIVE_MISSES), "visit {k}");
        }
        let un = q.archive_unused();
        assert_eq!(un.len(), 1);
        assert_eq!(un[0].name, "song2");
        assert_eq!(un[0].sticks, "STICK_A");
        assert!(q.archive_get("s2", 2).is_some(), "proposed, not deleted");
        // B loses song1 too; the user keeps it and deletes song2
        for _ in 0..ARCHIVE_MISSES {
            q.archive_visit(&b, &b, &[]).unwrap();
        }
        assert_eq!(q.archive_unused().len(), 2);
        q.archive_keep(&["s1.azm".into()]).unwrap();
        q.archive_remove(&["s2.azm".into()]).unwrap();
        assert!(q.archive_unused().is_empty());
        assert!(q.archive_get("s1", 1).is_some());
        assert!(q.archive_get("s2", 2).is_none());
        assert!(!dir.join("archive/s2.azm").exists());
        assert_eq!(q.archive_size().0, 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn imports_sets_already_on_the_stick() {
        let dir = crate::config::project_dir().join("target/test-tmp").join(format!("import-{}", crate::rand_hex(4)));
        fs::create_dir_all(dir.join("logs")).unwrap();
        let q = Queue::open(Config::new(Some(&dir))).unwrap();
        let a = dir.join("STICK_A");
        stick_with_set(&a, "song1", "Contents/song1.mp3", 100, 1);
        stick_with_set(&a, "song2", "Contents/song2.mp3", 200, 2);
        fs::write(a.join("STEMS/song1").join(stick::AZM_NAME), fake_azm(1)).unwrap();
        fs::write(a.join("STEMS/song2").join(stick::AZM_NAME), fake_azm(9)).unwrap(); // header does not match
        let t = |rel: &str, size: i64, folder: &str| SeenTrack { rel: format!("/{rel}"), size, folder: Some(folder.into()) };
        let tracks = [t("Contents/song1.mp3", 306, "song1") /* stale fileSize in the DB */, t("Contents/song2.mp3", 200, "song2")];
        assert_eq!(q.archive_import_stick(&a, &a, &tracks).unwrap(), (1, 1));
        assert_eq!(q.archive_count(), 1);
        assert_eq!(q.archive_import_stick(&a, &a, &tracks).unwrap(), (0, 1), "already archived");
        let unused = q.archive_visit(&a, &a, &tracks).unwrap().1;
        assert_eq!(unused, 0);
        fs::remove_dir_all(&dir).unwrap();
    }
}

