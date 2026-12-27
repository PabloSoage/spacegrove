//! NTFS: reads the Master File Table directly.
//!
//! The MFT holds one record per file with its names, dates and sizes, so a whole volume is one
//! sequential read instead of one request per folder. Works on a mounted Windows volume, on an
//! NTFS partition from Linux or macOS, on an image and on a saved MFT.
//!
//! Written from the public description of the format (Microsoft's `ntifs.h` and the
//! linux-ntfs documentation).

use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;

use anyhow::{bail, ensure, Context, Result};
use rayon::prelude::*;

use super::raw::{assemble, u16_at, u32_at, u64_at, Device, Names, Rec, USED};
use super::Progress;
use crate::tree::{attr, push_wtf8, Extra, Tree, DIR, LINK, NO_TIME};

const CHUNK: u64 = 4 << 20;
/// Free stretches of the MFT shorter than this are read all the same: jumping costs as much.
const GAP: usize = 256 << 10;
const REC_ROOT: u32 = 5;
const REC_BADCLUS: u32 = 8;

const STANDARD_INFORMATION: u32 = 0x10;
const ATTRIBUTE_LIST: u32 = 0x20;
const FILE_NAME: u32 = 0x30;
const DATA: u32 = 0x80;
const BITMAP: u32 = 0xB0;
const REPARSE_POINT: u32 = 0xC0;

/// Part of a stream: `len` bytes at `off` of the device; `None` is a hole.
#[derive(Clone, Copy, Debug)]
struct Run {
    off: Option<u64>,
    len: u64,
}

/// The MFT as a stream of records.
struct Mft<'a> {
    dev: &'a Device,
    runs: Vec<Run>,
    size: u64,
    record: usize,
    sector: usize,
    /// One bit per record in use. Empty when it is not known; then everything is read.
    used: Vec<u8>,
}

impl Mft<'_> {
    fn read(&self, mut at: u64, mut buf: &mut [u8]) -> Result<()> {
        for r in &self.runs {
            if buf.is_empty() {
                return Ok(());
            }
            if at >= r.len {
                at -= r.len;
                continue;
            }
            let n = ((r.len - at) as usize).min(buf.len());
            let (head, tail) = buf.split_at_mut(n);
            match r.off {
                Some(off) => self
                    .dev
                    .read_at(off + at, head)
                    .context("reading the MFT")?,
                None => head.fill(0),
            }
            buf = tail;
            at = 0;
        }
        ensure!(buf.is_empty(), "the MFT is shorter than expected");
        Ok(())
    }

    fn record_at(&self, n: u64) -> Result<Vec<u8>> {
        let mut buf = vec![0; self.record];
        self.read(n * self.record as u64, &mut buf)?;
        ensure!(fixup(&mut buf, self.sector), "MFT record {n} is damaged");
        Ok(buf)
    }

    /// The parts of records `first..first + n` with something in use, as ranges from `first`.
    fn spans(&self, first: usize, n: usize) -> Vec<std::ops::Range<usize>> {
        let used = |r: usize| self.used.get(r / 8).is_none_or(|b| b >> (r % 8) & 1 != 0);
        let gap = (GAP / self.record).max(1);
        let mut out: Vec<std::ops::Range<usize>> = Vec::new();
        for i in (0..n).filter(|i| used(first + i)) {
            match out.last_mut() {
                Some(s) if i - s.end < gap => s.end = i + 1,
                _ => out.push(i..i + 1),
            }
        }
        // Whole blocks of 4 KB: volumes on Windows only read whole sectors.
        let block = (4096 / self.record).max(1);
        for s in &mut out {
            *s = s.start / block * block..s.end.next_multiple_of(block).min(n);
        }
        out
    }

    fn mapped(&self) -> u64 {
        self.runs.iter().map(|r| r.len).sum()
    }
}

/// Undoes the update sequence: NTFS replaces the last two bytes of every sector by a counter, to
/// detect half-written records.
fn fixup(rec: &mut [u8], sector: usize) -> bool {
    if !rec.starts_with(b"FILE") {
        return false;
    }
    let (off, count) = (u16_at(rec, 4) as usize, u16_at(rec, 6) as usize);
    if count == 0 || off + count * 2 > rec.len() {
        return false;
    }
    let usn = [rec[off], rec[off + 1]];
    for i in 1..count {
        let end = i * sector;
        if end > rec.len() {
            break;
        }
        if rec[end - 2..end] != usn {
            return false;
        }
        rec[end - 2] = rec[off + i * 2];
        rec[end - 1] = rec[off + i * 2 + 1];
    }
    true
}

struct Attr<'a> {
    kind: u32,
    body: &'a [u8],
}

impl<'a> Attr<'a> {
    fn nonresident(&self) -> bool {
        self.body.get(8).is_some_and(|&b| b != 0)
    }
    fn name(&self) -> &'a [u8] {
        let len = self.body.get(9).copied().unwrap_or(0) as usize * 2;
        let off = u16_at(self.body, 10) as usize;
        self.body.get(off..off + len).unwrap_or(&[])
    }
    fn content(&self) -> &'a [u8] {
        let (len, off) = (u32_at(self.body, 0x10) as usize, u16_at(self.body, 0x14));
        let off = off as usize;
        self.body.get(off..off.saturating_add(len)).unwrap_or(&[])
    }
    /// (logical size, allocated size) as told by the first piece of the attribute.
    fn sizes(&self) -> Option<(u64, u64)> {
        if !self.nonresident() {
            return Some((u64::from(u32_at(self.body, 0x10)), 0));
        }
        if u64_at(self.body, 0x10) != 0 {
            return None;
        }
        // Compressed and sparse attributes have one more field with what they really take.
        let real = if u16_at(self.body, 0x0C) & 0x8001 != 0 {
            u64_at(self.body, 0x40)
        } else {
            u64_at(self.body, 0x28)
        };
        Some((u64_at(self.body, 0x30), real))
    }
    fn first_vcn(&self) -> u64 {
        u64_at(self.body, 0x10)
    }
    fn runs(&self, cluster: u64) -> Vec<Run> {
        let mut out = Vec::new();
        let mut at = u16_at(self.body, 0x20) as usize;
        let mut lcn = 0i64;
        while let Some(&h) = self.body.get(at) {
            let (l, o) = ((h & 15) as usize, (h >> 4) as usize);
            if h == 0 || l == 0 || l > 8 || o > 8 {
                break;
            }
            let Some(bytes) = self.body.get(at + 1..at + 1 + l + o) else {
                break;
            };
            let len = bytes[..l]
                .iter()
                .rev()
                .fold(0u64, |a, &b| a << 8 | u64::from(b));
            let off = if o == 0 {
                None
            } else {
                let neg = bytes[l + o - 1] & 0x80 != 0;
                let start = if neg { -1i64 } else { 0 };
                let delta = bytes[l..]
                    .iter()
                    .rev()
                    .fold(start, |a, &b| a << 8 | i64::from(b));
                lcn = lcn.wrapping_add(delta);
                Some((lcn as u64).wrapping_mul(cluster))
            };
            out.push(Run {
                off,
                len: len.saturating_mul(cluster),
            });
            at += 1 + l + o;
        }
        out
    }
}

fn attrs(rec: &[u8]) -> impl Iterator<Item = Attr<'_>> {
    let mut at = u16_at(rec, 0x14) as usize;
    std::iter::from_fn(move || {
        let kind = u32_at(rec, at);
        let len = u32_at(rec, at + 4) as usize;
        if kind == 0 || kind == u32::MAX || len < 0x18 {
            return None;
        }
        let body = rec.get(at..at + len)?;
        at += len;
        Some(Attr { kind, body })
    })
}

fn open(dev: &Device) -> Result<Mft<'_>> {
    let mut boot = vec![0u8; 4096];
    dev.read_at(0, &mut boot)?;
    if boot.starts_with(b"FILE") {
        // A saved MFT: the stream itself, from record 0.
        let record = u32_at(&boot, 0x1C) as usize;
        ensure!(matches!(record, 1024 | 2048 | 4096), "not an MFT file");
        let size = dev.len();
        return Ok(Mft {
            dev,
            runs: vec![Run {
                off: Some(0),
                len: size,
            }],
            size,
            record,
            sector: 512,
            used: Vec::new(),
        });
    }
    ensure!(boot[3..11] == *b"NTFS    ", "not an NTFS volume");
    let sector = u16_at(&boot, 0x0B) as u64;
    let spc = match boot[0x0D] {
        n @ 0..=0x80 => u64::from(n),
        n => 1 << (256 - u32::from(n)).min(31),
    };
    let cluster = sector * spc;
    ensure!(
        sector.is_power_of_two() && (256..=65536).contains(&sector) && cluster.is_power_of_two(),
        "the boot sector is damaged"
    );
    let record = match boot[0x40] as i8 {
        n if n > 0 => n as u64 * cluster,
        n => 1u64 << (-i32::from(n)).clamp(0, 31),
    } as usize;
    ensure!((512..=65536).contains(&record), "strange MFT record size");
    let start = u64_at(&boot, 0x30).wrapping_mul(cluster);
    let mut mft = Mft {
        dev,
        runs: vec![Run {
            off: Some(start),
            len: (record as u64).next_multiple_of(cluster),
        }],
        size: 0,
        record,
        sector: 512,
        used: Vec::new(),
    };

    // Record 0 describes the MFT itself.
    let zero = mft
        .record_at(0)
        .context("cannot read the start of the MFT")?;
    let mut runs = Vec::new();
    let mut list = Vec::new();
    let mut used = Vec::new();
    for a in attrs(&zero) {
        if a.kind == BITMAP {
            used = bitmap(dev, &a, cluster);
        }
        if a.kind == DATA && a.name().is_empty() {
            mft.size = u64_at(a.body, 0x30);
            runs = a.runs(cluster);
        }
        if a.kind == ATTRIBUTE_LIST {
            if a.nonresident() {
                let len = u64_at(a.body, 0x30) as usize;
                ensure!(len < 64 << 20, "the MFT's attribute list is damaged");
                for r in a.runs(cluster) {
                    let mut buf = vec![0; r.len as usize];
                    dev.read_at(r.off.context("hole in an attribute list")?, &mut buf)?;
                    list.extend(buf);
                }
                list.truncate(len);
            } else {
                list = a.content().to_vec();
            }
        }
    }
    ensure!(!runs.is_empty(), "the MFT has no data");
    mft.runs = runs;

    // A very fragmented MFT continues in extension records, which live in the part already known.
    let mut more: Vec<(u64, u64)> = Vec::new();
    let mut at = 0;
    while at + 0x1A <= list.len() {
        let len = u16_at(&list, at + 4) as usize;
        if len < 0x1A {
            break;
        }
        let (vcn, rec) = (
            u64_at(&list, at + 8),
            u64_at(&list, at + 0x10) & 0xFFFF_FFFF_FFFF,
        );
        if u32_at(&list, at) == DATA && list[at + 6] == 0 && rec != 0 {
            more.push((vcn, rec));
        }
        at += len;
    }
    more.sort_unstable();
    for (vcn, n) in more {
        let rec = mft.record_at(n)?;
        for a in attrs(&rec) {
            if a.kind == DATA && a.name().is_empty() && a.first_vcn() == vcn {
                ensure!(vcn * cluster == mft.mapped(), "gap in the MFT");
                mft.runs.extend(a.runs(cluster));
            }
        }
    }
    ensure!(mft.size <= mft.mapped(), "part of the MFT is missing");
    mft.used = used;
    Ok(mft)
}

/// The map of records in use, or nothing when it cannot be trusted whole.
fn bitmap(dev: &Device, a: &Attr, cluster: u64) -> Vec<u8> {
    let len = u64_at(a.body, 0x30) as usize;
    // One bit per record, and there are at most 2^32.
    if !a.nonresident() || a.first_vcn() != 0 || len > 512 << 20 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for r in a.runs(cluster) {
        if out.len() >= len || r.len > 1 << 30 {
            break;
        }
        let mut buf = vec![0; r.len as usize];
        if r.off.is_none_or(|off| dev.read_at(off, &mut buf).is_err()) {
            return Vec::new();
        }
        out.extend(buf);
    }
    // Records past the end of the map count as used.
    out.truncate(len);
    out
}

/// What gives away a packed file.
const PACKED: u32 = attr::SPARSE | attr::REPARSE;

/// What an extension record adds to its base record.
struct Ext {
    base: u32,
    size: u64,
    alloc: u64,
    link: bool,
    packed: bool,
}

#[derive(Default)]
struct Part {
    names: Names,
    ext: Vec<Ext>,
    metadata: u64,
}

fn filetime(t: u64) -> i64 {
    if t == 0 {
        return NO_TIME;
    }
    (t / 10_000_000) as i64 - 11_644_473_600
}

fn parse(rec: &[u8], n: u32, out: &mut Rec, part: &mut Part, name: &mut Vec<u8>) {
    let flags = u16_at(rec, 0x16);
    if flags & 1 == 0 {
        return;
    }
    let base = (u64_at(rec, 0x20) & 0xFFFF_FFFF_FFFF) as u32;
    let owner = if base == 0 { n } else { base };
    let mut r = Rec {
        flags: USED | if flags & 2 != 0 { DIR } else { 0 },
        mtime: NO_TIME,
        ..Default::default()
    };
    // Packed by Windows (CompactOS), which hides from programs how the file is kept.
    let mut packed = false;
    for a in attrs(rec) {
        match a.kind {
            STANDARD_INFORMATION => {
                let c = a.content();
                r.mtime = filetime(u64_at(c, 8));
                r.attrs = u32_at(c, 0x20) & attr::KEEP;
            }
            FILE_NAME => {
                let c = a.content();
                // Namespace 2 is the 8.3 alias of another name.
                if c.len() < 0x42 || c[0x41] == 2 {
                    continue;
                }
                let parent = (u64_at(c, 0) & 0xFFFF_FFFF_FFFF) as u32;
                let wide = &c[0x42..c.len().min(0x42 + c[0x40] as usize * 2)];
                name.clear();
                push_wtf8(
                    name,
                    wide.as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| u16::from_le_bytes(*b)),
                );
                part.names.push(owner, parent, name);
            }
            DATA => {
                let Some((size, alloc)) = a.sizes() else {
                    continue;
                };
                if a.name().is_empty() {
                    r.size = size;
                    r.alloc += alloc;
                } else if owner != REC_BADCLUS {
                    // Alternate streams, which include the contents of files packed by Windows
                    // (CompactOS), take space of the same file. $BadClus:$Bad covers the volume.
                    r.alloc += alloc;
                }
            }
            REPARSE_POINT => {
                let tag = u32_at(a.content(), 0);
                // "Name surrogate" tags: symbolic links, junctions and mount points.
                if tag & 0x2000_0000 != 0 {
                    r.flags |= LINK;
                }
                packed |= tag == 0x8000_0017;
            }
            _ if a.nonresident() => part.metadata += a.sizes().map_or(0, |s| s.1),
            _ => {}
        }
    }
    if base == 0 {
        if r.flags & DIR != 0 {
            r.attrs |= attr::DIRECTORY;
        }
        if packed {
            r.attrs &= !PACKED;
        }
        *out = r;
    } else if r.size > 0 || r.alloc > 0 || r.flags & LINK != 0 || packed {
        part.ext.push(Ext {
            base,
            size: r.size,
            alloc: r.alloc,
            link: r.flags & LINK != 0,
            packed,
        });
    }
}

pub fn scan(dev: &Device, root_name: &[u8], progress: &Progress) -> Result<Tree> {
    let mft = open(dev)?;
    let count = mft.size / mft.record as u64;
    ensure!(count > 0 && count < u64::from(u32::MAX), "strange MFT size");
    progress.total.fetch_add(mft.size, Relaxed);

    let per = (CHUNK / mft.record as u64) as usize;
    let mut recs = vec![Rec::default(); count as usize];
    let chunks = recs.len().div_ceil(per);
    // Threads take the chunks in order, so the disk sees one forward sweep.
    let next = AtomicUsize::new(0);
    let slots: Vec<Mutex<&mut [Rec]>> = recs.chunks_mut(per).map(Mutex::new).collect();
    let threads = rayon::current_num_threads().min(chunks);
    let parts: Vec<Result<Vec<(usize, Part)>>> = (0..threads)
        .into_par_iter()
        .with_max_len(1)
        .map(|_| {
            let mut buf = vec![0u8; CHUNK as usize];
            let mut name = Vec::new();
            let mut done = Vec::new();
            loop {
                let c = next.fetch_add(1, Relaxed);
                if c >= chunks {
                    return Ok(done);
                }
                progress.check()?;
                let mut out = slots[c].lock().unwrap_or_else(|e| e.into_inner());
                let len = out.len() * mft.record;
                let first = c * per;
                let mut part = Part::default();
                let base = first as u64 * mft.record as u64;
                let (mut files, mut folders, mut bytes) = (0, 0, 0);
                for span in mft.spans(first, out.len()) {
                    let at = base + (span.start * mft.record) as u64;
                    let buf = &mut buf[..span.len() * mft.record];
                    let ok = mft.read(at, buf).is_ok();
                    for (j, rec) in buf.chunks_exact_mut(mft.record).enumerate() {
                        // A damaged region costs its records, not the whole scan.
                        if !ok && mft.read(at + (j * mft.record) as u64, rec).is_err() {
                            continue;
                        }
                        if !fixup(rec, mft.sector) {
                            continue;
                        }
                        let i = span.start + j;
                        parse(rec, (first + i) as u32, &mut out[i], &mut part, &mut name);
                        let r = &out[i];
                        if r.flags & DIR != 0 {
                            folders += 1;
                        } else if r.flags & USED != 0 {
                            files += 1;
                            bytes += r.alloc;
                        }
                    }
                }
                progress.files.fetch_add(files, Relaxed);
                progress.folders.fetch_add(folders, Relaxed);
                progress.bytes.fetch_add(bytes, Relaxed);
                progress.done.fetch_add(len as u64, Relaxed);
                done.push((c, part));
            }
        })
        .collect();
    drop(slots);

    let mut all = Vec::with_capacity(chunks);
    for p in parts {
        all.extend(p?);
    }
    // Back in MFT order, so the counted name of a hard link is always the same one.
    all.sort_unstable_by_key(|(c, _)| *c);
    let mut extra = Extra::default();
    let mut names = Vec::with_capacity(all.len());
    for (_, p) in all {
        extra.metadata += p.metadata;
        for e in p.ext {
            if let Some(r) = recs.get_mut(e.base as usize) {
                r.size += e.size;
                r.alloc += e.alloc;
                if e.link {
                    r.flags |= LINK;
                }
                if e.packed {
                    r.attrs &= !PACKED;
                }
            }
        }
        names.push(p.names);
    }
    if recs
        .get(REC_ROOT as usize)
        .is_none_or(|r| r.flags & DIR == 0)
    {
        bail!("no root folder in the MFT");
    }
    assemble(
        &recs,
        names,
        REC_ROOT,
        root_name,
        extra,
        separator(root_name),
    )
}

/// `C:\` gives backslashes; an image or a Linux mount point, the ones of its own path.
fn separator(root: &[u8]) -> char {
    if root.contains(&b'\\') || root.get(1) == Some(&b':') {
        '\\'
    } else {
        '/'
    }
}

/// Saves the MFT to a file that [`scan`] can read back.
pub fn dump(dev: &Device, out: &mut dyn Write, progress: &Progress) -> Result<u64> {
    let mft = open(dev)?;
    progress.total.fetch_add(mft.size, Relaxed);
    let mut buf = vec![0u8; CHUNK as usize];
    let mut at = 0;
    while at < mft.size {
        progress.check()?;
        let n = (mft.size - at).min(CHUNK) as usize;
        mft.read(at, &mut buf[..n])?;
        out.write_all(&buf[..n])?;
        at += n as u64;
        progress.done.fetch_add(n as u64, Relaxed);
    }
    Ok(at)
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)]
mod tests {
    use super::*;

    #[test]
    fn free_stretches_are_skipped() {
        let path = std::env::temp_dir().join(format!("spacegrove-spans-{}", std::process::id()));
        std::fs::write(&path, b"x").unwrap();
        let dev = Device::open(&path, false).unwrap();
        let mut mft = Mft {
            dev: &dev,
            runs: Vec::new(),
            size: 0,
            record: 1024,
            sector: 512,
            used: Vec::new(),
        };
        // Without a map, everything.
        assert_eq!(mft.spans(0, 4096), [0..4096]);
        mft.used = vec![0; 1024];
        assert!(mft.spans(0, 4096).is_empty());
        for r in [5, 100, 1001, 8191] {
            mft.used[r / 8] |= 1 << (r % 8);
        }
        // A short gap is read, a long one is not, and the ends are whole blocks.
        assert_eq!(mft.spans(0, 4096), [4..104, 1000..1004]);
        assert_eq!(mft.spans(4096, 4096), [4092..4096]);
        // Records after the end of the map count as used.
        assert_eq!(mft.spans(8192, 10), [0..10]);
        drop(dev);
        std::fs::remove_file(path).unwrap();
    }
}
