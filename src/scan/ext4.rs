//! ext2, ext3 and ext4: reads the inode tables and the folder blocks directly.
//!
//! The inode tables give the size, date and blocks of every file in a few long reads; the names
//! are in the folder blocks, which are read in disk order. On a mounted file system the kernel
//! keeps both in the block device's cache, so the result is current.

use std::sync::Mutex;

use anyhow::{bail, ensure, Result};
use rayon::prelude::*;

use super::raw::{assemble, u16_at, u32_at, Device, Names, Rec, USED};
use super::Progress;
use crate::tree::{attr, Extra, Tree, DIR, LINK};

const ROOT_INO: u32 = 2;
const FL_COMPRESSED: u32 = 0x4;
const FL_ENCRYPTED: u32 = 0x800;
const FL_HUGE_FILE: u32 = 0x4_0000;
const FL_EXTENTS: u32 = 0x8_0000;
const FL_INLINE: u32 = 0x1000_0000;

const INCOMPAT_META_BG: u32 = 0x10;
const INCOMPAT_64BIT: u32 = 0x80;

struct Fs<'a> {
    dev: &'a Device,
    block: u64,
    blocks: u64,
    inode_size: usize,
}

impl Fs<'_> {
    fn read(&self, block: u64, buf: &mut [u8]) -> Result<()> {
        ensure!(block > 0 && block < self.blocks, "block out of range");
        Ok(self.dev.read_at(block * self.block, buf)?)
    }

    /// Physical blocks of a folder, from its extent tree or its classic block map.
    fn folder_blocks(&self, map: &[u8], flags: u32, size: u64, out: &mut Vec<u64>) -> Result<()> {
        let want = size.div_ceil(self.block) as usize;
        if flags & FL_EXTENTS != 0 {
            self.extents(map, 6, out)?;
        } else {
            out.extend((0..12).map(|i| u64::from(u32_at(map, i * 4))));
            for level in 1..=3 {
                if out.len() < want {
                    self.indirect(u32_at(map, (11 + level) * 4), level, want, out)?;
                }
            }
            out.truncate(want);
        }
        out.retain(|&b| b != 0);
        Ok(())
    }

    fn extents(&self, node: &[u8], depth_left: u32, out: &mut Vec<u64>) -> Result<()> {
        ensure!(
            u16_at(node, 0) == 0xF30A && depth_left > 0,
            "damaged extents"
        );
        let (entries, depth) = (u16_at(node, 2) as usize, u16_at(node, 6));
        for i in 0..entries {
            let Some(e) = node.get(12 + i * 12..24 + i * 12) else {
                break;
            };
            if depth == 0 {
                let len = u16_at(e, 4);
                // Above 32768 the extent is reserved but not written: nothing to read.
                if len <= 32768 {
                    let start = u64::from(u16_at(e, 6)) << 32 | u64::from(u32_at(e, 8));
                    out.extend(start..start + u64::from(len));
                }
            } else {
                let child = u64::from(u16_at(e, 8)) << 32 | u64::from(u32_at(e, 4));
                let mut buf = vec![0; self.block as usize];
                self.read(child, &mut buf)?;
                self.extents(&buf, depth_left - 1, out)?;
            }
        }
        Ok(())
    }

    fn indirect(&self, block: u32, level: usize, want: usize, out: &mut Vec<u64>) -> Result<()> {
        if block == 0 {
            return Ok(());
        }
        let mut buf = vec![0; self.block as usize];
        self.read(u64::from(block), &mut buf)?;
        for p in buf.as_chunks::<4>().0 {
            if out.len() >= want {
                break;
            }
            let p = u32_at(p, 0);
            if level == 1 {
                out.push(u64::from(p));
            } else {
                self.indirect(p, level - 1, want, out)?;
            }
        }
        Ok(())
    }
}

/// Names in a folder block. Index blocks look like one empty entry, so they need no special case.
fn names_in(block: &[u8], folder: u32, out: &mut Names) {
    let mut at = 0;
    while at + 8 <= block.len() {
        let ino = u32_at(block, at);
        let len = u16_at(block, at + 4) as usize;
        let n = block[at + 6] as usize;
        if len < 8 || at + 8 + n > block.len() {
            break;
        }
        let name = &block[at + 8..at + 8 + n];
        if ino != 0 && n > 0 && name != b"." && name != b".." {
            out.push(ino, folder, name);
        }
        at += len;
    }
}

/// The inodes in use of one group, whose table starts at block `table`.
struct Job {
    table: u64,
    first: u32,
    used: Vec<u32>,
}

#[derive(Default)]
struct Found {
    /// (physical block, folder inode)
    blocks: Vec<(u64, u32)>,
    names: Names,
}

pub fn scan(dev: &Device, root_name: &[u8], progress: &Progress) -> Result<Tree> {
    let mut sb = vec![0u8; 4096];
    dev.read_at(0, &mut sb)?;
    let sb = &sb[1024..];
    ensure!(u16_at(sb, 0x38) == 0xEF53, "not an ext2/3/4 file system");
    let incompat = u32_at(sb, 0x60);
    if incompat & INCOMPAT_META_BG != 0 {
        bail!("ext4 with meta_bg is not supported by the direct reader");
    }
    let wide = incompat & INCOMPAT_64BIT != 0;
    let log = u32_at(sb, 0x18);
    ensure!(log <= 6, "strange block size");
    let block = 1024u64 << log;
    let inodes = u32_at(sb, 0);
    let per_group = u32_at(sb, 0x28);
    ensure!(per_group > 0 && inodes > ROOT_INO, "damaged superblock");
    let high = if wide {
        u64::from(u32_at(sb, 0x150)) << 32
    } else {
        0
    };
    let blocks = high | u64::from(u32_at(sb, 4));
    let inode_size = if u32_at(sb, 0x4C) == 0 {
        128
    } else {
        u16_at(sb, 0x58) as usize
    };
    ensure!(
        (128..=block as usize).contains(&inode_size),
        "strange inode size"
    );
    let desc = if wide {
        (u16_at(sb, 0xFE) as usize).max(32)
    } else {
        32
    };
    let fs = Fs {
        dev,
        block,
        blocks,
        inode_size,
    };

    let groups = inodes.div_ceil(per_group) as usize;
    let first_data = u64::from(u32_at(sb, 0x14));
    let mut table = vec![0u8; (groups * desc).next_multiple_of(block as usize)];
    fs.read(first_data + 1, &mut table)?;

    // The bitmaps say which inodes are in use; most of the tables is usually empty.
    let groups: Vec<(u64, u64, u32)> = (0..groups)
        .filter_map(|g| {
            let d = &table[g * desc..(g + 1) * desc];
            let mut bitmap = u64::from(u32_at(d, 4));
            let mut inode_table = u64::from(u32_at(d, 8));
            if desc >= 64 {
                bitmap |= u64::from(u32_at(d, 0x24)) << 32;
                inode_table |= u64::from(u32_at(d, 0x28)) << 32;
            }
            // Flag 1: nothing in this group was ever used.
            (u16_at(d, 0x12) & 1 == 0).then_some((bitmap, inode_table, g as u32 * per_group))
        })
        .collect();
    let jobs: Vec<Job> = groups
        .par_iter()
        .map(|&(bitmap, inode_table, first)| {
            let mut bits = vec![0u8; block as usize];
            fs.read(bitmap, &mut bits)?;
            let count = per_group.min(inodes - first);
            let used = (0..count)
                .filter(|i| bits[*i as usize / 8] >> (i % 8) & 1 == 1)
                .map(|i| first + i + 1)
                .collect();
            Ok(Job {
                table: inode_table,
                first,
                used,
            })
        })
        .collect::<Result<_>>()?;
    let table_bytes: u64 = jobs
        .iter()
        .map(|j| (j.used.len() * inode_size) as u64)
        .sum();
    progress
        .total
        .fetch_add(table_bytes, std::sync::atomic::Ordering::Relaxed);

    // Records are numbered by their place among the inodes in use.
    let numbers: Vec<u32> = jobs.iter().flat_map(|j| j.used.iter().copied()).collect();
    ensure!(numbers.binary_search(&ROOT_INO).is_ok(), "no root folder");
    let mut recs = vec![Rec::default(); numbers.len()];
    let mut rest = &mut recs[..];
    let mut work = Vec::with_capacity(jobs.len());
    for j in &jobs {
        let (mine, tail) = rest.split_at_mut(j.used.len());
        rest = tail;
        work.push((j, mine));
    }
    let mut found: Vec<Found> = work
        .into_par_iter()
        .map(|(j, out)| inode_table(&fs, j, out, progress))
        .collect::<Result<_>>()?;
    let mut blocks: Vec<(u64, u32)> = Vec::new();
    for f in &mut found {
        blocks.append(&mut f.blocks);
    }
    blocks.par_sort_unstable();
    let metadata = table_bytes + blocks.len() as u64 * block;
    let names = Mutex::new(Vec::new());
    // Close blocks are read together: a small gap costs less than another request.
    let batches: Vec<&[(u64, u32)]> = blocks
        .chunk_by(|a, b| b.0 - a.0 <= 8)
        .flat_map(|c| c.chunks(256))
        .collect();
    batches
        .par_iter()
        .enumerate()
        .with_min_len(8)
        .fold(
            || (0usize, Names::default(), Vec::new()),
            |(first, mut out, mut buf), (i, batch)| {
                let start = batch[0].0;
                let count = batch[batch.len() - 1].0 - start + 1;
                buf.resize((count * block) as usize, 0);
                if !progress.cancelled() && fs.read(start, &mut buf).is_ok() {
                    for &(b, folder) in *batch {
                        let at = ((b - start) * block) as usize;
                        names_in(&buf[at..at + block as usize], folder, &mut out);
                    }
                }
                (if out.list.is_empty() { i } else { first.min(i) }, out, buf)
            },
        )
        .for_each(|(_, n, _)| names.lock().unwrap_or_else(|e| e.into_inner()).push(n));
    progress.check()?;
    let mut parts: Vec<Names> = found.into_iter().map(|f| f.names).collect();
    parts.append(&mut names.into_inner().unwrap_or_else(|e| e.into_inner()));

    // From inode numbers to records, and in a fixed order: the counted name of a hard link must
    // not depend on which thread was faster.
    let place = |ino: u32| numbers.binary_search(&ino).map_or(u32::MAX, |i| i as u32);
    parts.par_iter_mut().for_each(|p| {
        // The names of a folder come together.
        let mut last = (0, u32::MAX);
        for n in &mut p.list {
            if n.parent != last.0 {
                last = (n.parent, place(n.parent));
            }
            n.parent = last.1;
            n.rec = place(n.rec);
        }
    });
    parts.sort_by_key(|p| p.list.first().map(|n| (n.parent, n.rec)));
    let extra = Extra {
        metadata,
        ..Default::default()
    };
    assemble(&recs, parts, place(ROOT_INO), root_name, extra, '/')
}

fn inode_table(fs: &Fs, job: &Job, out: &mut [Rec], progress: &Progress) -> Result<Found> {
    use std::sync::atomic::Ordering::Relaxed;
    progress.check()?;
    let mut found = Found::default();
    let per_block = (fs.block as usize / fs.inode_size) as u32;
    let block_of = |n: u32| (n - job.first - 1) / per_block;
    let (mut files, mut folders, mut total) = (0, 0, 0);
    let mut list = Vec::new();
    let mut buf = Vec::new();
    let mut out = out.iter_mut();
    // Blocks in use that are close go in one read.
    for run in job.used.chunk_by(|a, b| block_of(*b) - block_of(*a) <= 16) {
        progress.check()?;
        let start = block_of(run[0]);
        let count = block_of(run[run.len() - 1]) - start + 1;
        buf.resize(count as usize * fs.block as usize, 0);
        fs.read(job.table + u64::from(start), &mut buf)?;
        for &number in run {
            let slot = out.next().expect("one record per inode");
            let at = (number - job.first - 1 - start * per_block) as usize * fs.inode_size;
            let ino = &buf[at..at + fs.inode_size];
            let mode = u32::from(u16_at(ino, 0));
            if mode == 0 || u16_at(ino, 0x1A) == 0 {
                continue;
            }
            let flags = u32_at(ino, 0x20);
            let kind = mode & 0o170000;
            let mut size = u64::from(u32_at(ino, 4));
            if matches!(kind, 0o100000 | 0o040000) {
                size |= u64::from(u32_at(ino, 0x6C)) << 32;
            }
            let units = u64::from(u16_at(ino, 0x74)) << 32 | u64::from(u32_at(ino, 0x1C));
            let alloc = units
                * if flags & FL_HUGE_FILE != 0 {
                    fs.block
                } else {
                    512
                };
            let mut mtime = i64::from(u32_at(ino, 0x10) as i32);
            if fs.inode_size > 128 && u16_at(ino, 0x80) >= 0x0C {
                // Two more bits for dates after 2038.
                mtime += i64::from(u32_at(ino, 0x88) & 3) << 32;
            }
            let dir = kind == 0o040000;
            let mut attrs = if mode & 0o200 == 0 { attr::READONLY } else { 0 };
            for (on, a) in [
                (dir, attr::DIRECTORY),
                (kind == 0o120000, attr::REPARSE),
                (flags & FL_COMPRESSED != 0, attr::COMPRESSED),
                (flags & FL_ENCRYPTED != 0, attr::ENCRYPTED),
            ] {
                if on {
                    attrs |= a;
                }
            }
            *slot = Rec {
                size,
                alloc,
                mtime,
                attrs,
                flags: USED
                    | match kind {
                        0o040000 => DIR,
                        0o120000 => LINK,
                        _ => 0,
                    },
            };
            // Inodes 1 to 10 belong to the file system (journal, resize...); 2 is the root.
            if number < 11 && number != ROOT_INO {
                continue;
            }
            if !dir {
                files += 1;
                total += alloc;
                continue;
            }
            folders += 1;
            let map = &ino[0x28..0x28 + 60];
            if flags & FL_INLINE != 0 {
                // A tiny folder lives in its inode: the parent, then the entries.
                names_in(&map[4..], number, &mut found.names);
                continue;
            }
            list.clear();
            if fs.folder_blocks(map, flags, size, &mut list).is_ok() {
                found.blocks.extend(list.iter().map(|&b| (b, number)));
            }
        }
    }
    progress.files.fetch_add(files, Relaxed);
    progress.folders.fetch_add(folders, Relaxed);
    progress.bytes.fetch_add(total, Relaxed);
    progress
        .done
        .fetch_add((job.used.len() * fs.inode_size) as u64, Relaxed);
    Ok(found)
}
