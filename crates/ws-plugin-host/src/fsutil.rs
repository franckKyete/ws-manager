//! Private (0700 / 0600) filesystem helpers shared by the registry, grants and audit log.

use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// Create `path` and missing parents with mode 0700 (existing directories keep their mode).
pub fn create_private_dirs(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// Like [`create_private_dirs`], but also tightens an existing directory to 0700 and
/// refuses a symlinked directory.
pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    create_private_dirs(path)?;
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(io::Error::other("refusing a symlinked plugin directory"));
    }
    fs::set_permissions(path, Permissions::from_mode(0o700))
}

/// Write `data` to `path` atomically (fresh temp file + rename) with mode 0600.
pub fn write_private_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let _ = fs::remove_file(&tmp); // a stale file would keep its old, possibly looser, mode
    let result = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    } else if let Some(dir) = path.parent() {
        let _ = File::open(dir).and_then(|d| d.sync_all());
    }
    result
}

/// Open (creating, 0600) and exclusively `flock` a lock file; released on drop.
pub fn lock_exclusive(path: &Path) -> io::Result<File> {
    let f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    f.lock()?;
    Ok(f)
}
