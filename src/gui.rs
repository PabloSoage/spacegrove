//! Desktop window (egui): tree, files, types and duplicates over a treemap.
//!
//! The window never runs a scan itself: that happens in the background, and on Linux a scan as
//! administrator is a separate `pkexec` process, so the window does not run as root.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use eframe::egui::{
    self, Align, Align2, Color32, FontId, Key, Layout, Rect, RichText, Sense, Stroke, StrokeKind,
    TextureHandle, Vec2,
};
use egui_extras::{Column, TableBuilder};

use spacegrove::csv::{self, Export};
use spacegrove::filter::Filter;
use spacegrove::ops;
use spacegrove::scan::{Options, Scan};
use spacegrove::tree::{
    attr, Id, Tree, DELETED, HARDLINK, LINK, MOUNT, NONE, ROOT, SHARED, UNREADABLE,
};
use spacegrove::treemap::{self, Colors};
use spacegrove::view::{self, Dup, DupBy, Order, Sort, TypeStat, Units};
use spacegrove::volumes::{self, Volume};

use crate::cli::{status, summary};
use crate::session::Running;

const ACCENT: Color32 = Color32::from_rgb(45, 170, 150);
const BAD: Color32 = Color32::from_rgb(225, 70, 65);
const WARN: Color32 = Color32::from_rgb(210, 150, 30);
const ROW: f32 = 20.0;
/// Rows kept in the list of files.
const MAX_FILES: usize = 100_000;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Tree,
    Files,
    Dups,
}

/// What was asked from a menu, done once the drawing is over.
enum Action {
    Select(Id, bool),
    Toggle(Id),
    Reveal(Id),
    Zoom(Id),
    Open(Id),
    Folder(Id),
    Copy(String),
    Ask(bool),
    Rescan(Id),
    ShowType(String),
}

struct Loaded {
    tree: Arc<Tree>,
    line: String,
    types: Vec<TypeStat>,
    colors: Colors,
}

struct Map {
    /// Everything the picture depends on.
    key: (Id, u32, u32, bool, bool, bool, u64),
    cells: Vec<treemap::Cell>,
    texture: TextureHandle,
}

type Done = (Vec<Id>, Vec<String>);

struct App {
    opts: Options,
    units: Units,
    volumes: Vec<Volume>,
    target: String,
    scanned: Vec<PathBuf>,
    running: Option<Running>,
    /// The folder being scanned again, inside a tree that stays.
    partial: Option<Id>,
    elevated: Option<Receiver<Result<Scan>>>,
    data: Option<Loaded>,
    version: u64,
    tab: Tab,
    open: HashSet<Id>,
    rows: Vec<(Id, usize)>,
    sort: Sort,
    reverse: bool,
    files: Vec<Id>,
    found: usize,
    query: String,
    query_error: Option<String>,
    selected: Vec<Id>,
    scroll_to: bool,
    dups_by: DupBy,
    dups: Vec<Dup>,
    dup_rows: Vec<(usize, Option<Id>)>,
    dups_rx: Option<(Receiver<Vec<Dup>>, Arc<AtomicBool>)>,
    dups_done: bool,
    map: Option<Map>,
    map_root: Id,
    show_map: bool,
    show_types: bool,
    allocated: bool,
    gray: bool,
    free: bool,
    ask: Option<(Vec<Id>, bool)>,
    work: Option<Receiver<Done>>,
    message: Option<(String, bool)>,
    about: bool,
}

fn icon() -> egui::IconData {
    // A broken picture is no reason to stay closed.
    eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).unwrap_or_default()
}

pub fn run(opts: Options, units: Units, paths: Vec<PathBuf>) -> Result<()> {
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("SpaceGrove")
            .with_app_id("io.github.pablosoage.spacegrove")
            .with_inner_size([1180.0, 780.0])
            .with_min_inner_size([720.0, 480.0])
            .with_icon(icon())
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "SpaceGrove",
        native,
        Box::new(move |cc| Ok(Box::new(App::new(&cc.egui_ctx, opts, units, paths)))),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

impl App {
    fn new(ctx: &egui::Context, opts: Options, units: Units, paths: Vec<PathBuf>) -> App {
        let volumes = volumes::list();
        let target = paths
            .first()
            .or(volumes.first().map(|v| &v.mount))
            .map_or(String::new(), |p| p.to_string_lossy().into_owned());
        let mut app = App {
            opts,
            units,
            volumes,
            target,
            scanned: Vec::new(),
            running: None,
            partial: None,
            elevated: None,
            data: None,
            version: 0,
            tab: Tab::Tree,
            open: HashSet::new(),
            rows: Vec::new(),
            sort: Sort::Allocated,
            reverse: false,
            files: Vec::new(),
            found: 0,
            query: String::new(),
            query_error: None,
            selected: Vec::new(),
            scroll_to: false,
            dups_by: DupBy::Date,
            dups: Vec::new(),
            dup_rows: Vec::new(),
            dups_rx: None,
            dups_done: false,
            map: None,
            map_root: ROOT,
            show_map: true,
            show_types: true,
            allocated: true,
            gray: false,
            free: false,
            ask: None,
            work: None,
            message: None,
            about: false,
        };
        if !paths.is_empty() {
            app.scan(ctx, paths);
        }
        app
    }

    fn busy(&self) -> bool {
        self.running.is_some()
            || self.elevated.is_some()
            || self.work.is_some()
            || self.dups_rx.is_some()
    }

    fn scan(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        if self.busy() || paths.is_empty() {
            return;
        }
        self.message = None;
        self.partial = None;
        self.scanned = paths.clone();
        let c = ctx.clone();
        self.running = Some(Running::start(paths, self.opts.clone(), move || {
            c.request_repaint()
        }));
    }

    fn rescan_folder(&mut self, ctx: &egui::Context, id: Id) {
        let Some(t) = self.data.as_ref().map(|d| &d.tree) else {
            return;
        };
        if self.busy() {
            return;
        }
        if id == ROOT {
            return self.scan(ctx, self.scanned.clone());
        }
        let path = t.os_path(id);
        let c = ctx.clone();
        self.partial = Some(id);
        self.running = Some(Running::start(vec![path], self.opts.clone(), move || {
            c.request_repaint()
        }));
    }

    /// Windows starts again with administrator rights; Linux asks for a scan by a root process.
    fn elevate(&mut self, ctx: &egui::Context) {
        let path = PathBuf::from(self.target.trim());
        #[cfg(windows)]
        {
            match restart_as_admin(&path) {
                Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                Err(e) => self.message = Some((format!("{e:#}"), true)),
            }
        }
        #[cfg(not(windows))]
        {
            if self.busy() {
                return;
            }
            self.message = None;
            let (tx, rx) = mpsc::channel();
            let c = ctx.clone();
            self.scanned = vec![path.clone()];
            std::thread::spawn(move || {
                let _ = tx.send(pkexec_scan(&path));
                c.request_repaint();
            });
            self.elevated = Some(rx);
        }
    }

    fn load(&mut self, tree: Tree, line: String) {
        let types = view::types(&tree);
        let colors = Colors::new(&types);
        self.data = Some(Loaded {
            tree: Arc::new(tree),
            line,
            types,
            colors,
        });
        self.version += 1;
        self.open = HashSet::from([ROOT]);
        self.selected.clear();
        self.map_root = ROOT;
        self.dups.clear();
        self.dup_rows.clear();
        self.dups_done = false;
        self.refresh();
    }

    /// Rebuilds the lists after a change of data, order or search.
    fn refresh(&mut self) {
        self.refresh_rows();
        self.refresh_files();
    }

    fn refresh_rows(&mut self) {
        let Some(d) = &self.data else { return };
        self.rows.clear();
        let mut stack = vec![(ROOT, 0)];
        while let Some((i, depth)) = stack.pop() {
            self.rows.push((i, depth));
            if self.open.contains(&i) {
                let kids = view::children(&d.tree, i, self.sort, self.reverse);
                stack.extend(kids.into_iter().rev().map(|c| (c, depth + 1)));
            }
        }
    }

    fn refresh_files(&mut self) {
        let Some(d) = &self.data else { return };
        let t = &d.tree;
        let f = match Filter::new(&self.query) {
            Ok(f) => f,
            Err(e) => {
                self.query_error = Some(format!("{e:#}"));
                return;
            }
        };
        self.query_error = None;
        if f.is_empty() && self.sort == Sort::Allocated && !self.reverse {
            self.files = view::largest(t, MAX_FILES);
            self.found = t.root().files as usize;
            return;
        }
        let mut v = f.select(t);
        if f.is_empty() {
            v.retain(|&i| !t.node(i).is_dir());
        }
        self.found = v.len();
        self.sort.apply(t, &mut v);
        if self.reverse {
            v.reverse();
        }
        v.truncate(MAX_FILES);
        self.files = v;
    }

    fn receive(&mut self) {
        if let Some(r) = self.running.as_ref().and_then(Running::poll) {
            self.running = None;
            let partial = self.partial.take();
            match r {
                Ok(s) => {
                    if let Some(n) = s.notes.first() {
                        self.message = Some((n.clone(), false));
                    }
                    match (partial, &self.data) {
                        (Some(id), Some(d)) => {
                            let path = d.tree.path(id);
                            let tree = d.tree.replace(id, &s.tree);
                            let line = d.line.clone();
                            self.load(tree, line);
                            if let Some(i) = self.data.as_ref().and_then(|d| d.tree.find(&path)) {
                                self.go_to(i);
                            }
                        }
                        _ => {
                            let line = summary(&s, self.units);
                            self.load(s.tree, line);
                        }
                    }
                }
                Err(e) => self.message = Some((format!("{e:#}"), true)),
            }
        }
        if let Some(r) = self.elevated.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.elevated = None;
            match r {
                Ok(s) => {
                    let line = summary(&s, self.units);
                    self.load(s.tree, line);
                }
                Err(e) => self.message = Some((format!("{e:#}"), true)),
            }
        }
        if let Some(v) = self.dups_rx.as_ref().and_then(|(rx, _)| rx.try_recv().ok()) {
            self.dups_rx = None;
            self.dups_done = true;
            self.dups = v;
            self.dup_rows = self
                .dups
                .iter()
                .enumerate()
                .flat_map(|(g, d)| {
                    std::iter::once((g, None)).chain(d.ids.iter().map(move |&i| (g, Some(i))))
                })
                .collect();
        }
        if let Some((gone, errors)) = self.work.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.work = None;
            let mut freed = 0;
            if let Some(d) = &mut self.data {
                // Nothing else holds the tree now: searches and deletions exclude each other.
                if let Some(t) = Arc::get_mut(&mut d.tree) {
                    let before = t.root().alloc;
                    gone.iter().for_each(|&i| t.remove(i));
                    freed = before - t.root().alloc;
                }
                d.types = view::types(&d.tree);
                if d.tree.node(self.map_root).has(DELETED) {
                    self.map_root = ROOT;
                }
            }
            self.dup_rows
                .retain(|(_, i)| i.is_none_or(|i| !gone.contains(&i)));
            self.selected.clear();
            self.version += 1;
            self.message = Some(match errors.first() {
                Some(e) => (format!("{} failed: {e}", errors.len()), true),
                None => {
                    let size = view::size(freed, self.units);
                    (format!("{} removed, {size}", gone.len()), false)
                }
            });
            self.refresh();
        }
    }

    /// Selects an item and opens the folders above it.
    fn go_to(&mut self, id: Id) {
        let Some(d) = &self.data else { return };
        let mut p = d.tree.node(id).parent;
        while p != NONE {
            self.open.insert(p);
            p = d.tree.node(p).parent;
        }
        self.selected = vec![id];
        self.scroll_to = true;
        self.refresh_rows();
    }

    fn find_dups(&mut self, ctx: &egui::Context) {
        if self.busy() {
            return;
        }
        let Some(d) = &self.data else { return };
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (t, by, s, c) = (d.tree.clone(), self.dups_by, stop.clone(), ctx.clone());
        std::thread::spawn(move || {
            let v = view::duplicates(&t, by, 1 << 20, &|| s.load(Relaxed));
            // Before the answer: whoever receives it may change the tree.
            drop(t);
            let _ = tx.send(v);
            c.request_repaint();
        });
        self.dups_rx = Some((rx, stop));
    }

    fn act(&mut self, ctx: &egui::Context, a: Action) {
        let Some(t) = self.data.as_ref().map(|d| d.tree.clone()) else {
            return;
        };
        let fail = |r: Result<()>| r.err().map(|e| (format!("{e:#}"), true));
        match a {
            Action::Select(i, more) => {
                if !more {
                    self.selected = vec![i];
                } else if let Some(at) = self.selected.iter().position(|&s| s == i) {
                    self.selected.remove(at);
                } else {
                    self.selected.push(i);
                }
            }
            Action::Toggle(i) => {
                if !self.open.remove(&i) {
                    self.open.insert(i);
                }
                self.refresh_rows();
            }
            Action::Reveal(i) => {
                self.tab = Tab::Tree;
                self.go_to(i);
            }
            Action::Zoom(i) => {
                self.map_root = i;
                self.show_map = true;
            }
            Action::Open(i) => self.message = fail(ops::open(&t.os_path(i))),
            Action::Folder(i) => self.message = fail(ops::reveal(&t.os_path(i))),
            Action::Copy(s) => ctx.copy_text(s),
            Action::Rescan(i) => {
                drop(t);
                self.rescan_folder(ctx, i);
            }
            Action::ShowType(e) => {
                self.query = view::type_query(&e);
                self.tab = Tab::Files;
                self.refresh_files();
            }
            Action::Ask(trash) => {
                // What is inside another chosen folder goes with it.
                let all: HashSet<Id> = self.selected.iter().copied().collect();
                let mut ids = self.selected.clone();
                ids.retain(|&i| {
                    let mut p = t.node(i).parent;
                    while p != NONE {
                        if all.contains(&p) {
                            return false;
                        }
                        p = t.node(p).parent;
                    }
                    i != ROOT && !t.node(i).has(DELETED)
                });
                if !ids.is_empty() && !self.busy() {
                    self.ask = Some((ids, trash));
                }
            }
        }
    }

    fn delete(&mut self, ctx: &egui::Context, ids: Vec<Id>, trash: bool) {
        let Some(d) = &self.data else { return };
        let list: Vec<(Id, PathBuf)> = ids.iter().map(|&i| (i, d.tree.os_path(i))).collect();
        let (tx, rx) = mpsc::channel();
        let c = ctx.clone();
        std::thread::spawn(move || {
            let (mut gone, mut errors) = (Vec::new(), Vec::new());
            for (i, p) in list {
                match if trash {
                    ops::trash(&p)
                } else {
                    ops::delete(&p)
                } {
                    Ok(()) => gone.push(i),
                    Err(e) => errors.push(format!("{}: {e:#}", p.display())),
                }
            }
            let _ = tx.send((gone, errors));
            c.request_repaint();
        });
        self.work = Some(rx);
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let volumes = &self.volumes;
            let mut picked = None;
            egui::ComboBox::from_id_salt("drives")
                .selected_text("Drives")
                .width(70.0)
                .show_ui(ui, |ui| {
                    for v in volumes {
                        let name = v.mount.to_string_lossy();
                        let text = format!(
                            "{name}  {}  {} free of {}",
                            v.label,
                            view::size(v.free, self.units),
                            view::size(v.total, self.units)
                        );
                        if ui.selectable_label(self.target == name, text).clicked() {
                            picked = Some(name.into_owned());
                        }
                    }
                });
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.target)
                    .desired_width(320.0)
                    .hint_text("Folder or drive"),
            );
            let mut go = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if ui.button("Browse...").clicked() {
                if let Some(p) = rfd::FileDialog::new()
                    .set_directory(self.target.trim())
                    .pick_folder()
                {
                    picked = Some(p.to_string_lossy().into_owned());
                }
            }
            if let Some(p) = picked {
                self.target = p;
                go = true;
            }
            let scan = egui::Button::new(RichText::new("Scan").strong().color(Color32::WHITE))
                .fill(ACCENT);
            go |= ui.add_enabled(!self.busy(), scan).clicked();
            if go && !self.target.trim().is_empty() {
                self.scan(&ctx, vec![PathBuf::from(self.target.trim())]);
            }
            if !volumes::privileged() && cfg!(not(target_os = "macos")) {
                let b = ui.add_enabled(!self.busy(), egui::Button::new("As administrator"));
                if b.on_hover_text(
                    "Reads the file table of the drive directly: faster, and sees every folder",
                )
                .clicked()
                {
                    self.elevate(&ctx);
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.menu_button("Menu", |ui| self.menu(ui));
            });
        });
        ui.horizontal(|ui| {
            let path = Path::new(self.target.trim());
            let v = self
                .volumes
                .iter()
                .filter(|v| path.starts_with(&v.mount))
                .max_by_key(|v| v.mount.as_os_str().len());
            if let Some(v) = v {
                let part = v.used as f32 / v.total.max(1) as f32;
                ui.add(
                    egui::ProgressBar::new(part)
                        .desired_width(160.0)
                        .desired_height(12.0)
                        .fill(if part > 0.92 { BAD } else { ACCENT }),
                );
                ui.label(format!(
                    "{} {}: {} used of {}, {} free",
                    v.mount.to_string_lossy(),
                    v.fs,
                    view::size(v.used, self.units),
                    view::size(v.total, self.units),
                    view::size(v.free, self.units)
                ));
            }
        });
        ui.add_space(2.0);
    }

    fn menu(&mut self, ui: &mut egui::Ui) {
        let ready = self.data.is_some();
        if ui
            .add_enabled(ready, egui::Button::new("Export to CSV..."))
            .clicked()
        {
            ui.close();
            self.export();
        }
        if ui
            .add_enabled(ready, egui::Button::new("Save treemap image..."))
            .clicked()
        {
            ui.close();
            self.save_map();
        }
        if ui.button("Open a CSV, image or MFT file...").clicked() {
            ui.close();
            if let Some(p) = rfd::FileDialog::new().pick_file() {
                self.target = p.to_string_lossy().into_owned();
                let ctx = ui.ctx().clone();
                self.scan(&ctx, vec![p]);
            }
        }
        ui.separator();
        ui.checkbox(&mut self.show_map, "Treemap");
        ui.checkbox(&mut self.show_types, "File types");
        ui.checkbox(&mut self.allocated, "Treemap by space on disk");
        ui.checkbox(&mut self.free, "Free space on the treemap");
        ui.checkbox(&mut self.gray, "Gray treemap");
        ui.separator();
        ui.radio_value(&mut self.units, Units::Binary, "1 KB = 1024 (Windows)");
        ui.radio_value(&mut self.units, Units::Decimal, "1 kB = 1000 (macOS)");
        ui.radio_value(&mut self.units, Units::Bytes, "Bytes");
        ui.separator();
        ui.checkbox(&mut self.opts.cross_mounts, "Enter other file systems");
        ui.horizontal(|ui| {
            let mut theme = ui.ctx().options(|o| o.theme_preference);
            for (t, name) in [
                (egui::ThemePreference::System, "System"),
                (egui::ThemePreference::Dark, "Dark"),
                (egui::ThemePreference::Light, "Light"),
            ] {
                if ui.selectable_value(&mut theme, t, name).changed() {
                    ui.ctx().set_theme(theme);
                }
            }
        });
        ui.separator();
        if ui.button("About SpaceGrove").clicked() {
            ui.close();
            self.about = true;
        }
    }

    fn export(&mut self) {
        let Some(d) = &self.data else { return };
        let Some(p) = rfd::FileDialog::new()
            .set_file_name("spacegrove.csv")
            .add_filter("CSV", &["csv"])
            .add_filter("TSV", &["tsv"])
            .save_file()
        else {
            return;
        };
        let o = Export {
            tabs: p.extension().is_some_and(|e| e.eq_ignore_ascii_case("tsv")),
            ..Default::default()
        };
        let r = std::fs::File::create(&p).and_then(|f| {
            let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
            let n = csv::export(&d.tree, ROOT, &o, &mut w)?;
            std::io::Write::flush(&mut w)?;
            Ok(n)
        });
        self.message = Some(match r {
            Ok(n) => (
                format!("{} items in {}", view::count(n), p.display()),
                false,
            ),
            Err(e) => (format!("cannot write {}: {e}", p.display()), true),
        });
    }

    fn save_map(&mut self) {
        let Some(d) = &self.data else { return };
        let Some(p) = rfd::FileDialog::new()
            .set_file_name("treemap.png")
            .add_filter("PNG", &["png"])
            .save_file()
        else {
            return;
        };
        let (w, h) = (2560, 1440);
        let o = treemap::Options {
            allocated: self.allocated,
            ..Default::default()
        };
        let cells = treemap::layout(&d.tree, self.map_root, w as f32, h as f32, &o);
        let img = treemap::render(&d.tree, &cells, &d.colors, (w, h), [16, 18, 22], self.gray);
        let r = treemap::png(&img, w, h).and_then(|b| Ok(std::fs::write(&p, b)?));
        self.message = Some(match r {
            Ok(()) => (format!("saved {}", p.display()), false),
            Err(e) => (format!("cannot write {}: {e}", p.display()), true),
        });
    }

    fn waiting(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.3);
            if let Some(r) = &self.running {
                ui.heading("Scanning...");
                ui.label(status(&r.progress, self.units));
                match r.progress.fraction() {
                    Some(f) => ui.add(egui::ProgressBar::new(f).desired_width(320.0).fill(ACCENT)),
                    None => ui.spinner(),
                };
                if ui.button("Cancel").clicked() {
                    r.cancel();
                }
                ui.ctx().request_repaint_after(Duration::from_millis(60));
            } else if self.elevated.is_some() {
                ui.heading("Scanning as administrator...");
                ui.spinner();
            } else {
                ui.heading("SpaceGrove");
                ui.label("Choose a drive or a folder and press Scan, or drop a folder here.");
            }
        });
    }

    fn header(&mut self, ui: &mut egui::Ui, title: &str, sort: Sort) {
        let on = self.sort == sort;
        let numeric = matches!(
            sort,
            Sort::Allocated | Sort::Size | Sort::Files | Sort::Folders
        );
        let layout = if numeric {
            Layout::right_to_left(Align::Center)
        } else {
            Layout::left_to_right(Align::Center)
        };
        let clicked = ui
            .with_layout(layout, |ui| {
                let text = egui::Label::new(RichText::new(title).strong()).selectable(false);
                let r = ui.add(text.sense(Sense::click()));
                if on {
                    let turn = if self.reverse { Turn::Up } else { Turn::Down };
                    triangle(ui, turn);
                }
                r.clicked()
            })
            .inner;
        if clicked {
            self.reverse = on && !self.reverse;
            self.sort = sort;
            self.refresh();
        }
    }

    fn item_menu(ui: &mut egui::Ui, t: &Tree, i: Id, out: &mut Vec<Action>) {
        let dir = t.node(i).is_dir();
        let mut item = |ui: &mut egui::Ui, text: &str, a: Action| {
            if ui.button(text).clicked() {
                out.push(a);
                ui.close();
            }
        };
        item(ui, "Open", Action::Open(i));
        item(ui, "Show in the file manager", Action::Folder(i));
        item(ui, "Show in the tree", Action::Reveal(i));
        item(ui, "Copy path", Action::Copy(t.path(i)));
        if dir {
            item(ui, "Zoom the treemap here", Action::Zoom(i));
            item(ui, "Scan this folder again", Action::Rescan(i));
        }
        if i != ROOT {
            ui.separator();
            item(ui, "Move to the trash", Action::Ask(true));
            item(ui, "Delete for good...", Action::Ask(false));
        }
    }

    /// The clicks every kind of row understands.
    fn row_clicks(&self, t: &Tree, i: Id, r: &egui::Response, out: &mut Vec<Action>) {
        if r.clicked() {
            let more = r.ctx.input(|i| i.modifiers.command);
            out.push(Action::Select(i, more));
        }
        if r.secondary_clicked() && !self.selected.contains(&i) {
            out.push(Action::Select(i, false));
        }
        r.context_menu(|ui| Self::item_menu(ui, t, i, out));
    }

    fn tree_view(&mut self, ui: &mut egui::Ui, out: &mut Vec<Action>) {
        let Some(t) = self.data.as_ref().map(|d| d.tree.clone()) else {
            return;
        };
        let mut table = TableBuilder::new(ui)
            .id_salt("tree")
            .striped(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::remainder().at_least(220.0).clip(true))
            .column(Column::initial(100.0).at_least(70.0))
            .columns(Column::initial(88.0).at_least(60.0), 2)
            .columns(Column::initial(76.0).at_least(50.0), 2)
            .column(Column::initial(112.0).at_least(80.0))
            .column(Column::initial(50.0));
        if std::mem::take(&mut self.scroll_to) {
            let at = self
                .rows
                .iter()
                .position(|r| Some(&r.0) == self.selected.first());
            if let Some(at) = at {
                table = table.scroll_to_row(at, None);
            }
        }
        table
            .header(ROW, |mut h| {
                h.col(|ui| self.header(ui, "Name", Sort::Name));
                h.col(|ui| {
                    ui.strong("Of parent");
                });
                h.col(|ui| self.header(ui, "On disk", Sort::Allocated));
                h.col(|ui| self.header(ui, "Size", Sort::Size));
                h.col(|ui| self.header(ui, "Files", Sort::Files));
                h.col(|ui| self.header(ui, "Folders", Sort::Folders));
                h.col(|ui| self.header(ui, "Modified", Sort::Modified));
                h.col(|ui| {
                    ui.strong("Attr");
                });
            })
            .body(|b| {
                b.rows(ROW, self.rows.len(), |mut row| {
                    let (i, depth) = self.rows[row.index()];
                    let n = t.node(i);
                    let parent = n.is_dir() && !t.children(i).is_empty();
                    row.set_selected(self.selected.contains(&i));
                    row.col(|ui| {
                        ui.add_space(depth as f32 * 14.0);
                        let turn = match (parent, self.open.contains(&i)) {
                            (false, _) => Turn::None,
                            (true, true) => Turn::Down,
                            (true, false) => Turn::Right,
                        };
                        if triangle(ui, turn).clicked() && parent {
                            out.push(Action::Toggle(i));
                        }
                        let name = if i == ROOT {
                            t.path(i)
                        } else {
                            t.name(i).into_owned()
                        };
                        label(ui, name_text(ui, &t, i, name));
                    });
                    row.col(|ui| percent(ui, csv::percent(&t, i)));
                    row.col(|ui| number(ui, view::size(n.alloc, self.units), !n.has(HARDLINK)));
                    row.col(|ui| number(ui, view::size(n.size, self.units), true));
                    for v in [n.files, n.folders] {
                        row.col(|ui| {
                            if n.is_dir() {
                                number(ui, view::count(u64::from(v)), true)
                            }
                        });
                    }
                    row.col(|ui| label(ui, RichText::new(day(n.mtime)).weak()));
                    row.col(|ui| label(ui, RichText::new(attr::letters(n.attrs)).weak()));
                    let r = row.response();
                    self.row_clicks(&t, i, &r, out);
                    if r.double_clicked() {
                        out.push(if parent {
                            Action::Toggle(i)
                        } else {
                            Action::Open(i)
                        });
                    }
                });
            });
    }

    fn files_view(&mut self, ui: &mut egui::Ui, out: &mut Vec<Action>) {
        let Some(t) = self.data.as_ref().map(|d| d.tree.clone()) else {
            return;
        };
        ui.horizontal(|ui| {
            ui.label("Search:");
            let e = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .desired_width(380.0)
                    .hint_text("*.iso|*.zip  >=500m  <2020/01/01  =folder  !*.log"),
            );
            if e.changed() {
                self.refresh_files();
            }
            if !self.query.is_empty() && ui.button("Clear").clicked() {
                self.query.clear();
                self.refresh_files();
            }
            match &self.query_error {
                Some(e) => ui.colored_label(BAD, e),
                None if self.found > self.files.len() => ui.weak(format!(
                    "{} items, the first {} shown",
                    view::count(self.found as u64),
                    view::count(self.files.len() as u64)
                )),
                None => ui.weak(format!("{} items", view::count(self.found as u64))),
            };
        });
        TableBuilder::new(ui)
            .id_salt("files")
            .striped(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(
                Column::initial(280.0)
                    .at_least(120.0)
                    .clip(true)
                    .resizable(true),
            )
            .columns(Column::initial(88.0).at_least(60.0), 2)
            .column(Column::initial(112.0).at_least(80.0))
            .column(Column::initial(50.0))
            .column(Column::remainder().at_least(150.0).clip(true))
            .header(ROW, |mut h| {
                h.col(|ui| self.header(ui, "Name", Sort::Name));
                h.col(|ui| self.header(ui, "On disk", Sort::Allocated));
                h.col(|ui| self.header(ui, "Size", Sort::Size));
                h.col(|ui| self.header(ui, "Modified", Sort::Modified));
                h.col(|ui| {
                    ui.strong("Attr");
                });
                h.col(|ui| self.header(ui, "Folder", Sort::Path));
            })
            .body(|b| {
                b.rows(ROW, self.files.len(), |mut row| {
                    let i = self.files[row.index()];
                    let n = t.node(i);
                    row.set_selected(self.selected.contains(&i));
                    row.col(|ui| label(ui, name_text(ui, &t, i, t.name(i).into_owned())));
                    row.col(|ui| number(ui, view::size(n.alloc, self.units), !n.has(HARDLINK)));
                    row.col(|ui| number(ui, view::size(n.size, self.units), true));
                    row.col(|ui| label(ui, RichText::new(day(n.mtime)).weak()));
                    row.col(|ui| label(ui, RichText::new(attr::letters(n.attrs)).weak()));
                    row.col(|ui| {
                        if n.parent != NONE {
                            label(ui, RichText::new(t.path(n.parent)).weak());
                        }
                    });
                    let r = row.response();
                    self.row_clicks(&t, i, &r, out);
                    if r.double_clicked() {
                        out.push(Action::Reveal(i));
                    }
                });
            });
    }

    fn dups_view(&mut self, ui: &mut egui::Ui, out: &mut Vec<Action>) {
        let Some(t) = self.data.as_ref().map(|d| d.tree.clone()) else {
            return;
        };
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.label("Same:");
            let mut by = self.dups_by;
            ui.radio_value(&mut by, DupBy::Date, "name, size and date");
            ui.radio_value(&mut by, DupBy::Name, "name and size");
            ui.radio_value(&mut by, DupBy::Content, "contents (reads the files)");
            if by != self.dups_by && !self.busy() {
                self.dups_by = by;
                self.dups_done = false;
            }
            if let Some((_, stop)) = &self.dups_rx {
                ui.spinner();
                if ui.button("Stop").clicked() {
                    stop.store(true, Relaxed);
                }
            } else {
                let waste = self.dups.iter().map(|d| d.waste).sum();
                ui.weak(format!(
                    "{} groups over 1 MB, {} wasted",
                    view::count(self.dups.len() as u64),
                    view::size(waste, self.units)
                ));
            }
        });
        if !self.dups_done && self.dups_rx.is_none() {
            // The search shares the tree; this view must let go of it first.
            drop(t);
            return self.find_dups(&ctx);
        }
        TableBuilder::new(ui)
            .id_salt("dups")
            .striped(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::initial(88.0).at_least(60.0))
            .column(Column::remainder().at_least(250.0).clip(true))
            .column(Column::initial(112.0).at_least(80.0))
            .header(ROW, |mut h| {
                for s in ["Wasted", "Files", "Modified"] {
                    h.col(|ui| {
                        ui.strong(s);
                    });
                }
            })
            .body(|b| {
                b.rows(ROW, self.dup_rows.len(), |mut row| {
                    let (g, i) = self.dup_rows[row.index()];
                    let Some(i) = i else {
                        let d = &self.dups[g];
                        let first = d.ids[0];
                        row.col(|ui| number(ui, view::size(d.waste, self.units), true));
                        row.col(|ui| {
                            let size = view::size(t.node(first).size, self.units);
                            let text = format!("{} × {size}  {}", d.ids.len(), t.name(first));
                            label(ui, RichText::new(text).strong());
                        });
                        row.col(|_| {});
                        return;
                    };
                    row.set_selected(self.selected.contains(&i));
                    row.col(|_| {});
                    row.col(|ui| {
                        ui.add_space(14.0);
                        label(ui, RichText::new(t.path(i)));
                    });
                    let date = day(t.node(i).mtime);
                    row.col(|ui| label(ui, RichText::new(date).weak()));
                    let r = row.response();
                    self.row_clicks(&t, i, &r, out);
                    if r.double_clicked() {
                        out.push(Action::Reveal(i));
                    }
                });
            });
    }

    fn types_view(&mut self, ui: &mut egui::Ui, out: &mut Vec<Action>) {
        let Some(d) = &self.data else { return };
        let total = d.tree.root().alloc.max(1) as f64;
        TableBuilder::new(ui)
            .id_salt("types")
            .striped(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::exact(14.0))
            .column(Column::remainder().at_least(60.0).clip(true))
            .column(Column::initial(76.0))
            .column(Column::initial(72.0))
            .column(Column::initial(64.0))
            .header(ROW, |mut h| {
                for s in ["", "Type", "Of total", "On disk", "Files"] {
                    h.col(|ui| {
                        ui.strong(s);
                    });
                }
            })
            .body(|b| {
                b.rows(ROW, d.types.len(), |mut row| {
                    let x = &d.types[row.index()];
                    row.col(|ui| {
                        let [r, g, b] = d.colors.of_ext(&x.ext);
                        let area =
                            Rect::from_center_size(ui.max_rect().center(), Vec2::splat(11.0));
                        ui.painter()
                            .rect_filled(area, 2.0, Color32::from_rgb(r, g, b));
                    });
                    row.col(|ui| {
                        let text = if x.ext.is_empty() {
                            "(none)".into()
                        } else {
                            format!(".{}", x.ext)
                        };
                        label(ui, RichText::new(text));
                    });
                    row.col(|ui| percent(ui, x.alloc as f64 * 100.0 / total));
                    row.col(|ui| number(ui, view::size(x.alloc, self.units), true));
                    row.col(|ui| number(ui, view::count(x.files), true));
                    if row.response().clicked() {
                        out.push(Action::ShowType(x.ext.clone()));
                    }
                });
            });
    }

    fn map_view(&mut self, ui: &mut egui::Ui, out: &mut Vec<Action>) {
        let Some(d) = &self.data else { return };
        let t = &d.tree;
        let mut up = None;
        ui.horizontal(|ui| {
            // The folders from the top to the one shown; each one is a way back.
            let mut chain = Vec::new();
            let mut at = self.map_root;
            while at != NONE {
                chain.push(at);
                at = t.node(at).parent;
            }
            for &i in chain.iter().rev() {
                let name = if i == ROOT {
                    t.path(i)
                } else {
                    t.name(i).into_owned()
                };
                let name = if name.is_empty() { "All".into() } else { name };
                if ui.selectable_label(i == self.map_root, name).clicked() {
                    up = Some(i);
                }
            }
            ui.weak("double click: zoom in, middle click: zoom out");
        });
        let (area, resp) = ui.allocate_exact_size(ui.available_size(), Sense::click());
        if area.width() < 8.0 || area.height() < 8.0 {
            return;
        }
        let scale = ui.ctx().pixels_per_point();
        let (w, h) = (
            (area.width() * scale) as u32,
            (area.height() * scale) as u32,
        );
        let free = if self.free && self.map_root == ROOT {
            volumes::of(Path::new(&t.path(ROOT))).map_or(0, |v| v.free)
        } else {
            0
        };
        let key = (
            self.map_root,
            w,
            h,
            self.allocated,
            self.gray,
            free > 0,
            self.version,
        );
        if self.map.as_ref().is_none_or(|m| m.key != key) {
            let o = treemap::Options {
                allocated: self.allocated,
                header: 15.0 * scale,
                free,
                min_side: 3.0,
            };
            let cells = treemap::layout(t, self.map_root, w as f32, h as f32, &o);
            let size = (w as usize, h as usize);
            let img = treemap::render(t, &cells, &d.colors, size, treemap::FOLDER, self.gray);
            let img = egui::ColorImage::from_rgba_unmultiplied([size.0, size.1], &img);
            let texture = ui
                .ctx()
                .load_texture("treemap", img, egui::TextureOptions::NEAREST);
            self.map = Some(Map {
                key,
                cells,
                texture,
            });
        }
        let Some(m) = &self.map else { return };
        let p = ui.painter_at(area);
        let uv = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        p.image(m.texture.id(), area, uv, Color32::WHITE);
        let on_screen = |c: &treemap::Cell| {
            Rect::from_min_size(
                area.min + Vec2::new(c.x, c.y) / scale,
                Vec2::new(c.w, c.h) / scale,
            )
        };
        let font = FontId::proportional(11.0);
        for c in &m.cells {
            let r = on_screen(c);
            if c.depth == 0 || r.width() < 42.0 || r.height() < 15.0 {
                continue;
            }
            let (name, size) = if c.id == NONE {
                ("Free space".to_string(), free)
            } else {
                (t.name(c.id).into_owned(), t.node(c.id).alloc)
            };
            let clip = p.with_clip_rect(r.shrink(2.0));
            let size = view::size(size, self.units);
            if c.leaf {
                // A dark copy below keeps the text readable on any colour.
                let at = r.min + Vec2::new(4.0, 2.0);
                let text = if r.height() > 30.0 {
                    format!("{name}\n{size}")
                } else {
                    name
                };
                let shade = Color32::from_black_alpha(170);
                clip.text(
                    at + Vec2::splat(1.0),
                    Align2::LEFT_TOP,
                    &text,
                    font.clone(),
                    shade,
                );
                clip.text(at, Align2::LEFT_TOP, text, font.clone(), Color32::WHITE);
            } else if r.height() > 37.0 {
                let text = format!("{name}  {size}");
                let at = r.min + Vec2::new(4.0, 1.0);
                clip.text(
                    at,
                    Align2::LEFT_TOP,
                    text,
                    font.clone(),
                    Color32::from_gray(235),
                );
            }
        }
        for c in m.cells.iter().filter(|c| self.selected.contains(&c.id)) {
            let stroke = Stroke::new(2.0, Color32::WHITE);
            p.rect_stroke(on_screen(c), 0.0, stroke, StrokeKind::Inside);
        }
        let under = |pos: egui::Pos2| {
            let v = (pos - area.min) * scale;
            treemap::hit(&m.cells, v.x, v.y).filter(|c| c.id != NONE && c.depth > 0)
        };
        if let Some(c) = resp.hover_pos().and_then(under) {
            p.rect_stroke(
                on_screen(c),
                0.0,
                Stroke::new(1.0, Color32::from_white_alpha(200)),
                StrokeKind::Inside,
            );
            let n = t.node(c.id);
            let text = format!(
                "{}\n{} on disk, {}\n{}",
                t.path(c.id),
                view::size(n.alloc, self.units),
                view::size(n.size, self.units),
                csv::date(n.mtime, false)
            );
            resp.clone().on_hover_text_at_pointer(text);
        }
        if let Some(c) = resp.interact_pointer_pos().and_then(under) {
            if resp.double_clicked() {
                // One level at a time, towards what is under the pointer.
                let mut i = c.id;
                while t.node(i).parent != self.map_root && t.node(i).parent != NONE {
                    i = t.node(i).parent;
                }
                if !t.children(i).is_empty() {
                    up = Some(i);
                }
            } else if resp.clicked() || resp.secondary_clicked() {
                out.push(Action::Reveal(c.id));
            }
        }
        if resp.middle_clicked() && self.map_root != ROOT {
            up = Some(t.node(self.map_root).parent);
        }
        if let Some(&i) = self.selected.first() {
            resp.context_menu(|ui| Self::item_menu(ui, t, i, out));
        }
        if let Some(i) = up {
            out.push(Action::Zoom(i));
        }
    }

    fn confirm(&mut self, ctx: &egui::Context) {
        let Some((ids, trash)) = &self.ask else {
            return;
        };
        let Some(d) = &self.data else { return };
        let total: u64 = ids.iter().map(|&i| d.tree.node(i).counted_alloc()).sum();
        let mut answer = None;
        egui::Modal::new(egui::Id::unique("confirm")).show(ctx, |ui| {
            ui.set_max_width(560.0);
            let size = view::size(total, self.units);
            let n = ids.len();
            let s = if n == 1 { "" } else { "s" };
            let (title, color) = if *trash {
                (format!("Move {n} item{s} to the trash? ({size})"), WARN)
            } else {
                (format!("Delete {n} item{s} for good? ({size})"), BAD)
            };
            ui.heading(RichText::new(title).color(color));
            for &i in ids.iter().take(10) {
                ui.label(d.tree.path(i));
            }
            if ids.len() > 10 {
                ui.weak(format!("... and {} more", ids.len() - 10));
            }
            if !trash {
                ui.colored_label(BAD, "This cannot be undone.");
            }
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    answer = Some(false);
                }
                let text = if *trash {
                    "Move to the trash"
                } else {
                    "Delete"
                };
                let b = egui::Button::new(RichText::new(text).color(Color32::WHITE)).fill(color);
                if ui.add(b).clicked() {
                    answer = Some(true);
                }
            });
        });
        if let Some(yes) = answer {
            let (ids, trash) = self.ask.take().unwrap_or_default();
            if yes {
                self.delete(ctx, ids, trash);
            }
        }
    }

    fn keys(&mut self, ctx: &egui::Context, out: &mut Vec<Action>) {
        if ctx.egui_wants_keyboard_input() || self.ask.is_some() || self.data.is_none() {
            return;
        }
        let pressed = |k| ctx.input(|i| i.key_pressed(k));
        if pressed(Key::F5) {
            let all = !ctx.input(|i| i.modifiers.command);
            let id = if all {
                ROOT
            } else {
                self.selected.first().copied().unwrap_or(ROOT)
            };
            out.push(Action::Rescan(id));
        }
        if pressed(Key::Delete) {
            out.push(Action::Ask(!ctx.input(|i| i.modifiers.shift)));
        }
        if self.tab != Tab::Tree {
            return;
        }
        let Some(at) = self
            .rows
            .iter()
            .position(|r| Some(&r.0) == self.selected.first())
        else {
            return;
        };
        let step = if pressed(Key::ArrowDown) {
            Some(at + 1)
        } else if pressed(Key::ArrowUp) {
            at.checked_sub(1)
        } else {
            None
        };
        if let Some((i, _)) = step.and_then(|s| self.rows.get(s)) {
            self.selected = vec![*i];
            self.scroll_to = true;
        }
        let (i, open) = (self.rows[at].0, self.open.contains(&self.rows[at].0));
        if (pressed(Key::ArrowRight) && !open) || (pressed(Key::ArrowLeft) && open) {
            out.push(Action::Toggle(i));
        }
    }
}

#[derive(Clone, Copy)]
enum Turn {
    None,
    Right,
    Down,
    Up,
}

/// Drawn by hand: the fonts of the window do not have these arrows everywhere.
fn triangle(ui: &mut egui::Ui, turn: Turn) -> egui::Response {
    let (area, r) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::click());
    let points = match turn {
        Turn::None => return r,
        Turn::Right => [(-2.5, -4.0), (3.0, 0.0), (-2.5, 4.0)],
        Turn::Down => [(-4.0, -2.5), (4.0, -2.5), (0.0, 3.0)],
        Turn::Up => [(-4.0, 2.5), (0.0, -3.0), (4.0, 2.5)],
    };
    let at = |(x, y)| area.center() + Vec2::new(x, y);
    let color = if r.hovered() {
        ui.visuals().strong_text_color()
    } else {
        ui.visuals().text_color()
    };
    ui.painter().add(egui::Shape::convex_polygon(
        points.map(at).to_vec(),
        color,
        Stroke::NONE,
    ));
    r
}

fn label(ui: &mut egui::Ui, text: RichText) {
    ui.add(egui::Label::new(text).selectable(false).truncate());
}

fn name_text(ui: &egui::Ui, t: &Tree, i: Id, name: String) -> RichText {
    let n = t.node(i);
    let (note, color) = if n.has(UNREADABLE) {
        ("  (not readable)", BAD)
    } else if n.has(MOUNT) {
        ("  (other file system)", ui.visuals().weak_text_color())
    } else if n.has(HARDLINK) {
        ("  (hard link)", ui.visuals().weak_text_color())
    } else if n.has(LINK) {
        ("  (link)", ui.visuals().weak_text_color())
    } else if n.has(SHARED) {
        ("  (shared blocks)", ui.visuals().text_color())
    } else {
        ("", ui.visuals().text_color())
    };
    let text = RichText::new(format!("{name}{note}")).color(color);
    if n.is_dir() {
        text.strong()
    } else {
        text
    }
}

/// Without the seconds.
fn day(t: i64) -> String {
    let mut s = csv::date(t, false);
    s.truncate(16);
    s
}

fn number(ui: &mut egui::Ui, text: String, counted: bool) {
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        let t = RichText::new(text);
        label(ui, if counted { t } else { t.weak() });
    });
}

fn percent(ui: &mut egui::Ui, p: f64) {
    let area = ui.max_rect().shrink2(Vec2::new(2.0, 3.0));
    let mut full = area;
    full.set_width(area.width() * (p / 100.0).clamp(0.0, 1.0) as f32);
    ui.painter()
        .rect_filled(area, 2.0, ui.visuals().extreme_bg_color);
    ui.painter()
        .rect_filled(full, 2.0, ACCENT.gamma_multiply(0.65));
    ui.painter().text(
        area.right_center() - Vec2::new(4.0, 0.0),
        Align2::RIGHT_CENTER,
        format!("{p:.1} %"),
        FontId::proportional(12.0),
        ui.visuals().text_color(),
    );
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.receive();
        let dropped = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
        if let Some(p) = dropped {
            self.target = p.to_string_lossy().into_owned();
            self.scan(&ctx, vec![p]);
        }
        let mut out = Vec::new();
        self.keys(&ctx, &mut out);
        egui::Panel::top("tools").show(ui, |ui| self.toolbar(ui));
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                if self.work.is_some() {
                    ui.spinner();
                    ui.label("Deleting...");
                } else if let Some((m, bad)) = &self.message {
                    ui.colored_label(if *bad { BAD } else { ACCENT }, m);
                } else if self.selected.len() > 1 {
                    if let Some(d) = &self.data {
                        let total = self
                            .selected
                            .iter()
                            .map(|&i| d.tree.node(i).counted_alloc())
                            .sum();
                        ui.label(format!(
                            "{} selected, {}",
                            self.selected.len(),
                            view::size(total, self.units)
                        ));
                    }
                } else if let Some(d) = &self.data {
                    ui.label(&d.line);
                }
            });
        });
        let ready = self.data.is_some()
            && self.elevated.is_none()
            && (self.running.is_none() || self.partial.is_some());
        if !ready {
            egui::CentralPanel::default().show(ui, |ui| self.waiting(ui));
            return;
        }
        if self.show_map {
            egui::Panel::bottom("map")
                .resizable(true)
                .default_size(300.0)
                .min_size(80.0)
                .show(ui, |ui| self.map_view(ui, &mut out));
        }
        if self.show_types {
            egui::Panel::right("types")
                .resizable(true)
                .default_size(300.0)
                .min_size(200.0)
                .show(ui, |ui| self.types_view(ui, &mut out));
        }
        egui::CentralPanel::default().show(ui, |ui| {
            ui.horizontal(|ui| {
                for (t, name) in [
                    (Tab::Tree, "Tree"),
                    (Tab::Files, "Files"),
                    (Tab::Dups, "Duplicates"),
                ] {
                    ui.selectable_value(&mut self.tab, t, RichText::new(name).size(14.0));
                }
                if self.partial.is_some() {
                    ui.spinner();
                }
            });
            ui.separator();
            match self.tab {
                Tab::Tree => self.tree_view(ui, &mut out),
                Tab::Files => self.files_view(ui, &mut out),
                Tab::Dups => self.dups_view(ui, &mut out),
            }
        });
        for a in out {
            self.act(&ctx, a);
        }
        self.confirm(&ctx);
        if self.about {
            let r = egui::Modal::new(egui::Id::unique("about")).show(&ctx, |ui| {
                ui.heading(concat!("SpaceGrove ", env!("CARGO_PKG_VERSION")));
                ui.label("Very fast disk space analyzer for Linux, Windows and macOS.");
                ui.hyperlink("https://github.com/PabloSoage/spacegrove");
                ui.label("MIT license");
                ui.button("Close").clicked()
            });
            if r.inner || r.should_close() {
                self.about = false;
            }
        }
        if self.busy() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

/// Asks through UAC, once and only after a click.
#[cfg(windows)]
fn restart_as_admin(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain([0]).collect::<Vec<u16>>();
    let exe = wide(std::env::current_exe()?.as_os_str());
    // Before a closing quote a backslash would escape it: `"C:\"` needs two.
    let p = path.to_string_lossy();
    let extra = if p.ends_with('\\') { "\\" } else { "" };
    let args = wide(format!("gui \"{p}{extra}\"").as_ref());
    let verb = wide("runas".as_ref());
    let r = unsafe {
        windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            exe.as_ptr(),
            args.as_ptr(),
            std::ptr::null(),
            1,
        )
    } as isize;
    anyhow::ensure!(r > 32, "the administrator request was not accepted");
    Ok(())
}

/// Runs `spacegrove export` as root and reads its list. The password dialog is the desktop's.
#[cfg(not(windows))]
fn pkexec_scan(path: &Path) -> Result<Scan> {
    let started = std::time::Instant::now();
    let out = std::process::Command::new("pkexec")
        .arg(std::env::current_exe()?)
        .args(["export", "--out", "-", "--"])
        .arg(path)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| anyhow::anyhow!("pkexec is not available ({e}); run it with sudo"))?;
    let errors = String::from_utf8_lossy(&out.stderr);
    // pkexec's own answers, which would talk about reported incidents.
    if out.status.code() == Some(126) || errors.contains("Not authorized") {
        anyhow::bail!("Administrator access was not given; nothing has changed");
    }
    anyhow::ensure!(
        out.status.success(),
        "{}",
        errors.lines().last().unwrap_or("not authorized")
    );
    Ok(Scan {
        tree: csv::parse(&String::from_utf8_lossy(&out.stdout))?,
        methods: vec!["as administrator".into()],
        notes: Vec::new(),
        elapsed: started.elapsed(),
    })
}
