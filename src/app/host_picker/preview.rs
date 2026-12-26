//! Only the selected item can cause a preview read. Never give the local
//! image loader a filesystem path supplied by the daemon.
use super::*;
use crate::computer_use::PreviewImage;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{DynamicImage, ImageDecoder as _, ImageFormat, ImageReader, Limits};
use launcher_client::workspace::PickerEntry;
use std::io::Cursor;

const MAX_IMAGE: u64 = 8 * 1024 * 1024;
const MAX_TEXT: u64 = 64 * 1024;
const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const THUMBNAIL_EDGE: u32 = 1280;

// Dropping a picker cancels its async task, but a synchronous socket read or
// decode can already be underway. Keep its permit until that work finishes.
static PREVIEW_SLOTS: smol::lock::Semaphore = smol::lock::Semaphore::new(2);

enum Content<I> {
    Picture(I, SharedString),
    Text(SharedString),
}

/// Finder-specific properties are optional even on a Mac, for example on
/// network volumes. Keep missing values out of the inspector.
#[derive(Default)]
pub(super) struct Info {
    pub kind: Option<String>,
    pub tags: Option<String>,
    pub on_disk: Option<String>,
    pub last_opened: Option<String>,
}

impl Info {
    fn from_reply(reply: WorkspaceResult) -> Option<Self> {
        let WorkspaceResult::PickerInfo {
            tags,
            localized_kind,
            allocated_size,
            last_opened,
        } = reply
        else {
            return None;
        };
        Some(Self {
            kind: localized_kind.filter(|s| !s.is_empty()),
            tags: (!tags.is_empty()).then(|| tags.join(" · ")),
            on_disk: allocated_size.map(|n| presentation::file_size(Some(n)).0),
            last_opened: last_opened
                .map(|s| presentation::file_date(Some(s), Local::now().date_naive())),
        })
    }
}

#[derive(Default)]
pub(super) struct Preview {
    request: Uuid,
    path: PathBuf,
    _load: Option<gpui::Task<()>>,
    content: Option<Content<PreviewImage>>,
    pub info: Info,
    text_scroll: ScrollHandle,
    text_bar: Rc<ScrollbarState>,
    pub(super) details_scroll: ScrollHandle,
    pub(super) details_bar: Rc<ScrollbarState>,
}

impl Preview {
    /// Arrows navigate files in Quick Look. Page keys read the excerpt, or
    /// the inspector if the excerpt fits. Shift targets the inspector directly.
    pub(super) fn scroll_page(&self, event: &KeyDownEvent, has_details: bool) -> bool {
        let mods = event.keystroke.modifiers;
        if mods.platform || mods.control || mods.alt {
            return false;
        }
        let scroll = if has_details && (mods.shift || self.text_scroll.max_offset().y <= px(0.5)) {
            &self.details_scroll
        } else {
            &self.text_scroll
        };
        let offset = scroll.offset();
        let page = scroll.bounds().size.height * 0.9;
        let max = scroll.max_offset().y;
        let y = match event.keystroke.key.as_str() {
            "pageup" => offset.y + page,
            "pagedown" => offset.y - page,
            "home" => Pixels::ZERO,
            "end" => -max,
            _ => return false,
        }
        .clamp(-max, Pixels::ZERO);
        scroll.set_offset(point(offset.x, y));
        true
    }

    pub(super) fn render(
        &self,
        item: &presentation::Item,
        large: bool,
        theme: &Theme,
    ) -> AnyElement {
        let content = self
            .content
            .as_ref()
            .filter(|_| self.path.as_os_str() == item.entry.absolute_path.as_os_str());
        let frame = div().size_full().overflow_hidden();
        match content {
            Some(Content::Picture(image, dimensions)) => frame
                .flex()
                .flex_col()
                .items_center()
                .gap(tokens::space::xs())
                .child(
                    div()
                        .id("picker-picture")
                        .role(gpui::Role::Image)
                        .aria_label(item.entry.name.clone())
                        .relative()
                        .w_full()
                        .flex_1()
                        .min_h_0()
                        .child(
                            img(image.image.clone())
                                .absolute()
                                .inset_0()
                                .size_full()
                                .rounded(tokens::radius::xs())
                                .object_fit(ObjectFit::Contain),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(tokens::font::caption())
                        .line_height(tokens::font::caption_line())
                        .text_color(theme.text_secondary)
                        .child(dimensions.clone()),
                )
                .into_any_element(),
            Some(Content::Text(text)) => frame
                .relative()
                .bg(theme.inset)
                .border_1()
                .border_color(theme.border)
                .rounded(tokens::radius::sm())
                .child(
                    div()
                        .id("picker-text")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&self.text_scroll)
                        .when(!large, |body| {
                            // This excerpt sits inside the scrolling inspector.
                            let scroll = self.text_scroll.clone();
                            body.on_scroll(move |_, _, cx| contain_scroll(&scroll, cx))
                        })
                        .p(if large {
                            tokens::space::lg()
                        } else {
                            tokens::space::sm()
                        })
                        .font_family(md::render::MONO_FAMILY)
                        .text_color(theme.text)
                        .text_size(if large {
                            tokens::font::body()
                        } else {
                            tokens::font::subhead()
                        })
                        .line_height(if large {
                            tokens::font::body_line()
                        } else {
                            tokens::font::subhead_line()
                        })
                        .whitespace_normal()
                        .child(text.clone()),
                )
                .child(
                    scrollbar::vertical(&self.text_scroll, &self.text_bar)
                        .top(tokens::space::xs())
                        .bottom(tokens::space::xs()),
                )
                .into_any_element(),
            None => frame
                .flex()
                .items_center()
                .justify_center()
                .child(item.icon(if large { 112. } else { 76. }, false, theme))
                .into_any_element(),
        }
    }
}

impl Launcher {
    pub(super) fn update_picker_preview(&mut self, cx: &mut Context<Self>) {
        let Some(picker) = &mut self.host_picker else {
            return;
        };
        picker.preview = Preview::default();
        let Some(item) = picker.preview_item() else {
            return;
        };
        let Some(folder) = picker.folder.as_deref() else {
            return;
        };
        if !picker.enhanced
            || item.entry.is_symlink
            || (item.entry.is_dir && picker.prefs.view == View::Columns && !picker.quick_look)
        {
            return;
        }
        let operation = preview_operation(folder, &item.entry);
        let inspect = WorkspaceOperation::InspectPickerItem {
            parent: folder.to_owned(),
            name: item.entry.name.clone(),
            scope: picker.scope(),
        };
        let path = item.entry.absolute_path.clone();
        let request = Uuid::new_v4();
        let client = WorkspaceClient::new(picker.source.client.clone());
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            if !this
                .update(cx, |this, cx| this.preview_current(request, cx))
                .unwrap_or(false)
            {
                return;
            }
            let (info, content) = cx
                .background_executor()
                .spawn(async move {
                    let _permit = PREVIEW_SLOTS.acquire().await;
                    let info = client.request(inspect).ok().and_then(Info::from_reply);
                    let content = operation.and_then(|op| match client.request(op).ok()? {
                        WorkspaceResult::Resource {
                            image_data_url: Some(data),
                            ..
                        } => picture(&data),
                        WorkspaceResult::TextFile { content, .. } => {
                            excerpt(&content).map(Content::Text)
                        }
                        _ => None,
                    });
                    (info, content)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.preview_current(request, cx) {
                    return;
                }
                let preview = &mut this.host_picker.as_mut().unwrap().preview;
                preview.info = info.unwrap_or_default();
                preview.content = content.map(|content| match content {
                    Content::Picture(image, dimensions) => {
                        // PreviewImage also releases the atlas entry on dismissal.
                        let frame = PreviewImage::new(image.id.0 as u64, image, cx);
                        Content::Picture(frame, dimensions)
                    }
                    Content::Text(text) => Content::Text(text),
                });
                cx.notify();
            });
        });
        picker.preview.request = request;
        picker.preview.path = path;
        picker.preview._load = Some(task);
    }

    fn preview_current(&mut self, request: Uuid, cx: &mut Context<Self>) -> bool {
        self.host_picker.as_ref().is_some_and(|picker| {
            picker.preview.request == request
                && picker.preview_item().is_some_and(|item| {
                    item.entry.absolute_path.as_os_str() == picker.preview.path.as_os_str()
                })
        }) && self.host_picker_current(cx)
    }
}

fn preview_operation(folder: &Path, entry: &PickerEntry) -> Option<WorkspaceOperation> {
    let size = entry.size?;
    if entry.is_dir || entry.is_symlink || size == 0 {
        return None;
    }
    let kind = entry.kind.as_str();
    if matches!(kind, "png" | "jpg" | "jpeg" | "gif" | "webp") && size <= MAX_IMAGE {
        return Some(WorkspaceOperation::ResolveResource {
            root: folder.to_owned(),
            base: None,
            path: entry.absolute_path.clone(),
            image: true,
        });
    }
    // ReadTextFile reads the entire file. Don't speculate on unknown formats,
    // sizes or extensions. The host revalidates the child against this folder.
    const TEXT: &[&str] = &[
        "txt", "md", "markdown", "rst", "csv", "tsv", "log", "rs", "swift", "c", "cpp", "cc", "h",
        "hpp", "go", "java", "kt", "js", "mjs", "cjs", "jsx", "ts", "tsx", "css", "html", "xml",
        "json", "jsonc", "yaml", "yml", "toml", "sql", "sh", "zsh", "bash", "py", "rb", "php",
        "lua", "vue", "svelte",
    ];
    let named = matches!(
        entry.name.as_str(),
        "README" | "LICENSE" | "Makefile" | "Dockerfile"
    );
    (size <= MAX_TEXT && (named || TEXT.contains(&kind))).then(|| {
        WorkspaceOperation::ReadTextFile {
            root: folder.to_owned(),
            relative_path: PathBuf::from(&entry.name),
        }
    })
}

fn excerpt(text: &str) -> Option<SharedString> {
    if text.len() > MAX_TEXT as usize
        || text.trim().is_empty()
        || text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
    {
        return None;
    }
    // Bound both long lines and line count before GPUI shapes any text.
    let end = text.char_indices().nth(2048).map_or(text.len(), |(i, _)| i);
    let lines = text[..end].lines().take(24).collect::<Vec<_>>().join("\n");
    Some(lines.replace('\t', "    ").into())
}

fn picture(data: &str) -> Option<Content<Arc<gpui::RenderImage>>> {
    let (header, payload) = data.split_once(',')?;
    let format = match header {
        "data:image/png;base64" => ImageFormat::Png,
        "data:image/jpeg;base64" => ImageFormat::Jpeg,
        "data:image/gif;base64" => ImageFormat::Gif,
        "data:image/webp;base64" => ImageFormat::WebP,
        _ => return None,
    };
    if payload.len() > MAX_IMAGE.div_ceil(3) as usize * 4 {
        return None;
    }
    let bytes = STANDARD.decode(payload).ok()?;
    if bytes.len() as u64 > MAX_IMAGE {
        return None;
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(MAX_PIXELS * 4);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > MAX_PIXELS || decoder.total_bytes() > MAX_PIXELS * 4 {
        return None;
    }
    // Only decode the first frame, including for animated GIF and WebP.
    let orientation = decoder.orientation().ok();
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    if let Some(orientation) = orientation {
        image.apply_orientation(orientation);
    }
    let dimensions = format!("{} × {}", image.width(), image.height()).into();
    if width.max(height) > THUMBNAIL_EDGE {
        image = image.thumbnail(THUMBNAIL_EDGE, THUMBNAIL_EDGE);
    }
    let mut pixels = image.into_rgba8();
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let frame = gpui::RenderImage::new(vec![image::Frame::new(pixels)]);
    Some(Content::Picture(Arc::new(frame), dimensions))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finder_properties_are_optional_and_tag_order_is_preserved() {
        let info = Info::from_reply(WorkspaceResult::PickerInfo {
            localized_kind: Some("PDF 文稿".into()),
            tags: vec!["稿件".into(), "Review".into()],
            last_opened: None,
            allocated_size: Some(4096),
        })
        .unwrap();
        assert_eq!(info.kind.as_deref(), Some("PDF 文稿"));
        assert_eq!(info.tags.as_deref(), Some("稿件 · Review"));
        assert!(info.last_opened.is_none());
        assert_eq!(info.on_disk.as_deref(), Some("4.1 KB"));
        assert!(Info::from_reply(WorkspaceResult::Ack).is_none());
    }

    #[test]
    fn previews_are_scoped_to_one_small_regular_host_file() {
        let folder = Path::new(r"C:\Host directory");
        let mut entry = PickerEntry {
            name: "data.txt".into(),
            absolute_path: r"C:\Host directory\data.txt".into(),
            is_dir: false,
            is_symlink: false,
            kind: "txt".into(),
            size: Some(MAX_TEXT),
            modified: None,
            created: None,
        };
        assert!(matches!(
            preview_operation(folder, &entry),
            Some(WorkspaceOperation::ReadTextFile { root, relative_path })
                if root == folder && relative_path.as_os_str() == "data.txt"
        ));
        entry.size = Some(MAX_TEXT + 1);
        assert!(preview_operation(folder, &entry).is_none());
        entry.name = "image.png".into();
        entry.absolute_path = r"C:\Host directory\image.png".into();
        entry.kind = "png".into();
        assert!(matches!(
            preview_operation(folder, &entry),
            Some(WorkspaceOperation::ResolveResource { root, path, image: true, .. })
                if root == folder && path == entry.absolute_path
        ));
        entry.is_symlink = true;
        assert!(preview_operation(folder, &entry).is_none());
        entry.is_symlink = false;
        entry.size = None;
        assert!(preview_operation(folder, &entry).is_none());
        entry.size = Some(MAX_IMAGE + 1);
        assert!(preview_operation(folder, &entry).is_none());
    }

    #[test]
    fn text_preview_bounds_layout_and_rejects_binary_or_grown_files() {
        assert_eq!(excerpt(&"a\r\n".repeat(90)).unwrap().lines().count(), 24);
        assert_eq!(excerpt(&"中文".repeat(5000)).unwrap().chars().count(), 2048);
        assert!(excerpt("abc\0def").is_none());
        assert!(excerpt(&"x".repeat(MAX_TEXT as usize + 1)).is_none());
    }

    #[test]
    fn image_preview_is_static_bgra_and_checks_dimensions_before_decoding() {
        let png = |width| {
            let mut bytes = Vec::new();
            image::RgbaImage::from_pixel(width, 1, image::Rgba([255, 0, 0, 255]))
                .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
                .unwrap();
            format!("data:image/png;base64,{}", STANDARD.encode(bytes))
        };
        let Some(Content::Picture(image, size)) = picture(&png(1)) else {
            panic!()
        };
        assert_eq!(image.frame_count(), 1);
        assert_eq!(image.as_bytes(0).unwrap(), &[0, 0, 255, 255]);
        assert_eq!(size.as_ref(), "1 × 1");
        assert!(picture(&png(8193)).is_none());
        assert!(picture("data:image/png;base64,AA==").is_none());
    }
}
