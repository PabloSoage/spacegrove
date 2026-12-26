//! Scanning: picks the fastest reader for each path.
//!
//! - **Raw readers** take the file table straight from the file system and need privileges:
//!   the NTFS MFT ([`ntfs`]), ext2/3/4 inode tables ([`ext4`]) and btrfs trees ([`btrfs`]).
//! - **The walker** ([`walk`]) lists folders in parallel with the bulk call of each system and
//!   works everywhere.

#[cfg(target_os = "linux")]
pub mod btrfs;
pub mod ext4;
pub mod ntfs;
pub mod raw;
pub mod walk;

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::tree::{self, Tree};
use crate::volumes;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Method {
    /// The file table when it is a whole file system and there are privileges; else, walk.
    #[default]
    Auto,
    /// The file table, or an error.
    Raw,
    /// Always list folders.
    Walk,
}

#[derive(Clone, Debug, Default)]
pub struct Options {
    pub method: Method,
    /// 0 picks a number for this machine.
    pub threads: usize,
    /// Enter other file systems mounted below the scanned folder.
    pub cross_mounts: bool,
    /// Names or full paths (when they contain a separator) to leave out, with `*` and `?`.
    pub exclude: Vec<String>,
}

/// Counters shared with whoever is watching the scan.
#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub folders: AtomicU64,
    pub bytes: AtomicU64,
    /// Bytes of file table read, and in total; zero when walking.
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub cancel: AtomicBool,
}

impl Progress {
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Relaxed)
    }
    pub fn check(&self) -> Result<()> {
        if self.cancelled() {
            bail!("cancelled");
        }
        Ok(())
    }
    /// Between 0 and 1, when the total is known.
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total.load(Relaxed);
        (total > 0).then(|| (self.done.load(Relaxed) as f32 / total as f32).min(1.0))
    }
}

pub struct Scan {
    pub tree: Tree,
    /// How each path was read: `NTFS MFT`, `ext4 inode tables`, `folder walk`...
    pub methods: Vec<String>,
    /// Why a faster reader was not used, and similar.
    pub notes: Vec<String>,
    pub elapsed: Duration,
}

/// Scans one or more folders, drives, block devices or saved files.
pub fn scan(paths: &[PathBuf], opts: &Options, progress: &Progress) -> Result<Scan> {
    let started = Instant::now();
    let mut trees = Vec::new();
    let mut methods = Vec::new();
    let mut notes = Vec::new();
    for p in without_nested(paths) {
        let (tree, method) = scan_one(&p, opts, progress, &mut notes)
            .with_context(|| format!("cannot scan {}", p.display()))?;
        trees.push(tree);
        methods.push(method);
    }
    let tree = match trees.len() {
        0 => bail!("nothing to scan"),
        1 => trees.remove(0),
        _ => Tree::group(trees),
    };
    methods.dedup();
    Ok(Scan {
        tree,
        methods,
        notes,
        elapsed: started.elapsed(),
    })
}

/// Drops the paths that are inside another one, which would be counted twice.
fn without_nested(paths: &[PathBuf]) -> Vec<PathBuf> {
    let full: Vec<PathBuf> = paths.iter().map(|p| absolute(p)).collect();
    let mut out: Vec<PathBuf> = Vec::new();
    for (i, p) in full.iter().enumerate() {
        let nested = full
            .iter()
            .enumerate()
            .any(|(j, q)| (p != q && p.starts_with(q)) || (p == q && j < i));
        if !nested {
            out.push(p.clone());
        }
    }
    out
}

/// `C:\PROGRA~1` is `C:\Program Files`: the file table is searched by the long names.
#[cfg(windows)]
fn long_name(p: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;
    if !p.as_os_str().as_encoded_bytes().contains(&b'~') {
        return None;
    }
    let from = walk::verbatim(p);
    let mut to = vec![0u16; 32768];
    let n = unsafe { GetLongPathNameW(from.as_ptr(), to.as_mut_ptr(), to.len() as u32) } as usize;
    (n > 0 && n < to.len()).then(|| std::ffi::OsString::from_wide(&to[..n]).into())
}

/// Absolute path without `.`, `..` or the `\\?\` prefix; `C:` means the whole drive.
pub fn absolute(p: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        let s = s.trim_end_matches('"');
        if s.len() == 2 && s.ends_with(':') {
            return PathBuf::from(format!("{}\\", s.to_uppercase()));
        }
        if s.starts_with(r"\\.\") {
            return PathBuf::from(s);
        }
        let full = std::path::absolute(s).unwrap_or_else(|_| p.to_path_buf());
        let full = long_name(&full).unwrap_or(full);
        let f = full.to_string_lossy();
        let f = match f.strip_prefix(r"\\?\UNC\") {
            Some(rest) => format!(r"\\{rest}"),
            None => f.strip_prefix(r"\\?\").unwrap_or(&f).to_string(),
        };
        // `std::path::absolute` keeps a trailing separator; only a drive root needs it.
        let t = f.trim_end_matches('\\');
        PathBuf::from(if t.ends_with(':') {
            format!("{t}\\")
        } else {
            t.to_string()
        })
    }
    #[cfg(not(windows))]
    {
        std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
    }
}

fn scan_one(
    path: &Path,
    opts: &Options,
    progress: &Progress,
    notes: &mut Vec<String>,
) -> Result<(Tree, String)> {
    let meta = std::fs::metadata(path);
    let device = is_device(path);
    if device || meta.as_ref().is_ok_and(|m| m.is_file()) {
        return open_file(path, device, opts, progress);
    }
    if let Err(e) = meta {
        // A folder that cannot be opened is still reported by the walker; a missing one is not.
        if e.kind() == std::io::ErrorKind::NotFound {
            bail!("no such folder");
        }
    }
    if opts.method != Method::Walk {
        match raw_folder(path, opts, progress) {
            Ok(Some((tree, method))) => return Ok((exclude(tree, opts), method)),
            Ok(None) => {}
            Err(e) => {
                progress.check()?;
                if opts.method == Method::Raw {
                    return Err(e);
                }
                notes.push(format!(
                    "{}: listing folders instead ({e:#})",
                    path.display()
                ));
            }
        }
        if opts.method == Method::Raw {
            bail!("no direct reader for this file system");
        }
    }
    let tree = walk::walk(path, opts, progress)?;
    Ok((tree, "folder walk".into()))
}

fn is_device(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(path).is_ok_and(|m| m.file_type().is_block_device())
    }
    #[cfg(windows)]
    {
        path.to_string_lossy().starts_with(r"\\.\")
    }
}

/// A disk image, a block device, a saved MFT or a CSV export.
fn open_file(
    path: &Path,
    device: bool,
    opts: &Options,
    progress: &Progress,
) -> Result<(Tree, String)> {
    let name = path.to_string_lossy().into_owned();
    let mut head = vec![0u8; 4096];
    let mut n = 0;
    {
        let mut f = File::open(path)?;
        while n < head.len() {
            match f.read(&mut head[n..])? {
                0 => break,
                k => n += k,
            }
        }
    }
    head.truncate(n);
    if head.get(3..11) == Some(b"NTFS    ") || head.starts_with(b"FILE") {
        let dev = raw::Device::open(path, false)?;
        let tree = ntfs::scan(&dev, name.as_bytes(), progress)?;
        return Ok((exclude(tree, opts), "NTFS MFT".into()));
    }
    if head.get(1080..1082) == Some(&[0x53, 0xEF]) {
        let dev = raw::Device::open(path, false)?;
        let tree = ext4::scan(&dev, name.as_bytes(), progress)?;
        return Ok((exclude(tree, opts), "ext4 inode tables".into()));
    }
    if device {
        bail!("neither NTFS nor ext2/3/4: mount it and scan the folder");
    }
    let tree = crate::csv::import(path)?;
    Ok((tree, "CSV file".into()))
}

/// The raw reader for a folder. `None` when the walker is the right choice.
fn raw_folder(path: &Path, opts: &Options, progress: &Progress) -> Result<Option<(Tree, String)>> {
    let force = opts.method == Method::Raw;
    if !force && !volumes::privileged() {
        return Ok(None);
    }
    if opts.cross_mounts && !force {
        return Ok(None);
    }
    let Some(vol) = volumes::of(path) else {
        return Ok(None);
    };
    let whole = vol.mount == path;
    if !whole && !force {
        return Ok(None);
    }
    let base = vol.mount.to_string_lossy().into_owned();
    let (tree, method) = match vol.fs.to_lowercase().as_str() {
        "ntfs" | "ntfs3" | "fuseblk" | "ntfs-3g" => {
            let dev = raw::Device::open(&vol.device, vol.rotational)?;
            (
                ntfs::scan(&dev, base.as_bytes(), progress)?,
                "NTFS MFT".to_string(),
            )
        }
        // On SSDs the kernel lists folders faster than the tables can be read.
        "ext4" | "ext3" | "ext2" if vol.whole_fs && (force || vol.rotational) => {
            let dev = raw::Device::open(&vol.device, vol.rotational)?;
            (
                ext4::scan(&dev, base.as_bytes(), progress)?,
                "ext4 inode tables".to_string(),
            )
        }
        #[cfg(target_os = "linux")]
        "btrfs" => {
            // Reads the subvolume that holds the folder; no need to go through its mount point.
            if let Some(tree) = btrfs::scan(path, opts.threads, progress)? {
                return Ok(Some((tree, "btrfs tree search".into())));
            }
            return Ok(None);
        }
        _ => return Ok(None),
    };
    if whole {
        return Ok(Some((tree, method)));
    }
    let id = tree
        .find(&path.to_string_lossy())
        .context("the folder is not in the file table")?;
    Ok(Some((tree.subtree(id), method)))
}

/// Applies `--exclude` to a tree that was read whole.
fn exclude(mut tree: Tree, opts: &Options) -> Tree {
    let m = Excluder::new(&opts.exclude);
    if m.is_empty() {
        return tree;
    }
    let ids: Vec<_> = tree
        .ids()
        .skip(1)
        .filter(|&i| m.matches(&tree.name(i), || tree.path(i)))
        .collect();
    for id in ids {
        tree.remove(id);
    }
    let mut out = tree.subtree(tree::ROOT);
    out.extra = tree.extra;
    out
}

/// The `--exclude` patterns.
#[derive(Default)]
pub struct Excluder {
    names: Vec<regex::Regex>,
    paths: Vec<regex::Regex>,
}

impl Excluder {
    pub fn new(patterns: &[String]) -> Self {
        let mut e = Excluder::default();
        for p in patterns.iter().filter(|p| !p.is_empty()) {
            let is_path = p.contains('/') || p.contains('\\');
            let p = p.trim_end_matches(['/', '\\']);
            let re = crate::filter::glob(p, true);
            if is_path {
                e.paths.push(re);
            } else {
                e.names.push(re);
            }
        }
        e
    }
    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.paths.is_empty()
    }
    pub fn matches(&self, name: &str, path: impl FnOnce() -> String) -> bool {
        self.names.iter().any(|r| r.is_match(name))
            || (!self.paths.is_empty() && {
                let p = path();
                self.paths.iter().any(|r| r.is_match(&p))
            })
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn windows_paths() {
        let long = std::env::var("ProgramFiles").unwrap();
        // Volumes can have short names turned off.
        if Path::new(r"C:\PROGRA~1").exists() {
            assert_eq!(absolute(Path::new(r"C:\PROGRA~1\")), Path::new(&long));
        }
        assert_eq!(absolute(Path::new("c:")), Path::new(r"C:\"));
        assert_eq!(absolute(Path::new(r"\\?\C:\a\")), Path::new(r"C:\a"));
        assert_eq!(absolute(Path::new(r"C:\no~such")), Path::new(r"C:\no~such"));
    }
}
