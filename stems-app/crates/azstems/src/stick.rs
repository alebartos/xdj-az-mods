//! Scrittura di un set AZM sulla chiavetta (regole AZ-MODS docs/STEMS-FORMAT.md).
//! Equivalente a app/azm/stick.py.
//!
//! `<stick>/STEMS/<folder>/stems.azm` + `source.json`; `<folder>` = `<key>`, `<key>_` oppure
//! `<key>-XXXXXXXX` quando `<key>` contiene già un'altra canzone. Mai toccati audio e database.
//! Scrittura atomica: cartella nuova → `STEMS/.azm-<casuale>/` + un rename; cartella esistente
//! della stessa canzone → `<nome>.tmp` + rename per file. Rimossi i file AppleDouble `._*`.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use azm::{tr, trf};

use crate::library::{crc_suffix, stem_folder, track_key};

pub const AZM_NAME: &str = "stems.azm";

/// Stringa JSON come `json.dumps` di Python (ensure_ascii: non-ASCII come \uXXXX).
fn py_json_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            '\u{8}' => o.push_str("\\b"),
            '\u{c}' => o.push_str("\\f"),
            c if (c as u32) < 0x20 || (c as u32) > 0x7f => {
                let mut buf = [0u16; 2];
                for u in c.encode_utf16(&mut buf) {
                    o.push_str(&format!("\\u{u:04x}"));
                }
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// `source.json` byte per byte come stick.py.
pub fn source_json(track_abs: &Path, track_rel: &str, fp: u64) -> Result<Vec<u8>> {
    let md = fs::metadata(track_abs)?;
    let mtime = md
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
        .trunc() as i64;
    Ok(format!(
        "{{\"file\": {}, \"size\": {}, \"mtime\": {mtime}, \"fp\": \"fnv1a64:{fp:016x}\"}}\n",
        py_json_str(track_rel.trim_start_matches('/')),
        md.len()
    )
    .into_bytes())
}

fn stems_root(stick: &Path) -> Result<PathBuf> {
    if let Some(p) = crate::library::stems_dir(stick) {
        return Ok(p);
    }
    let p = stick.join("STEMS");
    fs::create_dir(&p).with_context(|| trf!("creazione {}", "creating {}", p.display()))?;
    Ok(p)
}

/// Some(true) stessa canzone, Some(false) un'altra, None identità sconosciuta.
fn same_song(folder: &Path, track_rel: &str, size: u64) -> Option<bool> {
    let d: serde_json::Value = serde_json::from_slice(&fs::read(folder.join("source.json")).ok()?).ok()?;
    let file = d.get("file").and_then(|v| v.as_str()).unwrap_or("");
    let same = file.to_lowercase() == track_rel.trim_start_matches('/').to_lowercase()
        && d.get("size").and_then(serde_json::Value::as_u64) == Some(size);
    Some(same)
}

fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    let mut f = File::create(path).with_context(|| trf!("scrittura {}", "writing {}", path.display()))?;
    f.write_all(data)?;
    f.sync_all()?;
    Ok(())
}

fn fsync_dir(d: &Path) {
    if let Ok(f) = File::open(d) {
        let _ = f.sync_all();
    }
}

fn clean_appledouble(d: &Path, names: &[String]) {
    for n in names {
        let p = d.join(format!("._{n}"));
        if p.exists() {
            let _ = fs::remove_file(p);
        }
    }
}

/// Rimuove i resti di una scrittura interrotta (cartelle di staging `.azm-*`).
pub fn cleanup_staging(stick: &Path) -> Result<()> {
    let root = stems_root(stick)?;
    for e in fs::read_dir(&root)?.flatten() {
        if e.file_name().to_string_lossy().starts_with(".azm-") {
            let _ = fs::remove_dir_all(e.path());
        }
    }
    Ok(())
}

/// Scrive `stems.azm` + `source.json`; ritorna la cartella scritta.
pub fn write_set(stick: &Path, track_rel: &str, track_abs: &Path, azm: &[u8], fp: u64) -> Result<PathBuf> {
    let key = track_key(track_rel);
    let Some(base) = stem_folder(&key) else {
        bail!(trf!("il nome della traccia non può avere stem: {track_rel}", "this track name cannot have stems: {track_rel}"));
    };
    let root = stems_root(stick)?;
    let size = fs::metadata(track_abs)?.len();
    let existing: std::collections::HashMap<String, String> = fs::read_dir(&root)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with('.'))
        .map(|n| (n.to_lowercase(), n))
        .collect();
    let alt = format!("{key}-{}", crc_suffix(track_rel));
    // nomi accentati: l'elenco di macOS è NFD, `base` NFC; il percorso diretto li trova comunque
    let found = existing.get(&base.to_lowercase()).cloned().or_else(|| root.join(&base).is_dir().then(|| base.clone()));
    let target = match found {
        None => base,
        Some(e0) if same_song(&root.join(&e0), track_rel, size) != Some(false) => e0,
        Some(_) => existing.get(&alt.to_lowercase()).cloned().unwrap_or(alt),
    };
    let files: [(String, Vec<u8>); 2] = [
        (AZM_NAME.into(), azm.to_vec()),
        ("source.json".into(), source_json(track_abs, track_rel, fp)?),
    ];
    let names: Vec<String> = files.iter().map(|(n, _)| n.clone()).collect();
    let dest = root.join(&target);
    if dest.is_dir() {
        for (n, data) in &files {
            let tmp = dest.join(format!("{n}.tmp"));
            write_file(&tmp, data)?;
            fs::rename(&tmp, dest.join(n))?;
        }
        // la cache dell'inviluppo AZ-MODS non vale più se non ci sono .ogg
        let env = dest.join("azstem.env");
        let has_ogg = fs::read_dir(&dest)?
            .flatten()
            .any(|e| e.file_name().to_string_lossy().to_lowercase().ends_with(".ogg"));
        if env.exists() && !has_ogg {
            fs::remove_file(env)?;
        }
        let mut all = names.clone();
        all.extend(names.iter().map(|n| format!("{n}.tmp")));
        clean_appledouble(&dest, &all);
        fsync_dir(&dest);
    } else {
        let stage_name = format!(".azm-{}", crate::rand_hex(4));
        let stage = root.join(&stage_name);
        fs::create_dir(&stage)?;
        for (n, data) in &files {
            write_file(&stage.join(n), data)?;
        }
        clean_appledouble(&stage, &names);
        fsync_dir(&stage);
        fs::rename(&stage, &dest)?;
        // macOS su FAT sposta il ._ della cartella con il rename: via anche ._<cartella>
        clean_appledouble(&root, &[stage_name, target.clone()]);
        fsync_dir(&root);
    }
    Ok(dest)
}

#[cfg(test)]
mod tests {
    #[test]
    fn json_like_python() {
        assert_eq!(super::py_json_str("Canción \"x\" 日"), "\"Canci\\u00f3n \\\"x\\\" \\u65e5\"");
        assert_eq!(super::py_json_str("emoji 🎵"), "\"emoji \\ud83c\\udfb5\"");
    }
}

// ---------------------------------------------------------------------- copia dalla prova
/// Esito previsto per un set della chiavetta di prova.
#[derive(Debug, Clone, PartialEq)]
pub enum ExportStatus {
    /// da copiare: sulla chiavetta non c'è
    New,
    /// da copiare: sulla chiavetta c'è un stems.azm diverso
    Update,
    /// già identico sulla chiavetta
    Same,
    /// la traccia non è (più) sulla chiavetta
    TrackMissing,
    /// la traccia sulla chiavetta è diversa da quella separata (dimensione o impronta)
    TrackChanged,
    /// set incompleto o source.json illeggibile
    Invalid(String),
}

#[derive(Debug, Clone)]
pub struct ExportItem {
    pub folder: String,
    pub track_rel: String,
    pub status: ExportStatus,
}

fn read_source(dir: &Path) -> Result<(String, u64, u64)> {
    let v: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("source.json"))?)?;
    let file = v.get("file").and_then(|x| x.as_str()).context(tr!("source.json senza file", "source.json without file"))?.to_owned();
    let size = v.get("size").and_then(serde_json::Value::as_u64).context(tr!("source.json senza size", "source.json without size"))?;
    let fp = v
        .get("fp")
        .and_then(|x| x.as_str())
        .and_then(|s| s.strip_prefix("fnv1a64:"))
        .and_then(|h| u64::from_str_radix(h, 16).ok())
        .context(tr!("source.json senza fp", "source.json without fp"))?;
    Ok((file, size, fp))
}

/// Cosa succederebbe copiando i set della chiavetta di prova `mirror` sulla chiavetta `stick`.
/// Solo letture (sulla chiavetta: esistenza, dimensione e 192 KB per l'impronta).
pub fn plan_export(mirror: &Path, stick: &Path) -> Result<Vec<ExportItem>> {
    let Some(src_root) = crate::library::stems_dir(mirror) else { return Ok(Vec::new()) };
    let dst_root = crate::library::stems_dir(stick);
    let mut out = Vec::new();
    let mut dirs: Vec<_> = fs::read_dir(&src_root)?.flatten().filter(|e| e.path().is_dir()).collect();
    dirs.sort_by_key(|e| e.file_name());
    for e in dirs {
        let folder = e.file_name().to_string_lossy().into_owned();
        if folder.starts_with('.') {
            continue;
        }
        let dir = e.path();
        let (file, size, fp) = match read_source(&dir) {
            Ok(x) if dir.join(AZM_NAME).is_file() => x,
            Ok(_) => {
                out.push(ExportItem { folder, track_rel: String::new(), status: ExportStatus::Invalid(tr!("manca stems.azm", "stems.azm missing").into()) });
                continue;
            }
            Err(e) => {
                out.push(ExportItem { folder, track_rel: String::new(), status: ExportStatus::Invalid(format!("{e:#}")) });
                continue;
            }
        };
        let track = stick.join(&file);
        let status = match fs::metadata(&track) {
            Err(_) => ExportStatus::TrackMissing,
            Ok(m) if m.len() != size => ExportStatus::TrackChanged,
            Ok(_) if azm::fingerprint(&track).ok() != Some(fp) => ExportStatus::TrackChanged,
            Ok(_) => {
                // il file system della chiavetta risolve maiuscole e forma Unicode (NFC/NFD) del nome:
                // un confronto tra stringhe darebbe "nuovo" per i nomi con accenti già presenti
                let current = dst_root.as_ref().map(|r| r.join(&folder)).filter(|c| c.is_dir());
                match current.map(|c| fs::read(c.join(AZM_NAME))) {
                    Some(Ok(b)) if b == fs::read(dir.join(AZM_NAME))? => ExportStatus::Same,
                    Some(Ok(_)) => ExportStatus::Update,
                    _ => ExportStatus::New,
                }
            }
        };
        out.push(ExportItem { folder, track_rel: file, status });
    }
    Ok(out)
}

/// Copia un set della chiavetta di prova sulla chiavetta vera (stesse regole e stessa scrittura
/// atomica di [`write_set`]; source.json rigenerato dal file sulla chiavetta).
pub fn export_one(mirror: &Path, stick: &Path, item: &ExportItem) -> Result<PathBuf> {
    let src_root = crate::library::stems_dir(mirror).context(tr!("manca STEMS nella chiavetta di prova", "STEMS missing in the test stick"))?;
    let dir = src_root.join(&item.folder);
    let (file, _, fp) = read_source(&dir)?;
    let azm = fs::read(dir.join(AZM_NAME))?;
    write_set(stick, &file, &stick.join(&file), &azm, fp)
}

// ---------------------------------------------------------------------- modulo AZ-MODS
/// Stato del modulo (set AZ-MODS con il nostro azstem.so) sulla chiavetta.
#[derive(Debug, Clone, PartialEq)]
pub enum ModsStatus {
    /// l'app non ha il set (pacchetto incompleto)
    NoSource,
    /// MODS/ manca: da copiare
    New,
    /// MODS/ c'è ma diverso (per esempio il set ufficiale): da sostituire, il vecchio resta in MODS.old-*
    Update,
    /// già identico
    Same,
}

/// File del set sorgente: percorsi relativi con `/`, ordinati. Esclusi i nascosti (`.`, `._*`).
fn mods_files(src: &Path) -> Result<Vec<String>> {
    fn walk(root: &Path, d: &Path, out: &mut Vec<String>) -> Result<()> {
        for e in fs::read_dir(d)?.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.starts_with('.') {
                continue;
            }
            let p = e.path();
            if p.is_dir() {
                walk(root, &p, out)?;
            } else {
                out.push(p.strip_prefix(root)?.to_string_lossy().replace('\\', "/"));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(src, src, &mut out)?;
    out.sort();
    Ok(out)
}

/// Confronta il set `src` con `<stick>/MODS`. Solo letture.
pub fn plan_mods(src: &Path, stick: &Path) -> Result<ModsStatus> {
    if !src.join("azstem.so").is_file() {
        return Ok(ModsStatus::NoSource);
    }
    let dst = stick.join("MODS");
    if !dst.is_dir() {
        return Ok(ModsStatus::New);
    }
    for rel in mods_files(src)? {
        if rel == "mods.on" {
            continue; // l'utente può averli spenti (mods.off): install_mods lo rispetta
        }
        if fs::read(dst.join(&rel)).ok() != Some(fs::read(src.join(&rel))?) {
            return Ok(ModsStatus::Update);
        }
    }
    Ok(ModsStatus::Same)
}

/// Mette il set `src` in `<stick>/MODS`: copia in `.azmods-<casuale>/`, sposta il MODS/ esistente in
/// `MODS.old-<secondi>` (si torna indietro rinominandolo) e rinomina la copia in MODS/.
/// Se il vecchio MODS/ aveva i mod spenti (`mods.off` o `disable`) restano spenti. Tutto ciò che
/// il vecchio MODS/ ha fuori dal set (`ssh.enable`, `authorized_keys`, `.deck-info`, `community/`…)
/// viene riportato nel nuovo.
/// Ritorna il nome della cartella di backup, se c'era un MODS/.
pub fn install_mods(src: &Path, stick: &Path) -> Result<Option<String>> {
    let files = mods_files(src)?;
    if !files.iter().any(|f| f == "azstem.so") {
        bail!(trf!("set del modulo incompleto in {}", "incomplete module set in {}", src.display()));
    }
    let stage_name = format!(".azmods-{}", crate::rand_hex(4));
    let stage = stick.join(&stage_name);
    fs::create_dir(&stage).with_context(|| trf!("creazione {}", "creating {}", stage.display()))?;
    let res = (|| -> Result<Option<String>> {
        let dst = stick.join("MODS");
        let off: Vec<&str> = ["mods.off", "disable"].into_iter().filter(|n| dst.join(n).exists()).collect();
        for rel in &files {
            if rel == "mods.on" && !off.is_empty() {
                continue;
            }
            let to = stage.join(rel);
            if let Some(d) = to.parent() {
                fs::create_dir_all(d)?;
            }
            write_file(&to, &fs::read(src.join(rel))?)?;
        }
        if dst.is_dir() {
            // primo livello del set: file e cartelle (es. "deck") che il set sostituisce per intero
            let top: std::collections::HashSet<&str> = files.iter().map(|f| f.split('/').next().unwrap_or(f)).collect();
            for e in fs::read_dir(&dst)?.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if top.contains(n.as_str()) || n == "mods.on" && !off.is_empty() || n.starts_with("._") {
                    continue;
                }
                copy_tree(&e.path(), &stage.join(&n))?;
            }
        }
        fsync_dir(&stage);
        let mut backup = None;
        if dst.exists() {
            let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let name = format!("MODS.old-{secs}");
            fs::rename(&dst, stick.join(&name)).context(tr!("spostamento del vecchio MODS", "moving the old MODS"))?;
            backup = Some(name);
        }
        fs::rename(&stage, &dst).context(tr!("rename della copia in MODS", "renaming the copy to MODS"))?;
        clean_appledouble(stick, &[stage_name.clone(), "MODS".into()]);
        fsync_dir(stick);
        Ok(backup)
    })();
    if res.is_err() && stage.exists() {
        let _ = fs::remove_dir_all(&stage);
    }
    res
}

/// Copia file o cartella (ricorsiva), senza i file AppleDouble `._*`.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    if from.is_dir() {
        fs::create_dir_all(to)?;
        for e in fs::read_dir(from)?.flatten() {
            let n = e.file_name();
            if !n.to_string_lossy().starts_with("._") {
                copy_tree(&e.path(), &to.join(n))?;
            }
        }
        Ok(())
    } else {
        write_file(to, &fs::read(from)?)
    }
}

#[cfg(test)]
mod mods_tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        // sull'SSD del progetto, mai nel disco interno
        let d = crate::config::project_dir().join("target/test-tmp").join(format!("{name}-{}", crate::rand_hex(4)));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn install_replace_and_keep_off() {
        let src = tmp("src");
        fs::create_dir_all(src.join("deck/lib")).unwrap();
        fs::write(src.join("azstem.so"), b"nostro").unwrap();
        fs::write(src.join("azmod.so"), b"core").unwrap();
        fs::write(src.join("deck/lib/x"), b"x").unwrap();
        fs::write(src.join("mods.on"), b"").unwrap();
        let stick = tmp("stick");
        assert_eq!(plan_mods(&src, &stick).unwrap(), ModsStatus::New);
        assert_eq!(install_mods(&src, &stick).unwrap(), None);
        assert_eq!(plan_mods(&src, &stick).unwrap(), ModsStatus::Same);
        assert!(stick.join("MODS/mods.on").exists());
        // set ufficiale con i mod spenti: sostituito, backup tenuto, resta spento
        fs::write(stick.join("MODS/azstem.so"), b"ufficiale").unwrap();
        fs::remove_file(stick.join("MODS/mods.on")).unwrap();
        fs::write(stick.join("MODS/mods.off"), b"").unwrap();
        fs::write(stick.join("MODS/ssh.enable"), b"").unwrap();
        fs::write(stick.join("MODS/.deck-info"), b"firmware=2.01\n").unwrap();
        fs::create_dir_all(stick.join("MODS/community/x")).unwrap();
        fs::write(stick.join("MODS/community/x/azmod.json"), b"{}").unwrap();
        assert_eq!(plan_mods(&src, &stick).unwrap(), ModsStatus::Update);
        let b = install_mods(&src, &stick).unwrap().unwrap();
        assert_eq!(fs::read(stick.join(&b).join("azstem.so")).unwrap(), b"ufficiale");
        assert_eq!(fs::read(stick.join("MODS/azstem.so")).unwrap(), b"nostro");
        assert_eq!(fs::read(stick.join("MODS/deck/lib/x")).unwrap(), b"x");
        assert!(stick.join("MODS/mods.off").exists() && !stick.join("MODS/mods.on").exists());
        assert!(stick.join("MODS/ssh.enable").exists());
        assert_eq!(fs::read(stick.join("MODS/.deck-info")).unwrap(), b"firmware=2.01\n");
        assert!(stick.join("MODS/community/x/azmod.json").exists());
        assert!(!fs::read_dir(&stick).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with(".azmods-")));
        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&stick);
    }
}
