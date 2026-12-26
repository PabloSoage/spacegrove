//! The folder walker: lists folders in parallel with the call that returns the most per request.
//!
//! - Linux: `getdents64` + `statx` relative to the open folder.
//! - macOS: `getattrlistbulk`, names and sizes together.
//! - Windows: `GetFileInformationByHandleEx(FileIdBothDirectoryInfo)`, names, sizes, allocated
//!   sizes and file ids together, without opening any file.
//! - Other Unix systems: the standard library.
//!
//! Links are never followed, and a file with several names is counted once.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use rayon::prelude::*;

use super::{Excluder, Options, Progress};
use crate::tree::{Builder, Entry, Tree, DIR, LINK, MOUNT, NONE, NO_TIME, UNREADABLE};
use crate::volumes::Boundaries;

/// What a lister reports for each item.
struct Item<'a> {
    name: &'a [u8],
    /// `DIR`, `LINK` or 0.
    flags: u16,
    attrs: u32,
    size: u64,
    alloc: u64,
    mtime: i64,
    /// (device, file id) when the file may have other names.
    id: Option<(u64, u64)>,
}

/// What opening a folder says about itself; `None` where the parent's listing already told it.
#[derive(Default)]
struct SelfInfo {
    mtime: Option<i64>,
}

#[derive(Default)]
struct Out {
    names: Vec<u8>,
    files: Vec<Entry>,
    folders: Vec<(u32, Entry)>,
    /// Device, file id and position in `files`.
    links: Vec<(u64, u64, u32)>,
    buf: Vec<u8>,
}

struct Ctx<'a> {
    outs: Vec<Mutex<Out>>,
    next: AtomicU32,
    progress: &'a Progress,
    bounds: Boundaries,
    exclude: Excluder,
}

struct Job {
    index: u32,
    parent: u32,
    path: PathBuf,
    name: Vec<u8>,
    attrs: u32,
    mtime: i64,
}

pub fn walk(root: &Path, opts: &Options, progress: &Progress) -> Result<Tree> {
    let threads = if opts.threads > 0 {
        opts.threads
    } else {
        // Folder listings wait for the disk as much as for the CPU.
        std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .clamp(4, 64)
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("walk-{i}"))
        .build()?;
    let ctx = Ctx {
        outs: (0..threads).map(|_| Mutex::default()).collect(),
        next: AtomicU32::new(1),
        progress,
        bounds: Boundaries::new(root, opts.cross_mounts),
        exclude: Excluder::new(&opts.exclude),
    };
    let first = Job {
        index: 0,
        parent: NONE,
        path: root.to_path_buf(),
        name: root.as_os_str().as_encoded_bytes().to_vec(),
        attrs: 0x10,
        mtime: NO_TIME,
    };
    pool.scope(|s| visit(s, &ctx, first));
    progress.check()?;
    let count = ctx.next.into_inner();
    let outs: Vec<Out> = ctx
        .outs
        .into_iter()
        .map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner()))
        .collect();
    Ok(pool.install(|| merge(outs, count)))
}

fn visit<'s>(scope: &rayon::Scope<'s>, ctx: &'s Ctx<'_>, job: Job) {
    if ctx.progress.cancelled() {
        return;
    }
    let me = rayon::current_thread_index().unwrap_or(0);
    // Only this thread uses this slot; the lock is never contended.
    let mut out = ctx.outs[me].lock().unwrap_or_else(|e| e.into_inner());
    let out = &mut *out;
    let mut buf = std::mem::take(&mut out.buf);
    let path = Arc::new(job.path);
    let (mut files, mut folders, mut bytes) = (0u64, 0u64, 0u64);
    let mut on_item = |it: Item| {
        let full = || path.join(crate::tree::os_string(it.name));
        if !ctx.exclude.is_empty()
            && ctx.exclude.matches(&String::from_utf8_lossy(it.name), || {
                full().to_string_lossy().into_owned()
            })
        {
            return;
        }
        let off = out.names.len() as u32;
        let entry = Entry {
            parent: job.index,
            name_off: off,
            name_len: it.name.len() as u16,
            flags: it.flags,
            attrs: it.attrs,
            size: it.size,
            alloc: it.alloc,
            mtime: it.mtime,
        };
        if it.flags & DIR == 0 {
            out.names.extend_from_slice(it.name);
            files += 1;
            bytes += it.alloc;
            if let Some((dev, ino)) = it.id {
                out.links.push((dev, ino, out.files.len() as u32));
            }
            out.files.push(entry);
            return;
        }
        folders += 1;
        let index = ctx.next.fetch_add(1, Relaxed);
        let stop = it.flags & LINK != 0;
        let mounted = !stop && ctx.bounds.stops(&path, it.name);
        if stop || mounted {
            out.names.extend_from_slice(it.name);
            let flags = it.flags | if mounted { MOUNT } else { 0 };
            out.folders.push((index, Entry { flags, ..entry }));
            return;
        }
        let child = Job {
            index,
            parent: job.index,
            path: full(),
            name: it.name.to_vec(),
            attrs: it.attrs,
            mtime: it.mtime,
        };
        scope.spawn(move |s| visit(s, ctx, child));
    };
    let result = sys::list(&path, job.index == 0, &mut buf, &mut on_item);
    let (info, bad) = match result {
        Ok(i) => (i, false),
        Err(_) => (SelfInfo::default(), true),
    };
    let off = out.names.len() as u32;
    out.names.extend_from_slice(&job.name);
    out.folders.push((
        job.index,
        Entry {
            parent: job.parent,
            name_off: off,
            name_len: job.name.len() as u16,
            flags: DIR | if bad { UNREADABLE } else { 0 },
            attrs: job.attrs,
            size: 0,
            alloc: 0,
            mtime: info.mtime.unwrap_or(job.mtime),
        },
    ));
    out.buf = buf;
    ctx.progress.files.fetch_add(files, Relaxed);
    ctx.progress.folders.fetch_add(folders, Relaxed);
    ctx.progress.bytes.fetch_add(bytes, Relaxed);
}

/// Joins what the threads found: folders first, at their own index, then the files.
fn merge(outs: Vec<Out>, folders: u32) -> Tree {
    let folders = folders as usize;
    let files: usize = outs.iter().map(|o| o.files.len()).sum();
    let blank = Entry {
        parent: NONE,
        name_off: 0,
        name_len: 0,
        flags: DIR,
        attrs: 0,
        size: 0,
        alloc: 0,
        mtime: NO_TIME,
    };
    let mut b = Builder {
        entries: vec![blank; folders],
        ..Default::default()
    };
    b.entries.reserve_exact(files);
    b.names
        .reserve_exact(outs.iter().map(|o| o.names.len()).sum());
    let mut links: Vec<(u64, u64, u32)> = Vec::new();
    for o in outs {
        let base = b.names.len() as u32;
        b.names.extend_from_slice(&o.names);
        for (i, mut e) in o.folders {
            e.name_off += base;
            b.extra.unreadable += u64::from(e.flags & UNREADABLE != 0);
            b.entries[i as usize] = e;
        }
        let first = b.entries.len() as u32;
        b.entries.extend(o.files.into_iter().map(|mut e| {
            e.name_off += base;
            e
        }));
        links.extend(o.links.into_iter().map(|(d, i, at)| (d, i, first + at)));
    }
    links.par_sort_unstable();
    b.count_once(
        links
            .chunk_by(|a, b| (a.0, a.1) == (b.0, b.1))
            .map(|g| g.iter().map(|l| l.2)),
    );
    b.finish(std::path::MAIN_SEPARATOR)
}

#[cfg(windows)]
mod sys {
    use super::*;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FileIdBothDirectoryInfo, GetCompressedFileSizeW, GetFileInformationByHandleEx,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_BOTH_DIR_INFO, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    use crate::tree::{attr, push_wtf8};

    /// `\\?\` lifts the 260 character limit and leaves names like `con` or `x.` alone.
    pub fn verbatim(path: &Path) -> Vec<u16> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        let s = |t: &str| t.encode_utf16().collect::<Vec<u16>>();
        let mut out = if wide.starts_with(&s(r"\\?\")) || wide.starts_with(&s(r"\\.\")) {
            Vec::new()
        } else if wide.starts_with(&s(r"\\")) {
            let mut v = s(r"\\?\UNC\");
            v.extend_from_slice(&wide[2..]);
            v.push(0);
            return v;
        } else {
            s(r"\\?\")
        };
        out.extend_from_slice(&wide);
        out.push(0);
        out
    }

    /// Offline, recall on open, recall on data access: files that live in the cloud.
    const CLOUD: u32 = 0x44_1000;

    fn packed_size(path: &Path) -> u64 {
        let wide = verbatim(path);
        let mut high = 0;
        let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
        if low == u32::MAX && unsafe { GetLastError() } != 0 {
            return 0;
        }
        u64::from(high) << 32 | u64::from(low)
    }

    struct Handle(windows_sys::Win32::Foundation::HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    pub fn list(
        path: &Path,
        _root: bool,
        buf: &mut Vec<u8>,
        f: &mut dyn FnMut(Item),
    ) -> io::Result<SelfInfo> {
        const SIZE: usize = 128 << 10;
        // Eight bytes of slack: the records must start at an aligned address.
        buf.resize(SIZE + 8, 0);
        let pad = buf.as_ptr().align_offset(8);
        let buf = &mut buf[pad..pad + SIZE];
        let wide = verbatim(path);
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let h = Handle(h);
        let mut name = Vec::with_capacity(256);
        loop {
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    h.0,
                    FileIdBothDirectoryInfo,
                    buf.as_mut_ptr().cast(),
                    SIZE as u32,
                )
            };
            if ok == 0 {
                return match unsafe { GetLastError() } {
                    // Some file systems say "not found" for an empty root.
                    ERROR_NO_MORE_FILES | ERROR_FILE_NOT_FOUND => Ok(SelfInfo::default()),
                    e => Err(io::Error::from_raw_os_error(e as i32)),
                };
            }
            let mut at = 0;
            loop {
                let head = std::mem::offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
                // The kernel wrote whole, 8-byte aligned records; the header always fits.
                let e = unsafe { &*buf.as_ptr().add(at).cast::<FILE_ID_BOTH_DIR_INFO>() };
                let len = (e.FileNameLength / 2) as usize;
                let wide = unsafe {
                    std::slice::from_raw_parts(buf.as_ptr().add(at + head).cast::<u16>(), len)
                };
                if wide != [46] && wide != [46, 46] {
                    name.clear();
                    push_wtf8(&mut name, wide.iter().copied());
                    let a = e.FileAttributes;
                    let dir = a & attr::DIRECTORY != 0;
                    // With a reparse point, EaSize is its tag. Only links are skipped: cloud
                    // folders (OneDrive) are reparse points too, and have real contents.
                    let link = a & attr::REPARSE != 0 && e.EaSize & 0x2000_0000 != 0;
                    let t = e.LastWriteTime;
                    let size = if dir { 0 } else { e.EndOfFile as u64 };
                    let mut alloc = if dir { 0 } else { e.AllocationSize as u64 };
                    if alloc % 512 != 0 || alloc < 1024 {
                        // The contents are inside the MFT record and take no clusters: the size
                        // reported is only rounded to 8 bytes.
                        alloc = 0;
                    }
                    if alloc == 0
                        && size > 4096
                        && !link
                        && a & (attr::SPARSE | attr::COMPRESSED | CLOUD) == 0
                    {
                        // Packed by CompactOS: the listing does not know what it takes.
                        alloc = packed_size(&path.join(crate::tree::os_string(&name)));
                    }
                    f(Item {
                        name: &name,
                        flags: if dir { DIR } else { 0 } | if link { LINK } else { 0 },
                        attrs: a & attr::KEEP,
                        size,
                        alloc,
                        mtime: if t == 0 {
                            NO_TIME
                        } else {
                            t / 10_000_000 - 11_644_473_600
                        },
                        id: (!dir && e.FileId != 0).then_some((0, e.FileId as u64)),
                    });
                }
                if e.NextEntryOffset == 0 {
                    break;
                }
                at += e.NextEntryOffset as usize;
            }
        }
    }
}

#[cfg(unix)]
fn cstr(path: &Path) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    Ok(std::ffi::CString::new(path.as_os_str().as_bytes())?)
}

/// The Windows attribute that says the closest thing to a Unix mode.
#[cfg(unix)]
pub fn unix_attrs(name: &[u8], mode: u32) -> u32 {
    use crate::tree::attr;
    let mut a = 0;
    if mode & 0o200 == 0 {
        a |= attr::READONLY;
    }
    if name.first() == Some(&b'.') {
        a |= attr::HIDDEN;
    }
    match mode & 0o170000 {
        0o040000 => a |= attr::DIRECTORY,
        0o120000 => a |= attr::REPARSE,
        _ => {}
    }
    a
}

#[cfg(target_os = "linux")]
mod sys {
    use super::*;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    use crate::tree::attr;

    pub fn list(
        path: &Path,
        root: bool,
        buf: &mut Vec<u8>,
        f: &mut dyn FnMut(Item),
    ) -> io::Result<SelfInfo> {
        let c = cstr(path)?;
        let mut flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NONBLOCK;
        if !root {
            flags |= libc::O_NOFOLLOW;
        }
        // O_NOATIME avoids a write per folder, but only its owner and root may ask for it.
        let mut fd = unsafe { libc::open(c.as_ptr(), flags | libc::O_NOATIME) };
        if fd < 0 {
            fd = unsafe { libc::open(c.as_ptr(), flags) };
        }
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let mtime = (unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } == 0).then_some(st.st_mtime);

        // First the names, then the details in inode order: on spinning disks that turns
        // random reads into nearly sequential ones.
        const SIZE: usize = 64 << 10;
        buf.clear();
        loop {
            let at = buf.len();
            buf.resize(at + SIZE, 0);
            let n = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    fd.as_raw_fd(),
                    buf.as_mut_ptr().add(at),
                    SIZE,
                )
            };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            buf.truncate(at + n as usize);
            if n == 0 {
                break;
            }
        }
        let mut items: Vec<(u64, u32)> = Vec::new();
        let mut at = 0;
        while at + 19 <= buf.len() {
            let ino = u64::from_ne_bytes(buf[at..at + 8].try_into().unwrap());
            let len = u16::from_ne_bytes([buf[at + 16], buf[at + 17]]) as usize;
            let kind = buf[at + 18];
            let name = name_at(buf, at);
            if name != b"." && name != b".." {
                if kind == libc::DT_DIR {
                    // Its own date is read when it is opened.
                    f(Item {
                        name,
                        flags: DIR,
                        attrs: unix_attrs(name, 0o040700),
                        size: 0,
                        alloc: 0,
                        mtime: NO_TIME,
                        id: None,
                    });
                } else {
                    items.push((ino, at as u32));
                }
            }
            if len == 0 {
                break;
            }
            at += len;
        }
        items.sort_unstable();
        for (_, at) in items {
            let name = name_at(buf, at as usize);
            // The name is followed by its NUL in the buffer.
            let ptr = name.as_ptr().cast();
            let mut sx: libc::statx = unsafe { std::mem::zeroed() };
            let r = unsafe {
                libc::statx(
                    fd.as_raw_fd(),
                    ptr,
                    libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT | libc::AT_STATX_DONT_SYNC,
                    libc::STATX_BASIC_STATS,
                    &mut sx,
                )
            };
            if r != 0 {
                // Deleted meanwhile, or no permission to look.
                if io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
                    continue;
                }
                f(Item {
                    name,
                    flags: UNREADABLE,
                    attrs: 0,
                    size: 0,
                    alloc: 0,
                    mtime: NO_TIME,
                    id: None,
                });
                continue;
            }
            let mode = u32::from(sx.stx_mode);
            let mut attrs = unix_attrs(name, mode);
            if sx.stx_attributes & libc::STATX_ATTR_COMPRESSED as u64 != 0 {
                attrs |= attr::COMPRESSED;
            }
            if sx.stx_attributes & libc::STATX_ATTR_ENCRYPTED as u64 != 0 {
                attrs |= attr::ENCRYPTED;
            }
            let kind = mode & libc::S_IFMT;
            let dir = kind == libc::S_IFDIR;
            f(Item {
                name,
                flags: match kind {
                    libc::S_IFDIR => DIR,
                    libc::S_IFLNK => LINK,
                    _ => 0,
                },
                attrs,
                size: if dir { 0 } else { sx.stx_size },
                alloc: if dir { 0 } else { sx.stx_blocks * 512 },
                mtime: sx.stx_mtime.tv_sec,
                id: (!dir && sx.stx_nlink > 1).then_some((
                    u64::from(sx.stx_dev_major) << 32 | u64::from(sx.stx_dev_minor),
                    sx.stx_ino,
                )),
            });
        }
        Ok(SelfInfo { mtime })
    }

    fn name_at(buf: &[u8], at: usize) -> &[u8] {
        let rest = &buf[at + 19..];
        &rest[..rest.iter().position(|&b| b == 0).unwrap_or(rest.len())]
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use super::*;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    use crate::tree::attr;

    /// From `sys/attr.h`; the libc crate does not have it.
    const ATTR_CMN_ERROR: u32 = 0x2000_0000;

    const VDIR: u32 = 2;
    const VLNK: u32 = 5;
    const UF_COMPRESSED: u32 = 0x20;
    const UF_HIDDEN: u32 = 0x8000;
    const SF_DATALESS: u32 = 0x4000_0000;

    const CMN: u32 = libc::ATTR_CMN_RETURNED_ATTRS
        | ATTR_CMN_ERROR
        | libc::ATTR_CMN_NAME
        | libc::ATTR_CMN_DEVID
        | libc::ATTR_CMN_OBJTYPE
        | libc::ATTR_CMN_MODTIME
        | libc::ATTR_CMN_FLAGS
        | libc::ATTR_CMN_FILEID;
    const FILE: u32 =
        libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_TOTALSIZE | libc::ATTR_FILE_ALLOCSIZE;

    struct Cursor<'a> {
        b: &'a [u8],
        at: usize,
    }
    impl Cursor<'_> {
        fn u32(&mut self) -> u32 {
            let v = self.b.get(self.at..self.at + 4);
            self.at += 4;
            v.map_or(0, |s| u32::from_ne_bytes(s.try_into().unwrap()))
        }
        fn u64(&mut self) -> u64 {
            let v = self.b.get(self.at..self.at + 8);
            self.at += 8;
            v.map_or(0, |s| u64::from_ne_bytes(s.try_into().unwrap()))
        }
    }

    pub fn list(
        path: &Path,
        root: bool,
        buf: &mut Vec<u8>,
        f: &mut dyn FnMut(Item),
    ) -> io::Result<SelfInfo> {
        let c = cstr(path)?;
        let mut flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        if !root {
            flags |= libc::O_NOFOLLOW;
        }
        let fd = unsafe { libc::open(c.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let mtime = (unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } == 0).then_some(st.st_mtime);

        let mut want: libc::attrlist = unsafe { std::mem::zeroed() };
        want.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
        want.commonattr = CMN;
        want.fileattr = FILE;
        buf.resize(256 << 10, 0);
        loop {
            let n = unsafe {
                libc::getattrlistbulk(
                    fd.as_raw_fd(),
                    (&raw mut want).cast(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    0,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            if n == 0 {
                return Ok(SelfInfo { mtime });
            }
            let mut start = 0;
            for _ in 0..n {
                let Some(len) = buf.get(start..start + 4) else {
                    break;
                };
                let len = u32::from_ne_bytes(len.try_into().unwrap()) as usize;
                let Some(rec) = buf.get(start..start + len) else {
                    break;
                };
                if len < 24 {
                    break;
                }
                item(rec, f);
                start += len;
            }
        }
    }

    /// The attributes come in the order of their bits, except the two that go first.
    fn item(rec: &[u8], f: &mut dyn FnMut(Item)) {
        let mut c = Cursor { b: rec, at: 4 };
        let common = c.u32();
        let _volume = c.u32();
        let _dir = c.u32();
        let file = c.u32();
        let _fork = c.u32();
        let has = |bit| common & bit != 0;
        let failed = has(ATTR_CMN_ERROR) && c.u32() != 0;
        let mut name: &[u8] = &[];
        if has(libc::ATTR_CMN_NAME) {
            let base = c.at;
            let off = c.u32() as i32 as isize;
            let len = c.u32() as usize;
            let from = (base as isize + off) as usize;
            // The length includes the final NUL.
            name = rec.get(from..from + len.saturating_sub(1)).unwrap_or(&[]);
        }
        if name.is_empty() {
            return;
        }
        let dev = if has(libc::ATTR_CMN_DEVID) {
            c.u32()
        } else {
            0
        };
        let kind = if has(libc::ATTR_CMN_OBJTYPE) {
            c.u32()
        } else {
            0
        };
        let mtime = if has(libc::ATTR_CMN_MODTIME) {
            let t = c.u64() as i64;
            c.u64();
            t
        } else {
            NO_TIME
        };
        let flags = if has(libc::ATTR_CMN_FLAGS) {
            c.u32()
        } else {
            0
        };
        let ino = if has(libc::ATTR_CMN_FILEID) {
            c.u64()
        } else {
            0
        };
        let has = |bit| file & bit != 0;
        let links = if has(libc::ATTR_FILE_LINKCOUNT) {
            c.u32()
        } else {
            1
        };
        let size = if has(libc::ATTR_FILE_TOTALSIZE) {
            c.u64()
        } else {
            0
        };
        let alloc = if has(libc::ATTR_FILE_ALLOCSIZE) {
            c.u64()
        } else {
            0
        };
        let dir = kind == VDIR;
        let mut attrs = unix_attrs(name, if dir { 0o040700 } else { 0o200 });
        for (bit, a) in [
            (UF_COMPRESSED, attr::COMPRESSED),
            (UF_HIDDEN, attr::HIDDEN),
            (SF_DATALESS, attr::OFFLINE),
        ] {
            if flags & bit != 0 {
                attrs |= a;
            }
        }
        f(Item {
            name,
            flags: match kind {
                VDIR => DIR,
                VLNK => LINK,
                _ => 0,
            } | if failed { UNREADABLE } else { 0 },
            attrs,
            size,
            alloc,
            mtime,
            id: (!dir && links > 1).then_some((u64::from(dev), ino)),
        });
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
mod sys {
    use super::*;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    pub fn list(
        path: &Path,
        _root: bool,
        _buf: &mut Vec<u8>,
        f: &mut dyn FnMut(Item),
    ) -> io::Result<SelfInfo> {
        let mtime = std::fs::metadata(path).ok().map(|m| m.mtime());
        for e in std::fs::read_dir(path)? {
            let e = e?;
            let Ok(m) = e.metadata() else { continue };
            let name = e.file_name();
            let name = name.as_bytes();
            let dir = m.is_dir();
            f(Item {
                name,
                flags: if dir {
                    DIR
                } else if m.is_symlink() {
                    LINK
                } else {
                    0
                },
                attrs: unix_attrs(name, m.mode()),
                size: if dir { 0 } else { m.size() },
                alloc: if dir { 0 } else { m.blocks() * 512 },
                mtime: m.mtime(),
                id: (!dir && m.nlink() > 1).then_some((m.dev(), m.ino())),
            });
        }
        Ok(SelfInfo { mtime })
    }
}

#[cfg(windows)]
pub use sys::verbatim;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::HARDLINK;
    use std::fs;

    fn scan(p: &Path, o: &Options) -> Tree {
        walk(&super::super::absolute(p), o, &Progress::default()).unwrap()
    }

    #[test]
    fn walks_a_folder() {
        let dir = std::env::temp_dir().join(format!("spacegrove-walk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a/b")).unwrap();
        fs::create_dir_all(dir.join("skip")).unwrap();
        fs::write(dir.join("a/one.bin"), vec![1u8; 100_000]).unwrap();
        fs::write(dir.join("a/b/ñ 日本.txt"), b"hello").unwrap();
        fs::write(dir.join("skip/x"), b"xx").unwrap();
        fs::hard_link(dir.join("a/one.bin"), dir.join("zz.bin")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&dir, dir.join("loop")).unwrap();

        let t = scan(&dir, &Options::default());
        let r = *t.root();
        let links = u32::from(cfg!(unix));
        assert_eq!((r.files, r.folders), (4 + links, 3));
        assert_eq!(t.extra.unreadable, 0);
        let find = |p: &str| {
            let p = dir
                .join(p)
                .to_string_lossy()
                .replace('/', std::path::MAIN_SEPARATOR_STR);
            let p = super::super::absolute(&dir).join(Path::new(&p).strip_prefix(&dir).unwrap());
            t.find(&p.to_string_lossy())
                .unwrap_or_else(|| panic!("{p:?} not found"))
        };
        let (one, zz) = (*t.node(find("a/one.bin")), *t.node(find("zz.bin")));
        assert_eq!((one.size, zz.size), (100_000, 100_000));
        assert!(!one.has(HARDLINK) && zz.has(HARDLINK));
        assert!(one.alloc >= 100_000 && r.alloc < 200_000);
        assert_eq!(t.node(find("a/b/ñ 日本.txt")).size, 5);
        assert_eq!(
            fs::read(t.os_path(find("a/b/ñ 日本.txt"))).unwrap(),
            b"hello"
        );

        let o = Options {
            exclude: vec![
                "sk*p".into(),
                dir.join("a").join("b").to_string_lossy().into(),
            ],
            ..Default::default()
        };
        // The temporary folder may be reached through a link, as in macOS.
        let r = *scan(&fs::canonicalize(&dir).unwrap(), &o).root();
        assert!(r.folders <= 2 && r.folders >= 1);
        fs::remove_dir_all(&dir).unwrap();
    }
}
