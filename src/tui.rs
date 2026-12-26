//! Terminal interface: tree, largest files, types, duplicates and a treemap made of cells.
//!
//! The palette and the keys follow animeav1-dl. Scans, searches for copies and deletions run in
//! the background; the interface never waits for the disk.

use std::collections::HashSet;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};
use ratatui::Frame;

use spacegrove::csv;
use spacegrove::filter::Filter;
use spacegrove::ops;
use spacegrove::scan::{Options, Scan};
use spacegrove::tree::{attr, Id, Tree, HARDLINK, LINK, MOUNT, NONE, ROOT, SHARED, UNREADABLE};
use spacegrove::treemap::{self, Colors};
use spacegrove::view::{self, Dup, DupBy, Order, Sort, TypeStat, Units};
use spacegrove::volumes;

use crate::cli::{bar, or_here, status, summary};
use crate::session::Running;

mod theme {
    use ratatui::style::{Color, Modifier, Style};

    pub const BG: Color = Color::Rgb(13, 17, 23);
    pub const BORDER: Color = Color::Rgb(48, 54, 61);
    pub const TEXT: Color = Color::Rgb(230, 237, 243);
    pub const DIM: Color = Color::Rgb(125, 133, 144);
    pub const ACCENT: Color = Color::Rgb(45, 212, 191);
    pub const FOLDER: Color = Color::Rgb(121, 184, 255);
    pub const WARN: Color = Color::Rgb(210, 153, 34);
    pub const BAD: Color = Color::Rgb(248, 81, 73);
    pub const SELECTED: Color = Color::Rgb(33, 48, 60);

    pub fn dim() -> Style {
        Style::default().fg(DIM)
    }
    pub fn title() -> Style {
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
    }
}

const TABS: [&str; 5] = ["Tree", "Files", "Types", "Duplicates", "Treemap"];
/// Rows kept in the list of files.
const MAX_FILES: usize = 5000;

enum Ask {
    /// Items, and whether they go to the trash.
    Delete(Vec<Id>, bool),
}

struct Loaded {
    scan: Scan,
    types: Vec<TypeStat>,
    colors: Colors,
}

/// A search for duplicates in the background and the way to stop it.
type Search = (Receiver<(Loaded, Vec<Dup>)>, Arc<AtomicBool>);

struct App {
    opts: Options,
    units: Units,
    paths: Vec<PathBuf>,
    running: Option<Running>,
    data: Option<Loaded>,
    tab: usize,
    open: HashSet<Id>,
    rows: Vec<(Id, usize)>,
    tree_state: TableState,
    sort: Sort,
    reverse: bool,
    files: Vec<Id>,
    found: usize,
    files_state: TableState,
    query: String,
    typing: bool,
    query_error: Option<String>,
    types_state: TableState,
    dups: Vec<Dup>,
    dup_rows: Vec<(usize, Option<Id>)>,
    dups_state: TableState,
    dups_by: DupBy,
    dups_rx: Option<Search>,
    dups_done: bool,
    map_root: Id,
    map_sel: Id,
    marked: HashSet<Id>,
    ask: Option<Ask>,
    work: Option<Receiver<(Vec<Id>, Vec<String>)>>,
    message: Option<(String, bool)>,
    help: bool,
    quit: bool,
}

pub fn run(opts: Options, units: Units, paths: Vec<PathBuf>) -> Result<()> {
    if !std::io::stdout().is_terminal() {
        anyhow::bail!("the terminal interface needs a terminal; try `spacegrove tree`");
    }
    let mut app = App::new(opts, units, or_here(paths));
    app.rescan();
    let mut terminal = ratatui::init();
    let r = (|| -> Result<()> {
        while !app.quit {
            app.poll();
            terminal.draw(|f| draw(f, &mut app))?;
            let busy = app.running.is_some() || app.work.is_some() || app.dups_rx.is_some();
            let wait = Duration::from_millis(if busy { 80 } else { 500 });
            if event::poll(wait)? {
                // Everything pending before painting again: held keys stay responsive.
                loop {
                    if let Event::Key(k) = event::read()? {
                        if k.kind != KeyEventKind::Release {
                            app.key(k);
                        }
                    }
                    if app.quit || !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
            }
        }
        Ok(())
    })();
    ratatui::restore();
    r
}

impl App {
    fn new(opts: Options, units: Units, paths: Vec<PathBuf>) -> App {
        let first = || TableState::default().with_selected(Some(0));
        App {
            opts,
            units,
            paths,
            running: None,
            data: None,
            tab: 0,
            open: HashSet::new(),
            rows: Vec::new(),
            tree_state: first(),
            sort: Sort::Allocated,
            reverse: false,
            files: Vec::new(),
            found: 0,
            files_state: first(),
            query: String::new(),
            typing: false,
            query_error: None,
            types_state: first(),
            dups: Vec::new(),
            dup_rows: Vec::new(),
            dups_state: first(),
            dups_by: DupBy::Date,
            dups_rx: None,
            dups_done: false,
            map_root: ROOT,
            map_sel: ROOT,
            marked: HashSet::new(),
            ask: None,
            work: None,
            message: None,
            help: false,
            quit: false,
        }
    }

    fn rescan(&mut self) {
        if self.running.is_none() && self.work.is_none() && self.dups_rx.is_none() {
            self.running = Some(Running::start(self.paths.clone(), self.opts.clone(), || {}));
        }
    }

    fn tree(&self) -> Option<&Tree> {
        self.data.as_ref().map(|d| &d.scan.tree)
    }

    fn load(&mut self, scan: Scan) {
        let types = view::types(&scan.tree);
        let colors = Colors::new(&types);
        self.data = Some(Loaded {
            scan,
            types,
            colors,
        });
        self.open = HashSet::from([ROOT]);
        self.marked.clear();
        self.dups.clear();
        self.dup_rows.clear();
        self.dups_done = false;
        (self.map_root, self.map_sel) = (ROOT, ROOT);
        self.tree_state.select(Some(0));
        self.refresh();
    }

    /// Rebuilds the lists after a change of data, order or search.
    fn refresh(&mut self) {
        let Some(d) = &self.data else { return };
        let t = &d.scan.tree;
        self.rows.clear();
        let mut stack = vec![(ROOT, 0)];
        while let Some((i, depth)) = stack.pop() {
            self.rows.push((i, depth));
            if self.open.contains(&i) {
                let kids = view::children(t, i, self.sort, self.reverse);
                stack.extend(kids.into_iter().rev().map(|c| (c, depth + 1)));
            }
        }
        match Filter::new(&self.query) {
            Err(e) => self.query_error = Some(format!("{e:#}")),
            Ok(f) => {
                self.query_error = None;
                if f.is_empty() && self.sort == Sort::Allocated && !self.reverse {
                    self.files = view::largest(t, MAX_FILES);
                    self.found = t.root().files as usize;
                } else {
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
            }
        }
        clamp(&mut self.tree_state, self.rows.len());
        clamp(&mut self.files_state, self.files.len());
    }

    fn poll(&mut self) {
        if let Some(r) = self.running.as_ref().and_then(Running::poll) {
            self.running = None;
            match r {
                Ok(s) => {
                    self.message = s.notes.first().map(|n| (n.clone(), false));
                    self.load(s);
                }
                Err(e) => self.message = Some((format!("{e:#}"), true)),
            }
        }
        if let Some((rx, _)) = &self.dups_rx {
            if let Ok((data, dups)) = rx.try_recv() {
                self.dups_rx = None;
                self.data = Some(data);
                self.dups = dups;
                self.dups_done = true;
                self.dup_rows = self
                    .dups
                    .iter()
                    .enumerate()
                    .flat_map(|(g, d)| {
                        std::iter::once((g, None)).chain(d.ids.iter().map(move |&i| (g, Some(i))))
                    })
                    .collect();
                self.dups_state.select(Some(0));
            }
        }
        if let Some((gone, errors)) = self.work.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.work = None;
            let mut freed = 0;
            if let Some(d) = &mut self.data {
                let before = d.scan.tree.root().alloc;
                for i in &gone {
                    d.scan.tree.remove(*i);
                    self.marked.remove(i);
                }
                freed = before - d.scan.tree.root().alloc;
                d.types = view::types(&d.scan.tree);
            }
            self.dup_rows
                .retain(|(_, i)| i.is_none_or(|i| !gone.contains(&i)));
            self.message = Some(match errors.first() {
                Some(e) => (format!("{} failed: {e}", errors.len()), true),
                None => (
                    format!("{} removed, {}", gone.len(), view::size(freed, self.units)),
                    false,
                ),
            });
            if self.map_root != ROOT || self.map_sel != ROOT {
                (self.map_root, self.map_sel) = (ROOT, ROOT);
            }
            self.refresh();
        }
    }

    /// The item under the cursor.
    fn current(&self) -> Option<Id> {
        match self.tab {
            0 => Some(self.rows.get(self.tree_state.selected()?)?.0),
            1 => self.files.get(self.files_state.selected()?).copied(),
            3 => self.dup_rows.get(self.dups_state.selected()?)?.1,
            4 => (self.map_sel != NONE).then_some(self.map_sel),
            _ => None,
        }
    }

    fn list(&mut self) -> Option<(&mut TableState, usize)> {
        Some(match self.tab {
            0 => (&mut self.tree_state, self.rows.len()),
            1 => (&mut self.files_state, self.files.len()),
            2 => (
                &mut self.types_state,
                self.data.as_ref().map_or(0, |d| d.types.len()),
            ),
            3 => (&mut self.dups_state, self.dup_rows.len()),
            _ => return None,
        })
    }

    fn step(&mut self, by: isize) {
        if self.tab == 4 {
            return self.map_step(by.signum());
        }
        if let Some((s, len)) = self.list() {
            let at = s.selected().unwrap_or(0) as isize;
            s.select(Some((at + by).clamp(0, len as isize - 1).max(0) as usize));
        }
    }

    /// Moves among the items of the treemap's folder, by size.
    fn map_step(&mut self, by: isize) {
        let Some(t) = self.tree() else { return };
        let kids = view::children(t, self.map_root, Sort::Allocated, false);
        if kids.is_empty() {
            return;
        }
        let at = kids.iter().position(|&k| k == self.map_sel);
        let next = match at {
            Some(a) => (a as isize + by).clamp(0, kids.len() as isize - 1) as usize,
            None => 0,
        };
        self.map_sel = kids[next];
    }

    fn key(&mut self, k: KeyEvent) {
        if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
            self.quit = true;
            return;
        }
        if self.help {
            self.help = false;
            return;
        }
        if let Some(Ask::Delete(ids, trash)) = self.ask.take() {
            // Only an explicit yes deletes; any other key goes back.
            if matches!(k.code, KeyCode::Char('y' | 'Y' | 's' | 'S')) {
                self.delete(ids, trash);
            }
            return;
        }
        if self.typing {
            match k.code {
                KeyCode::Enter | KeyCode::Down => self.typing = false,
                KeyCode::Esc => {
                    self.typing = false;
                    self.query.clear();
                }
                KeyCode::Backspace => {
                    self.query.pop();
                }
                KeyCode::Char(c) => self.query.push(c),
                _ => return,
            }
            return self.refresh();
        }
        if let Some(r) = &self.running {
            match k.code {
                KeyCode::Esc => r.cancel(),
                KeyCode::Char('q') => self.quit = true,
                _ => {}
            }
            return;
        }
        if let Some((_, stop)) = &self.dups_rx {
            match k.code {
                KeyCode::Esc => stop.store(true, Relaxed),
                KeyCode::Char('q') => self.quit = true,
                _ => {}
            }
            return;
        }
        self.message = None;
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Tab => self.go_to((self.tab + 1) % TABS.len()),
            KeyCode::BackTab => self.go_to((self.tab + TABS.len() - 1) % TABS.len()),
            KeyCode::Char(c @ '1'..='5') => self.go_to(c as usize - '1' as usize),
            KeyCode::Char('?') | KeyCode::F(1) => self.help = true,
            KeyCode::Char('r') | KeyCode::F(5) => self.rescan(),
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::PageDown => self.step(20),
            KeyCode::PageUp => self.step(-20),
            KeyCode::Home | KeyCode::Char('g') => self.step(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.step(isize::MAX / 2),
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Enter => self.enter(),
            KeyCode::Left | KeyCode::Char('h') | KeyCode::Backspace => self.leave(),
            KeyCode::Char('/') => {
                self.tab = 1;
                self.typing = true;
            }
            KeyCode::Char('s') => {
                self.sort = match self.sort {
                    Sort::Allocated => Sort::Size,
                    Sort::Size => Sort::Name,
                    Sort::Name => Sort::Modified,
                    Sort::Modified => Sort::Files,
                    _ => Sort::Allocated,
                };
                self.refresh();
            }
            KeyCode::Char('i') => {
                self.reverse = !self.reverse;
                self.refresh();
            }
            KeyCode::Char('c') if self.tab == 3 => {
                self.dups_by = match self.dups_by {
                    DupBy::Date => DupBy::Name,
                    DupBy::Name => DupBy::Content,
                    DupBy::Content => DupBy::Date,
                };
                self.find_dups();
            }
            KeyCode::Char(' ') => {
                if let Some(i) = self.current().filter(|&i| i != ROOT) {
                    if !self.marked.remove(&i) {
                        self.marked.insert(i);
                    }
                    self.step(1);
                }
            }
            KeyCode::Char('u') => self.marked.clear(),
            KeyCode::Char('d') | KeyCode::Delete => {
                self.ask_delete(!k.modifiers.contains(KeyModifiers::SHIFT))
            }
            KeyCode::Char('D') => self.ask_delete(false),
            KeyCode::Char('o') => {
                if let (Some(t), Some(i)) = (self.tree(), self.current()) {
                    if let Err(e) = ops::reveal(&t.os_path(i)) {
                        self.message = Some((format!("{e:#}"), true));
                    }
                }
            }
            _ => {}
        }
    }

    fn go_to(&mut self, tab: usize) {
        self.tab = tab;
        if tab == 3 && !self.dups_done {
            self.find_dups();
        }
        if tab == 4 && self.map_sel == self.map_root {
            self.map_step(0);
        }
    }

    fn find_dups(&mut self) {
        let Some(data) = self.data.take() else { return };
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (by, s) = (self.dups_by, stop.clone());
        // The thread borrows the data and gives it back with the answer.
        std::thread::spawn(move || {
            let v = view::duplicates(&data.scan.tree, by, 1 << 20, &|| s.load(Relaxed));
            let _ = tx.send((data, v));
        });
        self.dups_rx = Some((rx, stop));
    }

    fn enter(&mut self) {
        match self.tab {
            0 => {
                let Some(i) = self.current() else { return };
                if self.tree().is_some_and(|t| t.node(i).is_dir()) && self.open.insert(i) {
                    self.refresh();
                } else {
                    self.step(1);
                }
            }
            2 => {
                let ext = self.types_state.selected().and_then(|i| {
                    let d = self.data.as_ref()?;
                    d.types.get(i).map(|t| t.ext.clone())
                });
                if let Some(e) = ext {
                    self.query = view::type_query(&e);
                    self.tab = 1;
                    self.files_state.select(Some(0));
                    self.refresh();
                }
            }
            4 => {
                let dir = |i| self.tree().is_some_and(|t| !t.children(i).is_empty());
                if self.map_sel != self.map_root && dir(self.map_sel) {
                    self.map_root = self.map_sel;
                    self.map_step(0);
                }
            }
            _ => {}
        }
    }

    fn leave(&mut self) {
        let Some(t) = self.data.as_ref().map(|d| &d.scan.tree) else {
            return;
        };
        match self.tab {
            0 => {
                let Some(i) = self.current() else { return };
                if self.open.contains(&i) && i != ROOT {
                    self.open.remove(&i);
                } else {
                    let parent = t.node(i).parent;
                    if let Some(at) = self.rows.iter().position(|r| r.0 == parent) {
                        self.tree_state.select(Some(at));
                    }
                }
                self.refresh();
            }
            4 if self.map_root != ROOT => {
                self.map_sel = self.map_root;
                self.map_root = t.node(self.map_root).parent;
            }
            _ => {}
        }
    }

    fn ask_delete(&mut self, trash: bool) {
        let Some(t) = self.data.as_ref().map(|d| &d.scan.tree) else {
            return;
        };
        let mut ids: Vec<Id> = if self.marked.is_empty() {
            self.current().into_iter().collect()
        } else {
            self.marked.iter().copied().collect()
        };
        // What is inside another marked folder goes with it.
        let all: HashSet<Id> = ids.iter().copied().collect();
        ids.retain(|&i| {
            let mut p = t.node(i).parent;
            while p != NONE {
                if all.contains(&p) {
                    return false;
                }
                p = t.node(p).parent;
            }
            i != ROOT
        });
        ids.sort_unstable();
        if ids.is_empty() {
            self.message = Some(("nothing to delete here".into(), false));
        } else {
            self.ask = Some(Ask::Delete(ids, trash));
        }
    }

    fn delete(&mut self, ids: Vec<Id>, trash: bool) {
        let Some(t) = self.tree() else { return };
        let list: Vec<(Id, PathBuf)> = ids.iter().map(|&i| (i, t.os_path(i))).collect();
        let (tx, rx) = mpsc::channel();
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
        });
        self.work = Some(rx);
    }
}

fn clamp(s: &mut TableState, len: usize) {
    let at = s.selected().unwrap_or(0).min(len.saturating_sub(1));
    s.select(Some(at));
}

fn draw(f: &mut Frame, app: &mut App) {
    f.render_widget(
        Block::default().style(Style::default().fg(theme::TEXT).bg(theme::BG)),
        f.area(),
    );
    let [head, tabs, body, foot] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(4),
        Constraint::Length(2),
    ])
    .areas(f.area());
    header(f, head, app);
    let mut spans = vec![Span::raw(" ")];
    for (i, t) in TABS.iter().enumerate() {
        let style = if i == app.tab {
            Style::default()
                .fg(theme::BG)
                .bg(theme::ACCENT)
                .add_modifier(Modifier::BOLD)
        } else {
            theme::dim()
        };
        spans.push(Span::styled(format!(" {} {t} ", i + 1), style));
        spans.push(Span::raw(" "));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), tabs);
    if app.running.is_some() || app.data.is_none() {
        waiting(f, body, app);
    } else {
        match app.tab {
            0 => tree(f, body, app),
            1 => files(f, body, app),
            2 => types(f, body, app),
            3 => dups(f, body, app),
            _ => map(f, body, app),
        }
    }
    footer(f, foot, app);
    if app.help {
        help(f);
    }
    if app.ask.is_some() {
        confirm(f, app);
    }
    if !truecolor() {
        downgrade(f.buffer_mut());
    }
}

fn header(f: &mut Frame, area: Rect, app: &App) {
    let mut spans = vec![
        Span::styled(" SpaceGrove ", theme::title()),
        Span::styled(format!("v{}  ", env!("CARGO_PKG_VERSION")), theme::dim()),
    ];
    if let Some(d) = &app.data {
        let t = &d.scan.tree;
        let name = if t.is_group(ROOT) {
            format!("{} folders", t.children(ROOT).len())
        } else {
            t.path(ROOT)
        };
        spans.push(Span::raw(format!("{name}  ")));
        spans.push(Span::styled(summary(&d.scan, app.units), theme::dim()));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn frame(title: String) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme::BORDER))
        .title(Span::styled(title, theme::title()))
}

fn waiting(f: &mut Frame, area: Rect, app: &App) {
    let mut lines = vec![Line::from("")];
    if let Some(r) = &app.running {
        lines.push(Line::from(Span::styled("Scanning...", theme::title())));
        lines.push(Line::from(status(&r.progress, app.units)));
        if let Some(p) = r.progress.fraction() {
            lines.push(Line::from(Span::styled(
                bar(f64::from(p) * 100.0, 40),
                Style::default().fg(theme::ACCENT).bg(theme::SELECTED),
            )));
        }
        lines.push(Line::from(Span::styled("Esc cancels", theme::dim())));
    } else if app.dups_rx.is_some() {
        lines.push(Line::from(Span::styled(
            "Looking for repeated files...",
            theme::title(),
        )));
        lines.push(Line::from(Span::styled("Esc stops", theme::dim())));
    } else {
        lines.push(Line::from("Nothing scanned. Press r to try again."));
    }
    f.render_widget(
        Paragraph::new(lines)
            .alignment(Alignment::Center)
            .block(frame(String::new())),
        area,
    );
}

fn name_style(t: &Tree, i: Id) -> Style {
    let n = t.node(i);
    if n.has(UNREADABLE) {
        Style::default().fg(theme::BAD)
    } else if n.has(LINK | MOUNT | HARDLINK) {
        theme::dim()
    } else if n.is_dir() {
        Style::default().fg(theme::FOLDER)
    } else {
        Style::default().fg(theme::TEXT)
    }
}

fn note(t: &Tree, i: Id) -> &'static str {
    let n = t.node(i);
    if n.has(UNREADABLE) {
        "  (not readable)"
    } else if n.has(MOUNT) {
        "  (other file system)"
    } else if n.has(HARDLINK) {
        "  (hard link)"
    } else if n.has(LINK) {
        "  (link)"
    } else if n.has(SHARED) {
        "  (shared blocks)"
    } else {
        ""
    }
}

fn right(s: String) -> Cell<'static> {
    Cell::from(Line::from(s).alignment(Alignment::Right))
}

fn day(t: i64) -> String {
    csv::date(t, false)
        .get(..16)
        .unwrap_or("")
        .replace('/', "-")
}

fn highlight() -> Style {
    Style::default()
        .bg(theme::SELECTED)
        .add_modifier(Modifier::BOLD)
}

/// Only the visible rows are built: the lists may have millions.
fn window(state: &mut TableState, len: usize, height: usize) -> std::ops::Range<usize> {
    let sel = state.selected().unwrap_or(0).min(len.saturating_sub(1));
    let mut top = state.offset().min(len.saturating_sub(height));
    if sel < top {
        top = sel;
    } else if sel >= top + height {
        top = sel + 1 - height;
    }
    *state.offset_mut() = top;
    top..(top + height).min(len)
}

fn table(
    f: &mut Frame,
    area: Rect,
    title: String,
    head: Row<'static>,
    widths: Vec<Constraint>,
    rows: Vec<Row<'static>>,
    selected: Option<usize>,
) {
    let mut s = TableState::default().with_selected(selected);
    f.render_stateful_widget(
        Table::new(rows, widths)
            .header(head.style(theme::dim()))
            .row_highlight_style(highlight())
            .block(frame(title)),
        area,
        &mut s,
    );
}

fn tree(f: &mut Frame, area: Rect, app: &mut App) {
    let Some(d) = &app.data else { return };
    let t = &d.scan.tree;
    let range = window(
        &mut app.tree_state,
        app.rows.len(),
        area.height.saturating_sub(3) as usize,
    );
    let sel = app.tree_state.selected().map(|s| s - range.start.min(s));
    let rows: Vec<Row> = app.rows[range]
        .iter()
        .map(|&(i, depth)| {
            let n = t.node(i);
            let arrow = match (
                n.is_dir() && !t.children(i).is_empty(),
                app.open.contains(&i),
            ) {
                (true, true) => "▾ ",
                (true, false) => "▸ ",
                _ => "  ",
            };
            let p = csv::percent(t, i);
            let name = if i == ROOT {
                t.path(i)
            } else {
                t.name(i).into_owned()
            };
            let name = if name.is_empty() {
                "(all)".into()
            } else {
                name
            };
            Row::new(vec![
                Cell::from(if app.marked.contains(&i) { "●" } else { " " })
                    .style(Style::default().fg(theme::WARN)),
                Cell::from(Line::from(vec![
                    Span::styled(format!("{}{arrow}", "  ".repeat(depth)), theme::dim()),
                    Span::styled(name, name_style(t, i)),
                    Span::styled(note(t, i), theme::dim()),
                ])),
                Cell::from(bar(p, 10)).style(Style::default().fg(theme::ACCENT)),
                right(format!("{p:.1} %")),
                right(view::size(n.alloc, app.units)),
                right(view::size(n.size, app.units)),
                right(if n.is_dir() {
                    view::count(u64::from(n.files))
                } else {
                    String::new()
                }),
                Cell::from(day(n.mtime)).style(theme::dim()),
            ])
        })
        .collect();
    let head = Row::new(vec![
        Cell::from(""),
        Cell::from("Name"),
        Cell::from("Of parent"),
        Cell::from(""),
        right("On disk".into()),
        right("Size".into()),
        right("Files".into()),
        Cell::from("Modified"),
    ]);
    let widths = vec![
        Constraint::Length(1),
        Constraint::Min(24),
        Constraint::Length(10),
        Constraint::Length(7),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(16),
    ];
    table(
        f,
        area,
        format!(" Tree, by {} ", order(app)),
        head,
        widths,
        rows,
        sel,
    );
}

fn order(app: &App) -> String {
    let s = match app.sort {
        Sort::Allocated => "space on disk",
        Sort::Size => "size",
        Sort::Name => "name",
        Sort::Modified => "date",
        _ => "number of files",
    };
    format!("{s}{}", if app.reverse { ", reversed" } else { "" })
}

fn files(f: &mut Frame, area: Rect, app: &mut App) {
    let Some(d) = &app.data else { return };
    let t = &d.scan.tree;
    let [search, list] = Layout::vertical([Constraint::Length(3), Constraint::Min(3)]).areas(area);
    let cursor = if app.typing { "▏" } else { "" };
    let line = if app.query.is_empty() && !app.typing {
        Line::from(Span::styled(
            "/ to search:  *.iso|*.zip   >=500m   <2020/01/01   =folder   node_modules/   !*.log",
            theme::dim(),
        ))
    } else {
        Line::from(format!("{}{cursor}", app.query))
    };
    let block = match &app.query_error {
        Some(e) => frame(format!(" {e} ")).border_style(Style::default().fg(theme::BAD)),
        None if app.typing => {
            frame(" Search ".into()).border_style(Style::default().fg(theme::ACCENT))
        }
        None => frame(" Search ".into()),
    };
    f.render_widget(Paragraph::new(line).block(block), search);

    let range = window(
        &mut app.files_state,
        app.files.len(),
        list.height.saturating_sub(3) as usize,
    );
    let sel = app.files_state.selected().map(|s| s - range.start.min(s));
    let rows: Vec<Row> = app.files[range]
        .iter()
        .map(|&i| {
            let n = t.node(i);
            let folder = t.get(n.parent).map_or(String::new(), |_| t.path(n.parent));
            Row::new(vec![
                Cell::from(if app.marked.contains(&i) { "●" } else { " " })
                    .style(Style::default().fg(theme::WARN)),
                Cell::from(Line::from(vec![
                    Span::styled(t.name(i).into_owned(), name_style(t, i)),
                    Span::styled(note(t, i), theme::dim()),
                ])),
                right(view::size(n.alloc, app.units)),
                right(view::size(n.size, app.units)),
                Cell::from(day(n.mtime)).style(theme::dim()),
                Cell::from(attr::letters(n.attrs)).style(theme::dim()),
                Cell::from(folder).style(theme::dim()),
            ])
        })
        .collect();
    let head = Row::new(vec![
        Cell::from(""),
        Cell::from("Name"),
        right("On disk".into()),
        right("Size".into()),
        Cell::from("Modified"),
        Cell::from("Attr"),
        Cell::from("Folder"),
    ]);
    let widths = vec![
        Constraint::Length(1),
        Constraint::Fill(2),
        Constraint::Length(10),
        Constraint::Length(10),
        Constraint::Length(16),
        Constraint::Length(5),
        Constraint::Fill(3),
    ];
    let shown = if app.found > app.files.len() {
        format!(", first {}", view::count(app.files.len() as u64))
    } else {
        String::new()
    };
    let title = format!(
        " {} items{shown}, by {} ",
        view::count(app.found as u64),
        order(app)
    );
    table(f, list, title, head, widths, rows, sel);
}

fn types(f: &mut Frame, area: Rect, app: &mut App) {
    let Some(d) = &app.data else { return };
    let total = d.scan.tree.root().alloc.max(1) as f64;
    let range = window(
        &mut app.types_state,
        d.types.len(),
        area.height.saturating_sub(3) as usize,
    );
    let sel = app.types_state.selected().map(|s| s - range.start.min(s));
    let rows: Vec<Row> = d.types[range]
        .iter()
        .map(|x| {
            let p = x.alloc as f64 * 100.0 / total;
            let [r, g, b] = d.colors.of_ext(&x.ext);
            Row::new(vec![
                Cell::from("██").style(Style::default().fg(Color::Rgb(r, g, b))),
                Cell::from(if x.ext.is_empty() {
                    "(no extension)".into()
                } else {
                    format!(".{}", x.ext)
                }),
                Cell::from(bar(p, 20)).style(Style::default().fg(Color::Rgb(r, g, b))),
                right(format!("{p:.1} %")),
                right(view::size(x.alloc, app.units)),
                right(view::size(x.size, app.units)),
                right(view::count(x.files)),
            ])
        })
        .collect();
    let head = Row::new(vec![
        Cell::from(""),
        Cell::from("Extension"),
        Cell::from("Of total"),
        Cell::from(""),
        right("On disk".into()),
        right("Size".into()),
        right("Files".into()),
    ]);
    let widths = vec![
        Constraint::Length(2),
        Constraint::Min(16),
        Constraint::Length(20),
        Constraint::Length(8),
        Constraint::Length(12),
        Constraint::Length(12),
        Constraint::Length(12),
    ];
    let title = format!(" {} types, Enter lists the files ", d.types.len());
    table(f, area, title, head, widths, rows, sel);
}

fn dups(f: &mut Frame, area: Rect, app: &mut App) {
    let Some(d) = &app.data else { return };
    let t = &d.scan.tree;
    let range = window(
        &mut app.dups_state,
        app.dup_rows.len(),
        area.height.saturating_sub(3) as usize,
    );
    let sel = app.dups_state.selected().map(|s| s - range.start.min(s));
    let rows: Vec<Row> = app.dup_rows[range]
        .iter()
        .map(|&(g, i)| match i {
            None => {
                let d = &app.dups[g];
                Row::new(vec![
                    Cell::from(""),
                    right(view::size(d.waste, app.units)),
                    Cell::from(format!(
                        "{} × {}  {}",
                        d.ids.len(),
                        view::size(t.node(d.ids[0]).size, app.units),
                        t.name(d.ids[0])
                    ))
                    .style(Style::default().fg(theme::ACCENT)),
                    Cell::from(""),
                ])
            }
            Some(i) => Row::new(vec![
                Cell::from(if app.marked.contains(&i) { "●" } else { " " })
                    .style(Style::default().fg(theme::WARN)),
                Cell::from(""),
                Cell::from(format!("   {}", t.path(i))),
                Cell::from(day(t.node(i).mtime)).style(theme::dim()),
            ]),
        })
        .collect();
    let by = match app.dups_by {
        DupBy::Name => "name and size (contents not compared)",
        DupBy::Date => "name, size and date (contents not compared)",
        DupBy::Content => "contents",
    };
    let waste = app.dups.iter().map(|d| d.waste).sum();
    let title = format!(
        " {} groups over 1 MB waste {}; same {by}; c changes ",
        app.dups.len(),
        view::size(waste, app.units)
    );
    let head = Row::new(vec![
        Cell::from(""),
        right("Wasted".into()),
        Cell::from("Files"),
        Cell::from("Modified"),
    ]);
    let widths = vec![
        Constraint::Length(1),
        Constraint::Length(10),
        Constraint::Min(30),
        Constraint::Length(16),
    ];
    table(f, area, title, head, widths, rows, sel);
}

/// The treemap with half blocks: two pixels per character, one over the other.
fn map(f: &mut Frame, area: Rect, app: &mut App) {
    let Some(d) = &app.data else { return };
    let t = &d.scan.tree;
    let title = format!(
        " {}  {} ",
        t.path(app.map_root),
        view::size(t.node(app.map_root).alloc, app.units)
    );
    let block = frame(title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let (w, h) = (inner.width as usize, inner.height as usize * 2);
    if w == 0 || h == 0 {
        return;
    }
    // Cells are twice as tall as wide, so half blocks are square.
    let o = treemap::Options {
        min_side: 1.5,
        ..Default::default()
    };
    let cells = treemap::layout(t, app.map_root, w as f32, h as f32, &o);
    let img = treemap::render(t, &cells, &d.colors, (w, h), [13, 17, 23], false);
    let chosen = cells.iter().find(|c| c.id == app.map_sel && c.depth == 1);
    let px = |x: usize, y: usize| {
        let p = &img[(y * w + x) * 4..][..3];
        let mut c = [p[0], p[1], p[2]];
        if chosen.is_some_and(|s| s.contains(x as f32 + 0.5, y as f32 + 0.5)) {
            c = c.map(|v| v / 2 + 127);
        }
        Color::Rgb(c[0], c[1], c[2])
    };
    let buf = f.buffer_mut();
    for y in 0..inner.height as usize {
        for x in 0..w {
            if let Some(c) = buf.cell_mut((inner.x + x as u16, inner.y + y as u16)) {
                c.set_char('▀')
                    .set_fg(px(x, y * 2))
                    .set_bg(px(x, y * 2 + 1));
            }
        }
    }
    for c in cells.iter().filter(|c| c.depth == 1 && c.id != NONE) {
        let (x, y) = (c.x.round() as u16, (c.y / 2.0).round() as u16);
        let room = (c.x + c.w).round() as usize - x as usize;
        if c.h < 4.0 || room < 6 || y >= inner.height {
            continue;
        }
        let text = format!(
            " {} {} ",
            t.name(c.id),
            view::size(t.node(c.id).alloc, app.units)
        );
        let text: String = text.chars().take(room - 1).collect();
        let style = if c.id == app.map_sel {
            Style::default().fg(theme::BG).bg(theme::ACCENT)
        } else {
            Style::default().fg(theme::TEXT).bg(theme::BG)
        };
        buf.set_string(inner.x + x, inner.y + y, text, style);
    }
}

fn footer(f: &mut Frame, area: Rect, app: &App) {
    let mut first = Line::from("");
    if app.work.is_some() {
        first = Line::from(Span::styled(
            " Deleting...",
            Style::default().fg(theme::WARN),
        ));
    } else if let Some((m, bad)) = &app.message {
        let c = if *bad { theme::BAD } else { theme::ACCENT };
        first = Line::from(Span::styled(format!(" {m}"), Style::default().fg(c)));
    } else if !app.marked.is_empty() {
        let total = app.tree().map_or(0, |t| {
            app.marked.iter().map(|&i| t.node(i).counted_alloc()).sum()
        });
        first = Line::from(Span::styled(
            format!(
                " {} marked, {}: d to the trash, D deletes, u unmarks",
                app.marked.len(),
                view::size(total, app.units)
            ),
            Style::default().fg(theme::WARN),
        ));
    } else if let (Some(t), Some(i)) = (app.tree(), app.current()) {
        first = Line::from(Span::raw(format!(" {}", t.path(i))));
    }
    let hint = if volumes::privileged() {
        ""
    } else {
        "   (not elevated)"
    };
    let second = Line::from(Span::styled(
        format!(
            " ↑↓←→ move  Tab view  / search  s sort  i reverse  Space mark  d delete  r rescan  ? help  q quit{hint}"
        ),
        theme::dim(),
    ));
    f.render_widget(Paragraph::new(vec![first, second]), area);
}

fn center(f: &Frame, w: u16, h: u16) -> Rect {
    let a = f.area();
    let (w, h) = (w.min(a.width), h.min(a.height));
    Rect::new((a.width - w) / 2, (a.height - h) / 2, w, h)
}

fn confirm(f: &mut Frame, app: &App) {
    let (Some(Ask::Delete(ids, trash)), Some(t)) = (&app.ask, app.tree()) else {
        return;
    };
    let total: u64 = ids.iter().map(|&i| t.node(i).counted_alloc()).sum();
    let (what, color) = if *trash {
        ("Move to the trash", theme::WARN)
    } else {
        ("DELETE FOR GOOD", theme::BAD)
    };
    let mut lines = vec![
        Line::from(Span::styled(
            format!(
                "{what}: {} items, {}?",
                ids.len(),
                view::size(total, app.units)
            ),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    for &i in ids.iter().take(8) {
        lines.push(Line::from(format!("  {}", t.path(i))));
    }
    if ids.len() > 8 {
        lines.push(Line::from(format!("  ... and {} more", ids.len() - 8)));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "y  yes      any other key  no",
        theme::dim(),
    )));
    let area = center(f, 90, lines.len() as u16 + 2);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(lines).block(
            frame(" Confirm ".into())
                .border_style(Style::default().fg(color))
                .style(Style::default().bg(theme::BG)),
        ),
        area,
    );
}

fn help(f: &mut Frame) {
    let text = "\
Keys
  1-5, Tab        tree, files, types, duplicates, treemap
  ↑ ↓ PgUp PgDn   move          → Enter   open       ← close, go up
  s / i           sort / reverse the order
  Space, u        mark, unmark all
  d / D           move to the trash / delete for good (always asks)
  o               show in the file manager
  r               scan again

Search (/)
  *.mp3|*.wav holiday     either extension, and \"holiday\"
  !*.log                  not a log
  >=500m  <2g  a>1g       size; a is the space on disk
  <2020/01/01  >=today-7  modified date;  >now-2h
  =folder =file =link =hardlink
  node_modules/           part of the path
  re:\\d{4}\\.csv$          regular expression

Any key closes this.";
    let area = center(f, 74, text.lines().count() as u16 + 2);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(text).wrap(Wrap { trim: false }).block(
            frame(" Help ".into())
                .border_style(Style::default().fg(theme::ACCENT))
                .style(Style::default().bg(theme::BG)),
        ),
        area,
    );
}

/// The classic Windows console without VT mode drops 24-bit colours entirely.
fn truecolor() -> bool {
    #[cfg(windows)]
    {
        static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *T.get_or_init(crossterm::ansi_support::supports_ansi)
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Nearest of the basic colours, by squared distance.
fn basic(c: Color) -> Color {
    let Color::Rgb(r, g, b) = c else { return c };
    const P: [(Color, [i32; 3]); 9] = [
        (Color::Black, [0, 0, 0]),
        (Color::DarkGray, [110, 110, 110]),
        (Color::Gray, [190, 190, 190]),
        (Color::White, [255, 255, 255]),
        (Color::Blue, [40, 120, 255]),
        (Color::Cyan, [40, 210, 200]),
        (Color::Yellow, [220, 170, 30]),
        (Color::Red, [240, 70, 70]),
        (Color::Green, [60, 190, 80]),
    ];
    let v = [r, g, b].map(i32::from);
    let far = |p: &[i32; 3]| (0..3).map(|k| (v[k] - p[k]).pow(2)).sum::<i32>();
    P.iter().min_by_key(|(_, p)| far(p)).map_or(c, |x| x.0)
}

fn downgrade(buf: &mut ratatui::buffer::Buffer) {
    for c in buf.content.iter_mut() {
        (c.fg, c.bg) = (basic(c.fg), basic(c.bg));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use spacegrove::csv::parse;

    fn app() -> App {
        let text = "File Name,Size,Allocated,Modified,Attributes,Files,Folders\n\
            \"/data/\",0,0,2026/01/02 03:04:05,16,0,0\n\
            \"/data/video/\",0,0,2026/01/02 03:04:05,16,0,0\n\
            \"/data/video/film.mkv\",5000000,5001216,2026/01/02 03:04:05,32,0,0\n\
            \"/data/copy.mkv\",5000000,5001216,2026/01/02 03:04:05,32,0,0\n\
            \"/data/notes.txt\",900,4096,2026/01/02 03:04:05,32,0,0\n";
        let mut a = App::new(Options::default(), Units::Binary, vec!["/data".into()]);
        a.load(Scan {
            tree: parse(text).unwrap(),
            methods: vec!["test".into()],
            notes: vec![],
            elapsed: Duration::ZERO,
        });
        a
    }

    fn screen(a: &mut App) -> String {
        let mut t = ratatui::Terminal::new(TestBackend::new(130, 30)).unwrap();
        t.draw(|f| draw(f, a)).unwrap();
        let b = t.backend().buffer();
        b.content().iter().map(|c| c.symbol()).collect()
    }

    fn press(a: &mut App, keys: &str) {
        for c in keys.chars() {
            let code = match c {
                '\n' => KeyCode::Enter,
                c => KeyCode::Char(c),
            };
            a.key(KeyEvent::new(code, KeyModifiers::NONE));
        }
    }

    #[test]
    fn every_view_draws() {
        let mut a = app();
        let s = screen(&mut a);
        for x in ["/data", "video", "copy.mkv", "50.0 %", "9.5 MB"] {
            assert!(s.contains(x), "{x} missing");
        }
        press(&mut a, "jjl");
        assert!(screen(&mut a).contains("film.mkv"));
        press(&mut a, "/*.txt\n");
        let s = screen(&mut a);
        assert!(s.contains("notes.txt") && !s.contains("film.mkv"));
        press(&mut a, "3");
        assert!(screen(&mut a).contains(".mkv"));
        press(&mut a, "\n");
        assert_eq!((a.tab, a.found), (1, 2));
        press(&mut a, "5");
        assert!(screen(&mut a).contains("copy.mkv"));
        press(&mut a, "?");
        assert!(screen(&mut a).contains("regular expression"));
    }

    #[test]
    fn deleting_needs_a_yes() {
        let mut a = app();
        press(&mut a, "jd");
        assert!(matches!(a.ask, Some(Ask::Delete(ref v, true)) if v.len() == 1));
        assert!(screen(&mut a).contains("Move to the trash"));
        press(&mut a, "n");
        assert!(a.ask.is_none() && a.work.is_none());
        // The scanned folder itself cannot be deleted from here.
        a.tree_state.select(Some(0));
        press(&mut a, "D");
        assert!(a.ask.is_none());
    }
}
