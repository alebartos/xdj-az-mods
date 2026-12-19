//! Impostazioni e percorsi. Stesso `settings.json` dell'app Python (app/stemapp/config.py):
//! le chiavi che l'app Rust non usa vengono conservate.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value, json};

/// Cartella del progetto (app-rs/../), fissata alla compilazione.
/// The stems-app folder (the Cargo workspace) this binary was built from.
pub fn project_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize()
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

/// `~/Library/Application Support/AZ Stem` (queue, settings, working copies).
pub fn default_data_dir() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| project_dir().join("data"), |h| {
        PathBuf::from(h).join("Library/Application Support/AZ Stem")
    })
}

#[derive(Clone)]
pub struct Config {
    /// dove sta settings.json
    pub settings_file: PathBuf,
}

fn defaults() -> Map<String, Value> {
    let d = json!({
        "data_dir": default_data_dir().to_string_lossy(),
        // "test" = specchio per chiavetta in <data>/test-sticks (predefinito, sicuro);
        // "real" = la chiavetta stessa (serve conferma esplicita)
        "write_mode": "test",
        // interface language: "en" | "it"
        "lang": "en",
        "engine": "stemd_fast",
        // "fast" = htdemucs (~10x tempo reale) | "neural" = htdemucs sul Neural Engine | "quality" = BS-RoFormer (~2x, più pulito)
        "profile": "fast",
        // Stop/Continua della coda
        "paused": false,
        // true = macOS does not slow the queue when the window is in the background (App Nap)
        "full_speed": true,
        "max_offset_samples": 8192,
        "max_residual_db": -30.0,
    });
    d.as_object().cloned().unwrap_or_default()
}

impl Config {
    /// `data`: cartella dati alternativa (prove); altrimenti data/app del progetto.
    pub fn new(data: Option<&Path>) -> Self {
        let dir = data.map(Path::to_path_buf).unwrap_or_else(default_data_dir);
        let c = Self { settings_file: dir.join("settings.json") };
        if data.is_some() {
            // cartella dati scelta da riga di comando: vale quella
            let _ = c.save(&json!({"data_dir": dir.to_string_lossy()}));
        }
        c
    }

    pub fn load(&self) -> Map<String, Value> {
        let mut s = defaults();
        if let Ok(b) = fs::read(&self.settings_file)
            && let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(&b)
        {
            for (k, v) in m {
                s.insert(k, v);
            }
        }
        s
    }

    pub fn save(&self, new: &Value) -> Result<Map<String, Value>> {
        let mut cur: Map<String, Value> = fs::read(&self.settings_file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if let Value::Object(m) = new {
            let known = defaults();
            for (k, v) in m {
                if known.contains_key(k) {
                    cur.insert(k.clone(), v.clone());
                }
            }
        }
        if let Some(d) = self.settings_file.parent() {
            fs::create_dir_all(d)?;
        }
        let tmp = self.settings_file.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&cur)?)?;
        fs::rename(&tmp, &self.settings_file)?;
        let mut all = defaults();
        all.extend(cur);
        Ok(all)
    }

    pub fn get_str(&self, k: &str) -> String {
        self.load().get(k).and_then(Value::as_str).unwrap_or_default().to_owned()
    }

    pub fn data_dir(&self) -> PathBuf {
        let d = PathBuf::from(self.get_str("data_dir"));
        for sub in ["tmp", "logs", "test-sticks"] {
            let _ = fs::create_dir_all(d.join(sub));
        }
        d
    }

    pub fn real_mode(&self) -> bool {
        self.get_str("write_mode") == "real"
    }
}
