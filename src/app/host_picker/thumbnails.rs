//! One debounced queue per directory, shared by the grid and filmstrip.
//! Rendering observes the viewport. Only the background worker talks to the host.
use super::*;
use crate::computer_use::PreviewImage;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use launcher_client::workspace::{
    PICKER_THUMBNAIL_BATCH, PICKER_THUMBNAIL_EDGE as EDGE, PICKER_THUMBNAIL_FILE_LIMIT,
};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Thumbnails {
    visible: Range<usize>,
    // None is a negative cache entry for an unsupported or unreadable image.
    frames: BTreeMap<usize, Option<PreviewImage>>,
    worker: Option<(Uuid, gpui::Task<()>)>,
}

impl Thumbnails {
    fn pending<'a>(&'a self, rows: &'a [Item]) -> impl Iterator<Item = usize> + 'a {
        self.visible
            .clone()
            .filter(move |index| {
                let entry = &rows[*index].entry;
                !entry.is_dir
                    && !entry.is_symlink
                    && matches!(entry.kind.as_str(), "jpg" | "jpeg" | "png" | "gif" | "webp")
                    && entry
                        .size
                        .is_some_and(|size| (1..=PICKER_THUMBNAIL_FILE_LIMIT).contains(&size))
                    && !self.frames.contains_key(index)
            })
            .take(PICKER_THUMBNAIL_BATCH)
    }

    fn is_current(&self, request: Uuid) -> bool {
        self.worker.as_ref().is_some_and(|(id, _)| *id == request)
    }
}

impl HostPicker {
    pub(super) fn thumbnail_or_icon(
        &self,
        index: usize,
        item: &Item,
        size: f32,
        selected: bool,
        theme: &Theme,
    ) -> AnyElement {
        match self.thumbnails.frames.get(&index) {
            Some(Some(frame)) => img(frame.image.clone())
                .flex_none()
                .size(sp(size))
                .object_fit(ObjectFit::Contain)
                .rounded(tokens::radius::xs())
                .into_any_element(),
            _ => item.icon(size, selected, theme),
        }
    }

    pub(super) fn observe_thumbnails(
        &mut self,
        width: f32,
        height: f32,
        cx: &mut Context<Launcher>,
    ) {
        let visible = if !self.enhanced || self.rows.is_empty() || self.busy && !self.appending {
            0..0
        } else {
            match self.prefs.view {
                View::Gallery => self.gallery_range(width),
                View::Icons => {
                    let top = self.list.logical_scroll_top();
                    let measured = f32::from(self.list.viewport_bounds().size.height);
                    let viewport = if measured > 0. { measured } else { height };
                    let bands = ((viewport + f32::from(top.offset_in_item)) / self.row_height())
                        .ceil() as usize;
                    let first = top.item_ix * self.stride;
                    first..(first + bands * self.stride).min(self.rows.len())
                }
                _ => 0..0,
            }
        };
        let thumbnails = &mut self.thumbnails;
        if visible == thumbnails.visible {
            return;
        }
        thumbnails.visible = visible.clone();
        // Keep a small margin for wheel reversals. Dropping a frame releases
        // its atlas allocation, even while the directory stays open.
        let margin = visible.start.saturating_sub(16)..visible.end + 16;
        thumbnails.frames.retain(|i, _| margin.contains(i));
        if thumbnails.worker.is_some() || thumbnails.pending(&self.rows).next().is_none() {
            return;
        }
        let request = Uuid::new_v4();
        let client = WorkspaceClient::new(self.source.client.clone());
        let worker = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            let mut retry = true;
            loop {
                // Re-read the viewport after each batch. Fast scrolling never
                // queues a trail of requests behind a slow remote connection.
                let next = this.update(cx, |this, cx| {
                    let picker = this.host_picker.as_ref()?;
                    if !picker.thumbnails.is_current(request) || !this.host_picker_current(cx) {
                        return None;
                    }
                    let picker = this.host_picker.as_mut()?;
                    let indices: Vec<_> = picker.thumbnails.pending(&picker.rows).collect();
                    if indices.is_empty() {
                        picker.thumbnails.worker = None;
                        return None;
                    }
                    let names = indices
                        .iter()
                        .map(|&i| picker.rows[i].entry.name.clone())
                        .collect();
                    Some((
                        indices,
                        WorkspaceOperation::PickerThumbnails {
                            parent: picker.folder.clone()?,
                            names,
                            scope: picker.scope(),
                        },
                    ))
                });
                let Ok(Some((indices, op))) = next else { break };
                let client = client.clone();
                let count = indices.len();
                let frames = cx
                    .background_executor()
                    .spawn(async move {
                        match client.request(op) {
                            Ok(WorkspaceResult::PickerThumbnails { images })
                                if images.len() == count =>
                            {
                                Some(
                                    images
                                        .into_iter()
                                        .map(|s| s.as_deref().and_then(decode))
                                        .collect::<Vec<_>>(),
                                )
                            }
                            _ => None,
                        }
                    })
                    .await;
                if frames.is_none() && retry {
                    retry = false;
                    cx.background_executor()
                        .timer(Duration::from_millis(350))
                        .await;
                    continue;
                }
                let Some(frames) = frames else {
                    // Leave the cache untouched after a connection or load
                    // error. A subsequent scroll can request the images again.
                    let _ = this.update(cx, |this, _| {
                        if let Some(p) = &mut this.host_picker
                            && p.thumbnails.is_current(request)
                        {
                            p.thumbnails.worker = None;
                        }
                    });
                    break;
                };
                retry = true;
                let applied = this.update(cx, |this, cx| {
                    let thumbs = &mut this.host_picker.as_mut()?.thumbnails;
                    if !thumbs.is_current(request) {
                        return None;
                    }
                    let mut changed = false;
                    for (i, frame) in indices.into_iter().zip(frames) {
                        if thumbs.visible.contains(&i) {
                            changed |= frame.is_some();
                            thumbs.frames.insert(
                                i,
                                frame.map(|img| PreviewImage::new(img.id.0 as u64, img, cx)),
                            );
                        }
                    }
                    if changed {
                        cx.notify();
                    }
                    Some(())
                });
                if !matches!(applied, Ok(Some(()))) {
                    break;
                }
            }
        });
        thumbnails.worker = Some((request, worker));
    }
}

fn decode(encoded: &str) -> Option<Arc<gpui::RenderImage>> {
    let bytes = (EDGE * EDGE * 4) as usize;
    if encoded.len() != bytes.div_ceil(3) * 4 {
        return None;
    }
    let raw = STANDARD.decode(encoded).ok()?;
    if raw.len() != bytes {
        return None;
    }
    let pixels = image::RgbaImage::from_raw(EDGE, EDGE, raw)?;
    Some(Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
        pixels,
    )])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_client::workspace::PickerEntry;

    #[test]
    fn accepts_only_one_exact_bgra_frame() {
        let mut raw = vec![42; (EDGE * EDGE * 4) as usize];
        raw[..4].copy_from_slice(&[5, 10, 200, 255]);
        let frame = decode(&STANDARD.encode(&raw)).unwrap();
        assert_eq!(frame.as_bytes(0).unwrap(), raw.as_slice());
        raw.push(1);
        assert!(decode(&STANDARD.encode(&raw)).is_none());
        raw.truncate(raw.len() - 2);
        assert!(decode(&STANDARD.encode(&raw)).is_none());
        assert!(decode("invalid").is_none());
    }

    #[test]
    fn request_only_visible_uncached_images_in_display_order() {
        let rows = (0..30)
            .map(|index| {
                Item::new(PickerEntry {
                    name: format!("{index}.png"),
                    absolute_path: PathBuf::from(format!("{index}.png")),
                    is_dir: index == 6,
                    is_symlink: index == 4,
                    kind: if index == 3 { "md" } else { "png" }.into(),
                    modified: None,
                    created: None,
                    size: Some(if index == 7 {
                        PICKER_THUMBNAIL_FILE_LIMIT + 1
                    } else {
                        1
                    }),
                })
            })
            .collect::<Vec<_>>();
        let mut thumbs = Thumbnails {
            visible: 2..24,
            ..Default::default()
        };
        thumbs.frames.insert(8, None);
        assert_eq!(
            thumbs.pending(&rows).collect::<Vec<_>>(),
            [2, 5, 9, 10, 11, 12, 13, 14]
        );
        thumbs.visible = 17..19;
        assert_eq!(thumbs.pending(&rows).collect::<Vec<_>>(), [17, 18]);
        thumbs.visible = 0..0;
        assert!(thumbs.pending(&rows).next().is_none());
    }
}
