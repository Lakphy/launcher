use super::*;

mod controls;

pub(super) fn page_title(page: AppPage) -> String {
    match page {
        AppPage::General => tr!("settings.general"),
        AppPage::Provider(kind) => kind.display_name().to_owned(),
        AppPage::Usage => tr!("settings.usage"),
        AppPage::Quota => tr!("settings.quota"),
        AppPage::Terminal => tr!("right_panel.terminal"),
        AppPage::Daemon => tr!("settings.daemon"),
        AppPage::ComputerUse => tr!("settings.computer_use"),
        AppPage::Appearance => tr!("settings.appearance"),
    }
}

impl Launcher {
    pub(super) fn window_drag_region(
        &self,
        region: Stateful<Div>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        // Windows drags from the hit test, not from a mouse-move handler:
        // `DefWindowProc` moves the window once the region reports itself as
        // caption, and performs the user's configured double-click action.
        #[cfg(target_os = "windows")]
        let region = region.window_control_area(gpui::WindowControlArea::Drag);

        region
            .on_click(|event, window, _| {
                if event.click_count() == 2 {
                    crate::platform::titlebar_double_click(window);
                }
            })
            .on_mouse_down_out(cx.listener(|this, _, _, _| {
                this.header_drag_armed = false;
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.header_drag_armed = true;
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| {
                    this.header_drag_armed = false;
                }),
            )
            .on_mouse_move(cx.listener(|this, _, window, _| {
                if this.header_drag_armed {
                    this.header_drag_armed = false;
                    crate::platform::start_window_move(window);
                }
            }))
    }

    pub(super) fn render_fps_counter(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        let fps = self.fps_value;
        let dot = if fps == 0 {
            theme.text_ghost
        } else if fps >= 55 {
            theme.success
        } else if fps >= 30 {
            theme.warning
        } else {
            theme.danger
        };
        div()
            .flex_none()
            .h(px(26.0))
            .px(px(6.0))
            .flex()
            .items_center()
            .gap(px(5.0))
            .text_size(tokens::font::subhead())
            .line_height(sp(0.0))
            .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot))
            .child(
                div()
                    .text_color(theme.text_tertiary)
                    .font_family(crate::md::render::MONO_FAMILY)
                    .child(SharedString::from(format!("{fps} FPS"))),
            )
    }

    fn render_sidebar_toggle(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = Theme::current(cx);
        toolbar_icon_button("toggle-sidebar", "icons/panel-left.svg", theme)
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.set_sidebar_visible(!this.sidebar_visible, cx);
            }))
    }

    fn render_history_button(
        &self,
        id: &'static str,
        icon_path: &'static str,
        enabled: bool,
        navigate_back: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        div()
            .id(id)
            .size(tokens::size::toolbar_button())
            .flex_none()
            .rounded(tokens::radius::sm())
            .border_1()
            .border_color(gpui::transparent_black())
            .flex()
            .items_center()
            .justify_center()
            .focus_visible(|style| style.border_color(theme.accent))
            .when(!enabled, |element| element.cursor_default().opacity(0.35))
            .when(enabled, |element| {
                element
                    .cursor_pointer()
                    .hover(|element| element.bg(theme.overlay))
                    .active(|element| element.bg(theme.overlay_strong))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        if navigate_back {
                            this.navigate_back_action(&NavigateBack, window, cx);
                        } else {
                            this.navigate_forward_action(&NavigateForward, window, cx);
                        }
                    }))
            })
            .child(icon(icon_path, tokens::size::ICON_MD, theme.text_secondary))
    }

    fn render_command_palette_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = Theme::current(cx);
        toolbar_icon_button("open-command-palette", "icons/search.svg", theme)
            .tab_index(0)
            .tooltip(Tooltip::text(tr!("sidebar.search")))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(|this, _, window, cx| {
                cx.stop_propagation();
                this.toggle_command_palette_action(&ToggleCommandPalette, window, cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.toggle_command_palette_action(&ToggleCommandPalette, window, cx);
                    cx.stop_propagation();
                }
            }))
    }

    /// Leading window chrome cluster shared identically between the layout
    /// sidebar titlebar and the main titlebar (when the sidebar is collapsed),
    /// so every button stays locked to the exact same coordinates across
    /// sidebar toggles and route changes.
    pub(super) fn render_titlebar_nav_cluster(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .h_full()
            .flex_none()
            .flex()
            .items_center()
            .children(self.render_client_window_controls(
                super::window_chrome::WindowControlSide::Left,
                window,
                cx,
            ))
            .child(
                self.window_drag_region(
                    div()
                        .id("titlebar-traffic-light-drag-region")
                        .w(px(TRAFFIC_LIGHT_CLEARANCE))
                        .h_full()
                        .flex_none(),
                    cx,
                ),
            )
            .child(self.render_sidebar_toggle(cx))
            .child(
                div()
                    .ml(px(4.0))
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .child(self.render_history_button(
                        "navigate-back",
                        "icons/arrow-left.svg",
                        self.active_page.is_some() || !self.session_navigation.back.is_empty(),
                        true,
                        cx,
                    ))
                    .child(self.render_history_button(
                        "navigate-forward",
                        "icons/arrow-right.svg",
                        self.active_page.is_none() && !self.session_navigation.forward.is_empty(),
                        false,
                        cx,
                    )),
            )
            .child(
                div()
                    .ml(px(4.0))
                    .flex_none()
                    .child(self.render_command_palette_button(cx)),
            )
    }

    /// Compact 36 pt titlebar for the shared left layout sidebar (chat,
    /// dashboards, and settings). Sits transparently over the window's native
    /// frosted glass shell.
    pub(super) fn render_layout_titlebar(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id("sidebar-titlebar")
            .h(tokens::size::titlebar_height())
            .flex_none()
            .flex()
            .items_center()
            .child(self.render_titlebar_nav_cluster(window, cx))
            .child(self.window_drag_region(
                div().id("sidebar-titlebar-drag-region").h_full().flex_1(),
                cx,
            ))
    }

    /// Unified 36 pt transparent titlebar for every main route (Chat and all
    /// `AppPage`s). Keeps all toolbar controls `WINDOW_EDGE_INSET` (4 pt) from
    /// the top and right window edges — matching the floating main card margin.
    pub(super) fn render_main_titlebar(
        &self,
        page: Option<AppPage>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        if page == Some(AppPage::Terminal) {
            return self.render_terminal_page_titlebar(window, cx);
        }
        let theme = Theme::current(cx);
        let on_chat = page.is_none();
        let (title, agent_preset_label) = match page {
            Some(page) => (page_title(page), None),
            None => {
                let session = self.selected_session();
                let title = session
                    .map(super::sidebar::localized_session_title)
                    .unwrap_or_else(|| tr!("session.new_task"));
                let preset = session
                    .filter(|session| {
                        session.provider == ProviderKind::DeepSeek && session.has_started()
                    })
                    .and_then(|session| self.agent_preset_label_for_session(session));
                (title, preset)
            }
        };
        let show_right_window_controls = !on_chat || !self.right_panel_visible;
        let right_window_controls = show_right_window_controls
            .then(|| {
                self.render_client_window_controls(
                    super::window_chrome::WindowControlSide::Right,
                    window,
                    cx,
                )
            })
            .flatten();

        // While the sidebar is open, steady-state title alignment matches the
        // floating card's 14 pt top-left corner curve; mid-slide it smoothly
        // clears the native traffic lights. When the sidebar is collapsed, the
        // shared nav cluster leads directly and the title follows after an 8 pt
        // gap.
        let title_left_inset = if self.sidebar_visible {
            px(14.0 + (TRAFFIC_LIGHT_CLEARANCE - self.sidebar_rendered_width).max(0.0))
        } else {
            px(8.0)
        };

        div()
            .id("window-header")
            .h(tokens::size::titlebar_height())
            .flex_none()
            .flex()
            .items_center()
            .pr(tokens::size::window_edge_inset())
            .when(!self.sidebar_visible, |bar| {
                bar.child(self.render_titlebar_nav_cluster(window, cx))
            })
            .child(
                self.window_drag_region(
                    div()
                        .id("header-title-drag-region")
                        .h_full()
                        .min_w_0()
                        .flex_shrink(1.0)
                        .pl(title_left_inset)
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(tokens::font::body())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text)
                                .child(SharedString::from(title)),
                        )
                        .children(agent_preset_label.map(|label| {
                            div()
                                .h(px(22.0))
                                .max_w(px(180.0))
                                .px(px(7.0))
                                .rounded(tokens::radius::sm())
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(tokens::space::xs())
                                .bg(theme.overlay)
                                .text_size(tokens::font::caption())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text_secondary)
                                .child(icon(
                                    "icons/bot.svg",
                                    tokens::size::ICON_XS,
                                    theme.text_tertiary,
                                ))
                                .child(div().min_w_0().truncate().child(SharedString::from(label)))
                        })),
                    cx,
                ),
            )
            .child(
                self.window_drag_region(
                    div().id("header-center-drag-region").h_full().flex_1(),
                    cx,
                ),
            )
            .when(on_chat, |bar| {
                bar.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(self.render_session_controls(cx))
                        .when(!self.right_panel_visible, |controls| {
                            controls
                                .when(self.fps_counter_visible, |controls| {
                                    controls.child(self.render_fps_counter(cx))
                                })
                                .child(self.render_right_panel_toggle(cx))
                        }),
                )
            })
            .children(right_window_controls)
    }
}
