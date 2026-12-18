//! DSP dell'encoder AZM: potenza per banda (STFT 2048, hop 441), filtro del basso
//! (sosfiltfilt Butterworth 8° ordine 250 Hz) e decimazione per 42 (resample_poly).
//! Coefficienti in `consts.rs`, generati da scipy (scripts/gen_azm_consts.py).

use realfft::RealFftPlanner;

use crate::consts::{BUTTER_SOS, BUTTER_ZI, DECIM_FIR, FILTFILT_EDGE, HANN};

pub const NFFT: usize = 2048;
pub const NBINS: usize = NFFT / 2 + 1;
pub const A_HOP: usize = 441;

/// Potenza per banda di ogni frame di analisi, somma dei due canali.
/// `x`: interleaved stereo, `n` frame. Frame i centrato sul campione 441·i, padding a
/// riflessione di 1024 campioni (come `dsp.stft_band_power`). Uscita (frame, banda) row-major.
pub fn band_power(x: &[f32], n: usize, edges: &[u16]) -> Vec<f64> {
    assert!(n > NFFT / 2, "traccia troppo corta");
    let nb = edges.len() - 1;
    let half = NFFT / 2;
    let nf = 1 + n / A_HOP;
    let mut planner = RealFftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(NFFT);
    let mut inp = fft.make_input_vec();
    let mut spec = fft.make_output_vec();
    let mut scratch = fft.make_scratch_vec();
    let mut pw = vec![0f64; NBINS];
    let mut out = vec![0f64; nf * nb];
    let reflect = |p: usize| -> usize {
        // indice nel segnale imbottito -> indice originale (numpy "reflect")
        let j = p as isize - half as isize;
        if j < 0 {
            (-j) as usize
        } else if j as usize >= n {
            2 * (n - 1) - j as usize
        } else {
            j as usize
        }
    };
    for i in 0..nf {
        pw.iter_mut().for_each(|v| *v = 0.0);
        let start = i * A_HOP;
        let inside = start >= half && start + NFFT - half <= n;
        for c in 0..2 {
            for t in 0..NFFT {
                let idx = if inside { start + t - half } else { reflect(start + t) };
                // prodotto in f32 come numpy (xp float32 * w float32), FFT in f64
                inp[t] = f64::from(x[idx * 2 + c] * HANN[t]);
            }
            fft.process_with_scratch(&mut inp, &mut spec, &mut scratch)
                .expect("lunghezze FFT");
            for (p, s) in pw.iter_mut().zip(&spec) {
                *p += s.re * s.re + s.im * s.im;
            }
        }
        let row = &mut out[i * nb..(i + 1) * nb];
        for j in 0..nb {
            row[j] = pw[edges[j] as usize..edges[j + 1] as usize].iter().sum();
        }
    }
    out
}

/// `scipy.signal.sosfilt` (forma diretta II trasposta, stesso ordine delle operazioni).
fn sosfilt(x: &mut [f64], x0: f64) {
    let mut z = [[0f64; 2]; BUTTER_SOS.len()];
    for (s, zi) in z.iter_mut().zip(BUTTER_ZI) {
        s[0] = zi[0] * x0;
        s[1] = zi[1] * x0;
    }
    for v in x.iter_mut() {
        let mut cur = *v;
        for (s, c) in z.iter_mut().zip(BUTTER_SOS) {
            let new = c[0] * cur + s[0];
            s[0] = c[1] * cur - c[4] * new + s[1];
            s[1] = c[2] * cur - c[5] * new;
            cur = new;
        }
        *v = cur;
    }
}

/// `scipy.signal.sosfiltfilt(BUTTER_SOS, x)` con padding dispari predefinito, sul canale `c`
/// di un segnale stereo interleaved f32. Un solo buffer f64 (memoria: Mac da 8 GB).
/// Ritorna il buffer esteso; il segnale filtrato è `[FILTFILT_EDGE .. FILTFILT_EDGE + n]`.
pub fn lowpass_filtfilt_channel(x: &[f32], c: usize) -> Vec<f64> {
    let n = x.len() / 2;
    let e = FILTFILT_EDGE;
    assert!(n > e, "segnale troppo corto per sosfiltfilt");
    let at = |i: usize| f64::from(x[2 * i + c]);
    let mut ext = Vec::with_capacity(n + 2 * e);
    for i in 0..e {
        ext.push(2.0 * at(0) - at(e - i));
    }
    ext.extend((0..n).map(at));
    for i in 0..e {
        ext.push(2.0 * at(n - 1) - at(n - 2 - i));
    }
    let x0 = ext[0];
    sosfilt(&mut ext, x0);
    ext.reverse();
    let y0 = ext[0];
    sosfilt(&mut ext, y0);
    ext.reverse();
    ext
}

/// `scipy.signal.resample_poly(x, 1, 42)`: uscita m = Σ_k h[k]·x[42m + 420 − k].
pub fn decimate42(x: &[f64]) -> Vec<f32> {
    const DEC: usize = 42;
    let half = (DECIM_FIR.len() - 1) / 2; // 420
    let n = x.len();
    let n_out = n.div_ceil(DEC);
    (0..n_out)
        .map(|m| {
            let centre = (m * DEC + half) as isize;
            let mut acc = 0f64;
            // k tale che 0 <= centre - k < n
            let k0 = (centre - (n as isize - 1)).max(0) as usize;
            let k1 = (centre as usize).min(DECIM_FIR.len() - 1);
            for k in k0..=k1 {
                acc += DECIM_FIR[k] * x[(centre - k as isize) as usize];
            }
            acc as f32
        })
        .collect()
}
