//! Plain commands: text for people, JSON and CSV for programs.

use std::fs::File;
use std::io::{self, BufWriter, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{json, Value};

use spacegrove::csv::{self, Export};
use spacegrove::filter::{self, Filter};
use spacegrove::scan::{self, Options, Progress, Scan};
use spacegrove::tree::{attr, Id, Tree, HARDLINK, ROOT, UNREADABLE};
use spacegrove::treemap;
use spacegrove::view::{self, DupBy, Order, Sort, Units};
use spacegrove::volumes;

pub struct Ctx {
    pub scan: Options,
    pub units: Units,
}

pub fn or_here(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    if paths.is_empty() {
        vec![PathBuf::from(".")]
    } else {
        paths
    }
}

/// Scans with a progress line on stderr when someone is looking.
fn scan(c: &Ctx, paths: Vec<PathBuf>) -> Result<Scan> {
    let paths = or_here(paths);
    let progress = Progress::default();
    let show = io::stderr().is_terminal();
    let result = std::thread::scope(|s| {
        let worker = s.spawn(|| scan::scan(&paths, &c.scan, &progress));
        let mut ticks = 0;
        while !worker.is_finished() {
            std::thread::sleep(Duration::from_millis(5));
            ticks += 1;
            if show && ticks % 20 == 0 {
                eprint!("\r\x1b[K{}", status(&progress, c.units));
            }
        }
        if show && ticks >= 20 {
            eprint!("\r\x1b[K");
        }
        worker.join().expect("the scan panicked")
    })?;
    for n in &result.notes {
        eprintln!("note: {n}");
    }
    Ok(result)
}

pub fn status(p: &Progress, units: Units) -> String {
    let done = p
        .fraction()
        .map_or(String::new(), |f| format!("{:3.0} %  ", f * 100.0));
    format!(
        "{done}{} files, {} folders, {}",
        view::count(p.files.load(Relaxed)),
        view::count(p.folders.load(Relaxed)),
        view::size(p.bytes.load(Relaxed), units),
    )
}

fn stdout() -> BufWriter<io::StdoutLock<'static>> {
    BufWriter::with_capacity(1 << 16, io::stdout().lock())
}

pub fn summary(s: &Scan, units: Units) -> String {
    let r = s.tree.root();
    let mut t = format!(
        "{} on disk, {} in {} files and {} folders ({}, {:.2} s)",
        view::size(r.alloc, units),
        view::size(r.size, units),
        view::count(u64::from(r.files)),
        view::count(u64::from(r.folders)),
        s.methods.join(", "),
        s.elapsed.as_secs_f64(),
    );
    if s.tree.extra.unreadable > 0 {
        t.push_str(&format!(
            "; {} folders could not be read",
            view::count(s.tree.extra.unreadable)
        ));
    }
    t
}

fn item(t: &Tree, i: Id) -> Value {
    let n = t.node(i);
    let mut v = json!({
        "path": t.path(i),
        "size": n.size,
        "allocated": n.alloc,
        "modified": csv::date(n.mtime, true),
        "attributes": attr::letters(n.attrs),
    });
    if n.is_dir() {
        v["files"] = n.files.into();
        v["folders"] = n.folders.into();
    }
    if n.has(HARDLINK) {
        v["hardlink"] = true.into();
    }
    if n.has(UNREADABLE) {
        v["unreadable"] = true.into();
    }
    v
}

pub fn bar(percent: f64, width: usize) -> String {
    let eighths = (percent / 100.0 * width as f64 * 8.0).round() as usize;
    let (full, part) = ((eighths / 8).min(width), eighths % 8);
    let mut s = "█".repeat(full);
    if part > 0 && full < width {
        s.push(['▏', '▎', '▍', '▌', '▋', '▊', '▉'][part - 1]);
    }
    let len = s.chars().count();
    s.push_str(&" ".repeat(width - len));
    s
}

pub fn tree(c: &Ctx, paths: Vec<PathBuf>, depth: usize, count: usize, json: bool) -> Result<()> {
    let s = scan(c, paths)?;
    let t = &s.tree;
    let mut out = stdout();
    if json {
        fn node(t: &Tree, i: Id, depth: usize, count: usize) -> Value {
            let mut v = item(t, i);
            if depth > 0 && t.node(i).is_dir() {
                v["items"] = view::children(t, i, Sort::Allocated, false)
                    .into_iter()
                    .take(count)
                    .map(|c| node(t, c, depth - 1, count))
                    .collect();
            }
            v
        }
        serde_json::to_writer_pretty(&mut out, &node(t, ROOT, depth, count))?;
        writeln!(out)?;
        out.flush()?;
        return Ok(());
    }
    let line = |out: &mut dyn Write, i: Id, prefix: &str| -> io::Result<()> {
        let n = t.node(i);
        let p = csv::percent(t, i);
        let mut name = if i == ROOT {
            t.path(i)
        } else {
            t.name(i).into_owned()
        };
        if n.is_dir() && !name.ends_with(t.sep) {
            name.push(t.sep);
        }
        let mark = if n.has(HARDLINK) {
            "  (hard link, counted once)"
        } else if n.has(UNREADABLE) {
            "  (not readable)"
        } else {
            ""
        };
        writeln!(
            out,
            "{:>10} {:5.1}% {} {prefix}{name}{mark}",
            view::size(n.alloc, c.units),
            p,
            bar(p, 10)
        )
    };
    line(&mut out, ROOT, "")?;
    // (item, prefix of its children)
    let mut stack: Vec<(Vec<Id>, usize, String)> = vec![(
        view::children(t, ROOT, Sort::Allocated, false),
        0,
        String::new(),
    )];
    while let Some((ids, at, prefix)) = stack.pop() {
        if at >= ids.len() {
            continue;
        }
        if at == count {
            let rest: u64 = ids[at..].iter().map(|&i| t.node(i).counted_alloc()).sum();
            writeln!(
                out,
                "{:>10} {:>17} {prefix}└─ {} more",
                view::size(rest, c.units),
                "",
                ids.len() - at
            )?;
            continue;
        }
        let i = ids[at];
        let last = at + 1 == ids.len();
        line(
            &mut out,
            i,
            &format!("{prefix}{}", if last { "└─ " } else { "├─ " }),
        )?;
        let deeper = stack.len() + 1 < depth;
        let below = format!("{prefix}{}", if last { "   " } else { "│  " });
        stack.push((ids, at + 1, prefix));
        if deeper && t.node(i).is_dir() {
            stack.push((view::children(t, i, Sort::Allocated, false), 0, below));
        }
    }
    writeln!(out, "\n{}", summary(&s, c.units))?;
    Ok(out.flush()?)
}

fn rows(c: &Ctx, t: &Tree, ids: &[Id], json: bool) -> Result<()> {
    let mut out = stdout();
    if json {
        let v: Vec<Value> = ids.iter().map(|&i| item(t, i)).collect();
        serde_json::to_writer_pretty(&mut out, &v)?;
        writeln!(out)?;
        return Ok(out.flush()?);
    }
    for &i in ids {
        let n = t.node(i);
        let mut path = t.path(i);
        if n.is_dir() && !path.ends_with(t.sep) {
            path.push(t.sep);
        }
        let date = csv::date(n.mtime, false);
        writeln!(
            out,
            "{:>10} {:>10}  {:<16}  {path}",
            view::size(n.alloc, c.units),
            view::size(n.size, c.units),
            date.get(..16).unwrap_or(""),
        )?;
    }
    Ok(out.flush()?)
}

pub fn top(c: &Ctx, paths: Vec<PathBuf>, count: usize, query: &str, json: bool) -> Result<()> {
    let f = Filter::new(query)?;
    let s = scan(c, paths)?;
    let ids = if f.is_empty() {
        view::largest(&s.tree, count)
    } else {
        let mut v = f.select(&s.tree);
        v.retain(|&i| !s.tree.node(i).is_dir() && !s.tree.node(i).has(HARDLINK));
        Sort::Allocated.apply(&s.tree, &mut v);
        if count > 0 {
            v.truncate(count);
        }
        v
    };
    if !json {
        println!("{:>10} {:>10}  {:<16}  Path", "On disk", "Size", "Modified");
    }
    rows(c, &s.tree, &ids, json)
}

pub fn types(c: &Ctx, paths: Vec<PathBuf>, count: usize, json: bool) -> Result<()> {
    let s = scan(c, paths)?;
    let v = view::types(&s.tree);
    let mut out = stdout();
    if json {
        serde_json::to_writer_pretty(&mut out, &v)?;
        writeln!(out)?;
        return Ok(out.flush()?);
    }
    let total = s.tree.root().alloc.max(1) as f64;
    writeln!(
        out,
        "{:<14} {:>10} {:>6} {:10} {:>10} {:>12}",
        "Extension", "On disk", "", "", "Size", "Files"
    )?;
    let n = if count == 0 { v.len() } else { count };
    for x in v.iter().take(n) {
        let p = x.alloc as f64 * 100.0 / total;
        let ext = if x.ext.is_empty() {
            "(none)".into()
        } else {
            format!(".{}", x.ext)
        };
        writeln!(
            out,
            "{ext:<14} {:>10} {p:5.1}% {} {:>10} {:>12}",
            view::size(x.alloc, c.units),
            bar(p, 10),
            view::size(x.size, c.units),
            view::count(x.files)
        )?;
    }
    if v.len() > n {
        writeln!(out, "... and {} more", v.len() - n)?;
    }
    writeln!(out, "\n{}", summary(&s, c.units))?;
    Ok(out.flush()?)
}

pub fn dups(
    c: &Ctx,
    paths: Vec<PathBuf>,
    by: DupBy,
    min_size: &str,
    count: usize,
    json: bool,
) -> Result<()> {
    let min = filter::size(min_size)?;
    let s = scan(c, paths)?;
    let v = view::duplicates(&s.tree, by, min, &|| false);
    let waste: u64 = v.iter().map(|d| d.waste).sum();
    let shown = &v[..if count == 0 {
        v.len()
    } else {
        count.min(v.len())
    }];
    let mut out = stdout();
    if json {
        let groups: Vec<Value> = shown
            .iter()
            .map(|d| {
                json!({
                    "size": s.tree.node(d.ids[0]).size,
                    "waste": d.waste,
                    "paths": d.ids.iter().map(|&i| s.tree.path(i)).collect::<Vec<_>>(),
                })
            })
            .collect();
        serde_json::to_writer_pretty(&mut out, &json!({ "waste": waste, "groups": groups }))?;
        writeln!(out)?;
        return Ok(out.flush()?);
    }
    for d in shown {
        writeln!(
            out,
            "{} wasted: {} copies of {}",
            view::size(d.waste, c.units),
            d.ids.len(),
            view::size(s.tree.node(d.ids[0]).size, c.units)
        )?;
        for &i in &d.ids {
            writeln!(out, "    {}", s.tree.path(i))?;
        }
    }
    let how = match by {
        DupBy::Name => "name and size; contents not compared",
        DupBy::Date => "name, size and date; contents not compared",
        DupBy::Content => "contents",
    };
    writeln!(
        out,
        "\n{} groups of repeated files waste {} (by {how})",
        view::count(v.len() as u64),
        view::size(waste, c.units)
    )?;
    Ok(out.flush()?)
}

pub fn find(
    c: &Ctx,
    paths: Vec<PathBuf>,
    query: &str,
    sort: Sort,
    count: usize,
    paths_only: bool,
    null: bool,
) -> Result<()> {
    let f = Filter::new(query)?;
    let s = scan(c, paths)?;
    let mut ids = f.select(&s.tree);
    sort.apply(&s.tree, &mut ids);
    if count > 0 {
        ids.truncate(count);
    }
    if paths_only {
        let mut out = stdout();
        for i in ids {
            // Exact bytes: these paths go to other programs.
            out.write_all(s.tree.os_path(i).as_os_str().as_encoded_bytes())?;
            out.write_all(if null { b"\0" } else { b"\n" })?;
        }
        return Ok(out.flush()?);
    }
    rows(c, &s.tree, &ids, false)
}

#[derive(clap::Args)]
pub struct ExportArgs {
    paths: Vec<PathBuf>,
    /// `-` writes to the standard output. A .tsv extension writes tabs.
    #[arg(short, long)]
    out: PathBuf,
    /// Only what matches (see `find`).
    #[arg(short, long, default_value = "")]
    filter: String,
    #[arg(long)]
    no_files: bool,
    #[arg(long, conflicts_with = "no_files")]
    no_folders: bool,
    /// By default, each folder comes before its contents, largest first.
    #[arg(long, value_enum)]
    sort: Option<Sort>,
    /// Folder levels to write; 0 has no limit.
    #[arg(long, default_value_t = 0)]
    max_depth: usize,
    /// Dates in UTC instead of local time.
    #[arg(long)]
    utc: bool,
    /// Add a column with the share of the parent folder.
    #[arg(long)]
    percent: bool,
}

pub fn export(c: &Ctx, a: ExportArgs) -> Result<()> {
    let o = Export {
        files: !a.no_files,
        folders: !a.no_folders,
        sort: a.sort,
        filter: Filter::new(&a.filter)?,
        max_depth: a.max_depth,
        tabs: a
            .out
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("tsv")),
        utc: a.utc,
        percent: a.percent,
    };
    let s = scan(c, a.paths)?;
    if a.out == Path::new("-") {
        let mut out = stdout();
        csv::export(&s.tree, ROOT, &o, &mut out)?;
        return Ok(out.flush()?);
    }
    let f = File::create(&a.out).with_context(|| format!("cannot write {}", a.out.display()))?;
    let mut out = BufWriter::with_capacity(1 << 20, f);
    let n = csv::export(&s.tree, ROOT, &o, &mut out)?;
    out.flush()?;
    eprintln!("{} items written; {}", view::count(n), summary(&s, c.units));
    Ok(())
}

pub fn treemap(
    c: &Ctx,
    paths: Vec<PathBuf>,
    out: &Path,
    (w, h): (u32, u32),
    logical: bool,
    gray: bool,
    free: bool,
) -> Result<()> {
    anyhow::ensure!(
        (16..=16384).contains(&w) && (16..=16384).contains(&h),
        "the image must be between 16 and 16384 pixels"
    );
    let paths = or_here(paths);
    let free = if free {
        volumes::of(&scan::absolute(&paths[0])).map_or(0, |v| v.free)
    } else {
        0
    };
    let s = scan(c, paths)?;
    let o = treemap::Options {
        allocated: !logical,
        free,
        ..Default::default()
    };
    let cells = treemap::layout(&s.tree, ROOT, w as f32, h as f32, &o);
    let colors = treemap::Colors::new(&view::types(&s.tree));
    let size = (w as usize, h as usize);
    let img = treemap::render(&s.tree, &cells, &colors, size, [16, 18, 22], gray);
    std::fs::write(out, treemap::png(&img, size.0, size.1)?)
        .with_context(|| format!("cannot write {}", out.display()))?;
    eprintln!("{}", summary(&s, c.units));
    Ok(())
}

pub fn drives(c: &Ctx, json: bool) -> Result<()> {
    let v = volumes::list();
    let mut out = stdout();
    if json {
        serde_json::to_writer_pretty(&mut out, &v)?;
        writeln!(out)?;
        return Ok(out.flush()?);
    }
    let width = v
        .iter()
        .map(|v| v.mount.to_string_lossy().chars().count())
        .max()
        .unwrap_or(5)
        .max(5);
    writeln!(
        out,
        "{:<width$}  {:<8} {:>10} {:>10} {:>10}  Used",
        "Drive", "Type", "Total", "Used", "Free"
    )?;
    for d in v {
        let p = d.used as f64 * 100.0 / d.total.max(1) as f64;
        writeln!(
            out,
            "{:<width$}  {:<8} {:>10} {:>10} {:>10}  {} {p:.0} %  {}",
            d.mount.to_string_lossy(),
            d.fs,
            view::size(d.total, c.units),
            view::size(d.used, c.units),
            view::size(d.free, c.units),
            bar(p, 15),
            d.label
        )?;
    }
    Ok(out.flush()?)
}

pub fn dump_mft(drive: &Path, out: &Path) -> Result<()> {
    let p = scan::absolute(drive);
    let (device, rotational) = match volumes::of(&p) {
        Some(v) if v.mount == p => (v.device, v.rotational),
        _ => (p, false),
    };
    let dev = scan::raw::Device::open(&device, rotational)?;
    let f = File::create_new(out).with_context(|| format!("cannot create {}", out.display()))?;
    let mut w = BufWriter::with_capacity(1 << 20, f);
    let n = scan::ntfs::dump(&dev, &mut w, &Progress::default())?;
    w.flush()?;
    eprintln!("{} written", view::size(n, Units::Binary));
    Ok(())
}
