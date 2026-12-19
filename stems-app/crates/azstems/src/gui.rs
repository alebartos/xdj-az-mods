//! Finestra dell'app (egui nativo, nessun server web).
//!
//! Funzioni come app/stemapp/ui/index.html: chiavetta, playlist, tracce con selezione e stima
//! dello spazio, Separa / Rifai, Stop / Continua, coda, log, impostazioni con conferma scritta
//! per la scrittura sulla chiavetta vera. Tema scuro (come i software DJ), font San Francisco.
//!
//! La separazione gira in un thread della stessa app (`Queue::run`), che usa il processo figlio
//! di `azsep` per la GPU.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::epaint::text::{FontTweak, VariationCoords};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontFamily, FontId, Layout, Margin, RichText, Sense, Stroke, Vec2, vec2,
};
use serde_json::{Map, Value, json};

use azm::{tr, trf};

use crate::config::Config;
use crate::jobs::{self, NewTrack, Queue, estimate_kb, profile};
use crate::library::{self, Playlist, Track};


// ---------------------------------------------------------------------- tema
mod pal {
    use super::Color32;
    pub const BG: Color32 = Color32::from_rgb(0x12, 0x13, 0x17);
    pub const SIDE: Color32 = Color32::from_rgb(0x17, 0x19, 0x1e);
    pub const CARD: Color32 = Color32::from_rgb(0x1d, 0x20, 0x26);
    pub const CARD_HI: Color32 = Color32::from_rgb(0x26, 0x2a, 0x32);
    pub const LINE: Color32 = Color32::from_rgb(0x2a, 0x2e, 0x36);
    pub const TEXT: Color32 = Color32::from_rgb(0xe9, 0xeb, 0xef);
    pub const SOFT: Color32 = Color32::from_rgb(0xc9, 0xcd, 0xd3);
    pub const MUTED: Color32 = Color32::from_rgb(0x8d, 0x94, 0x9e);
    pub const FAINT: Color32 = Color32::from_rgb(0x5c, 0x62, 0x6c);
    pub const ACCENT: Color32 = Color32::from_rgb(0x4f, 0x8f, 0xf7);
    pub const GREEN: Color32 = Color32::from_rgb(0x4c, 0xc3, 0x7a);
    pub const ORANGE: Color32 = Color32::from_rgb(0xe8, 0xa8, 0x4a);
    pub const RED: Color32 = Color32::from_rgb(0xf0, 0x6e, 0x6e);
    pub const PURPLE: Color32 = Color32::from_rgb(0xa7, 0x8b, 0xfa);
    pub const STEMS: [Color32; 4] = [
        Color32::from_rgb(0x5b, 0x8f, 0xf0),
        Color32::from_rgb(0x57, 0xc2, 0x7c),
        Color32::from_rgb(0xe0, 0xa8, 0x4a),
        Color32::from_rgb(0xf0, 0x70, 0x70),
    ];
}

fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

fn bold() -> FontFamily {
    FontFamily::Name("bold".into())
}

fn alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

fn install_theme(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let fallback: Vec<String> = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let mut extra = Vec::new();
    if let Ok(b) = std::fs::read("/System/Library/Fonts/Supplemental/Arial Unicode.ttf") {
        fonts.font_data.insert("unicode".into(), Arc::new(egui::FontData::from_owned(b)));
        extra.push("unicode".to_owned());
    }
    if let Ok(sf) = std::fs::read("/System/Library/Fonts/SFNS.ttf") {
        // una sola copia in memoria, condivisa dai tre pesi
        let sf: &'static [u8] = Box::leak(sf.into_boxed_slice());
        for (name, w) in [("sf", 420.0), ("sf-semibold", 600.0), ("sf-bold", 720.0)] {
            let tweak = FontTweak { coords: VariationCoords::new([("wght", w)]), ..Default::default() };
            fonts.font_data.insert(name.into(), Arc::new(egui::FontData::from_static(sf).tweak(tweak)));
        }
        for (fam, name) in [(FontFamily::Proportional, "sf"), (semibold(), "sf-semibold"), (bold(), "sf-bold")] {
            let mut chain = vec![name.to_owned()];
            chain.extend(fallback.iter().cloned());
            chain.extend(extra.iter().cloned());
            fonts.families.insert(fam, chain);
        }
    } else {
        for fam in [semibold(), bold()] {
            fonts.families.insert(fam, fallback.clone());
        }
    }
    if let Ok(mono) = std::fs::read("/System/Library/Fonts/SFNSMono.ttf") {
        fonts.font_data.insert("sf-mono".into(), Arc::new(egui::FontData::from_owned(mono)));
        fonts.families.entry(FontFamily::Monospace).or_default().insert(0, "sf-mono".into());
    }
    ctx.set_fonts(fonts);

    ctx.set_theme(egui::Theme::Dark);
    ctx.style_mut_of(egui::Theme::Dark, |s| {
        use egui::TextStyle as T;
        s.text_styles = [
            (T::Small, FontId::proportional(11.0)),
            (T::Body, FontId::proportional(13.5)),
            (T::Button, FontId::proportional(13.0)),
            (T::Heading, FontId::new(20.0, bold())),
            (T::Monospace, FontId::monospace(11.5)),
        ]
        .into();
        s.spacing.item_spacing = vec2(8.0, 6.0);
        s.spacing.button_padding = vec2(12.0, 6.0);
        s.spacing.interact_size.y = 28.0;
        s.spacing.scroll.bar_width = 6.0;
        s.spacing.scroll.floating = true;
        let v = &mut s.visuals;
        v.dark_mode = true;
        v.override_text_color = Some(pal::TEXT);
        v.panel_fill = pal::BG;
        v.window_fill = pal::CARD;
        v.extreme_bg_color = Color32::from_rgb(0x0e, 0x0f, 0x12);
        v.faint_bg_color = pal::CARD;
        v.window_corner_radius = CornerRadius::same(14);
        v.window_stroke = Stroke::new(1.0, pal::LINE);
        v.selection.bg_fill = alpha(pal::ACCENT, 90);
        v.selection.stroke = Stroke::new(1.0, pal::ACCENT);
        v.hyperlink_color = pal::ACCENT;
        let r = CornerRadius::same(8);
        let w = &mut v.widgets;
        w.noninteractive.bg_stroke = Stroke::new(1.0, pal::LINE);
        w.noninteractive.fg_stroke = Stroke::new(1.0, pal::TEXT);
        w.noninteractive.corner_radius = r;
        for (st, fill) in [
            (&mut w.inactive, pal::CARD_HI),
            (&mut w.hovered, Color32::from_rgb(0x30, 0x35, 0x3e)),
            (&mut w.active, Color32::from_rgb(0x38, 0x3e, 0x48)),
        ] {
            st.bg_fill = fill;
            st.weak_bg_fill = fill;
            st.bg_stroke = Stroke::NONE;
            st.fg_stroke = Stroke::new(1.0, pal::TEXT);
            st.corner_radius = r;
            st.expansion = 0.0;
        }
        w.open = w.active;
    });
}

// ---------------------------------------------------------------------- piccoli widget
fn pill(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(text.to_owned(), FontId::new(11.5, semibold()), color);
    let size = galley.size() + vec2(18.0, 8.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(99), alpha(color, 34));
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, color);
    resp
}

fn filled_button(ui: &mut egui::Ui, text: &str, fill: Color32, enabled: bool) -> bool {
    let b = egui::Button::new(RichText::new(text).family(semibold()).color(if enabled { Color32::WHITE } else { pal::MUTED }))
        .fill(if enabled { fill } else { pal::CARD_HI })
        .min_size(vec2(0.0, 30.0));
    ui.add_enabled(enabled, b).clicked()
}

fn primary_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> bool {
    filled_button(ui, text, pal::ACCENT, enabled)
}

fn ghost_button(ui: &mut egui::Ui, text: &str) -> bool {
    ui.add(egui::Button::new(RichText::new(text).color(pal::MUTED)).fill(Color32::TRANSPARENT).min_size(vec2(0.0, 28.0)))
        .clicked()
}

fn section_label(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(10.5).family(semibold()).color(pal::FAINT));
}

fn thin_bar(ui: &mut egui::Ui, width: f32, frac: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 4.0), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(2), pal::LINE);
    if frac > 0.0 {
        let mut r = rect;
        r.set_width((rect.width() * frac.clamp(0.0, 1.0)).max(4.0));
        ui.painter().rect_filled(r, CornerRadius::same(2), color);
    }
}

fn logo(ui: &mut egui::Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same((size * 0.24) as u8), pal::CARD_HI);
    let heights = [0.5, 0.34, 0.62, 0.42];
    let bw = size * 0.13;
    let gap = size * 0.06;
    let x0 = rect.center().x - (4.0 * bw + 3.0 * gap) / 2.0;
    let base = rect.bottom() - size * 0.2;
    for (i, h) in heights.iter().enumerate() {
        let x = x0 + i as f32 * (bw + gap);
        let r = egui::Rect::from_min_max(egui::pos2(x, base - h * size), egui::pos2(x + bw, base));
        p.rect_filled(r, CornerRadius::same((bw / 2.0) as u8), pal::STEMS[i]);
    }
}

fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::NONE
        .fill(pal::CARD)
        .corner_radius(CornerRadius::same(12))
        .stroke(Stroke::new(1.0, pal::LINE))
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

fn truncated(ui: &egui::Ui, s: &str, font: FontId, color: Color32, maxw: f32) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::single_section(s.to_owned(), egui::TextFormat::simple(font, color));
    job.wrap = egui::text::TextWrapping::truncate_at_width(maxw.max(20.0));
    ui.fonts_mut(|f| f.layout_job(job))
}

fn fmt_dur(s: i64) -> String {
    if s <= 0 { "–".into() } else { format!("{}:{:02}", s / 60, s % 60) }
}

fn fmt_total(s: i64) -> String {
    let (h, m) = (s / 3600, (s % 3600) / 60);
    if h > 0 { format!("{h} h {m:02} min") } else { format!("{m} min") }
}

fn fmt_kb(kb: f64) -> String {
    if kb > 1024.0 { format!("{:.1} MB", kb / 1024.0) } else { format!("{kb:.0} KB") }
}

fn has_stems(t: &Track) -> bool {
    matches!(t.status.as_str(), "azm" | "both")
}

fn find_pl(ps: &[Playlist], id: i64) -> Option<&Playlist> {
    ps.iter().find_map(|p| if p.id == id { Some(p) } else { find_pl(&p.children, id) })
}

fn now_s() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

// ---------------------------------------------------------------------- stato
#[derive(PartialEq)]
enum ExStage {
    Planning,
    Ready,
    Running,
    Finished,
}

/// Copia dei set della chiavetta di prova sulla chiavetta vera (lavora in un thread).
struct Export {
    stage: ExStage,
    stick: PathBuf,
    mirror: PathBuf,
    plan: Vec<crate::stick::ExportItem>,
    mods: crate::stick::ModsStatus,
    /// copia anche il modulo AZ-MODS (MODS/)
    with_mods: bool,
    mods_msg: Option<String>,
    done: usize,
    ok: usize,
    errors: Vec<String>,
    fatal: Option<String>,
}

struct Lib {
    root: PathBuf,
    tracks: HashMap<i64, Track>,
    tree: Vec<Playlist>,
    all: Vec<i64>,
}

struct App {
    cfg: Config,
    /// None in modalità demo (rendering di prova)
    q: Option<Queue>,
    worker_err: Arc<Mutex<Option<String>>>,
    usbs: Vec<PathBuf>,
    usb: Option<PathBuf>,
    last_scan: Instant,
    lib: Option<Lib>,
    loading: Option<Receiver<Result<Lib, String>>>,
    lib_err: Option<String>,
    cur: Option<i64>,
    collapsed: HashSet<i64>,
    sel: HashSet<i64>,
    jobs: Vec<Map<String, Value>>,
    /// stato -> (quanti, ultimo aggiornamento) su tutta la coda
    counts: HashMap<String, (usize, f64)>,
    /// secondi di audio in coda e velocità misurata, vedi [`Queue::forecast`]
    forecast: (f64, Option<f64>),
    log_open: bool,
    /// set nell'archivio degli stem
    archived: i64,
    /// set proposti per l'eliminazione (pagina Archivio)
    unused_n: usize,
    archive_open: bool,
    unused: Vec<jobs::UnusedSet>,
    unused_sel: HashSet<String>,
    arch_size: (i64, f64),
    /// chiavette già contate in questo collegamento (archivio: presenza delle canzoni)
    visited: HashSet<PathBuf>,
    log: Vec<String>,
    last_poll: Instant,
    last_done: f64,
    settings_open: bool,
    s_mode: String,
    s_fast_bg: bool,
    s_confirm: String,
    s_err: Option<String>,
    confirm_redo: bool,
    notice: Option<(String, Instant)>,
    profile_now: String,
    /// il modello per il Neural Engine è installato
    has_neural: bool,
    real_now: bool,
    /// solo demo: stato di pausa finto
    demo_paused: Option<bool>,
    export: Option<Arc<Mutex<Export>>>,
    export_confirm: String,
}

pub fn stems_root(cfg: &Config, root: &Path) -> PathBuf {
    if cfg.real_mode() {
        root.to_path_buf()
    } else {
        cfg.data_dir().join("test-sticks").join(root.file_name().unwrap_or_default())
    }
}

impl App {
    fn new(cfg: Config, models: PathBuf) -> anyhow::Result<Self> {
        let q = Queue::open(cfg.clone())?;
        let worker_err = Arc::new(Mutex::new(None));
        let has_neural = models.join(format!("{}.mlmodelc", azsep::child::MODEL_NEURAL)).is_dir();
        {
            let (cfg, err) = (cfg.clone(), worker_err.clone());
            std::thread::Builder::new().name("worker".into()).spawn(move || match Queue::open_worker(cfg) {
                Ok(w) => {
                    let mode = if w.cfg.real_mode() { tr!("SCRITTURA SULLA CHIAVETTA", "WRITING TO THE STICK") } else { tr!("prova", "test") };
                    w.log(&trf!("app avviata (modo {mode}, dati {})", "app started (mode {mode}, data {})", w.dir.display()));
                    w.run(&models, false);
                }
                Err(e) => *err.lock().unwrap() = Some(format!("{e:#}")),
            })?;
        }
        let mut app = Self::blank(cfg, Some(q), worker_err);
        app.has_neural = has_neural;
        app.scan_usbs();
        Ok(app)
    }

    fn blank(cfg: Config, q: Option<Queue>, worker_err: Arc<Mutex<Option<String>>>) -> Self {
        let long_ago = Instant::now().checked_sub(Duration::from_secs(60)).unwrap_or_else(Instant::now);
        let profile_now = match profile(&cfg).model {
            azsep::child::MODEL_QUALITY => "quality",
            azsep::child::MODEL_NEURAL => "neural",
            _ => "fast",
        }
        .to_owned();
        let real_now = cfg.real_mode();
        Self {
            cfg, q, worker_err,
            usbs: Vec::new(), usb: None, last_scan: long_ago,
            lib: None, loading: None, lib_err: None, cur: None, collapsed: HashSet::new(), sel: HashSet::new(),
            jobs: Vec::new(), counts: HashMap::new(), forecast: (0.0, None), log_open: false, archived: 0, visited: HashSet::new(), unused_n: 0, archive_open: false, unused: Vec::new(), unused_sel: HashSet::new(), arch_size: (0, 0.0), log: Vec::new(), last_poll: long_ago, last_done: 0.0,
            settings_open: false, s_mode: String::new(), s_fast_bg: true, s_confirm: String::new(), s_err: None,
            confirm_redo: false, notice: None, profile_now, has_neural: false, real_now, demo_paused: None,
            export: None, export_confirm: String::new(),
        }
    }

    fn paused(&self) -> bool {
        self.demo_paused.unwrap_or_else(jobs::is_paused)
    }

    fn scan_usbs(&mut self) {
        self.last_scan = Instant::now();
        let u = library::find_usbs();
        if u != self.usbs {
            self.usbs = u;
            let now = self.usbs.clone();
            self.visited.retain(|r| now.contains(r)); // staccata: il prossimo collegamento conta
            if self.usb.as_ref().is_none_or(|x| !self.usbs.contains(x)) {
                self.usb = self.usbs.first().cloned();
                self.load_lib();
            }
        }
    }

    fn load_lib(&mut self) {
        let Some(root) = self.usb.clone() else {
            self.lib = None;
            return;
        };
        let (tx, rx) = channel();
        let (sr, tmp) = (stems_root(&self.cfg, &root), self.cfg.data_dir().join("tmp"));
        std::thread::spawn(move || {
            let r = library::load(&root, &sr, &tmp).map_err(|e| format!("{e:#}")).map(|(tracks, tree)| {
                let mut all: Vec<i64> = tracks.keys().copied().collect();
                all.sort_by(|a, b| tracks[a].title.to_lowercase().cmp(&tracks[b].title.to_lowercase()));
                Lib { root, tracks, tree, all }
            });
            let _ = tx.send(r);
        });
        self.loading = Some(rx);
    }

    fn poll(&mut self) {
        let Some(q) = self.q.clone() else { return };
        if let Some(rx) = &self.loading
            && let Ok(r) = rx.try_recv()
        {
            self.loading = None;
            match r {
                Ok(l) => {
                    if self.lib.as_ref().is_none_or(|o| o.root != l.root) {
                        self.cur = None;
                        self.sel.clear();
                    }
                    if self.visited.insert(l.root.clone()) {
                        let seen: Vec<jobs::SeenTrack> = l
                            .tracks
                            .values()
                            .map(|t| jobs::SeenTrack { rel: t.path.clone(), size: t.size, folder: t.folder.clone() })
                            .collect();
                        let (q, root, mirror) = (q.clone(), l.root.clone(), stems_root(&self.cfg, &l.root));
                        std::thread::spawn(move || match q.archive_visit(&root, &mirror, &seen) {
                            Ok((linked, unused)) => q.log(&trf!(
                                "archivio: {} collegata ({linked} set riconosciuti, {unused} da rivedere nella pagina Archivio)",
                                "archive: {} connected ({linked} sets recognised, {unused} to review on the Archive page)",
                                root.display()
                            )),
                            Err(e) => q.log(&trf!("archivio: {e:#}", "archive: {e:#}")),
                        });
                    }
                    self.lib = Some(l);
                    self.lib_err = None;
                }
                Err(e) => self.lib_err = Some(e),
            }
        }
        if self.last_scan.elapsed() > Duration::from_secs(5) {
            self.scan_usbs();
        }
        if self.last_poll.elapsed() > Duration::from_millis(2000) {
            self.last_poll = Instant::now();
            self.jobs = q.list().unwrap_or_default();
            self.counts = q.counts();
            self.forecast = q.forecast();
            self.archived = q.archive_count();
            self.unused_n = q.archive_unused().len();
            self.log = q.read_log(60);
            let newest = self.counts.get("done").map_or(0.0, |c| c.1);
            if newest > self.last_done {
                if self.last_done > 0.0 && self.loading.is_none() {
                    self.load_lib();
                }
                self.last_done = newest;
            }
        }
    }

    fn refresh_soon(&mut self) {
        self.last_poll = Instant::now().checked_sub(Duration::from_secs(60)).unwrap_or_else(Instant::now);
    }

    fn ids(&self) -> Vec<i64> {
        let Some(l) = &self.lib else { return Vec::new() };
        match self.cur.and_then(|id| find_pl(&l.tree, id)) {
            Some(p) => p.tracks.clone(),
            None => l.all.clone(),
        }
    }

    fn enqueue(&mut self, force: bool) {
        let (Some(l), Some(q)) = (&self.lib, &self.q) else { return };
        let sel: Vec<NewTrack> = self
            .ids()
            .iter()
            .filter(|i| self.sel.contains(i))
            .filter_map(|i| l.tracks.get(i))
            .filter(|t| t.folder.is_some() && (force || !has_stems(t)))
            .map(|t| NewTrack { path: t.path.clone(), key: t.key.clone(), title: t.title.clone(), length_s: t.length_s as f64 })
            .collect();
        let name = l.root.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let msg = match q.add(&l.root.to_string_lossy(), &name, &sel, force) {
            Ok(0) => tr!("Niente da aggiungere: già in coda o già con stem.", "Nothing to add: already queued or already with stems.").to_owned(),
            Ok(n) => trf!("{n} tracce aggiunte alla coda.", "{n} tracks added to the queue."),
            Err(e) => trf!("Errore: {e:#}", "Error: {e:#}"),
        };
        self.notice = Some((msg, Instant::now()));
        self.sel.clear();
        self.refresh_soon();
    }

    fn set_profile(&mut self, p: &str) {
        if self.profile_now == p {
            return;
        }
        if self.cfg.save(&json!({"profile": p})).is_ok() {
            self.profile_now = p.to_owned();
            if let Some(q) = &self.q {
                q.log(&trf!("profilo: {}", "profile: {}", profile(&self.cfg).desc));
            }
        }
    }

    fn toggle_pause(&mut self) {
        if let Some(p) = self.demo_paused.as_mut() {
            *p = !*p;
            return;
        }
        let now = !jobs::is_paused();
        jobs::set_paused(&self.cfg, now);
        if let Some(q) = &self.q {
            q.log(if now { tr!("Stop: coda ferma", "Stop: queue stopped") } else { tr!("Continua: coda ripartita", "Continue: queue restarted") });
        }
        self.refresh_soon();
    }

    fn start_export_plan(&mut self) {
        let Some(stick) = self.usb.clone() else { return };
        let mirror = self.cfg.data_dir().join("test-sticks").join(stick.file_name().unwrap_or_default());
        let ex = Arc::new(Mutex::new(Export {
            stage: ExStage::Planning, stick: stick.clone(), mirror: mirror.clone(), plan: Vec::new(),
            mods: crate::stick::ModsStatus::NoSource, with_mods: false, mods_msg: None,
            done: 0, ok: 0, errors: Vec::new(), fatal: None,
        }));
        self.export_confirm.clear();
        self.export = Some(ex.clone());
        std::thread::spawn(move || {
            let r = crate::stick::plan_export(&mirror, &stick);
            let m = crate::stick::plan_mods(&crate::default_mods(), &stick);
            let mut e = ex.lock().unwrap();
            match m {
                Ok(m) => e.mods = m,
                Err(err) => e.mods_msg = Some(trf!("modulo: {err:#}", "module: {err:#}")),
            }
            match r {
                Ok(p) => e.plan = p,
                Err(err) => e.fatal = Some(format!("{err:#}")),
            }
            e.stage = ExStage::Ready;
        });
    }

    fn run_export(&mut self) {
        let Some(ex) = self.export.clone() else { return };
        ex.lock().unwrap().stage = ExStage::Running;
        let log = self.q.clone();
        std::thread::spawn(move || {
            let (mirror, stick, todo, mods) = {
                let e = ex.lock().unwrap();
                let mods = e.with_mods && matches!(e.mods, crate::stick::ModsStatus::New | crate::stick::ModsStatus::Update);
                let todo: Vec<_> = e
                    .plan
                    .iter()
                    .filter(|i| matches!(i.status, crate::stick::ExportStatus::New | crate::stick::ExportStatus::Update))
                    .cloned()
                    .collect();
                (e.mirror.clone(), e.stick.clone(), todo, mods)
            };
            if mods {
                let r = crate::stick::install_mods(&crate::default_mods(), &stick);
                let mut e = ex.lock().unwrap();
                e.mods_msg = Some(match r {
                    Ok(Some(b)) => trf!("Modulo copiato in MODS (il set precedente è in {b})", "Module copied to MODS (the previous set is in {b})"),
                    Ok(None) => tr!("Modulo copiato in MODS", "Module copied to MODS").into(),
                    Err(err) => trf!("modulo: {err:#}", "module: {err:#}"),
                });
            }
            for i in &todo {
                let r = crate::stick::export_one(&mirror, &stick, i);
                let mut e = ex.lock().unwrap();
                e.done += 1;
                match r {
                    Ok(_) => e.ok += 1,
                    Err(err) => e.errors.push(format!("{}: {err:#}", i.folder)),
                }
            }
            let mut e = ex.lock().unwrap();
            if let Some(q) = log {
                q.log(&trf!("copia sulla chiavetta {}: {} set copiati, {} errori", "copy to stick {}: {} sets copied, {} errors", stick.display(), e.ok, e.errors.len()));
            }
            e.stage = ExStage::Finished;
        });
    }

    fn export_dialog(&mut self, ctx: &egui::Context) {
        use crate::stick::ExportStatus as S;
        let Some(ex) = self.export.clone() else { return };
        let mut close = false;
        let mut go = false;
        egui::Modal::new(egui::Id::new("export")).show(ctx, |ui| {
            ui.set_width(480.0);
            let e = ex.lock().unwrap();
            let name = e.stick.file_name().unwrap_or_default().to_string_lossy().into_owned();
            ui.label(RichText::new(trf!("Copia su {name}", "Copy to {name}")).size(18.0).family(bold()));
            ui.label(RichText::new(tr!("Gli stem fatti in modalità prova vengono copiati sulla chiavetta, senza rifare la separazione.", "The stems made in test mode are copied to the stick, without separating again.")).color(pal::MUTED));
            ui.add_space(10.0);
            let n = |f: &dyn Fn(&S) -> bool| e.plan.iter().filter(|i| f(&i.status)).count();
            let todo = n(&|s| matches!(s, S::New | S::Update));
            let mods_todo = matches!(e.mods, crate::stick::ModsStatus::New | crate::stick::ModsStatus::Update);
            match e.stage {
                ExStage::Planning => {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(14.0).color(pal::MUTED));
                        ui.label(RichText::new(tr!("Controllo delle tracce sulla chiavetta…", "Checking the tracks on the stick…")).color(pal::MUTED));
                    });
                }
                _ if e.fatal.is_some() => {
                    ui.colored_label(pal::RED, e.fatal.clone().unwrap_or_default());
                }
                ExStage::Ready => {
                    for (k, label, col) in [
                        (todo, tr!("da copiare", "to copy"), pal::ACCENT),
                        (n(&|s| *s == S::Same), tr!("già presenti e identici", "already there and identical"), pal::GREEN),
                        (n(&|s| *s == S::TrackMissing), tr!("traccia non più sulla chiavetta", "track no longer on the stick"), pal::ORANGE),
                        (n(&|s| *s == S::TrackChanged), tr!("traccia cambiata (da rifare)", "track changed (redo it)"), pal::ORANGE),
                        (n(&|s| matches!(s, S::Invalid(_))), tr!("set non validi", "invalid sets"), pal::RED),
                    ] {
                        if k > 0 || label == tr!("da copiare", "to copy") {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(k.to_string()).size(15.0).family(bold()).color(col));
                                ui.label(RichText::new(label).color(pal::SOFT));
                            });
                        }
                    }
                    let mods_label = match e.mods {
                        crate::stick::ModsStatus::New => tr!("modulo per il deck: da copiare (MODS assente)", "deck module: to copy (no MODS)"),
                        crate::stick::ModsStatus::Update => tr!("modulo per il deck: diverso da quello sulla chiavetta", "deck module: different from the one on the stick"),
                        crate::stick::ModsStatus::Same => tr!("modulo per il deck: già presente e identico", "deck module: already there and identical"),
                        crate::stick::ModsStatus::NoSource => tr!("modulo per il deck: non incluso in questa app", "deck module: not included in this app"),
                    };
                    ui.label(RichText::new(mods_label).color(if mods_todo { pal::ACCENT } else { pal::MUTED }));
                    if let Some(m) = &e.mods_msg {
                        ui.colored_label(pal::RED, m);
                    }
                    if todo > 0 || e.with_mods {
                        ui.add_space(8.0);
                        egui::Frame::NONE.fill(alpha(pal::RED, 26)).corner_radius(CornerRadius::same(8)).inner_margin(Margin::same(10)).show(ui, |ui| {
                            if todo > 0 {
                                ui.label(RichText::new(trf!("Scrive {todo} cartelle in {name}/STEMS (mai i file audio né il database rekordbox). ~{} MB.", "Writes {todo} folders to {name}/STEMS (never the audio files or the rekordbox database). ~{} MB.", todo * 3 / 2)).color(pal::RED));
                            }
                            if e.with_mods {
                                ui.label(RichText::new(trf!("Sostituisce {name}/MODS con AZ-MODS 1.2.9 + il nostro azstem (il vecchio resta in MODS.old-…). Sul deck serve il file settings/azmods-unsigned.on, altrimenti il modulo non firmato non parte.", "Replaces {name}/MODS with AZ-MODS 1.2.9 + this fork's modules (the old one stays in MODS.old-…). The deck needs the file settings/azmods-unsigned.on, otherwise the unsigned module does not start.")).color(pal::RED));
                            }
                            ui.label(trf!("Per confermare scrivi {}:", "To confirm, type {}:", crate::confirm_phrase()));
                        });
                    }
                }
                ExStage::Running => {
                    ui.label(trf!("Copia in corso: {} / {}", "Copying: {} / {}", e.done, todo));
                    thin_bar(ui, ui.available_width(), if todo > 0 { e.done as f32 / todo as f32 } else { 1.0 }, pal::ACCENT);
                }
                ExStage::Finished => {
                    ui.label(RichText::new(trf!("Fatto: {} set copiati", "Done: {} sets copied", e.ok)).size(15.0).family(bold()).color(pal::GREEN));
                    if let Some(m) = &e.mods_msg {
                        ui.label(m);
                    }
                    for err in e.errors.iter().take(8) {
                        ui.colored_label(pal::RED, err);
                    }
                }
            }
            let ready = e.stage == ExStage::Ready && e.fatal.is_none();
            let mut with_mods = e.with_mods;
            let stage_ready = ready && (todo > 0 || with_mods);
            let running = e.stage == ExStage::Running;
            drop(e);
            if ready && mods_todo && ui.checkbox(&mut with_mods, tr!("Copia anche il modulo per il deck (MODS)", "Also copy the deck module (MODS)")).changed() {
                ex.lock().unwrap().with_mods = with_mods;
            }
            if stage_ready {
                ui.add(egui::TextEdit::singleline(&mut self.export_confirm).desired_width(f32::INFINITY));
            }
            ui.add_space(12.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if stage_ready && primary_button(ui, &if with_mods { trf!("Copia {todo} set + modulo", "Copy {todo} sets + module") } else { trf!("Copia {todo} set", "Copy {todo} sets") }, crate::is_confirm(&self.export_confirm)) {
                    go = true;
                }
                if !running && ui.button(tr!("Chiudi", "Close")).clicked() {
                    close = true;
                }
            });
        });
        if go {
            self.run_export();
        }
        if close {
            self.export = None;
        }
    }

    // ------------------------------------------------------------------ intestazione
    fn header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.set_height(44.0);
            logo(ui, 30.0);
            ui.vertical(|ui| {
                ui.add_space(1.0);
                ui.label(RichText::new("AZ Stem").size(16.0).family(bold()));
                ui.label(RichText::new(tr!("stem a maschere per XDJ-AZ", "mask stems for the XDJ-AZ")).size(11.0).color(pal::MUTED));
            });
            ui.add_space(18.0);

            let label = self
                .usb
                .as_ref()
                .map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned())
                .unwrap_or_else(|| tr!("Nessuna chiavetta", "No stick").into());
            let mut chosen = None;
            egui::ComboBox::from_id_salt("usb")
                .selected_text(RichText::new(format!("💾  {label}")).family(semibold()))
                .width(190.0)
                .show_ui(ui, |ui| {
                    if self.usbs.is_empty() {
                        ui.label(RichText::new(tr!("Nessuna chiavetta rekordbox collegata", "No rekordbox stick connected")).color(pal::MUTED));
                    }
                    for u in &self.usbs {
                        let n = u.file_name().unwrap_or_default().to_string_lossy();
                        if ui.selectable_label(self.usb.as_ref() == Some(u), n).clicked() {
                            chosen = Some(u.clone());
                        }
                    }
                });
            if let Some(u) = chosen {
                self.usb = Some(u);
                self.load_lib();
            }
            if ui.add(egui::Button::new("⟳").min_size(vec2(30.0, 28.0))).on_hover_text(tr!("Rileggi chiavette e libreria", "Rescan sticks and library")).clicked() {
                self.scan_usbs();
                self.load_lib();
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(egui::Button::new(tr!("⚙  Impostazioni", "⚙  Settings")).min_size(vec2(0.0, 30.0))).clicked() {
                    self.s_mode = self.cfg.get_str("write_mode");
                    self.s_fast_bg = self.cfg.load().get("full_speed").and_then(Value::as_bool).unwrap_or(true);
                    self.s_confirm.clear();
                    self.s_err = None;
                    self.settings_open = true;
                }
                ui.add_space(4.0);
                {
                    let label = if self.unused_n > 0 {
                        trf!("🗄  Archivio ({})", "🗄  Archive ({})", self.unused_n)
                    } else {
                        tr!("🗄  Archivio", "🗄  Archive").to_owned()
                    };
                    let mut b = egui::Button::new(label).min_size(vec2(0.0, 30.0));
                    if self.unused_n > 0 {
                        b = b.fill(alpha(pal::ORANGE, 60));
                    }
                    let tip = if self.unused_n > 0 {
                        tr!("Ci sono stem di canzoni che non usi più: decidi tu se eliminarli", "There are stems of songs you no longer use: you decide whether to delete them")
                    } else {
                        tr!("Archivio degli stem già fatti", "Archive of the stems already made")
                    };
                    if ui.add(b).on_hover_text(tip).clicked()
                        && let Some(q) = &self.q
                    {
                        self.unused = q.archive_unused();
                        self.unused_sel = self.unused.iter().map(|u| u.file.clone()).collect();
                        self.arch_size = q.archive_size();
                        self.archive_open = true;
                    }
                }
                ui.add_space(4.0);
                // language: ITA / ENG (right to left: ENG first)
                for (code, text) in [("en", "ENG"), ("it", "ITA")] {
                    let on = azm::i18n::code() == code;
                    let b = egui::Button::new(RichText::new(text).size(11.5).color(if on { pal::TEXT } else { pal::MUTED }))
                        .fill(if on { pal::CARD_HI } else { Color32::TRANSPARENT })
                        .min_size(vec2(36.0, 24.0));
                    if ui.add(b).clicked() && !on {
                        azm::i18n::set_english(code == "en");
                        let _ = self.cfg.save(&json!({"lang": code}));
                    }
                }
                ui.add_space(4.0);
                // Stop / Continua
                let paused = self.paused();
                let (txt, col, tip) = if paused {
                    (tr!("▶  Continua", "▶  Continue"), pal::GREEN, tr!("Riprende la coda", "Resumes the queue"))
                } else {
                    ("■  Stop", Color32::from_rgb(0xc9, 0x4a, 0x4a), tr!("Ferma subito la separazione (anche la traccia in corso) e libera la GPU", "Stops the separation now (the current track too) and frees the GPU"))
                };
                let b = egui::Button::new(RichText::new(txt).family(semibold()).color(Color32::WHITE)).fill(col).min_size(vec2(108.0, 30.0));
                if ui.add(b).on_hover_text(tip).clicked() {
                    self.toggle_pause();
                }
                ui.add_space(8.0);
                if self.real_now {
                    pill(ui, tr!("● SCRIVE SULLA CHIAVETTA", "● WRITES TO THE STICK"), pal::RED);
                } else {
                    pill(ui, tr!("● Modalità prova", "● Test mode"), pal::GREEN);
                }
                ui.add_space(8.0);
                egui::Frame::NONE.fill(pal::CARD_HI).corner_radius(CornerRadius::same(9)).inner_margin(Margin::same(3)).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let mut pick = None;
                    for (key, text, tip) in [
                        ("quality", tr!("Qualità", "Quality"), tr!("BS-RoFormer · ~2x tempo reale · più pulito", "BS-RoFormer · ~2x real time · cleaner")),
                        ("neural", "Neural", tr!("htdemucs sul Neural Engine · più rapido e meno memoria · il primo avvio richiede ~30 s in più", "htdemucs on the Neural Engine · faster, less memory · the first start takes ~30 s more")),
                        ("fast", tr!("Veloce", "Fast"), tr!("htdemucs · ~10x tempo reale", "htdemucs · ~10x real time")),
                    ] {
                        if key == "neural" && !self.has_neural {
                            continue;
                        }
                        let on = self.profile_now == key;
                        let b = egui::Button::new(
                            RichText::new(text)
                                .family(if on { semibold() } else { FontFamily::Proportional })
                                .color(if on { pal::TEXT } else { pal::MUTED }),
                        )
                        .fill(if on { pal::CARD } else { Color32::TRANSPARENT })
                        .corner_radius(CornerRadius::same(7))
                        .min_size(vec2(74.0, 24.0));
                        if ui.add(b).on_hover_text(tip).clicked() {
                            pick = Some(key);
                        }
                    }
                    if let Some(p) = pick {
                        self.set_profile(p);
                    }
                });
                ui.label(RichText::new(tr!("Motore", "Engine")).size(11.5).color(pal::MUTED));
            });
        });
        if let Some(e) = self.worker_err.lock().unwrap().clone() {
            ui.colored_label(pal::RED, trf!("La separazione non è attiva: {e}", "Separation is not running: {e}"));
        }
    }

    // ------------------------------------------------------------------ barra laterale
    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(12.0);
        section_label(ui, tr!("LIBRERIA", "LIBRARY"));
        ui.add_space(2.0);
        if self.loading.is_some() && self.lib.is_none() {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0).color(pal::MUTED));
                ui.label(RichText::new(tr!("Lettura della libreria…", "Reading the library…")).color(pal::MUTED));
            });
            return;
        }
        if let Some(e) = &self.lib_err {
            ui.colored_label(pal::RED, e);
        }
        let Some(l) = &self.lib else {
            ui.label(RichText::new(tr!("Nessuna chiavetta", "No stick")).color(pal::MUTED));
            return;
        };
        let mut pick: Option<Option<i64>> = None;
        let mut toggle: Option<i64> = None;
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            let done_all = l.tracks.values().filter(|t| has_stems(t)).count();
            if side_row(ui, "♫", tr!("Tutte le tracce", "All tracks"), done_all, l.tracks.len(), self.cur.is_none(), 0.0) {
                pick = Some(None);
            }
            ui.add_space(10.0);
            section_label(ui, "PLAYLIST");
            fn walk(ui: &mut egui::Ui, ps: &[Playlist], l: &Lib, app: &App, depth: f32, pick: &mut Option<Option<i64>>, toggle: &mut Option<i64>) {
                for p in ps {
                    if p.folder {
                        let open = !app.collapsed.contains(&p.id);
                        if folder_row(ui, &p.name, open, depth) {
                            *toggle = Some(p.id);
                        }
                        if open {
                            walk(ui, &p.children, l, app, depth + 1.0, pick, toggle);
                        }
                    } else {
                        let done = p.tracks.iter().filter_map(|i| l.tracks.get(i)).filter(|t| has_stems(t)).count();
                        if side_row(ui, "≡", &p.name, done, p.tracks.len(), app.cur == Some(p.id), depth) {
                            *pick = Some(Some(p.id));
                        }
                    }
                }
            }
            walk(ui, &l.tree, l, self, 0.0, &mut pick, &mut toggle);
        });
        if let Some(p) = pick {
            self.cur = p;
            self.sel.clear();
        }
        if let Some(id) = toggle
            && !self.collapsed.remove(&id)
        {
            self.collapsed.insert(id);
        }
    }

    // ------------------------------------------------------------------ tracce
    fn tracks(&mut self, ui: &mut egui::Ui) {
        let Some(l) = &self.lib else {
            empty_state(ui, if self.usbs.is_empty() {
                (tr!("Collega una chiavetta", "Connect a stick"), tr!("Serve una chiavetta USB esportata da rekordbox (cartella PIONEER).", "It needs a USB stick exported by rekordbox (PIONEER folder)."))
            } else {
                (tr!("Scegli una chiavetta", "Pick a stick"), tr!("Dal menu in alto.", "From the menu at the top."))
            });
            return;
        };
        let ids = self.ids();
        let list: Vec<&Track> = ids.iter().filter_map(|i| l.tracks.get(i)).collect();
        let name = self.cur.and_then(|id| find_pl(&l.tree, id)).map(|p| p.name.clone()).unwrap_or_else(|| tr!("Tutte le tracce", "All tracks").into());
        let done = list.iter().filter(|t| has_stems(t)).count();
        let total_s: i64 = list.iter().map(|t| t.length_s.max(0)).sum();

        ui.add_space(18.0);
        ui.label(RichText::new(&name).size(24.0).family(bold()));
        ui.label(RichText::new(trf!("{} tracce · {} · {done} con stem", "{} tracks · {} · {done} with stems", list.len(), fmt_total(total_s))).color(pal::MUTED));
        ui.add_space(4.0);
        thin_bar(ui, 240.0, if list.is_empty() { 0.0 } else { done as f32 / list.len() as f32 }, pal::GREEN);
        ui.add_space(14.0);

        let selectable: Vec<i64> = list.iter().filter(|t| t.folder.is_some()).map(|t| t.id).collect();
        let without: Vec<i64> = list.iter().filter(|t| t.folder.is_some() && !has_stems(t)).map(|t| t.id).collect();
        let sel_here: Vec<&&Track> = list.iter().filter(|t| self.sel.contains(&t.id)).collect();
        let todo = sel_here.iter().filter(|t| !has_stems(t)).count();
        let kb = estimate_kb(sel_here.iter().filter(|t| !has_stems(t)).map(|t| t.length_s as f64));
        let (mut go, mut redo, mut all, mut none, mut missing) = (false, false, false, false, false);
        ui.horizontal(|ui| {
            ui.label(RichText::new(tr!("Seleziona", "Select")).color(pal::MUTED));
            all = ghost_button(ui, tr!("Tutte", "All"));
            missing = ghost_button(ui, tr!("Senza stem", "Without stems"));
            none = ghost_button(ui, tr!("Nessuna", "None"));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = if todo > 0 { trf!("Separa {todo} tracce", "Separate {todo} tracks") } else { tr!("Separa", "Separate").into() };
                go = primary_button(ui, &label, todo > 0);
                redo = ui
                    .add_enabled(!sel_here.is_empty(), egui::Button::new(tr!("Rifai", "Redo")).min_size(vec2(0.0, 30.0)))
                    .on_hover_text(tr!("Rifà gli stem delle tracce selezionate con il motore attuale", "Redoes the stems of the selected tracks with the current engine"))
                    .clicked();
            });
        });
        ui.label(
            RichText::new(if sel_here.is_empty() {
                tr!("Clicca le tracce per selezionarle.", "Click tracks to select them.").to_owned()
            } else {
                trf!("{} selezionate · {todo} da separare · ~{} sulla chiavetta", "{} selected · {todo} to separate · ~{} on the stick", sel_here.len(), fmt_kb(kb))
            })
            .size(11.5)
            .color(pal::FAINT),
        );
        if let Some((n, t)) = &self.notice
            && t.elapsed() < Duration::from_secs(6)
        {
            ui.label(RichText::new(n).color(pal::GREEN));
        }
        ui.add_space(10.0);

        let w = ui.available_width();
        let (c_check, c_dur, c_stem) = (36.0, 70.0, 180.0);
        let c_title = (w - c_check - c_dur - c_stem).max(160.0);
        let (hr, _) = ui.allocate_exact_size(vec2(w, 18.0), Sense::hover());
        for (t, x) in [(tr!("TITOLO", "TITLE"), c_check), (tr!("DURATA", "LENGTH"), c_check + c_title), (tr!("STEM", "STEMS"), c_check + c_title + c_dur)] {
            ui.painter().text(egui::pos2(hr.left() + x, hr.center().y), egui::Align2::LEFT_CENTER, t, FontId::new(10.5, semibold()), pal::FAINT);
        }
        let (r, _) = ui.allocate_exact_size(vec2(w, 1.0), Sense::hover());
        ui.painter().rect_filled(r, 0.0, pal::LINE);
        ui.add_space(2.0);

        let row_h = 48.0;
        let mut flips = Vec::new();
        egui::ScrollArea::vertical().auto_shrink([false; 2]).show_rows(ui, row_h, list.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for t in &list[range] {
                let selected = self.sel.contains(&t.id);
                let usable = t.folder.is_some();
                let (rect, resp) = ui.allocate_exact_size(vec2(w, row_h), if usable { Sense::click() } else { Sense::hover() });
                let p = ui.painter_at(rect);
                let bg = rect.shrink2(vec2(0.0, 2.0));
                if selected {
                    p.rect_filled(bg, CornerRadius::same(9), alpha(pal::ACCENT, 36));
                } else if resp.hovered() {
                    p.rect_filled(bg, CornerRadius::same(9), pal::CARD);
                }
                let cb = egui::Rect::from_center_size(egui::pos2(rect.left() + 18.0, rect.center().y), Vec2::splat(17.0));
                if selected {
                    p.rect_filled(cb, CornerRadius::same(5), pal::ACCENT);
                    p.text(cb.center(), egui::Align2::CENTER_CENTER, "✓", FontId::new(11.5, bold()), Color32::WHITE);
                } else {
                    p.rect_stroke(cb, CornerRadius::same(5), Stroke::new(1.3, if usable { pal::FAINT } else { pal::LINE }), egui::StrokeKind::Inside);
                }
                let tx = rect.left() + c_check;
                let title = if t.title.is_empty() { &t.key } else { &t.title };
                let g1 = truncated(ui, title, FontId::new(13.5, semibold()), if usable { pal::TEXT } else { pal::MUTED }, c_title - 16.0);
                let g2 = truncated(ui, t.path.trim_start_matches('/'), FontId::proportional(11.0), pal::FAINT, c_title - 16.0);
                p.galley(egui::pos2(tx, rect.top() + 8.0), g1, pal::TEXT);
                p.galley(egui::pos2(tx, rect.top() + 27.0), g2, pal::FAINT);
                p.text(egui::pos2(tx + c_title, rect.center().y), egui::Align2::LEFT_CENTER, fmt_dur(t.length_s), FontId::new(12.5, FontFamily::Monospace), pal::MUTED);
                let (txt, col) = match t.status.as_str() {
                    "azm" | "both" => {
                        let e = t.engine.to_lowercase();
                        let kind = if e.contains("roformer") || e.contains("quality") { tr!("Qualità", "Quality") } else if e.contains("neural") { "Neural" } else if e.contains("demucs") { tr!("Veloce", "Fast") } else { "AZM" };
                        let date = t.created.get(5..10).map(|d| format!(" · {}/{}", &d[3..5], &d[0..2])).unwrap_or_default();
                        (format!("✓ {kind}{date}{}", if t.status == "both" { " + ogg" } else { "" }), if kind == tr!("Qualità", "Quality") { pal::PURPLE } else { pal::GREEN })
                    }
                    "ogg" => ("ogg AZ-MODS".into(), pal::ORANGE),
                    "n/a" => (tr!("nome non utilizzabile", "unusable name").into(), pal::RED),
                    "empty" => (tr!("cartella vuota", "empty folder").into(), pal::RED),
                    _ => (tr!("senza stem", "no stems").into(), pal::FAINT),
                };
                let g = ui.painter().layout_no_wrap(txt, FontId::new(11.5, semibold()), col);
                let pr = egui::Rect::from_min_size(egui::pos2(tx + c_title + c_dur, rect.center().y - 11.0), g.size() + vec2(18.0, 8.0));
                if t.status != "none" {
                    p.rect_filled(pr, CornerRadius::same(99), alpha(col, 30));
                }
                p.galley(pr.center() - g.size() / 2.0, g, col);
                if resp.clicked() {
                    flips.push(t.id);
                }
            }
        });
        for id in flips {
            if !self.sel.remove(&id) {
                self.sel.insert(id);
            }
        }
        if all {
            self.sel.extend(selectable);
        }
        if none {
            self.sel.clear();
        }
        if missing {
            self.sel = without.into_iter().collect();
        }
        if go {
            self.enqueue(false);
        }
        if redo {
            self.confirm_redo = true;
        }
    }

    // ------------------------------------------------------------------ coda
    fn queue(&mut self, ui: &mut egui::Ui) {
        ui.add_space(12.0);
        let get = |j: &Map<String, Value>, k: &str| j.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
        let count = |s: &str| self.counts.get(s).map_or(0, |c| c.0);
        let (queued, done, errors) = (count("queued") + count("waiting"), count("done"), count("error"));
        let paused = self.paused();
        let speed = self.forecast.1.unwrap_or(match self.profile_now.as_str() {
            "quality" => 1.9,
            "neural" => 10.5,
            _ => 9.5,
        });

        // la più recente: quella prima può essere ancora in scrittura
        let working = self.jobs.iter().rfind(|j| get(j, "state") == "working").cloned();
        card(ui, |ui| {
            ui.horizontal(|ui| {
                section_label(ui, tr!("IN LAVORAZIONE", "IN PROGRESS"));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if paused {
                        pill(ui, tr!("IN PAUSA", "PAUSED"), pal::ORANGE);
                    }
                });
            });
            ui.add_space(4.0);
            match (&working, paused) {
                (Some(j), false) => {
                    ui.horizontal(|ui| {
                        // indicatore leggero: niente ridisegno continuo (lo spinner di egui ridisegna a 60 fps)
                        let (r, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                        let phase = (ui.input(|i| i.time) * 2.0).floor() as i32 % 2 == 0;
                        ui.painter().circle_filled(r.center(), if phase { 5.5 } else { 4.0 }, pal::ACCENT);
                        let t = if get(j, "title").is_empty() { get(j, "key") } else { get(j, "title") };
                        ui.add(egui::Label::new(RichText::new(t).family(semibold())).truncate());
                    });
                    let since = j.get("updated").and_then(Value::as_f64).map(|u| (now_s() - u).max(0.0)).unwrap_or(0.0);
                    let dur = j.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
                    let expect = (dur / speed).max(1.0) + 3.0;
                    ui.add_space(4.0);
                    thin_bar(ui, ui.available_width(), (since / expect).min(0.97) as f32, pal::ACCENT);
                    ui.label(RichText::new(trf!("{:.0} s su ~{:.0} s previsti", "{:.0} s of ~{:.0} s expected", since, expect)).size(11.5).color(pal::MUTED));
                }
                (_, true) => {
                    ui.label(RichText::new(tr!("Coda ferma. Premi Continua per riprendere.", "Queue stopped. Press Continue to resume.")).color(pal::MUTED));
                }
                (None, false) => {
                    let msg = if queued > 0 {
                        self.jobs.iter().find(|j| { let m = get(j, "message"); m.starts_with("in pausa") || m.starts_with("paused") }).map(|j| get(j, "message"))
                            .unwrap_or_else(|| tr!("In partenza…", "Starting…").into())
                    } else {
                        tr!("Niente in coda. Scegli delle tracce e premi Separa.", "Nothing queued. Pick some tracks and press Separate.").into()
                    };
                    ui.label(RichText::new(msg).color(pal::MUTED));
                }
            }
        });
        ui.add_space(10.0);

        let skipped = count("skipped");
        ui.columns(4, |cols| {
            for (ui, (n, label, col)) in cols.iter_mut().zip([
                (queued, tr!("in coda", "queued"), pal::TEXT),
                (done, tr!("fatte", "done"), pal::GREEN),
                (skipped, tr!("saltate", "skipped"), pal::MUTED),
                (errors, tr!("errori", "errors"), if errors > 0 { pal::RED } else { pal::MUTED }),
            ]) {
                egui::Frame::NONE.fill(pal::CARD).corner_radius(CornerRadius::same(10)).stroke(Stroke::new(1.0, pal::LINE))
                    .inner_margin(Margin::symmetric(12, 8)).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new(n.to_string()).size(19.0).family(bold()).color(col));
                        ui.label(RichText::new(label).size(11.0).color(pal::MUTED));
                    });
            }
        });
        if queued > 0 {
            ui.add_space(6.0);
            let left = fmt_total(((self.forecast.0 / speed) as i64).max(60));
            ui.label(RichText::new(trf!("Tempo rimanente: circa {left}", "Time left: about {left}")).size(12.0).color(pal::MUTED));
        }
        ui.add_space(8.0);
        let (mut retry, mut clear, mut export) = (false, false, false);
        ui.horizontal(|ui| {
            retry = ui.add_enabled(errors > 0, egui::Button::new(tr!("Riprova errori", "Retry errors"))).clicked();
            clear = ui.add_enabled(done + skipped > 0, egui::Button::new(tr!("Togli completate", "Clear done"))).clicked();
        });
        if !self.real_now && self.usb.is_some() {
            ui.add_space(4.0);
            export = ui
                .add(egui::Button::new(RichText::new(tr!("⇪  Copia sulla chiavetta…", "⇪  Copy to stick…")).family(semibold())).min_size(vec2(ui.available_width(), 30.0)))
                .on_hover_text(tr!("Copia sulla chiavetta vera gli stem già fatti in modalità prova, senza rifare la separazione", "Copies the stems already made in test mode to the real stick, without separating again"))
                .clicked();
        }
        if export {
            self.start_export_plan();
        }
        if let Some(q) = self.q.clone() {
            if retry {
                let _ = q.retry(&q.ids_in("error"));
                self.refresh_soon();
            }
            if clear {
                let _ = q.remove(&[q.ids_in("done"), q.ids_in("skipped")].concat());
                self.refresh_soon();
            }
        }
        ui.add_space(14.0);
        section_label(ui, tr!("CODA", "QUEUE"));
        ui.add_space(4.0);

        // il Log aperto (~190 px) deve stare nella finestra: la lista gli lascia lo spazio
        let list_h = (ui.available_height() - if self.log_open { 236.0 } else { 46.0 }).max(120.0);
        egui::ScrollArea::vertical().id_salt("jobs").max_height(list_h).auto_shrink([false, false]).show(ui, |ui| {
            if self.jobs.is_empty() {
                ui.label(RichText::new(tr!("La coda è vuota.", "The queue is empty.")).color(pal::MUTED));
            }
            let w = ui.available_width();
            for j in self.jobs.iter().take(150) {
                let st = get(j, "state");
                let (col, label) = match st.as_str() {
                    "done" => (pal::GREEN, tr!("fatta", "done")),
                    "error" => (pal::RED, tr!("errore", "error")),
                    "skipped" => (pal::MUTED, tr!("saltata", "skipped")),
                    "working" => (pal::ACCENT, tr!("in corso", "working")),
                    _ => (pal::FAINT, tr!("in coda", "queued")),
                };
                let title = if get(j, "title").is_empty() { get(j, "key") } else { get(j, "title") };
                let msg = get(j, "message");
                let kb = j.get("kb").and_then(Value::as_f64).map(|k| format!("{k:.0} KB · ")).unwrap_or_default();
                let sub = format!("{kb}{msg}");
                let h = if sub.is_empty() { 26.0 } else { 40.0 };
                let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
                let p = ui.painter_at(rect);
                if resp.hovered() {
                    p.rect_filled(rect, CornerRadius::same(7), pal::CARD);
                }
                p.circle_filled(egui::pos2(rect.left() + 8.0, rect.top() + 13.0), 3.5, col);
                let lg = ui.painter().layout_no_wrap(label.to_owned(), FontId::new(11.0, semibold()), col);
                let lw = lg.size().x;
                p.galley(egui::pos2(rect.right() - 6.0 - lw, rect.top() + 13.0 - lg.size().y / 2.0), lg, col);
                let tg = truncated(ui, &title, FontId::proportional(12.5), pal::SOFT, w - lw - 34.0);
                p.galley(egui::pos2(rect.left() + 20.0, rect.top() + 13.0 - tg.size().y / 2.0), tg, pal::SOFT);
                if !sub.is_empty() {
                    let sg = truncated(ui, &sub, FontId::proportional(11.0), if st == "error" { pal::RED } else { pal::FAINT }, w - 28.0);
                    p.galley(egui::pos2(rect.left() + 20.0, rect.top() + 22.0), sg, pal::FAINT);
                }
            }
        });
        ui.add_space(6.0);
        let log = egui::CollapsingHeader::new(RichText::new("Log").size(12.0).color(pal::MUTED)).open(Some(self.log_open)).show(ui, |ui| {
            egui::Frame::NONE.fill(Color32::from_rgb(0x0e, 0x0f, 0x12)).corner_radius(CornerRadius::same(8)).inner_margin(Margin::same(8)).show(ui, |ui| {
                egui::ScrollArea::vertical().id_salt("log").max_height(160.0).stick_to_bottom(true).auto_shrink([false, true]).show(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(self.log.concat()).monospace().size(10.5).color(pal::MUTED)).wrap());
                });
            });
        });
        if log.header_response.clicked() {
            self.log_open = !self.log_open;
        }
    }

    fn status_bar(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let where_ = match &self.usb {
                Some(u) if self.real_now => trf!("Gli stem vengono scritti in {}/STEMS", "Stems are written to {}/STEMS", u.display()),
                Some(u) => trf!("Modalità prova: gli stem vanno in {}", "Test mode: stems go to {}", stems_root(&self.cfg, u).join("STEMS").display()),
                None => tr!("Nessuna chiavetta collegata", "No stick connected").into(),
            };
            ui.label(RichText::new(where_).size(11.0).color(pal::FAINT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(trf!("{} · archivio {} set · AZM v1 · app {}", "{} · archive {} sets · AZM v1 · app {}", profile(&self.cfg).desc, self.archived, env!("CARGO_PKG_VERSION"))).size(11.0).color(pal::FAINT))
                    .on_hover_text(tr!("Stem già fatti: una traccia con lo stesso file (anche su un'altra chiavetta) li riusa senza separare di nuovo", "Stems already made: a track with the same file (even on another stick) reuses them without separating again"));
            });
        });
    }

    // ------------------------------------------------------------------ finestre di dialogo
    fn dialogs(&mut self, ctx: &egui::Context) {
        if self.confirm_redo {
            let mut close = None;
            egui::Modal::new(egui::Id::new("redo")).show(ctx, |ui| {
                ui.set_width(380.0);
                ui.label(RichText::new(tr!("Rifare gli stem?", "Redo the stems?")).size(17.0).family(bold()));
                ui.add_space(4.0);
                ui.label(RichText::new(tr!("Le tracce selezionate vengono separate di nuovo con il motore attuale; i file stems.azm esistenti vengono sostituiti.", "The selected tracks are separated again with the current engine; the existing stems.azm files are replaced.")).color(pal::MUTED));
                ui.add_space(12.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if primary_button(ui, tr!("Rifai", "Redo"), true) {
                        close = Some(true);
                    }
                    if ui.button(tr!("Annulla", "Cancel")).clicked() {
                        close = Some(false);
                    }
                });
            });
            if let Some(ok) = close {
                self.confirm_redo = false;
                if ok {
                    self.enqueue(true);
                }
            }
        }
        if self.archive_open {
            let (mut close, mut delete, mut keep) = (false, false, false);
            egui::Modal::new(egui::Id::new("archive")).show(ctx, |ui| {
                ui.set_width(560.0);
                ui.label(RichText::new(tr!("Archivio degli stem", "Stems archive")).size(18.0).family(bold()));
                ui.label(RichText::new(trf!(
                    "{} set · {} sul Mac. Una traccia con lo stesso file, su qualsiasi chiavetta, riusa il suo set senza separare di nuovo.",
                    "{} sets · {} on the Mac. A track with the same file, on any stick, reuses its set without separating again.",
                    self.arch_size.0,
                    fmt_kb(self.arch_size.1)
                )).color(pal::MUTED));
                ui.add_space(10.0);
                section_label(ui, tr!("NON PIÙ USATI", "NO LONGER USED"));
                if self.unused.is_empty() {
                    ui.label(RichText::new(tr!("Niente da eliminare.", "Nothing to delete.")).color(pal::MUTED));
                } else {
                    ui.label(RichText::new(trf!(
                        "Queste canzoni mancano da {} collegamenti di fila su tutte le chiavette che le avevano. Eliminare il set libera spazio; se la canzone torna, verrà separata di nuovo.",
                        "These songs have been missing for {} connections in a row from every stick that had them. Deleting a set frees space; if the song comes back, it is separated again.",
                        jobs::ARCHIVE_MISSES
                    )).color(pal::MUTED));
                    ui.add_space(6.0);
                    let sel_kb: f64 = self.unused.iter().filter(|u| self.unused_sel.contains(&u.file)).map(|u| u.kb).sum();
                    ui.horizontal(|ui| {
                        if ghost_button(ui, tr!("Tutti", "All")) {
                            self.unused_sel = self.unused.iter().map(|u| u.file.clone()).collect();
                        }
                        if ghost_button(ui, tr!("Nessuno", "None")) {
                            self.unused_sel.clear();
                        }
                        ui.label(RichText::new(trf!("{} selezionati · {}", "{} selected · {}", self.unused_sel.len(), fmt_kb(sel_kb))).color(pal::FAINT));
                    });
                    egui::ScrollArea::vertical().max_height(320.0).auto_shrink([false, true]).show(ui, |ui| {
                        for u in &self.unused {
                            let mut on = self.unused_sel.contains(&u.file);
                            ui.horizontal(|ui| {
                                if ui.checkbox(&mut on, RichText::new(&u.name).family(semibold())).changed() {
                                    if on {
                                        self.unused_sel.insert(u.file.clone());
                                    } else {
                                        self.unused_sel.remove(&u.file);
                                    }
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(RichText::new(fmt_kb(u.kb)).color(pal::MUTED));
                                    ui.label(RichText::new(&u.sticks).size(11.0).color(pal::FAINT));
                                });
                            });
                        }
                    });
                }
                ui.add_space(12.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let any = !self.unused_sel.is_empty();
                    if primary_button(ui, &trf!("Elimina {} set", "Delete {} sets", self.unused_sel.len()), any) {
                        delete = true;
                    }
                    if ui.add_enabled(any, egui::Button::new(tr!("Tieni", "Keep"))).on_hover_text(tr!("Restano nell'archivio e non vengono più proposti", "They stay in the archive and are not proposed again")).clicked() {
                        keep = true;
                    }
                    if ui.button(tr!("Chiudi", "Close")).clicked() {
                        close = true;
                    }
                });
            });
            if (delete || keep)
                && let Some(q) = &self.q
            {
                let files: Vec<String> = self.unused_sel.iter().cloned().collect();
                let r = if delete { q.archive_remove(&files).map(|_| ()) } else { q.archive_keep(&files) };
                if let Err(e) = r {
                    self.notice = Some((trf!("Errore: {e:#}", "Error: {e:#}"), Instant::now()));
                }
                self.unused = q.archive_unused();
                self.unused_sel.clear();
                self.arch_size = q.archive_size();
                self.unused_n = self.unused.len();
                self.archived = self.arch_size.0;
            }
            if close {
                self.archive_open = false;
            }
        }
        if self.settings_open {
            let mut close = None;
            egui::Modal::new(egui::Id::new("settings")).show(ctx, |ui| {
                ui.set_width(460.0);
                ui.label(RichText::new(tr!("Impostazioni", "Settings")).size(18.0).family(bold()));
                ui.add_space(10.0);
                section_label(ui, tr!("DOVE SCRIVERE GLI STEM", "WHERE TO WRITE THE STEMS"));
                ui.radio_value(&mut self.s_mode, "test".to_owned(), tr!("Chiavetta di prova (cartella sul disco del Mac)", "Test stick (a folder on the Mac)"));
                ui.radio_value(&mut self.s_mode, "real".to_owned(), tr!("Chiavetta vera", "Real stick"));
                if self.s_mode == "real" && !self.real_now {
                    ui.add_space(6.0);
                    egui::Frame::NONE.fill(alpha(pal::RED, 26)).corner_radius(CornerRadius::same(8)).inner_margin(Margin::same(10)).show(ui, |ui| {
                        ui.label(RichText::new(tr!("Gli stem verranno scritti nella cartella STEMS della chiavetta vera (mai i file audio né il database rekordbox).", "Stems will be written to the STEMS folder of the real stick (never the audio files or the rekordbox database).")).color(pal::RED));
                        ui.label(trf!("Per confermare scrivi {}:", "To confirm, type {}:", crate::confirm_phrase()));
                        ui.add(egui::TextEdit::singleline(&mut self.s_confirm).desired_width(f32::INFINITY));
                    });
                }
                ui.add_space(10.0);
                section_label(ui, tr!("MOTORE", "ENGINE"));
                ui.label(RichText::new(tr!("Si sceglie in alto (Veloce / Neural / Qualità); vale per le tracce che partono da quel momento.", "Chosen at the top (Fast / Neural / Quality); it applies to the tracks that start from then on.")).color(pal::MUTED));
                ui.add_space(4.0);
                ui.checkbox(&mut self.s_fast_bg, tr!("Velocità piena anche in secondo piano", "Full speed in the background too"))
                    .on_hover_text(tr!("Attiva: macOS non rallenta la coda quando la finestra è nascosta o lo schermo è spento. Spenta: più lenta, consuma meno. Vale dalla prossima traccia.", "On: macOS does not slow the queue when the window is hidden or the screen is off. Off: slower, uses less power. Applies from the next track."));
                ui.add_space(10.0);
                section_label(ui, "CARTELLA DATI (CODA, LOG, TEMPORANEI)");
                ui.label(RichText::new(self.cfg.data_dir().display().to_string()).size(11.5).color(pal::MUTED));
                if let Some(e) = &self.s_err {
                    ui.add_space(6.0);
                    ui.colored_label(pal::RED, e);
                }
                ui.add_space(14.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if primary_button(ui, tr!("Salva", "Save"), true) {
                        close = Some(true);
                    }
                    if ui.button(tr!("Annulla", "Cancel")).clicked() {
                        close = Some(false);
                    }
                });
            });
            match close {
                Some(false) => self.settings_open = false,
                Some(true) => {
                    if self.s_mode == "real" && !self.real_now && !crate::is_confirm(&self.s_confirm) {
                        self.s_err = Some(tr!("Per scrivere sulla chiavetta vera serve la conferma esplicita.", "Writing to the real stick needs an explicit confirmation.").into());
                    } else {
                        match self.cfg.save(&json!({"write_mode": self.s_mode, "full_speed": self.s_fast_bg})) {
                            Ok(_) => {
                                if let Some(q) = &self.q {
                                    q.log(&trf!("impostazioni salvate: write_mode={} full_speed={}", "settings saved: write_mode={} full_speed={}", self.s_mode, self.s_fast_bg));
                                }
                                self.real_now = self.s_mode == "real";
                                self.settings_open = false;
                                self.load_lib();
                            }
                            Err(e) => self.s_err = Some(format!("{e:#}")),
                        }
                    }
                }
                None => {}
            }
        }
    }
}

fn side_row(ui: &mut egui::Ui, icon: &str, name: &str, done: usize, total: usize, on: bool, depth: f32) -> bool {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 32.0), Sense::click());
    let p = ui.painter_at(rect);
    if on {
        p.rect_filled(rect, CornerRadius::same(8), alpha(pal::ACCENT, 46));
    } else if resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(8), pal::CARD);
    }
    let x = rect.left() + 10.0 + depth * 14.0;
    p.text(egui::pos2(x, rect.center().y), egui::Align2::LEFT_CENTER, icon, FontId::proportional(12.0), if on { pal::ACCENT } else { pal::FAINT });
    let full = done == total && total > 0;
    let cg = ui.painter().layout_no_wrap(format!("{done}/{total}"), FontId::new(11.0, FontFamily::Monospace), if full { pal::GREEN } else { pal::FAINT });
    let maxw = (rect.right() - 12.0 - cg.size().x - 8.0) - (x + 18.0);
    let g = truncated(ui, name, FontId::new(13.0, if on { semibold() } else { FontFamily::Proportional }), if on { pal::TEXT } else { pal::SOFT }, maxw);
    p.galley(egui::pos2(x + 18.0, rect.center().y - g.size().y / 2.0), g, pal::TEXT);
    p.galley(egui::pos2(rect.right() - 10.0 - cg.size().x, rect.center().y - cg.size().y / 2.0), cg, pal::FAINT);
    resp.clicked()
}

fn folder_row(ui: &mut egui::Ui, name: &str, open: bool, depth: f32) -> bool {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 28.0), Sense::click());
    let p = ui.painter_at(rect);
    if resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(8), pal::CARD);
    }
    let x = rect.left() + 10.0 + depth * 14.0;
    p.text(egui::pos2(x, rect.center().y), egui::Align2::LEFT_CENTER, if open { "▾" } else { "▸" }, FontId::proportional(11.0), pal::MUTED);
    p.text(egui::pos2(x + 18.0, rect.center().y), egui::Align2::LEFT_CENTER, name, FontId::new(12.5, semibold()), pal::MUTED);
    resp.clicked()
}

fn empty_state(ui: &mut egui::Ui, (title, sub): (&str, &str)) {
    ui.add_space(ui.available_height() * 0.3);
    ui.vertical_centered(|ui| {
        logo(ui, 64.0);
        ui.add_space(12.0);
        ui.label(RichText::new(title).size(18.0).family(bold()));
        ui.label(RichText::new(sub).color(pal::MUTED));
    });
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll();
        let ctx = ui.ctx().clone();
        ctx.request_repaint_after(Duration::from_millis(500));
        egui::Panel::top("header")
            .frame(egui::Frame::NONE.fill(pal::SIDE).inner_margin(Margin::symmetric(16, 8)).stroke(Stroke::new(1.0, pal::LINE)))
            .show(ui, |ui| self.header(ui));
        egui::Panel::bottom("status")
            .frame(egui::Frame::NONE.fill(pal::SIDE).inner_margin(Margin::symmetric(16, 5)))
            .show(ui, |ui| self.status_bar(ui));
        egui::Panel::left("sidebar")
            .resizable(true)
            .default_size(270.0)
            .min_size(200.0)
            .frame(egui::Frame::NONE.fill(pal::SIDE).inner_margin(Margin::symmetric(10, 0)))
            .show(ui, |ui| self.sidebar(ui));
        egui::Panel::right("queue")
            .resizable(true)
            .default_size(360.0)
            .min_size(290.0)
            .frame(egui::Frame::NONE.fill(pal::SIDE).inner_margin(Margin::symmetric(14, 0)))
            .show(ui, |ui| self.queue(ui));
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(pal::BG).inner_margin(Margin::symmetric(24, 0)))
            .show(ui, |ui| self.tracks(ui));
        self.dialogs(&ctx);
        self.export_dialog(&ctx);
    }
}

pub fn run(cfg: Config, models: PathBuf) -> anyhow::Result<()> {
    let app = App::new(cfg, models)?;
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../../../resources/icon-1024.png")).unwrap_or_default();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1360.0, 820.0])
            .with_min_inner_size([1040.0, 580.0])
            .with_title("AZ Stem")
            .with_icon(icon),
        centered: true,
        ..Default::default()
    };
    eframe::run_native("AZ Stem", options, Box::new(move |cc| {
        install_theme(&cc.egui_ctx);
        Ok(Box::new(app))
    }))
    .map_err(|e| anyhow::anyhow!(trf!("finestra: {e}", "window: {e}")))
}

// ---------------------------------------------------------------------- rendering di prova
#[cfg(test)]
mod snapshot {
    //! `cargo test -p azstems --release ui_snapshots -- --nocapture`: disegna l'interfaccia con dati
    //! di esempio fuori schermo (GPU, nessuna finestra) e salva i PNG in data/app-rs/ui/.
    use super::*;

    fn track(id: i64, title: &str, artist: &str, len: i64, status: &str, engine: &str) -> Track {
        let path = format!("/Contents/{artist}/UnknownAlbum/{title} - {artist}.m4a");
        let key = library::track_key(&path);
        Track {
            id, title: format!("{title} - {artist}"), path, size: 0, length_s: len, sample_rate: 44_100,
            folder: Some(key.clone()), key, status: status.into(), engine: engine.into(),
            created: if matches!(status, "azm" | "both") { "2026-11-17T16:20:00Z".into() } else { String::new() },
        }
    }

    fn demo(state: &str) -> App {
        let dir = std::env::temp_dir().join("azstems-ui-demo");
        let cfg = Config { settings_file: dir.join("settings.json") };
        let mut a = App::blank(cfg, None, Arc::new(Mutex::new(None)));
        a.has_neural = true;
        a.demo_paused = Some(state == "paused");
        a.log_open = state == "paused";
        if state == "empty" {
            return a;
        }
        let rows = [
            ("Can't Take My Eyes Off You", "Boys Town Gang", 302, "azm", "stemd htdemucs (fast)"),
            ("Der Kommissar", "Falco", 222, "azm", "stemd htdemucs (fast)"),
            ("Don't You Want Me", "The Human League", 236, "azm", "stemd BS-RoFormer (quality)"),
            ("September", "Earth, Wind & Fire", 215, "none", ""),
            ("Ring My Bell", "Anita Ward", 278, "none", ""),
            ("Rock The Boat", "Hues Corporation", 197, "ogg", ""),
            ("I Love America", "Patrick Juvet", 384, "none", ""),
            ("Stayin' Alive", "Bee Gees", 285, "both", "stemd htdemucs (fast)"),
            ("Le Freak", "CHIC", 330, "none", ""),
            ("Funkytown", "Lipps Inc.", 239, "none", ""),
            ("Daddy Cool", "Boney M.", 208, "azm", "stemd htdemucs (fast)"),
            ("Upside Down", "Diana Ross", 245, "none", ""),
            ("Born To Be Alive", "Patrick Hernandez", 367, "none", ""),
            ("Celebration", "Kool & The Gang", 291, "none", ""),
        ];
        let mut tracks = HashMap::new();
        for (i, (t, ar, len, st, eng)) in rows.iter().enumerate() {
            let id = i as i64 + 1;
            tracks.insert(id, track(id, t, ar, *len, st, eng));
        }
        let all: Vec<i64> = (1..=rows.len() as i64).collect();
        let tree = vec![
            Playlist::demo(100, "Wedding", false, vec![4, 5, 9, 10], vec![]),
            Playlist::demo(101, "Parties", true, vec![], vec![
                Playlist::demo(102, "80s", false, all.clone(), vec![]),
                Playlist::demo(103, "Dinner", false, vec![1, 2, 3, 11], vec![]),
                Playlist::demo(104, "Slow", false, vec![7], vec![]),
            ]),
            Playlist::demo(105, "Beach bar", true, vec![], vec![
                Playlist::demo(106, "Latin", false, vec![8, 12, 13], vec![]),
                Playlist::demo(107, "Summer", false, vec![6, 14], vec![]),
            ]),
        ];
        let root = PathBuf::from("/Volumes/USB");
        a.usbs = vec![root.clone()];
        a.usb = Some(root.clone());
        a.lib = Some(Lib { root, tracks, tree, all });
        a.cur = Some(102);
        a.sel = [4, 5, 7, 9].into_iter().collect();
        let job = |id: i64, title: &str, state: &str, msg: &str, kb: Option<f64>, upd: f64| {
            let mut m = Map::new();
            m.insert("id".into(), id.into());
            m.insert("title".into(), title.into());
            m.insert("key".into(), title.into());
            m.insert("state".into(), state.into());
            m.insert("message".into(), msg.into());
            m.insert("duration".into(), 278.0.into());
            m.insert("updated".into(), upd.into());
            if let Some(k) = kb {
                m.insert("kb".into(), k.into());
            }
            m
        };
        let t = now_s();
        a.jobs = vec![
            job(7, "Ring My Bell - Anita Ward", if state == "paused" { "queued" } else { "working" },
                if state == "paused" { tr!("fermata (Stop): riparte con Continua", "stopped (Stop): resumes with Continue") } else { tr!("separazione con stemd htdemucs (fast)", "separating with stemd htdemucs (fast)") }, None, t - 14.0),
            job(8, "Le Freak - CHIC", "queued", "", None, t),
            job(9, "Funkytown - Lipps Inc.", "queued", "", None, t),
            job(6, "Daddy Cool - Boney M.", "done", tr!("ok in 24 s (separazione 21 s = 9.9x tempo reale)", "ok in 24 s (separation 21 s = 9.9x real time)"), Some(1312.0), t - 60.0),
            job(5, "Der Kommissar - Falco", "done", tr!("ok in 23 s (separazione 20 s = 10.1x tempo reale)", "ok in 23 s (separation 20 s = 10.1x real time)"), Some(1201.0), t - 90.0),
            job(3, "DJ mix - 99 min", "skipped", tr!("troppo lunga (99 min, massimo 20 min)", "too long (99 min, max 20 min)"), None, t - 100.0),
            job(4, "Track with an odd name", "error", tr!("formato non supportato senza ffmpeg", "format not supported without ffmpeg"), None, t - 120.0),
        ];
        for j in &a.jobs {
            let e = a.counts.entry(j.get("state").and_then(Value::as_str).unwrap_or("").to_owned()).or_default();
            e.0 += 1;
        }
        a.forecast = (834.0, Some(9.8));
        a.log = vec!["2026-11-17 19:40:02 app started (mode test)\n".into()];
        if state == "archive" {
            a.unused_n = 3;
            a.unused = [("Mambo No. 5 - Lou Bega", 1480.0, "PARTY"), ("Macarena - Los Del Rio", 1390.0, "PARTY, WEDDING"), ("Ketchup Song - Las Ketchup", 1210.0, "WEDDING")]
                .iter()
                .map(|(n, kb, st)| jobs::UnusedSet { file: format!("{n}.azm"), name: (*n).into(), kb: *kb, sticks: (*st).into() })
                .collect();
            a.unused_sel = a.unused.iter().take(2).map(|u| u.file.clone()).collect();
            a.arch_size = (332, 465_000.0);
            a.archive_open = true;
        }
        if state == "settings" {
            a.settings_open = true;
            a.s_mode = "real".into();
        }
        if state == "export" {
            use crate::stick::{ExportItem, ExportStatus as S};
            let mut plan: Vec<ExportItem> = (0..100).map(|i| ExportItem { folder: format!("t{i}"), track_rel: String::new(), status: S::New }).collect();
            plan.push(ExportItem { folder: "x".into(), track_rel: String::new(), status: S::TrackChanged });
            a.export = Some(Arc::new(Mutex::new(Export {
                stage: ExStage::Ready, stick: PathBuf::from("/Volumes/USB"), mirror: PathBuf::new(),
                plan, mods: crate::stick::ModsStatus::Update, with_mods: true, mods_msg: None,
                done: 0, ok: 0, errors: Vec::new(), fatal: None,
            })));
        }
        a
    }

    #[test]
    fn ui_snapshots() {
        let out = crate::config::project_dir().join("target/ui");
        std::fs::create_dir_all(&out).unwrap();
        for state in ["main", "paused", "settings", "empty", "export", "archive"] {
            let mut h = egui_kittest::Harness::builder()
                .with_size(vec2(1360.0, 820.0))
                .with_pixels_per_point(1.0)
                .wgpu()
                .build_eframe(|cc| {
                    install_theme(&cc.egui_ctx);
                    demo(state)
                });
            h.run_steps(4);
            let img = h.render().expect("render");
            let p = out.join(format!("{state}.png"));
            img.save(&p).unwrap();
            println!("{}", p.display());
        }
    }
}
