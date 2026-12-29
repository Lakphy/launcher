use super::*;
use crate::app::host_picker::HostPickerMode;
use crate::composer_complete::{CommandScope, FileEntry, SlashCommand};
use crate::input::{HoveredPathTag, HoveredTagPayload, SemanticTag, SemanticTagInfo};
use crate::persistence::ComposerDraftAttachment;
use crate::theme::TagTone;
use anyhow::{Context as _, Result, ensure};
use base64::Engine as _;
use gpui::{Anchor, ObjectFit, anchored, deferred, img};
use launcher_client::attachments::{
    FileIdentity, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_FILES, PathSource, PathTag,
    TRANSFER_CHUNK_BYTES, TransferEntry, TransferOperation as Op, TransferResult as Reply,
};
use launcher_client::workspace::{WorkspaceOperation, WorkspaceResult};
use launcher_client::{Command, DaemonClient, ResponsePayload, WorkspaceClient};
use std::fs;
use std::io::{Cursor, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};

const TAG_PREVIEW_CACHE_CAP: usize = 24;
const TAG_PREVIEW_MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const TAG_PREVIEW_MAX_TEXT_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub(in crate::app) enum ComposerTagPreview {
    Loading,
    Image {
        image: Arc<gpui::Image>,
        dimensions: Option<SharedString>,
    },
    Text(SharedString),
    Unavailable,
}

fn tag_preview_key(item: &ComposerDraftAttachment) -> String {
    item.blob_reference
        .clone()
        .unwrap_or_else(|| item.path.to_string_lossy().into_owned())
}

fn is_absolute_mention_path(path: &str) -> bool {
    path.starts_with('/')
        || Path::new(path).is_absolute()
        || (path.len() >= 3
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':'
            && matches!(path.as_bytes()[2], b'/' | b'\\'))
}

fn mention_preview_key(root: Option<&Path>, path: &str) -> Option<String> {
    if is_absolute_mention_path(path) {
        Some(format!("mention:abs:{path}"))
    } else {
        root.map(|root| format!("mention:{}:{path}", root.display()))
    }
}

fn command_tag_tone(scope: CommandScope) -> TagTone {
    match scope {
        CommandScope::Skill => TagTone::Skill,
        CommandScope::Builtin | CommandScope::Launcher => TagTone::CommandBuiltin,
        CommandScope::Project | CommandScope::User => TagTone::CommandCustom,
    }
}

fn command_tag_icon(scope: CommandScope) -> &'static str {
    match scope {
        CommandScope::Skill => "icons/sparkle.svg",
        CommandScope::Builtin | CommandScope::Launcher => "icons/command.svg",
        CommandScope::Project | CommandScope::User => "icons/slash.svg",
    }
}

fn overlaps_any(range: &Range<usize>, blocked: &[Range<usize>]) -> bool {
    blocked
        .iter()
        .any(|span| span.start < range.end && span.end > range.start)
}

fn looks_like_file_mention(mention: &str, files: &[FileEntry]) -> Option<bool> {
    if mention.is_empty() {
        return None;
    }
    if let Some(entry) = files.iter().find(|entry| entry.path == mention) {
        return Some(entry.is_dir);
    }
    let trimmed = mention.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if mention.ends_with('/') {
        return Some(true);
    }
    if trimmed.contains('/')
        || Path::new(trimmed)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric()))
    {
        return Some(false);
    }
    None
}

/// Parse committed slash commands, inline skills, and `@` file mentions into
/// inline semantic tags. Tokens are only pillified once followed by whitespace
/// so active typing and autocomplete filtering never jitter.
///
/// Only the first non-whitespace token of the composer can pillify session or
/// custom commands (`Builtin`, `Launcher`, `Project`, `User`); later `/` tokens
/// pillify `Skill` entries only.
fn extract_semantic_tags(
    content: &str,
    path_ranges: &[Range<usize>],
    commands: &[SlashCommand],
    files: &[FileEntry],
) -> Vec<SemanticTag> {
    if content.is_empty() {
        return Vec::new();
    }
    let first_non_ws = content.find(|c: char| !c.is_whitespace());
    let mut tags = Vec::new();
    let mut cursor = 0;
    while cursor < content.len() {
        let Some(ws_rel) = content[cursor..].find(|c: char| !c.is_whitespace()) else {
            break;
        };
        let token_start = cursor + ws_rel;
        let token_end = content[token_start..]
            .find(char::is_whitespace)
            .map_or(content.len(), |idx| token_start + idx);
        cursor = token_end;

        let followed_by_space =
            token_end < content.len() && content[token_end..].starts_with(char::is_whitespace);
        if !followed_by_space {
            continue;
        }
        let token = &content[token_start..token_end];
        let token_range = token_start..token_end;

        if let Some(raw_name) = token.strip_prefix('/')
            && !raw_name.is_empty()
            && !overlaps_any(&token_range, path_ranges)
        {
            let at_prompt_start = Some(token_start) == first_non_ws;
            let matched = commands.iter().find(|cmd| {
                let scope_allowed = at_prompt_start || cmd.scope == CommandScope::Skill;
                scope_allowed
                    && (cmd.name == raw_name
                        || raw_name
                            .strip_prefix("skill:")
                            .is_some_and(|n| cmd.scope == CommandScope::Skill && cmd.name == n))
            });
            if let Some(cmd) = matched {
                tags.push(SemanticTag {
                    range: token_range,
                    sigil_len: 1,
                    id: format!("cmd:{token_start}:{raw_name}"),
                    tone: command_tag_tone(cmd.scope),
                    icon: command_tag_icon(cmd.scope),
                    info: SemanticTagInfo::Command {
                        name: cmd.name.clone(),
                        scope: cmd.scope,
                        argument_hint: cmd.argument_hint.clone(),
                        description: crate::composer_complete::localized_command_description(cmd),
                    },
                });
                continue;
            }
        }

        if let Some(rel_at) = token.find('@') {
            let at_pos = token_start + rel_at;
            let boundary_ok = at_pos == 0
                || content[..at_pos]
                    .chars()
                    .next_back()
                    .is_some_and(crate::composer_complete::is_mention_boundary_before);
            let range = at_pos..token_end;
            if !boundary_ok || at_pos + 1 >= token_end || overlaps_any(&range, path_ranges) {
                continue;
            }
            let mention = &content[at_pos + 1..token_end];
            let Some(is_dir) = looks_like_file_mention(mention, files) else {
                continue;
            };
            let icon = if is_dir {
                "icons/folder.svg"
            } else {
                right_panel::file_icon_for_name(mention.trim_end_matches('/'))
            };
            tags.push(SemanticTag {
                range,
                sigil_len: 1,
                id: format!("mention:{at_pos}:{mention}"),
                tone: TagTone::Mention,
                icon,
                info: SemanticTagInfo::Mention {
                    path: mention.to_owned(),
                    is_dir,
                },
            });
        }
    }
    tags
}

fn is_text_preview_name(name: &str) -> bool {
    const TEXT_EXTS: &[&str] = &[
        "txt", "md", "markdown", "rst", "csv", "tsv", "log", "rs", "swift", "c", "cpp", "cc", "h",
        "hpp", "go", "java", "kt", "js", "mjs", "cjs", "jsx", "ts", "tsx", "css", "html", "xml",
        "json", "jsonc", "yaml", "yml", "toml", "sql", "sh", "zsh", "bash", "py", "rb", "php",
        "lua", "vue", "svelte", "env", "ini", "cfg", "conf", "diff", "patch",
    ];
    if matches!(
        name,
        "README" | "LICENSE" | "Makefile" | "Dockerfile" | "Justfile"
    ) {
        return true;
    }
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| TEXT_EXTS.contains(&ext.to_ascii_lowercase().as_str()))
}

fn excerpt_preview(text: &str) -> Option<SharedString> {
    if text.len() > TAG_PREVIEW_MAX_TEXT_BYTES
        || text.trim().is_empty()
        || text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
    {
        return None;
    }
    let end = text.char_indices().nth(1024).map_or(text.len(), |(i, _)| i);
    let lines = text[..end]
        .lines()
        .take(10)
        .map(|line| {
            let trimmed_end = line.char_indices().nth(120).map_or(line.len(), |(i, _)| i);
            line[..trimmed_end].replace('\t', "    ")
        })
        .collect::<Vec<_>>()
        .join("\n");
    (!lines.trim().is_empty()).then(|| SharedString::from(lines))
}

fn image_dimensions_label(bytes: &[u8]) -> Option<SharedString> {
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let (width, height) = reader.into_dimensions().ok()?;
    Some(format!("{width} × {height}").into())
}

fn decode_image_data_url(data: &str) -> Option<(gpui::ImageFormat, Vec<u8>)> {
    let (header, payload) = data.split_once(',')?;
    let format = match header {
        "data:image/png;base64" => gpui::ImageFormat::Png,
        "data:image/jpeg;base64" => gpui::ImageFormat::Jpeg,
        "data:image/gif;base64" => gpui::ImageFormat::Gif,
        "data:image/webp;base64" => gpui::ImageFormat::Webp,
        _ => return None,
    };
    if payload.len() > TAG_PREVIEW_MAX_IMAGE_BYTES.div_ceil(3) * 4 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()?;
    (bytes.len() <= TAG_PREVIEW_MAX_IMAGE_BYTES).then_some((format, bytes))
}

fn split_host_parent_and_name(path: &Path) -> Option<(PathBuf, String)> {
    let raw = path.to_string_lossy();
    let sep = raw.rfind(['/', '\\'])?;
    let name = &raw[sep + 1..];
    if name.is_empty() {
        return None;
    }
    let parent = if sep == 0 {
        PathBuf::from(&raw[..=0])
    } else {
        PathBuf::from(&raw[..sep])
    };
    Some((parent, name.to_owned()))
}

pub(in crate::app) enum Source {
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
        let slots = self.server.transfer_slots.clone();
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
                    let _slot = slots.acquire().await;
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

    pub(in crate::app) fn insert_source(&mut self, source: Source, cx: &mut Context<Self>) {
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
        if let Source::Clipboard(image) = &source {
            let dimensions = image_dimensions_label(&image.bytes);
            self.cache_composer_tag_preview(
                id.clone(),
                ComposerTagPreview::Image {
                    image: Arc::new(image.clone()),
                    dimensions,
                },
            );
        }
        self.composer.update(cx, |input, cx| {
            input.insert_pending_path(id.clone(), name.clone(), cx)
        });
        let supervisor = self.server.daemon.clone();
        let slots = self.server.transfer_slots.clone();
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.server.note_write();
        self.server
            .path_uploads
            .insert(id.clone(), cancelled.clone());
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let _slot = slots.acquire().await;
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

    pub(in crate::app) fn sync_composer_semantic_tags(&mut self, cx: &mut Context<Self>) {
        let (content, path_ranges) = {
            let composer = self.composer.read(cx);
            (composer.content(cx).to_owned(), composer.path_span_ranges(cx))
        };
        let tags = extract_semantic_tags(
            &content,
            &path_ranges,
            &self.slash_command_index,
            &self.mention_file_index,
        );
        self.composer
            .update(cx, |composer, cx| composer.set_semantic_tags(tags, cx));
    }

    fn cache_composer_tag_preview(&mut self, key: String, value: ComposerTagPreview) {
        if self.composer_tag_previews.len() >= TAG_PREVIEW_CACHE_CAP
            && !self.composer_tag_previews.contains_key(&key)
        {
            let active_id = self.composer_tag_hover.as_ref().map(|tag| tag.id.as_str());
            let active_key = self
                .composer_tag_hover
                .as_ref()
                .and_then(|tag| match &tag.payload {
                    HoveredTagPayload::Attachment(item) => Some(tag_preview_key(item)),
                    HoveredTagPayload::Mention { path, .. } => {
                        mention_preview_key(self.selected_workspace_path(), path)
                    }
                    HoveredTagPayload::Command { .. } => None,
                });
            if let Some(evict) = self
                .composer_tag_previews
                .keys()
                .find(|existing| {
                    Some(existing.as_str()) != active_id && Some(*existing) != active_key.as_ref()
                })
                .cloned()
            {
                self.composer_tag_previews.remove(&evict);
            }
        }
        self.composer_tag_previews.insert(key, value);
    }

    fn lookup_composer_tag_preview(
        &self,
        id: &str,
        item: &ComposerDraftAttachment,
    ) -> Option<&ComposerTagPreview> {
        if let Some(found) = self.composer_tag_previews.get(id) {
            return Some(found);
        }
        let key = tag_preview_key(item);
        if !key.is_empty()
            && let Some(found) = self.composer_tag_previews.get(&key)
        {
            return Some(found);
        }
        None
    }

    pub(in crate::app) fn set_composer_tag_hover(
        &mut self,
        next: Option<HoveredPathTag>,
        cx: &mut Context<Self>,
    ) {
        self.composer_tag_hover = next.clone();
        if let Some(hovered) = next {
            match &hovered.payload {
                HoveredTagPayload::Attachment(item) => {
                    self.ensure_composer_tag_preview(&hovered.id, item, cx);
                }
                HoveredTagPayload::Mention { path, is_dir } if !is_dir => {
                    self.ensure_composer_mention_preview(path, cx);
                }
                _ => {}
            }
        }
        cx.notify();
    }

    fn ensure_composer_mention_preview(&mut self, mention_path: &str, cx: &mut Context<Self>) {
        let absolute = is_absolute_mention_path(mention_path);
        let root_opt = self.selected_workspace_path().map(Path::to_owned);
        let Some(key) = mention_preview_key(root_opt.as_deref(), mention_path) else {
            return;
        };
        if self.composer_tag_previews.contains_key(&key) {
            return;
        }
        let want_image = is_image_attachment_path(Path::new(mention_path));
        let want_text = !want_image
            && Path::new(mention_path)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_text_preview_name);
        if !want_image && !want_text {
            self.cache_composer_tag_preview(key, ComposerTagPreview::Unavailable);
            return;
        }
        let target = if absolute {
            let Some((parent, name)) = split_host_parent_and_name(Path::new(mention_path)) else {
                self.cache_composer_tag_preview(key, ComposerTagPreview::Unavailable);
                return;
            };
            (parent, PathBuf::from(name), PathBuf::from(mention_path))
        } else {
            let Some(root) = root_opt else {
                return;
            };
            let rel = PathBuf::from(mention_path);
            let full = root.join(&rel);
            (root, rel, full)
        };
        self.cache_composer_tag_preview(key.clone(), ComposerTagPreview::Loading);
        let origin = self.server.applied_connection();
        let slots = self.server.preview_slots.clone();
        cx.spawn(async move |this, cx| {
            let client = origin.client.clone();
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let _permit = slots.acquire().await;
                    let workspace = WorkspaceClient::new(client);
                    let (root, relative_path, full_path) = target;
                    if want_image {
                        if let Ok(WorkspaceResult::Resource {
                            image_data_url: Some(data),
                            ..
                        }) = workspace.request(WorkspaceOperation::ResolveResource {
                            root,
                            base: None,
                            path: full_path,
                            image: true,
                        }) && let Some((format, bytes)) = decode_image_data_url(&data)
                        {
                            let dimensions = image_dimensions_label(&bytes);
                            return ComposerTagPreview::Image {
                                image: Arc::new(gpui::Image::from_bytes(format, bytes)),
                                dimensions,
                            };
                        }
                        return ComposerTagPreview::Unavailable;
                    }
                    if let Ok(WorkspaceResult::TextFile { content, .. }) =
                        workspace.request(WorkspaceOperation::ReadTextFile {
                            root,
                            relative_path,
                        })
                        && let Some(excerpt) = excerpt_preview(&content)
                    {
                        return ComposerTagPreview::Text(excerpt);
                    }
                    ComposerTagPreview::Unavailable
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.server.accepts(&origin) {
                    return;
                }
                this.cache_composer_tag_preview(key, loaded);
                cx.notify();
            });
        })
        .detach();
    }

    pub(in crate::app) fn open_composer_tag_preview(
        &mut self,
        item: ComposerDraftAttachment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !item.is_image {
            return;
        }
        let id = item
            .tag
            .as_ref()
            .map(|tag| tag.id.as_str())
            .unwrap_or_default();
        if let Some(ComposerTagPreview::Image { image, .. }) =
            self.lookup_composer_tag_preview(id, &item)
        {
            self.open_image_preview(image.clone(), SharedString::from(item.name), window, cx);
            return;
        }
        if let Some(reference) = item.blob_reference.as_deref()
            && let Some(image) =
                self.image_for_reference(reference, Some(&item.path), Some(&item.name), cx)
        {
            self.open_image_preview(image, SharedString::from(item.name), window, cx);
        }
    }

    fn ensure_composer_tag_preview(
        &mut self,
        id: &str,
        item: &ComposerDraftAttachment,
        cx: &mut Context<Self>,
    ) {
        let pending = item
            .tag
            .as_ref()
            .is_some_and(|tag| tag.source == PathSource::Pending);
        if pending || item.is_dir {
            return;
        }
        if self.lookup_composer_tag_preview(id, item).is_some() {
            return;
        }
        let key = tag_preview_key(item);
        if key.is_empty() {
            return;
        }
        let want_image = item.is_image;
        let want_text = !want_image && is_text_preview_name(&item.name);
        if !want_image && !want_text {
            self.cache_composer_tag_preview(key, ComposerTagPreview::Unavailable);
            return;
        }

        self.cache_composer_tag_preview(key.clone(), ComposerTagPreview::Loading);
        let origin = self.server.applied_connection();
        let slots = self.server.preview_slots.clone();
        let item = item.clone();
        cx.spawn(async move |this, cx| {
            let client = origin.client.clone();
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let _permit = slots.acquire().await;
                    if want_image {
                        if let Some(reference) = item.blob_reference.as_deref()
                            && let Some(format) = image_preview::image_format_for_name(&item.name)
                                .or_else(|| image_preview::image_format_for_name(reference))
                            && let Some(bytes) =
                                launcher_client::persistence::read_remote_reference_from(
                                    reference,
                                    Some(&item.path),
                                    &client,
                                )
                            && bytes.len() <= TAG_PREVIEW_MAX_IMAGE_BYTES
                        {
                            let dimensions = image_dimensions_label(&bytes);
                            return ComposerTagPreview::Image {
                                image: Arc::new(gpui::Image::from_bytes(format, bytes)),
                                dimensions,
                            };
                        }
                        if let Some((parent, _)) = split_host_parent_and_name(&item.path)
                            && let Ok(WorkspaceResult::Resource {
                                image_data_url: Some(data),
                                ..
                            }) = WorkspaceClient::new(client).request(
                                WorkspaceOperation::ResolveResource {
                                    root: parent,
                                    base: None,
                                    path: item.path.clone(),
                                    image: true,
                                },
                            )
                            && let Some((format, bytes)) = decode_image_data_url(&data)
                        {
                            let dimensions = image_dimensions_label(&bytes);
                            return ComposerTagPreview::Image {
                                image: Arc::new(gpui::Image::from_bytes(format, bytes)),
                                dimensions,
                            };
                        }
                        return ComposerTagPreview::Unavailable;
                    }

                    if let Some((parent, name)) = split_host_parent_and_name(&item.path)
                        && let Ok(WorkspaceResult::TextFile { content, .. }) =
                            WorkspaceClient::new(client.clone()).request(
                                WorkspaceOperation::ReadTextFile {
                                    root: parent,
                                    relative_path: PathBuf::from(name),
                                },
                            )
                        && let Some(excerpt) = excerpt_preview(&content)
                    {
                        return ComposerTagPreview::Text(excerpt);
                    }
                    if let Some(reference) = item.blob_reference.as_deref()
                        && let Some(bytes) =
                            launcher_client::persistence::read_remote_reference_from(
                                reference,
                                Some(&item.path),
                                &client,
                            )
                        && bytes.len() <= TAG_PREVIEW_MAX_TEXT_BYTES
                        && let Ok(text) = String::from_utf8(bytes)
                        && let Some(excerpt) = excerpt_preview(&text)
                    {
                        return ComposerTagPreview::Text(excerpt);
                    }
                    ComposerTagPreview::Unavailable
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.server.accepts(&origin) {
                    return;
                }
                this.cache_composer_tag_preview(key, loaded);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_composer_tag_preview(&self, theme: &Theme) -> Option<AnyElement> {
        let hovered = self.composer_tag_hover.as_ref()?;
        let palette = theme.tag_palette(hovered.tone);
        let badge = |label: SharedString| {
            div()
                .h(px(18.0))
                .px(px(6.0))
                .flex_none()
                .rounded(tokens::radius::xs())
                .bg(palette.bg)
                .border_1()
                .border_color(palette.border)
                .flex()
                .items_center()
                .text_size(tokens::font::caption())
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.text)
                .child(label)
        };

        let card = match &hovered.payload {
            HoveredTagPayload::Command {
                name,
                scope,
                argument_hint,
                description,
            } => div()
                .w(px(292.0))
                .p(px(10.0))
                .rounded(tokens::radius::md())
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.raised)
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .size(px(22.0))
                                .flex_none()
                                .rounded(tokens::radius::xs())
                                .bg(palette.bg)
                                .border_1()
                                .border_color(palette.border)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(icon(hovered.icon, 12.0, palette.icon)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .truncate()
                                        .text_size(tokens::font::subhead())
                                        .line_height(tokens::font::subhead_line())
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child(SharedString::from(format!("/{name}"))),
                                )
                                .when_some(argument_hint.clone(), |row, hint| {
                                    row.child(
                                        div()
                                            .truncate()
                                            .text_size(tokens::font::caption())
                                            .text_color(theme.text_ghost)
                                            .child(SharedString::from(hint)),
                                    )
                                }),
                        )
                        .child(badge(SharedString::from(scope.label()))),
                )
                .when(!description.is_empty(), |card| {
                    card.child(
                        div()
                            .text_size(tokens::font::subhead())
                            .line_height(tokens::font::subhead_line())
                            .text_color(theme.text_secondary)
                            .whitespace_normal()
                            .child(SharedString::from(description.clone())),
                    )
                }),
            HoveredTagPayload::Attachment(_) | HoveredTagPayload::Mention { .. } => {
                let (title, path_text, kind_label, preview) = match &hovered.payload {
                    HoveredTagPayload::Attachment(item) => {
                        let pending = item
                            .tag
                            .as_ref()
                            .is_some_and(|tag| tag.source == PathSource::Pending);
                        let title = SharedString::from(if item.name.is_empty() {
                            "…".to_owned()
                        } else {
                            item.name.clone()
                        });
                        let path_text = if pending {
                            SharedString::from(tr!("common.loading"))
                        } else if !item.path.as_os_str().is_empty() {
                            SharedString::from(item.path.display().to_string())
                        } else {
                            SharedString::from(item.mention.clone())
                        };
                        let kind_label = SharedString::from(if pending {
                            tr!("common.loading")
                        } else if item.is_dir {
                            "Folder".to_owned()
                        } else if item.is_image {
                            "Image".to_owned()
                        } else {
                            Path::new(&item.name)
                                .extension()
                                .and_then(|ext| ext.to_str())
                                .map(|ext| ext.to_ascii_uppercase())
                                .unwrap_or_else(|| "File".to_owned())
                        });
                        (
                            title,
                            path_text,
                            kind_label,
                            self.lookup_composer_tag_preview(&hovered.id, item),
                        )
                    }
                    HoveredTagPayload::Mention { path, is_dir } => {
                        let trimmed = path.trim_end_matches('/');
                        let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
                        let preview = mention_preview_key(self.selected_workspace_path(), path)
                            .and_then(|key| self.composer_tag_previews.get(&key));
                        let kind_label = SharedString::from(if *is_dir {
                            "Folder".to_owned()
                        } else if is_absolute_mention_path(path) {
                            "Absolute".to_owned()
                        } else {
                            "Mention".to_owned()
                        });
                        (
                            SharedString::from(name.to_owned()),
                            SharedString::from(path.clone()),
                            kind_label,
                            preview,
                        )
                    }
                    HoveredTagPayload::Command { .. } => unreachable!(),
                };
                match preview {
                    Some(ComposerTagPreview::Image { image, dimensions }) => {
                        let inner_radius = px(tokens::radius::concentric(tokens::radius::MD, 6.0));
                        let subtitle = dimensions.clone().unwrap_or_else(|| path_text.clone());
                        div()
                            .w(px(248.0))
                            .p(px(6.0))
                            .rounded(tokens::radius::md())
                            .border_1()
                            .border_color(theme.border_strong)
                            .bg(theme.raised)
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .w_full()
                                    .h(px(152.0))
                                    .rounded(inner_radius)
                                    .overflow_hidden()
                                    .bg(theme.inset)
                                    .border_1()
                                    .border_color(theme.border)
                                    .child(
                                        img(image.clone())
                                            .size_full()
                                            .rounded(px(tokens::radius::concentric(
                                                tokens::radius::concentric(
                                                    tokens::radius::MD,
                                                    6.0,
                                                ),
                                                1.0,
                                            )))
                                            .object_fit(ObjectFit::Contain),
                                    ),
                            )
                            .child(
                                div()
                                    .px(px(4.0))
                                    .pb(px(2.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(icon(hovered.icon, 13.0, palette.icon))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_size(tokens::font::subhead())
                                                    .line_height(tokens::font::subhead_line())
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(theme.text)
                                                    .child(title),
                                            )
                                            .when(!subtitle.is_empty(), |col| {
                                                col.child(
                                                    div()
                                                        .truncate()
                                                        .text_size(tokens::font::caption())
                                                        .line_height(tokens::font::caption_line())
                                                        .text_color(theme.text_tertiary)
                                                        .child(subtitle),
                                                )
                                            }),
                                    )
                                    .child(badge(kind_label)),
                            )
                    }
                    Some(ComposerTagPreview::Text(excerpt)) => div()
                        .w(px(308.0))
                        .p(px(8.0))
                        .rounded(tokens::radius::md())
                        .border_1()
                        .border_color(theme.border_strong)
                        .bg(theme.raised)
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .px(px(2.0))
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(icon(hovered.icon, 13.0, palette.icon))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(tokens::font::subhead())
                                                .line_height(tokens::font::subhead_line())
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.text)
                                                .child(title),
                                        )
                                        .when(!path_text.is_empty(), |col| {
                                            col.child(
                                                div()
                                                    .truncate()
                                                    .text_size(tokens::font::caption())
                                                    .line_height(tokens::font::caption_line())
                                                    .text_color(theme.text_tertiary)
                                                    .child(path_text),
                                            )
                                        }),
                                )
                                .child(badge(kind_label)),
                        )
                        .child(
                            div()
                                .w_full()
                                .max_h(px(176.0))
                                .overflow_hidden()
                                .p(px(8.0))
                                .rounded(tokens::radius::sm())
                                .bg(theme.inset)
                                .border_1()
                                .border_color(theme.border)
                                .font_family(md::render::MONO_FAMILY)
                                .text_size(px(11.5))
                                .line_height(px(16.0))
                                .text_color(theme.text_secondary)
                                .whitespace_normal()
                                .child(excerpt.clone()),
                        ),
                    _ => {
                        let loading = matches!(preview, Some(ComposerTagPreview::Loading));
                        div()
                            .w(px(272.0))
                            .p(px(8.0))
                            .rounded(tokens::radius::md())
                            .border_1()
                            .border_color(theme.border_strong)
                            .bg(theme.raised)
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .size(px(32.0))
                                    .flex_none()
                                    .rounded(tokens::radius::sm())
                                    .bg(palette.bg)
                                    .border_1()
                                    .border_color(palette.border)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(if loading {
                                        crate::ui::spinner(14.0, palette.icon).into_any_element()
                                    } else {
                                        icon(hovered.icon, 15.0, palette.icon).into_any_element()
                                    }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(tokens::font::subhead())
                                            .line_height(tokens::font::subhead_line())
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.text)
                                            .child(title),
                                    )
                                    .when(!path_text.is_empty(), |col| {
                                        col.child(
                                            div()
                                                .truncate()
                                                .text_size(tokens::font::caption())
                                                .line_height(tokens::font::caption_line())
                                                .text_color(theme.text_tertiary)
                                                .child(path_text),
                                        )
                                    }),
                            )
                            .child(badge(kind_label))
                    }
                }
            }
        };

        Some(
            deferred(
                anchored()
                    .position(point(
                        hovered.bounds.left(),
                        hovered.bounds.top() - px(6.0),
                    ))
                    .anchor(Anchor::BottomLeft)
                    .snap_to_window_with_margin(px(8.0))
                    .child(card),
            )
            .into_any_element(),
        )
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
    #[test]
    fn tag_preview_helpers_bound_text_and_decode_data_urls() {
        assert!(is_text_preview_name("composer.rs"));
        assert!(is_text_preview_name("Dockerfile"));
        assert!(!is_text_preview_name("archive.zip"));

        assert_eq!(excerpt_preview(&"line\n".repeat(40)).unwrap().lines().count(), 10);
        assert!(excerpt_preview("binary\0data").is_none());
        assert!(excerpt_preview("   \n\t ").is_none());

        assert_eq!(
            split_host_parent_and_name(Path::new("/tmp/sub/file.rs")),
            Some((PathBuf::from("/tmp/sub"), "file.rs".into()))
        );
        assert_eq!(
            split_host_parent_and_name(Path::new(r"C:\work\note.md")),
            Some((PathBuf::from(r"C:\work"), "note.md".into()))
        );

        let mut png = Vec::new();
        image::RgbaImage::from_pixel(3, 2, image::Rgba([10, 20, 30, 255]))
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png)
        );
        let (format, decoded) = decode_image_data_url(&data_url).unwrap();
        assert_eq!(format, gpui::ImageFormat::Png);
        assert_eq!(image_dimensions_label(&decoded).as_deref(), Some("3 × 2"));
    }

    #[test]
    fn extract_semantic_tags_distinguishes_skills_commands_and_mentions() {
        let commands = vec![
            SlashCommand {
                name: "find-skills".into(),
                description: "Discover skills".into(),
                scope: CommandScope::Skill,
                argument_hint: Some("<query>".into()),
                template: None,
                bridged: false,
                description_key: None,
            },
            SlashCommand {
                name: "commit".into(),
                description: "Commit changes".into(),
                scope: CommandScope::Launcher,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
            SlashCommand {
                name: "review".into(),
                description: "Project review".into(),
                scope: CommandScope::Project,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
        ];
        let files = vec![
            FileEntry {
                path: "src/input.rs".into(),
                is_dir: false,
            },
            FileEntry {
                path: "src/app/".into(),
                is_dir: true,
            },
        ];

        // Mid-typing without trailing space stays plain text for autocomplete.
        assert!(extract_semantic_tags("/find-skills", &[], &commands, &files).is_empty());
        assert!(extract_semantic_tags("@src/input.rs", &[], &commands, &files).is_empty());

        // Committed skill + file mention + folder mention get distinct tones.
        let text = "/find-skills inspect @src/input.rs and @src/app/ please";
        let tags = extract_semantic_tags(text, &[], &commands, &files);
        assert_eq!(tags.len(), 3);
        assert_eq!(tags[0].tone, TagTone::Skill);
        assert_eq!(tags[0].icon, "icons/sparkle.svg");
        assert_eq!(&text[tags[0].range.clone()], "/find-skills");
        assert_eq!(tags[1].tone, TagTone::Mention);
        assert_eq!(&text[tags[1].range.clone()], "@src/input.rs");
        assert_eq!(tags[2].tone, TagTone::Mention);
        assert_eq!(tags[2].icon, "icons/folder.svg");

        // Builtin/Launcher vs Project/User commands get distinct theme tones at prompt start.
        let builtin = extract_semantic_tags("/commit now", &[], &commands, &files);
        assert_eq!(builtin[0].tone, TagTone::CommandBuiltin);
        assert_eq!(builtin[0].icon, "icons/command.svg");
        let custom = extract_semantic_tags("/review diff", &[], &commands, &files);
        assert_eq!(custom[0].tone, TagTone::CommandCustom);
        assert_eq!(custom[0].icon, "icons/slash.svg");

        // Mid-prompt slash only pillifies skills, never session/project commands.
        let mid_text = "请用 /find-skills 检查一下 /commit 和 /review 以及看看@/Users/test/demo.rs ";
        let mid_tags = extract_semantic_tags(mid_text, &[], &commands, &files);
        assert_eq!(mid_tags.len(), 2);
        assert_eq!(mid_tags[0].tone, TagTone::Skill);
        assert_eq!(&mid_text[mid_tags[0].range.clone()], "/find-skills");
        assert_eq!(mid_tags[1].tone, TagTone::Mention);
        assert_eq!(&mid_text[mid_tags[1].range.clone()], "@/Users/test/demo.rs");

        // Unrecognized slash paths and email addresses are never pillified.
        assert!(
            extract_semantic_tags("/usr/local/bin mail user@example.com ", &[], &commands, &files)
                .is_empty()
        );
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
