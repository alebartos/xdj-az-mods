//! Contenitore AZM v1: header 64 byte, tabella sezioni, sezioni allineate a 8 byte con CRC-32.
//! Equivalente a app/azm/container.py.

use anyhow::{Result, bail};

pub const MAGIC: &[u8; 8] = b"AZMASK\x00\x01";
pub const VERSION: (u16, u16) = (1, 0);
pub const HEADER_SIZE: usize = 64;
pub const SECT_SIZE: usize = 24;
pub const FLAG_BASW: u32 = 1;
pub const FLAG_BASW_STEREO: u32 = 2;
pub const FLAG_WAVE: u32 = 4;
pub const SR: u32 = 44_100;
pub const MAX_SECTIONS: usize = 16;

pub struct AzmFile {
    pub length: i64,
    pub offset: i32,
    pub fingerprint: u64,
    pub flags: u32,
    /// (tipo, dati) nell'ordine di scrittura
    pub sections: Vec<([u8; 4], Vec<u8>)>,
}

fn crc32(b: &[u8]) -> u32 {
    crc32fast::hash(b)
}

pub fn write_azm(f: &AzmFile) -> Result<Vec<u8>> {
    // stesso ordine di Python: BAND, MASK, BASW, WAVE, META, poi gli altri
    let known: [&[u8; 4]; 5] = [b"BAND", b"MASK", b"BASW", b"WAVE", b"META"];
    let mut order: Vec<&([u8; 4], Vec<u8>)> = Vec::new();
    for k in known {
        order.extend(f.sections.iter().filter(|(t, _)| t == k));
    }
    order.extend(f.sections.iter().filter(|(t, _)| !known.contains(&t)));
    if order.len() > MAX_SECTIONS {
        bail!(crate::tr!("troppe sezioni", "too many sections"));
    }

    let mut pos = HEADER_SIZE + SECT_SIZE * order.len();
    let mut table = Vec::with_capacity(SECT_SIZE * order.len());
    let mut blobs = Vec::new();
    for (t, data) in &order {
        table.extend_from_slice(t);
        table.extend_from_slice(&(pos as u64).to_le_bytes());
        table.extend_from_slice(&(data.len() as u64).to_le_bytes());
        table.extend_from_slice(&crc32(data).to_le_bytes());
        blobs.extend_from_slice(data);
        pos += data.len();
        let pad = (8 - pos % 8) % 8;
        blobs.extend(std::iter::repeat_n(0u8, pad));
        pos += pad;
    }

    let mut h = Vec::with_capacity(HEADER_SIZE);
    h.extend_from_slice(MAGIC);
    h.extend_from_slice(&VERSION.0.to_le_bytes());
    h.extend_from_slice(&VERSION.1.to_le_bytes());
    h.extend_from_slice(&f.flags.to_le_bytes());
    h.extend_from_slice(&SR.to_le_bytes());
    h.extend_from_slice(&f.length.to_le_bytes());
    h.extend_from_slice(&f.offset.to_le_bytes());
    h.extend_from_slice(&f.fingerprint.to_le_bytes());
    h.extend_from_slice(&(order.len() as u32).to_le_bytes());
    debug_assert_eq!(h.len(), 44);
    let crc = crc32(&h);
    h.extend_from_slice(&crc.to_le_bytes());
    h.extend_from_slice(&[0u8; 16]);

    let mut out = h;
    out.extend_from_slice(&table);
    out.extend_from_slice(&blobs);
    Ok(out)
}

/// Lettura minima (per i test): sezioni con CRC valido.
pub fn read_sections(data: &[u8]) -> Result<Vec<([u8; 4], Vec<u8>)>> {
    if data.len() < HEADER_SIZE || &data[..8] != MAGIC {
        bail!(crate::tr!("non è un file AZM", "not an AZM file"));
    }
    if crc32(&data[..44]) != u32::from_le_bytes(data[44..48].try_into()?) {
        bail!(crate::tr!("CRC dell'header errato", "bad header CRC"));
    }
    let n = u32::from_le_bytes(data[40..44].try_into()?) as usize;
    let mut out = Vec::new();
    for i in 0..n {
        let e = &data[HEADER_SIZE + i * SECT_SIZE..HEADER_SIZE + (i + 1) * SECT_SIZE];
        let off = u64::from_le_bytes(e[4..12].try_into()?) as usize;
        let len = u64::from_le_bytes(e[12..20].try_into()?) as usize;
        let crc = u32::from_le_bytes(e[20..24].try_into()?);
        let blob = data.get(off..off + len).unwrap_or_default();
        if blob.len() == len && crc32(blob) == crc {
            out.push((e[..4].try_into()?, blob.to_vec()));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_and_sections() {
        let f = AzmFile {
            length: 44_100,
            offset: 0,
            fingerprint: 0x1234,
            flags: FLAG_BASW,
            sections: vec![(*b"META", b"a=b\n".to_vec()), (*b"BAND", vec![1, 2, 3])],
        };
        let data = write_azm(&f).unwrap();
        assert_eq!(&data[..8], MAGIC);
        let s = read_sections(&data).unwrap();
        // ordine canonico: BAND prima di META; sezioni allineate a 8 byte
        assert_eq!(&s[0].0, b"BAND");
        assert_eq!(s[1].1, b"a=b\n");
        let mut bad = data.clone();
        bad[20] ^= 1;
        assert!(read_sections(&bad).is_err(), "CRC dell'header deve fallire");
    }
}
