//! Lettura di una chiavetta rekordbox (OneLibrary, `exportLibrary.db`). Sola lettura.
//! Equivalente a app/rbusb.py.
//!
//! Il database viene aperto da una copia privata in `<data>/tmp`, quindi la chiavetta non viene
//! mai scritta. È cifrato con SQLCipher 4 (parametri predefiniti); la chiave è quella che usa
//! pyrekordbox (stesso blob offuscato, stessa deoffuscazione).
//! Nomi delle cartelle di stem come AZ-MODS docs/STEMS-FORMAT.md.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use azm::{tr, trf};
use serde::Serialize;

pub const DB_REL: &str = "PIONEER/rekordbox/exportLibrary.db";
pub const MASK_FILE: &str = "stems.azm";

/// Blob di pyrekordbox (onelibrary/database.py), base85 + XOR + zlib.
const BLOB: &[u8] = b"PN_1dH8$oLJY)16j_RvM6qphWw`476>;C1cWmI#se(PG`j}~xAjlufj?`#0i{;=glh(SkW)y0>n?YEiD`l%t(";
const BLOB_KEY: &[u8] = b"657f48f84c437cc1";

#[derive(Debug, Clone, Serialize)]
pub struct Track {
    pub id: i64,
    pub title: String,
    /// relativo alla chiavetta, con `/`, come nel database
    pub path: String,
    pub size: i64,
    pub length_s: i64,
    pub sample_rate: i64,
    pub key: String,
    /// None = il nome non può avere stem
    pub folder: Option<String>,
    /// none | azm | ogg | both | empty | n/a
    pub status: String,
    pub engine: String,
    pub created: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Playlist {
    pub id: i64,
    pub name: String,
    pub folder: bool,
    pub tracks: Vec<i64>,
    pub children: Vec<Playlist>,
    #[serde(skip)]
    parent: i64,
    #[serde(skip)]
    seq: i64,
}

impl Playlist {
    /// Solo per dati di esempio (rendering di prova dell'interfaccia).
    #[doc(hidden)]
    pub fn demo(id: i64, name: &str, folder: bool, tracks: Vec<i64>, children: Vec<Playlist>) -> Self {
        Self { id, name: name.into(), folder, tracks, children, parent: 0, seq: 0 }
    }
}

fn b85decode(s: &[u8]) -> Result<Vec<u8>> {
    // alfabeto RFC 1924, come base64.b85decode di Python
    const ALPHA: &[u8] =
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";
    let mut val = [255u8; 256];
    for (i, &c) in ALPHA.iter().enumerate() {
        val[c as usize] = i as u8;
    }
    let pad = (5 - s.len() % 5) % 5;
    let mut buf = s.to_vec();
    buf.extend(std::iter::repeat_n(b'~', pad));
    let mut out = Vec::with_capacity(buf.len() / 5 * 4);
    for ch in buf.chunks(5) {
        let mut acc: u64 = 0;
        for &c in ch {
            let v = val[c as usize];
            if v == 255 {
                bail!(tr!("base85 non valido", "invalid base85"));
            }
            acc = acc * 85 + u64::from(v);
        }
        out.extend_from_slice(&(acc as u32).to_be_bytes());
    }
    out.truncate(out.len() - pad);
    Ok(out)
}

/// Chiave SQLCipher di OneLibrary.
pub fn db_key() -> Result<String> {
    let data = b85decode(BLOB)?;
    let x: Vec<u8> = data
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ BLOB_KEY[i % BLOB_KEY.len()])
        .collect();
    let mut s = String::new();
    flate2::read::ZlibDecoder::new(&x[..]).read_to_string(&mut s)?;
    Ok(s)
}

pub fn track_key(path: &str) -> String {
    let p = path.replace('\\', "/");
    let name = p.rsplit('/').next().unwrap_or("");
    match name.rfind('.') {
        Some(i) => name[..i].to_owned(),
        None => name.to_owned(),
    }
}

const DEVICE_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Nome della cartella di stem per una chiave, o None se la chiave non può avere stem.
pub fn stem_folder(key: &str) -> Option<String> {
    let bad = |c: char| matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || (c as u32) < 0x20;
    if key.trim().is_empty() || key.starts_with('.') || key.chars().any(bad) {
        return None;
    }
    let base = key.split('.').next().unwrap_or("").trim_end_matches(' ').to_uppercase();
    if key.ends_with('.') || key.ends_with(' ') || DEVICE_NAMES.contains(&base.as_str()) {
        return Some(format!("{key}_"));
    }
    Some(key.to_owned())
}

/// CRC-32 del percorso relativo (senza `/` iniziale), 8 cifre esadecimali.
pub fn crc_suffix(path: &str) -> String {
    format!("{:08x}", crc32fast::hash(path.trim_start_matches('/').as_bytes()))
}

/// Volumi montati con una libreria rekordbox.
pub fn find_usbs() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir("/Volumes")
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    v.sort();
    v.into_iter().filter(|p| p.join(DB_REL).is_file()).collect()
}

/// Cartella STEMS (nome confrontato ignorando il maiuscolo).
pub fn stems_dir(root: &Path) -> Option<PathBuf> {
    fs::read_dir(root).ok()?.flatten().find_map(|e| {
        let n = e.file_name().to_string_lossy().to_uppercase();
        (n == "STEMS" && e.path().is_dir()).then(|| e.path())
    })
}

/// engine/created dalla sezione META di uno stems.azm (solo header, tabella e META).
pub fn azm_meta(path: &Path) -> (String, String) {
    let r = (|| -> Result<(String, String)> {
        let data = fs::read(path)?;
        let secs = azm::container::read_sections(&data)?;
        let meta = secs
            .iter()
            .find(|(t, _)| t == b"META")
            .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        let get = |k: &str| {
            meta.lines()
                .find_map(|l| l.split_once('=').filter(|(a, _)| *a == k).map(|(_, v)| v.to_owned()))
                .unwrap_or_default()
        };
        Ok((get("engine"), get("created")))
    })();
    r.unwrap_or_else(|_| ("?".into(), String::new()))
}

fn open_copy(root: &Path, tmp_dir: &Path) -> Result<(rusqlite::Connection, PathBuf)> {
    let src = root.join(DB_REL);
    let d = tmp_dir.join(format!("rbusb-{}-{}", std::process::id(), crate::rand_hex(4)));
    fs::create_dir_all(&d)?;
    let dst = d.join("exportLibrary.db");
    fs::copy(&src, &dst).with_context(|| trf!("copia di {}", "copying {}", src.display()))?;
    let c = rusqlite::Connection::open_with_flags(&dst, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    c.pragma_update(None, "key", db_key()?)?;
    c.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
        .context(tr!("libreria rekordbox non leggibile (chiave o formato)", "rekordbox library not readable (key or format)"))?;
    Ok((c, d))
}

/// Tracce e albero delle playlist. `stems_root`: dove cercare STEMS/ (la chiavetta, oppure lo
/// specchio di prova in modalità prova).
pub fn load(root: &Path, stems_root: &Path, tmp_dir: &Path) -> Result<(HashMap<i64, Track>, Vec<Playlist>)> {
    let (c, tmpd) = open_copy(root, tmp_dir)?;
    let res = (|| -> Result<_> {
        let mut tracks = HashMap::new();
        let mut st = c.prepare("SELECT content_id, title, path, fileSize, length, samplingRate FROM content")?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<i64>>(4)?,
                r.get::<_, Option<i64>>(5)?,
            ))
        })?;
        for row in rows {
            let (id, title, path, size, len, sr) = row?;
            let path = path.unwrap_or_default().replace('\\', "/");
            let key = track_key(&path);
            tracks.insert(id, Track {
                id,
                title: title.unwrap_or_default(),
                folder: stem_folder(&key),
                key,
                path,
                size: size.unwrap_or(0),
                length_s: len.unwrap_or(0),
                sample_rate: sr.unwrap_or(0),
                status: "none".into(),
                engine: String::new(),
                created: String::new(),
            });
        }
        let mut pls: HashMap<i64, Playlist> = HashMap::new();
        let mut st = c.prepare("SELECT playlist_id, name, attribute, playlist_id_parent, sequenceNo FROM playlist")?;
        for row in st.query_map([], |r| {
            Ok(Playlist {
                id: r.get(0)?,
                name: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                folder: r.get::<_, Option<i64>>(2)? == Some(1),
                parent: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                seq: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                tracks: Vec::new(),
                children: Vec::new(),
            })
        })? {
            let p = row?;
            pls.insert(p.id, p);
        }
        let mut entries: HashMap<i64, Vec<(i64, i64)>> = HashMap::new();
        let mut st = c.prepare("SELECT playlist_id, content_id, sequenceNo FROM playlist_content")?;
        for row in st.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<i64>>(2)?.unwrap_or(0)))
        })? {
            let (pid, cid, seq) = row?;
            if pls.contains_key(&pid) {
                entries.entry(pid).or_default().push((seq, cid));
            }
        }
        for (pid, mut v) in entries {
            v.sort();
            pls.get_mut(&pid).unwrap().tracks = v.into_iter().map(|(_, c)| c).collect();
        }
        Ok((tracks, build_tree(pls)))
    })();
    drop(c);
    let _ = fs::remove_dir_all(&tmpd);
    let (mut tracks, tree) = res?;
    set_status(&mut tracks, stems_root);
    Ok((tracks, tree))
}

fn build_tree(mut pls: HashMap<i64, Playlist>) -> Vec<Playlist> {
    // come Python: ordinate per sequenceNo (ordinamento stabile), poi appese al genitore
    let mut order: Vec<(i64, i64)> = pls.values().map(|p| (p.seq, p.id)).collect();
    order.sort_by_key(|&(seq, _)| seq);
    let ids: Vec<i64> = order.iter().map(|&(_, id)| id).collect();
    let mut kids: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut roots = Vec::new();
    for &id in &ids {
        let parent = pls[&id].parent;
        if pls.contains_key(&parent) && parent != id {
            kids.entry(parent).or_default().push(id);
        } else {
            roots.push(id);
        }
    }
    fn take(id: i64, pls: &mut HashMap<i64, Playlist>, kids: &HashMap<i64, Vec<i64>>, depth: usize) -> Option<Playlist> {
        let mut p = pls.remove(&id)?;
        if depth < 64 {
            for &k in kids.get(&id).map(Vec::as_slice).unwrap_or(&[]) {
                if let Some(c) = take(k, pls, kids, depth + 1) {
                    p.children.push(c);
                }
            }
        }
        Some(p)
    }
    roots.into_iter().filter_map(|id| take(id, &mut pls, &kids, 0)).collect()
}

fn set_status(tracks: &mut HashMap<i64, Track>, stems_root: &Path) {
    let mut entries: HashMap<String, PathBuf> = HashMap::new();
    let sd = stems_dir(stems_root);
    if let Some(sd) = &sd {
        for e in fs::read_dir(sd).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if !n.starts_with('.') && e.path().is_dir() {
                entries.insert(n.to_lowercase(), e.path());
            }
        }
    }
    for t in tracks.values_mut() {
        let Some(folder) = t.folder.clone() else {
            t.status = "n/a".into();
            continue;
        };
        for name in [folder, format!("{}_", t.key), format!("{}-{}", t.key, crc_suffix(&t.path))] {
            // macOS elenca i nomi accentati in forma scomposta (NFD), rekordbox li ha composti (NFC):
            // se l'elenco non li trova, si apre il percorso, che il filesystem risolve comunque
            let direct = sd.as_ref().map(|sd| sd.join(&name)).filter(|p| p.is_dir());
            let Some(d) = entries.get(&name.to_lowercase()).cloned().or(direct) else { continue };
            // cartella di un'altra canzone con lo stesso nome file (il set giusto è nella variante -crc)
            let src = fs::read(d.join("source.json")).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
            if let Some(file) = src.as_ref().and_then(|v| v.get("file")?.as_str())
                && file.to_lowercase() != t.path.trim_start_matches('/').to_lowercase()
            {
                continue;
            }
            let files: Vec<String> = fs::read_dir(&d)
                .map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
                .unwrap_or_default();
            let azm = files.iter().find(|f| f.to_lowercase() == MASK_FILE);
            let ogg = files.iter().any(|f| f.to_lowercase().ends_with(".ogg"));
            t.status = match (azm.is_some(), ogg) {
                (true, true) => "both",
                (true, false) => "azm",
                (false, true) => "ogg",
                _ => "empty",
            }
            .into();
            if let Some(f) = azm {
                (t.engine, t.created) = azm_meta(&d.join(f));
            }
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_and_folders() {
        assert_eq!(track_key("/Contents/A/Song One.mp3"), "Song One");
        assert_eq!(track_key("Contents\\B\\x.y.m4a"), "x.y");
        assert_eq!(stem_folder("Song").as_deref(), Some("Song"));
        assert_eq!(stem_folder("CON").as_deref(), Some("CON_"));
        assert_eq!(stem_folder("Ends with dot.").as_deref(), Some("Ends with dot._"));
        assert_eq!(stem_folder("a:b"), None);
        assert_eq!(stem_folder(".hidden"), None);
        // valore di Python: zlib.crc32(b"Contents/B/Song One.mp3")
        assert_eq!(crc_suffix("/Contents/B/Song One.mp3"), "cb9a5181");
    }

    #[test]
    fn onelibrary_key_like_pyrekordbox() {
        assert!(db_key().unwrap().starts_with("r8gd"));
    }
}
