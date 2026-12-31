use super::*;

/// A single transcript row, centered to the content column so the
/// list can measure it at its true wrap width.
pub(super) fn transcript_row(
    launcher: &Launcher,
    index: usize,
    window: &mut Window,
    cx: &mut Context<Launcher>,
) -> AnyElement {
    let theme = Theme::current(cx);
    // Both from the cache `sync_transcript_rows` refreshed at the top of
    // this frame. Recomputing the row list here would rebuild the whole
    // transcript's row kinds — several allocations proportional to the
    // session — once for every visible row, every frame.
    let (row_count, kind) = {
        let kinds = launcher.transcript_row_kinds.borrow();
        let kind = kinds
            .get(index)
            .copied()
            .unwrap_or(TranscriptRowKind::Message(index));
        (kinds.len(), kind)
    };
    let session = launcher.selected_session();
    let response_id = session.and_then(|session| {
        launcher
            .transcript_index
            .borrow()
            .response_id(session, kind)
    });
    let starts_followup_turn = match kind {
        TranscriptRowKind::Message(message_index) => session.is_some_and(|session| {
            session
                .messages
                .get(message_index)
                .is_some_and(|message| message.role == MessageRole::User)
                && launcher
                    .transcript_index
                    .borrow()
                    .first_user_message
                    .is_some_and(|first| first < message_index)
        }),
        TranscriptRowKind::TurnBlock(_)
        | TranscriptRowKind::TurnFold(_)
        | TranscriptRowKind::ResponseFooter(_, _)
        | TranscriptRowKind::WorkingIndicator => false,
    };
    let inner = match kind {
        TranscriptRowKind::Message(message_index) => {
            message_row(launcher, message_index, &theme, window, cx)
        }
        TranscriptRowKind::TurnBlock(block_index) => launcher
            .selected_transcript_blocks()
            .get(block_index)
            .map(|block| {
                launcher.render_activities_row(&block.activities, block_index, &theme, window, cx)
            })
            .unwrap_or_else(|| div().into_any_element()),
        TranscriptRowKind::TurnFold(response_id) => {
            launcher.render_turn_fold_row(response_id, &theme, cx)
        }
        TranscriptRowKind::ResponseFooter(response_id, message_index) => {
            launcher.render_response_footer_row(response_id, message_index, &theme, cx)
        }
        TranscriptRowKind::WorkingIndicator => launcher.render_working_indicator_row(&theme),
    };
    let (top, bottom) = row_padding(kind, index, row_count, starts_followup_turn);
    let mut row = div()
        .id(("transcript-row", index))
        .w_full()
        .flex()
        .justify_center()
        .px(px(20.0))
        .pt(px(top))
        .pb(px(bottom))
        .child(
            div()
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .min_w_0()
                .child(inner),
        );
    if let Some(response_id) = response_id {
        let hover_target = (response_id, kind);
        row = row.on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
            let previous = this.hovered_response_row;
            if *hovering {
                this.hovered_response_row = Some(hover_target);
            } else if previous == Some(hover_target) {
                this.hovered_response_row = None;
            }
            if this.hovered_response_row != previous {
                gpui::App::notify(cx, this.transcript_pane.entity_id());
            }
        }));
    }
    row.into_any_element()
}

fn row_padding(
    kind: TranscriptRowKind,
    index: usize,
    row_count: usize,
    starts_followup_turn: bool,
) -> (f32, f32) {
    // A following prompt starts a new turn. At the outer edges the list
    // padding takes precedence over the compact response footer.
    let top = if starts_followup_turn {
        FOLLOWUP_TURN_TOP_GAP
    } else if index == 0 {
        22.0
    } else if matches!(kind, TranscriptRowKind::ResponseFooter(_, _)) {
        0.0
    } else {
        8.0
    };
    let bottom = if index + 1 == row_count { 22.0 } else { 8.0 };
    (top, bottom)
}

fn message_row(
    launcher: &Launcher,
    message_index: usize,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<Launcher>,
) -> AnyElement {
    let Some(message) = launcher
        .selected_session()
        .and_then(|session| session.messages.get(message_index))
    else {
        return div().into_any_element();
    };
    let copied = launcher.copied_message_feedback.contains_key(&message.id);
    let (assistant_footer_copy_content, assistant_footer_time) =
        launcher.assistant_response_footer_cached(message_index);
    let assistant_message_action = launcher.assistant_message_action_for_message(message_index);
    let attachment_menus = (0..message.attachments.len())
        .map(|index| launcher.menu_handle(format!("message-{}-attachment-{index}", message.id), cx))
        .collect();
    let attachment_images = message
        .attachments
        .iter()
        .map(|attachment| {
            if !attachment.is_image {
                return None;
            }
            let reference = attachment.blob_reference.as_deref()?;
            launcher.image_for_reference(
                reference,
                Some(&attachment.path),
                Some(&attachment.name),
                cx,
            )
        })
        .collect();
    let menu = launcher.menu_handle(format!("message-{}", message.id), cx);
    let user_message_viewport = (message.role == MessageRole::User).then(|| {
        launcher
            .user_message_viewports
            .borrow_mut()
            .entry(message.id)
            .or_default()
            .clone()
    });
    let metrics = launcher.scaled_markdown_metrics(if message.role == MessageRole::User {
        MarkdownMetrics::USER_MESSAGE
    } else {
        MarkdownMetrics::BODY
    });
    let palette = MarkdownPalette::from_theme(theme);
    let animate_streaming = message.streaming && !cx.reduce_motion();
    let mut ctx = launcher
        .markdown_ctx(
            format!("message-{}", message.id),
            &palette,
            metrics,
            animate_streaming,
        )
        .with_context_menu(menu.clone());
    if message.role == MessageRole::User {
        ctx = ctx.with_prompt_tags(launcher.prompt_tag_handler.clone());
    }
    if let Some(highlights) = launcher.transcript_search_highlights(message_index) {
        ctx = ctx.with_search_highlights(highlights);
    }
    // Human and assistant messages share the Markdown path.
    // Parse only visible rows rather than doing work for every
    // driver delta or every off-screen prompt. Evict cold LRU
    // views when a single ultra-long session exceeds budget so
    // RAM stays bounded even across hundreds of turns.
    let mut markdown = launcher.message_markdown.borrow_mut();
    let view = matches!(message.role, MessageRole::User | MessageRole::Assistant)
        .then(|| message_view(launcher, message, &mut markdown));
    let rendered = render_message(MessageRender {
        theme,
        message,
        message_index,
        assistant_footer_copy_content,
        assistant_footer_time,
        copied,
        assistant_message_action,
        user_message_viewport: user_message_viewport.as_ref(),
        attachment_menus,
        attachment_images,
        markdown: view,
        ctx: &ctx,
        menu,
        launcher: cx.entity().downgrade(),
        composer: launcher.composer.clone(),
    });
    if animate_streaming && view.is_some_and(MarkdownView::is_fading) {
        // Advance the dissolve from the shared pulse clock,
        // not `request_animation_frame`: chunks land every
        // stream commit, so a fade is active for essentially
        // the whole response and a display-rate re-arm held
        // the window at 120 Hz — and every one of those
        // frames rebuilds each visible row. ~30 fps across a
        // 120-400 ms dissolve is visually equivalent at a
        // quarter of the redraws, the same trade the loaders
        // make, and the lease parks once the last chunk
        // settles. Leasing `current_view` (the transcript
        // pane) keeps the tick from busting sibling islands.
        motion::pulse_lease(window.current_view(), cx);
    }
    rendered
}

fn message_view<'a>(
    launcher: &Launcher,
    message: &Message,
    markdown: &'a mut HashMap<Uuid, MarkdownView>,
) -> &'a MarkdownView {
    let clock = launcher.message_markdown_clock.get().wrapping_add(1);
    launcher.message_markdown_clock.set(clock);
    launcher
        .message_markdown_lru
        .borrow_mut()
        .insert(message.id, clock);
    let inserted = !markdown.contains_key(&message.id);
    if inserted && markdown.len() >= 96 {
        let total_bytes: usize = markdown
            .values()
            .map(md::render::MarkdownView::source_len)
            .sum();
        if total_bytes > MAX_CACHED_MESSAGE_SOURCE_BYTES || markdown.len() > 128 {
            let mut lru = launcher.message_markdown_lru.borrow_mut();
            let mut entries: Vec<(Uuid, u64, usize)> = markdown
                .iter()
                .map(|(&id, view)| (id, lru.get(&id).copied().unwrap_or(0), view.source_len()))
                .collect();
            entries.sort_unstable_by_key(|&(_, stamp, _)| stamp);
            let keep_recent = 32usize;
            let target_bytes = MAX_CACHED_MESSAGE_SOURCE_BYTES * 3 / 4;
            let target_count = 80usize;
            let mut remaining_bytes = total_bytes;
            let evictable = entries.len().saturating_sub(keep_recent);
            for (id, _, bytes) in entries.into_iter().take(evictable) {
                if markdown.len() <= target_count && remaining_bytes <= target_bytes {
                    break;
                }
                if markdown.remove(&id).is_some() {
                    lru.remove(&id);
                    remaining_bytes = remaining_bytes.saturating_sub(bytes);
                }
            }
        }
    }
    let view = markdown.entry(message.id).or_default();
    if message.role == MessageRole::User {
        view.set_prompt(
            message.visible_content(),
            &message.attachments,
            launcher.prompt_tag_revision(),
            |text, excluded| launcher.sent_semantic_tags(text, excluded),
        );
    } else {
        view.set_text(message.visible_content(), message.streaming);
    }
    view
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_padding_preserves_turn_and_list_edges() {
        let message = TranscriptRowKind::Message(0);
        let footer = TranscriptRowKind::ResponseFooter(Uuid::nil(), 0);
        assert_eq!(row_padding(message, 0, 1, false), (22.0, 22.0));
        assert_eq!(row_padding(message, 1, 3, false), (8.0, 8.0));
        assert_eq!(row_padding(footer, 1, 2, false), (0.0, 22.0));
        assert_eq!(row_padding(footer, 0, 2, false), (22.0, 8.0));
        assert_eq!(
            row_padding(message, 0, 2, true),
            (FOLLOWUP_TURN_TOP_GAP, 8.0)
        );
        assert_eq!(
            row_padding(message, 1, 2, true),
            (FOLLOWUP_TURN_TOP_GAP, 22.0)
        );
    }
}
