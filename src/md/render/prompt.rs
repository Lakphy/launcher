//! Read-only annotations on the visible prompt. The source and all search and
//! selection offsets stay untouched, including when a path displays its basename.
use super::*;
use crate::input::{HoveredTagPayload, SemanticTag, inline_tags};
use crate::model::MessageAttachment;
use crate::theme::TagTone;
use launcher_client::attachments::PathSource;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PromptTag {
    /// UTF-8 byte range in the original visible Markdown.
    pub range: Range<usize>,
    pub label: String,
    pub tone: TagTone,
    pub icon: &'static str,
    pub payload: HoveredTagPayload,
}

pub(crate) enum PromptTagEvent<'a> {
    Preview(&'a PromptTag, Bounds<Pixels>),
    Dismiss,
    Open(&'a PromptTag),
}

pub(crate) type PromptTagHandler =
    Rc<dyn Fn(&TextKey, PromptTagEvent<'_>, &mut Window, &mut gpui::App)>;

pub(super) struct PromptCache {
    revision: u64,
    attachments: Vec<MessageAttachment>,
    tags: Vec<Arc<PromptTag>>,
}

impl MarkdownView {
    /// Only called for user messages. The existing per-message LRU owns both
    /// positive and negative lookups. Index refreshes that leave the annotations
    /// unchanged keep all shaped lines and measured heights.
    pub(crate) fn set_prompt(
        &mut self,
        text: &str,
        attachments: &[MessageAttachment],
        revision: u64,
        semantic_tags: impl FnOnce(&str, &[Range<usize>]) -> Vec<SemanticTag>,
    ) {
        if self.prompt.is_none() && !self.parser.text().is_empty() {
            *self = Self::new();
        }
        let same_text = self.parser.text() == text;
        if same_text
            && let Some(cache) = &self.prompt
            && cache.revision == revision
            && cache.attachments == attachments
        {
            return;
        }
        let mut tags = attachment_tags(text, attachments);
        let excluded = tags.iter().map(|tag| tag.range.clone()).collect::<Vec<_>>();
        tags.extend(semantic_tags(text, &excluded).into_iter().map(|tag| {
            Arc::new(PromptTag {
                label: text[tag.range.start + tag.sigil_len..tag.range.end].to_owned(),
                range: tag.range,
                icon: tag.icon,
                tone: tag.tone,
                payload: tag.info.into(),
            })
        }));
        if !excluded.is_empty() {
            tags.sort_unstable_by_key(|tag| tag.range.start);
        }
        if !same_text || self.prompt.as_ref().is_none_or(|cache| cache.tags != tags) {
            self.parser.reset_prompt(text, &tags);
            self.display_blocks.get_mut().take();
            self.flats.borrow_mut().clear();
            self.table_layouts.borrow_mut().clear();
            self.block_layout.borrow_mut().clear();
        }
        self.prompt = Some(Box::new(PromptCache {
            revision,
            attachments: attachments.to_vec(),
            tags,
        }));
    }
}

/// Resolve UTF-16 spans in one forward pass. Never guess which occurrence of a
/// path was attached. An old message or invalid span retains its ordinary text.
fn attachment_tags(text: &str, attachments: &[MessageAttachment]) -> Vec<Arc<PromptTag>> {
    let mut tags = Vec::new();
    let mut cursor = crate::input::PathCursor::default();
    for item in attachments {
        let Some(tag) = &item.tag else { continue };
        let Some(path) = item.path.to_str() else {
            continue;
        };
        if tag.source == PathSource::Pending || item.name.is_empty() {
            continue;
        }
        let Some(range) = cursor.resolve(text, tag, path) else {
            continue;
        };
        let (tone, icon) = inline_tags::attachment_style(&item.name, item.is_dir, item.is_image);
        tags.push(Arc::new(PromptTag {
            range,
            label: item.name.clone(),
            tone,
            icon,
            payload: HoveredTagPayload::Attachment(item.clone().into()),
        }));
    }
    tags
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::SemanticTagInfo;
    use launcher_client::attachments::PathTag;

    fn attachment(prefix: &str, path: &str) -> MessageAttachment {
        let start = prefix.encode_utf16().count();
        MessageAttachment {
            path: path.into(),
            mention: path.into(),
            name: "图 🙂.png".into(),
            is_dir: false,
            is_image: true,
            blob_reference: None,
            tag: Some(PathTag {
                source: PathSource::Original,
                id: "attachment".into(),
                start,
                end: start + path.encode_utf16().count(),
            }),
        }
    }

    fn last_mention(text: &str, _: &[Range<usize>]) -> Vec<SemanticTag> {
        let start = text.rfind('@').unwrap();
        vec![SemanticTag {
            range: start..text.len(),
            sigil_len: 1,
            id: "mention".into(),
            icon: "icons/file.svg",
            tone: TagTone::Mention,
            info: SemanticTagInfo::Mention {
                path: text[start + 1..].to_owned(),
                is_dir: false,
            },
        }]
    }

    #[test]
    fn prompt_tags_only_fold_verified_utf16_ranges_and_preserve_the_original() {
        let path = "docs/图 🙂.png";
        let prefix = format!("🙂 {path} 看 ");
        let text = format!("{prefix}{path} 和 @src/input.rs");
        let item = attachment(&prefix, path);
        let mut view = MarkdownView::new();
        view.set_prompt(&text, std::slice::from_ref(&item), 0, |source, excluded| {
            assert_eq!(excluded, &[prefix.len()..prefix.len() + path.len()]);
            last_mention(source, excluded)
        });
        let tags = &view.prompt.as_ref().unwrap().tags;
        assert_eq!(tags.len(), 2);
        assert_eq!(tags[0].label, "图 🙂.png");
        assert_eq!(tags[1].label, "src/input.rs");
        assert_eq!(view.parser.text(), text);

        let mut invalid = item.clone();
        invalid.tag.as_mut().unwrap().start = 1;
        invalid.tag.as_mut().unwrap().end = 1 + path.encode_utf16().count();
        let legacy = MessageAttachment { tag: None, ..item };
        view.set_prompt(&text, &[legacy, invalid], 0, last_mention);
        assert_eq!(view.prompt.as_ref().unwrap().tags.len(), 1);
        assert_eq!(view.parser.text(), text);
    }

    #[test]
    fn prompt_tags_cache_hits_misses_and_unchanged_index_refreshes() {
        let mut view = MarkdownView::new();
        let text = "请查看 @src/input.rs";
        view.set_prompt(text, &[], 0, |_, _| Vec::new());
        view.set_prompt(text, &[], 0, |_, _| panic!("reparsed a negative lookup"));
        view.set_prompt(text, &[], 1, last_mention);
        let blocks = view.display_blocks_snapshot();
        for _ in 0..1_000 {
            view.set_prompt(text, &[], 1, |_, _| panic!("cache hit invoked matcher"));
        }
        view.set_prompt(text, &[], 2, last_mention);
        assert!(Rc::ptr_eq(&blocks, &view.display_blocks_snapshot()));
        view.set_prompt(text, &[], 3, |_, _| Vec::new());
        assert!(!Rc::ptr_eq(&blocks, &view.display_blocks_snapshot()));
        view.set_prompt("另一个 @README", &[], 3, last_mention);
        assert_eq!(view.prompt.as_ref().unwrap().tags[0].label, "README");
    }

    #[gpui::test]
    fn prompt_tags_keep_search_copy_hit_testing_and_keyboard_on_original_text(
        cx: &mut gpui::TestAppContext,
    ) {
        struct Harness {
            view: MarkdownView,
            selection: TranscriptSelection,
            handler: PromptTagHandler,
        }
        impl gpui::Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
                let palette = Palette::from_theme(&Theme::dark());
                let ctx = Ctx::new(
                    "test-prompt",
                    &palette,
                    Metrics::USER_MESSAGE,
                    self.selection.clone(),
                )
                .with_math_enabled(false)
                .with_prompt_tags(self.handler.clone());
                div()
                    .w(px(255.))
                    .child(frame_reset(self.selection.clone()))
                    .children(markdown(&self.view, &ctx))
            }
        }
        let prefix = "**看** 🙂 ";
        let path = "docs/图 🙂.png";
        let source = format!("{prefix}{path} $x$ 和 @src/一段非常长的文件夹名称用于多行/hello.rs");
        let mut view = MarkdownView::new();
        view.set_prompt(&source, &[attachment(prefix, path)], 1, last_mention);
        let events = Rc::new(RefCell::new(Vec::new()));
        let log = events.clone();
        let handler: PromptTagHandler = Rc::new(move |_, event, _, _| {
            log.borrow_mut().push(match event {
                PromptTagEvent::Preview(tag, _) => ("preview", tag.label.clone()),
                PromptTagEvent::Open(tag) => ("open", tag.label.clone()),
                PromptTagEvent::Dismiss => ("dismiss", String::new()),
            });
        });
        let (harness, cx) = cx.add_window_view(|_, _| Harness {
            view,
            handler,
            selection: TranscriptSelection::default(),
        });
        cx.run_until_parked();
        let (matches, _) =
            markdown_search_matches(&source, &Regex::new("docs/|hello").unwrap(), 10);
        assert_eq!(matches.len(), 2);
        let center = harness.read_with(cx, |harness, _| {
            let registry = harness.selection.registry.borrow();
            let entry = &registry.entries()[0];
            assert_eq!(
                entry.text.as_ref(),
                source.replace("**", "").replace('$', "")
            );
            let TextGeometry::Math(geometry) = &entry.geometry else {
                panic!("no inline layout")
            };
            let bounds = geometry.range_rects(&matches[0].range);
            assert_eq!(bounds.len(), 1);
            let first = bounds[0];
            let selected = geometry.tag_range_at(first.center()).unwrap();
            assert_eq!(&entry.text[selected], path);
            assert_eq!(
                geometry.index_for_position(first.origin).unwrap(),
                matches[0].range.start
            );
            assert_eq!(
                geometry
                    .index_for_position(point(first.right() - px(1.), first.center().y))
                    .unwrap(),
                matches[0].range.start + path.len()
            );
            assert!(geometry.range_rects(&matches[1].range).len() > 1);
            first.center()
        });
        cx.simulate_mouse_move(center, None, gpui::Modifiers::none());
        cx.simulate_click(center, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(events.borrow().contains(&("preview", "图 🙂.png".into())));
        assert!(events.borrow().contains(&("open", "图 🙂.png".into())));
        cx.simulate_keystrokes("end enter escape");
        cx.run_until_parked();
        assert!(
            events
                .borrow()
                .iter()
                .any(|(event, path)| *event == "open" && path.ends_with("hello.rs")),
            "keyboard activation events: {:?}",
            events.borrow(),
        );
        assert_eq!(events.borrow().last().unwrap().0, "dismiss");
    }
}
