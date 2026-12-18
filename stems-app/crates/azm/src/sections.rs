//! Codifica delle sezioni AZM v1 (BAND, MASK, BASW, WAVE, META) e compressione LZMA a blocchi.
//! Equivalente a app/azm/sections.py; specifica: docs/FORMAT-AZM-v1.md §4-5.

use anyhow::{Context, Result, bail};
use liblzma::stream::{Action, Filters, LzmaOptions, PRESET_EXTREME, Status, Stream};

pub const LZ_LC: u8 = 3;
pub const LZ_LP: u8 = 0;
pub const LZ_PB: u8 = 2;
pub const LZ_DICT: u32 = 1 << 16;

/// Proprietà LZMA salvate in ogni sezione compressa: `u8 lc, u8 lp, u8 pb, u8 0, u32 dict`.
pub fn lz_props() -> [u8; 8] {
    let d = LZ_DICT.to_le_bytes();
    [LZ_LC, LZ_LP, LZ_PB, 0, d[0], d[1], d[2], d[3]]
}

fn filters() -> Result<Filters> {
    // come Python: preset 9 | EXTREME, poi lc/lp/pb e dizionario fissati
    let mut opts = LzmaOptions::new_preset(9 | PRESET_EXTREME)?;
    opts.dict_size(LZ_DICT)
        .literal_context_bits(u32::from(LZ_LC))
        .literal_position_bits(u32::from(LZ_LP))
        .position_bits(u32::from(LZ_PB));
    let mut f = Filters::new();
    f.lzma1(&opts);
    Ok(f)
}

/// LZMA1 grezzo (senza header .lzma), come `lzma.compress(..., FORMAT_RAW, LZMA1)`.
pub fn lz_pack(raw: &[u8]) -> Result<Vec<u8>> {
    let mut s = Stream::new_raw_encoder(&filters()?)?;
    let mut out = Vec::with_capacity(raw.len() / 2 + 1024);
    let mut input = raw;
    loop {
        let before = s.total_in();
        if out.capacity() - out.len() < 4096 {
            out.reserve(out.capacity().max(1 << 16));
        }
        let st = s.process_vec(input, &mut out, Action::Finish)?;
        let used = (s.total_in() - before) as usize;
        input = &input[used..];
        if st == Status::StreamEnd {
            return Ok(out);
        }
    }
}

/// Decompressione di un blocco con dimensione nota (per i test).
pub fn lz_unpack(blob: &[u8], size: usize) -> Result<Vec<u8>> {
    let mut s = Stream::new_raw_decoder(&filters()?)?;
    let mut out = Vec::with_capacity(size);
    let mut input = blob;
    while out.len() < size {
        let before = s.total_in();
        let st = s.process_vec(input, &mut out, Action::Run)?;
        input = &input[(s.total_in() - before) as usize..];
        if st == Status::StreamEnd || (input.is_empty() && out.len() < size && st != Status::Ok) {
            break;
        }
        if input.is_empty() && out.len() < size {
            // flusso finito senza marcatore: ancora un giro con Finish
            s.process_vec(input, &mut out, Action::Finish)?;
            break;
        }
    }
    if out.len() < size {
        bail!(crate::trf!("blocco LZMA più corto del dichiarato ({} < {size})", "LZMA block shorter than declared ({} < {size})", out.len()));
    }
    out.truncate(size);
    Ok(out)
}

fn zigzag(d: i16) -> u8 {
    (((d << 1) ^ (d >> 15)) as u16) as u8
}

// ------------------------------------------------------------------ BAND
pub fn pack_band(edges: &[u16]) -> Vec<u8> {
    let mut b = Vec::with_capacity(4 + 2 * edges.len());
    b.extend_from_slice(&((edges.len() - 1) as u16).to_le_bytes());
    b.extend_from_slice(&2048u16.to_le_bytes());
    for e in edges {
        b.extend_from_slice(&e.to_le_bytes());
    }
    b
}

// ------------------------------------------------------------------ blocchi (MASK, BASW)
fn blocked(header: &[u8], raws: &[Vec<u8>]) -> Result<Vec<u8>> {
    let comp: Vec<Vec<u8>> = raws.iter().map(|r| lz_pack(r)).collect::<Result<_>>()?;
    let mut out = Vec::with_capacity(header.len() + 8 + 8 * comp.len() + comp.iter().map(Vec::len).sum::<usize>());
    out.extend_from_slice(header);
    out.extend_from_slice(&lz_props());
    let mut off = 0u32;
    for c in &comp {
        out.extend_from_slice(&off.to_le_bytes());
        out.extend_from_slice(&(c.len() as u32).to_le_bytes());
        off += c.len() as u32;
    }
    for c in &comp {
        out.extend_from_slice(c);
    }
    Ok(out)
}

pub const MASK_HOP: u16 = 882;
pub const BLOCK_FRAMES: usize = 256;

/// `q`: valori 0..15, layout (frame, maschera, banda), maschere nell'ordine bass, vocals', drums'.
pub fn pack_mask(q: &[u8], frames: usize, bands: usize, bits: u8) -> Result<Vec<u8>> {
    const M: usize = 3;
    assert_eq!(q.len(), frames * M * bands);
    let nbk = frames.div_ceil(BLOCK_FRAMES);
    let stride = M * bands;
    let raws: Vec<Vec<u8>> = (0..nbk)
        .map(|k| {
            let a = k * BLOCK_FRAMES;
            let b = (a + BLOCK_FRAMES).min(frames);
            let mut raw = Vec::with_capacity((b - a) * stride);
            for f in a..b {
                for i in 0..stride {
                    let cur = i16::from(q[f * stride + i]);
                    let prev = if f == a { 0 } else { i16::from(q[(f - 1) * stride + i]) };
                    raw.push(zigzag(cur - prev));
                }
            }
            raw
        })
        .collect();
    let mut hdr = Vec::with_capacity(16);
    hdr.extend_from_slice(&(frames as u32).to_le_bytes());
    hdr.extend_from_slice(&MASK_HOP.to_le_bytes());
    hdr.push(bits);
    hdr.push(M as u8);
    hdr.extend_from_slice(&(bands as u16).to_le_bytes());
    hdr.extend_from_slice(&(BLOCK_FRAMES as u16).to_le_bytes());
    hdr.extend_from_slice(&(nbk as u32).to_le_bytes());
    blocked(&hdr, &raws)
}

pub const BASS_DEC: usize = 42;
pub const SCALE_FRAMES: usize = 64;
/// Campioni del basso per blocco (5376) e per scala (1344).
pub const BASS_SPB: usize = BLOCK_FRAMES * MASK_HOP as usize / BASS_DEC;
pub const BASS_SPS: usize = SCALE_FRAMES * MASK_HOP as usize / BASS_DEC;

/// `q`: int8 interleaved (n, ch) a 1050 Hz; `scales`: float16 (n_scale, ch) interleaved.
pub fn pack_basw(q: &[i8], scales: &[half::f16], ch: usize) -> Result<Vec<u8>> {
    let n = q.len() / ch;
    let nbk = n.div_ceil(BASS_SPB);
    let spk = BLOCK_FRAMES / SCALE_FRAMES; // scale per blocco (4)
    let raws: Vec<Vec<u8>> = (0..nbk)
        .map(|k| {
            let mut raw = Vec::new();
            let s0 = (k * spk * ch).min(scales.len());
            let s1 = ((k + 1) * spk * ch).min(scales.len());
            for s in &scales[s0..s1] {
                raw.extend_from_slice(&s.to_le_bytes());
            }
            let a = k * BASS_SPB;
            let b = (a + BASS_SPB).min(n);
            for i in a..b {
                for c in 0..ch {
                    let cur = i16::from(q[i * ch + c]);
                    let prev = if i == a { 0 } else { i16::from(q[(i - 1) * ch + c]) };
                    raw.push(((cur - prev) & 0xFF) as u8);
                }
            }
            raw
        })
        .collect();
    let mut hdr = Vec::with_capacity(16);
    hdr.extend_from_slice(&(BASS_DEC as u16).to_le_bytes());
    hdr.push(ch as u8);
    hdr.push(8);
    hdr.extend_from_slice(&(BLOCK_FRAMES as u16).to_le_bytes());
    hdr.extend_from_slice(&(SCALE_FRAMES as u16).to_le_bytes());
    hdr.extend_from_slice(&(nbk as u32).to_le_bytes());
    hdr.extend_from_slice(&(n as u32).to_le_bytes());
    blocked(&hdr, &raws)
}

// ------------------------------------------------------------------ WAVE, META
/// `peaks`: (4 stem, buckets) row-major.
pub fn pack_wave(peaks: &[u8], n_stems: usize) -> Result<Vec<u8>> {
    let buckets = peaks.len() / n_stems;
    let mut b = Vec::new();
    b.extend_from_slice(&(buckets as u32).to_le_bytes());
    b.extend_from_slice(&(n_stems as u16).to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&lz_props());
    b.extend_from_slice(&lz_pack(peaks)?);
    Ok(b)
}

pub fn pack_meta(items: &[(&str, String)]) -> Result<Vec<u8>> {
    let mut s = String::new();
    for (k, v) in items {
        if k.contains('=') || k.contains('\n') {
            bail!(crate::trf!("chiave META non valida: {k}", "invalid META key: {k}"));
        }
        s.push_str(k);
        s.push('=');
        s.push_str(&v.replace('\n', " "));
        s.push('\n');
    }
    Ok(s.into_bytes())
}

/// Lettura minima di un blocco MASK (per i test di andata e ritorno).
pub fn unpack_mask(b: &[u8]) -> Result<(Vec<u8>, usize, usize)> {
    let rd = |o: usize, n: usize| -> Result<&[u8]> { b.get(o..o + n).context(crate::tr!("MASK troncata", "truncated MASK")) };
    let u32_at = |o: usize| -> Result<u32> { Ok(u32::from_le_bytes(rd(o, 4)?.try_into()?)) };
    let u16_at = |o: usize| -> Result<u16> { Ok(u16::from_le_bytes(rd(o, 2)?.try_into()?)) };
    let frames = u32_at(0)? as usize;
    let m = b[7] as usize;
    let bands = u16_at(8)? as usize;
    let bf = u16_at(10)? as usize;
    let nbk = u32_at(12)? as usize;
    let base = 16 + 8;
    let data0 = base + 8 * nbk;
    let mut out = vec![0u8; frames * m * bands];
    for k in 0..nbk {
        let off = u32_at(base + 8 * k)? as usize;
        let len = u32_at(base + 8 * k + 4)? as usize;
        let n = bf.min(frames - k * bf);
        let raw = lz_unpack(rd(data0 + off, len)?, n * m * bands)?;
        let stride = m * bands;
        for f in 0..n {
            for i in 0..stride {
                let z = i16::from(raw[f * stride + i]);
                let d = (z >> 1) ^ -(z & 1);
                let prev = if f == 0 { 0 } else { i16::from(out[(k * bf + f - 1) * stride + i]) };
                out[(k * bf + f) * stride + i] = (prev + d) as u8;
            }
        }
    }
    Ok((out, frames, bands))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lzma_round_trip() {
        let raw: Vec<u8> = (0..100_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let c = lz_pack(&raw).unwrap();
        assert!(c.len() < raw.len());
        assert_eq!(lz_unpack(&c, raw.len()).unwrap(), raw);
    }

    #[test]
    fn mask_round_trip_across_blocks() {
        let (frames, bands) = (600, 150);
        let q: Vec<u8> = (0..frames * 3 * bands).map(|i| ((i * 31 + i / 450) % 16) as u8).collect();
        let packed = pack_mask(&q, frames, bands, 4).unwrap();
        let (back, f, b) = unpack_mask(&packed).unwrap();
        assert_eq!((f, b), (frames, bands));
        assert_eq!(back, q);
    }
}
