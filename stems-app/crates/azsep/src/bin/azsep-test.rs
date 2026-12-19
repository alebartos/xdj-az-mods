//! Prove della tappa 2 (processo figlio + decodifica come il deck).
//!
//!   azsep-test decode <audio> <mix.f32 di riferimento>
//!   azsep-test separate <cartella modelli> <audio> [<cartella riferimento>] [--quality|--neural]
//!   azsep-test recovery <cartella modelli> <audio>
//!   azsep-test batch <cartella modelli> <audio>...
//!   azsep-test resample <in.f32> <da Hz> <a Hz> <out.f32>
//!   azsep-test vs-ffmpeg <audio>...        (decodifica Rust vs ffmpeg a 44,1 kHz)

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use azsep::child::{MODEL_FAST, MODEL_NEURAL, MODEL_QUALITY};
use azsep::proto::ROLES;
use azsep::{Worker, deck_decode};

fn read_f32(path: &Path) -> Result<Vec<f32>> {
    let b = std::fs::read(path).with_context(|| format!("lettura {}", path.display()))?;
    Ok(azsep::proto::f32_from_le(&b))
}

/// 10·log10(Σ(a−b)² / Σb²); -inf se identici.
fn diff_db(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len());
    let (mut e, mut p) = (0f64, 0f64);
    for i in 0..n {
        let (x, y) = (f64::from(a[i]), f64::from(b[i]));
        e += (x - y) * (x - y);
        p += y * y;
    }
    10.0 * (e / p.max(1e-30)).log10()
}

fn maxrss_mb(who: i32) -> f64 {
    // SAFETY: getrusage scrive nella struttura passata.
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(who, &mut ru) };
    ru.ru_maxrss as f64 / 1_048_576.0 // macOS: byte
}

/// Worker delle prove: AZSEP_MODEL sceglie il modello, AZSEP_CACHE la cartella di Core ML.
fn worker(models: &Path) -> Worker {
    let mut w = Worker::new(models, log);
    w.cache = std::env::var_os("AZSEP_CACHE").map(PathBuf::from);
    if let Ok(m) = std::env::var("AZSEP_MODEL") {
        w.model = m;
    }
    w
}

fn log(s: &str) {
    eprintln!("  [log] {s}");
}

fn separate(models: &Path, audio: &Path, reference: Option<&Path>, model: &str) -> Result<()> {
    let t0 = Instant::now();
    let pcm = deck_decode(audio, Some(44_100))?;
    let t_dec = t0.elapsed().as_secs_f64();
    let dur = pcm.len() as f64 / 2.0 / 44_100.0;
    let mut w = worker(models);
    w.model = model.into();
    for run in 1..=2 {
        let t = Instant::now();
        let s = w.separate(&pcm)?;
        let total = t.elapsed().as_secs_f64();
        println!(
            "giro {run}: {:.1} s audio · decodifica {t_dec:.2} s · separazione nel figlio {:.2} s · \
             totale con avvio/trasferimento {total:.2} s = {:.1}x · picco MLX {:.0} MB",
            dur,
            s.secs,
            dur / total,
            s.mlx_peak as f64 / 1_048_576.0
        );
        if let Some(r) = reference {
            for (role, file) in ROLES.iter().zip(["vocals", "other", "bass", "drums"]) {
                let b = read_f32(&r.join(format!("{file}.f32")))?;
                println!("   {role:8} vs Stemd.app: {:8.1} dB", diff_db(s.stem(role).unwrap(), &b));
            }
        }
    }
    w.stop();
    println!(
        "RAM di picco: app {:.0} MB · figli {:.0} MB",
        maxrss_mb(libc::RUSAGE_SELF),
        maxrss_mb(libc::RUSAGE_CHILDREN)
    );
    Ok(())
}

fn clip(models: &Path, audio: &Path) -> Result<(Worker, Vec<f32>)> {
    let mut pcm = deck_decode(audio, Some(44_100))?;
    pcm.truncate(44_100 * 2 * 30); // 30 s bastano per le prove di ripresa
    Ok((worker(models), pcm))
}

fn recovery(models: &Path, audio: &Path) -> Result<()> {
    let (mut w, pcm) = clip(models, audio)?;
    let good = w.separate(&pcm)?;
    let pid0 = w.child_pid();
    println!("riferimento 30 s: ok in {:.2} s (pid {pid0:?})", good.secs);

    // 1. il figlio muore a metà (come un crash Metal) → nuovo figlio, stesso risultato
    w.stop();
    w.inject_fault("abort");
    let t = Instant::now();
    let s = w.separate(&pcm)?;
    println!(
        "crash del figlio: ripreso in {:.1} s, pid {:?}, uguale al riferimento: {}",
        t.elapsed().as_secs_f64(),
        w.child_pid(),
        s.stems == good.stems
    );

    // 2. il figlio non risponde → timeout, ucciso, nuovo figlio
    w.stop();
    w.inject_fault("hang");
    w.timeout = Duration::from_secs(15);
    let t = Instant::now();
    let s = w.separate(&pcm)?;
    println!(
        "figlio bloccato: ripreso in {:.1} s (timeout 15 s), uguale: {}",
        t.elapsed().as_secs_f64(),
        s.stems == good.stems
    );

    // 3. riciclo ogni N tracce
    w.timeout = Duration::from_secs(900);
    w.recycle = 2;
    let mut pids = Vec::new();
    for _ in 0..5 {
        w.separate(&pcm)?;
        pids.push(w.child_pid().unwrap_or(0));
    }
    println!("riciclo ogni 2 tracce, pid per traccia: {pids:?}");

    // 4. Stop durante la separazione: interruzione rapida, figlio chiuso
    w.recycle = 25;
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    w.cancel = Some(flag.clone());
    let f2 = flag.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        f2.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let t = Instant::now();
    match w.separate(&pcm) {
        Err(e) if e.is::<azsep::Cancelled>() => println!(
            "Stop: interrotta dopo {:.1} s, figlio chiuso: {}",
            t.elapsed().as_secs_f64(),
            w.child_pid().is_none()
        ),
        Ok(_) => bail!("Stop: doveva interrompersi"),
        Err(e) => bail!("Stop: errore inatteso {e:#}"),
    }
    flag.store(false, std::sync::atomic::Ordering::SeqCst);
    let s = w.separate(&pcm)?;
    println!("Continua: ripresa, risultato uguale: {}", s.stems == good.stems);

    // 5. fallimenti a ogni tentativo → errore chiaro, nessun blocco
    w.stop();
    let mut w2 = Worker::new(PathBuf::from("/nonesiste"), log);
    w2.tries = 2;
    match w2.separate(&pcm) {
        Ok(_) => bail!("doveva fallire"),
        Err(e) => println!("modelli mancanti: errore come previsto → {}", format!("{e:#}").lines().next().unwrap_or("")),
    }
    Ok(())
}

fn batch(models: &Path, files: &[String]) -> Result<()> {
    let mut w = worker(models);
    let t_all = Instant::now();
    let mut audio = 0.0;
    for f in files {
        let t = Instant::now();
        let pcm = deck_decode(Path::new(f), Some(44_100))?;
        let dec = t.elapsed().as_secs_f64();
        let dur = pcm.len() as f64 / 88_200.0;
        let s = w.separate(&pcm)?;
        audio += dur;
        // impronta FNV-1a degli stem: due versioni del programma danno lo stesso audio?
        let hash = s.stems.iter().flatten().fold(0xcbf2_9ce4_8422_2325u64, |h, v| (h ^ u64::from(v.to_bits())).wrapping_mul(0x0100_0000_01b3));
        println!(
            "{:40} {:5.0} s · decodifica {dec:4.1} s · separazione {:5.1} s · totale {:5.1} s · MLX {:4.0} MB · {hash:016x}",
            Path::new(f).file_name().unwrap().to_string_lossy().chars().take(40).collect::<String>(),
            dur,
            s.secs,
            t.elapsed().as_secs_f64(),
            s.mlx_peak as f64 / 1_048_576.0
        );
    }
    let all = t_all.elapsed().as_secs_f64();
    w.stop();
    println!(
        "{} tracce, {:.0} s di audio in {all:.0} s = {:.1}x · RAM di picco app {:.0} MB, figli {:.0} MB",
        files.len(),
        audio,
        audio / all,
        maxrss_mb(libc::RUSAGE_SELF),
        maxrss_mb(libc::RUSAGE_CHILDREN)
    );
    Ok(())
}

fn main() -> Result<()> {
    azsep::run_if_child();
    let a: Vec<String> = std::env::args().skip(1).collect();
    match a.first().map(String::as_str) {
        Some("decode") if a.len() == 3 => {
            let t = Instant::now();
            let x = deck_decode(Path::new(&a[1]), Some(44_100))?;
            let dt = t.elapsed().as_secs_f64();
            let r = read_f32(Path::new(&a[2]))?;
            println!(
                "decodifica {:.2} s · {} frame (riferimento {}) · identici: {} · diff {:.1} dB",
                dt,
                x.len() / 2,
                r.len() / 2,
                x == r,
                diff_db(&x, &r)
            );
            Ok(())
        }
        Some("separate") if a.len() >= 3 => {
            let has = |f: &str| a.iter().any(|x| x == f);
            let rest: Vec<&String> = a.iter().filter(|x| !x.starts_with("--")).collect();
            let model = if has("--quality") { MODEL_QUALITY } else if has("--neural") { MODEL_NEURAL } else { MODEL_FAST };
            separate(Path::new(rest[1]), Path::new(rest[2]), rest.get(3).map(|s| Path::new(s.as_str())), model)
        }
        Some("recovery") if a.len() == 3 => recovery(Path::new(&a[1]), Path::new(&a[2])),
        Some("batch") if a.len() >= 3 => batch(Path::new(&a[1]), &a[2..]),
        Some("resample") if a.len() == 5 => {
            let x = read_f32(Path::new(&a[1]))?;
            let y = azsep::decode::resample_poly_stereo(&x, a[2].parse()?, a[3].parse()?);
            let mut b = Vec::with_capacity(y.len() * 4);
            for v in y { b.extend_from_slice(&v.to_le_bytes()); }
            std::fs::write(&a[4], b)?;
            Ok(())
        }
        Some("vs-ffmpeg") => {
            for f in &a[1..] {
                let p = Path::new(f);
                let t = Instant::now();
                let ours = match azsep::decode::symphonia_decode(p) {
                    Ok(_) => deck_decode(p, Some(44_100))?,
                    Err(e) => { println!("{f}: symphonia non lo legge ({e:#}) -> ffmpeg"); continue; }
                };
                let t_ours = t.elapsed().as_secs_f64();
                let t = Instant::now();
                let ff = azsep::decode::deck_decode_ffmpeg(p, Some(44_100))?;
                let t_ff = t.elapsed().as_secs_f64();
                // sfasamento lungo il brano: correlazione su 1 s ogni 15 s, ±200 campioni
                let n = ff.len().min(ours.len()) / 2;
                let w = 44_100;
                let mono = |v: &[f32], i: usize| f64::from(v[2 * i] + v[2 * i + 1]);
                let mut lags = Vec::new();
                let mut s0 = 2_000usize;
                while s0 + w + 400 < n {
                    let mut best = (0i64, f64::MIN);
                    for lag in -200i64..=200 {
                        let c: f64 = (s0..s0 + w)
                            .map(|i| mono(&ff, i) * mono(&ours, (i as i64 + lag).max(0) as usize))
                            .sum();
                        if c > best.1 { best = (lag, c); }
                    }
                    lags.push(format!("{}s:{:+}", s0 / 44_100, best.0));
                    s0 += 44_100 * 15;
                }
                let name: String = p.file_name().unwrap().to_string_lossy().chars().take(42).collect();
                println!("{name:42} frame {} vs {}  diff {:7.1} dB  ({t_ours:.2} s vs ffmpeg {t_ff:.2} s)\n  sfasamento: {}",
                    ours.len() / 2, ff.len() / 2, diff_db(&ours, &ff), lags.join(" "));
            }
            Ok(())
        }
        _ => bail!("uso: vedi l'intestazione di azsep-test.rs"),
    }
}
