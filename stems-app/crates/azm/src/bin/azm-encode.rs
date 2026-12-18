//! Prova dell'encoder: azm-encode <traccia> <cartella> <uscita.azm> [prefisso]
//! La cartella contiene mix.f32 (PCM del deck) e <prefisso>{vocals,other,bass,drums}.f32
//! (f32le interleaved stereo 44,1 kHz, stessa linea temporale).

use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};

fn read_f32(p: &Path) -> Result<Vec<f32>> {
    let b = std::fs::read(p).with_context(|| format!("lettura {}", p.display()))?;
    Ok(b.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect())
}

fn main() -> Result<()> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    anyhow::ensure!(a.len() >= 3, "uso: azm-encode <traccia> <cartella> <uscita.azm> [prefisso]");
    let (track, dir, out) = (Path::new(&a[0]), Path::new(&a[1]), Path::new(&a[2]));
    let pre = a.get(3).map(String::as_str).unwrap_or("");
    let length = read_f32(&dir.join("mix.f32"))?.len() / 2;
    let st: Vec<Vec<f32>> = ["vocals", "other", "bass", "drums"]
        .iter()
        .map(|s| read_f32(&dir.join(format!("{pre}{s}.f32"))))
        .collect::<Result<_>>()?;
    let n = st.iter().map(|v| v.len() / 2).min().unwrap_or(0);
    let t = Instant::now();
    let (data, info) = azm::encode(track, length, [&st[0], &st[1], &st[2], &st[3]], n, "stemd htdemucs (fast)")?;
    let dt = t.elapsed().as_secs_f64();
    std::fs::write(out, &data)?;
    println!(
        "{}: {:.0} KB, {} frame, {} bande, encoder {dt:.2} s",
        out.display(),
        data.len() as f64 / 1024.0,
        info.frames,
        info.bands
    );
    Ok(())
}
