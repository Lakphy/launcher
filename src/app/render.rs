use super::*;

pub(super) fn should_render_empty_state(session: Option<&AgentSession>) -> bool {
    // Turns count as content even before any message exists: a
    // provider-initiated turn (Codex goal continuation) reasons for a while
    // before its first text delta, and the transcript's working indicator —
    // not the new-task greeting — is what represents that state.
    session
        .map(|session| {
            session.detail_loaded && session.messages.is_empty() && session.turns.is_empty()
        })
        .unwrap_or(true)
}

impl Launcher {
    pub(super) fn render_panel_resize_handle(
        &self,
        id: &'static str,
        target: PanelResizeTarget,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let active = self
            .panel_resize_drag
            .is_some_and(|drag| drag.target == target);
        // The right panel's left edge abuts the browser webview, a native view
        // that composites above every base-scene pixel at or beyond the edge.
        // Its bar and hover strip therefore sit entirely left of the edge
        // inside the 4px glass gutter between the floating cards; the sidebar
        // handle sits in the gutter just left of the main floating card.
        let (strip_left, strip_width, indicator_left, floating_gutter) = match target {
            PanelResizeTarget::RightPanel => (-6.0, 7.0, 3.0, true),
            PanelResizeTarget::Sidebar => (-5.0, 10.0, 2.0, true),
            PanelResizeTarget::FileTree => (-5.0, 10.0, 5.0, false),
        };
        let indicator = div()
            .absolute()
            .left(px(indicator_left))
            .w(px(2.0))
            .when(floating_gutter, |bar| {
                bar.top(px(tokens::radius::LG))
                    .bottom(px(tokens::radius::LG))
                    .rounded_full()
            })
            .when(!floating_gutter, |bar| bar.top_0().h_full())
            .bg(if active {
                theme.resize_handle
            } else {
                gpui::transparent_black()
            })
            .group_hover("panel-resize-handle", |element| {
                element.bg(theme.resize_handle)
            });

        div()
            .id(id)
            .absolute()
            .when(floating_gutter, |strip| {
                strip
                    .top(tokens::size::titlebar_height())
                    .bottom(tokens::size::window_edge_inset())
            })
            .when(!floating_gutter, |strip| strip.top_0().h_full())
            .left(px(strip_left))
            .w(px(strip_width))
            .group("panel-resize-handle")
            .cursor_col_resize()
            .child(indicator)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event, window, cx| {
                    this.begin_panel_resize(target, event, window, cx);
                }),
            )
    }
}

/// Panel geometry for the frame being built.
#[derive(Clone, Copy)]
struct PanelFrame {
    /// Width each panel lays its content out at, sliding or not.
    sidebar_content: f32,
    right_panel_content: f32,
    /// Width each panel occupies on screen: the eased slide while one runs.
    sidebar: f32,
    right_panel: f32,
    /// Which edge is mid-slide. The clip that keeps a sliding panel inside its
    /// narrowing container also cuts whatever that panel draws outside its own
    /// bounds — the right panel's resize handle sits entirely left of its edge
    /// — so each clip only goes on while its own panel is actually moving.
    sidebar_sliding: bool,
    right_panel_sliding: bool,
    /// An edge is still moving, so the frame loop has to keep going.
    sliding: bool,
}

/// Advance one panel's slide: the eased width while it runs, the settled
/// target once it is over. Retiring the tween here is what lets a closed
/// panel leave the element tree instead of lingering at zero width, still
/// rebuilding itself on every notify.
fn slide_width(slide: &mut Option<motion::WidthTween>, target: f32) -> f32 {
    match slide.and_then(|slide| slide.width_toward(target)) {
        Some(width) => width,
        None => {
            *slide = None;
            target
        }
    }
}

impl Launcher {
    pub(super) fn is_settings_route(&self) -> bool {
        self.active_page.is_some_and(AppPage::is_settings)
    }

    /// An edge is currently animating. While this holds, the pane islands'
    /// root observer stops fanning root notifies out to every island (see
    /// [`LauncherPane::bind`]) and lets the cached-view geometry checks decide
    /// which islands a slide tick actually rebuilds.
    pub(super) fn panels_sliding(&self) -> bool {
        self.sidebar_slide.is_some() || self.right_panel_slide.is_some()
    }

    /// Settle both panel slides for this frame and publish the widths the
    /// pane islands — which render later, during layout — have to agree with.
    fn settle_panel_slides(&mut self, window: &Window) -> PanelFrame {
        let was_sliding = self.panels_sliding();
        let on_chat_route = self.active_page.is_none();
        if !on_chat_route {
            // Only the chat route hosts the right panel. Retire any in-flight
            // right-panel slide while on a page route; the left layout sidebar
            // stays live across every route.
            self.right_panel_slide = None;
        }
        let (sidebar_content, right_panel_content) = self.effective_panel_widths(window);
        let sidebar = slide_width(
            &mut self.sidebar_slide,
            if self.sidebar_visible {
                sidebar_content
            } else {
                0.0
            },
        );
        let right_panel = if on_chat_route {
            slide_width(
                &mut self.right_panel_slide,
                if self.right_panel_visible {
                    right_panel_content
                } else {
                    0.0
                },
            )
        } else {
            0.0
        };
        self.sidebar_rendered_width = sidebar;
        self.right_panel_rendered_width = right_panel;
        let sliding = self.panels_sliding();
        if was_sliding && !sliding {
            // The observer gate held root-state fan-out away from any island
            // the slide left geometry-stable. One ungated notify now that
            // the slide is over rebuilds every island once, so whatever
            // root state changed during those 200ms lands the next frame.
            let root = window.current_view();
            window.on_next_frame(move |_, cx| cx.notify(root));
        }
        PanelFrame {
            sidebar_content,
            right_panel_content,
            sidebar,
            right_panel,
            sidebar_sliding: self.sidebar_slide.is_some(),
            right_panel_sliding: self.right_panel_slide.is_some(),
            sliding,
        }
    }

    /// Left layout column shared across every route (chat, dashboards, and
    /// settings). Width, collapse slide, and macOS vibrancy stay owned here so
    /// switching routes never jumps the sidebar width or chrome.
    fn render_layout_sidebar(&self, panels: PanelFrame) -> Option<Div> {
        (panels.sidebar > 0.).then(|| {
            div()
                .h_full()
                .flex_none()
                .w(px(panels.sidebar))
                .when(panels.sidebar_sliding, |el| el.overflow_hidden())
                .child(
                    self.sidebar_pane.clone().cached(
                        StyleRefinement::default()
                            .w(px(panels.sidebar_content))
                            .h_full()
                            .flex_none(),
                    ),
                )
        })
    }

    /// Right-hand main route outlet shared across every route. Splits every
    /// route into two parts:
    /// 1. A transparent titlebar strip sitting directly on the layout's
    ///    frosted glass shell.
    /// 2. A floating, rounded content surface inset from the window edges.
    fn render_main_slot(
        &mut self,
        panels: PanelFrame,
        toast: Option<AnyElement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let on_terminal_page = self.active_page == Some(AppPage::Terminal);
        let left_inset = (tokens::size::WINDOW_EDGE_INSET - panels.sidebar).max(0.0);
        let header = self.render_main_titlebar(self.active_page, window, cx);
        let content_surface: AnyElement = match self.active_page {
            Some(AppPage::Provider(kind)) => self
                .render_provider_two_card_body(kind, window, cx)
                .into_any_element(),
            Some(AppPage::Terminal) => self
                .render_terminal_page_surface(window, cx)
                .into_any_element(),
            other => {
                let body = if let Some(page) = other {
                    self.render_page_body(page, window, cx).into_any_element()
                } else {
                    self.render_chat_body(window, cx).into_any_element()
                };
                div()
                    .id("main-floating-surface")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .bg(theme.surface)
                    .rounded(tokens::radius::lg())
                    .border_1()
                    .border_color(theme.border)
                    .overflow_hidden()
                    .relative()
                    .child(body)
                    .into_any_element()
            }
        };

        div()
            .flex_1()
            .h_full()
            .min_w_0()
            .flex()
            .flex_col()
            .relative()
            .when(on_terminal_page, |slot| {
                slot.key_context("TerminalPage")
                    .on_action(cx.listener(Self::terminal_new_tab_action))
                    .on_action(cx.listener(Self::terminal_close_tab_action))
                    .on_action(cx.listener(Self::terminal_split_right_action))
                    .on_action(cx.listener(Self::terminal_split_down_action))
                    .on_action(cx.listener(Self::terminal_toggle_pane_zoom_action))
                    .on_action(cx.listener(Self::terminal_focus_pane_left_action))
                    .on_action(cx.listener(Self::terminal_focus_pane_right_action))
                    .on_action(cx.listener(Self::terminal_focus_pane_up_action))
                    .on_action(cx.listener(Self::terminal_focus_pane_down_action))
                    .on_action(cx.listener(Self::terminal_focus_prev_pane_action))
                    .on_action(cx.listener(Self::terminal_focus_next_pane_action))
                    .on_action(cx.listener(Self::terminal_resize_pane_left_action))
                    .on_action(cx.listener(Self::terminal_resize_pane_right_action))
                    .on_action(cx.listener(Self::terminal_resize_pane_up_action))
                    .on_action(cx.listener(Self::terminal_resize_pane_down_action))
                    .on_action(cx.listener(Self::terminal_equalize_splits_action))
                    .on_action(cx.listener(Self::terminal_prev_tab_action))
                    .on_action(cx.listener(Self::terminal_next_tab_action))
                    .on_action(cx.listener(|this, _: &TerminalSelectTab1, window, cx| {
                        this.terminal_select_tab_slot(1, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &TerminalSelectTab2, window, cx| {
                        this.terminal_select_tab_slot(2, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &TerminalSelectTab3, window, cx| {
                        this.terminal_select_tab_slot(3, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &TerminalSelectTab4, window, cx| {
                        this.terminal_select_tab_slot(4, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &TerminalSelectTab5, window, cx| {
                        this.terminal_select_tab_slot(5, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &TerminalSelectTab6, window, cx| {
                        this.terminal_select_tab_slot(6, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &TerminalSelectTab7, window, cx| {
                        this.terminal_select_tab_slot(7, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &TerminalSelectTab8, window, cx| {
                        this.terminal_select_tab_slot(8, window, cx);
                    }))
                    .on_action(cx.listener(|this, _: &TerminalSelectTab9, window, cx| {
                        this.terminal_select_tab_slot(9, window, cx);
                    }))
            })
            .child(header)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .pl(px(left_inset))
                    .pr(tokens::size::window_edge_inset())
                    .pb(tokens::size::window_edge_inset())
                    .flex()
                    .flex_col()
                    .child(content_surface),
            )
            .children(toast)
            .when(self.sidebar_visible, |element| {
                element.child(self.render_panel_resize_handle(
                    "sidebar-resize-handle",
                    PanelResizeTarget::Sidebar,
                    cx,
                ))
            })
    }

    fn render_chat_body(&mut self, window: &Window, cx: &mut Context<Self>) -> Div {
        let empty = should_render_empty_state(self.selected_session());
        let permission = self.render_permission(cx);
        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(if empty {
                let width = self.chat_viewport_width(window);
                let repositories = if self.right_panel_visible || self.right_panel_slide.is_some() {
                    None
                } else {
                    self.render_repository_card(
                        repository_card::CardSite::Greeting,
                        (width - 2.0 * tokens::space::XL).min(CONTENT_MAX_WIDTH),
                        window,
                        cx,
                    )
                };
                self.render_empty_state(width, repositories, window, cx)
                    .into_any_element()
            } else {
                self.transcript_pane
                    .clone()
                    .cached(StyleRefinement::default().flex_1().min_h(px(0.0)).w_full())
                    .into_any_element()
            })
            .children(permission)
            .when(self.selected_project().is_some(), |element| {
                element
                    .children(self.render_queued_messages(cx))
                    .child(self.render_composer(window, cx))
                    .child(self.render_workspace_footer(cx))
            })
    }

    fn render_right_panel_slot(&self, panels: PanelFrame) -> Div {
        div()
            .h_full()
            .flex_none()
            .w(px(panels.right_panel))
            .flex()
            .relative()
            .when(panels.right_panel_sliding, |element| {
                element.overflow_hidden()
            })
            // Pinned to the window's right edge, so the panel is uncovered
            // from that edge inward rather than dragged across the screen.
            .child(
                self.right_panel_pane.clone().cached(
                    StyleRefinement::default()
                        .absolute()
                        .top_0()
                        .right_0()
                        .w(px(panels.right_panel_content))
                        .h_full(),
                ),
            )
    }

    /// Horizontal chrome taken by the floating main card's outer insets and
    /// 1px hairline border on each side.
    pub(super) fn main_card_horizontal_inset(&self, sidebar_width: f32) -> f32 {
        let left_inset = (tokens::size::WINDOW_EDGE_INSET - sidebar_width).max(0.0);
        left_inset + tokens::size::WINDOW_EDGE_INSET + 2.0
    }

    /// Width left for the chat column once the panels and floating card insets
    /// take theirs — the widths they are painted at this frame, so a transcript
    /// measured mid-slide matches the column it is laid out in.
    pub(super) fn chat_viewport_width(&self, window: &Window) -> f32 {
        (f32::from(window.viewport_size().width)
            - self.sidebar_rendered_width
            - self.right_panel_rendered_width
            - self.main_card_horizontal_inset(self.sidebar_rendered_width))
        .max(1.0)
    }

    /// [`LauncherPane`] delegate for the shared layout sidebar island.
    pub(super) fn sidebar_pane_content(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (sidebar_width, _) = self.effective_panel_widths(window);
        let (header, body) = if self.is_settings_route() {
            (
                self.render_settings_sidebar_header(cx).into_any_element(),
                self.render_settings_sidebar_body(cx).into_any_element(),
            )
        } else {
            (
                self.render_sidebar_header(cx).into_any_element(),
                self.render_sidebar_body(window, cx).into_any_element(),
            )
        };
        sidebar_ui::SidebarShell::new(sidebar_width)
            .titlebar(self.render_layout_titlebar(window, cx))
            .header(header)
            .body(body)
            .footer(self.render_sidebar_footer(cx))
            .into_any_element()
    }

    /// [`LauncherPane`] delegate for the transcript island.
    pub(super) fn transcript_pane_content(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let chat_viewport_width = self.chat_viewport_width(window);
        // The transcript's own element sizes itself with `flex_1`, which only
        // stretches inside a flex parent. A cached pane lays its content out
        // as a root, so give it that parent here or its height collapses to
        // the zero flex basis.
        div()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .child(self.render_transcript(window, chat_viewport_width, cx))
            .into_any_element()
    }

    /// [`LauncherPane`] delegate for the right-panel island.
    pub(super) fn right_panel_pane_content(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (_, right_panel_width) = self.effective_panel_widths(window);
        self.render_right_panel(right_panel_width, window, cx)
            .into_any_element()
    }

    /// Measure live frame rate by counting renders over a sliding one-second
    /// window and keep requesting animation frames so the counter stays current.
    fn tick_fps(&mut self, window: &Window) {
        let now = Instant::now();
        self.fps_frame_count = self.fps_frame_count.saturating_add(1);
        if now.duration_since(self.fps_last_frame) >= Duration::from_secs(1) {
            self.fps_value = self.fps_frame_count as u32;
            self.fps_frame_count = 0;
            self.fps_last_frame = now;
        }
        window.request_animation_frame();
    }
}

impl Render for Launcher {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Panel geometry first: the browser sync right below reads whether a
        // panel is mid-slide, and settling here rather than at the point of
        // use keeps the pane islands and the transcript on one set of widths.
        launcher_diagnostics::rendered(window.is_window_active());
        let panels = self.settle_panel_slides(window);
        if panels.sliding {
            // The manual drive for the width tweens — the same scheduling
            // `with_animation` would do, minus its element-id keying.
            window.request_animation_frame();
        }
        if let Some(command) = self.pending_window_command.take() {
            self.drain_pending_window_command(command, window, cx);
        }
        // Settle whether each native browser webview belongs on screen this
        // frame — it floats above everything GPUI paints. Runs after pending
        // window commands so a dialog opened by a slash command occludes the
        // webview on the very first frame.
        self.sync_native_surfaces(window, cx);
        if self.fps_counter_visible {
            self.tick_fps(window);
        }
        // Re-armed every frame this window shows relative time labels; parks
        // while settings navigation hides them and while the window isn't
        // drawing at all.
        if !self.is_settings_route() {
            self.schedule_time_label_wake(cx);
        }

        let theme = Theme::current(cx);
        let on_chat_route = self.active_page.is_none();
        let computer_use = on_chat_route
            .then(|| self.render_computer_use_overlay(window, cx))
            .flatten();
        let command_palette = self.render_command_palette(window, cx);
        let commit_dialog = self.render_commit_dialog(cx);
        let goal_dialog = self.render_goal_dialog(window, cx);
        let host_picker = self.render_host_picker(window, cx);
        let provider_editor = self.render_provider_editor_modal(cx);
        let image_preview = self.render_image_preview(cx);
        let task_switcher = self.render_task_switcher(window, cx);
        let toast = self.render_active_toast(cx);

        let content = div()
            .key_context("Launcher")
            .on_action(cx.listener(Self::close_window_or_right_panel_tab_action))
            .on_action(cx.listener(Self::new_session_action))
            .on_action(cx.listener(Self::new_project_action))
            .on_action(cx.listener(Self::open_settings_action))
            .on_action(cx.listener(Self::toggle_sidebar_action))
            .on_action(cx.listener(Self::toggle_right_panel_action))
            .on_action(cx.listener(Self::toggle_command_palette_action))
            .on_action(cx.listener(Self::open_resume_picker_action))
            .on_action(cx.listener(Self::toggle_fps_counter_action))
            .on_action(cx.listener(Self::navigate_back_action))
            .on_action(cx.listener(Self::navigate_forward_action))
            .on_action(cx.listener(Self::switch_task_forward_action))
            .on_action(cx.listener(Self::switch_task_backward_action))
            .on_action(cx.listener(Self::select_first_task_action))
            .on_action(cx.listener(Self::select_last_task_action))
            .on_action(cx.listener(Self::confirm_task_switch_action))
            .on_action(cx.listener(Self::cancel_task_switch_action))
            .on_action(cx.listener(Self::focus_composer_action))
            .on_action(cx.listener(Self::cancel_turn_action))
            .when(on_chat_route, |shell| {
                shell
                    .on_action(cx.listener(Self::toggle_model_picker_action))
                    .on_action(cx.listener(Self::toggle_usage_panel_action))
                    .on_action(cx.listener(Self::save_right_panel_file_action))
                    .on_action(cx.listener(Self::copy_selection_action))
                    .on_action(cx.listener(Self::open_find_action))
                    .on_action(cx.listener(Self::open_find_replace_action))
                    .on_action(cx.listener(Self::close_find_action))
                    .on_action(cx.listener(Self::find_next_action))
                    .on_action(cx.listener(Self::find_previous_action))
                    .on_action(cx.listener(Self::toggle_find_case_action))
                    .on_action(cx.listener(Self::toggle_find_whole_word_action))
                    .on_action(cx.listener(Self::toggle_find_regex_action))
                    .on_action(cx.listener(Self::replace_all_matches_action))
            })
            .on_modifiers_changed(cx.listener(Self::task_switcher_modifiers_changed))
            .capture_any_mouse_down(cx.listener(Self::navigation_mouse_down))
            .on_mouse_move(cx.listener(Self::resize_panel_mouse_move))
            .capture_any_mouse_up(cx.listener(Self::finish_panel_resize))
            .size_full()
            .relative()
            .flex()
            .bg(theme.sidebar)
            .text_color(theme.text)
            .font(crate::assets::sans_font())
            // Both panels slide through a container that narrows while their
            // content keeps its full width and is clipped: the sidebar and the
            // right panel never reflow on the way in or out, and their bounds
            // stay put so only the clip moves.
            .children(self.render_layout_sidebar(panels))
            .child(self.render_main_slot(panels, toast, window, cx))
            .when(panels.right_panel > 0.0, |root| {
                root.child(self.render_right_panel_slot(panels))
            })
            .children(computer_use)
            .children(command_palette)
            .children(commit_dialog)
            .children(goal_dialog)
            .children(host_picker)
            .children(provider_editor)
            .children(image_preview)
            .children(self.render_path_downloads(theme, cx))
            .children(task_switcher)
            .into_any_element();

        self.render_window_frame(content, window, cx)
    }
}

impl Launcher {
    /// Arm the dismiss timer and build the floating toast layer, if a toast
    /// is active. Every full-window surface (workspace and settings alike)
    /// must include this, or a toast raised there stays invisible until the
    /// user navigates away.
    fn render_active_toast(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.start_toast_dismiss_timer(cx);
        let toast = self
            .toast
            .as_ref()
            .map(|toast| (toast.message.clone(), toast.tone, toast.id));
        toast.map(|(message, tone, generation)| {
            self.render_toast(message, tone, generation, cx)
                .into_any_element()
        })
    }

    fn render_toast(
        &self,
        message: String,
        tone: ToastTone,
        generation: u64,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current(cx);
        let (status_icon, status_color, badge_bg, border_color) = match tone {
            ToastTone::Error => (
                "icons/octagon-alert.svg",
                theme.danger,
                Some(theme.danger_soft),
                theme.danger_border(),
            ),
            ToastTone::Warning => (
                "icons/alert.svg",
                theme.warning,
                Some(theme.warning_soft()),
                theme.warning_border(),
            ),
            ToastTone::Success => (
                "icons/check.svg",
                theme.success,
                Some(theme.success_soft()),
                theme.success_border(),
            ),
            ToastTone::Default => (
                "icons/info.svg",
                theme.text_secondary,
                None,
                theme.border_strong,
            ),
        };
        let palette = MarkdownPalette::from_theme(&theme);
        let text_ctx = MarkdownCtx::new(
            format!("toast-{generation}"),
            &palette,
            self.scaled_markdown_metrics(MarkdownMetrics::COMPACT),
            self.toast_selection.clone(),
        );
        let message = md::render::plain_text(
            message,
            md::render::SANS_FAMILY,
            FontWeight::NORMAL,
            theme.text,
            &text_ctx,
        );
        let dismiss = div()
            .id(SharedString::from(format!("dismiss-toast-{generation}")))
            .tab_index(0)
            .size(tokens::size::control_sm())
            .flex_none()
            .rounded(tokens::radius::sm())
            .border_1()
            .border_color(gpui::transparent_black())
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .focus_visible(|style| style.border_color(theme.accent))
            .hover(|element| element.bg(theme.overlay))
            .active(|element| element.bg(theme.overlay_strong))
            .tooltip(Tooltip::text(tr!("common.dismiss_notification")))
            .child(icon(
                "icons/x.svg",
                tokens::size::ICON_SM,
                theme.text_tertiary,
            ))
            .on_click(cx.listener(|this, _, _, cx| {
                this.hide_toast();
                cx.notify();
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space" | "escape") {
                    this.hide_toast();
                    cx.notify();
                    cx.stop_propagation();
                }
            }));

        div()
            .id(SharedString::from(format!("toast-layer-{generation}")))
            .absolute()
            .left_0()
            .top(px(tokens::size::TITLEBAR_HEIGHT + 8.0))
            .w_full()
            .px(px(20.0))
            .flex()
            .justify_center()
            .child(
                div()
                    .id(SharedString::from(format!("toast-{generation}")))
                    .occlude()
                    .max_w(px(560.0))
                    .min_w_0()
                    .px(tokens::space::md())
                    .py(tokens::space::sm())
                    .rounded(tokens::radius::md())
                    .border_1()
                    .border_color(border_color)
                    .bg(theme.raised)
                    .flex()
                    .items_center()
                    .gap(tokens::space::sm())
                    .text_size(tokens::font::body())
                    .line_height(tokens::font::body_line())
                    .text_color(theme.text)
                    .on_hover(cx.listener(|this, hovering: &bool, _, cx| {
                        this.set_toast_hovered(*hovering, cx);
                    }))
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(md::render::frame_reset(self.toast_selection.clone()))
                    .child(
                        div()
                            .size(px(22.0))
                            .flex_none()
                            .rounded(tokens::radius::sm())
                            .when_some(badge_bg, |badge, bg| badge.bg(bg))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(status_icon, 13.0, status_color)),
                    )
                    .child(div().flex_1().min_w_0().whitespace_normal().child(message))
                    .child(dismiss)
                    .child(self.toast_selection_input()),
            )
            // Keep the toast top-centered just beneath Launcher's titlebar.
            // GPUI's animation path honors the system reduce-motion preference
            // and resolves immediately.
            .with_animation(
                SharedString::from(format!("toast-enter-{generation}")),
                Animation::new(TOAST_ANIMATION_DURATION).with_easing(ease_out_quint()),
                |element, delta| {
                    element
                        .top(px(tokens::size::TITLEBAR_HEIGHT + 8.0 * delta))
                        .opacity(0.4 + 0.6 * delta)
                },
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unloaded_history_never_renders_the_new_task_prompt() {
        let mut stored = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        stored.detail_loaded = false;

        assert!(!should_render_empty_state(Some(&stored)));

        let draft = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        assert!(should_render_empty_state(Some(&draft)));
        assert!(should_render_empty_state(None));
    }
}
