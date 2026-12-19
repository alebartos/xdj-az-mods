//! Lato app del processo figlio: avvio, richieste, riprova, riciclo.
//!
//! Regole riportate dall'app Python (stemapp/demucs_worker.py):
//! - qualsiasi errore o mancata risposta → il figlio viene ucciso e ne parte uno nuovo
//!   (nuovo contesto Metal), poi si riprova la traccia (default 3 tentativi);
//! - figlio riciclato ogni [`RECYCLE`] tracce;
//! - timeout per traccia (default 900 s).

use std::io::{BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::child::CHILD_ARG;
use crate::proto::{self, BLOCK, ERR, OK, QUIT, READY, REQUEST};

pub const RECYCLE: usize = 25;

/// Errore restituito quando la separazione è stata fermata dall'utente.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(azm::tr!("fermata dall'utente", "stopped by the user"))
    }
}

impl std::error::Error for Cancelled {}

/// Stem di una traccia, interleaved stereo, nell'ordine [`proto::ROLES`].
pub struct Separated {
    pub frames: usize,
    pub stems: [Vec<f32>; 4],
    /// Secondi di separazione misurati nel figlio.
    pub secs: f64,
    /// Picco di memoria MLX nel figlio, in byte.
    pub mlx_peak: u64,
}

impl Separated {
    pub fn stem(&self, role: &str) -> Option<&[f32]> {
        proto::ROLES
            .iter()
            .position(|r| *r == role)
            .map(|i| self.stems[i].as_slice())
    }
}

enum Msg {
    Ready,
    Done(Separated),
    Failed(String),
    Gone(String),
}

struct Proc {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    rx: Receiver<Msg>,
    /// Ultima riga scritta dal figlio su stderr: spesso è la causa vera di un errore.
    last_err: Arc<Mutex<String>>,
}

impl Proc {
    fn explain(&self, e: String) -> String {
        // lascia al thread di stderr il tempo di leggere le ultime righe
        std::thread::sleep(Duration::from_millis(100));
        let last = self.last_err.lock().map(|s| s.clone()).unwrap_or_default();
        if last.is_empty() { e } else { format!("{e}: {last}") }
    }
}

pub struct Worker {
    pub models: PathBuf,
    pub model: String,
    pub timeout: Duration,
    pub load_timeout: Duration,
    pub tries: usize,
    pub recycle: usize,
    /// Se diventa true, la separazione in corso viene interrotta (figlio chiuso) con [`Cancelled`].
    pub cancel: Option<Arc<AtomicBool>>,
    /// Cartella dove Core ML tiene il modello preparato per il chip (il primo avvio dura ~30 s,
    /// i successivi meno di 1 s). `None` = ~/Library/Caches, sul disco interno.
    pub cache: Option<PathBuf>,
    proc: Option<Proc>,
    count: usize,
    fault: Option<String>,
    log: Arc<dyn Fn(&str) + Send + Sync>,
}

fn reader(stdout: std::process::ChildStdout, tx: std::sync::mpsc::Sender<Msg>) {
    let mut r = BufReader::with_capacity(1 << 20, stdout);
    let mut stems: [Vec<f32>; 4] = Default::default();
    loop {
        let msg = (|| -> std::io::Result<Msg> {
            let mut tag = proto::read_tag(&mut r)?;
            while &tag == BLOCK {
                let total = proto::read_u64(&mut r)?.min(proto::MAX_FRAMES) as usize;
                let len = proto::read_u64(&mut r)?.min(proto::MAX_FRAMES) as usize;
                for s in &mut stems {
                    if s.is_empty() {
                        s.reserve_exact(total * 2);
                    }
                    s.extend(proto::read_f32s(&mut r, len * 2)?);
                }
                tag = proto::read_tag(&mut r)?;
            }
            Ok(if &tag == READY {
                Msg::Ready
            } else if &tag == OK {
                let frames = proto::read_u64(&mut r)? as usize;
                let secs = proto::read_f64(&mut r)?;
                let mlx_peak = proto::read_u64(&mut r)?;
                let stems = std::mem::take(&mut stems);
                Msg::Done(Separated { frames, stems, secs, mlx_peak })
            } else if &tag == ERR {
                stems = Default::default();
                let n = proto::read_u32(&mut r)? as usize;
                let mut b = vec![0u8; n];
                std::io::Read::read_exact(&mut r, &mut b)?;
                Msg::Failed(String::from_utf8_lossy(&b).into_owned())
            } else {
                Msg::Gone(azm::trf!("risposta sconosciuta {tag:?}", "unknown reply {tag:?}"))
            })
        })();
        match msg {
            Ok(m) => {
                if tx.send(m).is_err() {
                    return;
                }
            }
            Err(e) => {
                let _ = tx.send(Msg::Gone(azm::trf!("processo di separazione terminato ({e})", "separation process ended ({e})")));
                return;
            }
        }
    }
}

impl Worker {
    pub fn new(models: impl Into<PathBuf>, log: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self {
            models: models.into(),
            model: "htdemucs".into(),
            timeout: Duration::from_secs(900),
            load_timeout: Duration::from_secs(300),
            tries: 3,
            recycle: RECYCLE,
            cancel: None,
            cache: None,
            proc: None,
            count: 0,
            fault: None,
            log: Arc::new(log),
        }
    }

    /// Solo per i test: il prossimo figlio avviato fallisce così ("abort" | "hang").
    pub fn inject_fault(&mut self, kind: &str) {
        self.fault = Some(kind.into());
    }

    /// PID del figlio attuale, se c'è.
    pub fn child_pid(&self) -> Option<u32> {
        self.proc.as_ref().map(|p| p.child.id())
    }

    fn start(&mut self) -> Result<()> {
        let exe = std::env::current_exe().context(azm::tr!("percorso del programma", "program path"))?;
        let mut cmd = Command::new(exe);
        cmd.arg(CHILD_ARG).arg(&self.models).arg(&self.model);
        cmd.env(azm::i18n::ENV, azm::i18n::code());
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.env_remove("AZSEP_FAULT");
        if let Some(d) = &self.cache {
            cmd.env("CFFIXED_USER_HOME", d);
        }
        if let Some(f) = self.fault.take() {
            cmd.env("AZSEP_FAULT", f);
        }
        let mut child = cmd.spawn().context(azm::tr!("avvio del processo di separazione", "starting the separation process"))?;
        let stdin = BufWriter::with_capacity(1 << 20, child.stdin.take().expect("stdin"));
        let stdout = child.stdout.take().expect("stdout");
        let stderr = child.stderr.take().expect("stderr");
        let (tx, rx) = channel();
        std::thread::spawn(move || reader(stdout, tx));
        let last_err = Arc::new(Mutex::new(String::new()));
        {
            let (last, log) = (last_err.clone(), self.log.clone());
            std::thread::spawn(move || {
                use std::io::BufRead;
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    let line = line.trim().to_owned();
                    if line.is_empty() {
                        continue;
                    }
                    log(&azm::trf!("figlio: {line}", "child: {line}"));
                    if let Ok(mut l) = last.lock() {
                        *l = line;
                    }
                }
            });
        }
        let mut p = Proc { child, stdin, rx, last_err };
        match p.rx.recv_timeout(self.load_timeout) {
            Ok(Msg::Ready) => {}
            Ok(Msg::Failed(e) | Msg::Gone(e)) => {
                let e = p.explain(e);
                kill(&mut p);
                bail!(azm::trf!("il processo di separazione non parte: {e}", "the separation process does not start: {e}"));
            }
            Ok(Msg::Done(_)) => {
                kill(&mut p);
                bail!(azm::tr!("protocollo: risposta prima della richiesta", "protocol: reply before the request"));
            }
            Err(_) => {
                kill(&mut p);
                bail!(azm::trf!("il processo di separazione non è pronto dopo {:?}", "the separation process is not ready after {:?}", self.load_timeout));
            }
        }
        self.proc = Some(p);
        self.count = 0;
        Ok(())
    }

    /// Chiude il figlio (gentilmente, poi con kill dopo 5 s).
    pub fn stop(&mut self) {
        if let Some(mut p) = self.proc.take() {
            let _ = p.stdin.write_all(QUIT).and_then(|()| p.stdin.flush());
            for _ in 0..50 {
                if matches!(p.child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            kill(&mut p);
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst))
    }

    fn alive(&mut self) -> bool {
        self.proc
            .as_mut()
            .is_some_and(|p| matches!(p.child.try_wait(), Ok(None)))
    }

    /// Separa `pcm` (interleaved stereo 44,1 kHz). Riprova con un figlio nuovo dopo ogni errore.
    pub fn separate(&mut self, pcm: &[f32]) -> Result<Separated> {
        if pcm.is_empty() || pcm.len() % 2 != 0 {
            bail!(azm::tr!("PCM vuoto o non stereo", "empty or non-stereo PCM"));
        }
        let frames = (pcm.len() / 2) as u64;
        let mut last = anyhow!(azm::tr!("nessun tentativo", "no attempt"));
        for attempt in 1..=self.tries {
            if self.cancelled() {
                return Err(Cancelled.into());
            }
            if !self.alive() || self.count >= self.recycle {
                self.stop();
                if let Err(e) = self.start() {
                    (self.log)(&azm::trf!("separazione: tentativo {attempt}: {e:#}", "separation: attempt {attempt}: {e:#}"));
                    last = e;
                    continue;
                }
            }
            match self.request(pcm, frames) {
                Ok(s) => {
                    self.count += 1;
                    return Ok(s);
                }
                Err(e) if e.is::<Cancelled>() => {
                    if let Some(mut p) = self.proc.take() {
                        kill(&mut p);
                    }
                    return Err(e);
                }
                Err(e) => {
                    (self.log)(&azm::trf!(
                        "separazione: tentativo {attempt} fallito ({e:#}): nuovo processo GPU",
                        "separation: attempt {attempt} failed ({e:#}): new GPU process"
                    ));
                    last = e;
                    if let Some(mut p) = self.proc.take() {
                        kill(&mut p);
                    }
                }
            }
        }
        Err(last.context(azm::trf!("separazione fallita dopo {} tentativi", "separation failed after {} attempts", self.tries)))
    }

    fn request(&mut self, pcm: &[f32], frames: u64) -> Result<Separated> {
        let p = self.proc.as_mut().context(azm::tr!("nessun processo", "no process"))?;
        p.stdin.write_all(REQUEST)?;
        p.stdin.write_all(&frames.to_le_bytes())?;
        proto::write_f32s(&mut p.stdin, pcm)?;
        p.stdin.flush()?;
        // attesa a passi brevi, per poter interrompere subito
        let t0 = std::time::Instant::now();
        let got = loop {
            if self.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                return Err(Cancelled.into());
            }
            match p.rx.recv_timeout(Duration::from_millis(200)) {
                Err(RecvTimeoutError::Timeout) if t0.elapsed() < self.timeout => continue,
                other => break other,
            }
        };
        match got {
            Ok(Msg::Done(s)) if s.frames as u64 == frames && s.stems.iter().all(|v| v.len() == pcm.len()) => Ok(s),
            Ok(Msg::Done(s)) => bail!(azm::trf!("risposta con {} frame invece di {frames}", "reply with {} frames instead of {frames}", s.frames)),
            Ok(Msg::Failed(e)) => bail!("{e}"),
            Ok(Msg::Gone(e)) => bail!("{}", p.explain(e)),
            Ok(Msg::Ready) => bail!(azm::tr!("protocollo: READY inatteso", "protocol: unexpected READY")),
            Err(RecvTimeoutError::Timeout) => {
                bail!(azm::trf!("nessuna risposta in {} s", "no reply in {} s", self.timeout.as_secs()))
            }
            Err(RecvTimeoutError::Disconnected) => bail!(azm::tr!("processo di separazione sparito", "separation process gone")),
        }
    }
}

fn kill(p: &mut Proc) {
    let _ = p.child.kill();
    let _ = p.child.wait();
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}
