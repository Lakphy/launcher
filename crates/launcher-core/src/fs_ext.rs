//! Cross-platform stand-ins for the POSIX filesystem calls Launcher relies on.
//!
//! Provider isolation directories, the Computer Use install root, and the
//! bundle copies that feed it are all written in POSIX terms. Windows has no
//! mode bits and reaches symlinks through two separate calls, so the callers
//! go through these helpers instead of `std::os::unix` directly.

use std::io::{self, Write as _};
use std::path::Path;

/// Create `path` and any missing parents so only the current user can reach
/// it.
///
/// Windows has no mode bits: the locations Launcher creates here live under the
/// user's own profile (`%LOCALAPPDATA%`, `%TEMP%`), which already inherits an
/// ACL granting the owner and administrators alone.
pub(crate) fn create_private_dir_all(path: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Read a UTF-8 regular file with a hard byte ceiling so named pipes, device
/// nodes, or oversized files cannot block or exhaust daemon memory.
pub(crate) fn read_file_bounded(path: &Path, max_bytes: u64) -> io::Result<String> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size ({max_bytes} bytes)"),
        ));
    }
    std::fs::read_to_string(path)
}

/// Atomically replace `path` with `bytes` using a sibling temporary file,
/// preserving existing Unix file permissions (or `0o600` for new private
/// files) from the moment the temporary file is created, syncing to disk before
/// rename, and cleaning up the temporary file on any failure.
pub(crate) fn atomic_write_file(
    path: &Path,
    bytes: &[u8],
    private_if_new: bool,
) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        if private_if_new {
            create_private_dir_all(parent)?;
        } else {
            std::fs::create_dir_all(parent)?;
        }
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let tmp_name = format!(
        ".{file_name}.launcher-tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = path.with_file_name(tmp_name);

    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path)
            .ok()
            .map(|meta| meta.permissions().mode() & 0o777)
            .unwrap_or(if private_if_new { 0o600 } else { 0o644 })
    };

    let write_result = (|| -> io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(mode);
        }
        let mut file = options.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error);
    }

    if let Err(error) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error);
    }

    Ok(())
}

/// Drop group and other access on an existing directory. A no-op on Windows,
/// where the inherited profile ACL already restricts it.
pub(crate) fn restrict_to_owner(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Link `link` to `original`.
///
/// Windows picks the symlink flavor from the target's kind, and creating
/// either needs Developer Mode or `SeCreateSymbolicLinkPrivilege`; callers
/// treat a failure as "this resource could not be mirrored" rather than
/// assuming POSIX semantics.
pub(crate) fn symlink(original: &Path, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(original, link)
    }
    #[cfg(windows)]
    {
        if original.is_dir() {
            std::os::windows::fs::symlink_dir(original, link)
        } else {
            std::os::windows::fs::symlink_file(original, link)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (original, link);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "symlinks are not supported on this platform",
        ))
    }
}
