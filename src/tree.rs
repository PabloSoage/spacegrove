//! The scanned tree, in one flat array.
//!
//! Every node is 56 bytes plus its name, so ten million files take about 900 MB. The children of
//! a folder are contiguous and sorted by allocated size, largest first: listing a folder is a
//! slice, and the biggest item is always the first one.

use std::ffi::OsString;
use std::path::PathBuf;

use rayon::prelude::*;

pub type Id = u32;
pub const ROOT: Id = 0;
pub const NONE: Id = u32::MAX;
/// `mtime` of a node whose date is unknown.
pub const NO_TIME: i64 = i64::MIN;

pub const DIR: u16 = 1;
/// One more name of a file already counted: its allocated size is not added to the folders.
pub const HARDLINK: u16 = 2;
/// Symbolic link, junction or mount point. Never followed.
pub const LINK: u16 = 4;
/// The folder could not be read (permissions, I/O error).
pub const UNREADABLE: u16 = 8;
/// Removed since the scan.
pub const DELETED: u16 = 16;
/// Another file system is mounted here; it was not entered.
pub const MOUNT: u16 = 32;
/// Part of its blocks belong to another file too (snapshot, reflink copy) and are counted there.
pub const SHARED: u16 = 64;

/// Windows attribute bits, also used for the CSV export on every system.
pub mod attr {
    pub const READONLY: u32 = 0x1;
    pub const HIDDEN: u32 = 0x2;
    pub const SYSTEM: u32 = 0x4;
    pub const DIRECTORY: u32 = 0x10;
    pub const ARCHIVE: u32 = 0x20;
    pub const SPARSE: u32 = 0x200;
    pub const REPARSE: u32 = 0x400;
    pub const COMPRESSED: u32 = 0x800;
    pub const OFFLINE: u32 = 0x1000;
    pub const ENCRYPTED: u32 = 0x4000;
    /// The bits that are kept; the rest say nothing useful here.
    pub const KEEP: u32 = 0x7E37;

    pub fn letters(a: u32) -> String {
        [
            (READONLY, 'R'),
            (HIDDEN, 'H'),
            (SYSTEM, 'S'),
            (ARCHIVE, 'A'),
            (COMPRESSED, 'C'),
            (SPARSE, 'P'),
            (ENCRYPTED, 'E'),
            (REPARSE, 'L'),
            (OFFLINE, 'O'),
        ]
        .iter()
        .filter(|(bit, _)| a & bit != 0)
        .map(|(_, c)| *c)
        .collect()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Node {
    /// Logical size; for a folder, of everything inside.
    pub size: u64,
    /// Space taken on disk; for a folder, of everything inside.
    pub alloc: u64,
    /// Unix seconds. For a folder, the newest date of itself and its contents.
    pub mtime: i64,
    pub parent: Id,
    first: u32,
    count: u32,
    /// Files and folders inside, at any depth.
    pub files: u32,
    pub folders: u32,
    name_off: u32,
    name_len: u16,
    pub flags: u16,
    pub attrs: u32,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.flags & DIR != 0
    }
    pub fn has(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }
    /// What the node adds to its folders.
    pub fn counted_alloc(&self) -> u64 {
        if self.has(HARDLINK) {
            0
        } else {
            self.alloc
        }
    }
}

/// Totals that are not files, from the readers that know them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Extra {
    /// Directory indexes and other file system metadata.
    pub metadata: u64,
    /// Entries whose folder no longer exists.
    pub orphans: u64,
    /// Folders that could not be read.
    pub unreadable: u64,
}

#[derive(Default)]
pub struct Tree {
    nodes: Vec<Node>,
    names: Vec<u8>,
    pub extra: Extra,
    /// The separator used to print paths: `\` or `/`.
    pub sep: char,
}

/// A file or folder found by a scanner, before the tree is laid out.
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    /// Index of the parent in the entry list; `NONE` for the root.
    pub parent: u32,
    pub name_off: u32,
    pub name_len: u16,
    pub flags: u16,
    pub attrs: u32,
    pub size: u64,
    pub alloc: u64,
    pub mtime: i64,
}

#[derive(Default)]
pub struct Builder {
    pub entries: Vec<Entry>,
    pub names: Vec<u8>,
    pub extra: Extra,
}

impl Builder {
    pub fn push_name(&mut self, name: &[u8]) -> (u32, u16) {
        let len = name.len().min(u16::MAX as usize);
        let off = self.names.len() as u32;
        self.names.extend_from_slice(&name[..len]);
        (off, len as u16)
    }

    pub fn push(
        &mut self,
        parent: u32,
        name: &[u8],
        flags: u16,
        attrs: u32,
        (size, alloc, mtime): (u64, u64, i64),
    ) -> u32 {
        let (name_off, name_len) = self.push_name(name);
        self.entries.push(Entry {
            parent,
            name_off,
            name_len,
            flags,
            attrs,
            size,
            alloc,
            mtime,
        });
        self.entries.len() as u32 - 1
    }

    /// Given the names of each file, counts the one with the lowest path. Any would do, but it
    /// must not depend on the reader or on which thread was faster.
    pub fn count_once<G: Iterator<Item = u32> + Clone>(&mut self, files: impl Iterator<Item = G>) {
        let mut again = Vec::new();
        let path = |i: u32| {
            let mut parts = Vec::new();
            let mut at = i;
            // Damaged tables may have loops.
            while let Some(e) = self.entries.get(at as usize).filter(|_| parts.len() < 4096) {
                parts.push(&self.names[e.name_off as usize..][..e.name_len as usize]);
                at = e.parent;
            }
            parts.reverse();
            parts.join(&0u8)
        };
        for f in files {
            if f.clone().nth(1).is_some() {
                let keep = f.clone().min_by_key(|&i| path(i));
                again.extend(f.map(|i| (i, Some(i) != keep)));
            }
        }
        for (i, again) in again {
            let e = &mut self.entries[i as usize];
            e.flags = e.flags & !HARDLINK | if again { HARDLINK } else { 0 };
        }
    }

    /// Lays the tree out: totals from the leaves up, children sorted and contiguous. Entry 0 must
    /// be the root; entries that do not hang from it are dropped and counted as orphans.
    pub fn finish(self, sep: char) -> Tree {
        let Builder {
            mut entries,
            names,
            mut extra,
        } = self;
        assert!(!entries.is_empty(), "a tree needs a root");
        assert!(names.len() <= u32::MAX as usize, "more than 4 GB of names");
        let n = entries.len();
        entries[0].parent = NONE;
        entries[0].flags |= DIR;

        // Children of each entry, by counting sort.
        let mut start = vec![0u32; n + 1];
        for e in &entries[1..] {
            if (e.parent as usize) < n {
                start[e.parent as usize + 1] += 1;
            }
        }
        for i in 0..n {
            start[i + 1] += start[i];
        }
        let mut kids = vec![0u32; start[n] as usize];
        let mut fill = start.clone();
        for (i, e) in entries.iter().enumerate().skip(1) {
            if (e.parent as usize) < n {
                let slot = &mut fill[e.parent as usize];
                kids[*slot as usize] = i as u32;
                *slot += 1;
            }
        }
        drop(fill);

        // Breadth-first order: a folder always comes before its contents.
        let mut order: Vec<u32> = Vec::with_capacity(n);
        order.push(0);
        let mut at = 0;
        while at < order.len() {
            let e = order[at] as usize;
            order.extend_from_slice(&kids[start[e] as usize..start[e + 1] as usize]);
            at += 1;
        }
        extra.orphans += (n - order.len()) as u64;

        // Totals, from the last entry to the first.
        let mut counts = vec![(0u32, 0u32); n];
        for &i in order.iter().skip(1).rev() {
            let e = entries[i as usize];
            let (files, folders) = counts[i as usize];
            let p = e.parent as usize;
            let parent = &mut entries[p];
            parent.size = parent.size.saturating_add(e.size);
            if e.flags & HARDLINK == 0 {
                parent.alloc = parent.alloc.saturating_add(e.alloc);
            }
            parent.mtime = parent.mtime.max(e.mtime);
            let dir = u32::from(e.flags & DIR != 0);
            counts[p].0 += files + (1 - dir);
            counts[p].1 += folders + dir;
        }

        // Largest first; the name breaks ties, so the result does not depend on the scan order.
        let name = |e: &Entry| &names[e.name_off as usize..][..e.name_len as usize];
        let mut slices: Vec<&mut [u32]> = Vec::with_capacity(n / 8 + 1);
        let mut rest = &mut kids[..];
        for i in 0..n {
            let (head, tail) = rest.split_at_mut((start[i + 1] - start[i]) as usize);
            rest = tail;
            if head.len() > 1 {
                slices.push(head);
            }
        }
        slices.par_iter_mut().with_min_len(64).for_each(|s| {
            s.sort_unstable_by(|&a, &b| {
                let (a, b) = (&entries[a as usize], &entries[b as usize]);
                (b.alloc, b.size)
                    .cmp(&(a.alloc, a.size))
                    .then_with(|| name(a).cmp(name(b)))
            })
        });

        // Final positions: breadth-first again, now over sorted children.
        order.clear();
        order.push(0);
        let mut nodes: Vec<Node> = Vec::with_capacity(n);
        let mut parents: Vec<u32> = Vec::with_capacity(n);
        parents.push(NONE);
        let mut at = 0;
        while at < order.len() {
            let i = order[at] as usize;
            let e = &entries[i];
            let list = &kids[start[i] as usize..start[i + 1] as usize];
            nodes.push(Node {
                size: e.size,
                alloc: e.alloc,
                mtime: e.mtime,
                parent: parents[at],
                first: order.len() as u32,
                count: list.len() as u32,
                files: counts[i].0,
                folders: counts[i].1,
                name_off: e.name_off,
                name_len: e.name_len,
                flags: e.flags,
                attrs: e.attrs,
            });
            order.extend_from_slice(list);
            parents.resize(order.len(), at as u32);
            at += 1;
        }
        Tree {
            nodes,
            names,
            extra,
            sep,
        }
    }
}

impl Tree {
    pub fn len(&self) -> usize {
        self.nodes.len()
    }
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
    pub fn node(&self, id: Id) -> &Node {
        &self.nodes[id as usize]
    }
    pub fn get(&self, id: Id) -> Option<&Node> {
        self.nodes.get(id as usize)
    }
    pub fn root(&self) -> &Node {
        &self.nodes[0]
    }
    pub fn ids(&self) -> std::ops::Range<Id> {
        0..self.nodes.len() as Id
    }
    pub fn children(&self, id: Id) -> std::ops::Range<Id> {
        let n = self.node(id);
        n.first..n.first + n.count
    }

    /// The name as stored: raw bytes on Unix, WTF-8 on Windows.
    pub fn name_bytes(&self, id: Id) -> &[u8] {
        let n = self.node(id);
        &self.names[n.name_off as usize..][..n.name_len as usize]
    }
    pub fn name(&self, id: Id) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(self.name_bytes(id))
    }

    /// Whether the node only groups several scanned folders.
    pub fn is_group(&self, id: Id) -> bool {
        id == ROOT && self.node(id).name_len == 0
    }

    fn path_bytes(&self, id: Id) -> Vec<u8> {
        let mut chain = Vec::new();
        let mut at = id;
        while at != NONE && !self.is_group(at) {
            chain.push(at);
            at = self.node(at).parent;
        }
        let mut out = Vec::with_capacity(chain.len() * 16);
        for (i, id) in chain.iter().rev().enumerate() {
            if i > 0 && out.last() != Some(&(self.sep as u8)) {
                out.push(self.sep as u8);
            }
            out.extend_from_slice(self.name_bytes(*id));
        }
        out
    }

    /// Full path, for people.
    pub fn path(&self, id: Id) -> String {
        String::from_utf8_lossy(&self.path_bytes(id)).into_owned()
    }

    /// Full path, for the system: exact even when the name is not valid Unicode.
    pub fn os_path(&self, id: Id) -> PathBuf {
        PathBuf::from(os_string(&self.path_bytes(id)))
    }

    /// Whether `id` is `folder` or something below it.
    pub fn is_inside(&self, id: Id, folder: Id) -> bool {
        let mut at = id;
        while at != NONE {
            if at == folder {
                return true;
            }
            at = self.node(at).parent;
        }
        false
    }

    /// The node of a full path, as printed by [`Tree::path`]. Case matters only on Unix.
    pub fn find(&self, path: &str) -> Option<Id> {
        let fold = self.sep == '\\';
        let eq = |a: &str, b: &str| {
            if fold {
                a.to_lowercase() == b.to_lowercase()
            } else {
                a == b
            }
        };
        let path = if fold {
            path.replace('/', "\\")
        } else {
            path.to_string()
        };
        let tops: Vec<Id> = if self.is_group(ROOT) {
            self.children(ROOT).collect()
        } else {
            vec![ROOT]
        };
        for top in tops {
            let base = self.name(top).into_owned();
            let base = base.trim_end_matches(self.sep);
            let Some(head) = path.get(..base.len()) else {
                continue;
            };
            let rest = &path[base.len()..];
            if !eq(head, base) || !(rest.is_empty() || rest.starts_with(self.sep)) {
                continue;
            }
            let mut at = Some(top);
            for part in rest.split(self.sep).filter(|p| !p.is_empty()) {
                at = at.and_then(|a| self.children(a).find(|&c| eq(&self.name(c), part)));
            }
            if at.is_some() {
                return at;
            }
        }
        None
    }

    /// The extension in lower case, empty when there is none.
    pub fn extension(&self, id: Id) -> String {
        match self.extension_bytes(id) {
            Some(e) => String::from_utf8_lossy(e).to_lowercase(),
            None => String::new(),
        }
    }
    pub fn extension_bytes(&self, id: Id) -> Option<&[u8]> {
        let mut name = self.name_bytes(id);
        // `libfoo.so.1.2` is a `so`, not a `2`.
        let mut base = name;
        while let Some(at) = base.iter().rposition(|&b| b == b'.') {
            if at + 1 == base.len() || !base[at + 1..].iter().all(u8::is_ascii_digit) {
                break;
            }
            base = &base[..at];
        }
        if base.ends_with(b".so") {
            name = base;
        }
        let dot = name.iter().rposition(|&b| b == b'.')?;
        // `.bashrc` has no extension; neither does `name.`.
        if dot == 0 || dot + 1 == name.len() || name.len() - dot > 32 {
            return None;
        }
        Some(&name[dot + 1..])
    }

    /// Marks a node as deleted and takes its size from the folders above.
    pub fn remove(&mut self, id: Id) {
        let n = *self.node(id);
        if n.has(DELETED) || id == ROOT {
            return;
        }
        let (files, folders) = if n.is_dir() {
            (n.files, n.folders + 1)
        } else {
            (1, 0)
        };
        let mut at = n.parent;
        while at != NONE {
            let p = &mut self.nodes[at as usize];
            p.size = p.size.saturating_sub(n.size);
            p.alloc = p.alloc.saturating_sub(n.counted_alloc());
            p.files = p.files.saturating_sub(files);
            p.folders = p.folders.saturating_sub(folders);
            at = p.parent;
        }
        let mut stack = vec![id];
        while let Some(i) = stack.pop() {
            self.nodes[i as usize].flags |= DELETED;
            stack.extend(self.children(i));
        }
    }

    /// Copies `from`'s subtree at `id` under `parent` (`NONE` makes it the root), leaving out
    /// `skip`. Returns the entry that `skip` would have hung from.
    fn copy_into(&self, b: &mut Builder, id: Id, parent: u32, skip: Id) -> Option<u32> {
        let mut hole = None;
        let mut stack = vec![(id, parent)];
        while let Some((i, p)) = stack.pop() {
            if i == skip {
                hole = Some(p);
                continue;
            }
            let n = self.node(i);
            if n.has(DELETED) {
                continue;
            }
            let mut sizes = (n.size, n.alloc, n.mtime);
            if n.is_dir() {
                // Totals are computed again from the contents. What the contents do not explain
                // (a folder cut by a depth limit) stays with the folder.
                for c in self.children(i).map(|c| self.node(c)) {
                    if !c.has(DELETED) {
                        sizes.0 = sizes.0.saturating_sub(c.size);
                        sizes.1 = sizes.1.saturating_sub(c.counted_alloc());
                    }
                }
                if n.count > 0 {
                    sizes.2 = NO_TIME;
                }
            }
            let new = b.push(p, self.name_bytes(i), n.flags, n.attrs, sizes);
            stack.extend(self.children(i).map(|c| (c, new)));
        }
        hole
    }

    /// The tree with the folder `id` replaced by a newer scan of it.
    pub fn replace(&self, id: Id, new: &Tree) -> Tree {
        if id == ROOT {
            let mut b = Builder::default();
            new.copy_into(&mut b, ROOT, NONE, NONE);
            b.extra = new.extra;
            return b.finish(self.sep);
        }
        let mut b = Builder {
            extra: self.extra,
            ..Default::default()
        };
        let hole = self.copy_into(&mut b, ROOT, NONE, id);
        if let Some(parent) = hole {
            let at = b.entries.len();
            new.copy_into(&mut b, ROOT, parent, NONE);
            // The new scan's root is named by its full path; keep the short name.
            let (off, len) = b.push_name(self.name_bytes(id));
            b.entries[at].name_off = off;
            b.entries[at].name_len = len;
        }
        b.finish(self.sep)
    }

    /// The folder `id` as a tree of its own, named by its full path.
    pub fn subtree(&self, id: Id) -> Tree {
        let mut b = Builder::default();
        self.copy_into(&mut b, id, NONE, NONE);
        let (off, len) = b.push_name(&self.path_bytes(id));
        b.entries[0].name_off = off;
        b.entries[0].name_len = len;
        b.finish(self.sep)
    }

    /// Several scans under one nameless root.
    pub fn group(trees: Vec<Tree>) -> Tree {
        let sep = trees.first().map_or('/', |t| t.sep);
        let mut b = Builder::default();
        b.push(NONE, b"", DIR, attr::DIRECTORY, (0, 0, NO_TIME));
        for t in &trees {
            t.copy_into(&mut b, ROOT, 0, NONE);
            b.extra.metadata += t.extra.metadata;
            b.extra.orphans += t.extra.orphans;
            b.extra.unreadable += t.extra.unreadable;
        }
        b.finish(sep)
    }
}

#[cfg(unix)]
pub fn os_string(b: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(b.to_vec())
}

#[cfg(windows)]
pub fn os_string(b: &[u8]) -> OsString {
    use std::os::windows::ffi::OsStringExt;
    OsString::from_wide(&wtf8_to_wide(b))
}

/// Appends UTF-16 as WTF-8: like UTF-8, but unpaired surrogates, which NTFS allows, survive.
pub fn push_wtf8(out: &mut Vec<u8>, wide: impl Iterator<Item = u16>) {
    for c in char::decode_utf16(wide) {
        match c {
            Ok(c) if (c as u32) < 0x80 => out.push(c as u8),
            Ok(c) => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            Err(e) => {
                let s = e.unpaired_surrogate();
                out.extend_from_slice(&[
                    0xED,
                    0x80 | ((s >> 6) & 0x3F) as u8,
                    0x80 | (s & 0x3F) as u8,
                ]);
            }
        }
    }
}

pub fn wtf8_to_wide(mut b: &[u8]) -> Vec<u16> {
    let mut out = Vec::with_capacity(b.len());
    while !b.is_empty() {
        match std::str::from_utf8(b) {
            Ok(s) => {
                out.extend(s.encode_utf16());
                break;
            }
            Err(e) => {
                let (good, bad) = b.split_at(e.valid_up_to());
                out.extend(std::str::from_utf8(good).unwrap_or("").encode_utf16());
                if bad.len() >= 3 && bad[0] == 0xED && bad[1] & 0xE0 == 0xA0 {
                    out.push(0xD000 | (u16::from(bad[1] & 0x3F) << 6) | u16::from(bad[2] & 0x3F));
                    b = &bad[3..];
                } else {
                    out.push(0xFFFD);
                    b = &bad[1..];
                }
            }
        }
    }
    out
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// root/ (a/ (big 100, small 10), b/ (c/ (x 50)), top 30, link 100 hard link)
    pub fn sample() -> Tree {
        let mut b = Builder::default();
        let r = b.push(NONE, b"/r", DIR, 16, (0, 0, 5));
        // A child before its parent on purpose: readers give no order.
        let a = 2;
        b.push(a, b"big.ISO", 0, 32, (100, 128, 10));
        assert_eq!(b.push(r, b"a", DIR, 16, (0, 0, 1)), a);
        b.push(a, b"small.txt", 0, 32, (10, 16, 99));
        let bb = b.push(r, b"b", DIR, 16, (0, 0, 1));
        let c = b.push(bb, b"c", DIR, 16, (0, 0, 1));
        b.push(c, b"x.txt", 0, 32, (50, 64, 3));
        b.push(r, b"top", 0, 32, (30, 32, 4));
        b.push(r, b"link.iso", HARDLINK, 32, (100, 128, 10));
        b.push(77, b"orphan", 0, 32, (1, 1, 1));
        b.finish('/')
    }

    #[test]
    fn totals_and_order() {
        let t = sample();
        let r = t.root();
        assert_eq!((r.size, r.alloc), (290, 240));
        assert_eq!((r.files, r.folders, r.mtime), (5, 3, 99));
        assert_eq!(t.extra.orphans, 1);
        let names: Vec<_> = t.children(ROOT).map(|i| t.name(i).into_owned()).collect();
        assert_eq!(names, ["a", "link.iso", "b", "top"]);
        let x = t.find("/r/b/c/x.txt").unwrap();
        assert_eq!(t.path(x), "/r/b/c/x.txt");
        assert!(t.find("/r/b/nope").is_none());
        assert!(t.find("/rr").is_none());
        assert_eq!(t.extension(t.find("/r/a/big.ISO").unwrap()), "iso");
    }

    #[test]
    fn extensions() {
        for (name, ext) in [
            ("a.TXT", "txt"),
            ("libz.so", "so"),
            ("libz.so.1.3.1", "so"),
            ("python3.13", "13"),
            (".bashrc", ""),
            ("name.", ""),
            ("noext", ""),
        ] {
            let mut b = Builder::default();
            let r = b.push(NONE, b"/", DIR, 0, (0, 0, 0));
            b.push(r, name.as_bytes(), 0, 0, (1, 1, 1));
            assert_eq!(b.finish('/').extension(1), ext, "{name}");
        }
    }

    #[test]
    fn remove_and_replace() {
        let mut t = sample();
        let a = t.find("/r/a").unwrap();
        t.remove(a);
        t.remove(a);
        let r = t.root();
        assert_eq!((r.size, r.alloc, r.files, r.folders), (180, 96, 3, 2));

        let t = sample();
        let c = t.find("/r/b/c").unwrap();
        let mut b = Builder::default();
        b.push(NONE, b"/r/b/c", DIR, 16, (0, 0, 1));
        b.push(0, b"y", 0, 32, (7, 8, 200));
        let t2 = t.replace(c, &b.finish('/'));
        assert_eq!(t2.root().size, 290 - 50 + 7);
        assert_eq!(t2.path(t2.find("/r/b/c/y").unwrap()), "/r/b/c/y");
        let s = t.subtree(t.find("/r/b").unwrap());
        assert_eq!(s.root().alloc, 64);
        assert_eq!(s.path(s.find("/r/b/c/x.txt").unwrap()), "/r/b/c/x.txt");
    }

    #[test]
    fn groups() {
        let t = Tree::group(vec![sample(), sample().subtree(ROOT)]);
        assert_eq!(t.root().alloc, 480);
        assert_eq!(t.path(t.find("/r/top").unwrap()), "/r/top");
    }

    #[test]
    fn unpaired_surrogates_survive() {
        let wide = [0x41, 0xD800, 0x42, 0xD83D, 0xDE00, 0xDFFF, 0xF1];
        let mut b = Vec::new();
        push_wtf8(&mut b, wide.iter().copied());
        assert_eq!(wtf8_to_wide(&b), wide);
    }
}
