//! Scoped to one authenticated transport. Closing the connection drops every
//! outstanding staging guard. A transfer id never resumes on another worker.
use super::*;
use anyhow::{Context, Result, bail, ensure};
use launcher_protocol::attachments::{
    FileIdentity, TRANSFER_CHUNK_BYTES, TransferEntry, TransferOperation as Op,
    TransferResult as Reply,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::time::{Duration, Instant};

const INACTIVE: Duration = Duration::from_secs(300);
type Transfers = HashMap<Uuid, Transfer>;

#[derive(Default)]
pub(crate) struct TransferSession {
    active: std::sync::Arc<Mutex<Transfers>>,
    expiry: std::sync::OnceLock<smol::Task<()>>,
}

fn expire(active: &mut Transfers, now: Instant) {
    active.retain(|_, transfer| now.saturating_duration_since(transfer.updated) < INACTIVE);
}

struct Transfer {
    staging: Staging,
    name: String,
    entries: Vec<TransferEntry>,
    download: bool,
    offset: usize,
    total: usize,
    index: usize,
    file_start: usize,
    last_chunk: Option<(usize, Vec<u8>)>,
    updated: Instant,
}

impl TransferSession {
    pub(crate) fn apply(&self, store: &AttachmentStore, operation: Op) -> Result<Reply> {
        // This mutex is per connection. Never hold the subscriber/task locks during I/O.
        let mut active = self.active.lock();
        expire(&mut active, Instant::now());
        match operation {
            Op::ResolvePath { path, identity } => resolve(store, &path, identity),
            Op::BeginUpload { .. } | Op::BeginDownload { .. } => {
                ensure!(active.len() < 8, "too many concurrent transfers");
                let id = Uuid::new_v4();
                let staging = Staging::new(&store.root, id)?;
                let download = matches!(operation, Op::BeginDownload { .. });
                let (name, entries) = match operation {
                    Op::BeginUpload { name, entries } => (name, entries),
                    Op::BeginDownload { path } => {
                        ensure!(path.is_absolute(), "download requires a host path");
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .context("invalid download name")?;
                        component(name)?;
                        let mut entries = Vec::new();
                        snapshot(&path, &staging.payload().join(name), &mut entries)?;
                        (name.to_owned(), entries)
                    }
                    _ => unreachable!(),
                };
                component(&name)?;
                let total = manifest(&staging.payload().join(&name), &entries, !download)?;
                active.insert(
                    id,
                    Transfer {
                        staging,
                        name: name.clone(),
                        entries: entries.clone(),
                        download,
                        offset: 0,
                        total,
                        index: 0,
                        file_start: 0,
                        last_chunk: None,
                        updated: Instant::now(),
                    },
                );
                // A peer may stop writing without closing its socket. Only
                // one timer per transfer connection, cancelled on disconnect.
                self.expiry.get_or_init(|| {
                    let active = std::sync::Arc::downgrade(&self.active);
                    smol::spawn(async move {
                        loop {
                            smol::Timer::after(Duration::from_secs(60)).await;
                            let Some(current) = active.upgrade() else {
                                break;
                            };
                            smol::unblock(move || expire(&mut current.lock(), Instant::now()))
                                .await;
                        }
                    })
                });
                Ok(Reply::Ready { id, name, entries })
            }
            Op::Cancel { id } => {
                active.remove(&id);
                Ok(Reply::Done)
            }
            Op::Finish { id } => {
                let t = active.remove(&id).context("transfer expired")?;
                ensure!(t.offset == t.total, "incomplete transfer");
                if t.download {
                    return Ok(Reply::Done);
                }
                let destination = store.root.join(id.to_string());
                fs::rename(t.staging.payload(), &destination)?;
                Ok(Reply::Resolved {
                    path: destination.join(&t.name),
                    name: t.name,
                    is_dir: t.entries[0].is_dir,
                    reference: Some(format!("{ATTACHMENT_SCHEME}{id}")),
                })
            }
            Op::ReadChunk { id, .. } | Op::WriteChunk { id, .. } | Op::Status { id } => {
                let result = active
                    .get_mut(&id)
                    .context("transfer expired")?
                    .advance(operation);
                if result.is_err() {
                    active.remove(&id);
                }
                result
            }
        }
    }
}

impl Transfer {
    fn advance(&mut self, operation: Op) -> Result<Reply> {
        self.updated = Instant::now();
        let progress = |offset, total| Reply::Progress { offset, total };
        let (offset, bytes) = match operation {
            Op::Status { .. } => return Ok(progress(self.offset, self.total)),
            Op::ReadChunk { offset, .. } if self.download => (offset, None),
            Op::WriteChunk { offset, data, .. } if !self.download => {
                ensure!(
                    data.len() <= TRANSFER_CHUNK_BYTES.div_ceil(3) * 4,
                    "chunk too large"
                );
                let bytes = decode(&data)?;
                ensure!(
                    (1..=TRANSFER_CHUNK_BYTES).contains(&bytes.len()),
                    "invalid chunk length"
                );
                (offset, Some(bytes))
            }
            _ => bail!("wrong transfer direction"),
        };
        let respond = |offset, bytes: &[u8]| Reply::Chunk {
            offset,
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        };
        if let Some((previous, last)) = &self.last_chunk
            && offset == *previous
        {
            if self.download {
                return Ok(respond(offset, last));
            }
            ensure!(
                bytes.as_ref() == Some(last),
                "different bytes at acknowledged offset"
            );
            return Ok(progress(self.offset, self.total));
        }
        ensure!(
            offset == self.offset && offset < self.total,
            "unexpected transfer offset"
        );
        while self.file_start + self.entries[self.index].size <= offset {
            self.file_start += self.entries[self.index].size;
            self.index += 1;
        }
        let entry = &self.entries[self.index];
        let path = entry
            .components
            .iter()
            .fold(self.staging.payload().join(&self.name), |p, part| {
                p.join(part)
            });
        let position = offset - self.file_start;
        let count = (entry.size - position).min(TRANSFER_CHUNK_BYTES);
        let bytes = if let Some(bytes) = bytes {
            ensure!(bytes.len() <= count, "chunk extends past file");
            let mut file = fs::OpenOptions::new().write(true).open(path)?;
            file.seek(SeekFrom::Start(position as u64))?;
            file.write_all(&bytes)?;
            bytes
        } else {
            let mut file = fs::File::open(path)?;
            file.seek(SeekFrom::Start(position as u64))?;
            let mut bytes = vec![0; count];
            file.read_exact(&mut bytes)?;
            bytes
        };
        self.offset += bytes.len();
        let reply = if self.download {
            respond(offset, &bytes)
        } else {
            progress(self.offset, self.total)
        };
        self.last_chunk = Some((offset, bytes));
        Ok(reply)
    }
}

fn component(name: &str) -> Result<()> {
    // Portable components avoid alternate streams, drive letters, ambiguous
    // separators and case folding when a directory crosses operating systems.
    ensure!(
        !name.is_empty()
            && !name.ends_with(['.', ' '])
            && !name.contains(['/', '\\', ':', '<', '>', '|', '"', '?', '*'])
            && !name.chars().any(char::is_control),
        "invalid transfer component"
    );
    let stem = name
        .split('.')
        .next()
        .unwrap()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    ensure!(
        !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            && !stem
                .strip_prefix("COM")
                .or_else(|| stem.strip_prefix("LPT"))
                .is_some_and(|suffix| matches!(suffix, "¹" | "²" | "³")
                    || suffix.len() == 1 && suffix.as_bytes()[0].is_ascii_digit()),
        "reserved transfer name"
    );
    Ok(())
}

fn manifest(root: &Path, entries: &[TransferEntry], create: bool) -> Result<usize> {
    ensure!(
        (1..=MAX_ATTACHMENT_FILES + 1).contains(&entries.len()),
        "invalid transfer entry count"
    );
    let mut total = 0usize;
    use unicode_normalization::UnicodeNormalization;
    let mut names = HashSet::new();
    let mut dirs = HashSet::new();
    for (index, entry) in entries.iter().enumerate() {
        let parts = &entry.components;
        ensure!(
            parts.is_empty() == (index == 0) && parts.len() <= 256,
            "invalid root or depth"
        );
        ensure!(
            index == 0 || dirs.contains(&parts[..parts.len() - 1]),
            "missing directory"
        );
        for part in parts {
            component(part)?;
        }
        ensure!(
            names.insert(parts.join("/").nfc().collect::<String>().to_lowercase()),
            "duplicate transfer path"
        );
        total = total
            .checked_add(entry.size)
            .context("transfer too large")?;
        ensure_size(total)?;
        let path = parts.iter().fold(root.to_owned(), |p, part| p.join(part));
        if entry.is_dir {
            ensure!(entry.size == 0, "directory must have zero length");
            dirs.insert(parts.clone());
            if create {
                fs::create_dir(path)?;
            }
        } else if create {
            fs::File::create_new(path)?;
        }
    }
    Ok(total)
}

fn snapshot(source: &Path, target: &Path, entries: &mut Vec<TransferEntry>) -> Result<()> {
    ensure!(
        !fs::canonicalize(target.parent().context("missing staging directory")?)?
            .starts_with(fs::canonicalize(source)?),
        "the selected folder contains the attachment store"
    );
    let mut pending = vec![(source.to_owned(), Vec::<String>::new())];
    let mut total = 0usize;
    while let Some((path, components)) = pending.pop() {
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.is_dir() || metadata.is_file(),
            "links and special files are unsupported"
        );
        let size = if metadata.is_file() {
            usize::try_from(metadata.len())?
        } else {
            0
        };
        total = total.checked_add(size).context("transfer too large")?;
        ensure_size(total)?;
        let output = components
            .iter()
            .fold(target.to_owned(), |p, part| p.join(part));
        if metadata.is_dir() {
            fs::create_dir(&output)?;
            for item in fs::read_dir(&path)? {
                ensure!(
                    entries.len() + pending.len() < MAX_ATTACHMENT_FILES && components.len() < 256,
                    "too many entries"
                );
                let item = item?;
                let part = item
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("invalid name"))?;
                component(&part)?;
                let mut child = components.clone();
                child.push(part);
                pending.push((item.path(), child));
            }
        } else {
            let mut input = fs::File::open(path)?.take(size as u64 + 1);
            let mut dest = fs::File::create_new(output)?;
            ensure!(
                io::copy(&mut input, &mut dest)? == size as u64,
                "file changed during transfer"
            );
        }
        entries.push(TransferEntry {
            components,
            size,
            is_dir: metadata.is_dir(),
        });
    }
    Ok(())
}

// Selecting an old managed object may be its first new owner since the
// last sweep. Renew its grace period before the tag reaches a saved draft.
fn renew(path: &Path) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        };
        options
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    }
    options.open(path)?.set_modified(SystemTime::now())?;
    Ok(())
}

fn resolve(store: &AttachmentStore, path: &Path, identity: Option<FileIdentity>) -> Result<Reply> {
    ensure!(path.is_absolute(), "expected an absolute path on the host");
    let target = fs::canonicalize(path)?;
    let metadata = fs::metadata(&target)?;
    if let Some(expected) = identity {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let id = |m: fs::Metadata| format!("{}:{}", m.dev(), m.ino());
            ensure!(
                id(fs::symlink_metadata(path)?) == expected.entry
                    && id(metadata.clone()) == expected.target,
                "host does not see the same file"
            );
        }
        #[cfg(windows)]
        ensure!(
            windows_identity(path, true)? == expected.entry
                && windows_identity(path, false)? == expected.target,
            "host does not see the same file"
        );
        #[cfg(not(any(unix, windows)))]
        {
            let _ = expected;
            bail!("host identity unavailable");
        }
    }
    if metadata.is_dir() {
        fs::read_dir(&target)?;
    } else {
        ensure!(metadata.is_file(), "expected an ordinary file or directory");
        fs::File::open(&target)?;
    }
    // A user can pick an earlier upload from the host browser. Keep its
    // original ownership instead of exposing a deletable path as an original.
    if let Ok(root) = fs::canonicalize(&store.root)
        && let Ok(relative) = target.strip_prefix(root)
    {
        let mut parts = relative.iter();
        let id = parts
            .next()
            .and_then(|n| n.to_str())
            .and_then(|n| Uuid::parse_str(n).ok())
            .context("not a published attachment")?;
        ensure!(
            parts.next().is_some(),
            "expected an attachment below its ID"
        );
        let reference = format!("{ATTACHMENT_SCHEME}{id}");
        let path = store.root.join(relative);
        ensure!(
            path.starts_with(store.root.join(id.to_string())),
            "invalid attachment ID"
        );
        renew(&store.root.join(id.to_string()))?;
        let name = target
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid attachment name")?
            .to_owned();
        return Ok(Reply::Resolved {
            path,
            name,
            is_dir: metadata.is_dir(),
            reference: Some(reference),
        });
    }
    let blobs = store.root.with_file_name("blobs");
    if let Ok(root) = fs::canonicalize(&blobs)
        && let Ok(relative) = target.strip_prefix(&root)
    {
        let name = target
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid blob name")?
            .to_owned();
        let reference = format!("{}{name}", crate::blob_store::BLOB_SCHEME);
        let path = blobs.join(relative);
        ensure!(
            metadata.is_file()
                && !name.ends_with(".tmp")
                && crate::blob_store::BlobStore::new(blobs)
                    .path_for(&reference)
                    .as_ref()
                    == Some(&path),
            "not a published blob"
        );
        renew(&path)?;
        return Ok(Reply::Resolved {
            path,
            name,
            is_dir: false,
            reference: Some(reference),
        });
    }
    let temporary = |p: &Path| {
        p.starts_with(std::env::temp_dir())
            || fs::canonicalize(std::env::temp_dir()).is_ok_and(|root| p.starts_with(root))
            || ["/tmp", "/var/tmp", "/private/tmp", "/private/var/tmp"]
                .iter()
                .any(|root| p.starts_with(root))
    };
    if temporary(path) || temporary(&target) {
        let name = target
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid temporary name")?;
        component(name)?;
        let item = store.materialize(name, |destination| {
            let mut entries = Vec::new();
            snapshot(&target, destination, &mut entries).map_err(io::Error::other)?;
            manifest(destination, &entries, false).map_err(io::Error::other)?;
            Ok(metadata.is_dir())
        })?;
        return Ok(Reply::Resolved {
            path: item.path,
            name: item.name,
            is_dir: item.is_dir,
            reference: Some(item.reference),
        });
    }
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid host name")?
        .to_owned();
    Ok(Reply::Resolved {
        path: target,
        name,
        is_dir: metadata.is_dir(),
        reference: None,
    })
}

#[cfg(windows)]
fn windows_identity(path: &Path, entry: bool) -> std::io::Result<String> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, GetFileInformationByHandle,
    };
    let flags = FILE_FLAG_BACKUP_SEMANTICS
        | if entry {
            FILE_FLAG_OPEN_REPARSE_POINT
        } else {
            0
        };
    let handle = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(flags)
        .open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the live File owns the handle and info is writable for this call.
    if unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(format!(
        "{}:{}:{}",
        info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn setup() -> AttachmentStore {
        AttachmentStore::new(
            std::env::temp_dir().join(format!("launcher-transfer-{}", Uuid::new_v4())),
        )
    }
    fn entries() -> Vec<TransferEntry> {
        vec![
            TransferEntry {
                components: vec![],
                is_dir: true,
                size: 0,
            },
            TransferEntry {
                components: vec!["empty".into()],
                is_dir: true,
                size: 0,
            },
            TransferEntry {
                components: vec!["a.bin".into()],
                is_dir: false,
                size: 2,
            },
        ]
    }
    #[test]
    fn transfer_is_scoped_atomic_and_preserves_empty_directories() -> Result<()> {
        let store = setup();
        let session = TransferSession::default();
        let Reply::Ready { id, .. } = session.apply(
            &store,
            Op::BeginUpload {
                name: "目录".into(),
                entries: entries(),
            },
        )?
        else {
            panic!()
        };
        assert!(
            TransferSession::default()
                .apply(&store, Op::Status { id })
                .is_err()
        );
        let write = Op::WriteChunk {
            id,
            offset: 0,
            data: "AP8=".into(),
        };
        for _ in 0..2 {
            assert!(matches!(
                session.apply(&store, write.clone())?,
                Reply::Progress {
                    offset: 2,
                    total: 2
                }
            ));
        }
        assert!(!store.root.join(id.to_string()).exists());
        let Reply::Resolved { path, .. } = session.apply(&store, Op::Finish { id })? else {
            panic!()
        };
        assert!(path.join("empty").is_dir());
        let Reply::Resolved {
            reference,
            path: child,
            ..
        } = resolve(&store, &path.join("a.bin"), None)?
        else {
            panic!()
        };
        assert_eq!(child, path.join("a.bin"));
        assert_eq!(reference, Some(format!("{ATTACHMENT_SCHEME}{id}")));
        let Reply::Ready { id, entries, .. } = session.apply(&store, Op::BeginDownload { path })?
        else {
            panic!()
        };
        assert_eq!(entries.len(), 3);
        let Reply::Chunk { data, .. } = session.apply(&store, Op::ReadChunk { id, offset: 0 })?
        else {
            panic!()
        };
        assert_eq!(data, "AP8=");
        session.apply(&store, Op::Finish { id })?;
        fs::remove_dir_all(store.root)?;
        Ok(())
    }
    #[test]
    fn picking_a_legacy_blob_retains_its_owner_instead_of_returning_a_temporary_copy() -> Result<()>
    {
        let directory = std::env::temp_dir().join(format!("launcher-reselect-{}", Uuid::new_v4()));
        let store = AttachmentStore::new(directory.join("attachments"));
        let blobs = crate::blob_store::BlobStore::new(directory.join("blobs"));
        let original = blobs.store_image_bytes("image/png", &[1, 2, 3])?;
        let path = blobs.path_for(&original).unwrap();
        let Reply::Resolved {
            path: picked,
            reference,
            ..
        } = resolve(&store, &path, None)?
        else {
            panic!()
        };
        assert_eq!(path, picked);
        assert_eq!(reference.as_deref(), Some(original.as_str()));
        fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn staging_sweeps_skip_live_leases_but_reclaim_idle_and_crashed_transfers() -> Result<()> {
        let store = setup();
        let session = TransferSession::default();
        let Reply::Ready { id, .. } = session.apply(
            &store,
            Op::BeginUpload {
                name: "project".into(),
                entries: entries(),
            },
        )?
        else {
            panic!()
        };
        let staging = store.root.join(format!(".{id}.tmp"));
        let abandoned = store.root.join(format!(".{}.tmp", Uuid::new_v4()));
        fs::create_dir(&abandoned)?;
        fs::write(abandoned.join(".lease"), b"")?;
        fs::write(abandoned.join("orphan"), b"partial")?;
        let unrelated = store.root.join(".something.tmp");
        fs::create_dir(&unrelated)?;
        store.retain_unreferenced_older_than(&HashSet::new(), SystemTime::now() + INACTIVE)?;
        assert!(staging.is_dir() && unrelated.is_dir());
        assert!(!abandoned.exists());
        expire(&mut session.active.lock(), Instant::now() + INACTIVE);
        assert!(!staging.exists());
        assert!(session.apply(&store, Op::Finish { id }).is_err());
        fs::remove_dir_all(store.root)?;
        Ok(())
    }

    #[test]
    fn transfer_failure_cancellation_and_disconnect_remove_staging() -> Result<()> {
        let store = setup();
        let session = TransferSession::default();
        for name in ["../x", "x/y", "C:", "x\\y", ".", "nul", "a."] {
            assert!(
                session
                    .apply(
                        &store,
                        Op::BeginUpload {
                            name: name.into(),
                            entries: entries()
                        }
                    )
                    .is_err()
            );
        }
        let mut bad = entries();
        bad[2].size = MAX_ATTACHMENT_BYTES + 1;
        assert!(
            session
                .apply(
                    &store,
                    Op::BeginUpload {
                        name: "bad".into(),
                        entries: bad
                    }
                )
                .is_err()
        );
        let start = || -> Result<Uuid> {
            let Reply::Ready { id, .. } = session.apply(
                &store,
                Op::BeginUpload {
                    name: "x".into(),
                    entries: entries(),
                },
            )?
            else {
                panic!()
            };
            Ok(id)
        };
        assert!(session.apply(&store, Op::Finish { id: start()? }).is_err());
        assert!(
            session
                .apply(
                    &store,
                    Op::WriteChunk {
                        id: start()?,
                        offset: 1,
                        data: "AQ==".into()
                    }
                )
                .is_err()
        );
        session.apply(&store, Op::Cancel { id: start()? })?;
        start()?;
        drop(session);
        assert_eq!(fs::read_dir(&store.root)?.count(), 0);
        fs::remove_dir_all(store.root)?;
        Ok(())
    }
}
