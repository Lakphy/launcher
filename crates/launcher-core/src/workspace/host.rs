//! Host filesystem operations. Only the daemon interprets platform paths.
use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::LazyLock;
use uuid::Uuid;

pub(super) fn context() -> WorkspaceResult {
    #[cfg(windows)]
    let roots = ('A'..='Z')
        .map(|drive| PathBuf::from(format!("{drive}:/")))
        .filter(|root| root.is_dir())
        .collect();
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

#[derive(PartialEq)]
struct Listing {
    path: PathBuf,
    modified: std::time::SystemTime,
    query: String,
    hidden: bool,
    directories_only: bool,
}

struct PendingPage {
    filter: Listing,
    entries: std::vec::IntoIter<WorkingTreeEntry>,
    created: Instant,
    bytes: usize,
}

static PAGES: LazyLock<Mutex<HashMap<Uuid, PendingPage>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
const BUDGET: usize = 32 * 1024 * 1024;
const LIFETIME: Duration = Duration::from_secs(60);

pub(super) fn browse(
    path: Option<PathBuf>,
    query: String,
    hidden: bool,
    directories_only: bool,
    cursor: Option<String>,
    limit: usize,
) -> anyhow::Result<WorkspaceResult> {
    let home = dirs::home_dir().context("Home directory is unavailable")?;
    let path = path.unwrap_or_else(|| home.clone());
    let path = match path.strip_prefix("~") {
        Ok(relative) => home.join(relative),
        Err(_) => path,
    };
    ensure!(path.is_absolute(), "Choose an absolute host directory");
    let path = fs::canonicalize(path)?;
    let filter = Listing {
        path: path.clone(),
        modified: path.metadata()?.modified()?,
        query: query.to_lowercase(),
        hidden,
        directories_only,
    };
    let mut page = if let Some(cursor) = cursor {
        let cursor = Uuid::parse_str(&cursor)?;
        let page = PAGES
            .lock()
            .remove(&cursor)
            .context("Directory listing expired. Reload the directory.")?;
        ensure!(
            page.filter == filter && page.created.elapsed() < LIFETIME,
            "Directory changed. Reload the directory."
        );
        page
    } else {
        let mut bytes = 0;
        let mut entries = Vec::new();
        for item in fs::read_dir(&path)? {
            let item = item?;
            let Ok(name) = item.file_name().into_string() else {
                continue;
            };
            if (!hidden && name.starts_with('.'))
                || crate::fs_ext::is_write_temp(&name)
                || (!filter.query.is_empty() && !name.to_lowercase().contains(&filter.query))
            {
                continue;
            }
            let Ok(ty) = item.file_type() else { continue };
            let is_dir = ty.is_dir() || (ty.is_symlink() && item.path().is_dir());
            if !is_dir && (directories_only || (!ty.is_file() && !item.path().is_file())) {
                continue;
            }
            bytes += name.len() * 2 + item.path().as_os_str().len() + size_of::<WorkingTreeEntry>();
            ensure!(
                bytes <= BUDGET,
                "Directory is too large. Narrow the search."
            );
            entries.push(WorkingTreeEntry {
                absolute_path: item.path(),
                relative_path: name.clone(),
                name,
                is_dir,
                expanded: false,
                depth: 0,
            });
        }
        entries.sort_by_cached_key(|entry| (!entry.is_dir, entry.name.to_lowercase()));
        PendingPage {
            filter,
            entries: entries.into_iter(),
            created: Instant::now(),
            bytes,
        }
    };
    let entries = page.entries.by_ref().take(limit.clamp(1, 500)).collect();
    let next_cursor = if page.entries.len() > 0 {
        let mut pages = PAGES.lock();
        pages.retain(|_, p| p.created.elapsed() < LIFETIME);
        while pages.len() >= 64
            || pages.values().map(|p| p.bytes).sum::<usize>() + page.bytes > BUDGET
        {
            let Some(id) = pages
                .iter()
                .min_by_key(|(_, p)| p.created)
                .map(|(id, _)| *id)
            else {
                break;
            };
            pages.remove(&id);
        }
        let id = Uuid::new_v4();
        pages.insert(id, page);
        Some(id.to_string())
    } else {
        None
    };
    Ok(WorkspaceResult::DirectoryPage {
        home,
        parent: path.parent().map(Path::to_owned),
        filesystem_root: path.ancestors().last().unwrap_or(&path).to_owned(),
        path,
        entries,
        next_cursor,
    })
}

pub(super) fn checked_path(root: &Path, path: &Path) -> anyhow::Result<PathBuf> {
    let target = fs::canonicalize(path)?;
    ensure!(
        target.starts_with(fs::canonicalize(root)?),
        "Target is outside the selected workspace"
    );
    Ok(target)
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
        let file = fs::File::open(&path)?;
        let opened = file.metadata()?;
        ensure!(
            opened.is_file() && checked_path(&root, &path)? == path,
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
) -> anyhow::Result<WorkspaceResult> {
    ensure!(content.len() <= MAX_EDITOR_BYTES, "File too large to save");
    let path = resolve_workspace_path(root, relative)?;
    let parent = checked_path(root, path.parent().context("Missing target directory")?)?;
    let target = parent.join(path.file_name().context("Missing filename")?);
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
            Ok(WorkspaceResult::FileExists {
                version: file_version(&target, &read_editor_text(&target)?),
            })
        }
        Err(e) => Err(e.into()),
    }
}
