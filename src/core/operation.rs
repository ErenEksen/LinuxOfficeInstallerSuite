//! Coordinate the installer and independent desktop launches. Lock the root directory
//! itself so prefix resets and runner switches never replace a live lock file.

use std::fs::{self, File, TryLockError};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use super::paths::Paths;
use crate::office::detect::App;

/// A concurrent fork may briefly inherit the same open file description before
/// exec closes it. Unlock explicitly so a subsequent operation can start at once.
pub struct Guard(File);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn busy(e: TryLockError) -> io::Error {
    match e {
        TryLockError::WouldBlock => {
            io::Error::other("Office is in use. Close Office or wait for the current operation to finish.")
        }
        TryLockError::Error(e) => e,
    }
}

pub fn launch(paths: &Paths) -> io::Result<Guard> {
    let dir = File::open(&paths.root)?;
    dir.try_lock_shared().map_err(busy)?;
    Ok(Guard(dir))
}

pub fn exclusive(paths: &Paths) -> io::Result<Guard> {
    fs::create_dir_all(&paths.root)?;
    let dir = File::open(&paths.root)?;
    dir.try_lock().map_err(busy)?;
    ensure_idle(paths)?;
    Ok(Guard(dir))
}

/// Older launchers and apps detached from Wine may not hold the shared lock.
pub fn ensure_idle(paths: &Paths) -> io::Result<()> {
    check_idle(&paths.prefix(), Path::new("/proc"))
}

fn check_idle(prefix: &Path, proc_dir: &Path) -> io::Result<()> {
    if !prefix.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(proc_dir)?.flatten() {
        if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
            continue;
        }
        let pid = entry.path();
        let Ok(cmd) = fs::read(pid.join("cmdline")) else { continue };
        let exe = cmd.split(|b| *b == 0).next().unwrap_or_default();
        let name = exe.rsplit(|b| matches!(b, b'/' | b'\\')).next().unwrap_or_default();
        let comm = fs::read_to_string(pid.join("comm")).unwrap_or_default();
        let Some(app) = App::ALL
            .into_iter()
            .find(|app| name.eq_ignore_ascii_case(app.exe().as_bytes()) || comm.trim().eq_ignore_ascii_case(app.exe()))
        else {
            continue;
        };
        let Ok(env) = fs::read(pid.join("environ")) else { continue };
        if env.split(|b| *b == 0).any(|s| s.strip_prefix(b"WINEPREFIX=") == Some(prefix.as_os_str().as_bytes())) {
            return Err(io::Error::other(format!("Save your work and close {} before continuing.", app.name())));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maintenance_excludes_launches_and_other_writers() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::for_home(tmp.path());
        let writer = exclusive(&paths).unwrap();
        assert!(launch(&paths).is_err());
        assert!(exclusive(&paths).is_err());
        let _inherited = writer.0.try_clone().unwrap();
        drop(writer);
        let _first = launch(&paths).unwrap();
        let _second = launch(&paths).unwrap();
        assert!(exclusive(&paths).is_err());
    }

    #[test]
    fn only_open_apps_in_this_prefix_block_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let pid = tmp.path().join("123");
        fs::create_dir(&pid).unwrap();
        fs::write(pid.join("cmdline"), b"C:\\Office16\\winword.exe\0/safe").unwrap();
        fs::write(pid.join("environ"), format!("WINEPREFIX={}2\0", tmp.path().display())).unwrap();
        assert!(check_idle(tmp.path(), tmp.path()).is_ok());
        fs::write(pid.join("environ"), format!("X=1\0WINEPREFIX={}\0", tmp.path().display())).unwrap();
        assert!(check_idle(tmp.path(), tmp.path()).is_err());
        fs::write(pid.join("cmdline"), b"unrelated\0winword.exe").unwrap();
        assert!(check_idle(tmp.path(), tmp.path()).is_ok());
    }
}
