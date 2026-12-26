//! What the front ends share: sorting, file types, duplicates and text for sizes.

use std::collections::HashMap;
use std::io::Read;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::tree::{Id, Tree, DELETED, HARDLINK, LINK};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sort {
    Name,
    Size,
    #[default]
    Allocated,
    Modified,
    Files,
    Folders,
    Path,
}

pub trait Order {
    /// Largest or newest first; names from A to Z.
    fn apply(self, t: &Tree, ids: &mut [Id]);
}

impl Order for Sort {
    fn apply(self, t: &Tree, ids: &mut [Id]) {
        let name = |i: Id| t.name(i).to_lowercase();
        match self {
            Sort::Name => ids.par_sort_by_cached_key(|&i| name(i)),
            Sort::Path => ids.par_sort_by_cached_key(|&i| t.path(i)),
            _ => {
                let key = |i: Id| {
                    let n = t.node(i);
                    match self {
                        Sort::Size => n.size as i64,
                        Sort::Modified => n.mtime,
                        Sort::Files => i64::from(n.files),
                        Sort::Folders => i64::from(n.folders),
                        _ => n.alloc as i64,
                    }
                };
                // Stable: equal items keep the tree order, largest first.
                ids.par_sort_by_key(|&i| std::cmp::Reverse(key(i)));
            }
        }
    }
}

/// The items of a folder, without the deleted ones.
pub fn children(t: &Tree, id: Id, sort: Sort, reverse: bool) -> Vec<Id> {
    let mut v: Vec<Id> = t
        .children(id)
        .filter(|&c| !t.node(c).has(DELETED))
        .collect();
    sort.apply(t, &mut v);
    if reverse {
        v.reverse();
    }
    v
}

/// The `n` largest files.
pub fn largest(t: &Tree, n: usize) -> Vec<Id> {
    let mut v: Vec<Id> = t
        .ids()
        .into_par_iter()
        .filter(|&i| {
            let x = t.node(i);
            !x.is_dir() && !x.has(DELETED | HARDLINK)
        })
        .collect();
    let key = |i: &Id| {
        let x = t.node(*i);
        (std::cmp::Reverse((x.alloc, x.size)), *i)
    };
    if v.len() > n && n > 0 {
        v.select_nth_unstable_by_key(n - 1, key);
        v.truncate(n);
    }
    v.sort_unstable_by_key(key);
    v
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct TypeStat {
    /// Lower case, without the dot; empty for files without extension.
    pub ext: String,
    pub files: u64,
    pub size: u64,
    pub alloc: u64,
}

/// The search that finds the files of a type.
pub fn type_query(ext: &str) -> String {
    match ext {
        "" => "=file *.".into(),
        "so" => "=file *.so|*.so.*".into(),
        e => format!("=file \"*.{e}\""),
    }
}

/// Totals per extension, largest first.
pub fn types(t: &Tree) -> Vec<TypeStat> {
    type Map = HashMap<Vec<u8>, (u64, u64, u64)>;
    let add = |m: &mut Map, k: &[u8], v: (u64, u64, u64)| {
        if let Some(s) = m.get_mut(k) {
            *s = (s.0 + v.0, s.1 + v.1, s.2 + v.2);
        } else {
            m.insert(k.to_vec(), v);
        }
    };
    let map = t
        .ids()
        .into_par_iter()
        .with_min_len(1 << 14)
        .fold(
            || (Map::new(), Vec::new()),
            |(mut m, mut key), i| {
                let n = t.node(i);
                if !n.is_dir() && !n.has(DELETED) {
                    key.clear();
                    key.extend_from_slice(t.extension_bytes(i).unwrap_or(b""));
                    key.make_ascii_lowercase();
                    add(&mut m, &key, (1, n.size, n.counted_alloc()));
                }
                (m, key)
            },
        )
        .map(|x| x.0)
        .reduce(Map::new, |mut a, b| {
            for (k, v) in b {
                add(&mut a, &k, v);
            }
            a
        });
    // Extensions that differ only in the case of other alphabets join here.
    let mut out: HashMap<String, TypeStat> = HashMap::new();
    for (k, (files, size, alloc)) in map {
        let ext = String::from_utf8_lossy(&k).to_lowercase();
        let s = out.entry(ext.clone()).or_default();
        s.ext = ext;
        s.files += files;
        s.size += size;
        s.alloc += alloc;
    }
    let mut v: Vec<TypeStat> = out.into_values().collect();
    v.sort_by(|a, b| (b.alloc, b.size, &a.ext).cmp(&(a.alloc, a.size, &b.ext)));
    v
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DupBy {
    /// Same name and size.
    Name,
    /// Same name, size and date.
    #[default]
    Date,
    /// Same contents, whatever the name. Reads the candidates.
    Content,
}

#[derive(Clone, Debug)]
pub struct Dup {
    pub ids: Vec<Id>,
    /// What deleting all the copies but one would free.
    pub waste: u64,
}

/// Groups of repeated files, the most wasteful first. Hard links are not copies.
pub fn duplicates(
    t: &Tree,
    by: DupBy,
    min_size: u64,
    stop: &(dyn Fn() -> bool + Sync),
) -> Vec<Dup> {
    let mut v: Vec<(u64, Id)> = t
        .ids()
        .into_par_iter()
        .filter(|&i| {
            let n = t.node(i);
            !n.is_dir() && !n.has(DELETED | HARDLINK | LINK) && n.size >= min_size.max(1)
        })
        .map(|i| (t.node(i).size, i))
        .collect();
    v.par_sort_unstable();
    let same: Vec<&[(u64, Id)]> = v
        .chunk_by(|a, b| a.0 == b.0)
        .filter(|g| g.len() > 1)
        .collect();
    let mut out: Vec<Dup> = same
        .into_par_iter()
        .flat_map_iter(|g| {
            let ids: Vec<Id> = g.iter().map(|x| x.1).collect();
            match by {
                DupBy::Name => split(ids, |i| Some(t.name(i).to_lowercase())),
                DupBy::Date => split(ids, |i| Some((t.name(i).to_lowercase(), t.node(i).mtime))),
                DupBy::Content => {
                    // Most files of equal size differ in the first block.
                    split(ids, |i| hash(t, i, 16 << 10, stop))
                        .into_iter()
                        .flat_map(|g| {
                            if t.node(g[0]).size <= 16 << 10 {
                                vec![g]
                            } else {
                                split(g, |i| hash(t, i, u64::MAX, stop))
                            }
                        })
                        .collect()
                }
            }
        })
        .map(|ids| {
            let total: u64 = ids.iter().map(|&i| t.node(i).alloc).sum();
            let keep = ids.iter().map(|&i| t.node(i).alloc).max().unwrap_or(0);
            Dup {
                waste: total - keep,
                ids,
            }
        })
        .collect();
    out.sort_by_key(|d| (std::cmp::Reverse(d.waste), d.ids[0]));
    out
}

fn split<K: std::hash::Hash + Eq>(ids: Vec<Id>, key: impl Fn(Id) -> Option<K>) -> Vec<Vec<Id>> {
    let mut m: HashMap<K, Vec<Id>> = HashMap::new();
    for i in ids {
        if let Some(k) = key(i) {
            m.entry(k).or_default().push(i);
        }
    }
    m.into_values().filter(|g| g.len() > 1).collect()
}

fn hash(t: &Tree, id: Id, limit: u64, stop: &(dyn Fn() -> bool + Sync)) -> Option<[u8; 32]> {
    let n = t.node(id);
    // Reading a file that lives in the cloud would download it.
    if n.attrs & crate::tree::attr::OFFLINE != 0 {
        return None;
    }
    let mut f = std::fs::File::open(t.os_path(id)).ok()?.take(limit);
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; (limit.min(1 << 20)) as usize];
    loop {
        if stop() {
            return None;
        }
        match f.read(&mut buf) {
            Ok(0) => return Some(*h.finalize().as_bytes()),
            Ok(k) => {
                h.update(&buf[..k]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

/// How sizes are written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Units {
    /// 1 KB = 1024 bytes, as Windows and WizTree.
    #[default]
    Binary,
    /// 1 kB = 1000 bytes, as macOS and disk makers.
    Decimal,
    Bytes,
}

pub fn size(v: u64, units: Units) -> String {
    let (base, names) = match units {
        Units::Bytes => return count(v),
        Units::Binary => (1024.0, ["KB", "MB", "GB", "TB", "PB"]),
        Units::Decimal => (1000.0, ["kB", "MB", "GB", "TB", "PB"]),
    };
    if (v as f64) < base {
        return format!("{v} B");
    }
    let mut x = v as f64 / base;
    let mut i = 0;
    while x >= 999.95 && i + 1 < names.len() {
        x /= base;
        i += 1;
    }
    format!("{x:.1} {}", names[i])
}

/// `1,234,567`
pub fn count(v: u64) -> String {
    let s = v.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{tests::sample, ROOT};

    #[test]
    fn sizes() {
        assert_eq!(size(1023, Units::Binary), "1023 B");
        assert_eq!(size(1536, Units::Binary), "1.5 KB");
        assert_eq!(size(1_048_575, Units::Binary), "1.0 MB");
        assert_eq!(size(1_500_000, Units::Decimal), "1.5 MB");
        assert_eq!(count(1_234_567), "1,234,567");
        assert_eq!(count(12), "12");
    }

    #[test]
    fn sorting_types_and_largest() {
        let t = sample();
        let names = |v: Vec<Id>| {
            v.iter()
                .map(|&i| t.name(i).into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(children(&t, ROOT, Sort::Name, false)),
            ["a", "b", "link.iso", "top"]
        );
        assert_eq!(names(children(&t, ROOT, Sort::Modified, true))[0], "b");
        assert_eq!(names(largest(&t, 2)), ["big.ISO", "x.txt"]);
        let ty = types(&t);
        assert_eq!(
            (ty[0].ext.as_str(), ty[0].files, ty[0].size, ty[0].alloc),
            ("iso", 2, 200, 128)
        );
        assert_eq!(ty.iter().map(|x| x.alloc).sum::<u64>(), t.root().alloc);
    }

    #[test]
    fn finds_copies() {
        use std::fs;
        let dir = std::env::temp_dir().join(format!("spacegrove-dup-{}", std::process::id()));
        fs::create_dir_all(dir.join("b")).unwrap();
        let mut data = vec![7u8; 40_000];
        fs::write(dir.join("one"), &data).unwrap();
        fs::write(dir.join("b/two"), &data).unwrap();
        fs::write(dir.join("b/one"), &data).unwrap();
        // Same size and first block, different end.
        data[39_999] = 8;
        fs::write(dir.join("three"), &data).unwrap();
        let s = crate::scan::scan(
            std::slice::from_ref(&dir),
            &Default::default(),
            &Default::default(),
        )
        .unwrap();
        let go = |by| duplicates(&s.tree, by, 0, &|| false);
        assert_eq!(go(DupBy::Name)[0].ids.len(), 2);
        let c = go(DupBy::Content);
        assert_eq!((c.len(), c[0].ids.len()), (1, 3));
        assert_eq!(c[0].waste, 2 * s.tree.node(c[0].ids[0]).alloc);
        fs::remove_dir_all(&dir).unwrap();
    }
}
