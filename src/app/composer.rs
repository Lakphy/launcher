use super::*;

use anyhow::Context as _;
use base64::Engine as _;

const MODEL_PICKER_ROW_HEIGHT: f32 = 36.0;

const COMPUTER_USE_PREVIEW_WIDTH: f32 = 304.0;
const COMPUTER_USE_PREVIEW_HEIGHT: f32 = 172.0;
const COMPUTER_USE_PREVIEW_RADIUS: f32 = tokens::radius::MD;
const COMPUTER_USE_PREVIEW_INNER_RADIUS: f32 =
    tokens::radius::concentric(COMPUTER_USE_PREVIEW_RADIUS, 1.0);

struct ComputerUsePreviewDrag {
    cursor_offset: Cell<gpui::Point<Pixels>>,
}

fn clamp_computer_use_preview_position(
    position: gpui::Point<Pixels>,
    size: gpui::Size<Pixels>,
    window: &Window,
) -> gpui::Point<Pixels> {
    let inset = window.client_inset().unwrap_or_default() + px(8.0);
    let viewport = window.viewport_size();
    point(
        position
            .x
            .clamp(inset, (viewport.width - size.width - inset).max(inset)),
        position
            .y
            .clamp(inset, (viewport.height - size.height - inset).max(inset)),
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ComposerSubmitAction {
    Send,
    Preparing,
    Stop,
}

/// Availability is resolved after command discovery. A project, skill or
/// native provider command with a matching name keeps its own semantics.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct GitCommands {
    branch: bool,
    commit: bool,
    diff: bool,
}

impl GitCommands {
    fn available(self, name: &str) -> bool {
        match name {
            "branch" => self.branch,
            "commit" => self.commit,
            "diff" => self.diff,
            _ => true,
        }
    }

    pub(super) fn includes(self, command: &SlashCommand) -> bool {
        use crate::composer_complete::CommandScope;
        let local = command.template.is_none()
            && (command.scope == CommandScope::Launcher
                || (command.scope == CommandScope::Builtin && command.bridged));
        !local || self.available(&command.name)
    }
}

/// Allocation-free fingerprint of the session inputs `sent_composer_prompts`
/// reads, so `render_composer` skips cloning every user prompt in a long
/// session on every scroll/pulse frame.
fn sent_composer_prompts_fingerprint(session: Option<&AgentSession>) -> u64 {
    let Some(session) = session else {
        return 0;
    };
    let mut hash = transcript::mix_uuid(transcript::EMPTY_TRANSCRIPT_FINGERPRINT, session.id);
    hash = transcript::mix(hash, session.messages.len() as u64);
    for message in &session.messages {
        if message.role != MessageRole::User {
            continue;
        }
        let content = message.visible_content();
        hash = transcript::mix_uuid(hash, message.id);
        hash = transcript::mix(hash, content.len() as u64);
        if let Some(&first) = content.as_bytes().first() {
            hash = transcript::mix(hash, first as u64);
        }
        if let Some(&last) = content.as_bytes().last() {
            hash = transcript::mix(hash, last as u64);
        }
    }
    hash = transcript::mix(hash, session.queued_messages.len() as u64);
    for queued in &session.queued_messages {
        let content = queued.visible_content();
        hash = transcript::mix_uuid(hash, queued.id);
        hash = transcript::mix(hash, content.len() as u64);
    }
    hash
}

/// User-visible text the composer can recall, oldest first: transcript
/// user messages, then follow-ups still waiting in the queue. Blank
/// submissions are not stored, so they are not recalled.
pub(super) fn sent_composer_prompts(session: Option<&AgentSession>) -> Vec<String> {
    let Some(session) = session else {
        return Vec::new();
    };
    let mut prompts = Vec::new();
    for message in &session.messages {
        if message.role != MessageRole::User {
            continue;
        }
        push_sent_prompt(&mut prompts, message.visible_content());
    }
    for queued in &session.queued_messages {
        push_sent_prompt(&mut prompts, queued.visible_content());
    }
    prompts
}

fn queued_message_preview(message: &QueuedMessage) -> SharedString {
    let visible = message.visible_content();
    if !visible.trim().is_empty() {
        return single_line_label(visible).into();
    }
    message
        .attachments
        .iter()
        .map(|attachment| single_line_label(&attachment.name))
        .collect::<Vec<_>>()
        .join(", ")
        .into()
}

fn push_sent_prompt(prompts: &mut Vec<String>, text: &str) {
    if !text.trim().is_empty() {
        prompts.push(text.to_owned());
    }
}

pub(super) fn composer_submit_action(
    status: Option<SessionStatus>,
    preparing: bool,
) -> ComposerSubmitAction {
    if preparing {
        ComposerSubmitAction::Preparing
    } else if status.is_some_and(SessionStatus::is_busy) {
        ComposerSubmitAction::Stop
    } else {
        ComposerSubmitAction::Send
    }
}

fn normalize_command_token(raw: &str) -> String {
    raw.split(|ch: char| ch.is_whitespace() || ch == '_' || ch == '-')
        .filter(|part| !part.is_empty())
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>()
        .join("-")
}

fn parse_runtime_mode_arg(raw: &str) -> Option<RuntimeMode> {
    match normalize_command_token(raw).as_str() {
        "ask" | "supervised" | "plan" => Some(RuntimeMode::Ask),
        "edits" | "edit" | "auto-accept-edits" | "auto-edits" | "accept-edits" => {
            Some(RuntimeMode::AutoAcceptEdits)
        }
        "auto" => Some(RuntimeMode::Auto),
        "full" | "full-access" | "yolo" | "bypass" => Some(RuntimeMode::FullAccess),
        _ => None,
    }
}

fn match_reasoning_effort_arg<'a>(
    options: &'a [crate::model::ProviderModelOption],
    raw: &str,
) -> Option<&'a crate::model::ProviderModelOption> {
    let normalized = normalize_command_token(raw);
    let alias = match normalized.as_str() {
        "extra-high" | "extrahigh" => "xhigh",
        "med" => "medium",
        "min" => "minimal",
        other => other,
    };
    options.iter().find(|option| {
        let id = normalize_command_token(&option.id);
        let label = normalize_command_token(&option.label);
        id == normalized || id == alias || label == normalized || label == alias
    })
}

impl Launcher {
    // ── Permission ─────────────────────────────────────────────────────────

    pub(super) fn render_permission(&self, cx: &mut Context<Self>) -> Option<Div> {
        if let Some(input) = self.selected_runtime()?.pending_user_input.as_ref() {
            return Some(self.render_user_input(input, cx));
        }
        if let Some(permission) = self.selected_runtime()?.pending_computer_approval.as_ref() {
            return Some(self.render_computer_permission(permission, cx));
        }
        let permission = self.selected_runtime()?.pending_permission.as_ref()?;
        let theme = Theme::current(cx);
        let request_id = permission.request_id.clone();
        let mut buttons = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .mt(px(10.0));
        for option in &permission.options {
            let request_id = request_id.clone();
            let option_id = option.id.clone();
            if option_id == "confirmMcpUrl"
                && permission.detail.starts_with("https://")
                && self
                    .selected_session()
                    .is_some_and(|session| session.provider == ProviderKind::Codex)
            {
                let url = permission.detail.clone();
                let focus = self.transcript_control_focus("permission-open-url", cx);
                buttons = buttons.child(
                    button(
                        "permission-open-url",
                        ButtonVariant::Secondary,
                        ButtonSize::Md,
                        false,
                        &theme,
                    )
                    .track_focus(&focus)
                    .tab_stop(true)
                    .child(tr!("browser.open_external"))
                    .on_activation(cx, move |_, _, cx| cx.open_url(&url)),
                );
            }
            let id = format!("permission-{request_id}-{option_id}");
            let focus = self.transcript_control_focus(id.clone(), cx);
            let variant = if option.allow {
                ButtonVariant::Primary
            } else {
                ButtonVariant::Secondary
            };
            buttons = buttons.child(
                button(
                    SharedString::from(id),
                    variant,
                    ButtonSize::Md,
                    false,
                    &theme,
                )
                .track_focus(&focus)
                .tab_stop(true)
                .child(SharedString::from(option.label.clone()))
                .on_activation(cx, move |this, _, cx| {
                    this.respond_permission(request_id.clone(), option_id.clone(), cx);
                }),
            );
        }
        Some(
            div().px(px(20.0)).pb(px(8.0)).child(
                div()
                    .w_full()
                    .max_w(px(CONTENT_MAX_WIDTH))
                    .mx_auto()
                    .p(tokens::space::md())
                    .rounded(tokens::radius::lg())
                    .border_1()
                    .border_color(theme.warning_border())
                    .bg(theme.raised)
                    .id("permission-prompt")
                    .tab_index(0)
                    .tab_group()
                    .tab_stop(false)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(tokens::space::sm())
                            .child(icon(
                                "icons/alert.svg",
                                tokens::size::ICON_MD,
                                theme.warning,
                            ))
                            .child(
                                div()
                                    .text_size(tokens::font::headline())
                                    .line_height(tokens::font::headline_line())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text)
                                    .child(SharedString::from(permission.title.clone())),
                            ),
                    )
                    .child(
                        div()
                            .id("permission-detail")
                            .mt(tokens::space::sm())
                            .max_h(px(92.0))
                            .overflow_y_scroll()
                            .p(tokens::space::sm())
                            .rounded(tokens::radius::md())
                            .bg(theme.inset)
                            .font_family(crate::md::render::MONO_FAMILY)
                            .text_size(tokens::font::subhead())
                            .line_height(tokens::font::subhead_line())
                            .text_color(theme.text_secondary)
                            .whitespace_normal()
                            .child(SharedString::from(permission.detail.clone())),
                    )
                    .child(buttons),
            ),
        )
    }

    fn render_user_input(&self, pending: &PendingUserInput, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let Some(question) = pending.current_question() else {
            return div();
        };
        let selected = pending
            .selections
            .get(&question.id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let has_custom = pending
            .custom_answers
            .get(&question.id)
            .is_some_and(|answer| !answer.trim().is_empty());
        let can_continue = has_custom || !selected.is_empty();
        let is_last = pending.question_index + 1 == pending.questions.len();
        let request_id = pending.request_id.clone();
        let question_index = pending.question_index;
        let mut options = div()
            .id(SharedString::from(format!(
                "user-input-options-{request_id}-{question_index}"
            )))
            .mt(px(9.0))
            .max_h(px(224.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(4.0));
        for (index, option) in question.options.iter().enumerate() {
            let is_selected = selected.iter().any(|answer| answer == &option.label);
            let label = SharedString::from(option.label.clone());
            let click_label = label.clone();
            let key_label = label.clone();
            let focus = self.transcript_control_focus(
                format!("user-input-{request_id}-{question_index}-option-{index}"),
                cx,
            );
            options = options.child(
                div()
                    .id(SharedString::from(format!(
                        "user-input-{request_id}-{question_index}-option-{index}"
                    )))
                    .track_focus(&focus)
                    .tab_index(0)
                    .tab_stop(true)
                    .flex_none()
                    .min_h(px(36.0))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(tokens::radius::md())
                    .border_1()
                    .border_color(if is_selected {
                        theme.accent.opacity(0.38)
                    } else {
                        theme.border.opacity(0.0)
                    })
                    .bg(if is_selected {
                        theme.accent.opacity(0.09)
                    } else {
                        theme.overlay
                    })
                    .flex()
                    .items_center()
                    .gap(tokens::space::sm())
                    .cursor_pointer()
                    .focus_visible(|style| style.border_color(theme.accent))
                    .when(!is_selected, |row| {
                        row.hover(|style| style.border_color(theme.border).bg(theme.overlay_strong))
                    })
                    .active(|style| style.opacity(0.85))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(tokens::font::body())
                                    .line_height(tokens::font::body_line())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(label),
                            )
                            .children(option.description.as_ref().map(|description| {
                                div()
                                    .mt(px(2.0))
                                    .text_size(tokens::font::subhead())
                                    .line_height(tokens::font::subhead_line())
                                    .text_color(theme.text_secondary)
                                    .whitespace_normal()
                                    .child(SharedString::from(description.clone()))
                            })),
                    )
                    .when(is_selected, |row| {
                        row.child(icon("icons/check.svg", 12.0, theme.accent))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_user_input_option(click_label.to_string(), cx);
                    }))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            this.select_user_input_option(key_label.to_string(), cx);
                            cx.stop_propagation();
                        }
                    })),
            );
        }

        let can_cancel = self
            .selected_session()
            .is_some_and(|session| session.provider == ProviderKind::Codex);
        let cancel = can_cancel.then(|| {
            let request_id = request_id.clone();
            let focus = self.transcript_control_focus("user-input-cancel", cx);
            button(
                "user-input-cancel",
                ButtonVariant::Ghost,
                ButtonSize::Md,
                false,
                &theme,
            )
            .track_focus(&focus)
            .tab_stop(true)
            .child(tr!("common.cancel"))
            .on_activation(cx, move |this, _, cx| {
                this.finish_user_input(Some(&request_id), cx)
            })
        });
        let next_focus = self.transcript_control_focus(
            format!("user-input-{request_id}-{question_index}-continue"),
            cx,
        );
        let back = (question_index > 0).then(|| {
            let focus = self.transcript_control_focus(
                format!("user-input-{request_id}-{question_index}-back"),
                cx,
            );
            div()
                .id(SharedString::from(format!(
                    "user-input-{request_id}-{question_index}-back"
                )))
                .track_focus(&focus)
                .tab_index(0)
                .tab_stop(true)
                .h(tokens::size::control_md())
                .px(px(10.0))
                .rounded(tokens::radius::sm())
                .border_1()
                .border_color(gpui::transparent_black())
                .flex()
                .items_center()
                .cursor_pointer()
                .text_size(tokens::font::body())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_tertiary)
                .focus_visible(|style| style.border_color(theme.accent))
                .hover(|style| style.bg(theme.overlay).text_color(theme.text_secondary))
                .active(|style| style.opacity(0.8))
                .child(tr!("user_input.back"))
                .on_click(cx.listener(|this, _, _, cx| this.previous_user_input(cx)))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        this.previous_user_input(cx);
                        cx.stop_propagation();
                    }
                }))
        });
        let continue_button = div()
            .id(SharedString::from(format!(
                "user-input-{request_id}-{question_index}-continue"
            )))
            .track_focus(&next_focus)
            .tab_index(0)
            .tab_stop(can_continue)
            .h(tokens::size::control_md())
            .px(tokens::space::md())
            .rounded(tokens::radius::sm())
            .border_1()
            .border_color(gpui::transparent_black())
            .flex()
            .items_center()
            .when(!can_continue, |button| button.cursor_default())
            .text_size(tokens::font::body())
            .font_weight(FontWeight::SEMIBOLD)
            .bg(if can_continue {
                theme.inverse
            } else {
                theme.overlay
            })
            .text_color(if can_continue {
                theme.on_inverse
            } else {
                theme.text_ghost
            })
            .when(can_continue, |button| {
                button
                    .cursor_pointer()
                    .focus_visible(|style| style.border_color(theme.accent))
                    .hover(|style| style.opacity(0.9))
                    .active(|style| style.opacity(0.8))
                    .on_click(cx.listener(|this, _, _, cx| this.advance_user_input(cx)))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            this.advance_user_input(cx);
                            cx.stop_propagation();
                        }
                    }))
            })
            .child(if is_last {
                tr!("user_input.submit")
            } else {
                tr!("user_input.next")
            });

        let progress = (pending.questions.len() > 1).then(|| {
            div()
                .h(px(20.0))
                .px(px(6.0))
                .rounded(tokens::radius::xs())
                .bg(theme.overlay)
                .flex()
                .items_center()
                .text_size(tokens::font::caption())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_tertiary)
                .child(tr!(
                    "user_input.progress",
                    current = question_index + 1,
                    total = pending.questions.len()
                ))
        });

        div()
            .flex_none()
            .px(tokens::space::xl())
            .pb(tokens::space::sm())
            .child(
                div()
                    .id(SharedString::from(format!("user-input-{request_id}")))
                    .w_full()
                    .max_w(px(CONTENT_MAX_WIDTH))
                    .mx_auto()
                    .px(px(14.0))
                    .pt(tokens::space::md())
                    .pb(px(10.0))
                    .rounded(tokens::radius::lg())
                    .border_1()
                    .border_color(theme.border_strong)
                    .bg(theme.composer)
                    .tab_index(0)
                    .tab_group()
                    .tab_stop(false)
                    .when(can_cancel, |panel| {
                        panel.on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                            if event.keystroke.key == "escape"
                                && !event.keystroke.modifiers.modified()
                            {
                                this.finish_user_input(Some(&request_id), cx);
                                cx.stop_propagation();
                            }
                        }))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(tokens::space::sm())
                            .child(
                                div()
                                    .text_size(tokens::font::caption())
                                    .line_height(tokens::font::caption_line())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_tertiary)
                                    .child(SharedString::from(question.header.clone())),
                            )
                            .children(progress),
                    )
                    .child(
                        div()
                            .mt(px(5.0))
                            .text_size(tokens::font::headline())
                            .line_height(tokens::font::headline_line())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .whitespace_normal()
                            .child(SharedString::from(question.question.clone())),
                    )
                    .children((!question.options.is_empty()).then_some(options))
                    .child(
                        div()
                            .mt(px(if question.options.is_empty() {
                                9.0
                            } else {
                                4.0
                            }))
                            .h(px(34.0))
                            .px(px(10.0))
                            .rounded(tokens::radius::sm())
                            .border_1()
                            .border_color(if has_custom {
                                theme.accent.opacity(0.34)
                            } else {
                                theme.border.opacity(0.0)
                            })
                            .bg(if has_custom {
                                theme.accent.opacity(0.06)
                            } else {
                                theme.overlay
                            })
                            .flex()
                            .items_center()
                            .gap(px(7.0))
                            .text_size(tokens::font::subhead())
                            .line_height(sp(16.0))
                            .child(icon(
                                "icons/pencil.svg",
                                11.0,
                                if has_custom {
                                    theme.accent
                                } else {
                                    theme.text_ghost
                                },
                            ))
                            .child(self.user_input_answer.clone()),
                    )
                    .child(
                        div()
                            .mt(px(8.0))
                            .flex()
                            .items_center()
                            .children(back)
                            .child(div().flex_1())
                            .children(cancel)
                            .child(continue_button),
                    ),
            )
    }

    fn render_computer_permission(
        &self,
        permission: &PendingComputerApproval,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let target = &permission.target;
        let mut buttons = div().mt(px(12.0)).flex().items_center().gap(px(8.0));
        let mut options = vec![
            ("task", tr!("computer_use.allow_for_task"), true),
            ("deny", tr!("common.deny"), false),
        ];
        if target.persistable() {
            options.insert(1, ("always", tr!("computer_use.always_allow_app"), false));
        }
        for (decision, label, primary) in options {
            buttons = buttons.child(
                div()
                    .id(SharedString::from(format!(
                        "computer-permission-{}-{decision}",
                        permission.request.call_id
                    )))
                    .h(tokens::size::control_md())
                    .px(px(14.0))
                    .rounded(tokens::radius::sm())
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_size(tokens::font::body())
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(primary, |element| {
                        element
                            .bg(theme.inverse)
                            .text_color(theme.on_inverse)
                            .hover(|element| element.opacity(0.9))
                    })
                    .when(!primary, |element| {
                        element
                            .border_1()
                            .border_color(theme.border_strong)
                            .text_color(theme.text_secondary)
                            .hover(|element| element.bg(theme.overlay).text_color(theme.text))
                    })
                    .active(|element| element.opacity(0.8))
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.respond_computer_permission(decision, cx);
                    })),
            );
        }

        div().px(tokens::space::xl()).pb(tokens::space::sm()).child(
            div()
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .mx_auto()
                .p(px(14.0))
                .rounded(tokens::radius::lg())
                .border_1()
                .border_color(theme.warning_border())
                .bg(theme.raised)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(tokens::space::sm())
                        .child(icon(
                            "icons/globe.svg",
                            tokens::size::ICON_MD,
                            theme.warning,
                        ))
                        .child(
                            div()
                                .text_size(tokens::font::headline())
                                .line_height(tokens::font::headline_line())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(tr!("computer_use.allow_control", app = &target.app_name)),
                        ),
                )
                .child(
                    div()
                        .mt(px(6.0))
                        .text_size(tokens::font::subhead())
                        .line_height(tokens::font::subhead_line())
                        .text_color(theme.text_secondary)
                        .child(tr!("computer_use.screenshot_shared")),
                )
                .child(
                    div()
                        .mt(tokens::space::sm())
                        .p(px(10.0))
                        .rounded(tokens::radius::md())
                        .bg(theme.inset)
                        .child(
                            div()
                                .text_size(tokens::font::body())
                                .line_height(tokens::font::body_line())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .truncate()
                                .child(SharedString::from(target.window_title.clone())),
                        )
                        .child(
                            div()
                                .mt(tokens::space::xs())
                                .text_size(tokens::font::subhead())
                                .line_height(tokens::font::subhead_line())
                                .text_color(theme.text_secondary)
                                .child(SharedString::from(permission.request.summary())),
                        )
                        .when(permission.sensitive, |element| {
                            element.child(
                                div()
                                    .mt(px(5.0))
                                    .text_size(tokens::font::subhead())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.warning)
                                    .child(tr!("computer_use.sensitive_action")),
                            )
                        }),
                )
                .child(
                    div()
                        .mt(tokens::space::sm())
                        .text_size(tokens::font::caption())
                        .line_height(tokens::font::caption_line())
                        .text_color(theme.text_tertiary)
                        .child(if target.persistable() {
                            tr!("computer_use.bundle_id", id = &target.bundle_id)
                        } else {
                            tr!("computer_use.no_bundle_id")
                        }),
                )
                .child(buttons),
        )
    }

    pub(super) fn render_computer_use_overlay(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let previews = self
            .selected_runtime()?
            .computer_use_previews
            .iter()
            .filter(|state| {
                state.visible
                    && state.target.is_some()
                    && state.phase != ComputerUsePhase::AwaitingApproval
            })
            .collect::<Vec<_>>();
        if previews.is_empty() {
            return None;
        }
        let theme = Theme::current(cx);
        let stack_x_offset = 14.0;
        let stack_y_offset = 24.0;
        let deepest_x_offset = (previews.len().saturating_sub(1) as f32) * stack_x_offset;
        let deepest_y_offset = (previews.len().saturating_sub(1) as f32) * stack_y_offset;
        let stack_size = gpui::size(
            px(COMPUTER_USE_PREVIEW_WIDTH + deepest_x_offset),
            px(COMPUTER_USE_PREVIEW_HEIGHT + deepest_y_offset),
        );
        let position = clamp_computer_use_preview_position(
            self.computer_use_preview_position.unwrap_or_else(|| {
                let viewport = window.viewport_size();
                point(
                    viewport.width - px(self.right_panel_rendered_width + 16.0) - stack_size.width,
                    viewport.height - px(82.0) - stack_size.height,
                )
            }),
            stack_size,
            window,
        );
        let top_index = previews.len() - 1;
        let cards = previews
            .into_iter()
            .enumerate()
            .filter_map(|(index, state)| {
                let target = state.target.as_ref()?;
                let window_id = target.window_id;
                let app_name = target.app_name.clone();
                let screenshot = state
                    .frames
                    .current
                    .as_ref()
                    .map(|frame| frame.image.clone());
                let is_top = index == top_index;
                let depth = (top_index - index) as f32;
                let x_offset = depth * stack_x_offset;
                let y_offset = depth * stack_y_offset;
                let card_offset = point(
                    px(deepest_x_offset - x_offset),
                    px(deepest_y_offset - y_offset),
                );
                let focus =
                    self.transcript_control_focus(format!("computer-use-preview-{window_id}"), cx);
                let mouse_focus = focus.clone();
                let close_focus = self.transcript_control_focus(
                    format!("computer-use-preview-close-{window_id}"),
                    cx,
                );
                let group_name = SharedString::from(format!("computer-use-preview-{window_id}"));
                let keyboard_controls = window.last_input_was_keyboard()
                    && (focus.contains_focused(window, cx) || close_focus.is_focused(window));

                Some(
                    div()
                        .id(SharedString::from(format!(
                            "computer-use-preview-{window_id}"
                        )))
                        .track_focus(&focus)
                        .tab_index(0)
                        .tab_stop(true)
                        .group(group_name.clone())
                        .absolute()
                        .right(px(x_offset))
                        .bottom(px(y_offset))
                        .w(px(COMPUTER_USE_PREVIEW_WIDTH))
                        .h(px(COMPUTER_USE_PREVIEW_HEIGHT))
                        .rounded(px(COMPUTER_USE_PREVIEW_RADIUS))
                        .overflow_hidden()
                        .border_1()
                        .border_color(if is_top {
                            theme.border_strong
                        } else {
                            theme.border
                        })
                        .bg(theme.raised)
                        .occlude()
                        .cursor(gpui::CursorStyle::OpenHand)
                        .focus_visible(|style| style.border_color(theme.accent))
                        .on_drag(
                            ComputerUsePreviewDrag {
                                cursor_offset: Cell::default(),
                            },
                            move |drag, offset, _, cx| {
                                drag.cursor_offset.set(offset + card_offset);
                                cx.new(|_| gpui::EmptyView)
                            },
                        )
                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                            window.focus(&mouse_focus, cx);
                            cx.stop_propagation();
                        })
                        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                            if !focus.is_focused(window) {
                                return;
                            }
                            let step = px(if event.keystroke.modifiers.shift {
                                40.0
                            } else {
                                10.0
                            });
                            let delta = match event.keystroke.key.as_str() {
                                "left" => point(-step, px(0.0)),
                                "right" => point(step, px(0.0)),
                                "up" => point(px(0.0), -step),
                                "down" => point(px(0.0), step),
                                _ => return,
                            };
                            this.computer_use_preview_position =
                                Some(clamp_computer_use_preview_position(
                                    position + delta,
                                    stack_size,
                                    window,
                                ));
                            cx.stop_propagation();
                            cx.notify();
                        }))
                        .child(
                            // GPUI overflow clipping is rectangular. Round
                            // each painted layer inside the card's 1px border.
                            div()
                                .absolute()
                                .inset_0()
                                .rounded(px(COMPUTER_USE_PREVIEW_INNER_RADIUS))
                                .overflow_hidden()
                                .bg(theme.inset)
                                .when_some(screenshot, |element, screenshot| {
                                    element.child(
                                        img(screenshot)
                                            .w_full()
                                            .h_full()
                                            .rounded(px(COMPUTER_USE_PREVIEW_INNER_RADIUS))
                                            .object_fit(ObjectFit::Contain),
                                    )
                                })
                                .when(state.frames.current.is_none(), |element| {
                                    element.child(
                                        div()
                                            .absolute()
                                            .inset_0()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_size(tokens::font::subhead())
                                            .text_color(theme.text_secondary)
                                            .child(tr!("computer_use.preparing_preview")),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .w_full()
                                .h(px(64.0))
                                .rounded_t(px(COMPUTER_USE_PREVIEW_INNER_RADIUS))
                                .pt(px(6.0))
                                .pl(px(6.0))
                                .pr(px(10.0))
                                .flex()
                                .items_start()
                                .gap(px(6.0))
                                .opacity(if keyboard_controls { 1.0 } else { 0.0 })
                                .group_hover(group_name, |style| style.opacity(1.0))
                                .bg(linear_gradient(
                                    180.0,
                                    linear_color_stop(gpui::black().opacity(0.65), 0.5),
                                    linear_color_stop(gpui::transparent_black(), 1.0),
                                ))
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "computer-use-preview-close-{window_id}"
                                        )))
                                        .track_focus(&close_focus)
                                        .aria_label(tr!("common.close"))
                                        .tab_index(0)
                                        .tab_stop(true)
                                        .size(px(26.0))
                                        .flex_none()
                                        .rounded_full()
                                        .border_1()
                                        .border_color(gpui::transparent_black())
                                        .focus_visible(|style| style.border_color(gpui::white()))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(|style| style.bg(gpui::white().opacity(0.16)))
                                        .active(|style| style.bg(gpui::white().opacity(0.24)))
                                        .tooltip(Tooltip::text(tr!("common.close")))
                                        .child(icon("icons/x.svg", 11.0, gpui::white()))
                                        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                            window.focus(&close_focus, cx);
                                            cx.stop_propagation();
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.dismiss_computer_use(window_id, cx);
                                            window.focus(&this.composer_focus(cx), cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .pt(px(5.0))
                                        .text_size(tokens::font::subhead())
                                        .line_height(sp(16.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(gpui::white())
                                        .truncate()
                                        .child(SharedString::from(app_name)),
                                ),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.bring_computer_use_to_front(window_id, cx);
                        })),
                )
            })
            .collect::<Vec<_>>();

        let stack = div()
            .id("computer-use-previews")
            .tab_group()
            .tab_stop(false)
            .relative()
            .w(stack_size.width)
            .h(stack_size.height)
            .children(cards)
            .on_drag_move::<ComputerUsePreviewDrag>(cx.listener(
                move |this, event: &gpui::DragMoveEvent<ComputerUsePreviewDrag>, window, cx| {
                    let position = event.event.position - event.drag(cx).cursor_offset.get();
                    this.computer_use_preview_position = Some(clamp_computer_use_preview_position(
                        position, stack_size, window,
                    ));
                    // Native drag dispatch already refreshes the window; avoid
                    // an additional root notify for every pointer movement.
                },
            ));

        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(position)
                    .snap_to_window_with_margin(px(8.0))
                    .child(stack),
            )
            .into_any_element(),
        )
    }

    // ── Composer ───────────────────────────────────────────────────────────

    pub(super) fn render_provider_model_control(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let session = self.selected_session();
        let provider = session.map(|session| session.provider).unwrap_or_default();
        let selected_model = session.and_then(|session| self.catalog_model_id_for_session(session));
        let selected_sub_provider = session
            .and_then(|session| self.model_metadata_for_session(session))
            .and_then(|model| model.sub_provider.clone());
        let selected_model_name = self.model_display_name(provider, selected_model);
        let locked_provider = session
            .filter(|session| !session.messages.is_empty())
            .map(|session| session.provider);
        let picker_enabled = session.is_some_and(|session| session.can_choose_model(provider));

        if !picker_enabled {
            return div()
                .h(tokens::size::control_md())
                .px(px(6.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(model_brand_mark(
                    provider,
                    selected_model,
                    Some(&selected_model_name),
                    selected_sub_provider.as_deref(),
                    12.0,
                    0.95,
                    &theme,
                ))
                .child(
                    div()
                        .max_w(px(210.0))
                        .truncate()
                        .text_color(theme.text_secondary)
                        .child(SharedString::from(selected_model_name)),
                )
                .into_any_element();
        }

        let search_query = self.model_search.read(cx).content().to_owned();
        let normalized_query = search_query.trim().to_ascii_lowercase();
        let searching = !normalized_query.is_empty();
        let selected_tab = self.model_picker_tab;
        let selected_model = selected_model.map(str::to_owned);
        let discovering = matches!(selected_tab, ModelPickerTab::Provider(kind) if self.provider_model_discoveries_pending.contains_key(&kind));
        let weak = cx.entity().downgrade();
        let search = self.model_search.clone();
        let search_focus = search.read(cx).focus_handle(cx);
        let empty_focus = self.model_picker_empty_focus.clone();
        let no_providers = self.model_picker_has_no_providers();

        let handle = {
            let reset_weak = weak.clone();
            let reset_search = search.clone();
            let picker_focus = search_focus.clone();
            let empty_picker_focus = empty_focus.clone();
            self.menu_handle_with(MODEL_PICKER_MENU_ID, cx, move |open, window, cx| {
                // The empty state draws no filter field, so the handle the
                // deferred focus below targets depends on which body opened.
                let mut empty = false;
                let _ = reset_weak.update(cx, |this, cx| {
                    if open {
                        empty = this.model_picker_has_no_providers();
                        let provider = this
                            .selected_session()
                            .map(|session| session.provider)
                            .unwrap_or_default();
                        // A draft can sit on a provider that was since switched
                        // off; open onto the first usable provider instead of a
                        // tab whose rows the filter would leave empty.
                        let locked = this
                            .selected_session()
                            .is_some_and(|session| !session.messages.is_empty());
                        let provider = if !locked && !this.provider_enabled(provider) {
                            ProviderKind::ALL
                                .into_iter()
                                .find(|kind| this.provider_enabled(*kind))
                                .unwrap_or(provider)
                        } else {
                            provider
                        };
                        this.model_picker_tab = ModelPickerTab::Provider(provider);
                        // Opening re-runs the tab's catalog discovery so models
                        // authored since launch appear without a restart; the
                        // other rails refresh when selected, not all at once.
                        this.refresh_provider_model_discovery(provider);
                        this.model_picker_highlight = None;
                        reset_search.update(cx, |search, cx| search.clear(cx));
                        this.reveal_selected_picker_model();
                    } else {
                        let focus_handle = this.composer.read(cx).focus();
                        window.focus(&focus_handle, cx);
                    }
                    cx.notify();
                });
                if open {
                    // The panel is deferred, so its input joins the dispatch
                    // tree only after the deferred draw — same two-frame wait
                    // the menus need before they can take focus. The reveal is
                    // re-issued here too: a parked scroll request resolves
                    // against the viewport bounds of the *previous* paint, so
                    // on the container's first-ever paint it reads a zeroed
                    // viewport, lands wrong, and is consumed. By this frame
                    // the panel has painted real bounds to resolve against.
                    let picker_focus = if empty {
                        empty_picker_focus.clone()
                    } else {
                        picker_focus.clone()
                    };
                    let reveal_weak = reset_weak.clone();
                    window.on_next_frame(move |window, _| {
                        window.on_next_frame(move |window, cx| {
                            window.focus(&picker_focus, cx);
                            let _ = reveal_weak.update(cx, |this, _| {
                                this.reveal_selected_picker_model();
                            });
                        });
                    });
                }
            })
        };

        // Only while the panel is open: this clones every installed provider's
        // model list, and the closed picker is on the composer's every frame.
        // Built out here rather than in the body so the key handler and the
        // rendered rows index one ordering and cannot disagree about what
        // `enter` selects.
        let available_models = Rc::new(if handle.is_open() {
            visible_picker_models(
                &self.probes,
                &self.state.favorite_models,
                &self.state.disabled_providers,
                locked_provider,
                selected_tab,
                &normalized_query,
            )
        } else {
            Vec::new()
        });
        let rail = if handle.is_open() {
            ProviderKind::ALL
                .into_iter()
                .filter(|kind| {
                    picker_rail_shows_provider(
                        &self.probes,
                        &self.state.disabled_providers,
                        locked_provider,
                        *kind,
                    )
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let favorites = Rc::new(if handle.is_open() {
            self.state.favorite_models.clone()
        } else {
            Vec::new()
        });
        let action_provider = match selected_tab {
            ModelPickerTab::Provider(kind) if !searching && rail.contains(&kind) => Some(kind),
            _ => None,
        };
        let highlight = self
            .model_picker_highlight
            .filter(|index| *index < available_models.len());
        let scroll = self.model_picker_scroll.clone();
        if handle.is_open() && scroll.item_count() != available_models.len() {
            scroll.reset_with_uniform_height(available_models.len(), px(MODEL_PICKER_ROW_HEIGHT));
        }
        let scrollbar_state = self.model_picker_scrollbar.clone();

        // With nothing to pick from, naming a model the app cannot run would
        // be a lie. The chip says so instead, and stays a trigger because the
        // panel behind it is where the fix lives. Icon plus wording carry the
        // state on their own, so the warning tint is never the only signal.
        let trigger = if no_providers {
            MenuChip::new("composer-provider-model")
                .icon("icons/alert.svg", theme.warning)
                .label(tr!("models.no_providers"))
        } else {
            MenuChip::new("composer-provider-model")
                .leading(model_brand_mark(
                    provider,
                    selected_model.as_deref(),
                    Some(&selected_model_name),
                    selected_sub_provider.as_deref(),
                    tokens::size::ICON_SM,
                    0.95,
                    &theme,
                ))
                .label(selected_model_name)
        };

        popover(
            trigger.caret(false).selected(handle.is_open()),
            &handle,
            MenuAlign::AboveLeft,
            move |popover, _window, cx| {
                let popover = popover.clone();
                let available_models = available_models.clone();

                if no_providers {
                    return model_picker_empty_state(&theme, &empty_focus, popover, weak.clone());
                }

                let picker_inner_radius = px(tokens::radius::concentric(tokens::radius::LG, 1.0));
                let mut sidebar = div()
                    .id("model-provider-rail")
                    .overflow_y_scroll()
                    .w(px(46.0))
                    .h_full()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(tokens::space::xs())
                    .p(px(5.0))
                    .rounded_tl(picker_inner_radius)
                    .rounded_bl(picker_inner_radius)
                    .bg(theme.inset)
                    .border_r_1()
                    .border_color(theme.border);

                let favorites_selected = selected_tab == ModelPickerTab::Favorites && !searching;
                let favorite_weak = weak.clone();
                sidebar = sidebar
                    .child(
                        div()
                            .id("model-tab-favorites")
                            .w(px(34.0))
                            .h(px(34.0))
                            .flex_none()
                            .rounded(tokens::radius::sm())
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .when(favorites_selected, |element| {
                                element.bg(theme.overlay_strong)
                            })
                            .hover(|element| element.bg(theme.overlay))
                            .child(icon(
                                "icons/star.svg",
                                17.0,
                                if favorites_selected {
                                    theme.text
                                } else {
                                    theme.text_tertiary
                                },
                            ))
                            .on_click(move |_, _, cx| {
                                let _ = favorite_weak.update(cx, |this, cx| {
                                    this.select_model_picker_tab_from_rail(
                                        ModelPickerTab::Favorites,
                                        cx,
                                    );
                                });
                            }),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(34.0))
                            .h(px(1.0))
                            .my(px(3.0))
                            .bg(theme.border),
                    );

                // One predicate with the `tab` cycle, so clicking and cycling
                // agree on which tabs are usable.
                for &kind in &rail {
                    let usable = locked_provider.is_none_or(|provider| provider == kind);
                    let selected = selected_tab == ModelPickerTab::Provider(kind) && !searching;
                    let tab_weak = weak.clone();
                    sidebar = sidebar.child(
                        div()
                            .id(SharedString::from(format!("model-tab-{}", kind.id())))
                            .w(px(34.0))
                            .h(px(34.0))
                            .flex_none()
                            .rounded(tokens::radius::sm())
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .when(selected, |element| element.bg(theme.overlay_strong))
                            .when(!usable, |element| element.opacity(0.35))
                            .when(usable, |element| {
                                element.hover(|element| element.bg(theme.overlay)).on_click(
                                    move |_, _, cx| {
                                        let _ = tab_weak.update(cx, |this, cx| {
                                            this.select_model_picker_tab_from_rail(
                                                ModelPickerTab::Provider(kind),
                                                cx,
                                            );
                                        });
                                    },
                                )
                            })
                            .child(provider_brand_mark(
                                kind,
                                18.0,
                                if selected { 1.0 } else { 0.85 },
                                &theme,
                            )),
                    );
                }

                let refresh_button = action_provider
                    .filter(|kind| kind.supports_model_discovery())
                    .and_then(|kind| {
                        weak.update(cx, |this, cx| {
                            this.model_picker_action_button(
                                kind,
                                ProviderAction::RefreshModels,
                                &theme,
                                cx,
                            )
                        })
                        .ok()
                    });
                let search_input = div()
                    .h(px(46.0))
                    .px(px(12.0))
                    .pt(px(7.0))
                    .pb(px(7.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .h(px(34.0))
                            .px(px(4.0))
                            .rounded(tokens::radius::sm())
                            .bg(theme.raised)
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(icon("icons/search.svg", 15.0, theme.text_secondary))
                            .child(div().flex_1().min_w_0().child(search.clone())),
                    )
                    .children(refresh_button);

                let rows = if available_models.is_empty() {
                    let label = if searching {
                        tr!("models.none_found")
                    } else if selected_tab == ModelPickerTab::Favorites {
                        tr!("models.favorite_hint")
                    } else if discovering {
                        tr!("models.loading")
                    } else {
                        tr!("models.none_reported")
                    };
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(tokens::font::subhead())
                        .text_color(theme.text_ghost)
                        .child(label)
                        .into_any_element()
                } else {
                    let models = available_models.clone();
                    let favorites = favorites.clone();
                    let selected_model = selected_model.clone();
                    let weak = weak.clone();
                    let popover = popover.clone();
                    list(scroll.clone(), move |row_index, _, _| {
                        let Some((kind, model)) = models.get(row_index) else {
                            return div().into_any_element();
                        };
                        let kind = *kind;
                        let is_selected = kind == provider
                            && selected_model.as_deref() == Some(model.id.as_str());
                        let is_highlighted = highlight == Some(row_index);
                        let is_favorite = favorites.iter().any(|favorite| {
                            favorite.provider == kind && favorite.model == model.id
                        });
                        let model_id = model.id.clone();
                        let select_weak = weak.clone();
                        let select_popover = popover.clone();
                        let favorite_model_id = model.id.clone();
                        let favorite_weak = weak.clone();
                        let detail = if action_provider.is_none() {
                            Some(model_picker_subtitle(kind, model.sub_provider.as_deref()))
                        } else {
                            model
                                .sub_provider
                                .as_deref()
                                .map(str::trim)
                                .filter(|name| {
                                    !name.is_empty()
                                        && !name.eq_ignore_ascii_case(kind.short_name())
                                })
                                .map(str::to_owned)
                        };
                        div()
                            .id(SharedString::from(format!(
                                "model-row-{}-{}",
                                kind.id(),
                                model.id
                            )))
                            .w_full()
                            .h(px(MODEL_PICKER_ROW_HEIGHT))
                            .px(px(12.0))
                            .rounded(tokens::radius::sm())
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .cursor_pointer()
                            // Reserved on every row so highlighting one cannot
                            // resize it and shift the list by a pixel.
                            .border_1()
                            .border_color(gpui::transparent_black())
                            .when(is_selected, |element| element.bg(theme.overlay_strong))
                            // The keyboard cursor reads as a ring rather than a
                            // fill, so it stays legible on the current model's
                            // already-filled row.
                            .when(is_highlighted, |element| {
                                element.bg(theme.overlay).border_color(theme.accent)
                            })
                            .hover(|element| element.bg(theme.overlay))
                            .active(|element| element.opacity(0.85))
                            .child(model_brand_mark(
                                kind,
                                Some(&model.id),
                                Some(&model.name),
                                model.sub_provider.as_deref(),
                                14.0,
                                1.0,
                                &theme,
                            ))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(tokens::font::body())
                                            .when(is_selected, |name| {
                                                name.font_weight(FontWeight::SEMIBOLD)
                                            })
                                            .child(SharedString::from(model.name.clone())),
                                    )
                                    .when_some(detail, |row, detail| {
                                        row.child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(tokens::font::subhead())
                                                .text_color(theme.text_tertiary)
                                                .child(detail),
                                        )
                                    }),
                            )
                            .when(is_selected, |row| {
                                row.child(icon("icons/check.svg", 13.0, theme.text_secondary))
                            })
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "favorite-model-{}-{}",
                                        kind.id(),
                                        model.id
                                    )))
                                    .flex_none()
                                    .w(px(28.0))
                                    .h(px(28.0))
                                    .rounded(tokens::radius::sm())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(|element| element.bg(theme.overlay_strong))
                                    .child(icon(
                                        if is_favorite {
                                            "icons/star-filled.svg"
                                        } else {
                                            "icons/star.svg"
                                        },
                                        14.0,
                                        if is_favorite {
                                            theme.favorite
                                        } else {
                                            theme.text_ghost
                                        },
                                    ))
                                    .on_click(move |_, _, cx| {
                                        cx.stop_propagation();
                                        let _ = favorite_weak.update(cx, |this, cx| {
                                            this.toggle_favorite_model(
                                                kind,
                                                favorite_model_id.clone(),
                                                cx,
                                            );
                                        });
                                    }),
                            )
                            .on_click(move |_, window, cx| {
                                let _ = select_weak.update(cx, |this, cx| {
                                    this.choose_model(kind, model_id.clone(), cx);
                                });
                                select_popover.close(window, cx);
                            })
                            .into_any_element()
                    })
                    .size_full()
                    .py(px(4.0))
                    .into_any_element()
                };

                let next_models = available_models.clone();
                let previous_models = available_models.clone();
                let confirm_models = available_models.clone();
                let next_weak = weak.clone();
                let previous_weak = weak.clone();
                let next_tab_weak = weak.clone();
                let previous_tab_weak = weak.clone();
                let confirm_weak = weak.clone();
                let confirm_popover = popover.clone();
                let footer = action_provider.and_then(|kind| {
                    weak.update(cx, |this, cx| this.model_picker_footer(kind, &theme, cx))
                        .ok()
                });
                let restart_weak = weak.clone();
                let update_weak = weak.clone();
                let refresh_weak = weak.clone();
                div()
                    .when_some(action_provider, |panel, kind| {
                        panel
                            .key_context("ProviderModelPicker")
                            .on_action(move |_: &crate::ui::menu::RestartPickerProvider, _, cx| {
                                let _ = restart_weak.update(cx, |this, cx| {
                                    this.run_provider_action(kind, ProviderAction::Restart, cx)
                                });
                            })
                            .on_action(move |_: &crate::ui::menu::UpdatePickerClient, _, cx| {
                                let _ = update_weak.update(cx, |this, cx| {
                                    this.run_provider_action(kind, ProviderAction::UpdateClient, cx)
                                });
                            })
                            .on_action(move |_: &crate::ui::menu::RefreshPickerModels, _, cx| {
                                let _ = refresh_weak.update(cx, |this, cx| {
                                    this.run_provider_action(
                                        kind,
                                        ProviderAction::RefreshModels,
                                        cx,
                                    )
                                });
                            })
                    })
                    .w(px(420.0))
                    .h(px(390.0))
                    .rounded(tokens::radius::lg())
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border_strong)
                    .bg(theme.raised)
                    .flex()
                    // The filter field keeps focus and the selected row is only
                    // drawn, never focused — the same split Zed's picker uses.
                    // These arrive as actions bound to `LauncherMenu > TextInput`,
                    // which is the only way to claim a key out from under a
                    // focused text field.
                    .on_action(move |_: &SelectNextEntry, _, cx| {
                        let _ = next_weak.update(cx, |this, cx| {
                            this.move_model_picker_highlight("down", &next_models, cx);
                        });
                    })
                    .on_action(move |_: &SelectPreviousEntry, _, cx| {
                        let _ = previous_weak.update(cx, |this, cx| {
                            this.move_model_picker_highlight("up", &previous_models, cx);
                        });
                    })
                    .on_action(move |_: &SelectNextTab, _, cx| {
                        let _ = next_tab_weak.update(cx, |this, cx| {
                            this.cycle_model_picker_tab("down", cx);
                        });
                    })
                    .on_action(move |_: &SelectPreviousTab, _, cx| {
                        let _ = previous_tab_weak.update(cx, |this, cx| {
                            this.cycle_model_picker_tab("up", cx);
                        });
                    })
                    .on_action(move |_: &ConfirmEntry, window, cx| {
                        let _ = confirm_weak.update(cx, |this, cx| {
                            this.choose_highlighted_model(&confirm_models, cx);
                        });
                        confirm_popover.close(window, cx);
                        window.refresh();
                    })
                    .child(sidebar)
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .rounded_tr(picker_inner_radius)
                            .rounded_br(picker_inner_radius)
                            .bg(theme.surface)
                            .child(search_input)
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .relative()
                                    .child(div().size_full().px(px(8.0)).child(rows))
                                    .child(scrollbar::vertical(&scroll, &scrollbar_state)),
                            )
                            .children(footer),
                    )
                    .into_any_element()
            },
        )
    }

    fn model_picker_footer(
        &self,
        kind: ProviderKind,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let version = match self.provider_versions.get(&kind).and_then(Option::as_deref) {
            Some(version) => format!("v{version}"),
            None if self.provider_version_probes_pending.contains(&kind) => tr!("common.checking"),
            None => tr!("models.version_unknown"),
        };
        div()
            .tab_group()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(7.0))
            .px(px(12.0))
            .py(px(6.0))
            .border_t_1()
            .border_color(theme.border)
            .child(provider_brand_mark(kind, 14.0, 1.0, theme))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(tokens::font::subhead())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_secondary)
                    .child(kind.display_name()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(tokens::font::subhead())
                    .text_color(theme.text_tertiary)
                    .child(version),
            )
            .child(self.model_picker_action_button(kind, ProviderAction::Restart, theme, cx))
            .child(self.model_picker_action_button(kind, ProviderAction::UpdateClient, theme, cx))
    }

    fn model_picker_action_button(
        &self,
        kind: ProviderKind,
        action: ProviderAction,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let pending = self.provider_actions.get(&kind) == Some(&action);
        let update = self
            .provider_update_progress
            .get(&kind)
            .copied()
            .filter(|_| action == ProviderAction::UpdateClient);
        let cancel = update.is_some_and(ProviderUpdateProgress::can_cancel);
        let (id, glyph, label, shortcut) = match action {
            ProviderAction::Restart => (
                "model-picker-restart-provider",
                "icons/power.svg",
                if pending {
                    tr!("models.restarting")
                } else {
                    tr!("models.restart")
                },
                if cfg!(target_os = "macos") {
                    "⌘⇧R"
                } else {
                    "Ctrl+Shift+R"
                },
            ),
            ProviderAction::UpdateClient => (
                "model-picker-update-client",
                if cancel {
                    "icons/x.svg"
                } else {
                    "icons/download.svg"
                },
                if let Some(update) = update {
                    update.label()
                } else if pending {
                    tr!("models.updating_client")
                } else {
                    tr!("models.update_client")
                },
                if cfg!(target_os = "macos") {
                    "⌘⇧U"
                } else {
                    "Ctrl+Shift+U"
                },
            ),
            ProviderAction::RefreshModels => (
                "model-picker-refresh-models",
                "icons/rotate-cw.svg",
                if pending || self.provider_model_discoveries_pending.contains_key(&kind) {
                    tr!("models.refreshing")
                } else {
                    tr!("models.refresh")
                },
                if cfg!(target_os = "macos") {
                    "⌘R"
                } else {
                    "Ctrl+R"
                },
            ),
        };
        let disabled = !cancel && !self.provider_action_available(kind, action);
        let focus = self.transcript_control_focus(id, cx);
        button(id, ButtonVariant::Ghost, ButtonSize::Sm, disabled, theme)
            .track_focus(&focus)
            .tab_stop(!disabled)
            .tooltip(Tooltip::text(if update.is_some() {
                label.clone()
            } else {
                format!("{label} ({shortcut})")
            }))
            .child(icon(glyph, 12.0, theme.text_secondary))
            .child(label)
            .when(!disabled, |button| {
                button.on_activation(cx, move |this, _, cx| {
                    if cancel {
                        this.cancel_provider_update(kind, cx);
                    } else {
                        this.run_provider_action(kind, action, cx);
                    }
                })
            })
    }

    /// Move the picker's drawn selection. Nothing is focused: the filter field
    /// keeps focus so typing continues to narrow the list.
    fn move_model_picker_highlight(
        &mut self,
        key: &str,
        models: &[(ProviderKind, ProviderModel)],
        cx: &mut Context<Self>,
    ) {
        let current = self
            .model_picker_highlight
            .filter(|index| *index < models.len());
        let Some(next) = next_picker_highlight(current, models.len(), key) else {
            return;
        };
        self.model_picker_highlight = Some(next);
        self.model_picker_scroll.scroll_to_reveal_item(next);
        cx.notify();
    }

    /// Step the sidebar rail to the adjacent usable tab, wrapping at both
    /// ends. `tab`/`shift-tab` land here from under the focused filter field,
    /// the same route the arrows take. A live query hides which tab is
    /// selected and searches across all of them, so cycling waits until the
    /// field is cleared.
    fn cycle_model_picker_tab(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.model_search.read(cx).content().trim().is_empty() {
            return;
        }
        let locked_provider = self
            .selected_session()
            .filter(|session| !session.messages.is_empty())
            .map(|session| session.provider);
        let tabs = visible_picker_tabs(
            &self.probes,
            &self.state.disabled_providers,
            locked_provider,
        );
        let current = tabs.iter().position(|tab| *tab == self.model_picker_tab);
        let Some(next) = next_picker_highlight(current, tabs.len(), key) else {
            return;
        };
        self.select_model_picker_tab(tabs[next], cx);
    }

    /// Bring the current model's row into view whenever the picker shows the
    /// unfiltered list — on open, on a cleared query, and on tab switches.
    ///
    /// Seed the virtual list with known row heights before revealing a row
    /// on a newly selected tab. An absent selection starts at the top.
    pub(super) fn reveal_selected_picker_model(&self) {
        let session = self.selected_session();
        let provider = session.map(|session| session.provider).unwrap_or_default();
        let selected_model = session.and_then(|session| self.catalog_model_id_for_session(session));
        let locked_provider = session
            .filter(|session| !session.messages.is_empty())
            .map(|session| session.provider);
        let models = visible_picker_models(
            &self.probes,
            &self.state.favorite_models,
            &self.state.disabled_providers,
            locked_provider,
            self.model_picker_tab,
            "",
        );
        if self.model_picker_scroll.item_count() != models.len() {
            self.model_picker_scroll
                .reset_with_uniform_height(models.len(), px(MODEL_PICKER_ROW_HEIGHT));
        }
        let index = models
            .iter()
            .position(|(kind, model)| {
                *kind == provider && selected_model == Some(model.id.as_str())
            })
            .unwrap_or(0);
        self.model_picker_scroll.scroll_to_reveal_item(index);
    }

    /// Take the row the selection is on, defaulting to the first so `enter`
    /// works the moment the panel opens.
    fn choose_highlighted_model(
        &mut self,
        models: &[(ProviderKind, ProviderModel)],
        cx: &mut Context<Self>,
    ) {
        let Some((kind, model)) = models.get(self.model_picker_highlight.unwrap_or(0)) else {
            return;
        };
        let (kind, model_id) = (*kind, model.id.clone());
        self.choose_model(kind, model_id, cx);
    }

    pub(super) fn render_model_traits_control(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = Theme::current(cx);
        let session = self.selected_session()?;
        let model = self.model_metadata_for_session(session)?;
        if model.reasoning_efforts.is_empty()
            && model.service_tiers.is_empty()
            && model.context_windows.is_empty()
        {
            return None;
        }

        let cursor_suffix = (session.provider == ProviderKind::Cursor)
            .then(|| self.model_for_session(session))
            .flatten()
            .and_then(|requested| {
                self.provider_probe(session.provider).and_then(|probe| {
                    launcher_protocol::model_catalog::cursor_catalog_model(&probe.models, requested)
                })
            })
            .map(|matched| matched.suffix)
            .unwrap_or_default();
        let suffix_effort = launcher_protocol::model_catalog::cursor_suffix_reasoning_effort(
            &cursor_suffix,
            &model.reasoning_efforts,
        );
        let suffix_tier = launcher_protocol::model_catalog::cursor_suffix_service_tier(
            &cursor_suffix,
            &model.service_tiers,
        );

        let selected_effort = session
            .reasoning_effort
            .as_deref()
            .filter(|selected| {
                model
                    .reasoning_efforts
                    .iter()
                    .any(|option| option.id == *selected)
            })
            .or(suffix_effort.as_deref())
            .or(model.default_reasoning_effort.as_deref())
            .or_else(|| {
                model
                    .reasoning_efforts
                    .first()
                    .map(|option| option.id.as_str())
            })
            .map(str::to_owned);
        let effort_label = selected_effort.as_deref().and_then(|selected| {
            model
                .reasoning_efforts
                .iter()
                .find(|option| option.id == selected)
                .map(|option| option.label.clone())
        });

        let selected_tier = session
            .service_tier
            .as_deref()
            .filter(|selected| {
                *selected == "default"
                    || model
                        .service_tiers
                        .iter()
                        .any(|option| option.id == *selected)
            })
            .or(suffix_tier.as_deref())
            .or(model.default_service_tier.as_deref())
            .unwrap_or("default")
            .to_owned();
        let tier_label = if selected_tier == "default" {
            tr!("models.standard")
        } else {
            model
                .service_tiers
                .iter()
                .find(|option| option.id == selected_tier)
                .map(|option| option.label.clone())
                .unwrap_or_else(|| selected_tier.clone())
        };
        let selected_window = session
            .context_window
            .as_deref()
            .filter(|selected| {
                model
                    .context_windows
                    .iter()
                    .any(|option| option.id == *selected)
            })
            .or(model.default_context_window.as_deref())
            .or_else(|| {
                model
                    .context_windows
                    .first()
                    .map(|option| option.id.as_str())
            })
            .map(str::to_owned);
        // A non-default window changes what the session costs and how much it
        // can hold, so it reads on the chip rather than only inside the menu.
        let window_label = selected_window
            .as_deref()
            .filter(|selected| model.default_context_window.as_deref() != Some(selected))
            .and_then(|selected| {
                model
                    .context_windows
                    .iter()
                    .find(|option| option.id == selected)
                    .map(|option| option.label.clone())
            });

        let fast = selected_tier == "fast" || tier_label.eq_ignore_ascii_case("fast");
        let trigger_label = match (
            effort_label.unwrap_or_else(|| tier_label.clone()),
            window_label,
        ) {
            (label, Some(window)) => format!("{label} · {window}"),
            (label, None) => label,
        };
        let reasoning_efforts = model.reasoning_efforts.clone();
        let default_effort = model.default_reasoning_effort.clone();
        let service_tiers = model.service_tiers.clone();
        let context_windows = model.context_windows.clone();
        let default_window = model.default_context_window.clone();
        let default_tier = model
            .default_service_tier
            .clone()
            .unwrap_or_else(|| "default".to_owned());
        let weak = cx.entity().downgrade();
        let handle = self.menu_handle("model-traits", cx);
        Some(dropdown_menu(
            MenuChip::new("model-traits")
                .when(fast, |trigger| {
                    trigger.icon("icons/zap.svg", theme.text_secondary)
                })
                .label(trigger_label)
                .caret(false)
                .selected(handle.is_open()),
            "model-traits-menu",
            &handle,
            MenuAlign::AboveLeft,
            move |_| {
                let mut items = Vec::new();
                if !reasoning_efforts.is_empty() {
                    items.push(MenuItem::Header(tr!("models.reasoning").into()));
                    for option in reasoning_efforts.clone() {
                        let weak = weak.clone();
                        let effort = option.id;
                        let is_default = default_effort.as_deref() == Some(effort.as_str());
                        let selected = selected_effort.as_deref() == Some(effort.as_str());
                        items.push(
                            traits_choice(theme, option.label, is_default, selected).on_click(
                                move |_, cx| {
                                    let _ = weak.update(cx, |this, cx| {
                                        this.set_reasoning_effort(effort.clone(), cx);
                                    });
                                },
                            ),
                        );
                    }
                }
                if !service_tiers.is_empty() {
                    if !reasoning_efforts.is_empty() {
                        items.push(MenuItem::Separator);
                    }
                    items.push(MenuItem::Header(tr!("models.service_tier").into()));
                    let weak_standard = weak.clone();
                    items.push(
                        traits_choice(
                            theme,
                            tr!("models.standard"),
                            default_tier == "default",
                            selected_tier == "default",
                        )
                        .on_click(move |_, cx| {
                            let _ = weak_standard.update(cx, |this, cx| {
                                this.set_service_tier("default".to_owned(), cx);
                            });
                        }),
                    );
                    for option in service_tiers.clone() {
                        let weak = weak.clone();
                        let tier = option.id;
                        let is_default = default_tier == tier;
                        let selected = selected_tier == tier;
                        items.push(
                            traits_choice(theme, option.label, is_default, selected).on_click(
                                move |_, cx| {
                                    let _ = weak.update(cx, |this, cx| {
                                        this.set_service_tier(tier.clone(), cx);
                                    });
                                },
                            ),
                        );
                    }
                }
                if !context_windows.is_empty() {
                    if !reasoning_efforts.is_empty() || !service_tiers.is_empty() {
                        items.push(MenuItem::Separator);
                    }
                    items.push(MenuItem::Header(tr!("models.context_window").into()));
                    for option in context_windows.clone() {
                        let weak = weak.clone();
                        let window = option.id;
                        let is_default = default_window.as_deref() == Some(window.as_str());
                        let selected = selected_window.as_deref() == Some(window.as_str());
                        items.push(
                            traits_choice(theme, option.label, is_default, selected).on_click(
                                move |_, cx| {
                                    let _ = weak.update(cx, |this, cx| {
                                        this.set_context_window(window.clone(), cx);
                                    });
                                },
                            ),
                        );
                    }
                }
                items
            },
        ))
    }

    pub(super) fn render_access_control(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let selected_mode = self
            .selected_session()
            .map(|session| {
                self.runtimes
                    .get(&session.id)
                    .and_then(|r| r.effective_access)
                    .filter(|(requested, _)| *requested == session.runtime_mode)
                    .map_or(session.runtime_mode, |(_, effective)| effective)
            })
            .unwrap_or_default();
        let weak = cx.entity().downgrade();
        let modes = self
            .selected_session()
            .map(|s| s.provider.access_modes())
            .unwrap_or(&[]);
        let handle = self.menu_handle("runtime-mode", cx);
        dropdown_menu(
            MenuChip::new("runtime-mode")
                .icon(selected_mode.icon(), theme.text_tertiary)
                .label(selected_mode.label())
                .caret(false)
                .selected(handle.is_open()),
            "runtime-mode-menu",
            &handle,
            MenuAlign::AboveLeft,
            move |_| {
                modes
                    .iter()
                    .copied()
                    .map(|option| {
                        let weak = weak.clone();
                        let selected = option == selected_mode;
                        MenuItem::custom(move |_, _| {
                            div()
                                .w(px(288.0))
                                .py(px(4.0))
                                .flex()
                                .items_center()
                                .gap(px(10.0))
                                .child(icon(option.icon(), 14.0, theme.text_tertiary))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .w_full()
                                                .truncate()
                                                .text_size(tokens::font::subhead())
                                                .font_weight(if selected {
                                                    FontWeight::SEMIBOLD
                                                } else {
                                                    FontWeight::MEDIUM
                                                })
                                                .text_color(theme.text)
                                                .child(option.label()),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .mt(px(2.0))
                                                .text_size(tokens::font::subhead())
                                                .line_height(sp(14.0))
                                                .whitespace_normal()
                                                .text_color(theme.text_tertiary)
                                                .child(option.description()),
                                        ),
                                )
                                .when(selected, |element| {
                                    element.child(icon(
                                        "icons/check.svg",
                                        11.0,
                                        theme.text_tertiary,
                                    ))
                                })
                                .into_any_element()
                        })
                        .on_click(move |_, cx| {
                            let _ = weak.update(cx, |this, cx| this.set_runtime_mode(option, cx));
                        })
                    })
                    .collect()
            },
        )
    }

    pub(super) fn render_agent_preset_control(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self
            .selected_session()
            .filter(|session| session.provider == ProviderKind::DeepSeek)?;
        if session.has_started() || session.is_busy() {
            return None;
        }
        let presets = self
            .provider_probe(ProviderKind::DeepSeek)
            .map(|probe| probe.agent_presets.clone())
            .unwrap_or_default();
        if presets.is_empty() {
            return None;
        }
        let selected_id = self.agent_preset_for_session(session)?;
        let selected_label = self.agent_preset_label_for_session(session)?;
        let theme = Theme::current(cx);
        let weak = cx.entity().downgrade();
        let refresh_weak = weak.clone();
        let handle = self.menu_handle_with("agent-preset", cx, move |open, _, cx| {
            if open {
                let _ = refresh_weak.update(cx, |this, _| {
                    this.refresh_provider_model_discovery(ProviderKind::DeepSeek);
                });
            }
        });
        let trigger = MenuChip::new("agent-preset")
            .icon("icons/bot.svg", theme.text_tertiary)
            .label(selected_label)
            .caret(false)
            .selected(handle.is_open());

        Some(dropdown_menu(
            trigger,
            "agent-preset-menu",
            &handle,
            MenuAlign::AboveLeft,
            move |_| {
                presets
                    .clone()
                    .into_iter()
                    .map(|preset| {
                        let weak = weak.clone();
                        let preset_id = preset.id.clone();
                        let selected = preset_id == selected_id;
                        let name = if preset.is_custom {
                            format!("{} · {}", preset.display_name(), tr!("agent_preset.custom"))
                        } else {
                            preset.display_name()
                        };
                        let description = preset
                            .display_description()
                            .unwrap_or_else(|| tr!("agent_preset.no_description"))
                            // GPUI wraps at Unicode line-break opportunities,
                            // but an underscored tool name is otherwise one
                            // indivisible word. The zero-width spaces preserve
                            // its visible spelling while allowing the menu to
                            // keep it inside the card.
                            .replace('_', "_\u{200b}");
                        MenuItem::custom(move |_, _| {
                            div()
                                .w(px(340.0))
                                .py(px(5.0))
                                .overflow_hidden()
                                .flex()
                                .items_center()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .w_full()
                                                .truncate()
                                                .text_size(tokens::font::subhead())
                                                .font_weight(if selected {
                                                    FontWeight::SEMIBOLD
                                                } else {
                                                    FontWeight::MEDIUM
                                                })
                                                .text_color(theme.text)
                                                .child(name.clone()),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .mt(px(2.0))
                                                .text_size(tokens::font::subhead())
                                                .line_height(sp(14.0))
                                                .whitespace_normal()
                                                .overflow_hidden()
                                                .text_color(theme.text_tertiary)
                                                .child(description.clone()),
                                        ),
                                )
                                .when(selected, |element| {
                                    element.child(icon(
                                        "icons/check.svg",
                                        11.0,
                                        theme.text_tertiary,
                                    ))
                                })
                                .into_any_element()
                        })
                        .on_click(move |_, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                this.set_agent_preset(preset_id.clone(), cx);
                            });
                        })
                    })
                    .collect()
            },
        ))
    }

    /// The thread-goal chip: present only while the provider reports a goal,
    /// it pairs a target icon with the status phrase (and budget consumption)
    /// and opens the goal dialog. `/goal` is the keyboard route to the same
    /// surface.
    pub(super) fn render_goal_control(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.selected_session()?;
        let goal = session.thread_goal.as_ref()?;
        let session_id = session.id;
        let theme = Theme::current(cx);
        let color = super::goal_dialog::goal_status_color(goal.status, &theme);
        // Elapsed pursuit time accrues only while a turn actually runs,
        // matching how the provider accounts it.
        let live_elapsed_seconds = (goal.status == crate::model::ThreadGoalStatus::Active
            && session.is_busy())
        .then(|| self.goal_observed_at.get(&session_id))
        .flatten()
        .map_or(0, |observed| observed.elapsed().as_secs() as i64);
        let label = super::goal_dialog::goal_chip_label(goal, live_elapsed_seconds);
        let objective = goal.objective.clone();
        let weak = cx.entity().downgrade();
        Some(
            div()
                .id("composer-goal")
                .h(tokens::size::control_md())
                .px(px(6.0))
                .rounded(tokens::radius::sm())
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .text_size(tokens::font::subhead())
                .line_height(tokens::font::subhead_line())
                .text_color(color)
                .child(icon("icons/target.svg", 10.5, color))
                .child(div().max_w(px(220.0)).truncate().child(label))
                .hover(|element| element.bg(theme.overlay))
                .tooltip(Tooltip::text(objective))
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.request_goal_dialog(session_id, None, false, cx);
                    });
                })
                .into_any_element(),
        )
    }

    /// Stage files dropped onto the composer as attachment chips. The mention
    /// each chip will submit takes the autocomplete's form: relative to the
    /// project root when the file is inside it, absolute otherwise,
    /// directories with a trailing slash.
    pub(super) fn stage_dropped_files(
        &mut self,
        paths: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.stage_attachment_paths(paths.paths(), cx) {
            return;
        }
        let focus = self.composer.read(cx).focus();
        window.focus(&focus, cx);
    }

    fn stage_attachment_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) -> bool {
        if paths.is_empty() {
            return false;
        }
        let paths = paths.to_vec();
        let daemon = self.daemon.clone();
        let draft_owner = self.selected_composer_draft_key();
        cx.spawn(async move |launcher, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut stored = Vec::with_capacity(paths.len());
                    for source_path in paths {
                        let (name, upload, image_bytes) =
                            attachment_upload_from_path(&source_path)?;
                        let is_image = image_bytes.is_some();
                        let preview_image = image_bytes.and_then(|bytes| {
                            image_preview::image_format_for_name(&name)
                                .map(|format| Arc::new(gpui::Image::from_bytes(format, bytes)))
                        });
                        let response = daemon.client().request(
                            Uuid::nil(),
                            Uuid::nil(),
                            launcher_client::Command::ImportAttachment { name, upload },
                        )?;
                        let launcher_client::ResponsePayload::AttachmentStored { attachment } =
                            response
                        else {
                            anyhow::bail!("the daemon returned an invalid attachment response");
                        };
                        stored.push((attachment, preview_image, is_image));
                    }
                    Ok::<_, anyhow::Error>(stored)
                })
                .await;
            let _ = launcher.update(cx, |launcher, cx| match result {
                Ok(stored) => {
                    if launcher.selected_composer_draft_key() != draft_owner {
                        return;
                    }
                    let mut changed = false;
                    for (attachment, preview_image, is_image) in stored {
                        changed |= launcher.stage_daemon_attachment(
                            attachment.path,
                            attachment.name,
                            attachment.is_dir,
                            is_image,
                            attachment.reference,
                            preview_image,
                        );
                    }
                    if changed {
                        launcher.schedule_composer_draft_save(cx);
                        cx.notify();
                    }
                }
                Err(error) => {
                    let mut event = launcher_diagnostics::Event::new("attachment.import_failed");
                    event.classify_error_only(error.root_cause());
                    event.error();
                    launcher.show_toast(error.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
        true
    }

    fn stage_daemon_attachment(
        &mut self,
        path: PathBuf,
        name: String,
        is_dir: bool,
        is_image: bool,
        reference: String,
        client_preview_image: Option<Arc<gpui::Image>>,
    ) -> bool {
        if self.composer_attachments.iter().any(|attachment| {
            attachment.path == path
                || attachment.blob_reference.as_deref() == Some(reference.as_str())
        }) {
            return false;
        }
        let mut mention = path.display().to_string();
        if is_dir && !mention.ends_with('/') {
            mention.push('/');
        }
        self.composer_attachments.push(ComposerAttachment {
            path,
            client_preview_image,
            mention,
            name: SharedString::from(name),
            is_dir,
            is_image,
            blob_reference: Some(reference),
        });
        true
    }

    /// Stage the clipboard's primary image/file representation. On-disk paths
    /// reuse drop handling immediately; raw image bytes are copied into Launcher's
    /// durable blob store on the background executor before their chip appears.
    pub(super) fn stage_pasted_attachments(
        &mut self,
        entries: Vec<ClipboardEntry>,
        cx: &mut Context<Self>,
    ) {
        let mut paths = Vec::new();
        let mut images = Vec::new();
        for entry in entries {
            match entry {
                ClipboardEntry::Image(image) if !image.bytes.is_empty() => images.push(image),
                ClipboardEntry::ExternalPaths(external) => {
                    paths.extend(external.paths().iter().cloned())
                }
                ClipboardEntry::String(_) | ClipboardEntry::Image(_) => {}
            }
        }
        self.stage_attachment_paths(&paths, cx);
        if images.is_empty() {
            return;
        }

        let daemon = self.daemon.clone();
        let draft_owner = self.selected_composer_draft_key();
        cx.spawn(async move |launcher, cx| {
            let stored = cx
                .background_executor()
                .spawn(async move {
                    let image_count = images.len();
                    images
                        .into_iter()
                        .enumerate()
                        .map(|(index, image)| {
                            let preview_image = Arc::new(image);
                            let bytes = preview_image.bytes.clone();
                            let response = daemon
                                .client()
                                .request(
                                    Uuid::nil(),
                                    Uuid::nil(),
                                    launcher_client::Command::StoreBlob {
                                        mime_type: preview_image.format.mime_type().to_owned(),
                                        bytes,
                                    },
                                )
                                .map_err(|error| error.to_string())?;
                            let launcher_client::ResponsePayload::BlobStored { reference, path } =
                                response
                            else {
                                return Err("the daemon returned an invalid blob response".into());
                            };
                            let extension = path
                                .extension()
                                .and_then(|extension| extension.to_str())
                                .unwrap_or("png");
                            let name = if image_count == 1 {
                                format!("image.{extension}")
                            } else {
                                format!("image-{}.{extension}", index + 1)
                            };
                            Ok::<_, String>((path, name, reference, preview_image))
                        })
                        .collect::<Result<Vec<_>, _>>()
                })
                .await;
            let _ = launcher.update(cx, |launcher, cx| match stored {
                Ok(stored) => {
                    if launcher.selected_composer_draft_key() != draft_owner {
                        return;
                    }
                    let mut staged = false;
                    for (path, name, reference, preview_image) in stored {
                        staged |= launcher.stage_daemon_attachment(
                            path,
                            name,
                            false,
                            true,
                            reference,
                            Some(preview_image),
                        );
                    }
                    if staged {
                        launcher.schedule_composer_draft_save(cx);
                        cx.notify();
                    }
                }
                Err(error) => {
                    let mut event = launcher_diagnostics::Event::new("attachment.paste_failed");
                    event.classify_only(&error);
                    event.error();
                    launcher.show_toast(tr!("errors.store_pasted_image", error = error));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The text and attachment presentation accepted from the composer. The
    /// stored prompt keeps its `@` mentions and visible command syntax, while
    /// sent-message UI uses `display_content` and retained attachment metadata.
    pub(super) fn submission_with_attachments(
        &mut self,
        prompt: &str,
        cx: &mut Context<Self>,
    ) -> Option<ComposerSubmission> {
        let session = self.selected_session()?;
        if self.response_fork_preparations.contains_key(&session.id) {
            return None;
        }
        if self.execute_local_composer_command(prompt, false, cx) {
            return None;
        }
        // Nothing installed or switched on can run this. Refuse before the
        // draft is consumed, so the text and its attachments survive until a
        // provider is available — every send route lands here, so `enter`,
        // the button, and steering are all covered by this one check.
        if self.model_picker_has_no_providers() {
            return None;
        }
        for attachment in &self.composer_attachments {
            if let (Some(reference), Some(image)) = (
                attachment.blob_reference.as_ref(),
                attachment.client_preview_image.as_ref(),
            ) {
                self.remote_images
                    .borrow_mut()
                    .insert(reference.clone(), RemoteImageState::Ready(image.clone()));
            }
        }
        let attachments = self
            .composer_attachments
            .drain(..)
            .map(MessageAttachment::from)
            .collect::<Vec<_>>();
        let mentions = attachments
            .iter()
            .map(|attachment| attachment.mention.clone())
            .collect::<Vec<_>>();
        let submission = merged_submission(prompt, &mentions)?;
        let display_content = (!attachments.is_empty()).then(|| prompt.trim().to_owned());
        self.composer.update(cx, |input, cx| input.clear(cx));
        self.discard_current_composer_draft(cx);
        Some(ComposerSubmission {
            queued_message_id: None,
            prompt: submission,
            display_content,
            attachments,
        })
    }

    pub(super) fn execute_local_composer_command(
        &mut self,
        prompt: &str,
        from_autocomplete: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        self.execute_resume_composer_command(prompt, cx)
            || self.execute_fast_mode_toggle(prompt, cx)
            || self.execute_goal_composer_command(prompt, from_autocomplete, cx)
            || self.execute_launcher_slash_command(prompt, from_autocomplete, cx)
    }

    pub(super) fn drain_pending_window_command(
        &mut self,
        command: PendingWindowCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page.is_some() {
            return;
        }
        match command {
            PendingWindowCommand::OpenCommitDialog(expected_session) => {
                if self.state.selected_session != expected_session {
                    return;
                }
                if self.commit_operation.is_some() {
                    self.show_warning_toast(tr!("commands.commit_in_progress"));
                    cx.notify();
                    return;
                }
                self.open_commit_dialog(window, cx);
            }
            PendingWindowCommand::OpenBranchPicker(expected_session) => {
                if self.state.selected_session != expected_session {
                    return;
                }
                let workspace_path = self.selected_session().and_then(|session| {
                    (!session.is_busy()
                        && !self.promptless_runtime_starts.contains(&session.id)
                        && self
                            .selected_project()
                            .is_some_and(|project| !project.is_projectless()))
                    .then(|| {
                        self.workspace_path_for_session(session)
                            .map(std::path::Path::to_path_buf)
                    })
                    .flatten()
                });
                let branch_picker_available = workspace_path
                    .as_deref()
                    .filter(|path| !self.repository_busy(path))
                    .and_then(|path| self.branch_snapshot_for_workspace(path, cx))
                    .is_some();
                let menus = self.menus.borrow();
                let handle = branch_picker_available
                    .then(|| menus.get(BRANCH_PICKER_MENU_ID).cloned())
                    .flatten()
                    .filter(|handle| handle.has_trigger_bounds());
                let Some(handle) = handle else {
                    drop(menus);
                    self.show_warning_toast(tr!("commands.branch_unavailable"));
                    cx.notify();
                    return;
                };
                let other_open: Vec<_> = menus
                    .iter()
                    .filter(|(id, other)| id.as_ref() != BRANCH_PICKER_MENU_ID && other.is_open())
                    .map(|(_, other)| other.clone())
                    .collect();
                drop(menus);
                window.defer(cx, move |window, cx| {
                    for menu in other_open {
                        menu.close(window, cx);
                    }
                    let _ =
                        crate::ui::menu::open_popover(&handle, MenuAlign::AboveLeft, window, cx);
                });
            }
        }
    }

    fn emit_slash_command_event(&self, operation: &'static str, failed: bool) {
        let session_id = self.state.selected_session.unwrap_or_else(Uuid::nil);
        let mut event = launcher_diagnostics::Event::scoped(
            if failed {
                "slash_command.failed"
            } else {
                "slash_command.executed"
            },
            session_id,
            Uuid::nil(),
        );
        event.provider = Some(self.active_composer_provider().id());
        event.operation = Some(operation);
        if failed {
            event.error();
        } else {
            event.emit();
        }
    }

    pub(super) fn rename_session(&mut self, session_id: Uuid, title: &str) -> bool {
        let title = title.trim();
        if title.is_empty() {
            return false;
        }
        let changed = self
            .state
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .is_some_and(|session| session.title != title);
        if !changed {
            return false;
        }
        if self
            .state
            .session_mut(session_id)
            .is_some_and(|session| session.set_title(title))
        {
            if let Some(runtime) = self.runtimes.get(&session_id) {
                runtime.driver.rename(title.to_owned());
            }
            self.save();
            return true;
        }
        false
    }

    fn execute_resume_composer_command(&mut self, prompt: &str, cx: &mut Context<Self>) -> bool {
        if !crate::composer_complete::is_resume_submission(prompt) {
            return false;
        }
        self.composer.update(cx, |input, cx| input.clear(cx));
        self.emit_slash_command_event("resume", false);
        // Submission notifications already hold this entity mutably. Dispatch
        // after that effect returns so the window action can safely re-enter
        // Launcher and move focus into the Resume picker.
        cx.defer(|cx| cx.dispatch_action(&OpenResumePicker));
        true
    }

    /// Bridge Codex's native `/goal` command without starting a turn. Reads run
    /// against the session's cached goal; mutations go to the app-server and
    /// echo back as `GoalUpdated` events.
    fn execute_goal_composer_command(
        &mut self,
        prompt: &str,
        from_autocomplete: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::composer_complete::GoalCommand;
        use crate::model::{GoalOperation, ThreadGoalStatus};
        if from_autocomplete {
            return false;
        }
        let Some((session_id, command, current_goal)) =
            self.selected_session().and_then(|session| {
                let command = crate::composer_complete::parse_goal_submission(
                    session.provider,
                    prompt,
                    &self.slash_command_index,
                )?;
                Some((session.id, command, session.thread_goal.clone()))
            })
        else {
            return false;
        };
        match command {
            GoalCommand::Show | GoalCommand::Edit => {
                self.request_goal_dialog(session_id, None, false, cx);
            }
            GoalCommand::Pause => {
                self.dispatch_goal_operation(
                    session_id,
                    GoalOperation::Set {
                        objective: None,
                        status: Some(ThreadGoalStatus::Paused),
                        replace: false,
                    },
                    cx,
                );
            }
            GoalCommand::Resume => {
                self.dispatch_goal_operation(
                    session_id,
                    GoalOperation::Set {
                        objective: None,
                        status: Some(ThreadGoalStatus::Active),
                        replace: false,
                    },
                    cx,
                );
            }
            GoalCommand::Clear => {
                self.dispatch_goal_operation(session_id, GoalOperation::Clear, cx);
            }
            GoalCommand::Set(objective) => match &current_goal {
                // Replacing unfinished work needs a look at what it replaces;
                // the dialog carries the confirmation.
                Some(goal) if !goal.status.is_terminal() => {
                    self.request_goal_dialog(session_id, Some(objective), true, cx);
                }
                Some(_) | None => {
                    self.dispatch_goal_operation(
                        session_id,
                        GoalOperation::Set {
                            objective: Some(objective),
                            status: Some(ThreadGoalStatus::Active),
                            replace: current_goal.is_some(),
                        },
                        cx,
                    );
                }
            },
        }
        self.emit_slash_command_event("goal", false);
        self.composer.update(cx, |input, cx| input.clear(cx));
        cx.notify();
        true
    }

    fn execute_fast_mode_toggle(&mut self, prompt: &str, cx: &mut Context<Self>) -> bool {
        let Some(matched) = self.selected_session().map(|session| {
            crate::composer_complete::is_fast_mode_toggle_submission(
                session.provider,
                prompt,
                &self.slash_command_index,
            )
        }) else {
            return false;
        };
        if !matched {
            return false;
        }
        let next_tier = self.selected_session().and_then(|session| {
            let model = self.model_metadata_for_session(session)?;
            crate::composer_complete::toggled_fast_service_tier(
                session.service_tier.as_deref(),
                &model.service_tiers,
            )
        });
        // Clearing emits an Edited event. Apply the tier afterward so any
        // draft refresh caused by that event cannot repaint the old choice.
        self.composer.update(cx, |input, cx| input.clear(cx));
        let Some(next_tier) = next_tier else {
            self.emit_slash_command_event("fast", true);
            self.show_warning_toast(tr!("commands.fast_unavailable"));
            cx.notify();
            return true;
        };
        let enabled = next_tier != "default";
        self.set_service_tier(next_tier, cx);
        self.emit_slash_command_event("fast", false);
        self.show_success_toast(tr!(if enabled {
            "commands.fast_enabled"
        } else {
            "commands.fast_disabled"
        }));
        cx.notify();
        true
    }

    pub(super) fn git_commands(&self) -> GitCommands {
        GitCommands {
            branch: self.workspace_has_checkout(),
            commit: self.can_commit_workspace(),
            diff: self.can_review_workspace(),
        }
    }

    fn execute_launcher_slash_command(
        &mut self,
        prompt: &str,
        from_autocomplete: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::composer_complete::LauncherSlashCommand;
        let Some(command) = crate::composer_complete::parse_launcher_slash_command(
            prompt,
            &self.slash_command_index,
            from_autocomplete,
        ) else {
            return false;
        };
        let git_command = match command {
            LauncherSlashCommand::Branch => Some("branch"),
            LauncherSlashCommand::Commit => Some("commit"),
            LauncherSlashCommand::Diff => Some("diff"),
            _ => None,
        };
        if let Some(name) = git_command
            && !self.git_commands().available(name)
        {
            // Keep a typed command in the editor. It must not accidentally
            // become provider input while checkout discovery is pending.
            self.emit_slash_command_event(name, true);
            self.show_warning_toast(tr!("commands.git_unavailable"));
            cx.notify();
            return true;
        }
        self.composer.update(cx, |input, cx| input.clear(cx));
        match command {
            LauncherSlashCommand::New | LauncherSlashCommand::Clear => {
                self.emit_slash_command_event("new", false);
                cx.defer(|cx| cx.dispatch_action(&NewSession));
            }
            LauncherSlashCommand::Model => {
                self.emit_slash_command_event("model", false);
                cx.defer(|cx| cx.dispatch_action(&ToggleModelPicker));
            }
            LauncherSlashCommand::Mode(arg) => {
                let Some((current, modes)) = self
                    .selected_session()
                    .map(|session| (session.runtime_mode, session.provider.access_modes()))
                else {
                    self.emit_slash_command_event("mode", true);
                    self.show_warning_toast(tr!("commands.no_active_session"));
                    cx.notify();
                    return true;
                };
                let target = match arg.as_deref() {
                    None => {
                        let index = modes.iter().position(|mode| *mode == current).unwrap_or(0);
                        modes[(index + 1) % modes.len()]
                    }
                    Some(raw) => match parse_runtime_mode_arg(raw) {
                        Some(mode) => mode,
                        None => {
                            self.emit_slash_command_event("mode", true);
                            self.show_warning_toast(tr!("commands.invalid_mode", value = raw));
                            cx.notify();
                            return true;
                        }
                    },
                };
                if !modes.contains(&target) {
                    self.emit_slash_command_event("mode", true);
                    self.show_warning_toast(tr!("commands.invalid_mode", value = target.label()));
                    cx.notify();
                    return true;
                }
                self.set_runtime_mode(target, cx);
                self.emit_slash_command_event("mode", false);
                self.show_success_toast(tr!("commands.mode_switched", mode = target.label()));
                cx.notify();
            }
            LauncherSlashCommand::Effort(arg) => {
                let Some((efforts, current)) = self.selected_session().and_then(|session| {
                    let model = self.model_metadata_for_session(session)?;
                    let current = session
                        .reasoning_effort
                        .clone()
                        .or_else(|| model.default_reasoning_effort.clone());
                    Some((model.reasoning_efforts.clone(), current))
                }) else {
                    self.emit_slash_command_event("effort", true);
                    self.show_warning_toast(tr!("commands.effort_unavailable"));
                    cx.notify();
                    return true;
                };
                if efforts.is_empty() {
                    self.emit_slash_command_event("effort", true);
                    self.show_warning_toast(tr!("commands.effort_unavailable"));
                    cx.notify();
                    return true;
                }
                let chosen = match arg.as_deref() {
                    None => {
                        let next_index = current
                            .as_deref()
                            .and_then(|id| efforts.iter().position(|opt| opt.id == id))
                            .map_or(0, |index| (index + 1) % efforts.len());
                        efforts[next_index].clone()
                    }
                    Some(raw) => match match_reasoning_effort_arg(&efforts, raw) {
                        Some(option) => option.clone(),
                        None => {
                            let valid = efforts
                                .iter()
                                .map(|opt| opt.id.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            self.emit_slash_command_event("effort", true);
                            self.show_warning_toast(tr!(
                                "commands.invalid_effort",
                                value = raw,
                                options = valid
                            ));
                            cx.notify();
                            return true;
                        }
                    },
                };
                self.set_reasoning_effort(chosen.id.clone(), cx);
                self.emit_slash_command_event("effort", false);
                self.show_success_toast(tr!("commands.effort_switched", effort = chosen.label));
                cx.notify();
            }
            LauncherSlashCommand::Fork => {
                let target = self.selected_session().and_then(|session| {
                    session
                        .turns
                        .iter()
                        .rev()
                        .find(|turn| turn.provider_turn_started)
                        .map(|turn| (session.id, turn.turn_count))
                });
                if let Some((session_id, turn_count)) = target {
                    self.emit_slash_command_event("fork", false);
                    self.fork_session_from_response(session_id, turn_count, cx);
                } else {
                    self.emit_slash_command_event("fork", true);
                    self.show_warning_toast(tr!("commands.nothing_to_fork"));
                    cx.notify();
                }
            }
            LauncherSlashCommand::Rename(title) => {
                let title = title.trim();
                if title.is_empty() {
                    self.emit_slash_command_event("rename", true);
                    self.show_warning_toast(tr!("commands.rename_usage"));
                    cx.notify();
                    return true;
                }
                let Some(session_id) = self.state.selected_session else {
                    self.emit_slash_command_event("rename", true);
                    self.show_warning_toast(tr!("commands.no_active_session"));
                    cx.notify();
                    return true;
                };
                if self.rename_session(session_id, title) {
                    self.emit_slash_command_event("rename", false);
                    self.show_success_toast(tr!("commands.renamed", title = title));
                } else {
                    self.emit_slash_command_event("rename", true);
                    self.show_default_toast(tr!("commands.rename_unchanged"));
                }
                cx.notify();
            }
            LauncherSlashCommand::Diff => {
                self.emit_slash_command_event("diff", false);
                self.open_right_panel_surface(RightPanelSurface::Diff, cx);
            }
            LauncherSlashCommand::Files => {
                self.emit_slash_command_event("files", false);
                self.open_right_panel_surface(RightPanelSurface::Files, cx);
            }
            LauncherSlashCommand::Terminal => {
                self.emit_slash_command_event("terminal", false);
                self.open_or_focus_right_panel_terminal(cx);
            }
            LauncherSlashCommand::Commit => {
                self.emit_slash_command_event("commit", false);
                self.pending_window_command = Some(PendingWindowCommand::OpenCommitDialog(
                    self.state.selected_session,
                ));
                cx.notify();
            }
            LauncherSlashCommand::Branch => {
                self.emit_slash_command_event("branch", false);
                self.pending_window_command = Some(PendingWindowCommand::OpenBranchPicker(
                    self.state.selected_session,
                ));
                cx.notify();
            }
            LauncherSlashCommand::Usage => {
                self.emit_slash_command_event("usage", false);
                let provider = self.active_composer_provider();
                if provider.supports_usage_history() {
                    self.open_provider_section(provider, provider_page::ProviderSection::Usage, cx);
                } else {
                    self.open_page(AppPage::Usage, cx);
                }
            }
            LauncherSlashCommand::Quota => {
                self.emit_slash_command_event("quota", false);
                let provider = self.active_composer_provider();
                self.open_provider_section(provider, provider_page::ProviderSection::Quota, cx);
            }
            LauncherSlashCommand::Skills => {
                self.emit_slash_command_event("skills", false);
                let provider = self.active_composer_provider();
                self.open_provider_section(provider, provider_page::ProviderSection::Skills, cx);
            }
            LauncherSlashCommand::Mcp => {
                self.emit_slash_command_event("mcp", false);
                let provider = self.active_composer_provider();
                self.open_provider_section(provider, provider_page::ProviderSection::Mcp, cx);
            }
            LauncherSlashCommand::Settings => {
                self.emit_slash_command_event("settings", false);
                let provider = self.active_composer_provider();
                self.open_provider_section(provider, provider_page::ProviderSection::General, cx);
            }
        }
        true
    }

    pub(super) fn active_composer_provider(&self) -> ProviderKind {
        self.selected_session()
            .map(|session| session.provider)
            .unwrap_or(self.state.last_provider)
    }

    pub(super) fn restore_composer_submission(
        &mut self,
        submission: ComposerSubmission,
        cx: &mut Context<Self>,
    ) {
        self.composer_attachments = submission
            .attachments
            .into_iter()
            .map(ComposerAttachment::from)
            .collect();
        let content = submission.display_content.unwrap_or(submission.prompt);
        self.composer
            .update(cx, |input, cx| input.set_content(content, cx));
        self.schedule_composer_draft_save(cx);
        cx.notify();
    }

    /// The staged-attachment chips above the input: a thumbnail tile per
    /// image, a file-type icon and basename for everything else, each with a
    /// floating remove button — T3 Code's attachment row in graphite.
    fn render_composer_attachments(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let mut row = div()
            .px(px(14.0))
            .pt(px(2.0))
            .pb(px(8.0))
            .flex()
            .flex_wrap()
            .gap(px(8.0));
        for (index, attachment) in self.composer_attachments.iter().enumerate() {
            let menu = self.menu_handle(format!("composer-attachment-{index}-menu"), cx);
            let icon_path = if attachment.is_dir {
                "icons/folder.svg"
            } else {
                super::right_panel::file_icon_for_path(&attachment.mention)
            };
            let mut tile = div()
                .id(SharedString::from(format!("composer-attachment-{index}")))
                .relative()
                .w(px(64.0))
                .h(px(64.0))
                .rounded(tokens::radius::sm())
                .overflow_hidden()
                .border_1()
                .border_color(theme.border)
                .bg(theme.inset)
                .track_focus(menu.trigger_focus_handle())
                .tab_index(0)
                .focus_visible(|style| style.border_color(theme.accent))
                .tooltip(Tooltip::text(format!("@{}", attachment.mention)));
            let attachment_image = attachment.client_preview_image.clone().or_else(|| {
                attachment
                    .is_image
                    .then(|| {
                        attachment.blob_reference.as_deref().and_then(|reference| {
                            self.image_for_reference(
                                reference,
                                Some(&attachment.path),
                                Some(attachment.name.as_ref()),
                                cx,
                            )
                        })
                    })
                    .flatten()
            });
            let can_reveal = !self.daemon.is_remote();
            let tile_inner_radius = px(tokens::radius::concentric(tokens::radius::SM, 1.0));
            if attachment.is_image {
                if let Some(attachment_image) = attachment_image.as_ref() {
                    let preview_image = attachment_image.clone();
                    let preview_name = attachment.name.clone();
                    tile = tile.child(
                        div()
                            .id(SharedString::from(format!(
                                "composer-attachment-{index}-preview"
                            )))
                            .size_full()
                            .rounded(tile_inner_radius)
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_image_preview(
                                    preview_image.clone(),
                                    preview_name.clone(),
                                    window,
                                    cx,
                                );
                                cx.stop_propagation();
                            }))
                            .child(
                                img(attachment_image.clone())
                                    .size_full()
                                    .rounded(tile_inner_radius)
                                    .object_fit(ObjectFit::Cover),
                            ),
                    );
                } else {
                    tile = tile.child(
                        div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon("icons/file-types/image.svg", 16.0, theme.text_ghost)),
                    );
                }
            } else {
                tile = tile.child(
                    div()
                        .size_full()
                        .px(px(5.0))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(5.0))
                        .child(icon(icon_path, 16.0, theme.text_tertiary))
                        .child(
                            div().w_full().flex().justify_center().child(
                                div()
                                    .max_w_full()
                                    .truncate()
                                    .text_size(tokens::font::subhead())
                                    .text_color(theme.text_tertiary)
                                    .child(attachment.name.clone()),
                            ),
                        ),
                );
            }
            let key_menu = menu.clone();
            let key_image = attachment_image.clone();
            let key_name = attachment.name.clone();
            let is_image = attachment.is_image;
            tile = tile.on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                if is_image
                    && matches!(key, "enter" | "space")
                    && let Some(key_image) = key_image.as_ref()
                {
                    this.open_image_preview(key_image.clone(), key_name.clone(), window, cx);
                    cx.stop_propagation();
                } else if key == "f10" && event.keystroke.modifiers.shift {
                    key_menu.open_context_menu(window, cx);
                    cx.stop_propagation();
                }
            }));
            let tile = tile.child(
                div()
                    .id(SharedString::from(format!(
                        "composer-attachment-remove-{index}"
                    )))
                    .absolute()
                    .top(px(3.0))
                    .right(px(3.0))
                    .size(tokens::size::control_xs())
                    .tab_index(0)
                    .rounded(tokens::radius::xs())
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .bg(theme.canvas.opacity(0.84))
                    .focus_visible(|style| style.border_color(theme.accent))
                    .hover(|element| element.bg(theme.canvas.opacity(0.96)))
                    .active(|element| element.bg(theme.overlay_strong))
                    .child(icon("icons/x.svg", 9.0, theme.text_secondary))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if index < this.composer_attachments.len() {
                            this.composer_attachments.remove(index);
                            this.schedule_composer_draft_save(cx);
                            cx.notify();
                        }
                    }))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            if index < this.composer_attachments.len() {
                                this.composer_attachments.remove(index);
                                this.schedule_composer_draft_save(cx);
                                cx.notify();
                            }
                            cx.stop_propagation();
                        }
                    })),
            );
            let reveal_path = attachment.path.clone();
            row = row.child(context_menu(
                tile,
                SharedString::from(format!("composer-attachment-{index}-context-menu")),
                &menu,
                move |_| image_preview::attachment_menu_items(reveal_path.clone(), can_reveal),
            ));
        }
        row
    }

    /// The pending follow-up queue between the transcript and the composer: a
    /// single card tucked against the composer's top edge, one row per queued
    /// message. A row pulls its text back into the composer on click and
    /// carries steer/remove/more controls on the right.
    pub(super) fn render_queued_messages(&self, cx: &mut Context<Self>) -> Option<Div> {
        let session_id = self.state.selected_session?;
        let session = self.selected_session()?;
        let queue = &session.queued_messages;
        let mut previews = self.queued_previews.borrow_mut();
        if queue.is_empty() {
            previews.clear();
            return None;
        }
        if previews
            .iter()
            .map(|(id, _)| *id)
            .ne(queue.iter().map(|message| message.id))
        {
            *previews = queue
                .iter()
                .map(|message| (message.id, queued_message_preview(message)))
                .collect();
        }
        let theme = Theme::current(cx);
        let steerable = self.session_can_steer(session);
        let mut list = div().flex().flex_col().p(tokens::space::xs()).gap(px(2.0));
        for &(message_id, ref content) in previews.iter() {
            let steer_control = steerable.then(|| {
                button(
                    SharedString::from(format!("queued-message-steer-{message_id}")),
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    false,
                    &theme,
                )
                .child(icon(
                    "icons/corner-down-right.svg",
                    tokens::size::ICON_XS,
                    theme.text_secondary,
                ))
                .child(tr!("composer.steer"))
                .tooltip(Tooltip::text(tr!("composer.steer_current")))
                .on_activation(cx, move |this, _, cx| {
                    this.steer_queued_message(session_id, message_id, cx);
                })
            });
            let menu_handle = self.menu_handle(format!("queued-message-menu-{message_id}"), cx);
            let menu_open = menu_handle.is_open();
            let weak = cx.entity().downgrade();
            let more_control = dropdown_menu(
                icon_button(
                    SharedString::from(format!("queued-message-more-{message_id}")),
                    "icons/ellipsis.svg",
                    theme,
                )
                .when(menu_open, |element| element.bg(theme.overlay_strong)),
                SharedString::from(format!("queued-message-more-menu-{message_id}")),
                &menu_handle,
                MenuAlign::BelowRight,
                move |_| {
                    let edit_weak = weak.clone();
                    let remove_weak = weak.clone();
                    vec![
                        MenuItem::new(tr!("composer.edit_in_composer"), move |window, cx| {
                            let _ = edit_weak.update(cx, |this, cx| {
                                this.edit_queued_message(session_id, message_id, window, cx);
                            });
                        })
                        .icon("icons/pencil.svg"),
                        MenuItem::new(tr!("composer.remove_followup"), move |_, cx| {
                            let _ = remove_weak.update(cx, |this, cx| {
                                this.remove_queued_message(session_id, message_id, cx);
                            });
                        })
                        .icon("icons/trash.svg"),
                    ]
                },
            );
            list = list.child(
                div()
                    .id(SharedString::from(format!("queued-message-{message_id}")))
                    .h(px(30.0))
                    .pl(px(8.0))
                    .pr(px(4.0))
                    .rounded(px(tokens::radius::concentric(tokens::radius::LG, 5.0)))
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .cursor_pointer()
                    .tab_index(0)
                    .focus_visible(|style| style.border_color(theme.accent))
                    .hover(|element| element.bg(theme.overlay))
                    .tooltip(Tooltip::text(tr!("composer.edit_in_composer")))
                    .child(icon("icons/queue.svg", 12.0, theme.text_tertiary))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text)
                            .child(content.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(2.0))
                            .children(steer_control)
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "queued-message-remove-{message_id}"
                                    )))
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .rounded(tokens::radius::sm())
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .tab_index(0)
                                    .focus_visible(|style| {
                                        style.border_1().border_color(theme.accent)
                                    })
                                    .hover(|element| element.bg(theme.overlay_strong))
                                    .active(|element| element.opacity(0.8))
                                    .child(icon("icons/trash.svg", 12.0, theme.text_secondary))
                                    .tooltip(Tooltip::text(tr!("composer.remove_followup")))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.remove_queued_message(session_id, message_id, cx);
                                    }))
                                    .on_key_down(cx.listener(
                                        move |this, event: &KeyDownEvent, _, cx| {
                                            if matches!(
                                                event.keystroke.key.as_str(),
                                                "enter" | "space"
                                            ) {
                                                this.remove_queued_message(
                                                    session_id, message_id, cx,
                                                );
                                                cx.stop_propagation();
                                            }
                                        },
                                    )),
                            )
                            .child(more_control),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.edit_queued_message(session_id, message_id, window, cx);
                    }))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            this.edit_queued_message(session_id, message_id, window, cx);
                            cx.stop_propagation();
                        }
                    })),
            );
        }
        Some(
            div().flex_none().px(px(20.0)).child(
                div()
                    .w_full()
                    .max_w(px(CONTENT_MAX_WIDTH))
                    .mx_auto()
                    .px(px(14.0))
                    .child(
                        div()
                            .rounded_tl(tokens::radius::lg())
                            .rounded_tr(tokens::radius::lg())
                            .border_t_1()
                            .border_l_1()
                            .border_r_1()
                            .border_color(theme.border_strong)
                            .bg(theme.composer)
                            .overflow_hidden()
                            .child(list),
                    ),
            ),
        )
    }

    pub(super) fn render_composer(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let session = self.selected_session();
        let changed_instance = session.and_then(|session| {
            session.provider_cursor.as_ref()?;
            let old = session.provider_instance_id.as_deref()?;
            let current = self
                .provider_probe(session.provider)?
                .instance_id
                .as_deref()?;
            if old == current {
                return None;
            }
            Some((old.get(..8)?, current.get(..8)?))
        });
        let prompts_fp = sent_composer_prompts_fingerprint(session);
        if self.sent_prompts_fingerprint.get() != Some(prompts_fp) {
            self.sent_prompts_fingerprint.set(Some(prompts_fp));
            let sent_prompts = sent_composer_prompts(session);
            if self.composer.read(cx).sent_prompts(cx) != sent_prompts {
                let composer = self.composer.clone();
                cx.defer(move |cx| {
                    composer.update(cx, |input, cx| input.set_sent_prompts(sent_prompts, cx));
                });
            }
        }
        let preparing = session.is_some_and(|session| {
            self.submission_preparations.contains_key(&session.id)
                || self.response_fork_preparations.contains_key(&session.id)
        });
        let submit_action =
            composer_submit_action(session.map(|session| session.status), preparing);
        let escape_stop_armed = session.is_some_and(|session| {
            self.escape_stop_confirmation
                .is_armed_for(EscapeStopTarget::for_session(session), Instant::now())
        });
        let has_draft = !self.composer.read(cx).content(cx).trim().is_empty()
            || !self.composer_attachments.is_empty();
        // With no provider to run it, a draft has nowhere to go. The button
        // reads as unavailable and the submission path refuses too, so
        // `enter` cannot slip past a disabled control.
        let no_providers = self.model_picker_has_no_providers();
        let can_send = has_draft && !no_providers;
        let (autocomplete, autocomplete_actionable) =
            match self.render_composer_autocomplete(window, cx) {
                Some((element, actionable)) => (Some(element), actionable),
                None => (None, false),
            };
        let autocomplete_loading = autocomplete.is_some() && !autocomplete_actionable;
        // Files dragged in from the OS light the card up as a drop target and
        // stage as attachment chips. The wash arrives pre-blended because a
        // drag-over refinement replaces the card's fill rather than
        // compositing over it.
        let composer_focused = self.composer.read(cx).is_visually_focused(window, cx);
        let drop_wash = theme.composer.blend(theme.overlay_strong);
        let drop_ring = theme.accent.opacity(0.7);
        div().flex_none().px(tokens::space::xl()).child(
            div()
                .w_full()
                .max_w(px(CONTENT_MAX_WIDTH))
                .mx_auto()
                .rounded(tokens::radius::lg())
                .border_1()
                .border_color(if composer_focused {
                    theme.input_border_focus
                } else {
                    theme.border
                })
                .when(!composer_focused, |card| {
                    card.hover(|style| style.border_color(theme.border_strong))
                })
                .bg(theme.composer)
                // Horizontal insets live on each row (and inside the field's
                // scroll viewport, via `padding_x`) rather than on the card,
                // so the field's overlay scrollbar can hug the card's edge.
                // Bottom inset matches the toolbar row's horizontal inset
                // (8 pt), keeping every control concentric with the 14 pt card
                // radius (14 - 8 = 6 pt).
                .pt(tokens::space::md())
                .pb(tokens::space::sm())
                .drag_over::<ExternalPaths>(move |style, _, _, _| {
                    style.bg(drop_wash).border_color(drop_ring)
                })
                .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                    this.stage_dropped_files(paths, window, cx);
                }))
                .when_some(changed_instance, |card, (old, current)| {
                    card.child(
                        div()
                            .px(tokens::space::md())
                            .text_size(tokens::font::subhead())
                            .text_color(theme.warning)
                            .child(tr!(
                                "provider_page.instance_changed",
                                old = old,
                                current = current
                            )),
                    )
                })
                // Anchor for the bounds probe the autocomplete popup aligns to.
                .relative()
                .child(super::autocomplete::composer_card_bounds_probe(
                    self.composer_autocomplete.card_bounds_cell(),
                ))
                // Only while the popup has selectable rows: the key context
                // routes arrows, `enter`, `tab` and `escape` here as actions,
                // out from under the focused field. The loading state takes
                // only Escape, so it can dismiss without swallowing input.
                .when(autocomplete_actionable, |card| {
                    card.key_context("ComposerAutocomplete")
                        .on_action(cx.listener(|this, _: &SelectNextEntry, window, cx| {
                            this.move_autocomplete_highlight("down", window, cx);
                        }))
                        .on_action(cx.listener(|this, _: &SelectPreviousEntry, window, cx| {
                            this.move_autocomplete_highlight("up", window, cx);
                        }))
                        .on_action(cx.listener(|this, _: &ConfirmEntry, window, cx| {
                            this.accept_autocomplete(None, window, cx);
                        }))
                        .on_action(cx.listener(|this, _: &DismissMenu, _, cx| {
                            this.dismiss_autocomplete(cx);
                        }))
                })
                .when(autocomplete_loading, |card| {
                    card.key_context("ComposerAutocompleteLoading")
                        .on_action(cx.listener(|this, _: &DismissMenu, _, cx| {
                            this.dismiss_autocomplete(cx);
                        }))
                })
                .children(autocomplete)
                .when(!self.composer_attachments.is_empty(), |card| {
                    card.child(self.render_composer_attachments(cx))
                })
                .child(self.composer.clone())
                .child(
                    div()
                        .mt(tokens::space::sm())
                        .px(tokens::space::sm())
                        .flex()
                        .items_center()
                        .gap(tokens::space::xs())
                        .text_size(tokens::font::subhead())
                        .line_height(tokens::font::subhead_line())
                        .child(self.render_provider_model_control(cx))
                        .children(self.render_model_traits_control(cx))
                        .children(self.render_agent_preset_control(cx))
                        .child(self.render_access_control(cx))
                        .children(self.render_goal_control(cx))
                        .child(div().flex_1())
                        .child(match submit_action {
                            ComposerSubmitAction::Preparing => div()
                                .id("send-or-stop")
                                .size(tokens::size::toolbar_button())
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_default()
                                .bg(theme.overlay_strong)
                                .child(motion::spin(icon(
                                    "icons/loader-circle.svg",
                                    tokens::size::ICON_MD,
                                    theme.text_secondary,
                                )))
                                .tooltip(Tooltip::text(tr!("composer.preparing_task"))),
                            ComposerSubmitAction::Stop => div()
                                .id("working-actions")
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id("send-or-stop")
                                        .size(tokens::size::toolbar_button())
                                        .rounded_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .bg(if escape_stop_armed {
                                            theme.danger_soft
                                        } else {
                                            theme.overlay_strong
                                        })
                                        .hover(|element| element.bg(theme.danger_soft))
                                        .active(|element| element.opacity(0.8))
                                        .when(escape_stop_armed, |element| {
                                            element.child(
                                                div()
                                                    .text_size(tokens::font::caption())
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.danger)
                                                    .child("Esc"),
                                            )
                                        })
                                        .when(!escape_stop_armed, |element| {
                                            element.child(icon("icons/stop.svg", 16.0, theme.text))
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.cancel_turn(cx);
                                        })),
                                )
                                .when(can_send, |element| {
                                    element.child(
                                        div()
                                            .id("queue-follow-up")
                                            .size(tokens::size::toolbar_button())
                                            .rounded_full()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .bg(theme.inverse)
                                            .hover(|element| element.opacity(0.9))
                                            .active(|element| element.opacity(0.8))
                                            .child(icon(
                                                "icons/arrow-up.svg",
                                                tokens::size::ICON_MD,
                                                theme.on_inverse,
                                            ))
                                            .tooltip(Tooltip::text(tr!("composer.queue_followup")))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let prompt =
                                                    this.composer.read(cx).content(cx).to_owned();
                                                if let Some(submission) =
                                                    this.submission_with_attachments(&prompt, cx)
                                                {
                                                    this.submit_composer_submission(submission, cx);
                                                }
                                            })),
                                    )
                                }),
                            ComposerSubmitAction::Send => div()
                                .id("send-or-stop")
                                .size(tokens::size::toolbar_button())
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .bg(if can_send {
                                    theme.inverse
                                } else {
                                    theme.overlay_strong
                                })
                                .when(can_send, |element| {
                                    element
                                        .cursor_pointer()
                                        .hover(|element| element.opacity(0.9))
                                        .active(|element| element.opacity(0.8))
                                })
                                .child(icon(
                                    "icons/arrow-up.svg",
                                    tokens::size::ICON_MD,
                                    if can_send {
                                        theme.on_inverse
                                    } else {
                                        theme.text_ghost
                                    },
                                ))
                                // Says why the button is dead, for the case
                                // the draft is ready and the machine is not.
                                .when(no_providers, |element| {
                                    element.tooltip(Tooltip::text(tr!("composer.no_providers")))
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let prompt = this.composer.read(cx).content(cx).to_owned();
                                    if let Some(submission) =
                                        this.submission_with_attachments(&prompt, cx)
                                    {
                                        this.submit_composer_submission(submission, cx);
                                    }
                                })),
                        }),
                ),
        )
    }

    fn render_branch_selector(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = Theme::current(cx);
        let session = self.selected_session()?;
        let workspace = session.workspace.clone();
        let workspace_path = self.workspace_path_for_session(session)?.to_path_buf();
        self.selected_project()
            .filter(|project| !project.is_projectless())?;
        let branch_enabled = !session.is_busy()
            && !self.promptless_runtime_starts.contains(&session.id)
            && !self.repository_busy(&workspace_path);
        let planned_worktree = matches!(workspace, SessionWorkspace::NewWorktree { .. });
        let snapshot = self.branch_snapshot_for_workspace(&workspace_path, cx)?;
        let selected_branch = match &workspace {
            SessionWorkspace::Local => snapshot.display_branch().map(str::to_owned),
            SessionWorkspace::NewWorktree { base_branch } => base_branch
                .clone()
                .or_else(|| snapshot.default_branch.clone())
                .or_else(|| snapshot.display_branch().map(str::to_owned)),
            SessionWorkspace::Worktree { branch, .. } => snapshot
                .current
                .clone()
                .or_else(|| Some(branch.clone()))
                .or_else(|| snapshot.detached_head.clone()),
        }
        .unwrap_or_else(|| tr!("branches.detached_head"));

        let weak = cx.entity().downgrade();
        let search = self.branch_search.clone();
        let create_input = self.branch_create_input.clone();
        let search_focus = search.read(cx).focus_handle(cx);
        let handle = {
            let toggle_weak = weak.clone();
            let reset_search = search.clone();
            let reset_create = create_input.clone();
            let picker_focus = search_focus.clone();
            self.menu_handle_with(BRANCH_PICKER_MENU_ID, cx, move |open, window, cx| {
                let _ = toggle_weak.update(cx, |this, cx| {
                    if open {
                        this.branch_picker_target = this.current_branch_picker_target();
                        this.branch_picker_mode = BranchPickerMode::Browse;
                        this.branch_picker_highlight = None;
                        let project_name = this
                            .selected_project()
                            .map(Project::display_name)
                            .unwrap_or_else(|| tr!("project.project_lower"));
                        reset_search.update(cx, |input, cx| {
                            input.set_placeholder(
                                tr!("branches.search_project", project = project_name),
                                cx,
                            );
                            input.clear(cx);
                        });
                        reset_create.update(cx, |input, cx| input.clear(cx));
                        this.refresh_selected_branch_snapshot(cx);
                    } else {
                        this.branch_picker_target = None;
                        this.branch_picker_mode = BranchPickerMode::Browse;
                        let focus = this.composer_focus(cx);
                        window.focus(&focus, cx);
                    }
                    cx.notify();
                });
                if open {
                    let picker_focus = picker_focus.clone();
                    window.on_next_frame(move |window, _| {
                        window.on_next_frame(move |window, cx| window.focus(&picker_focus, cx));
                    });
                }
            })
        };

        let trigger = MenuChip::new("workspace-branch")
            .icon("icons/git-branch.svg", theme.text_tertiary)
            .label(if self.checkout_pending(&workspace_path) {
                tr!("branches.switching")
            } else {
                selected_branch.clone()
            })
            .caret(branch_enabled)
            .disabled(!branch_enabled)
            .selected(branch_enabled && handle.is_open())
            .max_w(px(210.0));
        if !branch_enabled {
            return Some(trigger.into_any_element());
        }

        let normalized_query = self
            .branch_search
            .read(cx)
            .content()
            .trim()
            .to_ascii_lowercase();
        let visible_branches = Rc::new(
            if handle.is_open() && self.branch_picker_mode == BranchPickerMode::Browse {
                visible_branch_entries(&snapshot.branches, &selected_branch, &normalized_query)
            } else {
                Vec::new()
            },
        );
        let allow_create = !planned_worktree;
        let actions = Rc::new(
            visible_branches
                .iter()
                .filter(|branch| planned_worktree || !branch.checked_out_elsewhere)
                .map(|branch| BranchPickerAction::Checkout(branch.name.clone()))
                .chain(allow_create.then_some(BranchPickerAction::Create))
                .collect::<Vec<_>>(),
        );
        let highlight = self
            .branch_picker_highlight
            .filter(|index| *index < actions.len());
        let mode = self.branch_picker_mode;
        if handle.is_open() && mode == BranchPickerMode::Browse {
            self.sync_branch_picker_rows(&visible_branches);
        }
        let branch_list = self.branch_picker_list_state.clone();

        Some(popover(
            trigger,
            &handle,
            MenuAlign::AboveLeft,
            move |popover, _window, _cx| {
                let popover = popover.clone();
                let next_actions = actions.clone();
                let previous_actions = actions.clone();
                let confirm_actions = actions.clone();
                let dismiss_weak = weak.clone();
                let next_weak = weak.clone();
                let previous_weak = weak.clone();
                let confirm_weak = weak.clone();
                let confirm_popover = popover.clone();

                let body = if mode == BranchPickerMode::Create {
                    div()
                        .w_full()
                        .p(px(14.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .text_size(tokens::font::body())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(icon("icons/plus.svg", 14.0, theme.text_secondary))
                                .child(tr!("branches.create_and_checkout")),
                        )
                        .child(
                            div()
                                .mt(px(12.0))
                                .h(px(36.0))
                                .px(px(10.0))
                                .rounded(tokens::radius::sm())
                                .border_1()
                                .border_color(theme.border_strong)
                                .bg(theme.surface)
                                .flex()
                                .items_center()
                                .child(div().flex_1().min_w_0().child(create_input.clone())),
                        )
                        .child(
                            div()
                                .mt(px(9.0))
                                .text_size(tokens::font::subhead())
                                .text_color(theme.text_tertiary)
                                .child(tr!("branches.create_hint")),
                        )
                        .into_any_element()
                } else {
                    let rows = if visible_branches.is_empty() {
                        div()
                            .id("branch-picker-list-empty")
                            .h(px(64.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text_ghost)
                            .child(tr!("branches.none_found"))
                            .into_any_element()
                    } else {
                        let list_branches = visible_branches.clone();
                        let list_actions = actions.clone();
                        let list_selected_branch = selected_branch.clone();
                        let list_weak = weak.clone();
                        let list_popover = popover.clone();
                        let height =
                            (visible_branches.len() as f32 * BRANCH_PICKER_ROW_HEIGHT).min(260.0);
                        div()
                            .id("branch-picker-list")
                            .w_full()
                            .h(px(height))
                            .flex_none()
                            .px(px(4.0))
                            .child(
                                list(branch_list.clone(), move |index, _window, _cx| {
                                    let Some(branch) = list_branches.get(index) else {
                                        return div().into_any_element();
                                    };
                                    let selected = branch.name == list_selected_branch;
                                    let disabled =
                                        branch.checked_out_elsewhere && !planned_worktree;
                                    let highlighted = highlight
                                        .and_then(|index| list_actions.get(index))
                                        .is_some_and(|action| {
                                            matches!(
                                                action,
                                                BranchPickerAction::Checkout(name)
                                                    if name == &branch.name
                                            )
                                        });
                                    let color = if disabled {
                                        theme.text_ghost
                                    } else {
                                        theme.text
                                    };
                                    let row = div()
                                        .id(SharedString::from(format!(
                                            "branch-row-{}",
                                            branch.name
                                        )))
                                        .w_full()
                                        .h(px(BRANCH_PICKER_ROW_HEIGHT))
                                        .px(px(8.0))
                                        .rounded(tokens::radius::sm())
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .when(disabled, |element| element.cursor_default())
                                        .when(highlighted, |element| {
                                            element.bg(theme.overlay_strong)
                                        })
                                        .when(!disabled, |element| {
                                            element
                                                .cursor_pointer()
                                                .hover(|element| element.bg(theme.overlay))
                                                .active(|element| element.opacity(0.85))
                                        })
                                        .child(icon("icons/git-branch.svg", 12.0, color))
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex_1()
                                                .truncate()
                                                .text_size(tokens::font::subhead())
                                                .line_height(sp(15.0))
                                                .text_color(color)
                                                .child(SharedString::from(branch.name.clone())),
                                        )
                                        .when(selected, |element| {
                                            element.child(icon(
                                                "icons/check.svg",
                                                11.0,
                                                theme.text_secondary,
                                            ))
                                        });
                                    if disabled {
                                        row.into_any_element()
                                    } else {
                                        let branch_name = branch.name.clone();
                                        let select_weak = list_weak.clone();
                                        let select_popover = list_popover.clone();
                                        row.on_click(move |_, window, cx| {
                                            let should_close = select_weak
                                                .update(cx, |this, cx| {
                                                    this.choose_workspace_branch(
                                                        branch_name.clone(),
                                                        cx,
                                                    )
                                                })
                                                .unwrap_or(false);
                                            if should_close {
                                                select_popover.close(window, cx);
                                                window.refresh();
                                            }
                                        })
                                        .into_any_element()
                                    }
                                })
                                .size_full(),
                            )
                            .into_any_element()
                    };

                    let create_row = allow_create.then(|| {
                        let create_weak = weak.clone();
                        div()
                            .id("create-workspace-branch")
                            .mx(px(4.0))
                            .h(px(BRANCH_PICKER_ROW_HEIGHT))
                            .px(px(8.0))
                            .rounded(tokens::radius::sm())
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .cursor_pointer()
                            .when(
                                highlight.and_then(|index| actions.get(index))
                                    == Some(&BranchPickerAction::Create),
                                |element| element.bg(theme.overlay_strong),
                            )
                            .hover(|element| element.bg(theme.overlay))
                            .active(|element| element.opacity(0.85))
                            .child(icon("icons/plus.svg", 12.0, theme.text_secondary))
                            .child(
                                div()
                                    .text_size(tokens::font::subhead())
                                    .line_height(sp(15.0))
                                    .text_color(theme.text)
                                    .child(tr!("branches.create_and_checkout_ellipsis")),
                            )
                            .on_click(move |_, window, cx| {
                                let _ = create_weak.update(cx, |this, cx| {
                                    this.begin_branch_creation(window, cx);
                                });
                            })
                    });

                    div()
                        .w_full()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .h(px(52.0))
                                .px(px(12.0))
                                .pt(px(10.0))
                                .pb(px(8.0))
                                .flex_none()
                                .flex()
                                .items_center()
                                .child(
                                    div()
                                        .w_full()
                                        .h(tokens::size::control_lg())
                                        .px(px(10.0))
                                        .rounded(tokens::radius::md())
                                        .bg(theme.inset)
                                        .border_1()
                                        .border_color(theme.border)
                                        .flex()
                                        .items_center()
                                        .gap(tokens::space::sm())
                                        .child(icon(
                                            "icons/search.svg",
                                            tokens::size::ICON_MD,
                                            theme.text_tertiary,
                                        ))
                                        .child(div().flex_1().min_w_0().child(search.clone())),
                                ),
                        )
                        .child(
                            div()
                                .px(px(14.0))
                                .pt(px(3.0))
                                .pb(px(6.0))
                                .text_size(tokens::font::caption())
                                .line_height(tokens::font::caption_line())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text_tertiary)
                                .child(tr!("branches.title")),
                        )
                        .child(rows)
                        .when_some(create_row, |element, create_row| {
                            element
                                .child(div().mx(px(6.0)).my(px(4.0)).h(px(1.0)).bg(theme.border))
                                .child(create_row)
                                .child(div().h(px(4.0)))
                        })
                        .into_any_element()
                };

                div()
                    .w(px(360.0))
                    .max_h(px(390.0))
                    .rounded(tokens::radius::lg())
                    .overflow_hidden()
                    .border_1()
                    .border_color(theme.border_strong)
                    .bg(theme.raised)
                    .flex()
                    .flex_col()
                    .on_action(move |_: &SelectNextEntry, _, cx| {
                        let _ = next_weak.update(cx, |this, cx| {
                            this.move_branch_picker_highlight("down", &next_actions, cx);
                        });
                    })
                    .on_action(move |_: &SelectPreviousEntry, _, cx| {
                        let _ = previous_weak.update(cx, |this, cx| {
                            this.move_branch_picker_highlight("up", &previous_actions, cx);
                        });
                    })
                    .on_action(move |_: &ConfirmEntry, window, cx| {
                        let should_close = confirm_weak
                            .update(cx, |this, cx| {
                                this.confirm_branch_picker_action(&confirm_actions, window, cx)
                            })
                            .unwrap_or(false);
                        if should_close {
                            confirm_popover.close(window, cx);
                            window.refresh();
                        }
                    })
                    // Escape backs the create form out to browsing. The rest
                    // of the peel is the fields' own clear-on-escape: a
                    // non-empty filter (or typed branch name) clears before
                    // this handler ever sees the keystroke, and an empty
                    // browse view propagates on to the menu's own dismiss.
                    .on_action(move |_: &DismissMenu, window, cx| {
                        let handled = dismiss_weak
                            .update(cx, |this, cx| {
                                if this.branch_picker_mode == BranchPickerMode::Create {
                                    this.cancel_branch_creation(window, cx);
                                    return true;
                                }
                                false
                            })
                            .unwrap_or(false);
                        if !handled {
                            cx.propagate();
                        }
                    })
                    .child(body)
                    .into_any_element()
            },
        ))
    }

    fn render_worktree_selector(
        &mut self,
        has_checkout: bool,
        can_configure_workspace: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let session = self.selected_session()?;
        let session_id = session.id;
        // While a saved plan is being checked, keep it visible so the user
        // can still return to Local. Never offer a new plan on a cache miss.
        let workspace = &session.workspace;
        if !has_checkout
            && (!matches!(workspace, SessionWorkspace::NewWorktree { .. })
                || self
                    .workspace_for_submission(session, self.selected_project()?)
                    .workspace
                    .is_local())
        {
            return None;
        }
        let local_selected = workspace.is_local();
        let worktree_selected = workspace.is_worktree();
        let theme = Theme::current(cx);
        let workspace_label = match workspace {
            SessionWorkspace::Local => SharedString::from(tr!("workspace.local")),
            SessionWorkspace::NewWorktree { .. } => {
                SharedString::from(tr!("workspace.new_worktree"))
            }
            SessionWorkspace::Worktree { branch, .. } => SharedString::from(branch.clone()),
        };
        let workspace_icon = if local_selected {
            "icons/laptop.svg"
        } else {
            "icons/fork.svg"
        };
        let worktree_handle = self.menu_handle("workspace-worktree", cx);
        let worktree_trigger = MenuChip::new("workspace-worktree")
            .icon(workspace_icon, theme.text_tertiary)
            .label(workspace_label)
            .caret(can_configure_workspace)
            .disabled(!can_configure_workspace)
            .selected(can_configure_workspace && worktree_handle.is_open())
            .max_w(px(180.0));
        Some(if can_configure_workspace {
            let weak = cx.entity().downgrade();
            dropdown_menu(
                worktree_trigger,
                "workspace-worktree-menu",
                &worktree_handle,
                MenuAlign::AboveLeft,
                move |_| {
                    let local = weak.clone();
                    let worktree = weak.clone();
                    vec![
                        MenuItem::Header(tr!("workspace.work_in").into()),
                        MenuItem::new(tr!("workspace.local"), move |_, cx| {
                            let _ = local.update(cx, |this, cx| {
                                this.select_workspace(session_id, SessionWorkspace::Local, cx);
                            });
                        })
                        .icon("icons/laptop.svg")
                        .selected(local_selected),
                        MenuItem::new(tr!("workspace.new_worktree"), move |_, cx| {
                            let _ = worktree.update(cx, |this, cx| {
                                this.select_workspace(
                                    session_id,
                                    SessionWorkspace::NewWorktree { base_branch: None },
                                    cx,
                                );
                            });
                        })
                        .icon("icons/fork.svg")
                        .selected(worktree_selected)
                        .disabled(!has_checkout),
                    ]
                },
            )
        } else {
            worktree_trigger.into_any_element()
        })
    }

    pub(super) fn render_workspace_footer(&mut self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let project_name = self
            .selected_project()
            .map(|project| {
                if project.is_projectless() {
                    tr!("project.choose_project")
                } else {
                    project.display_name()
                }
            })
            .unwrap_or_else(|| tr!("project.choose_project"));
        let can_configure_workspace = self.selected_session().is_some_and(|session| {
            !session.has_started()
                && !session.is_busy()
                && !self.promptless_runtime_starts.contains(&session.id)
        });

        let project_handle = self.project_picker_handle(ProjectPickerSite::Composer, cx);
        let project_trigger = MenuChip::new("workspace-project")
            .icon("icons/folder.svg", theme.text_tertiary)
            .label(project_name)
            .caret(can_configure_workspace)
            .disabled(!can_configure_workspace)
            .selected(can_configure_workspace && project_handle.is_open())
            .max_w(px(190.0));
        let project_selector = if can_configure_workspace {
            self.render_project_picker(
                project_trigger,
                &project_handle,
                ProjectPickerSite::Composer,
                cx,
            )
        } else {
            project_trigger.into_any_element()
        };

        let branch_selector = self.render_branch_selector(cx);
        let worktree_selector =
            self.render_worktree_selector(branch_selector.is_some(), can_configure_workspace, cx);

        let usage_meter = self.render_usage_meter(cx);
        div()
            .flex_none()
            .px(px(20.0))
            .pb(px(8.0))
            .pt(px(4.0))
            .child(
                div()
                    .w_full()
                    .max_w(px(CONTENT_MAX_WIDTH))
                    .mx_auto()
                    .h(tokens::size::control_md())
                    // The chip contributes 6px, lining its icon up with the
                    // composer's 8px toolbar inset plus 6px chip inset (14px =
                    // the text field's horizontal padding).
                    .px(tokens::space::sm())
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .tab_index(0)
                    .tab_group()
                    .tab_stop(false)
                    .text_size(tokens::font::subhead())
                    .line_height(sp(14.0))
                    .child(project_selector)
                    .children(worktree_selector)
                    .children(branch_selector)
                    .child(div().flex_1())
                    .children(usage_meter),
            )
    }
}

/// Branches matching the search, with the selected branch pinned first and
/// every other row sorted by name. Disabled worktree-owned rows stay in the
/// result; the UI needs to explain why Git cannot switch to them.
pub(super) fn visible_branch_entries(
    branches: &[crate::git_branch::BranchEntry],
    selected_branch: &str,
    normalized_query: &str,
) -> Vec<crate::git_branch::BranchEntry> {
    let normalized_query = normalized_query.to_ascii_lowercase();
    let mut visible = branches
        .iter()
        .filter(|branch| {
            normalized_query
                .split_whitespace()
                .all(|token| branch.name.to_ascii_lowercase().contains(token))
        })
        .cloned()
        .collect::<Vec<_>>();
    visible.sort_by(|left, right| {
        let left_selected = left.name == selected_branch;
        let right_selected = right.name == selected_branch;
        right_selected
            .cmp(&left_selected)
            .then_with(|| left.name.cmp(&right.name))
    });
    visible
}

/// The mention a dropped file submits: relative to the project root when the
/// file is inside it, absolute otherwise, directories with a trailing slash —
/// the same form the `@` autocomplete inserts. Dropping the root itself keeps
/// the absolute path rather than producing an empty mention.
// Base64 keeps the authenticated JSON transport browser-compatible but adds
// one third of wire overhead. Stay comfortably below tungstenite's default
// message limit until uploads move to a streaming content endpoint.
const MAX_ATTACHMENT_BYTES: u64 = launcher_client::attachments::MAX_ATTACHMENT_BYTES as u64;

/// Reads a client-local drop into an upload payload. This is the explicit
/// client/daemon boundary: none of these source paths are persisted or handed
/// to a provider.
fn attachment_upload_from_path(
    source: &Path,
) -> anyhow::Result<(
    String,
    launcher_client::attachments::AttachmentUpload,
    Option<Vec<u8>>,
)> {
    let metadata = std::fs::symlink_metadata(source)
        .with_context(|| format!("could not read attachment {}", source.display()))?;
    if metadata.file_type().is_symlink() {
        anyhow::bail!(
            "symbolic-link attachments are not supported: {}",
            source.display()
        );
    }
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| anyhow::anyhow!("attachment has no file name: {}", source.display()))?
        .to_owned();
    if metadata.is_file() {
        if metadata.len() > MAX_ATTACHMENT_BYTES {
            anyhow::bail!("attachment is larger than 32 MB: {}", source.display());
        }
        let bytes = std::fs::read(source)
            .with_context(|| format!("could not read attachment {}", source.display()))?;
        let is_image = is_image_attachment_path(source);
        return Ok((
            name,
            launcher_client::attachments::AttachmentUpload::File {
                data_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
            },
            is_image.then_some(bytes),
        ));
    }
    if !metadata.is_dir() {
        anyhow::bail!(
            "attachment is not a file or directory: {}",
            source.display()
        );
    }

    let mut pending = vec![source.to_path_buf()];
    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).with_context(|| {
            format!(
                "could not read attachment directory {}",
                directory.display()
            )
        })? {
            let entry = entry?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                pending.push(path);
                continue;
            }
            if !metadata.is_file() {
                continue;
            }
            if entries.len() >= launcher_client::attachments::MAX_ATTACHMENT_FILES {
                anyhow::bail!(
                    "attachment directory contains more than {} files",
                    launcher_client::attachments::MAX_ATTACHMENT_FILES
                );
            }
            total_bytes = total_bytes.saturating_add(metadata.len());
            if total_bytes > MAX_ATTACHMENT_BYTES {
                anyhow::bail!("attachment directory is larger than 32 MB");
            }
            let relative_path = path
                .strip_prefix(source)
                .context("attachment entry escaped its source directory")?
                .to_path_buf();
            let bytes = std::fs::read(&path)
                .with_context(|| format!("could not read attachment {}", path.display()))?;
            entries.push(launcher_client::attachments::AttachmentUploadEntry {
                relative_path,
                data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
            });
        }
    }
    Ok((
        name,
        launcher_client::attachments::AttachmentUpload::Directory { entries },
        None,
    ))
}

#[cfg(test)]
pub(super) fn dropped_file_mention(
    root: Option<&std::path::Path>,
    path: &std::path::Path,
    is_dir: bool,
) -> String {
    let mention = root
        .and_then(|root| path.strip_prefix(root).ok())
        .filter(|relative| !relative.as_os_str().is_empty())
        .unwrap_or(path)
        .display()
        .to_string();
    if is_dir && !mention.ends_with('/') {
        format!("{mention}/")
    } else {
        mention
    }
}

fn is_image_attachment_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "png"
                    | "jpg"
                    | "jpeg"
                    | "gif"
                    | "webp"
                    | "bmp"
                    | "svg"
                    | "tif"
                    | "tiff"
                    | "ico"
                    | "pnm"
                    | "pbm"
                    | "pgm"
                    | "ppm"
            )
        })
}

/// The prompt a submission sends: the typed text plus one `@` mention per
/// staged attachment, appended at the end the way T3 Code appends dropped
/// files. `None` means there is nothing to send.
pub(super) fn merged_submission(prompt: &str, mentions: &[String]) -> Option<String> {
    let mentions = mentions
        .iter()
        .map(|mention| format!("@{mention}"))
        .collect::<Vec<_>>()
        .join(" ");
    let prompt = prompt.trim();
    match (prompt.is_empty(), mentions.is_empty()) {
        (true, true) => None,
        (false, true) => Some(prompt.to_owned()),
        (true, false) => Some(mentions),
        (false, false) => Some(format!("{prompt} {mentions}")),
    }
}

/// Where the picker's keyboard cursor lands, wrapping at both ends.
///
/// `None` for `current` means the cursor has not moved yet, so `down` opens on
/// the first row and `up` on the last. `None` in the result means the key does
/// not navigate.
pub(super) fn next_picker_highlight(
    current: Option<usize>,
    len: usize,
    key: &str,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match key {
        "down" => Some(current.map_or(0, |index| (index + 1) % len)),
        "up" => Some(current.map_or(len - 1, |index| (index + len - 1) % len)),
        _ => None,
    }
}

/// The sidebar tabs the picker can land on, in rail order: favorites first,
/// then every installed provider a new session may use.
///
/// Shared by the rail's click gating and by `tab`'s cycle handler so the two
/// agree on which tabs are usable. A locked session keeps its own provider
/// usable even if it was switched off afterwards — disabling is for new work —
/// while every other provider drops out for the lock's duration.
pub(super) fn visible_picker_tabs(
    probes: &[ProviderProbe],
    disabled_providers: &[ProviderKind],
    locked_provider: Option<ProviderKind>,
) -> Vec<ModelPickerTab> {
    let mut tabs = vec![ModelPickerTab::Favorites];
    tabs.extend(ProviderKind::ALL.into_iter().filter_map(|kind| {
        let drawn = picker_rail_shows_provider(probes, disabled_providers, locked_provider, kind);
        let allowed = locked_provider.is_none() || locked_provider == Some(kind);
        (drawn && allowed).then_some(ModelPickerTab::Provider(kind))
    }));
    tabs
}

/// The picker's whole body when nothing can back a session: no agent CLI
/// found on this machine, and none left switched on.
///
/// A rail holding a lone star above an empty filter field would invite the
/// user to search a list that cannot have rows, so the panel names what is
/// missing and offers the page that fixes it. Its one button also carries the
/// panel's focus, which is what `escape` dispatches up from.
fn model_picker_empty_state(
    theme: &Theme,
    focus: &FocusHandle,
    popover: ContextMenuHandle,
    launcher: WeakEntity<Launcher>,
) -> AnyElement {
    let click_popover = popover.clone();
    let click_launcher = launcher.clone();
    div()
        .w(px(320.0))
        .rounded(tokens::radius::lg())
        .overflow_hidden()
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.raised)
        .flex()
        .flex_col()
        .items_center()
        .gap(px(9.0))
        .px(tokens::space::xxl())
        .py(px(22.0))
        .child(
            div()
                .w(px(40.0))
                .h(px(40.0))
                .rounded(tokens::radius::md())
                .bg(theme.overlay)
                .flex()
                .items_center()
                .justify_center()
                .child(icon(
                    "icons/bot.svg",
                    tokens::size::ICON_LG,
                    theme.text_tertiary,
                )),
        )
        .child(
            div()
                .text_size(tokens::font::headline())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(tr!("models.no_providers_title")),
        )
        .child(
            div()
                .text_size(tokens::font::body())
                .line_height(tokens::font::body_line())
                .text_center()
                .text_color(theme.text_secondary)
                .child(tr!("models.no_providers_description")),
        )
        .child(
            div()
                .id("model-picker-open-providers")
                .track_focus(focus)
                .tab_index(0)
                .tab_stop(true)
                .focus_visible(|style| style.border_color(theme.accent))
                .mt(px(3.0))
                .h(tokens::size::control_md())
                .px(px(12.0))
                .rounded(tokens::radius::sm())
                .border_1()
                .border_color(theme.border_strong)
                .flex()
                .items_center()
                .gap(px(6.0))
                .cursor_pointer()
                .text_size(tokens::font::body())
                .text_color(theme.text)
                .hover(|element| element.bg(theme.overlay))
                .child(icon(
                    "icons/settings.svg",
                    tokens::size::ICON_SM,
                    theme.text_tertiary,
                ))
                .child(tr!("models.open_provider_settings"))
                .on_click(move |_, window, cx| {
                    open_provider_settings_from_picker(&click_launcher, &click_popover, window, cx);
                })
                .on_key_down(move |event: &KeyDownEvent, window, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        open_provider_settings_from_picker(&launcher, &popover, window, cx);
                        cx.stop_propagation();
                    }
                }),
        )
        .into_any_element()
}

/// Dismiss the picker and land on the Providers page, for both the empty
/// state's click and its keyboard activation. Closing first matters: the
/// picker returns focus to the composer as it closes, which would otherwise
/// pull focus straight back out of the settings view.
fn open_provider_settings_from_picker(
    launcher: &WeakEntity<Launcher>,
    popover: &ContextMenuHandle,
    window: &mut Window,
    cx: &mut App,
) {
    popover.close(window, cx);
    let _ = launcher.update(cx, |this, cx| {
        let target = this.active_composer_provider();
        this.open_page(AppPage::Provider(target), cx);
        window.focus(&this.page_focus, cx);
    });
}

/// Whether the rail draws a tab for the provider at all, usable or not.
///
/// Installed on this machine and not switched off in the Providers settings.
/// Both of those are settings-level facts the user has already decided, so the
/// tab is absent rather than dimmed — the rail offers what could be picked,
/// not a catalog of everything Launcher can speak to. A session locked to a
/// provider switched off afterwards keeps its own tab, since the picker is
/// that session's only route to another model.
pub(super) fn picker_rail_shows_provider(
    probes: &[ProviderProbe],
    disabled_providers: &[ProviderKind],
    locked_provider: Option<ProviderKind>,
    kind: ProviderKind,
) -> bool {
    let installed = probes
        .iter()
        .any(|probe| probe.provider == kind && probe.installed);
    let switched_off = disabled_providers.contains(&kind) && locked_provider != Some(kind);
    installed && !switched_off
}

pub(super) fn model_picker_subtitle(provider: ProviderKind, sub_provider: Option<&str>) -> String {
    let provider_name = provider.short_name();
    match sub_provider.map(str::trim).filter(|name| !name.is_empty()) {
        Some(name) if name.eq_ignore_ascii_case(provider_name) => provider_name.to_owned(),
        Some(name) => format!("{name} · {provider_name}"),
        None => provider_name.to_owned(),
    }
}

/// Whether the picker has nothing left to offer, so the composer's trigger
/// and the panel behind it both swap to their empty state.
///
/// `detection_settled` gates the whole answer. Every probe is seeded as "not
/// installed" and detection answers off the UI thread, so a pass that has
/// never completed means "not known yet", never "nothing here" — otherwise
/// the trigger would flash an empty state during every launch.
pub(super) fn picker_has_no_providers(
    probes: &[ProviderProbe],
    disabled_providers: &[ProviderKind],
    locked_provider: Option<ProviderKind>,
    detection_settled: bool,
) -> bool {
    detection_settled
        && !ProviderKind::ALL.into_iter().any(|kind| {
            picker_rail_shows_provider(probes, disabled_providers, locked_provider, kind)
        })
}

/// The models the picker lists, in display order.
///
/// Shared by the panel body and by `enter`'s handler so a keyboard cursor index
/// always means the same row in both.
pub(super) fn visible_picker_models(
    probes: &[ProviderProbe],
    favorites: &[FavoriteModel],
    disabled_providers: &[ProviderKind],
    locked_provider: Option<ProviderKind>,
    selected_tab: ModelPickerTab,
    normalized_query: &str,
) -> Vec<(ProviderKind, ProviderModel)> {
    let searching = !normalized_query.is_empty();
    let mut models = probes
        .iter()
        .filter(|probe| probe.installed)
        .filter(|probe| locked_provider.is_none_or(|kind| kind == probe.provider))
        .filter(|probe| {
            !disabled_providers.contains(&probe.provider) || locked_provider == Some(probe.provider)
        })
        .flat_map(|probe| {
            probe
                .models
                .iter()
                .map(move |model| (probe.provider, model))
        })
        .filter(|(kind, model)| {
            if searching {
                let searchable = format!(
                    "{} {} {} {}",
                    model.name,
                    model.id,
                    kind.short_name(),
                    model.sub_provider.as_deref().unwrap_or("")
                )
                .to_ascii_lowercase();
                return normalized_query
                    .split_whitespace()
                    .all(|token| searchable.contains(token));
            }
            match selected_tab {
                ModelPickerTab::Favorites => favorites
                    .iter()
                    .any(|favorite| favorite.provider == *kind && favorite.model == model.id),
                ModelPickerTab::Provider(provider) => provider == *kind,
            }
        })
        .map(|(kind, model)| (kind, model.clone()))
        .collect::<Vec<_>>();
    if !searching && selected_tab == ModelPickerTab::Favorites {
        models.sort_by_key(|(kind, model)| {
            favorites
                .iter()
                .position(|favorite| favorite.provider == *kind && favorite.model == model.id)
                .unwrap_or(usize::MAX)
        });
    }
    models
}

#[cfg(test)]
mod tests {
    use super::super::{AgentSession, Message, MessageRole, ProviderKind, QueuedMessage};
    use super::{GitCommands, queued_message_preview, sent_composer_prompts};
    use crate::composer_complete::{CommandScope, SlashCommand};
    use uuid::Uuid;

    #[test]
    fn git_slash_commands_follow_their_own_checkout_requirements() {
        let mut command = SlashCommand {
            name: "branch".into(),
            scope: CommandScope::Launcher,
            bridged: false,
            description: String::new(),
            description_key: None,
            argument_hint: None,
            template: None,
        };
        let plain = GitCommands::default();
        let container = GitCommands {
            diff: true,
            ..plain
        };
        let reviewing_child = GitCommands {
            commit: true,
            ..container
        };
        let checkout = GitCommands {
            branch: true,
            ..reviewing_child
        };
        for (name, expected) in [
            ("branch", [false, false, false, true]),
            ("commit", [false, false, true, true]),
            ("diff", [false, true, true, true]),
            ("files", [true; 4]),
            ("terminal", [true; 4]),
        ] {
            command.name = name.into();
            command.bridged = name == "diff";
            command.scope = if command.bridged {
                CommandScope::Builtin
            } else {
                CommandScope::Launcher
            };
            assert_eq!(
                [plain, container, reviewing_child, checkout].map(|git| git.includes(&command)),
                expected,
                "{name}"
            );
            command.bridged = false;
            for scope in [
                CommandScope::Builtin,
                CommandScope::Project,
                CommandScope::User,
                CommandScope::Skill,
            ] {
                command.scope = scope;
                assert!(plain.includes(&command), "{scope:?} {name}");
            }
        }
    }

    #[test]
    fn queued_message_preview_flattens_only_the_visible_label() {
        let text = "第一行\r\n\n  第二行\t第三行\u{2028}末尾";
        let message = QueuedMessage::with_presentation(
            "provider prompt @file",
            Some(text.into()),
            Vec::new(),
        );
        assert_eq!(
            queued_message_preview(&message).as_ref(),
            "第一行 第二行 第三行 末尾"
        );
        assert_eq!(message.visible_content(), text);
        assert_eq!(message.content, "provider prompt @file");

        let plain = QueuedMessage::new("one\ntwo");
        assert_eq!(queued_message_preview(&plain).as_ref(), "one two");
        assert_eq!(plain.content, "one\ntwo");
    }

    #[test]
    fn queued_message_preview_flattens_attachment_names_when_text_is_blank() {
        let attachment = super::MessageAttachment {
            path: "file".into(),
            mention: "@file".into(),
            name: "some\nfile.txt".into(),
            is_dir: false,
            is_image: false,
            blob_reference: None,
        };
        let message =
            QueuedMessage::with_presentation("@file", Some("\n ".into()), vec![attachment]);
        assert_eq!(queued_message_preview(&message).as_ref(), "some file.txt");
    }

    #[test]
    fn sent_prompts_follow_user_messages_then_the_queue() {
        let mut session = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        session
            .messages
            .push(Message::new(MessageRole::Assistant, "reply"));
        session
            .messages
            .push(Message::new(MessageRole::User, "first"));
        session
            .messages
            .push(Message::new(MessageRole::User, "   "));
        session.messages.push(
            Message::new(MessageRole::User, "transport @file")
                .with_presentation(Some("visible".into()), Vec::new()),
        );
        session.queued_messages.push(QueuedMessage::new("queued"));

        assert_eq!(
            sent_composer_prompts(Some(&session)),
            vec![
                "first".to_string(),
                "visible".to_string(),
                "queued".to_string()
            ]
        );
        assert!(sent_composer_prompts(None).is_empty());
    }

    #[test]
    fn runtime_mode_and_effort_parsers_normalize_repeated_separators() {
        use super::super::RuntimeMode;
        use super::{match_reasoning_effort_arg, parse_runtime_mode_arg};
        use crate::model::ProviderModelOption;

        assert_eq!(
            parse_runtime_mode_arg("  auto   accept__edits "),
            Some(RuntimeMode::AutoAcceptEdits)
        );
        assert_eq!(
            parse_runtime_mode_arg("FULL   ACCESS"),
            Some(RuntimeMode::FullAccess)
        );
        assert_eq!(parse_runtime_mode_arg("unknown"), None);

        let options = vec![
            ProviderModelOption {
                id: "low".to_owned(),
                label: "Low".to_owned(),
                description: None,
            },
            ProviderModelOption {
                id: "xhigh".to_owned(),
                label: "Extra High".to_owned(),
                description: None,
            },
        ];
        assert_eq!(
            match_reasoning_effort_arg(&options, "  extra   high ").map(|opt| opt.id.as_str()),
            Some("xhigh")
        );
        assert_eq!(
            match_reasoning_effort_arg(&options, "EXTRA_HIGH").map(|opt| opt.id.as_str()),
            Some("xhigh")
        );
    }
}
