//! btrfs: reads the subvolume trees through `BTRFS_IOC_TREE_SEARCH_V2`.
//!
//! The kernel walks its own tree and copies inodes, names and extents in key order, which on
//! disk is close to sequential. It needs CAP_SYS_ADMIN but no access to the raw device, so it
//! sees the current state and works with any RAID profile.
//!
//! It also knows what `stat` does not say: how much compressed files really take, and which
//! blocks are shared by snapshots and reflink copies. Those are counted once.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;

use anyhow::{Context, Result};
use rayon::prelude::*;

use super::raw::{u16_at, u32_at, u64_at};
use super::Progress;
use crate::tree::{attr, Builder, Entry, Tree, DIR, HARDLINK, LINK, NONE, NO_TIME, SHARED};

const SEARCH_V2: libc::c_ulong = 0xC070_9411;
const INO_LOOKUP: libc::c_ulong = 0xD000_9412;

const FIRST_FREE: u64 = 256;
const LAST_FREE: u64 = u64::MAX - 255;
const ROOT_TREE: u64 = 1;

const INODE_ITEM: u32 = 1;
const INODE_REF: u32 = 12;
const INODE_EXTREF: u32 = 13;
const EXTENT_DATA: u32 = 108;
const ROOT_BACKREF: u32 = 144;

const HEAD: usize = 112;
const BUF: usize = 1 << 20;

#[derive(Clone, Copy)]
struct Item<'a> {
    objectid: u64,
    offset: u64,
    kind: u32,
    data: &'a [u8],
}

/// Calls `f` for every item of `tree` with an object id in `ids`; stops when it returns false.
fn search(
    fd: &File,
    tree: u64,
    (from, to): (u64, u64),
    limit: u32,
    f: &mut dyn FnMut(Item) -> bool,
) -> io::Result<()> {
    // struct btrfs_ioctl_search_args_v2, in 8-byte words for its alignment.
    let mut args = vec![0u64; (HEAD + BUF) / 8];
    let (mut objectid, mut kind, mut offset) = (from, 0u32, 0u64);
    loop {
        args[..HEAD / 8].fill(0);
        args[0] = tree;
        args[1] = objectid;
        args[2] = to;
        args[3] = offset;
        args[4] = u64::MAX;
        args[6] = u64::MAX;
        args[HEAD / 8 - 1] = BUF as u64;
        let bytes =
            unsafe { std::slice::from_raw_parts_mut(args.as_mut_ptr().cast::<u8>(), HEAD + BUF) };
        bytes[56..60].copy_from_slice(&kind.to_ne_bytes());
        bytes[60..64].copy_from_slice(&u32::MAX.to_ne_bytes());
        bytes[64..68].copy_from_slice(&limit.to_ne_bytes());
        if unsafe { libc::ioctl(fd.as_raw_fd(), SEARCH_V2 as _, bytes.as_mut_ptr()) } != 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        let n = u32_at(bytes, 64);
        if n == 0 {
            return Ok(());
        }
        let mut at = HEAD;
        for _ in 0..n {
            let len = u32_at(bytes, at + 28) as usize;
            let item = Item {
                objectid: u64_at(bytes, at + 8),
                offset: u64_at(bytes, at + 16),
                kind: u32_at(bytes, at + 24),
                data: bytes.get(at + 32..at + 32 + len).unwrap_or(&[]),
            };
            (objectid, kind, offset) = (item.objectid, item.kind, item.offset);
            if !f(item) {
                return Ok(());
            }
            at += 32 + len;
        }
        // The next possible key.
        if offset < u64::MAX {
            offset += 1;
        } else if kind < u32::MAX {
            (kind, offset) = (kind + 1, 0);
        } else if objectid < to {
            (objectid, kind, offset) = (objectid + 1, 0, 0);
        } else {
            return Ok(());
        }
    }
}

struct Inode {
    ino: u64,
    size: u64,
    alloc: u64,
    mtime: i64,
    mode: u32,
    flags: u64,
}

struct Ref {
    ino: u64,
    parent: u64,
    off: u32,
    len: u16,
}

/// A piece of a file on disk, to find the ones used by several files.
struct Extent {
    ino: u64,
    start: u64,
    /// What it adds to the file.
    alloc: u64,
}

#[derive(Default)]
struct Piece {
    extents: Vec<Extent>,
    inodes: Vec<Inode>,
    refs: Vec<Ref>,
    names: Vec<u8>,
}

impl Piece {
    fn name(&mut self, ino: u64, parent: u64, name: &[u8]) {
        let off = self.names.len() as u32;
        self.names.extend_from_slice(name);
        self.refs.push(Ref {
            ino,
            parent,
            off,
            len: name.len() as u16,
        });
    }

    fn item(&mut self, it: Item) {
        let d = it.data;
        match it.kind {
            INODE_ITEM if d.len() >= 160 => self.inodes.push(Inode {
                ino: it.objectid,
                size: u64_at(d, 16),
                // `stat` rounds up to whole blocks too; files inside the tree are smaller.
                alloc: u64_at(d, 24).next_multiple_of(4096),
                mode: u32_at(d, 52),
                flags: u64_at(d, 64),
                mtime: u64_at(d, 136) as i64,
            }),
            INODE_REF => {
                let mut at = 0;
                while at + 10 <= d.len() {
                    let n = u16_at(d, at + 8) as usize;
                    let Some(name) = d.get(at + 10..at + 10 + n) else {
                        break;
                    };
                    self.name(it.objectid, it.offset, name);
                    at += 10 + n;
                }
            }
            INODE_EXTREF => {
                let mut at = 0;
                while at + 18 <= d.len() {
                    let n = u16_at(d, at + 16) as usize;
                    let Some(name) = d.get(at + 18..at + 18 + n) else {
                        break;
                    };
                    self.name(it.objectid, u64_at(d, at), name);
                    at += 18 + n;
                }
            }
            // Not inline and not a hole.
            EXTENT_DATA if d.len() >= 53 && d[20] != 0 && u64_at(d, 21) != 0 => {
                let (ram, disk) = (u64_at(d, 8), u64_at(d, 29));
                let used = u64_at(d, 45);
                let mut alloc = used;
                if d[16] != 0 && ram > 0 {
                    // Compressed: the inode counts its contents, not what it takes. Part of an
                    // extent takes its part of the disk space.
                    alloc = (u128::from(disk) * u128::from(used) / u128::from(ram)) as u64;
                    if let Some(i) = self.inodes.last_mut().filter(|i| i.ino == it.objectid) {
                        i.alloc = i.alloc.saturating_sub(used.saturating_sub(alloc));
                    }
                }
                self.extents.push(Extent {
                    ino: it.objectid,
                    start: u64_at(d, 21),
                    alloc,
                });
            }
            _ => {}
        }
    }
}

/// The highest inode number of a subvolume, by probing.
fn last_inode(fd: &File, tree: u64) -> io::Result<u64> {
    let any_from = |from: u64| -> io::Result<bool> {
        let mut any = false;
        search(fd, tree, (from, LAST_FREE), 1, &mut |_| {
            any = true;
            false
        })?;
        Ok(any)
    };
    let (mut lo, mut hi) = (FIRST_FREE, FIRST_FREE * 2);
    while hi < 1 << 62 && any_from(hi)? {
        lo = hi;
        hi *= 2;
    }
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if any_from(mid)? {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

struct Subvolume {
    id: u64,
    parent: u64,
    folder: u64,
    name: Vec<u8>,
}

fn subvolumes(fd: &File) -> io::Result<Vec<Subvolume>> {
    let mut out = Vec::new();
    search(fd, ROOT_TREE, (FIRST_FREE, LAST_FREE), u32::MAX, &mut |i| {
        if i.kind == ROOT_BACKREF && i.data.len() >= 18 {
            let n = u16_at(i.data, 16) as usize;
            out.push(Subvolume {
                id: i.objectid,
                parent: i.offset,
                folder: u64_at(i.data, 0),
                name: i.data.get(18..18 + n).unwrap_or(&[]).to_vec(),
            });
        }
        true
    })?;
    Ok(out)
}

/// The id of the subvolume that holds an open folder.
fn subvolume_of(fd: &File) -> io::Result<u64> {
    let mut args = [0u64; 512];
    args[1] = FIRST_FREE;
    if unsafe { libc::ioctl(fd.as_raw_fd(), INO_LOOKUP as _, args.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(args[0])
}

/// `None` when `path` is not the top of a subvolume: then only part of the tree is wanted, and
/// listing folders is the better way.
pub fn scan(path: &Path, threads: usize, progress: &Progress) -> Result<Option<Tree>> {
    let fd = File::open(path)?;
    if fd.metadata()?.ino() != FIRST_FREE {
        return Ok(None);
    }
    let top = subvolume_of(&fd).context("cannot identify the btrfs subvolume")?;
    let subs = subvolumes(&fd).context("cannot list the btrfs subvolumes")?;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build()?;

    let mut b = Builder::default();
    let name = path.as_os_str().as_encoded_bytes();
    b.push(NONE, name, DIR, attr::DIRECTORY, (0, 0, NO_TIME));
    // Subvolumes to read, with the entry they hang from.
    let mut todo = vec![(top, 0u32)];
    let mut extents = Vec::new();
    let mut links = Vec::new();
    while let Some((id, at)) = todo.pop() {
        let pieces = pool.install(|| read(&fd, id, progress))?;
        let folders = attach(&mut b, pieces, at, &mut extents, &mut links)?;
        for s in subs.iter().filter(|s| s.parent == id && s.id != id) {
            let Ok(i) = folders.binary_search_by_key(&s.folder, |f| f.0) else {
                continue;
            };
            let sizes = (0, 0, NO_TIME);
            let e = b.push(folders[i].1, &s.name, DIR, attr::DIRECTORY, sizes);
            todo.push((s.id, e));
        }
    }
    pool.install(|| share(&mut b, extents));
    b.count_once(links.iter().map(|&(first, n)| first..first + n));
    Ok(Some(b.finish('/')))
}

fn read(fd: &File, tree: u64, progress: &Progress) -> Result<Vec<Piece>> {
    let last = last_inode(fd, tree).context("btrfs tree search failed")?;
    // Many more pieces than threads: inode numbers are not evenly used.
    let pieces = (rayon::current_num_threads() * 16).min((last - FIRST_FREE + 1) as usize);
    let span = (last - FIRST_FREE + 1).div_ceil(pieces as u64);
    (0..pieces)
        .into_par_iter()
        .with_max_len(1)
        .map(|i| {
            let from = FIRST_FREE + i as u64 * span;
            let to = if i + 1 == pieces {
                LAST_FREE
            } else {
                from + span - 1
            };
            let mut p = Piece::default();
            let mut n = 0u32;
            search(fd, tree, (from, to), u32::MAX, &mut |it| {
                p.item(it);
                n = n.wrapping_add(1);
                !n.is_multiple_of(4096) || !progress.cancelled()
            })?;
            progress.check()?;
            let folders = p.inodes.iter().filter(|i| i.mode & 0o170000 == 0o040000);
            let folders = folders.count() as u64;
            progress.folders.fetch_add(folders, Relaxed);
            progress
                .files
                .fetch_add(p.inodes.len() as u64 - folders, Relaxed);
            progress
                .bytes
                .fetch_add(p.inodes.iter().map(|i| i.alloc).sum(), Relaxed);
            Ok(p)
        })
        .collect()
}

/// Each block of the disk is counted at the first file that uses it.
fn share(b: &mut Builder, mut extents: Vec<(u64, u32, u64)>) {
    extents.par_sort_unstable();
    for g in extents.chunk_by(|a, b| a.0 == b.0) {
        for &(_, e, alloc) in g.iter().filter(|x| x.1 != g[0].1) {
            // The names of a file are together, the first one without the mark.
            let mut at = e as usize;
            loop {
                let x = &mut b.entries[at];
                x.alloc = x.alloc.saturating_sub(alloc);
                x.flags |= SHARED;
                at += 1;
                if b.entries.get(at).is_none_or(|x| x.flags & HARDLINK == 0) {
                    break;
                }
            }
        }
    }
}

/// Adds a subvolume below entry `at`. Returns its folders as (inode, entry), sorted.
fn attach(
    b: &mut Builder,
    pieces: Vec<Piece>,
    at: u32,
    extents: &mut Vec<(u64, u32, u64)>,
    links: &mut Vec<(u32, u32)>,
) -> Result<Vec<(u64, u32)>> {
    let start = b.entries.len();
    let mut folders = vec![(FIRST_FREE, at)];
    let mut parents: Vec<u64> = Vec::new();
    for p in &pieces {
        anyhow::ensure!(
            b.names.len() + p.names.len() < u32::MAX as usize,
            "more than 4 GB of names"
        );
        let base = b.names.len() as u32;
        b.names.extend_from_slice(&p.names);
        let mut refs = p.refs.iter().peekable();
        let mut mine = p.extents.iter().peekable();
        for i in &p.inodes {
            if i.ino == FIRST_FREE {
                b.entries[at as usize].mtime = i.mtime;
            }
            while refs.next_if(|r| r.ino < i.ino).is_some() {}
            let kind = i.mode & 0o170000;
            let dir = kind == 0o040000;
            let mut attrs = if i.mode & 0o200 == 0 {
                attr::READONLY
            } else {
                0
            };
            if dir {
                attrs |= attr::DIRECTORY;
            }
            if kind == 0o120000 {
                attrs |= attr::REPARSE;
            }
            // BTRFS_INODE_COMPRESS
            if i.flags & 0x800 != 0 {
                attrs |= attr::COMPRESSED;
            }
            let first = b.entries.len() as u32;
            let mut again = 0;
            while let Some(r) = refs.next_if(|r| r.ino == i.ino) {
                if i.ino == FIRST_FREE {
                    continue;
                }
                if dir {
                    folders.push((i.ino, b.entries.len() as u32));
                }
                parents.push(r.parent);
                b.entries.push(Entry {
                    parent: NONE,
                    name_off: base + r.off,
                    name_len: r.len,
                    flags: again
                        | match kind {
                            0o040000 => DIR,
                            0o120000 => LINK,
                            _ => 0,
                        },
                    attrs,
                    size: if dir { 0 } else { i.size },
                    alloc: if dir { 0 } else { i.alloc },
                    mtime: i.mtime,
                });
                again = HARDLINK;
            }
            let names = b.entries.len() as u32 - first;
            if names > 1 {
                links.push((first, names));
            }
            while let Some(x) = mine.next_if(|x| x.ino <= i.ino) {
                if x.ino == i.ino && names > 0 {
                    extents.push((x.start, first, x.alloc));
                }
            }
        }
    }
    folders.sort_unstable();
    for (e, p) in b.entries[start..].iter_mut().zip(parents) {
        if let Ok(i) = folders.binary_search_by_key(&p, |f| f.0) {
            e.parent = folders[i].1;
        }
    }
    Ok(folders)
}
