//! azstems — app XDJ-AZ stem a maschere: finestra nativa (senza argomenti) e riga di comando.
//!
//!   azstems [--data DIR] [gui]           finestra dell'app (predefinito)
//!   azstems [--data DIR] usbs
//!   azstems [--data DIR] library <chiavetta> [--json] [--playlist NOME]
//!   azstems [--data DIR] add <chiavetta> (--playlist NOME | --all) [--force] [--limit N]
//!   azstems [--data DIR] jobs
//!   azstems [--data DIR] run [--once] [--models DIR]
//!   azstems [--data DIR] export <chiavetta> [--write --confirm "SCRIVI SULLA CHIAVETTA"]
//!                         [--mods]
//!                         copia sulla chiavetta i set fatti in modalità prova (senza --write: solo elenco);
//!                         --mods mette anche il modulo AZ-MODS (MODS/, il vecchio in MODS.old-*)

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use azstems::config::Config;
use azstems::jobs::{NewTrack, Queue, estimate_kb};
use azstems::library::{self, Playlist};

fn opt(a: &[String], k: &str) -> Option<String> {
    a.iter().position(|x| x == k).and_then(|i| a.get(i + 1)).cloned()
}

fn stems_root(cfg: &Config, root: &Path) -> PathBuf {
    if cfg.real_mode() {
        root.to_path_buf()
    } else {
        cfg.data_dir().join("test-sticks").join(root.file_name().unwrap_or_default())
    }
}

fn find<'a>(ps: &'a [Playlist], name: &str) -> Option<&'a Playlist> {
    for p in ps {
        if p.name == name && !p.folder {
            return Some(p);
        }
        if let Some(r) = find(&p.children, name) {
            return Some(r);
        }
    }
    None
}

fn print_tree(ps: &[Playlist], t: &std::collections::HashMap<i64, library::Track>, depth: usize) {
    for p in ps {
        if p.folder {
            println!("{}[{}]", "  ".repeat(depth), p.name);
            print_tree(&p.children, t, depth + 1);
        } else {
            let st: Vec<&str> = p.tracks.iter().filter_map(|i| t.get(i)).map(|x| x.status.as_str()).collect();
            let done = st.iter().filter(|s| matches!(**s, "azm" | "both")).count();
            println!("{}{}  ({} tracce, stem: {done})", "  ".repeat(depth), p.name, st.len());
        }
    }
}

fn main() -> Result<()> {
    azsep::run_if_child();
    let mut a: Vec<String> = std::env::args().skip(1).collect();
    let data = opt(&a, "--data").map(PathBuf::from);
    if let Some(i) = a.iter().position(|x| x == "--data") {
        a.drain(i..i + 2);
    }
    let cfg = Config::new(data.as_deref());
    let tmp = cfg.data_dir().join("tmp");
    match a.first().map(String::as_str) {
        None | Some("gui") => {
            let models = opt(&a, "--models").map(PathBuf::from).unwrap_or_else(azstems::default_models);
            azstems::gui::run(cfg, models)?;
            // il figlio di separazione si chiude da solo quando l'app non c'è più
            std::process::exit(0);
        }
        Some("usbs") => {
            for u in library::find_usbs() {
                println!("{}", u.display());
            }
        }
        Some("library") => {
            let root = PathBuf::from(a.get(1).context("manca la chiavetta")?);
            let (tracks, tree) = library::load(&root, &stems_root(&cfg, &root), &tmp)?;
            if a.iter().any(|x| x == "--json") {
                println!("{}", serde_json::to_string(&serde_json::json!({"tracks": tracks, "tree": tree}))?);
            } else if let Some(name) = opt(&a, "--playlist") {
                let p = find(&tree, &name).with_context(|| format!("playlist non trovata: {name}"))?;
                for t in p.tracks.iter().filter_map(|i| tracks.get(i)) {
                    println!("{:5}  {:4}s  {}  {}  ->  STEMS/{}", t.status, t.length_s, t.sample_rate, t.path,
                             t.folder.as_deref().unwrap_or("-"));
                }
            } else {
                println!("{} tracce", tracks.len());
                print_tree(&tree, &tracks, 0);
            }
        }
        Some("add") => {
            let root = PathBuf::from(a.get(1).context("manca la chiavetta")?);
            let (tracks, tree) = library::load(&root, &stems_root(&cfg, &root), &tmp)?;
            let ids: Vec<i64> = if a.iter().any(|x| x == "--all") {
                let mut v: Vec<i64> = tracks.keys().copied().collect();
                v.sort();
                v
            } else {
                let name = opt(&a, "--playlist").context("serve --playlist NOME oppure --all")?;
                find(&tree, &name).with_context(|| format!("playlist non trovata: {name}"))?.tracks.clone()
            };
            let force = a.iter().any(|x| x == "--force");
            let limit: usize = opt(&a, "--limit").and_then(|s| s.parse().ok()).unwrap_or(usize::MAX);
            let sel: Vec<NewTrack> = ids
                .iter()
                .filter_map(|i| tracks.get(i))
                .filter(|t| t.folder.is_some() && (force || !matches!(t.status.as_str(), "azm" | "both")))
                .take(limit)
                .map(|t| NewTrack { path: t.path.clone(), key: t.key.clone(), title: t.title.clone(), length_s: t.length_s as f64 })
                .collect();
            let q = Queue::open(cfg)?;
            let name = root.file_name().unwrap_or_default().to_string_lossy();
            let n = q.add(&root.to_string_lossy(), &name, &sel, force)?;
            println!("accodate {n} tracce, stima {:.0} KB", estimate_kb(sel.iter().map(|t| t.length_s)));
        }
        Some("jobs") => {
            let q = Queue::open(cfg)?;
            for j in q.list()? {
                let g = |k: &str| j.get(k).map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string())).unwrap_or_default();
                println!("{:>5} {:8} {:40.40} {}", g("id"), g("state"), g("key"), g("message"));
            }
        }
        Some("run") => {
            let models = opt(&a, "--models").map(PathBuf::from).unwrap_or_else(azstems::default_models);
            let q = Queue::open_worker(cfg)?;
            let mode = if q.cfg.real_mode() { "SCRITTURA SULLA CHIAVETTA" } else { "prova" };
            q.log(&format!("azstems avviato (modo {mode}, dati {})", q.dir.display()));
            q.run(&models, a.iter().any(|x| x == "--once"));
        }
        Some("export") if a.len() >= 2 => {
            use azstems::stick::{ExportStatus as S, export_one, plan_export};
            let stick = PathBuf::from(&a[1]);
            let mirror = cfg.data_dir().join("test-sticks").join(stick.file_name().unwrap_or_default());
            let plan = plan_export(&mirror, &stick)?;
            let n = |f: &dyn Fn(&S) -> bool| plan.iter().filter(|i| f(&i.status)).count();
            println!(
                "{} set nella chiavetta di prova: {} da copiare ({} nuovi, {} da aggiornare), {} già identici, {} traccia mancante, {} traccia diversa, {} non validi",
                plan.len(),
                n(&|s| matches!(s, S::New | S::Update)),
                n(&|s| *s == S::New),
                n(&|s| *s == S::Update),
                n(&|s| *s == S::Same),
                n(&|s| *s == S::TrackMissing),
                n(&|s| *s == S::TrackChanged),
                n(&|s| matches!(s, S::Invalid(_))),
            );
            for i in plan.iter().filter(|i| !matches!(i.status, S::New | S::Update | S::Same)) {
                println!("  non copiato: {}  ({:?})", i.folder, i.status);
            }
            let mods_src = azstems::default_mods();
            let mods = azstems::stick::plan_mods(&mods_src, &stick)?;
            println!("modulo per il deck (MODS): {mods:?}{}", if a.iter().any(|x| x == "--mods") { "" } else { " (non copiato senza --mods)" });
            if !a.iter().any(|x| x == "--write") {
                println!("(solo elenco: per scrivere --write --confirm \"SCRIVI SULLA CHIAVETTA\")");
                return Ok(());
            }
            if opt(&a, "--confirm").as_deref() != Some("SCRIVI SULLA CHIAVETTA") {
                bail!("per scrivere sulla chiavetta serve --confirm \"SCRIVI SULLA CHIAVETTA\"");
            }
            let q = Queue::open(cfg.clone())?;
            if a.iter().any(|x| x == "--mods") && matches!(mods, azstems::stick::ModsStatus::New | azstems::stick::ModsStatus::Update) {
                let b = azstems::stick::install_mods(&mods_src, &stick)?;
                q.log(&format!("modulo copiato in {}/MODS (backup: {})", stick.display(), b.as_deref().unwrap_or("nessuno")));
                println!("modulo copiato in MODS (backup: {})", b.as_deref().unwrap_or("nessuno"));
            }
            let todo: Vec<_> = plan.iter().filter(|i| matches!(i.status, S::New | S::Update)).collect();
            let (mut ok, mut err) = (0, 0);
            for (k, i) in todo.iter().enumerate() {
                match export_one(&mirror, &stick, i) {
                    Ok(_) => ok += 1,
                    Err(e) => {
                        err += 1;
                        eprintln!("  ERRORE {}: {e:#}", i.folder);
                    }
                }
                if (k + 1) % 20 == 0 {
                    println!("  {}/{}", k + 1, todo.len());
                }
            }
            q.log(&format!("copia sulla chiavetta {}: {ok} set copiati, {err} errori", stick.display()));
            println!("copiati {ok}, errori {err}");
        }
        Some("write-set") if a.len() == 5 => {
            // prova: write-set <chiavetta> <percorso relativo> <traccia> <file.azm>
            let fp = azm::fingerprint(Path::new(&a[3]))?;
            let out = azstems::stick::write_set(Path::new(&a[1]), &a[2], Path::new(&a[3]), &std::fs::read(&a[4])?, fp)?;
            println!("{}", out.display());
        }
        Some(x) => bail!("comando sconosciuto: {x}"),
    }
    Ok(())
}
