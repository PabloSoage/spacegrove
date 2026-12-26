//! CSV and TSV, with the columns of WizTree's export, so the files work in both directions.
//!
//! `File Name,Size,Allocated,Modified,Attributes,Files,Folders`: folders end in a separator and
//! carry totals; an allocated size with a leading zero is one more name of a counted file.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;

use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};

use crate::filter::Filter;
use crate::tree::{attr, Builder, Id, Tree, DELETED, DIR, HARDLINK, LINK, NONE, NO_TIME, ROOT};
use crate::view::{Order, Sort};

pub struct Export {
    pub files: bool,
    pub folders: bool,
    /// `None` keeps the tree order: each folder before its contents, largest first.
    pub sort: Option<Sort>,
    pub filter: Filter,
    /// 0 has no limit.
    pub max_depth: usize,
    pub tabs: bool,
    pub utc: bool,
    pub percent: bool,
}

impl Default for Export {
    fn default() -> Self {
        Export {
            files: true,
            folders: true,
            sort: None,
            filter: Filter::default(),
            max_depth: 0,
            tabs: false,
            utc: false,
            percent: false,
        }
    }
}

pub fn date(t: i64, utc: bool) -> String {
    let Some(t) = (t != NO_TIME)
        .then(|| DateTime::<Utc>::from_timestamp(t, 0))
        .flatten()
    else {
        return String::new();
    };
    const F: &str = "%Y/%m/%d %H:%M:%S";
    if utc {
        t.format(F).to_string()
    } else {
        t.with_timezone(&Local).format(F).to_string()
    }
}

/// Depth-first ids below `id`, itself included, down to `max_depth` levels (0: all).
fn walk(t: &Tree, id: Id, max_depth: usize) -> Vec<Id> {
    let mut out = Vec::new();
    let mut stack = vec![(id, 0)];
    while let Some((i, d)) = stack.pop() {
        if t.node(i).has(DELETED) {
            continue;
        }
        if !t.is_group(i) {
            out.push(i);
        }
        if max_depth == 0 || d < max_depth {
            stack.extend(t.children(i).rev().map(|c| (c, d + 1)));
        }
    }
    out
}

pub fn export(t: &Tree, id: Id, o: &Export, out: &mut dyn Write) -> io::Result<u64> {
    let sep = if o.tabs { '\t' } else { ',' };
    let mut ids = walk(t, id, o.max_depth);
    ids.retain(|&i| {
        let n = t.node(i);
        (if n.is_dir() { o.folders } else { o.files })
            && (o.filter.is_empty() || o.filter.matches(t, i))
    });
    if let Some(s) = o.sort {
        s.apply(t, &mut ids);
    }
    let mut head = [
        "File Name",
        "Size",
        "Allocated",
        "Modified",
        "Attributes",
        "Files",
        "Folders",
    ]
    .join(&sep.to_string());
    if o.percent {
        head.push(sep);
        head.push_str("Percent of Parent");
    }
    writeln!(out, "{head}")?;
    let count = ids.len() as u64;
    for i in ids {
        let n = t.node(i);
        let mut path = t.path(i);
        if n.is_dir() && !path.ends_with(t.sep) {
            path.push(t.sep);
        }
        let zero = if n.has(HARDLINK) { "0" } else { "" };
        write!(
            out,
            "\"{}\"{sep}{}{sep}{zero}{}{sep}{}{sep}{}{sep}{}{sep}{}",
            path.replace('"', "\"\""),
            n.size,
            n.alloc,
            date(n.mtime, o.utc),
            n.attrs,
            n.files,
            n.folders,
        )?;
        if o.percent {
            write!(out, "{sep}{:.2}", percent(t, i))?;
        }
        writeln!(out)?;
    }
    Ok(count)
}

/// Share of the parent's allocated size.
pub fn percent(t: &Tree, id: Id) -> f64 {
    let n = t.node(id);
    match t.get(n.parent) {
        Some(p) if p.alloc > 0 => n.counted_alloc() as f64 * 100.0 / p.alloc as f64,
        Some(_) => 0.0,
        None => 100.0,
    }
}

struct Row {
    path: String,
    size: u64,
    alloc: u64,
    link: bool,
    mtime: i64,
    attrs: u32,
}

/// Splits CSV text into records. Quoted fields may contain separators, quotes and new lines.
fn records(text: &str, mut f: impl FnMut(usize, &[String])) {
    let mut fields: Vec<String> = vec![String::new()];
    let mut quoted = false;
    let (mut line, mut from) = (1, 1);
    let mut chars = text.chars().peekable();
    // The separator is the first one seen outside quotes.
    let mut sep = None;
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                fields.last_mut().unwrap().push('"');
            }
            '"' => quoted = !quoted,
            '\n' if !quoted => {
                line += 1;
                f(from, &fields);
                from = line;
                fields.clear();
                fields.push(String::new());
            }
            '\r' if !quoted => {}
            ',' | '\t' if !quoted && *sep.get_or_insert(c) == c => fields.push(String::new()),
            c => {
                line += usize::from(c == '\n');
                fields.last_mut().unwrap().push(c);
            }
        }
    }
    if fields.len() > 1 {
        f(from, &fields);
    }
}

fn parse_date(s: &str) -> i64 {
    NaiveDateTime::parse_from_str(s, "%Y/%m/%d %H:%M:%S")
        .ok()
        .and_then(|t| Local.from_local_datetime(&t).earliest())
        .map_or(NO_TIME, |t| t.timestamp())
}

/// Reads an export of SpaceGrove or WizTree (any language: columns go by position).
pub fn import(path: &Path) -> Result<Tree> {
    let text = std::fs::read(path)?;
    parse(&String::from_utf8_lossy(&text))
}

pub fn parse(text: &str) -> Result<Tree> {
    let text = text.trim_start_matches('\u{feff}');
    let mut rows: Vec<Row> = Vec::new();
    records(text, |_, f| {
        // Titles and headers have no number in the second column.
        let (Some(size), Some(alloc)) = (
            f.get(1).and_then(|s| s.parse::<u64>().ok()),
            f.get(2).filter(|s| !s.is_empty()),
        ) else {
            return;
        };
        let Ok(bytes) = alloc.parse::<u64>() else {
            return;
        };
        rows.push(Row {
            path: f[0].clone(),
            size,
            alloc: bytes,
            link: alloc.len() > 1 && alloc.starts_with('0'),
            mtime: f.get(3).map_or(NO_TIME, |s| parse_date(s)),
            attrs: f.get(4).and_then(|s| s.parse().ok()).unwrap_or(0),
        });
    });
    ensure!(!rows.is_empty(), "no file list in this file");
    let sep = if rows[0].path.starts_with('/') {
        '/'
    } else {
        '\\'
    };

    // Entry 0 groups the top folders; it goes away when there is only one.
    let mut b = Builder::default();
    b.push(NONE, b"", DIR, attr::DIRECTORY, (0, 0, NO_TIME));
    let mut folders: HashMap<&str, u32> = HashMap::new();
    for r in rows.iter().filter(|r| r.path.ends_with(sep)) {
        let flags = DIR
            | if r.attrs & attr::REPARSE != 0 {
                LINK
            } else {
                0
            };
        let e = b.push(NONE, b"", flags, r.attrs, (r.size, r.alloc, r.mtime));
        folders.insert(&r.path, e);
    }
    let mut has_items = vec![false; b.entries.len()];
    has_items[0] = true;
    let folder_of = |p: &str| -> Option<usize> {
        let p = p.strip_suffix(sep).unwrap_or(p);
        p.rfind(sep).map(|i| i + 1)
    };
    let mut tops = 0;
    for r in &rows {
        let cut = folder_of(&r.path).filter(|&c| c < r.path.len());
        let parent = cut.and_then(|c| folders.get(&r.path[..c])).copied();
        let name = match (parent, cut) {
            (Some(_), Some(c)) => r.path[c..].trim_end_matches(sep),
            _ => {
                tops += 1;
                // `C:\` and `/` keep their separator; other top folders do not need it.
                let short = r.path.trim_end_matches(sep);
                if short.is_empty() || short.ends_with(':') {
                    &r.path
                } else {
                    short
                }
            }
        };
        let parent = parent.unwrap_or(0);
        if let Some(h) = has_items.get_mut(parent as usize) {
            *h = true;
        }
        if r.path.ends_with(sep) {
            let e = folders[r.path.as_str()] as usize;
            let (off, len) = b.push_name(name.as_bytes());
            let e = &mut b.entries[e];
            (e.parent, e.name_off, e.name_len) = (parent, off, len);
        } else {
            let mut flags = if r.link { HARDLINK } else { 0 };
            if r.attrs & attr::REPARSE != 0 {
                flags |= LINK;
            }
            b.push(
                parent,
                name.as_bytes(),
                flags,
                r.attrs,
                (r.size, r.alloc, r.mtime),
            );
        }
    }
    // Totals are added up again from the files. A folder without rows below (an export with a
    // depth limit) keeps the total it came with.
    for (e, items) in b.entries.iter_mut().zip(&has_items) {
        if *items {
            (e.size, e.alloc) = (0, 0);
        }
    }
    let t = b.finish(sep);
    if tops == 1 {
        let top = t.children(ROOT).next().context("empty list")?;
        if t.node(top).is_dir() {
            return Ok(t.subtree(top));
        }
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::sample;

    fn dump(t: &Tree, o: &Export) -> String {
        let mut v = Vec::new();
        export(t, ROOT, o, &mut v).unwrap();
        String::from_utf8(v).unwrap()
    }

    #[test]
    fn round_trip() {
        let t = sample();
        for tabs in [false, true] {
            let o = Export {
                tabs,
                ..Default::default()
            };
            let text = dump(&t, &o);
            assert!(
                text.contains("0128"),
                "hard links have a leading zero:\n{text}"
            );
            let u = parse(&text).unwrap();
            assert_eq!(dump(&u, &o), text);
            assert_eq!(u.path(ROOT), "/r");
        }
    }

    #[test]
    fn depth_limit_keeps_totals() {
        let o = Export {
            max_depth: 1,
            ..Default::default()
        };
        let u = parse(&dump(&sample(), &o)).unwrap();
        assert_eq!((u.len(), u.root().size, u.root().alloc), (5, 290, 240));
    }

    #[test]
    fn reads_wiztree() {
        let text = "Generado por WizTree 4.34 (sin, donar)\r\n\
            Nombre del archivo,Tamaño,Asignado,Modificado,Atributos,Archivos,Carpetas,DRIVECAPACITY\r\n\
            \"C:\\\",30,4096,2026/12/26 17:58:25,0,2,1,1999\r\n\
            \"C:\\a, \"\"b\"\".txt\",10,4096,2026/12/26 17:58:25,2080,0,0\r\n\
            \"C:\\d\\\",20,0,2026/12/26 17:58:25,16,1,0\r\n\
            \"C:\\d\\l\",20,04096,,32,0,0\r\n";
        let t = parse(text).unwrap();
        assert_eq!((t.root().size, t.root().alloc, t.len()), (30, 4096, 4));
        assert_eq!(t.path(ROOT), "C:\\");
        assert!(t.find("C:\\a, \"b\".txt").is_some());
        assert!(t.node(t.find("c:\\D\\l").unwrap()).has(HARDLINK));
        assert!(parse("hello\nworld\n").is_err());
    }
}
