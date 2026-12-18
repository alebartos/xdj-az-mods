//! App XDJ-AZ stem a maschere (riscrittura in Rust di app/stemapp).

pub mod config;
pub mod gui;
pub mod jobs;
pub mod library;
pub mod stick;

/// Phrase that confirms writing to a real stick (GUI and command line), in the current language.
pub fn confirm_phrase() -> &'static str {
    azm::tr!("SCRIVI SULLA CHIAVETTA", "WRITE TO STICK")
}

/// Either language's phrase is accepted.
pub fn is_confirm(s: &str) -> bool {
    matches!(s.trim(), "SCRIVI SULLA CHIAVETTA" | "WRITE TO STICK")
}

/// `n` byte casuali in esadecimale (nomi di staging), da /dev/urandom.
pub fn rand_hex(n: usize) -> String {
    use std::io::Read;
    let mut b = vec![0u8; n];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).is_err() {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        b = (t.as_nanos() as u64 ^ u64::from(std::process::id())).to_le_bytes()[..n.min(8)].to_vec();
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Set AZ-MODS da mettere in `<chiavetta>/MODS`: dentro il pacchetto
/// (`AZ Stem.app/Contents/Resources/MODS`), altrimenti `stems-app/resources/MODS`.
pub fn default_mods() -> std::path::PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let bundled = dir.join("../Resources/MODS");
        if bundled.join("azstem.so").is_file() {
            return bundled;
        }
    }
    config::project_dir().join("resources/MODS")
}

/// Cartella dei modelli: dentro il pacchetto (`AZ Stem.app/Contents/Resources/models`), altrimenti
/// `stems-app/models`.
pub fn default_models() -> std::path::PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let bundled = dir.join("../Resources/models");
        if bundled.join("htdemucs.safetensors").is_file() {
            return bundled;
        }
    }
    config::project_dir().join("models")
}
