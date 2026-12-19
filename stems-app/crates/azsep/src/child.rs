//! Processo figlio di separazione: stesso binario, sottocomando [`CHILD_ARG`].
//!
//! Perché un processo a parte: dopo un errore GPU Metal ("GPU Timeout", "Ignored (for causing
//! prior/excessive GPU errors)") macOS esclude dalla GPU l'intero processo. L'app quindi uccide
//! il figlio e ne avvia uno nuovo (nuovo contesto Metal); lo ricicla anche ogni N tracce.
//!
//! Il canale del protocollo è il file descriptor 1 originale; subito all'avvio fd 1 viene
//! rediretto su stderr, così niente di quello che MLX o altre librerie stampano può
//! sporcare il protocollo.

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::os::fd::FromRawFd;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use stemd_core::{Audio, Parts, Precision, RoformerSeparator, Separate, memory};
use stemd_mlx::apply::Chunked;
use stemd_mlx::htdemucs::{Config, HtDemucs};
use stemd_mlx::weights::Weights;

use crate::overlap::{Block, Emit, Overlap};

use crate::proto::{self, BLOCK, ERR, MAX_FRAMES, OK, QUIT, READY, REQUEST, SOURCES};

/// Primo argomento che trasforma il binario nel processo figlio.
pub const CHILD_ARG: &str = "__azsep-child";

/// Limiti MLX: senza, la cache GPU arrivava a ~5,5 GB su M1 8 GB. Limite 1024 MB (era 2560):
/// picco del figlio 2,1 → 1,4 GB (fast) e 1,9 → 1,5 GB (quality), stessa velocità, AZM identici;
/// a 512 MB rallenta dell'11-19% (results/fase7/mem-*.log).
pub const CACHE_LIMIT: usize = 128 << 20;
pub const MEMORY_LIMIT: usize = 1024 << 20;

/// Profili: fast = htdemucs (come Stemd.app "fast"), quality = BS-RoFormer di stemd
/// (come Stemd.app "quality"). Entrambi f16 e overlap 0,25, come Stemd.app su Metal.
pub const MODEL_FAST: &str = "htdemucs";
pub const MODEL_QUALITY: &str = "stemd_roformer";
/// htdemucs sul Neural Engine (`<nome>.mlmodelc`, vedi [`crate::ane`]).
pub const MODEL_NEURAL: &str = "htdemucs_ane";
/// = stemd_mlx::apply::DEFAULT_OVERLAP (il valore di Stemd.app)
const OVERLAP: f32 = 0.25;

enum Engine {
    Fast(Box<HtDemucs>),
    Quality(RoformerSeparator),
    Ane(crate::ane::Ane),
}

impl Engine {
    fn load(models: &Path, model: &str) -> Result<Self> {
        Ok(match model {
            MODEL_NEURAL => Self::Ane(crate::ane::Ane::load(models, model)?),
            MODEL_QUALITY => Self::Quality(RoformerSeparator::load(models, model, Precision::F16, OVERLAP)?),
            _ => {
                // come MlxSeparator di stemd; f16 come Stemd.app: identico bit per bit
                let weights = Weights::load(&models.join(format!("{model}.safetensors")))?.cast(Precision::F16)?;
                if weights.models() != 1 {
                    bail!("{model}: {} models", weights.models());
                }
                Self::Fast(Box::new(HtDemucs::load(&weights, "model_0", Config { precision: Precision::F16, ..Config::default() })?))
            }
        })
    }

    /// Separa e consegna i tratti finiti a `emit`, in ordine.
    fn run(&mut self, mix: &Audio, emit: &mut Emit) -> Result<()> {
        match self {
            Self::Fast(net) => fast(net, mix, emit),
            Self::Quality(sep) => quality(sep, mix, emit),
            Self::Ane(ane) => ane.separate(mix, emit),
        }
    }
}

/// htdemucs sulla GPU: mentre calcola un segmento, la CPU somma il precedente.
fn fast(net: &HtDemucs, mix: &Audio, emit: &mut Emit) -> Result<()> {
    let mut sum = Overlap::new(mix, net.chunk())?;
    let mut last = None;
    for k in 0..sum.grid.len() {
        let out = net.separate_chunk(&sum.window(mix, k)?)?;
        mlx_rs::transforms::async_eval([&out])?;
        if let Some((j, prev)) = last.replace((k, out)) {
            sum.add(j, &prev, emit)?;
        }
        memory::release();
    }
    if let Some((j, prev)) = last {
        sum.add(j, &prev, emit)?;
    }
    Ok(())
}

/// BS-RoFormer di stemd: tiene tutta la traccia, poi la consegna a blocchi.
fn quality(sep: &mut RoformerSeparator, mix: &Audio, emit: &mut Emit) -> Result<()> {
    let parts = Parts::parse("drums,bass,other,vocals").map_err(anyhow::Error::msg)?;
    let pass = run_segments(sep, mix, parts)?;
    let n = mix.frames();
    for from in (0..n).step_by(CHUNK) {
        let to = (from + CHUNK).min(n);
        // stemd vuole il tratto from..to del mix (serve per il resto "other" del RoFormer)
        let part = Audio::new(mix.data.iter().map(|c| c[from..to].to_vec()).collect(), mix.sample_rate);
        let stems = sep.stems(&pass, &part, from, to)?;
        let mut block: Block = Default::default();
        for (b, source) in block.iter_mut().zip(SOURCES) {
            let a = stems.stem(source).with_context(|| azm::trf!("manca la sorgente {source}", "missing source {source}"))?;
            b.extend((0..to - from).flat_map(|j| [a.data[0][j], a.data[1][j]]));
        }
        emit(&block)?;
    }
    Ok(())
}

/// Da chiamare all'inizio di `main` di ogni binario che usa [`crate::Worker`]:
/// se il processo è il figlio, esegue la separazione e non ritorna.
pub fn run_if_child() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some(CHILD_ARG) {
        return;
    }
    azm::i18n::set_english(std::env::var(azm::i18n::ENV).as_deref() != Ok("it"));
    let models = args.next().unwrap_or_default();
    let model = args.next().unwrap_or_else(|| "htdemucs".into());
    let code = match child_main(Path::new(&models), &model) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("azsep child: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn set_limits() {
    let mb = |k: &str, d: usize| std::env::var(k).ok().and_then(|v| v.parse::<usize>().ok()).map_or(d, |v| v << 20);
    // SAFETY: le funzioni scrivono un size_t nel puntatore passato.
    unsafe {
        let mut prev = 0usize;
        mlx_sys::mlx_set_cache_limit(&mut prev, mb("AZSEP_CACHE_MB", CACHE_LIMIT));
        mlx_sys::mlx_set_memory_limit(&mut prev, mb("AZSEP_MEMORY_MB", MEMORY_LIMIT));
    }
}

fn reset_peak() {
    // SAFETY: nessun argomento.
    unsafe {
        mlx_sys::mlx_reset_peak_memory();
    }
}

/// Se l'app muore, il figlio non deve continuare a occupare la GPU.
fn watch_parent() {
    // SAFETY: getppid non ha precondizioni.
    let parent = unsafe { libc::getppid() };
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            if unsafe { libc::getppid() } != parent {
                std::process::exit(0);
            }
        }
    });
}

/// Toglie fd 1 a chi stampa e lo restituisce come canale del protocollo.
fn take_stdout() -> Result<File> {
    // SAFETY: dup/dup2 su descrittori validi del processo stesso.
    unsafe {
        let fd = libc::dup(1);
        if fd < 0 {
            bail!("dup(1) fallito");
        }
        if libc::dup2(2, 1) < 0 {
            bail!("dup2(2, 1) fallito");
        }
        Ok(File::from_raw_fd(fd))
    }
}

fn fault(kind: &str) {
    // Solo per i test di ripresa (Worker::inject_fault).
    match kind {
        "abort" => std::process::abort(),
        "hang" => std::thread::sleep(std::time::Duration::from_secs(3600)),
        _ => {}
    }
}

fn child_main(models: &Path, model: &str) -> Result<()> {
    let out = take_stdout()?;
    let mut out = BufWriter::with_capacity(1 << 20, out);
    let mut inp = BufReader::with_capacity(1 << 20, std::io::stdin().lock());
    watch_parent();
    set_limits();
    // Priorità bassa: il sistema e le altre app (anche la finestra di AZ Stem) passano prima.
    // SAFETY: chiamate di sistema senza puntatori.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
    let fault_kind = std::env::var("AZSEP_FAULT").unwrap_or_default();

    let mut sep = Engine::load(models, model)
        .with_context(|| azm::trf!("caricamento modello {model} da {}", "loading model {model} from {}", models.display()))?;
    out.write_all(READY)?;
    out.flush()?;

    loop {
        let tag = match proto::read_tag(&mut inp) {
            Ok(t) => t,
            Err(_) => return Ok(()), // app chiusa
        };
        if &tag == QUIT {
            return Ok(());
        }
        if &tag != REQUEST {
            bail!(azm::trf!("messaggio sconosciuto {tag:?}", "unknown message {tag:?}"));
        }
        let frames = proto::read_u64(&mut inp)?;
        if frames == 0 || frames > MAX_FRAMES {
            bail!(azm::trf!("lunghezza non valida: {frames} frame", "invalid length: {frames} frames"));
        }
        let n = usize::try_from(frames)?;
        let inter = proto::read_f32s(&mut inp, n * 2)?;
        fault(&fault_kind);

        let (mut l, mut r) = (Vec::with_capacity(n), Vec::with_capacity(n));
        for fr in inter.chunks_exact(2) {
            l.push(fr[0]);
            r.push(fr[1]);
        }
        drop(inter);
        let mix = Audio::new(vec![l, r], crate::decode::SR);

        reset_peak();
        let t0 = Instant::now();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sep.run(&mix, &mut |b| {
                out.write_all(BLOCK)?;
                out.write_all(&frames.to_le_bytes())?;
                out.write_all(&(b[0].len() as u64 / 2).to_le_bytes())?;
                for stem in b {
                    proto::write_f32s(&mut out, stem)?;
                }
                Ok(())
            })
        }));
        let secs = t0.elapsed().as_secs_f64();
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                send_err(&mut out, &format!("{e:#}"))?;
                memory::release();
                continue;
            }
            Err(p) => {
                let msg = p
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                    .unwrap_or_else(|| "panic".into());
                send_err(&mut out, &format!("panic: {msg}"))?;
                memory::release();
                continue;
            }
        }
        let peak = memory::peak();

        out.write_all(OK)?;
        out.write_all(&frames.to_le_bytes())?;
        out.write_all(&secs.to_bits().to_le_bytes())?;
        out.write_all(&(peak as u64).to_le_bytes())?;
        out.flush()?;
        drop(mix);
        memory::release();
    }
}

/// Frame per blocco di stem del profilo quality (30 s).
const CHUNK: usize = 30 * 44_100;

/// Come `stemd_core::whole_track`, ma senza estrarre subito tutta la traccia, e con la cache
/// MLX restituita ogni `AZSEP_RELEASE_EVERY` segmenti (memoria: Mac da 8 GB).
fn run_segments(sep: &mut dyn Separate, mix: &Audio, parts: Parts) -> Result<stemd_core::Pass> {
    let mut pass = sep.begin(mix.frames(), parts, stemd_core::Normalisation::of(mix))?;
    let every: usize = std::env::var("AZSEP_RELEASE_EVERY").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
    for k in 0..pass.segments() {
        let w = pass.window(k);
        let window = Audio::new(mix.data.iter().map(|c| c[w.clone()].to_vec()).collect(), mix.sample_rate);
        sep.run(&mut pass, &window, k)?;
        if every > 0 && (k + 1) % every == 0 {
            memory::release();
        }
    }
    Ok(pass)
}

fn send_err(out: &mut impl Write, msg: &str) -> Result<()> {
    out.write_all(ERR)?;
    let b = msg.as_bytes();
    out.write_all(&(b.len() as u32).to_le_bytes())?;
    out.write_all(b)?;
    out.flush()?;
    Ok(())
}
