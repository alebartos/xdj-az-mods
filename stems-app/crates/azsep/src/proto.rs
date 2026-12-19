//! Protocollo binario tra l'app e il processo figlio di separazione (stdin/stdout).
//!
//! Tutti i numeri little-endian. Audio sempre f32 interleaved stereo 44,1 kHz.
//!
//! figlio → app, all'avvio:   `AZRD`                                (modello caricato)
//! app → figlio:              `AZRQ` u64 frames, frames·2 f32       (separa)
//!                            `AZQT`                                (esci)
//! figlio → app:              `AZBK` u64 frames totali, u64 len, 4 × len·2 f32 nell'ordine
//!                                   [`ROLES`]: un tratto finito, mentre la separazione va avanti
//!                            `AZOK` u64 frames, f64 secondi, u64 picco MLX in byte: finita
//!                            `AZER` u32 lunghezza, messaggio UTF-8

use std::io::{self, Read, Write};

pub const READY: &[u8; 4] = b"AZRD";
pub const REQUEST: &[u8; 4] = b"AZRQ";
pub const QUIT: &[u8; 4] = b"AZQT";
pub const BLOCK: &[u8; 4] = b"AZBK";
pub const OK: &[u8; 4] = b"AZOK";
pub const ERR: &[u8; 4] = b"AZER";

/// Ordine degli stem nelle risposte: lo stesso dell'app Python (`demucs_worker.ROLES`).
/// `harmonic` è la sorgente `other` di htdemucs.
pub const ROLES: [&str; 4] = ["vocals", "harmonic", "bass", "drums"];
/// Sorgente htdemucs per ogni ruolo.
pub const SOURCES: [&str; 4] = ["vocals", "other", "bass", "drums"];

/// Limite di sicurezza: 30 minuti di audio.
pub const MAX_FRAMES: u64 = 30 * 60 * 44_100;

pub fn f32_from_le(bytes: &[u8]) -> Vec<f32> {
    bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

pub fn write_f32s(w: &mut impl Write, v: &[f32]) -> io::Result<()> {
    // A blocchi, per non duplicare in memoria tutto il brano.
    let mut buf = Vec::with_capacity(1 << 16);
    for chunk in v.chunks(1 << 14) {
        buf.clear();
        for x in chunk {
            buf.extend_from_slice(&x.to_le_bytes());
        }
        w.write_all(&buf)?;
    }
    Ok(())
}

pub fn read_f32s(r: &mut impl Read, n: usize) -> io::Result<Vec<f32>> {
    let mut out = Vec::with_capacity(n);
    let mut buf = vec![0u8; 1 << 16];
    let mut left = n * 4;
    while left > 0 {
        let k = left.min(buf.len());
        r.read_exact(&mut buf[..k])?;
        out.extend(
            buf[..k]
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])),
        );
        left -= k;
    }
    Ok(out)
}

pub fn read_tag(r: &mut impl Read) -> io::Result<[u8; 4]> {
    let mut t = [0u8; 4];
    r.read_exact(&mut t)?;
    Ok(t)
}

pub fn read_u64(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

pub fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

pub fn read_f64(r: &mut impl Read) -> io::Result<f64> {
    Ok(f64::from_bits(read_u64(r)?))
}
