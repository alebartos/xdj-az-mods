//! Encoder AZM v1: PCM del deck + 4 stem (stessa linea temporale) → `stems.azm`.
//! Equivalente a `encode(track, stems, deck=..., offset=0)` di app/azm/encoder.py, cioè il
//! percorso usato con la separazione in memoria (stem già allineati, offset 0).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result, bail};
use half::f16;

use crate::consts::BAND_EDGES;
use crate::container::{AzmFile, FLAG_BASW, FLAG_BASW_STEREO, FLAG_WAVE, write_azm};
use crate::dsp;
use crate::sections::{self as S, BASS_SPS};

pub const ENCODER_VERSION: &str = "azm-encoder-rs 1.0";
pub const BITS: u8 = 4;
pub const WAVE_BUCKETS: usize = 65_536;
/// Ordine degli stem in ingresso (come `ROLES` in Python).
pub const ROLES: [&str; 4] = ["vocals", "harmonic", "bass", "drums"];

pub struct Info {
    pub offset: i32,
    pub length: usize,
    pub bands: usize,
    pub frames: usize,
}

/// FNV-1a 64 come AZ-MODS `source.json` (docs/STEMS-FORMAT.md).
pub fn fingerprint(path: &Path) -> Result<u64> {
    let mut f = File::open(path).with_context(|| crate::trf!("apertura {}", "opening {}", path.display()))?;
    let size = f.seek(SeekFrom::End(0))?;
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |data: &[u8]| {
        for &b in data {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    eat(format!("{size}\n").as_bytes());
    let mut buf = vec![0u8; 65_536];
    for off in [0, (size / 2).saturating_sub(32_768), size.saturating_sub(65_536)] {
        f.seek(SeekFrom::Start(off))?;
        let mut got = 0;
        while got < buf.len() {
            let k = f.read(&mut buf[got..])?;
            if k == 0 {
                break;
            }
            got += k;
        }
        eat(&buf[..got]);
    }
    Ok(h)
}

/// Maschere a bande a 50 frame/s, layout (frame, [bass, vocals', drums'], banda), 0..15.
pub fn compute_masks(stems: [&[f32]; 4], n: usize, edges: &[u16]) -> (Vec<u8>, usize) {
    let nb = edges.len() - 1;
    // potenza per banda dei 4 stem in parallelo
    let p: Vec<Vec<f64>> = std::thread::scope(|s| {
        let hs: Vec<_> = stems
            .iter()
            .map(|x| s.spawn(move || dsp::band_power(x, n, edges)))
            .collect();
        hs.into_iter().map(|h| h.join().expect("thread")).collect()
    });
    let fa = p[0].len() / nb;
    let frames = (fa - 1) / 2 + 1;
    // frame di maschera k = frame di analisi 2k−1, 2k, 2k+1 con pesi ½, 1, ½ (fuori = 0)
    let e = |r: usize, k: usize, j: usize| -> f64 {
        let at = |i: isize| -> f64 {
            if i < 0 || i as usize >= fa { 0.0 } else { p[r][i as usize * nb + j] }
        };
        let c = 2 * k as isize;
        0.5 * at(c - 1) + at(c) + 0.5 * at(c + 1) + 1e-10
    };
    const QMAX: f64 = 15.0;
    let mut q = vec![0u8; frames * 3 * nb];
    for k in 0..frames {
        for j in 0..nb {
            let (ev, eh, eb, ed) = (e(0, k, j), e(1, k, j), e(2, k, j), e(3, k, j));
            let nonb = ev + eh + ed;
            let tot = nonb + eb;
            let quant = |m: f64| (m.clamp(0.0, 1.0) * QMAX).round_ties_even() as i32;
            let qb = quant(eb / tot);
            let (mut qv, mut qd) = (quant(ev / nonb), quant(ed / nonb));
            let s = qv + qd;
            if s > QMAX as i32 {
                // harmonic' = 1 − vocals' − drums' deve restare ≥ 0
                let f = QMAX / f64::from(s);
                qv = (f64::from(qv) * f).floor() as i32;
                qd = (f64::from(qd) * f).floor() as i32;
            }
            let base = k * 3 * nb;
            q[base + j] = qb as u8;
            q[base + nb + j] = qv as u8;
            q[base + 2 * nb + j] = qd as u8;
        }
    }
    (q, frames)
}

/// Basso stereo: passa-basso 250 Hz a fase zero, decimato per 42, 8 bit con una scala float16
/// ogni 1344 campioni e canale. Ritorna (campioni int8 interleaved, scale interleaved).
pub fn compute_bass_wave(bass: &[f32], n: usize) -> (Vec<i8>, Vec<f16>) {
    // un canale alla volta: picco ~1 copia f64 della traccia invece di 6
    let chans: Vec<Vec<f32>> = (0..2)
        .map(|c| {
            let ext = dsp::lowpass_filtfilt_channel(&bass[..n * 2], c);
            dsp::decimate42(&ext[crate::consts::FILTFILT_EDGE..crate::consts::FILTFILT_EDGE + n])
        })
        .collect();
    let m = chans[0].len();
    let nsc = m.div_ceil(BASS_SPS);
    let mut scales = Vec::with_capacity(nsc * 2);
    let mut q = vec![0i8; m * 2];
    for b in 0..nsc {
        let a = b * BASS_SPS;
        let z = (a + BASS_SPS).min(m);
        let mut sc = [f16::ZERO; 2];
        for c in 0..2 {
            let mx = chans[c][a..z].iter().fold(0f32, |acc, v| acc.max(v.abs()));
            sc[c] = f16::from_f32(mx);
        }
        scales.extend_from_slice(&sc);
        for c in 0..2 {
            let scf = sc[c].to_f32() + 1e-12f32;
            for i in a..z {
                let v = (chans[c][i] / scf * 127.0f32).round_ties_even().clamp(-127.0, 127.0);
                q[i * 2 + c] = v as i8;
            }
        }
    }
    (q, scales)
}

/// Picco del canale sinistro di ogni stem in 65536 bucket della linea temporale [0, length),
/// scalato a 255 sul massimo (come `compute_wave`, compresa la semantica di `reduceat`).
pub fn compute_wave(stems: [&[f32]; 4], n: usize, length: usize, offset: i64) -> Vec<u8> {
    let nb = WAVE_BUCKETS;
    let e: Vec<usize> = (0..=nb)
        .map(|i| {
            let v = (i as i64 * length as i64).div_euclid(nb as i64) - offset;
            v.clamp(0, n as i64) as usize
        })
        .collect();
    let idx: Vec<usize> = e[..nb].iter().map(|&v| v.min(n - 1)).collect();
    let mut pk = vec![0f32; 4 * nb];
    for (r, x) in stems.iter().enumerate() {
        let left = |i: usize| x[i * 2].abs();
        for i in 0..nb {
            if e[i + 1] <= e[i] {
                continue; // bucket vuoto
            }
            let a = idx[i];
            let b = if i + 1 < nb { idx[i + 1] } else { n };
            let v = if a < b { (a..b).map(left).fold(f32::MIN, f32::max) } else { left(a) };
            pk[r * nb + i] = v;
        }
    }
    let mut top = pk.iter().copied().fold(0f32, f32::max);
    if top == 0.0 {
        top = 1.0;
    }
    pk.iter().map(|&v| (v / top * 255.0f32).round_ties_even() as u8).collect()
}

fn utc_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // giorni dal 1970-01-01 -> data civile (H. Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// `stems`: interleaved stereo nell'ordine [`ROLES`], `n` frame ciascuno, sulla linea temporale
/// del deck (offset 0). `length`: frame della decodifica del deck.
pub fn encode(track: &Path, length: usize, stems: [&[f32]; 4], n: usize, engine: &str) -> Result<(Vec<u8>, Info)> {
    for s in stems {
        if s.len() < n * 2 {
            bail!(crate::trf!("stem più corto di {n} frame", "stem shorter than {n} frames"));
        }
    }
    if n <= dsp::NFFT {
        bail!(crate::trf!("traccia troppo corta ({n} campioni)", "track too short ({n} samples)"));
    }
    let offset = 0i32;
    let edges = &BAND_EDGES[..];
    let (q, frames) = compute_masks(stems, n, edges);
    let (bq, bsc) = compute_bass_wave(stems[2], n);
    let wave = compute_wave(stems, n, length, i64::from(offset));
    let source_name = track
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let meta = [
        ("engine", engine.to_owned()),
        ("encoder", ENCODER_VERSION.to_owned()),
        ("created", utc_now()),
        ("source_name", source_name),
        ("stems_len", n.to_string()),
        ("offset_samples", offset.to_string()),
    ];
    let f = AzmFile {
        length: length as i64,
        offset,
        fingerprint: fingerprint(track)?,
        flags: FLAG_BASW | FLAG_BASW_STEREO | FLAG_WAVE,
        sections: vec![
            (*b"BAND", S::pack_band(edges)),
            (*b"MASK", S::pack_mask(&q, frames, edges.len() - 1, BITS)?),
            (*b"BASW", S::pack_basw(&bq, &bsc, 2)?),
            (*b"WAVE", S::pack_wave(&wave, 4)?),
            (*b"META", S::pack_meta(&meta)?),
        ],
    };
    let data = write_azm(&f)?;
    Ok((data, Info { offset, length, bands: edges.len() - 1, frames }))
}
