//! Host filesystem operations. Only the daemon interprets platform paths.
use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use uuid::Uuid;

#[cfg(windows)]
pub(super) fn drive_roots() -> impl Iterator<Item = PathBuf> {
    // Query the drive bitmap without trying to open disconnected shares.
    // SAFETY: GetLogicalDrives takes no pointers or arguments.
    let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    ('A'..='Z')
        .filter(move |drive| mask & (1 << (*drive as u32 - 'A' as u32)) != 0)
        .map(|drive| PathBuf::from(format!("{drive}:/")))
}

pub(super) fn context() -> WorkspaceResult {
    #[cfg(windows)]
    let roots = drive_roots().collect();
    #[cfg(not(windows))]
    let roots = vec![PathBuf::from("/")];
    WorkspaceResult::HostContext {
        os: std::env::consts::OS.into(),
        home: dirs::home_dir(),
        roots,
        projectless_root: crate::projectless::workspace_root(),
        separator: std::path::MAIN_SEPARATOR.to_string(),
        terminal: cfg!(unix),
    }
}

pub(super) fn verify(challenge: Uuid) -> anyhow::Result<WorkspaceResult> {
    let path = std::env::temp_dir().join(format!(".launcher-host-{challenge}"));
    ensure!(
        path.symlink_metadata()?.is_file(),
        "Invalid local challenge"
    );
    let proof = crate::fs_ext::read_file_bounded(&path, 36)?.parse()?;
    Ok(WorkspaceResult::LocalHostProof { proof })
}

pub(super) fn checked_path(root: &Path, path: &Path) -> anyhow::Result<PathBuf> {
    let target = fs::canonicalize(path)?;
    ensure!(
        target.starts_with(fs::canonicalize(root)?),
        "Target is outside the selected workspace"
    );
    Ok(target)
}

/// The path has already been resolved under a canonical host root. Refuse
/// a replacement symlink or a raced-in FIFO between inspection and opening.
pub(super) fn open_image_file(
    root: &Path,
    path: &Path,
    metadata: &fs::Metadata,
) -> anyhow::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    ensure!(
        opened.is_file()
            && opened.len() == metadata.len()
            && path.starts_with(root)
            && fs::canonicalize(path)? == path,
        "Image changed"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            opened.dev() == metadata.dev() && opened.ino() == metadata.ino(),
            "Image changed"
        );
    }
    Ok(file)
}

pub(super) fn resolve(
    root: &Path,
    base: Option<&Path>,
    path: &Path,
    image: bool,
) -> anyhow::Result<WorkspaceResult> {
    ensure!(root.is_absolute(), "Workspace root must be absolute");
    let root = fs::canonicalize(root)?;
    let base = base.map_or_else(|| root.clone(), |base| root.join(base));
    let path = checked_path(&root, &base.join(path))?;
    let relative_path = path.strip_prefix(&root)?.to_path_buf();
    let metadata = path.metadata()?;
    ensure!(
        metadata.is_file() || metadata.is_dir(),
        "Unsupported filesystem object"
    );
    let image_data_url = if image {
        const MAX: u64 = 8 * 1024 * 1024;
        ensure!(
            metadata.is_file() && metadata.len() <= MAX,
            "Image unavailable or too large"
        );
        let file = open_image_file(&root, &path, &metadata)?;
        let mut bytes = Vec::new();
        file.take(MAX + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= MAX as usize, "Image too large");
        let mime = match bytes.as_slice() {
            [137, 80, 78, 71, 13, 10, 26, 10, ..] => "image/png",
            [255, 216, 255, ..] => "image/jpeg",
            [71, 73, 70, 56, 55 | 57, 97, ..] => "image/gif",
            [82, 73, 70, 70, _, _, _, _, 87, 69, 66, 80, ..] => "image/webp",
            _ => bail!("Invalid or unsupported image format"),
        };
        Some(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
    } else {
        None
    };
    Ok(WorkspaceResult::Resource {
        path,
        relative_path,
        is_dir: metadata.is_dir(),
        image_data_url,
    })
}

pub(super) fn save_as(
    root: &Path,
    relative: &Path,
    content: &str,
    expected: Option<&str>,
    source: Option<&Path>,
) -> anyhow::Result<WorkspaceResult> {
    ensure!(content.len() <= MAX_EDITOR_BYTES, "File too large to save");
    let path = resolve_workspace_path(root, relative)?;
    let parent = checked_path(root, path.parent().context("Missing target directory")?)?;
    let target = parent.join(path.file_name().context("Missing filename")?);
    if let Some(source) = source {
        let original = resolve_workspace_path(root, source)?;
        const SAME_FILE: &str = "Choose a different file for the copy.";
        ensure!(original != path, SAME_FILE);
        // A case change, a link to the parent, or even a hard link can
        // disguise the original. Check file identity again on confirmation.
        if target.try_exists()? && original.try_exists()? {
            let original = checked_path(root, &original)?;
            ensure!(
                target.symlink_metadata()?.is_file() && original.is_file(),
                "Choose a regular file"
            );
            ensure!(!same_file::is_same_file(&original, &target)?, SAME_FILE);
        }
    }
    if let Some(version) = expected {
        ensure!(target.symlink_metadata()?.is_file(), "Target changed");
        return Ok(WorkspaceResult::TextFileWritten {
            version: save_editor_text(&target, content, version)?,
        });
    }
    // Publish without replacing anything, even if a different writer creates
    // the destination between the user's choice and the end of the write.
    let staging = parent.join(format!(".launcher-save-{}", Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging)?;
    let result = (move || -> std::io::Result<()> {
        use std::io::Write as _;
        file.write_all(content.as_bytes())?;
        file.sync_all()
    })()
    .and_then(|_| fs::hard_link(&staging, &target));
    let _ = fs::remove_file(staging);
    match result {
        Ok(()) => Ok(WorkspaceResult::TextFileWritten {
            version: file_version(&target, content),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            ensure!(
                target.symlink_metadata()?.is_file(),
                "Choose a regular file"
            );
            // Use the exact spelling save_editor_text will verify. A typed
            // name may differ in case or normalization on this filesystem.
            let target = checked_path(root, &target)?;
            Ok(WorkspaceResult::FileExists {
                version: file_version(&target, &read_editor_text(&target)?),
            })
        }
        Err(e) => Err(e.into()),
    }
}
