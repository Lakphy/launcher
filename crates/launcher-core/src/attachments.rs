//! Daemon-owned materialization of client-uploaded attachments.

mod transfers;
pub(crate) use transfers::TransferSession;

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use base64::Engine as _;
use uuid::Uuid;

pub use launcher_protocol::attachments::{
    ATTACHMENT_SCHEME, AttachmentUpload, AttachmentUploadEntry, MAX_ATTACHMENT_BYTES,
    MAX_ATTACHMENT_FILES, StoredAttachment,
};

/// The lease is held through publication and released by the OS on crash.
/// Its file lives outside the payload so no user file name is reserved.
struct Staging {
    path: PathBuf,
    lease: Option<fs::File>,
}

impl Staging {
    fn new(root: &Path, id: Uuid) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        let path = root.join(format!(".{id}.tmp"));
        fs::create_dir(&path)?;
        let mut staging = Self { path, lease: None };
        let lease = fs::File::create_new(staging.path.join(".lease"))?;
        lease.try_lock().map_err(io::Error::other)?;
        staging.lease = Some(lease);
        fs::create_dir(staging.payload())?;
        Ok(staging)
    }

    fn payload(&self) -> PathBuf {
        self.path.join("payload")
    }

    fn reclaim(path: &Path) -> io::Result<()> {
        match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path.join(".lease"))
        {
            Ok(lease) => {
                if lease.try_lock().is_err() {
                    return Ok(());
                }
                drop(lease);
            }
            // Pre-lease transfers and a crash before the first file was created.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Ok(()),
        }
        match fs::remove_dir_all(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        drop(self.lease.take());
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub struct AttachmentStore {
    root: PathBuf,
}

impl AttachmentStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn import(&self, name: &str, upload: AttachmentUpload) -> io::Result<StoredAttachment> {
        self.materialize(name, |target| match upload {
            AttachmentUpload::File { data_base64 } => {
                let bytes = decode(&data_base64)?;
                ensure_size(bytes.len())?;
                fs::write(target, bytes)?;
                Ok(false)
            }
            AttachmentUpload::Directory { entries } => {
                if entries.len() > MAX_ATTACHMENT_FILES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "attachment directory contains too many files",
                    ));
                }
                fs::create_dir_all(target)?;
                let mut total_bytes = 0usize;
                for entry in entries {
                    let relative = safe_relative_path(&entry.relative_path)?;
                    let bytes = decode(&entry.data_base64)?;
                    total_bytes = total_bytes.checked_add(bytes.len()).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "attachment directory is too large",
                        )
                    })?;
                    ensure_size(total_bytes)?;
                    let path = target.join(relative);
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::write(path, bytes)?;
                }
                Ok(true)
            }
        })
    }

    /// Copies an absolute path on the daemon host into the managed attachment
    /// store. The client sends only the path; file bytes never cross the RPC.
    pub fn import_path(&self, path: &Path) -> io::Result<StoredAttachment> {
        if !path.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "daemon attachment path must be absolute",
            ));
        }
        let source = fs::canonicalize(path)?;
        let name = source
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "invalid attachment name")
            })?;
        self.materialize(name, |target| copy_source(&source, target))
    }

    fn materialize(
        &self,
        name: &str,
        populate: impl FnOnce(&Path) -> io::Result<bool>,
    ) -> io::Result<StoredAttachment> {
        let name = safe_name(name)?;
        let id = Uuid::new_v4();
        let reference = format!("{ATTACHMENT_SCHEME}{id}");
        let staging = Staging::new(&self.root, id)?;
        let destination = self.root.join(id.to_string());
        let is_dir = populate(&staging.payload().join(&name))?;
        fs::rename(staging.payload(), &destination)?;
        Ok(StoredAttachment {
            reference,
            path: destination.join(&name),
            name,
            is_dir,
        })
    }

    pub fn path_for(&self, reference: &str) -> Option<PathBuf> {
        let id = reference.strip_prefix(ATTACHMENT_SCHEME)?;
        let id = Uuid::parse_str(id).ok()?;
        Some(self.root.join(id.to_string()))
    }

    fn checked_path(&self, reference: &str, path: &Path) -> io::Result<PathBuf> {
        let root = self.path_for(reference).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid attachment reference")
        })?;
        let mismatch = || {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "attachment path does not belong to its reference",
            )
        };
        let relative = path.strip_prefix(&root).map_err(|_| mismatch())?;
        safe_relative_path(relative)?;
        let canonical = fs::canonicalize(path)?;
        if !fs::symlink_metadata(&root)?.is_dir()
            || !canonical.starts_with(fs::canonicalize(&root)?)
        {
            return Err(mismatch());
        }
        Ok(canonical)
    }

    pub fn read_file(&self, reference: &str, path: &Path) -> io::Result<Vec<u8>> {
        use std::io::Read;
        let path = self.checked_path(reference, path)?;
        let meta = fs::metadata(&path)?;
        if !meta.is_file() || meta.len() > MAX_ATTACHMENT_BYTES as u64 {
            return Err(io::Error::other("invalid attachment file or size"));
        }
        let mut bytes = Vec::new();
        fs::File::open(path)?
            .take(MAX_ATTACHMENT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        ensure_size(bytes.len())?;
        Ok(bytes)
    }

    /// Removes daemon-owned attachment trees that are no longer referenced by
    /// persisted messages or composer drafts. In-progress staging directories
    /// are deliberately ignored so an upload cannot race a cleanup pass.
    pub fn retain(&self, live: &HashSet<String>) -> io::Result<u64> {
        self.retain_with_cutoff(|reference| live.contains(reference), None)
    }

    /// Reclaims only attachment trees old enough that no upload-to-draft or
    /// upload-to-session handoff can still be committing their references.
    pub fn retain_unreferenced_older_than(
        &self,
        live: &HashSet<String>,
        cutoff: SystemTime,
    ) -> io::Result<u64> {
        self.retain_with_cutoff(|reference| live.contains(reference), Some(cutoff))
    }

    pub(crate) fn retain_with_cutoff(
        &self,
        mut keep: impl FnMut(&str) -> bool,
        cutoff: Option<SystemTime>,
    ) -> io::Result<u64> {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return Ok(0);
        };
        let mut reclaimed = 0;
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Ok(id) = Uuid::parse_str(&name) else {
                if let Some(cutoff) = cutoff
                    && let Some(raw) = name
                        .strip_prefix('.')
                        .and_then(|rest| rest.strip_suffix(".tmp"))
                    && Uuid::parse_str(raw).is_ok_and(|id| id.to_string() == raw)
                    && entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .is_ok_and(|m| m < cutoff)
                {
                    Staging::reclaim(&entry.path())?;
                }
                continue;
            };
            if id.to_string() != name {
                continue;
            }
            if keep(&format!("{ATTACHMENT_SCHEME}{id}")) {
                continue;
            }
            if cutoff.is_some_and(|cutoff| {
                entry
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .map_or(true, |modified| modified >= cutoff)
            }) {
                continue;
            }
            reclaimed += directory_size(&entry.path()).unwrap_or_default();
            fs::remove_dir_all(entry.path())?;
        }
        Ok(reclaimed)
    }
}

fn copy_source(source: &Path, target: &Path) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "symbolic-link attachments are not supported",
        ));
    }
    if metadata.is_file() {
        if metadata.len() > MAX_ATTACHMENT_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "attachment is larger than 32 MB",
            ));
        }
        let copied = fs::copy(source, target)?;
        if copied > MAX_ATTACHMENT_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "attachment is larger than 32 MB",
            ));
        }
        return Ok(false);
    }
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "attachment is not a file or directory",
        ));
    }

    if fs::canonicalize(target.parent().expect("staging parent"))?.starts_with(source) {
        return Err(io::Error::other(
            "the selected folder contains the attachment store",
        ));
    }
    fs::create_dir_all(target)?;
    let mut pending = vec![(source.to_owned(), target.to_owned())];
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    while let Some((source_directory, target_directory)) = pending.pop() {
        for entry in fs::read_dir(source_directory)? {
            let entry = entry?;
            let source_path = entry.path();
            let target_path = target_directory.join(entry.file_name());
            let metadata = fs::symlink_metadata(&source_path)?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                fs::create_dir_all(&target_path)?;
                pending.push((source_path, target_path));
                continue;
            }
            if !metadata.is_file() {
                continue;
            }
            file_count += 1;
            if file_count > MAX_ATTACHMENT_FILES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "attachment directory contains too many files",
                ));
            }
            total_bytes = total_bytes.checked_add(metadata.len()).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "attachment directory is too large",
                )
            })?;
            if total_bytes > MAX_ATTACHMENT_BYTES as u64 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "attachment directory is too large",
                ));
            }
            let copied = fs::copy(source_path, target_path)?;
            if copied > metadata.len() {
                total_bytes = total_bytes
                    .checked_add(copied - metadata.len())
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "attachment directory is too large",
                        )
                    })?;
                if total_bytes > MAX_ATTACHMENT_BYTES as u64 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "attachment directory is too large",
                    ));
                }
            }
        }
    }
    Ok(true)
}

fn directory_size(root: &Path) -> io::Result<u64> {
    let mut bytes = 0u64;
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                pending.push(entry.path());
            } else if metadata.is_file() {
                bytes = bytes.saturating_add(metadata.len());
            }
        }
    }
    Ok(bytes)
}

fn decode(data: &str) -> io::Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn ensure_size(bytes: usize) -> io::Result<()> {
    if bytes > MAX_ATTACHMENT_BYTES {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "attachment is larger than 32 MB",
        ))
    } else {
        Ok(())
    }
}

fn safe_name(name: &str) -> io::Result<String> {
    let path = Path::new(name);
    let mut components = path.components();
    let name = components
        .next()
        .filter(|_| components.next().is_none())
        .and_then(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid attachment name"))?;
    Ok(name.to_owned())
}

fn safe_relative_path(path: &Path) -> io::Result<&Path> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "attachment entry escapes its root",
        ));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_parent_components() {
        assert!(safe_relative_path(Path::new("../secret")).is_err());
        assert!(safe_relative_path(Path::new("nested/file.txt")).is_ok());
        assert!(safe_name("../secret.txt").is_err());
        assert_eq!(safe_name("secret.txt").unwrap(), "secret.txt");
        assert!(ensure_size(MAX_ATTACHMENT_BYTES).is_ok());
        assert!(ensure_size(MAX_ATTACHMENT_BYTES + 1).is_err());
    }

    #[test]
    fn imports_any_daemon_file_without_routing_bytes_through_the_client() {
        let source_directory =
            std::env::temp_dir().join(format!("launcher-file-source-{}", Uuid::new_v4()));
        let root = std::env::temp_dir().join(format!("launcher-attachments-{}", Uuid::new_v4()));
        fs::create_dir_all(&source_directory).unwrap();
        let source = source_directory.join("design.md");
        fs::write(&source, "daemon-owned").unwrap();
        let store = AttachmentStore::new(root.clone());

        let stored = store.import_path(&source).unwrap();

        assert_eq!(stored.name, "design.md");
        assert!(!stored.is_dir);
        assert_eq!(fs::read_to_string(&stored.path).unwrap(), "daemon-owned");
        assert!(store.import_path(Path::new("relative.txt")).is_err());

        fs::remove_dir_all(source_directory).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn daemon_path_import_follows_symbolic_links() {
        use std::os::unix::fs::symlink;

        let outside = std::env::temp_dir().join(format!("launcher-outside-{}", Uuid::new_v4()));
        let root = std::env::temp_dir().join(format!("launcher-attachments-{}", Uuid::new_v4()));
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "secret").unwrap();
        let linked = outside.join("linked.txt");
        symlink(outside.join("secret.txt"), &linked).unwrap();
        let store = AttachmentStore::new(root.clone());

        let stored = store.import_path(&linked).unwrap();

        assert_eq!(stored.name, "secret.txt");
        assert_eq!(fs::read_to_string(stored.path).unwrap(), "secret");
        fs::remove_dir_all(outside).unwrap();
        if root.exists() {
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_managed_read_must_stay_below_its_original_directory() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("launcher-links-{}", Uuid::new_v4()));
        let store = AttachmentStore::new(root.join("attachments"));
        let item = store.import(
            "file",
            AttachmentUpload::File {
                data_base64: "AQ==".into(),
            },
        )?;
        let outside = root.join("outside");
        fs::write(&outside, b"original")?;
        fs::remove_file(&item.path)?;
        symlink(&outside, &item.path)?;
        assert!(store.read_file(&item.reference, &item.path).is_err());
        store.retain(&HashSet::new())?;
        assert_eq!(fs::read(outside)?, b"original");
        fs::remove_dir_all(root)
    }

    #[test]
    fn retain_removes_only_unreferenced_materializations() {
        let root = std::env::temp_dir().join(format!("launcher-attachments-{}", Uuid::new_v4()));
        let store = AttachmentStore::new(root.clone());
        let keep = store
            .import(
                "keep.txt",
                AttachmentUpload::File {
                    data_base64: "a2VlcA==".into(),
                },
            )
            .unwrap();
        let remove = store
            .import(
                "remove.txt",
                AttachmentUpload::File {
                    data_base64: "cmVtb3Zl".into(),
                },
            )
            .unwrap();
        let live = HashSet::from([keep.reference.clone()]);

        assert_eq!(store.retain(&live).unwrap(), 6);
        assert!(keep.path.is_file());
        assert!(!remove.path.exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recent_unreferenced_attachments_survive_a_grace_period_sweep() {
        let root = std::env::temp_dir().join(format!("launcher-attachments-{}", Uuid::new_v4()));
        let store = AttachmentStore::new(root.clone());
        let recent = store
            .import(
                "recent.txt",
                AttachmentUpload::File {
                    data_base64: "cmVjZW50".into(),
                },
            )
            .unwrap();
        let cutoff = SystemTime::now()
            .checked_sub(std::time::Duration::from_secs(60))
            .unwrap();

        assert_eq!(
            store
                .retain_unreferenced_older_than(&HashSet::new(), cutoff)
                .unwrap(),
            0
        );
        assert!(recent.path.exists());

        fs::remove_dir_all(root).unwrap();
    }
}

/// Tagged messages already contain the provider-visible paths. Validate the
/// presentation without expanding a second time or reinterpreting ordinary text.
pub(crate) fn validate_tagged_prompt(
    state_path: &Path,
    display: &str,
    prompt: &str,
    attachments: &[crate::model::MessageAttachment],
) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use launcher_protocol::attachments::PathSource;
    let mut names = HashSet::new();
    let mut offset = 0usize;
    let mut body = display;
    let mut transmitted = prompt;
    for item in attachments {
        let Some(tag) = &item.tag else { continue }; // historical attachment
        ensure!(
            tag.source != PathSource::Pending,
            "attachment upload has not finished"
        );
        let path = item.path.to_str().context("invalid host path")?;
        ensure!(
            item.path.is_absolute()
                && !tag.id.is_empty()
                && names.insert(&tag.id)
                && offset <= tag.start
                && tag.start.checked_add(path.encode_utf16().count()) == Some(tag.end),
            "invalid attachment span"
        );
        while offset < tag.start {
            let ch = body
                .chars()
                .next()
                .context("attachment span exceeds message")?;
            offset += ch.len_utf16();
            body = &body[ch.len_utf8()..];
        }
        ensure!(offset == tag.start, "attachment splits a Unicode character");
        body = body
            .strip_prefix(path)
            .context("attachment text has changed")?;
        offset = tag.end;
        transmitted = transmitted
            .split_once(path)
            .context("missing attachment in prompt")?
            .1;
        if tag.source == PathSource::Managed {
            let reference = item
                .blob_reference
                .as_deref()
                .context("missing managed reference")?;
            if crate::blob_store::is_blob_reference(reference) {
                let store = crate::blob_store::BlobStore::new(state_path.with_file_name("blobs"));
                ensure!(
                    store.path_for(reference).as_ref() == Some(&item.path),
                    "blob reference mismatch"
                );
            } else {
                let store = AttachmentStore::new(state_path.with_file_name("attachments"));
                store.checked_path(reference, &item.path)?;
            }
        } else {
            ensure!(
                item.blob_reference.is_none(),
                "unexpected reference for original file"
            );
            let target = fs::canonicalize(&item.path)
                .with_context(|| format!("path unavailable: {path}"))?;
            for root in ["attachments", "blobs"] {
                ensure!(
                    !fs::canonicalize(state_path.with_file_name(root))
                        .is_ok_and(|managed| target.starts_with(managed)),
                    "missing managed reference"
                );
            }
        }
        if item.is_dir {
            fs::read_dir(&item.path).with_context(|| format!("folder unavailable: {path}"))?;
        } else {
            ensure!(item.path.is_file(), "file unavailable: {path}");
            fs::File::open(&item.path).with_context(|| format!("file unavailable: {path}"))?;
        }
    }
    Ok(())
}
