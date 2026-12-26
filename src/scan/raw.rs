//! What the raw readers share: positioned reads from a device or image, and the join of file
//! records with their names.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};

use crate::tree::{Builder, Entry, Extra, Tree, DIR, NONE};

/// A volume, block device or image file, read-only.
pub struct Device {
    file: File,
    /// Held during each read on spinning disks: parallel reads would only move the heads.
    turn: Option<Mutex<()>>,
}

impl Device {
    pub fn open(path: &Path, rotational: bool) -> Result<Device> {
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            // Shared with everyone: the volume is in use.
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(7)
                .open(path)
        };
        #[cfg(not(windows))]
        let file = File::open(path);
        Ok(Device {
            file: file.with_context(|| format!("cannot open {}", path.display()))?,
            turn: rotational.then(|| Mutex::new(())),
        })
    }

    pub fn rotational(&self) -> bool {
        self.turn.is_some()
    }

    /// Reads exactly `buf.len()` bytes at `off`. Volumes on Windows need both to be multiples of
    /// the sector size; the readers ask for whole clusters.
    pub fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let _turn = self
            .turn
            .as_ref()
            .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_exact_at(buf, off)
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let mut at = 0;
            while at < buf.len() {
                match self.file.seek_read(&mut buf[at..], off + at as u64) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(n) => at += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
    }

    pub fn len(&self) -> u64 {
        self.file.metadata().map_or(0, |m| m.len())
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub fn u16_at(b: &[u8], at: usize) -> u16 {
    b.get(at..at + 2)
        .map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}
pub fn u32_at(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4)
        .map_or(0, |s| u32::from_le_bytes(s.try_into().unwrap()))
}
pub fn u64_at(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8)
        .map_or(0, |s| u64::from_le_bytes(s.try_into().unwrap()))
}

/// One file record (MFT record or inode), whatever its names.
#[derive(Clone, Copy, Debug, Default)]
pub struct Rec {
    pub size: u64,
    pub alloc: u64,
    pub mtime: i64,
    pub attrs: u32,
    /// Tree flags, plus [`USED`].
    pub flags: u16,
}
pub const USED: u16 = 1 << 15;

/// One name of a record.
#[derive(Clone, Copy, Debug)]
pub struct Name {
    pub rec: u32,
    pub parent: u32,
    pub off: u32,
    pub len: u16,
}

/// The names found by one thread.
#[derive(Default)]
pub struct Names {
    pub list: Vec<Name>,
    pub bytes: Vec<u8>,
}

impl Names {
    pub fn push(&mut self, rec: u32, parent: u32, name: &[u8]) {
        let len = name.len().min(u16::MAX as usize);
        let off = self.bytes.len() as u32;
        self.bytes.extend_from_slice(&name[..len]);
        self.list.push(Name {
            rec,
            parent,
            off,
            len: len as u16,
        });
    }
}

/// Joins records and names into a tree. A record with several names is counted once.
pub fn assemble(
    recs: &[Rec],
    parts: Vec<Names>,
    root: u32,
    root_name: &[u8],
    extra: Extra,
    sep: char,
) -> Result<Tree> {
    let total: usize = parts.iter().map(|p| p.list.len()).sum();
    let bytes: usize = parts.iter().map(|p| p.bytes.len()).sum();
    anyhow::ensure!(
        bytes + root_name.len() < u32::MAX as usize,
        "more than 4 GB of names"
    );
    let mut b = Builder {
        entries: Vec::with_capacity(total + 1),
        names: Vec::with_capacity(bytes + root_name.len()),
        extra,
    };
    let r = recs.get(root as usize).copied().unwrap_or_default();
    b.push(NONE, root_name, DIR, r.attrs, (0, 0, r.mtime));
    // Entry of each folder record, to turn parent records into parent entries.
    let mut folder = vec![NONE; recs.len()];
    let mut seen = vec![false; recs.len()];
    let mut links: Vec<(u32, u32)> = Vec::new();
    let mut firsts: Vec<(u32, u32)> = Vec::new();
    if let Some(f) = folder.get_mut(root as usize) {
        *f = 0;
    }
    for p in &parts {
        let base = b.names.len() as u32;
        b.names.extend_from_slice(&p.bytes);
        for n in &p.list {
            let Some(r) = recs.get(n.rec as usize) else {
                continue;
            };
            if r.flags & USED == 0 || n.rec == root {
                continue;
            }
            let i = n.rec as usize;
            let dir = r.flags & DIR != 0;
            if dir {
                if folder[i] != NONE {
                    continue;
                }
                folder[i] = b.entries.len() as u32;
            }
            if seen[i] {
                links.push((n.rec, b.entries.len() as u32));
            }
            seen[i] = true;
            b.entries.push(Entry {
                parent: n.parent,
                name_off: base + n.off,
                name_len: n.len,
                flags: r.flags & !USED,
                attrs: r.attrs,
                size: if dir { 0 } else { r.size },
                alloc: if dir { 0 } else { r.alloc },
                mtime: r.mtime,
            });
        }
    }
    for e in &mut b.entries[1..] {
        e.parent = folder.get(e.parent as usize).copied().unwrap_or(NONE);
    }
    // The first name of the files that turned out to have more.
    links.sort_unstable();
    let mut at = 1;
    for p in &parts {
        for n in &p.list {
            let used = recs
                .get(n.rec as usize)
                .is_some_and(|r| r.flags & USED != 0);
            if !used || n.rec == root {
                continue;
            }
            if recs[n.rec as usize].flags & DIR != 0 {
                if folder[n.rec as usize] != at {
                    continue;
                }
            } else if seen[n.rec as usize] {
                seen[n.rec as usize] = false;
                if links.binary_search_by_key(&n.rec, |l| l.0).is_ok() {
                    firsts.push((n.rec, at));
                }
            }
            at += 1;
        }
    }
    links.append(&mut firsts);
    links.sort_unstable();
    b.count_once(
        links
            .chunk_by(|a, b| a.0 == b.0)
            .map(|g| g.iter().map(|l| l.1)),
    );
    Ok(b.finish(sep))
}
