//! Storage admission for staging and pre-switch backup. Recheck on the
//! destination filesystem at each phase; another writer can still race us.
use std::path::Path;

#[cfg(unix)]
pub fn available_bytes(root: &Path) -> Option<u64> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let path = CString::new(root.as_os_str().as_bytes()).ok()?;
    let mut out = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path is NUL terminated and out points to writable statvfs
    // storage. Only a successful call initializes the entire structure.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), out.as_mut_ptr()) != 0 {
            return None;
        }
        out.assume_init()
    };
    (stat.f_bavail as u64).checked_mul(stat.f_frsize as u64)
}

#[cfg(not(unix))]
pub fn available_bytes(_: &Path) -> Option<u64> {
    None
}

pub fn require_space(root: &Path, bytes: u64) -> anyhow::Result<()> {
    if cfg!(unix) {
        let margin = 16 * 1024 * 1024;
        anyhow::ensure!(
            available_bytes(root)
                .is_some_and(|n| n.checked_sub(margin).is_some_and(|free| free >= bytes)),
            "insufficientSpace"
        );
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn checks_the_destination_and_does_not_wrap_the_reserve() {
        let dir = std::env::temp_dir();
        assert!(available_bytes(&dir).is_some());
        assert!(require_space(&dir, u64::MAX).is_err());
        assert!(require_space(&dir.join(uuid::Uuid::new_v4().to_string()), 1).is_err());
    }
}
