//! Drives and mounted file systems, their capacity, and what the process may read.

use std::path::{Path, PathBuf};

use serde::Serialize;

#[derive(Clone, Debug, Default, Serialize)]
pub struct Volume {
    /// `C:\`, `/`, `/home`...
    pub mount: PathBuf,
    /// What to open to read the file system directly.
    pub device: PathBuf,
    pub fs: String,
    pub label: String,
    pub total: u64,
    /// Free for the current user.
    pub free: u64,
    pub used: u64,
    pub removable: bool,
    pub network: bool,
    /// Seeks are expensive: hard disks, and SD cards.
    pub rotational: bool,
    /// The mount shows the file system from its top folder, not a part of it (bind mount).
    pub whole_fs: bool,
    /// The folder of the file system shown at the mount point.
    #[serde(skip)]
    pub inner: PathBuf,
}

/// The volume that holds `path`.
pub fn of(path: &Path) -> Option<Volume> {
    all()
        .into_iter()
        .filter(|v| path.starts_with(&v.mount))
        .max_by_key(|v| v.mount.as_os_str().len())
}

/// The volumes a person would want to scan.
pub fn list() -> Vec<Volume> {
    let mut v: Vec<Volume> = all().into_iter().filter(|v| v.total > 0).collect();
    #[cfg(unix)]
    {
        v.retain(|v| !system_mount(v));
        // One entry per file system: bind mounts and subvolumes show the same space again.
        let mut seen = std::collections::HashSet::new();
        v.sort_by_key(|v| {
            let depth = v.mount.components().count();
            if v.fs == "btrfs" {
                // People use subvolumes, and the top is often mounted in some hidden place.
                (depth > 2, v.inner.as_os_str().len(), depth)
            } else {
                (!v.whole_fs, 0, depth)
            }
        });
        v.retain(|v| seen.insert(v.device.clone()));
    }
    v.sort_by(|a, b| a.mount.cmp(&b.mount));
    v
}

#[cfg(unix)]
fn system_mount(v: &Volume) -> bool {
    const PSEUDO: &[&str] = &[
        "autofs",
        "binfmt_misc",
        "bpf",
        "cgroup",
        "cgroup2",
        "configfs",
        "debugfs",
        "devfs",
        "devpts",
        "devtmpfs",
        "efivarfs",
        "fusectl",
        "hugetlbfs",
        "mqueue",
        "nsfs",
        "overlay",
        "proc",
        "pstore",
        "ramfs",
        "rootfs",
        "securityfs",
        "squashfs",
        "sysfs",
        "tmpfs",
        "tracefs",
        "nullfs",
        "fuse.portal",
        "fuse.gvfsd-fuse",
        "fuse.snapfuse",
    ];
    // An overlay is all there is inside a container.
    if v.mount == Path::new("/") {
        return false;
    }
    PSEUDO.contains(&v.fs.as_str())
        || (cfg!(target_os = "macos")
            && v.mount.starts_with("/System/Volumes")
            && v.mount != Path::new("/System/Volumes/Data"))
}

/// Mount points below the scanned folder, where the walker stops.
#[derive(Default)]
pub struct Boundaries {
    stop: std::collections::HashSet<PathBuf>,
}

impl Boundaries {
    #[cfg(windows)]
    pub fn new(_root: &Path, _cross: bool) -> Self {
        // Mounted folders are reparse points on Windows; the lister already stops there.
        Self::default()
    }

    #[cfg(unix)]
    pub fn new(root: &Path, cross: bool) -> Self {
        let below = mounts::read()
            .into_iter()
            .filter(|m| m.volume.mount != root && m.volume.mount.starts_with(root))
            .collect::<Vec<_>>();
        if !cross {
            return Boundaries {
                stop: below.into_iter().map(|m| m.volume.mount).collect(),
            };
        }
        // Entering other mounts, each file system is still read once: skip the ones without
        // real files and those that show a folder visible elsewhere (bind mounts).
        let all = mounts::read();
        let home = all
            .iter()
            .filter(|m| root.starts_with(&m.volume.mount))
            .max_by_key(|m| m.volume.mount.as_os_str().len())
            .cloned();
        let mut taken: Vec<mounts::Mount> = home.into_iter().collect();
        let mut stop = std::collections::HashSet::new();
        let mut below = below;
        below.sort_by_key(|m| (m.inner.as_os_str().len(), m.volume.mount.as_os_str().len()));
        for m in below {
            let covered = taken
                .iter()
                .any(|t| t.dev == m.dev && m.inner.starts_with(&t.inner));
            if covered || system_mount(&m.volume) {
                stop.insert(m.volume.mount);
            } else {
                taken.push(m);
            }
        }
        Boundaries { stop }
    }

    pub fn stops(&self, folder: &Path, name: &[u8]) -> bool {
        !self.stop.is_empty()
            && self
                .stop
                .contains(&folder.join(crate::tree::os_string(name)))
    }
}

#[cfg(unix)]
fn all() -> Vec<Volume> {
    mounts::read()
        .into_iter()
        .map(|m| {
            let mut v = m.volume;
            if let Some((total, free, used)) = space(&v.mount) {
                (v.total, v.free, v.used) = (total, free, used);
            }
            v
        })
        .collect()
}

#[cfg(unix)]
fn space(path: &Path) -> Option<(u64, u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)] // the widths differ between systems
    let (unit, blocks, bfree, avail) = (
        s.f_frsize as u64,
        s.f_blocks as u64,
        s.f_bfree as u64,
        s.f_bavail as u64,
    );
    Some((
        blocks * unit,
        avail * unit,
        blocks.saturating_sub(bfree) * unit,
    ))
}

#[cfg(target_os = "linux")]
mod mounts {
    use super::*;

    #[derive(Clone)]
    pub struct Mount {
        pub volume: Volume,
        /// `major:minor`.
        pub dev: String,
        /// The folder of the file system shown at the mount point.
        pub inner: PathBuf,
    }

    /// `\040` and similar in the mount tables.
    fn unescape(s: &str) -> PathBuf {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            let octal = (b[i] == b'\\')
                .then(|| s.get(i + 1..i + 4))
                .flatten()
                .and_then(|o| u8::from_str_radix(o, 8).ok());
            match octal {
                Some(c) => {
                    out.push(c);
                    i += 4;
                }
                None => {
                    out.push(b[i]);
                    i += 1;
                }
            }
        }
        PathBuf::from(crate::tree::os_string(&out))
    }

    pub fn read() -> Vec<Mount> {
        let text = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
        parse(&String::from_utf8_lossy(&text))
    }

    pub fn parse(text: &str) -> Vec<Mount> {
        let mut out: Vec<Mount> = Vec::new();
        for line in text.lines() {
            let f: Vec<&str> = line.split(' ').collect();
            let Some(dash) = f.iter().position(|&x| x == "-") else {
                continue;
            };
            if dash < 6 || f.len() < dash + 3 {
                continue;
            }
            let (dev, inner, mount) = (f[2].to_string(), unescape(f[3]), unescape(f[4]));
            let (fs, source) = (f[dash + 1].to_string(), f[dash + 2]);
            let sys = PathBuf::from(format!("/sys/dev/block/{dev}"));
            // `/dev/root` and similar names may not exist; the device number always works.
            let mut device = unescape(source);
            if !device.exists() {
                if let Ok(t) = std::fs::canonicalize(&sys) {
                    if let Some(n) = t.file_name() {
                        device = Path::new("/dev").join(n);
                    }
                }
            }
            let block = |d: &Path| {
                let name = std::fs::canonicalize(d).ok()?;
                let c =
                    std::fs::canonicalize(Path::new("/sys/class/block").join(name.file_name()?));
                c.ok()
            };
            let rotational = block(&device).is_some_and(|b| {
                // SD cards and eMMC do not spin, but they read small scattered blocks as slowly.
                if b.file_name()
                    .is_some_and(|n| n.as_encoded_bytes().starts_with(b"mmcblk"))
                {
                    return true;
                }
                // Virtual disks say that they spin, whatever is below.
                let virtual_disk = [b.join("device/model"), b.join("../device/model")]
                    .iter()
                    .find_map(|p| std::fs::read_to_string(p).ok())
                    .is_some_and(|s| ["Virtual", "QEMU", "VBOX"].iter().any(|v| s.contains(v)));
                if virtual_disk {
                    return false;
                }
                [b.join("queue/rotational"), b.join("../queue/rotational")]
                    .iter()
                    .find_map(|p| std::fs::read_to_string(p).ok())
                    .is_some_and(|s| s.trim() == "1")
            });
            let network = matches!(
                fs.as_str(),
                "nfs" | "nfs4" | "cifs" | "smb3" | "9p" | "fuse.sshfs" | "ceph"
            );
            // A later mount on the same folder hides the earlier one.
            out.retain(|m| m.volume.mount != mount);
            out.push(Mount {
                volume: Volume {
                    whole_fs: inner == Path::new("/"),
                    inner: inner.clone(),
                    mount,
                    device,
                    fs,
                    rotational,
                    network,
                    ..Default::default()
                },
                dev,
                inner,
            });
        }
        out
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
mod mounts {
    use super::*;

    #[derive(Clone)]
    pub struct Mount {
        pub volume: Volume,
        pub dev: String,
        pub inner: PathBuf,
    }

    #[cfg(target_os = "macos")]
    pub fn read() -> Vec<Mount> {
        use std::ffi::CStr;
        let mut list: *mut libc::statfs = std::ptr::null_mut();
        // The list belongs to the C library and is reused by the next call.
        static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let n = unsafe { libc::getmntinfo(&mut list, libc::MNT_NOWAIT) };
        if n <= 0 || list.is_null() {
            return Vec::new();
        }
        let list = unsafe { std::slice::from_raw_parts(list, n as usize) };
        let s = |p: &[libc::c_char]| {
            unsafe { CStr::from_ptr(p.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        };
        list.iter()
            .map(|m| {
                let fs = s(&m.f_fstypename);
                let device = s(&m.f_mntfromname);
                Mount {
                    dev: device.clone(),
                    inner: "/".into(),
                    volume: Volume {
                        mount: s(&m.f_mntonname).into(),
                        device: device.into(),
                        network: matches!(fs.as_str(), "smbfs" | "nfs" | "afpfs" | "webdav"),
                        fs,
                        whole_fs: true,
                        ..Default::default()
                    },
                }
            })
            .collect()
    }

    #[cfg(not(target_os = "macos"))]
    pub fn read() -> Vec<Mount> {
        vec![Mount {
            volume: Volume {
                mount: "/".into(),
                device: "/".into(),
                whole_fs: true,
                ..Default::default()
            },
            dev: String::new(),
            inner: "/".into(),
        }]
    }
}

#[cfg(windows)]
fn all() -> Vec<Volume> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    };
    use windows_sys::Win32::System::WindowsProgramming::{
        DRIVE_CDROM, DRIVE_REMOTE, DRIVE_REMOVABLE,
    };
    let text = |b: &[u16]| {
        String::from_utf16_lossy(&b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())])
    };
    let mask = unsafe { GetLogicalDrives() };
    (0..26u8)
        .filter(|i| mask >> i & 1 == 1)
        .filter_map(|i| {
            let letter = (b'A' + i) as char;
            let root = format!("{letter}:\\");
            let wide: Vec<u16> = root.encode_utf16().chain([0]).collect();
            let kind = unsafe { GetDriveTypeW(wide.as_ptr()) };
            let (mut label, mut fs) = ([0u16; 261], [0u16; 261]);
            let none = std::ptr::null_mut;
            let ok = unsafe {
                GetVolumeInformationW(
                    wide.as_ptr(),
                    label.as_mut_ptr(),
                    261,
                    none(),
                    none(),
                    none(),
                    fs.as_mut_ptr(),
                    261,
                )
            };
            // An empty card reader or DVD drive.
            if ok == 0 && matches!(kind, DRIVE_CDROM | DRIVE_REMOVABLE) {
                return None;
            }
            let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
            unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
            let device = PathBuf::from(format!(r"\\.\{letter}:"));
            let network = kind == DRIVE_REMOTE;
            Some(Volume {
                rotational: !network && seek_penalty(&device),
                mount: root.into(),
                device,
                fs: text(&fs),
                label: text(&label),
                total,
                free: avail,
                used: total.saturating_sub(free),
                removable: kind == DRIVE_REMOVABLE,
                network,
                whole_fs: true,
                inner: PathBuf::new(),
            })
        })
        .collect()
}

/// Whether the disk under a volume has moving heads. Asking needs no privileges.
#[cfg(windows)]
fn seek_penalty(device: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
    use windows_sys::Win32::System::Ioctl::IOCTL_STORAGE_QUERY_PROPERTY;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    let wide: Vec<u16> = device.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        let h = CreateFileW(
            wide.as_ptr(),
            0,
            3,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if h == INVALID_HANDLE_VALUE {
            return false;
        }
        // STORAGE_PROPERTY_QUERY { StorageDeviceSeekPenaltyProperty = 7, PropertyStandardQuery }
        let query = [7u32, 0, 0];
        // DEVICE_SEEK_PENALTY_DESCRIPTOR { Version, Size, IncursSeekPenalty }
        let mut answer = [0u32; 3];
        let mut n = 0;
        let ok = DeviceIoControl(
            h,
            IOCTL_STORAGE_QUERY_PROPERTY,
            query.as_ptr().cast(),
            12,
            answer.as_mut_ptr().cast(),
            12,
            &mut n,
            std::ptr::null_mut(),
        );
        CloseHandle(h);
        ok != 0 && n >= 9 && answer[2] & 0xFF != 0
    }
}

/// Whether file systems can be read directly: administrator on Windows, root elsewhere.
pub fn privileged() -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(windows)]
    {
        unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() != 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_machine_has_volumes() {
        let v = list();
        assert!(!v.is_empty());
        assert!(v.iter().all(|v| v.total >= v.used));
        let here = of(&std::env::temp_dir()).unwrap();
        assert!(!here.mount.as_os_str().is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mount_table() {
        let t = "25 1 8:2 / / rw - ext4 /dev/none1 rw\n\
                 30 25 0:44 /@/homes /my\\040home rw shared:5 - btrfs /dev/none2 rw\n\
                 31 25 8:2 /var/lib /bind rw - ext4 /dev/none1 rw\n";
        let m = mounts::parse(t);
        assert_eq!(m.len(), 3);
        assert_eq!(m[1].volume.mount, Path::new("/my home"));
        assert!(m[0].volume.whole_fs && !m[1].volume.whole_fs);
        assert_eq!(m[2].inner, Path::new("/var/lib"));
    }
}
