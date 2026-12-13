//! Filesystem utilities

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use log::{error, info};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn sibling_temp_path(target: &Path) -> PathBuf {
    let parent = target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()))
}

/// Fsync the parent directory of `path` so a newly renamed or linked directory
/// entry survives a sudden power loss.
pub fn sync_parent_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Atomically write `bytes` to `path` via a synced sibling temp file and rename.
/// Replaces any existing file at `path` only after the new bytes are synced.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = sibling_temp_path(path);
    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    sync_parent_dir(path)
}

/// Atomically publish a new mode-0600 file at `path` without overwriting an
/// existing file.
///
/// Writes to a `0o600` sibling temp file, fsyncs it, hard-links it into `path`
/// (failing with `AlreadyExists` if `path` exists), removes the temp name, and
/// fsyncs the parent directory.
pub fn write_new_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = sibling_temp_path(path);
    let write_res = (|| -> io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    let link_res = fs::hard_link(&tmp, path);
    let _ = fs::remove_file(&tmp);
    link_res?;
    sync_parent_dir(path)
}

/// Create a directory and all parent directories if they don't exist
///
/// This is a wrapper around `std::fs::create_dir_all` with logging.
pub fn create_dir_all(path: &str) -> std::io::Result<()> {
    let path = Path::new(path);
    if !path.exists() {
        fs::create_dir_all(path)?;
        info!("Created directory: {}", path.display());
    }
    Ok(())
}

/// Ensure a directory exists, creating it if necessary
///
/// Returns true if the directory exists (either already existed or was created).
pub fn ensure_dir_exists(path: &str) -> bool {
    let path = Path::new(path);

    if path.exists() && path.is_dir() {
        return true;
    }

    match fs::create_dir_all(path) {
        Ok(_) => {
            info!("Created directory: {}", path.display());
            true
        }
        Err(e) => {
            error!("Failed to create directory {}: {}", path.display(), e);
            false
        }
    }
}

/// Check if a path exists
pub fn path_exists(path: &str) -> bool {
    Path::new(path).exists()
}

/// Check if a path is a directory
pub fn is_directory(path: &str) -> bool {
    Path::new(path).is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_path_exists() {
        // Current directory should exist
        assert!(path_exists("."));

        // Random path should not exist
        assert!(!path_exists("/nonexistent/path/12345"));
    }

    #[test]
    fn test_is_directory() {
        assert!(is_directory("."));
        assert!(!is_directory("/nonexistent/path/12345"));

        let dir = std::env::temp_dir().join(format!(
            "noaa-oracle-core-isdir-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("regular.txt");
        fs::write(&file, b"x").unwrap();
        assert!(!is_directory(file.to_str().unwrap()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sibling_temp_path_preserves_parent_or_uses_dot() {
        let nested = sibling_temp_path(Path::new("/tmp/sub/target.bin"));
        assert_eq!(nested.parent(), Some(Path::new("/tmp/sub")));

        let bare = sibling_temp_path(Path::new("target.bin"));
        assert_eq!(bare.parent(), Some(Path::new(".")));
    }

    #[cfg(unix)]
    #[test]
    fn sync_parent_dir_validates_parent_and_handles_bare_name() {
        assert!(sync_parent_dir(Path::new("bare-filename.txt")).is_ok());
        assert!(sync_parent_dir(Path::new("/nonexistent/dir/12345/file.txt")).is_err());
    }

    #[test]
    fn create_dir_all_and_ensure_dir_exists_cover_new_existing_and_file_paths() {
        let dir = std::env::temp_dir().join(format!(
            "noaa-oracle-core-dirs-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let created = dir.join("a").join("b");
        create_dir_all(created.to_str().unwrap()).unwrap();
        assert!(created.is_dir());
        create_dir_all(created.to_str().unwrap()).unwrap();

        let ensured = dir.join("c").join("d");
        assert!(ensure_dir_exists(ensured.to_str().unwrap()));
        assert!(ensured.is_dir());
        assert!(ensure_dir_exists(ensured.to_str().unwrap()));

        let regular = dir.join("file.txt");
        fs::write(&regular, b"content").unwrap();
        assert!(!ensure_dir_exists(regular.to_str().unwrap()));
        assert!(create_dir_all(regular.join("child").to_str().unwrap()).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_publishes_cleanly_and_handles_readonly_dir() {
        let dir = std::env::temp_dir().join(format!(
            "noaa-oracle-core-fs-test-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("audit.json");
        write_atomic(&target, br#"{"v":1}"#).unwrap();
        assert_eq!(fs::read(&target).unwrap(), br#"{"v":1}"#);
        write_atomic(&target, br#"{"v":2}"#).unwrap();
        assert_eq!(fs::read(&target).unwrap(), br#"{"v":2}"#);
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "no temporary files left behind");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro = dir.join("ro");
            fs::create_dir(&ro).unwrap();
            fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
            let ro_target = ro.join("audit.json");
            let res = write_atomic(&ro_target, b"data");
            fs::set_permissions(&ro, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(res.is_err());
            assert!(!ro_target.exists());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_new_private_atomic_enforces_0600_and_no_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "noaa-oracle-core-priv-test-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let key = dir.join("secret.pem");
        write_new_private_atomic(&key, b"secret-1").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&key).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let err = write_new_private_atomic(&key, b"secret-2").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&key).unwrap(), b"secret-1");
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "no temporary files left behind");

        let _ = fs::remove_dir_all(&dir);
    }
}
