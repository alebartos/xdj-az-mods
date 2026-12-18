//! Prova della Fase 7b: separa un PCM con htdemucs (profilo fast di stemd) e confronta
//! con gli stem di Stemd.app.
//!
//! Uso: sep-probe <dir con mix.f32> [<cartella modelli>] [--f32]
//!   legge   <dir>/mix.f32 (f32le interleaved stereo 44,1 kHz)
//!   scrive  <dir>/rust-{drums,bass,other,vocals}.f32
//!   stampa  tempi, RAM MLX e, se ci sono <dir>/{stem}.f32, la differenza in dB

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use stemd_core::{Audio, MlxConfig, MlxSeparator, Parts, Precision, Separate, Silent, memory};

const SR: u32 = 44_100;
const SOURCES: [&str; 4] = ["drums", "bass", "other", "vocals"];

fn read_f32(path: &Path) -> Result<Vec<f32>> {
    let b = fs::read(path).with_context(|| format!("lettura {}", path.display()))?;
    if b.len() % 8 != 0 {
        bail!("{}: non è f32 stereo", path.display());
    }
    Ok(b.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
}

fn planar(inter: &[f32]) -> Vec<Vec<f32>> {
    let n = inter.len() / 2;
    let mut l = Vec::with_capacity(n);
    let mut r = Vec::with_capacity(n);
    for fr in inter.chunks_exact(2) {
        l.push(fr[0]);
        r.push(fr[1]);
    }
    vec![l, r]
}

fn interleave(a: &Audio) -> Vec<u8> {
    let n = a.frames();
    let mut out = Vec::with_capacity(n * 8);
    for i in 0..n {
        for c in 0..2 {
            out.extend_from_slice(&a.data[c][i].to_le_bytes());
        }
    }
    out
}

/// 10·log10(energia(a−b) / energia(b)), su tutti i campioni.
fn diff_db(a: &Audio, b_inter: &[f32]) -> f64 {
    let n = a.frames().min(b_inter.len() / 2);
    let (mut e, mut p) = (0f64, 0f64);
    for i in 0..n {
        for c in 0..2 {
            let x = f64::from(a.data[c][i]);
            let y = f64::from(b_inter[i * 2 + c]);
            e += (x - y) * (x - y);
            p += y * y;
        }
    }
    10.0 * (e / p.max(1e-30)).log10()
}

fn mb(b: usize) -> f64 {
    b as f64 / 1_048_576.0
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let dir = PathBuf::from(args.get(1).context("uso: sep-probe <dir> [modelli] [--f32]")?);
    let models = args
        .get(2)
        .filter(|a| !a.starts_with("--"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("tools/stemd/support/models"));
    let precision = if args.iter().any(|a| a == "--f32") { Precision::F32 } else { Precision::F16 };

    // Limiti MLX come nell'app Python (cache 512 MB, memoria 2,5 GB).
    unsafe {
        let mut prev = 0usize;
        mlx_sys::mlx_set_cache_limit(&mut prev, 512 << 20);
        mlx_sys::mlx_set_memory_limit(&mut prev, 2560 << 20);
    }

    let t0 = Instant::now();
    let mix_i = read_f32(&dir.join("mix.f32"))?;
    let mix = Audio::new(planar(&mix_i), SR);
    let t_read = t0.elapsed();

    let t1 = Instant::now();
    let mut sep = MlxSeparator::load(&models, "htdemucs", MlxConfig { precision, ..MlxConfig::default() })?;
    let t_load = t1.elapsed();
    let info = sep.info();

    let parts = Parts::parse("drums,bass,other,vocals").map_err(anyhow::Error::msg)?;
    let t2 = Instant::now();
    let stems = sep.separate(&mix, parts, &Silent)?;
    let t_sep = t2.elapsed();

    let dur = mix.duration_secs();
    println!(
        "device {} · modello {} · {precision:?} · {:.1} s di audio",
        info.device, info.model, dur
    );
    println!(
        "lettura {:.2} s · caricamento modello {:.2} s · separazione {:.2} s = {:.1}x tempo reale",
        t_read.as_secs_f64(),
        t_load.as_secs_f64(),
        t_sep.as_secs_f64(),
        dur / t_sep.as_secs_f64()
    );
    println!(
        "MLX: picco {:.0} MB, attiva {:.0} MB, cache {:.0} MB · residuo modello {:.1} dB",
        mb(memory::peak()),
        mb(memory::active()),
        mb(memory::cached()),
        stems.model_residual_db
    );

    for name in SOURCES {
        let a = stems.stem(name).with_context(|| format!("manca lo stem {name}"))?;
        fs::write(dir.join(format!("rust-{name}.f32")), interleave(a))?;
        let reference = dir.join(format!("{name}.f32"));
        if reference.exists() {
            println!("  {name:7} vs Stemd.app: {:8.1} dB", diff_db(a, &read_f32(&reference)?));
        }
    }
    Ok(())
}
