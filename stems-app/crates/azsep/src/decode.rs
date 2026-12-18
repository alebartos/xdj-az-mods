//! Decodifica "come il deck", senza file intermedi. Riferimento: `deck_decode` di
//! app/azm/encoder.py (ffmpeg):
//! - stereo float32, 44,1 kHz (il deck ricampiona prima della page cache);
//! - MP3: ritardo e padding dell'encoder MANTENUTI (`-flags2 +skip_manual`);
//! - MP4/M4A/AAC/ALAC: edit list ignorata (`-ignore_editlist 1`), priming mantenuto.
//!
//! [`deck_decode`] usa symphonia (Rust, senza gapless; decoder MP3 patchato senza taglio a ±1)
//! e ricampiona con lo stesso metodo polifase di `resample_poly` (FIR Kaiser, centrato).
//! Misurato sulle tracce di test: stesso numero di campioni e sfasamento 0 rispetto a ffmpeg.
//! Se symphonia non legge il file (es. HE-AAC) e ffmpeg c'è, si usa [`deck_decode_ffmpeg`].

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

pub const SR: u32 = 44_100;

/// Eseguibile ffmpeg: `AZSTEMS_FFMPEG`, poi `ffmpeg` nel PATH, poi i percorsi di Homebrew
/// (un'app aperta dal Finder non ha /opt/homebrew/bin nel PATH).
pub fn ffmpeg() -> String {
    if let Ok(p) = std::env::var("AZSTEMS_FFMPEG") {
        return p;
    }
    let in_path = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join("ffmpeg").is_file()))
        .unwrap_or(false);
    if !in_path {
        for p in ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"] {
            if Path::new(p).is_file() {
                return p.into();
            }
        }
    }
    "ffmpeg".into()
}

fn is_mp4_family(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    matches!(ext.as_str(), "m4a" | "mp4" | "aac" | "m4v" | "alac")
}

/// Decodifica con ffmpeg (riferimento). `sr = None` tiene la frequenza del file.
pub fn deck_decode_ffmpeg(path: &Path, sr: Option<u32>) -> Result<Vec<f32>> {
    let mut cmd = Command::new(ffmpeg());
    cmd.args(["-nostdin", "-v", "error", "-flags2", "+skip_manual"]);
    if is_mp4_family(path) {
        cmd.args(["-ignore_editlist", "1"]);
    }
    cmd.arg("-i").arg(path);
    cmd.args(["-map", "0:a:0", "-ac", "2"]);
    if let Some(sr) = sr {
        cmd.args(["-ar", &sr.to_string()]);
    }
    cmd.args(["-c:a", "pcm_f32le", "-f", "f32le", "-"]);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| azm::trf!("avvio di {} (ffmpeg installato?)", "starting {} (is ffmpeg installed?)", ffmpeg()))?;
    let mut stderr = child.stderr.take().expect("stderr piped");
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .expect("stdout piped")
        .read_to_end(&mut bytes)?;
    let status = child.wait()?;
    let err = err_thread.join().unwrap_or_default();
    if !status.success() {
        bail!(azm::trf!(
            "ffmpeg non riesce a decodificare {}: {}",
            "ffmpeg cannot decode {}: {}",
            path.display(),
            err.trim()
        ));
    }
    if bytes.len() % 8 != 0 {
        bail!(azm::trf!("ffmpeg: uscita troncata ({} byte) per {}", "ffmpeg: truncated output ({} bytes) for {}", bytes.len(), path.display()));
    }
    if bytes.is_empty() {
        bail!(azm::trf!("{}: nessun audio", "{}: no audio", path.display()));
    }
    Ok(crate::proto::f32_from_le(&bytes))
}

/// ffmpeg disponibile?
pub fn ffmpeg_available() -> bool {
    let f = ffmpeg();
    Path::new(&f).is_file()
        || std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(&f).is_file()))
}

/// PCM interleaved stereo f32 come lo legge il deck. `sr = None` tiene la frequenza del file.
pub fn deck_decode(path: &Path, sr: Option<u32>) -> Result<Vec<f32>> {
    // Prove: AZSEP_DECODER=ffmpeg forza il decoder di riferimento.
    if std::env::var("AZSEP_DECODER").as_deref() == Ok("ffmpeg") {
        return deck_decode_ffmpeg(path, sr);
    }
    match symphonia_decode(path) {
        Ok((pcm, file_sr)) => {
            if pcm.is_empty() {
                bail!(azm::trf!("{}: nessun audio", "{}: no audio", path.display()));
            }
            match sr {
                Some(sr) if sr != file_sr => Ok(resample_poly_stereo(&pcm, file_sr, sr)),
                _ => Ok(pcm),
            }
        }
        Err(e) if ffmpeg_available() => deck_decode_ffmpeg(path, sr)
            .with_context(|| azm::trf!("symphonia: {e:#}; anche ffmpeg fallisce", "symphonia: {e:#}; ffmpeg fails too")),
        Err(e) => Err(e.context(azm::trf!(
            "formato non supportato senza ffmpeg: {}",
            "format not supported without ffmpeg: {}",
            path.display()
        ))),
    }
}

/// Decodifica con symphonia, senza gapless (ritardo dell'encoder mantenuto). Mono → 2 canali;
/// più di 2 canali: errore (si passa a ffmpeg, che fa il downmix come il riferimento).
pub fn symphonia_decode(path: &Path) -> Result<(Vec<f32>, u32)> {
    use symphonia::core::audio::SampleBuffer;
    use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
    use symphonia::core::errors::Error as SErr;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let file = std::fs::File::open(path).with_context(|| azm::trf!("apertura {}", "opening {}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(e) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(e);
    }
    let probed = symphonia::default::get_probe().format(
        &hint,
        mss,
        &FormatOptions { enable_gapless: false, ..Default::default() },
        &MetadataOptions::default(),
    )?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .context(azm::tr!("nessuna traccia audio", "no audio track"))?
        .clone();
    let sr = track.codec_params.sample_rate.context(azm::tr!("frequenza di campionamento sconosciuta", "unknown sample rate"))?;
    let mut dec = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())?;
    let mut out = Vec::new();
    let mut buf: Option<SampleBuffer<f32>> = None;
    loop {
        let pkt = match format.next_packet() {
            Ok(p) => p,
            Err(SErr::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(SErr::ResetRequired) => bail!(azm::tr!("flusso con cambio di formato", "stream changes format")),
            Err(e) => return Err(e.into()),
        };
        if pkt.track_id() != track.id {
            continue;
        }
        let d = match dec.decode(&pkt) {
            Ok(d) => d,
            Err(SErr::DecodeError(_)) => continue, // pacchetto rovinato: come ffmpeg, si va avanti
            Err(e) => return Err(e.into()),
        };
        let spec = *d.spec();
        let ch = spec.channels.count();
        if ch == 0 || ch > 2 {
            bail!(azm::trf!("{ch} canali (serve il downmix di ffmpeg)", "{ch} channels (needs ffmpeg's downmix)"));
        }
        let b = buf.get_or_insert_with(|| SampleBuffer::new(d.capacity() as u64, spec));
        if (b.capacity() as u64) < d.capacity() as u64 * ch as u64 {
            *b = SampleBuffer::new(d.capacity() as u64, spec);
        }
        b.copy_interleaved_ref(d);
        if ch == 2 {
            out.extend_from_slice(b.samples());
        } else {
            for &v in b.samples() {
                out.push(v);
                out.push(v);
            }
        }
    }
    Ok((out, sr))
}

fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, mut k) = (1.0f64, 1.0f64, 1.0f64);
    while term > 1e-17 * sum {
        term *= (x / (2.0 * k)) * (x / (2.0 * k));
        sum += term;
        k += 1.0;
    }
    sum
}

/// `scipy.signal.firwin(numtaps, cutoff, window=("kaiser", beta))` (passa-basso, scalato a DC 1).
fn firwin_kaiser(numtaps: usize, cutoff: f64, beta: f64) -> Vec<f64> {
    let alpha = (numtaps - 1) as f64 / 2.0;
    let i0b = bessel_i0(beta);
    let mut h: Vec<f64> = (0..numtaps)
        .map(|n| {
            let m = n as f64 - alpha;
            let x = cutoff * m;
            let sinc = if x == 0.0 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
            let r = (n as f64 - alpha) / alpha;
            let w = bessel_i0(beta * (1.0 - r * r).max(0.0).sqrt()) / i0b;
            cutoff * sinc * w
        })
        .collect();
    let s: f64 = h.iter().sum();
    h.iter_mut().for_each(|v| *v /= s);
    h
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// `scipy.signal.resample_poly(x, up, down)` (finestra Kaiser 5, padding a zero) su stereo
/// interleaved, come `to_441` dell'encoder Python. Uscita centrata: nessun ritardo.
pub fn resample_poly_stereo(x: &[f32], from: u32, to: u32) -> Vec<f32> {
    let g = gcd(u64::from(from), u64::from(to));
    let (up, down) = ((u64::from(to) / g) as usize, (u64::from(from) / g) as usize);
    let n = x.len() / 2;
    let n_out = (n * up).div_ceil(down);
    let max_rate = up.max(down);
    let half = 10 * max_rate;
    let mut h = firwin_kaiser(2 * half + 1, 1.0 / max_rate as f64, 5.0);
    h.iter_mut().for_each(|v| *v *= up as f64);
    let l = h.len() as isize;
    let pre_pad = down - half % down;
    let pre_remove = (half + pre_pad) / down;
    let mut out = vec![0f32; n_out * 2];
    for m in 0..n_out {
        // y[m] = Σ_q h[c − up·q] · x[q],  c = (m + pre_remove)·down − pre_pad
        let c = ((m + pre_remove) * down) as isize - pre_pad as isize;
        let q0 = ((c - l + 1).max(0) as usize).div_ceil(up);
        let q1 = ((c.max(0) as usize) / up).min(n.saturating_sub(1));
        let (mut a, mut b) = (0f64, 0f64);
        let mut q = q0;
        while q <= q1 {
            let k = c - (up * q) as isize;
            if (0..l).contains(&k) {
                let hk = h[k as usize];
                a += hk * f64::from(x[2 * q]);
                b += hk * f64::from(x[2 * q + 1]);
            }
            q += 1;
        }
        out[2 * m] = a as f32;
        out[2 * m + 1] = b as f32;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_is_centred_and_sized_like_scipy() {
        // impulso a 48 kHz al campione 4800 (0,1 s) -> picco a 4410 a 44,1 kHz
        let n = 48_000;
        let mut x = vec![0f32; n * 2];
        x[4800 * 2] = 1.0;
        x[4800 * 2 + 1] = -1.0;
        let y = resample_poly_stereo(&x, 48_000, 44_100);
        assert_eq!(y.len() / 2, (n * 147).div_ceil(160));
        let peak = (0..y.len() / 2).max_by(|&a, &b| y[2 * a].abs().total_cmp(&y[2 * b].abs())).unwrap();
        assert_eq!(peak, 4410);
        assert!(y[2 * peak + 1] < 0.0);
    }

    #[test]
    fn same_rate_is_identity_length() {
        let x: Vec<f32> = (0..2000).map(|i| (i as f32 * 0.01).sin()).collect();
        let y = resample_poly_stereo(&x, 44_100, 44_100);
        assert_eq!(y.len(), x.len());
    }
}
