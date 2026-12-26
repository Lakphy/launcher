use super::*;
use crate::app::host_picker::HostPickerMode;
use crate::persistence::ComposerDraftAttachment;
use anyhow::{Context as _, Result, ensure};
use base64::Engine as _;
use launcher_client::attachments::{
    FileIdentity, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_FILES, PathSource, PathTag,
    TRANSFER_CHUNK_BYTES, TransferEntry, TransferOperation as Op, TransferResult as Reply,
};
use launcher_client::{Command, DaemonClient, ResponsePayload};
use std::fs;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};

// Bound simultaneous file walks and transfer sockets during a bulk paste.
// Waiting here yields the background executor instead of tying up a thread.
static TRANSFER_SLOTS: smol::lock::Semaphore = smol::lock::Semaphore::new(4);

pub(super) enum Source {
    Device(PathBuf),
    Host(PathBuf),
    Clipboard(gpui::Image),
}

fn request(client: &DaemonClient, operation: Op) -> Result<Reply> {
    let reply = client.request(Uuid::nil(), Uuid::nil(), Command::Transfer { operation })?;
    let ResponsePayload::Transfer { result } = reply else {
        anyhow::bail!("invalid transfer response");
    };
    Ok(result)
}

fn device_identity(path: &Path) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let id = |m: fs::Metadata| format!("{}:{}", m.dev(), m.ino());
        Some(FileIdentity {
            entry: id(fs::symlink_metadata(path).ok()?),
            target: id(fs::metadata(path).ok()?),
        })
    }
    #[cfg(windows)]
    {
        Some(FileIdentity {
            entry: windows_identity(path, true).ok()?,
            target: windows_identity(path, false).ok()?,
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

fn enumerate(root: &Path) -> Result<Vec<TransferEntry>> {
    let mut entries = Vec::new();
    let mut pending = vec![(root.to_owned(), Vec::new())];
    let mut total = 0;
    while let Some((path, components)) = pending.pop() {
        let meta = fs::symlink_metadata(&path)?;
        ensure!(
            meta.is_dir() || meta.is_file(),
            "links and special files cannot be uploaded"
        );
        if meta.is_dir() {
            for file in fs::read_dir(path)? {
                ensure!(
                    entries.len() + pending.len() < MAX_ATTACHMENT_FILES,
                    "too many files"
                );
                let file = file?;
                let mut parts = components.clone();
                parts.push(
                    file.file_name()
                        .to_str()
                        .context("invalid file name")?
                        .to_owned(),
                );
                pending.push((file.path(), parts));
            }
        }
        let size = if meta.is_file() {
            usize::try_from(meta.len())?
        } else {
            0
        };
        ensure!(
            size <= MAX_ATTACHMENT_BYTES - total,
            "attachment exceeds 32 MB"
        );
        total += size;
        entries.push(TransferEntry {
            components,
            size,
            is_dir: meta.is_dir(),
        });
    }
    Ok(entries)
}

fn transfer(
    client: &DaemonClient,
    source: Source,
    name: String,
    local: bool,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<Reply> {
    let lane = client.transfer_connection()?;
    let client = lane.as_ref();
    let (file, bytes, entries) = match source {
        Source::Host(path) => {
            return request(
                client,
                Op::ResolvePath {
                    path,
                    identity: None,
                },
            );
        }
        Source::Device(path) => {
            if local
                && let Some(identity) = device_identity(&path)
                && let Ok(resolved) = request(
                    client,
                    Op::ResolvePath {
                        path: path.clone(),
                        identity: Some(identity),
                    },
                )
            {
                return Ok(resolved);
            }
            let entries = enumerate(&path)?;
            (Some(path), None, entries)
        }
        Source::Clipboard(image) => {
            let size = image.bytes.len();
            ensure!(size <= MAX_ATTACHMENT_BYTES, "image exceeds 32 MB");
            (
                None,
                Some(image.bytes),
                vec![TransferEntry {
                    components: vec![],
                    size,
                    is_dir: false,
                }],
            )
        }
    };
    let Reply::Ready { id, .. } = request(
        client,
        Op::BeginUpload {
            name,
            entries: entries.clone(),
        },
    )?
    else {
        anyhow::bail!("could not start upload");
    };
    let result = (|| {
        let mut chunk = vec![0; TRANSFER_CHUNK_BYTES];
        let mut offset = 0;
        for entry in entries.iter().filter(|e| !e.is_dir) {
            let mut input: Box<dyn Read + '_> = if let Some(root) = &file {
                let path = entry
                    .components
                    .iter()
                    .fold(root.clone(), |path, part| path.join(part));
                ensure!(
                    fs::symlink_metadata(&path)?.is_file(),
                    "file changed before upload"
                );
                Box::new(fs::File::open(path)?)
            } else {
                Box::new(bytes.as_deref().context("clipboard is empty")?)
            };
            let mut remaining = entry.size;
            while remaining > 0 {
                ensure!(
                    !cancelled.load(std::sync::atomic::Ordering::Relaxed),
                    "upload cancelled"
                );
                let count = remaining.min(chunk.len());
                input.read_exact(&mut chunk[..count])?;
                let data = base64::engine::general_purpose::STANDARD.encode(&chunk[..count]);
                let reply = request(client, Op::WriteChunk { id, offset, data })?;
                offset += count;
                remaining -= count;
                ensure!(
                    matches!(reply, Reply::Progress { offset: ack, .. } if ack == offset),
                    "invalid upload offset"
                );
            }
            ensure!(
                input.read(&mut chunk[..1])? == 0,
                "source changed during upload"
            );
        }
        ensure!(
            !cancelled.load(std::sync::atomic::Ordering::Relaxed),
            "upload cancelled"
        );
        request(client, Op::Finish { id })
    })();
    if result.is_err() {
        let _ = request(client, Op::Cancel { id });
    }
    result
}

/// Publish the complete file or tree in a single no-replace operation. A
/// separate existence check followed by rename can clobber another writer.
fn publish_download(from: &Path, to: &Path) -> Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::ffi::OsStrExt;
        let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
        let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
        // SAFETY: both buffers are live and NUL terminated throughout the call.
        let status = unsafe {
            #[cfg(target_os = "macos")]
            {
                libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL)
            }
            #[cfg(target_os = "linux")]
            {
                libc::syscall(
                    libc::SYS_renameat2,
                    libc::AT_FDCWD,
                    from.as_ptr(),
                    libc::AT_FDCWD,
                    to.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            }
        };
        if status != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
        let (from, to) = (wide(from), wide(to));
        // SAFETY: both paths remain NUL terminated through the Win32 call.
        if unsafe { windows_sys::Win32::Storage::FileSystem::MoveFileW(from.as_ptr(), to.as_ptr()) }
            == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        fs::hard_link(from, to)?;
        fs::remove_file(from)?;
    }
    Ok(())
}

fn receive(
    mut send: impl FnMut(Op) -> Result<Reply>,
    path: PathBuf,
    destination: PathBuf,
    cancelled: &AtomicBool,
) -> Result<()> {
    let check = || -> Result<()> {
        ensure!(!cancelled.load(Ordering::Relaxed), "download cancelled");
        Ok(())
    };
    check()?;
    let Reply::Ready { id, entries, .. } = send(Op::BeginDownload { path })? else {
        anyhow::bail!("cannot download");
    };
    let temporary = destination.with_file_name(format!(".launcher-{}.tmp", Uuid::new_v4()));
    let result = (|| {
        ensure!(
            !entries.is_empty() && entries.len() <= MAX_ATTACHMENT_FILES + 1,
            "invalid download manifest"
        );
        let mut offset = 0;
        for (index, entry) in entries.iter().enumerate() {
            check()?;
            ensure!(
                entry.components.is_empty() == (index == 0)
                    && (!entry.is_dir || entry.size == 0)
                    && entry.components.len() <= 256
                    && entry.size <= MAX_ATTACHMENT_BYTES - offset,
                "invalid download length"
            );
            let mut output = temporary.clone();
            for part in &entry.components {
                ensure!(
                    !part.is_empty()
                        && !part.contains(['/', '\\', ':'])
                        && part != "."
                        && part != "..",
                    "invalid path"
                );
                output.push(part);
            }
            if entry.is_dir {
                fs::create_dir(output)?;
                continue;
            }
            let mut file = fs::File::create_new(output)?;
            let mut remaining = entry.size;
            while remaining > 0 {
                check()?;
                let Reply::Chunk {
                    offset: received,
                    data,
                } = send(Op::ReadChunk { id, offset })?
                else {
                    anyhow::bail!("unexpected download response");
                };
                check()?;
                ensure!(
                    data.len() <= TRANSFER_CHUNK_BYTES.div_ceil(3) * 4,
                    "download chunk too large"
                );
                let bytes = base64::engine::general_purpose::STANDARD.decode(data)?;
                ensure!(
                    received == offset
                        && !bytes.is_empty()
                        && bytes.len() <= remaining.min(TRANSFER_CHUNK_BYTES),
                    "invalid download chunk"
                );
                file.write_all(&bytes)?;
                remaining -= bytes.len();
                offset += bytes.len();
            }
            file.sync_all()?;
        }
        check()?;
        ensure!(
            matches!(send(Op::Finish { id })?, Reply::Done),
            "incomplete download"
        );
        check()?;
        publish_download(&temporary, &destination)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = send(Op::Cancel { id });
        let _ = fs::remove_file(&temporary);
        let _ = fs::remove_dir_all(&temporary);
    }
    result
}

impl Launcher {
    pub(in crate::app) fn render_path_downloads(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.path_downloads.is_empty() {
            return None;
        }
        let mut panel = div()
            .absolute()
            .top(px(tokens::size::TITLEBAR_HEIGHT + 8.0))
            .right(tokens::space::md())
            .flex()
            .flex_col()
            .items_end()
            .gap(tokens::space::xs());
        for (&id, (name, cancelled)) in &self.path_downloads {
            let cancel = cancelled.clone();
            panel = panel.child(
                div()
                    .id(SharedString::from(format!("download-{id}")))
                    .occlude()
                    .flex()
                    .items_center()
                    .gap(tokens::space::sm())
                    .bg(theme.raised)
                    .rounded(tokens::radius::md())
                    .border_1()
                    .border_color(theme.border_strong)
                    .px(tokens::space::md())
                    .py(tokens::space::xs())
                    .text_size(tokens::font::subhead())
                    .text_color(theme.text)
                    .child(icon(
                        "icons/cloud-download.svg",
                        tokens::size::ICON_SM,
                        theme.text_secondary,
                    ))
                    .child(div().max_w(px(220.)).truncate().child(name.clone()))
                    .child(
                        button(
                            SharedString::from(format!("cancel-download-{id}")),
                            ButtonVariant::Secondary,
                            ButtonSize::Sm,
                            false,
                            &theme,
                        )
                        .tab_index(0)
                        .label(tr!("common.cancel"))
                        .on_activation(cx, move |this, _, cx| {
                            cancel.store(true, Ordering::Relaxed);
                            this.path_downloads.remove(&id);
                            cx.notify();
                        }),
                    ),
            );
        }
        Some(panel.into_any_element())
    }

    pub(in crate::app) fn download_host_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let name = path
            .to_string_lossy()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("download")
            .to_owned();
        let origin = self.server.applied_connection();
        let picker = cx.prompt_for_new_path(Path::new(""), Some(&name));
        cx.spawn(async move |this, cx| {
            let destination = match picker.await {
                Ok(Ok(Some(destination))) => destination,
                Ok(Err(error)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.show_warning_toast(error.to_string());
                        cx.notify();
                    });
                    return;
                }
                _ => return,
            };
            let id = Uuid::new_v4();
            let cancelled = Arc::new(AtomicBool::new(false));
            let started = this.update(cx, |this, cx| {
                if !this.server.accepts(&origin) {
                    return false;
                }
                this.server.note_write();
                this.path_downloads
                    .insert(id, (name.into(), cancelled.clone()));
                cx.notify();
                true
            });
            if !matches!(started, Ok(true)) {
                return;
            }
            let result = cx
                .background_executor()
                .spawn(async move {
                    let _slot = TRANSFER_SLOTS.acquire().await;
                    ensure!(!cancelled.load(Ordering::Relaxed), "download cancelled");
                    let lane = origin.client.transfer_connection()?;
                    receive(|op| request(&lane, op), path, destination, &cancelled)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.path_downloads.remove(&id).is_some() {
                    if let Err(error) = result {
                        this.show_warning_toast(error.to_string());
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn insert_source(&mut self, source: Source, cx: &mut Context<Self>) {
        let origin = self.server.applied_connection();
        let client = origin.client.clone();
        if !self.server.accepts(&origin)
            || !client
                .daemon_info()
                .capabilities
                .iter()
                .any(|cap| cap == "pathTransfers")
        {
            self.show_warning_toast(tr!("file_picker.unsupported"));
            cx.notify();
            return;
        }
        let name = match &source {
            Source::Device(path) => path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            Source::Host(path) => path
                .to_string_lossy()
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or_default()
                .to_owned(),
            Source::Clipboard(image) => format!(
                "image.{}",
                image.format.mime_type().trim_start_matches("image/")
            ),
        };
        let id = Uuid::new_v4().to_string();
        self.composer.update(cx, |input, cx| {
            input.insert_pending_path(id.clone(), name.clone(), cx)
        });
        let supervisor = self.server.daemon.clone();
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.server.note_write();
        self.server
            .path_uploads
            .insert(id.clone(), cancelled.clone());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let _slot = TRANSFER_SLOTS.acquire().await;
                    ensure!(!cancelled.load(Ordering::Relaxed), "upload cancelled");
                    ensure!(
                        client.same_connection(&supervisor.client()),
                        "connection changed"
                    );
                    let local = matches!(source, Source::Device(_))
                        && supervisor.can_reference_device_paths()
                        && client.same_connection(&supervisor.client());
                    transfer(&client, source, name, local, &cancelled)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.server.path_uploads.remove(&id).is_none() {
                    return;
                }
                let result = if this.server.accepts(&origin) {
                    result
                } else {
                    Err(anyhow::anyhow!(
                        "Connection changed. Select the file again."
                    ))
                };
                match result {
                    Ok(Reply::Resolved {
                        path,
                        name,
                        is_dir,
                        reference,
                    }) => {
                        let item = ComposerDraftAttachment {
                            is_image: !is_dir && is_image_attachment_path(Path::new(&name)),
                            is_dir,
                            mention: path.display().to_string(),
                            path,
                            name,
                            tag: Some(PathTag {
                                id: id.clone(),
                                start: 0,
                                end: 0,
                                source: if reference.is_some() {
                                    PathSource::Managed
                                } else {
                                    PathSource::Original
                                },
                            }),
                            blob_reference: reference,
                        };
                        this.complete_path(&id, Some(item), cx);
                    }
                    failure => {
                        this.complete_path(&id, None, cx);
                        this.show_warning_toast(match failure {
                            Err(error) => error.to_string(),
                            _ => tr!("file_picker.unsupported").to_string(),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_device_paths(&mut self, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: true,
            multiple: true,
            prompt: None,
        });
        let owner = self.selected_composer_draft_key();
        let origin = self.server.applied_connection();
        cx.spawn(async move |this, cx| {
            let result = picker.await;
            let _ = this.update(cx, |this, cx| {
                if !this.server.accepts(&origin) || this.selected_composer_draft_key() != owner {
                    return;
                }
                match result {
                    Ok(Ok(Some(paths))) => {
                        this.stage_attachment_paths(&paths, cx);
                    }
                    Ok(Err(error)) => this.show_warning_toast(error.to_string()),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn path_menu(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let handle = self.menu_handle("composer-paths", cx);
        let menu_open = handle.is_open();
        let weak = cx.entity().downgrade();
        dropdown_menu(
            icon_button("composer-paths", "icons/paperclip.svg", theme)
                .track_focus(handle.trigger_focus())
                .when(menu_open, |element| element.bg(theme.overlay_strong))
                .tooltip(tr!("file_picker.attach")),
            "composer-paths-menu",
            &handle,
            MenuAlign::AboveLeft,
            move |cx| {
                let host = weak.clone();
                let device = weak.clone();
                let mut items = vec![
                    MenuItem::new(tr!("composer.attach_daemon"), move |_, cx| {
                        let _ = host.update(cx, |this, cx| {
                            this.pick_host_path(
                                HostPickerMode::Attachment,
                                this.selected_workspace_path().map(Path::to_owned),
                                cx,
                                |this, path, cx| this.insert_source(Source::Host(path), cx),
                            );
                        });
                    })
                    .icon("icons/folder-open.svg"),
                    MenuItem::new(tr!("composer.upload_device"), move |_, cx| {
                        let _ = device.update(cx, |this, cx| this.choose_device_paths(cx));
                    })
                    .icon("icons/cloud-upload.svg"),
                ];
                if let Some(entity) = weak.upgrade() {
                    let this = entity.read(cx);
                    let mut attachment_items = Vec::new();
                    for item in this.composer.read(cx).path_draft(cx).attachments {
                        let Some(tag) = item.tag else {
                            continue;
                        };
                        let owner = weak.clone();
                        if tag.source == PathSource::Pending {
                            let id = tag.id;
                            attachment_items.push(
                                MenuItem::new(
                                    tr!("composer.remove_attachment", name = item.name),
                                    move |_, cx| {
                                        let _ = owner.update(cx, |this, cx| {
                                            this.composer
                                                .update(cx, |input, cx| input.remove_path(&id, cx))
                                        });
                                    },
                                )
                                .icon("icons/x.svg"),
                            );
                        } else {
                            let path = item.path;
                            attachment_items.push(
                                MenuItem::new(
                                    format!("{} · {}", tr!("files.download_host"), path.display()),
                                    move |_, cx| {
                                        let _ = owner.update(cx, |this, cx| {
                                            this.download_host_path(path.clone(), cx)
                                        });
                                    },
                                )
                                .icon("icons/download.svg"),
                            );
                        }
                    }
                    if !attachment_items.is_empty() {
                        items.push(MenuItem::Separator);
                        items.extend(attachment_items);
                    }
                }
                items
            },
        )
        .into_any_element()
    }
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

    #[test]
    fn publishing_a_download_never_replaces_a_competing_file_or_empty_directory() {
        let root = std::env::temp_dir().join(format!("launcher-publish-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        for folder in [false, true] {
            let src = root.join("new");
            let dest = root.join("existing");
            if folder {
                fs::create_dir(&src).unwrap();
                fs::create_dir(&dest).unwrap();
            } else {
                fs::write(&src, b"new").unwrap();
                fs::write(&dest, b"keep").unwrap();
            }
            assert!(publish_download(&src, &dest).is_err());
            assert!(src.exists());
            if !folder {
                assert_eq!(fs::read(&dest).unwrap(), b"keep");
                fs::remove_file(&dest).unwrap();
                fs::remove_file(&src).unwrap();
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelling_a_download_discards_the_partial_directory_before_commit() {
        let root = std::env::temp_dir().join(format!("launcher-cancel-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let flag = AtomicBool::new(false);
        let mut aborted = false;
        let id = Uuid::new_v4();
        let result = receive(
            |op| {
                Ok(match op {
                    Op::BeginDownload { .. } => Reply::Ready {
                        id,
                        name: "folder".into(),
                        entries: vec![
                            TransferEntry {
                                components: vec![],
                                is_dir: true,
                                size: 0,
                            },
                            TransferEntry {
                                components: vec!["file".into()],
                                is_dir: false,
                                size: 2,
                            },
                        ],
                    },
                    Op::ReadChunk { offset, .. } => {
                        if offset == 1 {
                            flag.store(true, Ordering::Relaxed);
                        }
                        Reply::Chunk {
                            offset,
                            data: "YQ==".into(),
                        }
                    }
                    Op::Cancel { id: received } => {
                        assert_eq!(received, id);
                        aborted = true;
                        Reply::Done
                    }
                    _ => panic!("a cancelled download cannot be published"),
                })
            },
            root.join("host"),
            root.join("device"),
            &flag,
        );
        assert!(result.is_err());
        assert!(aborted);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir(root).unwrap();
    }
}

#[cfg(test)]
pub(in crate::app) fn upload_file(source: &server::Connection, path: &Path) -> PathBuf {
    let Reply::Resolved { path, .. } = transfer(
        &source.client,
        Source::Device(path.into()),
        "upload.txt".into(),
        false,
        &AtomicBool::new(false),
    )
    .unwrap() else {
        panic!("expected uploaded path")
    };
    path
}
