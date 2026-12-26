//! Actions on files: delete, move to the trash, open, show in the file manager.

use std::path::Path;
use std::process::{Command, Stdio};

#[cfg(all(unix, not(target_os = "macos")))]
use anyhow::bail;
use anyhow::{ensure, Context, Result};

/// Refuses what is never meant: a drive, the root, or the home folder of the user.
fn check(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "not an absolute path");
    ensure!(
        path.parent().is_some() && path.file_name().is_some(),
        "refusing to delete a whole drive"
    );
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    if let Some(h) = home.filter(|h| !h.is_empty()) {
        ensure!(
            !Path::new(&h).starts_with(path),
            "refusing to delete the home folder"
        );
    }
    // Links are deleted themselves, never what they point to.
    std::fs::symlink_metadata(path).context("it no longer exists")?;
    Ok(())
}

/// Deletes for good.
pub fn delete(path: &Path) -> Result<()> {
    check(path)?;
    #[cfg(windows)]
    let path = {
        use std::os::windows::ffi::OsStringExt;
        let w = crate::scan::walk::verbatim(path);
        std::path::PathBuf::from(std::ffi::OsString::from_wide(&w[..w.len() - 1]))
    };
    #[cfg(windows)]
    let path = &*path;
    let m = std::fs::symlink_metadata(path)?;
    #[cfg(windows)]
    let dir_link = {
        use std::os::windows::fs::FileTypeExt;
        m.file_type().is_symlink_dir()
    };
    #[cfg(not(windows))]
    let dir_link = false;
    let r = if dir_link {
        std::fs::remove_dir(path)
    } else if m.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    r.with_context(|| format!("cannot delete {}", path.display()))
}

/// Moves to the recycle bin or trash of the desktop.
#[cfg(windows)]
pub fn trash(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
        FOF_WANTNUKEWARNING, FO_DELETE, SHFILEOPSTRUCTW,
    };
    check(path)?;
    // The list ends in an empty string.
    let from: Vec<u16> = path.as_os_str().encode_wide().chain([0, 0]).collect();
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = from.as_ptr();
    // Windows asks when something does not fit in the bin, instead of deleting it for good.
    op.fFlags =
        (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI | FOF_WANTNUKEWARNING)
            as u16;
    let r = unsafe { SHFileOperationW(&mut op) };
    ensure!(r == 0, "Windows could not recycle it (code {r:#x})");
    ensure!(op.fAnyOperationsAborted == 0, "cancelled");
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn trash(path: &Path) -> Result<()> {
    check(path)?;
    // Finder knows the right trash for each volume. The path goes as an argument, not as code.
    let out = Command::new("osascript")
        .args([
            "-e",
            "on run a",
            "-e",
            "tell application \"Finder\" to delete (POSIX file (item 1 of a) as alias)",
            "-e",
            "end run",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// The freedesktop.org trash: `gio` when the desktop has it, else by hand. Files go to the trash
/// of the home folder, or to the one of their own volume; they are never copied.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn trash(path: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    check(path)?;
    let gio = Command::new("gio")
        .args(["trash", "--"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if gio.is_ok_and(|s| s.success()) {
        return Ok(());
    }
    let home = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| Some(Path::new(&std::env::var_os("HOME")?).join(".local/share")))
        .map(|p| p.join("Trash"));
    let name = path.file_name().context("no name")?;
    let parent = path.parent().context("no folder")?.canonicalize()?;
    let path = parent.join(name);
    let dev = parent.metadata()?.dev();
    if let Some(home) = home {
        std::fs::create_dir_all(&home)?;
        if home.metadata()?.dev() == dev {
            return put_in(&home, &path, &path);
        }
    }
    let top = parent
        .ancestors()
        .take_while(|p| p.metadata().is_ok_and(|m| m.dev() == dev))
        .last()
        .context("no volume")?;
    let uid = unsafe { libc::getuid() };
    let base = top.join(format!(".Trash-{uid}"));
    let made = std::fs::DirBuilder::new().mode(0o700).create(&base);
    // Someone else could have left a folder or a link of that name.
    let ours = base
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir() && m.uid() == uid);
    if !ours {
        let why = made.err().map_or(String::new(), |e| format!(" ({e})"));
        bail!("this volume has no usable trash{why}; delete it permanently instead");
    }
    put_in(&base, &path, path.strip_prefix(top)?)
}

/// Moves `path` into the trash folder `base`, noting that it was at `origin`.
#[cfg(all(unix, not(target_os = "macos")))]
fn put_in(base: &Path, path: &Path, origin: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let (files, info) = (base.join("files"), base.join("info"));
    std::fs::create_dir_all(&files)?;
    std::fs::create_dir_all(&info)?;
    let name = path.file_name().context("no name")?.to_owned();
    let mut encoded = String::new();
    for &b in origin.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    let when = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S");
    let text = format!("[Trash Info]\nPath={encoded}\nDeletionDate={when}\n");
    for n in 1..10_000 {
        let mut target = name.clone();
        if n > 1 {
            target.push(format!(".{n}"));
        }
        let mut record = target.clone();
        record.push(".trashinfo");
        let record = info.join(record);
        // Creating the record reserves the name.
        let mut f = match std::fs::File::create_new(&record) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        };
        std::io::Write::write_all(&mut f, text.as_bytes())?;
        let to = files.join(&target);
        let moved = if to.symlink_metadata().is_ok() {
            Err(std::io::ErrorKind::AlreadyExists.into())
        } else {
            std::fs::rename(path, to)
        };
        if let Err(e) = moved {
            let _ = std::fs::remove_file(&record);
            bail!("cannot move it to the trash ({e}); delete it permanently instead");
        }
        return Ok(());
    }
    bail!("the trash is full of files with this name")
}

fn start(c: &mut Command) -> Result<()> {
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("cannot start {:?}", c.get_program()))?;
    Ok(())
}

/// Opens with the default program.
pub fn open(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let p: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let none = std::ptr::null;
        let r = unsafe {
            windows_sys::Win32::UI::Shell::ShellExecuteW(
                std::ptr::null_mut(),
                none(),
                p.as_ptr(),
                none(),
                none(),
                1,
            )
        } as isize;
        ensure!(r > 32, "Windows could not open it (code {r})");
        Ok(())
    }
    #[cfg(target_os = "macos")]
    return start(Command::new("open").arg(path));
    #[cfg(all(unix, not(target_os = "macos")))]
    return start(Command::new("xdg-open").arg(path));
}

/// Shows the item selected in the file manager.
pub fn reveal(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Explorer has its own quoting rules; a path cannot contain quotes.
        start(Command::new("explorer").raw_arg(format!("/select,\"{}\"", path.display())))
    }
    #[cfg(target_os = "macos")]
    return start(Command::new("open").arg("-R").arg(path));
    #[cfg(all(unix, not(target_os = "macos")))]
    return open(path.parent().unwrap_or(path));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletes_only_what_is_asked() {
        let dir = std::env::temp_dir().join(format!("spacegrove-ops-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        std::fs::create_dir_all(dir.join("keep")).unwrap();
        std::fs::write(dir.join("a/b/f"), b"x").unwrap();
        std::fs::write(dir.join("keep/f"), b"x").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("keep"), dir.join("a/link")).unwrap();
        delete(&dir.join("a")).unwrap();
        assert!(!dir.join("a").exists() && dir.join("keep/f").exists());
        assert!(delete(&dir.join("a")).is_err());
        delete(&dir).unwrap();
    }

    /// Only `check` runs on paths that matter: it never deletes, so a mistake costs nothing.
    /// Leaves a small file in the trash of whoever runs it; the CI does.
    #[test]
    #[ignore]
    fn moves_to_the_trash() {
        let dir = std::env::temp_dir().join(format!("spacegrove-trash-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("folder ñ")).unwrap();
        std::fs::write(dir.join("folder ñ/inside"), "x").unwrap();
        std::fs::write(dir.join("stays"), "x").unwrap();
        trash(&dir.join("folder ñ")).unwrap();
        assert!(!dir.join("folder ñ").exists() && dir.join("stays").exists());
        assert!(trash(&dir.join("folder ñ")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_dangerous_paths() {
        assert!(check(Path::new("relative")).is_err());
        assert!(check(Path::new(if cfg!(windows) { "C:\\" } else { "/" })).is_err());
        if let Some(h) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
            assert!(check(Path::new(&h)).is_err());
            assert!(check(Path::new(&h).parent().unwrap()).is_err());
        }
    }
}
