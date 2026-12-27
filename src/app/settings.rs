use super::*;
use gpui_component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};

const SETTINGS_CONTENT_MAX_WIDTH: f32 = 760.0;

/// The Usage page is a dashboard, not a form; it mirrors T3 Code's wide
/// two-column layout and needs the extra room for the chart.
const SETTINGS_USAGE_MAX_WIDTH: f32 = 1024.0;

/// The sidebar's top-level non-provider rows in display order.
const SETTINGS_PAGES: [(AppPage, &str, &str); 4] = [
    (AppPage::General, "settings.general", "icons/settings.svg"),
    (
        AppPage::Appearance,
        "settings.appearance",
        "icons/appearance.svg",
    ),
    (AppPage::Daemon, "settings.daemon", "icons/server.svg"),
    (
        AppPage::ComputerUse,
        "settings.computer_use",
        "icons/cursor-spark.svg",
    ),
];

/// The visible settings sidebar rows in display order.
pub(super) fn visible_settings_pages() -> impl Iterator<Item = (AppPage, String, &'static str)> {
    SETTINGS_PAGES
        .into_iter()
        .filter(|(page, ..)| page.is_visible_in_navigation())
        .map(|(page, label_key, icon)| (page, crate::i18n::translate(label_key), icon))
}

/// Fixed sets of mutually exclusive settings. Let Kit own the popup, keyboard
/// selection, and trigger focus. Keep the selected value in Launcher.
pub(super) fn choice_menu<V: 'static, T: Copy + PartialEq + 'static>(
    trigger: gpui_component::button::Button,
    title: String,
    selected: T,
    options: &'static [T],
    label: fn(T) -> String,
    cx: &mut Context<V>,
    select: fn(&mut V, T, &mut Window, &mut Context<V>),
) -> AnyElement {
    let weak = cx.weak_entity();
    let current = label(selected);
    ChoiceMenu {
        trigger: trigger
            .accessibility_label(format!("{title}: {current}"))
            .label(current)
            .dropdown_caret(true),
        build: Rc::new(move |menu| {
            options
                .iter()
                .fold(menu.accessibility_label(title.clone()), |menu, &option| {
                    let weak = weak.clone();
                    menu.item(
                        PopupMenuItem::new(label(option))
                            .checked(option == selected)
                            .on_click(move |_, window, cx| {
                                let _ =
                                    weak.update(cx, |this, cx| select(this, option, window, cx));
                            }),
                    )
                })
                .scrollable(true)
        }),
    }
    .into_any_element()
}

#[derive(IntoElement)]
struct ChoiceMenu {
    trigger: gpui_component::button::Button,
    build: Rc<dyn Fn(PopupMenu) -> PopupMenu>,
}

impl gpui::RenderOnce for ChoiceMenu {
    fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        // Kit caches a popup while open. Only retain a weak reference in
        // the trigger's window so a redraw never loses the keyboard target.
        let id = self
            .trigger
            .interactivity()
            .element_id
            .clone()
            .expect("button id");
        let open = window.use_keyed_state(id, cx, |_, _| None::<WeakEntity<PopupMenu>>);
        let build = self.build;
        let dropdown = self
            .trigger
            .dropdown_menu_with_anchor(gpui::Anchor::TopRight, {
                let build = build.clone();
                let open = open.clone();
                move |menu, _, cx| {
                    let weak = cx.weak_entity();
                    open.update(cx, |slot, _| *slot = Some(weak));
                    build(menu)
                }
            });

        div()
            .flex_none()
            .child(dropdown)
            .on_key_down(move |event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                let key = match event.keystroke.key.as_str() {
                    "home" => "down",
                    "end" => "up",
                    "space" => "enter",
                    _ => return,
                };
                let Some(menu) = open.read(cx).as_ref().and_then(WeakEntity::upgrade) else {
                    return;
                };
                if !menu.focus_handle(cx).is_focused(window) {
                    return;
                }
                // PopupMenu starts without a highlighted row. Reset that
                // cursor for Home/End, then use its own first Down/Up action.
                // Space confirms the highlighted item just like Enter.
                let (bindings, _) = cx.key_bindings().borrow().bindings_for_input(
                    &[gpui::Keystroke::parse(key).unwrap()],
                    &window.context_stack(),
                );
                let Some(binding) = bindings.first() else {
                    return;
                };
                if key != "enter" {
                    menu.update(cx, |menu, cx| {
                        menu.rebuild(window, cx, |menu, _, _| build(menu))
                    });
                }
                window.dispatch_action(binding.action().boxed_clone(), cx);
                cx.stop_propagation();
            })
    }
}

impl Launcher {
    /// Top action slot for the shared left sidebar while a settings route is
    /// active. Shell geometry, titlebar, section gap, and footer live in
    /// `crate::ui::sidebar::SidebarShell` via `render.rs`.
    pub(super) fn render_settings_sidebar_header(&self, cx: &mut Context<Self>) -> Div {
        let theme = Theme::current(cx);
        sidebar_ui::nav_list().child(
            sidebar_ui::nav_item(
                "settings-back",
                "icons/arrow-left.svg",
                tr!("settings.back"),
                false,
                &theme,
            )
            .on_activation(cx, |this, window, cx| {
                this.provider_page.reset_transient_state();
                this.pending_window_command = None;
                this.active_page = None;
                this.clear_selected_session_unread();
                let focus_handle = this.composer_focus(cx);
                window.focus(&focus_handle, cx);
                cx.notify();
            }),
        )
    }

    /// Scrollable settings navigation rendered inside the shared left sidebar
    /// body slot. Lists general settings followed by every coding-agent
    /// provider as a direct page entry.
    pub(super) fn render_settings_sidebar_body(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let current_page = self.active_page.unwrap_or(AppPage::General);
        let mut navigation = sidebar_ui::nav_list();

        for (page, label, icon_path) in visible_settings_pages() {
            let selected = current_page == page;
            navigation = navigation.child(
                sidebar_ui::nav_item(page.sidebar_item_id(), icon_path, label, selected, &theme)
                    .on_activation(cx, move |this, _, cx| {
                        this.open_page(page, cx);
                    }),
            );
        }

        let checking = self.server.provider_detection_remaining > 0;
        let refresh_icon: AnyElement = if checking {
            spinner(tokens::size::ICON_XS, theme.text_tertiary).into_any_element()
        } else {
            icon(
                "icons/rotate-cw.svg",
                tokens::size::ICON_XS,
                theme.text_tertiary,
            )
            .into_any_element()
        };
        let providers_header = div()
            .mt(px(14.0))
            .mb(px(4.0))
            .px(px(sidebar_ui::NAV_ITEM_PADDING_X))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .child(
                div()
                    .text_size(tokens::font::caption())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_tertiary)
                    .child(tr!("settings.providers")),
            )
            .child(
                button(
                    "settings-sidebar-refresh-providers",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    checking,
                    &theme,
                )
                .compact()
                .size(tokens::size::control_xs())
                .p_0()
                .flex_none()
                .accessibility_label(format!(
                    "{} · {}",
                    tr!("settings.providers"),
                    tr!("common.refresh")
                ))
                .tooltip(if checking {
                    tr!("common.checking")
                } else {
                    tr!("common.refresh")
                })
                .child(refresh_icon)
                .on_activation(cx, |this, _, cx| {
                    this.refresh_provider_detection(None);
                    cx.notify();
                }),
            );

        let mut enabled_providers = Vec::new();
        let mut disabled_providers = Vec::new();
        let mut uninstalled_providers = Vec::new();
        for kind in ProviderKind::ALL {
            let installed = self
                .provider_probe(kind)
                .is_some_and(|probe| probe.installed);
            if !installed {
                uninstalled_providers.push(kind);
            } else if self.server.state.disabled_providers.contains(&kind) {
                disabled_providers.push(kind);
            } else {
                enabled_providers.push(kind);
            }
        }

        let mut build_provider_row = |kind: ProviderKind, dimmed_opacity: f32, muted: bool| {
            let page = AppPage::Provider(kind);
            let selected = current_page == page;
            let foreground = if selected {
                theme.text
            } else if muted {
                theme.text_tertiary
            } else {
                theme.text_secondary
            };
            let mark_opacity = if selected { 1.0 } else { dimmed_opacity };

            div()
                .id(page.sidebar_item_id())
                .role(gpui::Role::Button)
                .aria_label(kind.display_name())
                .aria_selected(selected)
                .tab_index(0)
                .w_full()
                .min_w_0()
                .h(px(tokens::size::ROW_STANDARD))
                .flex_none()
                .px(px(sidebar_ui::NAV_ITEM_PADDING_X))
                .rounded(tokens::radius::sm())
                .border_1()
                .border_color(gpui::transparent_black())
                .flex()
                .items_center()
                .gap(tokens::space::sm())
                .cursor_pointer()
                .text_size(tokens::font::body())
                .line_height(tokens::font::body_line())
                .when(selected, |el| el.font_weight(FontWeight::MEDIUM))
                .text_color(foreground)
                .focus_visible(|style| style.border_color(theme.accent))
                .when(selected, |el| el.bg(theme.sidebar_item_background))
                .when(!selected, |el| {
                    el.hover(|el| el.bg(theme.sidebar_item_hover))
                })
                .active(|el| el.bg(theme.sidebar_item_active))
                .child(
                    div()
                        .size(tokens::size::control_xs())
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(provider_brand_mark(
                            kind,
                            tokens::size::ICON_MD,
                            mark_opacity,
                            &theme,
                        )),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(kind.display_name()),
                )
                .on_activation(cx, move |this, _, cx| {
                    this.open_page(page, cx);
                })
        };

        let mut enabled_list = sidebar_ui::nav_list();
        for kind in enabled_providers {
            enabled_list = enabled_list.child(build_provider_row(kind, 1.0, false));
        }

        let disabled_section = (!disabled_providers.is_empty()).then(|| {
            let mut list = sidebar_ui::nav_list();
            for kind in disabled_providers {
                list = list.child(build_provider_row(kind, 0.55, true));
            }
            div()
                .mt(px(12.0))
                .flex()
                .flex_col()
                .child(
                    div()
                        .mb(px(4.0))
                        .px(px(sidebar_ui::NAV_ITEM_PADDING_X))
                        .text_size(tokens::font::caption())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_ghost)
                        .child(tr!("provider_page.sidebar_disabled")),
                )
                .child(list)
        });

        let uninstalled_section = (!uninstalled_providers.is_empty()).then(|| {
            let mut list = sidebar_ui::nav_list();
            for kind in uninstalled_providers {
                list = list.child(build_provider_row(kind, 0.38, true));
            }
            div()
                .mt(px(12.0))
                .flex()
                .flex_col()
                .child(
                    div()
                        .mb(px(4.0))
                        .px(px(sidebar_ui::NAV_ITEM_PADDING_X))
                        .text_size(tokens::font::caption())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_ghost)
                        .child(tr!("provider_page.sidebar_not_installed")),
                )
                .child(list)
        });

        let scrolled = self.settings_sidebar_scroll.offset().y < px(-0.5);
        sidebar_ui::scroll_body(
            "settings-sidebar-scroll",
            scrolled,
            div()
                .id("settings-sidebar-viewport")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.settings_sidebar_scroll)
                .px(px(sidebar_ui::PADDING_X))
                .pb(px(12.0))
                .child(navigation)
                .child(providers_header)
                .child(enabled_list)
                .children(disabled_section)
                .children(uninstalled_section),
            scrollbar::vertical(
                &self.settings_sidebar_scroll,
                &self.settings_sidebar_scrollbar,
            ),
            &theme,
        )
    }

    /// Floating surface body for every non-chat page (dashboards and settings).
    /// Mounted inside the shell's shared floating card (`main-floating-surface`),
    /// which owns the white/surface fill, rounding, hairline border, and insets.
    pub(super) fn render_page_body(
        &self,
        page: AppPage,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        // The Monthly and Projects list views own their own scrolling, so
        // their pages fill the viewport instead of riding the shared scroll
        // container.
        let fills_viewport = page == AppPage::Usage
            && matches!(
                self.usage_view,
                UsageViewMode::Monthly | UsageViewMode::Projects
            );
        // Each page body keeps its own top margin (6px on Usage, 12px on Quota,
        // 15px on settings forms); top padding normalizes them all to a uniform
        // 20px inset beneath the floating card's top border.
        let top_padding = match page {
            AppPage::Usage => px(14.0),
            AppPage::Quota => px(8.0),
            _ => px(5.0),
        };

        let inner = div()
            .w_full()
            .pt(top_padding)
            .when(page != AppPage::Quota, |el| {
                el.max_w(px(if page == AppPage::Usage {
                    SETTINGS_USAGE_MAX_WIDTH
                } else {
                    SETTINGS_CONTENT_MAX_WIDTH
                }))
                .mx_auto()
            })
            .when(fills_viewport, |element| {
                element.h_full().min_h_0().flex().flex_col()
            })
            .child(match page {
                AppPage::General => self.render_general_settings(cx),
                AppPage::Provider(_) => div().into_any_element(),
                AppPage::Usage => self.render_usage_settings(cx),
                AppPage::Quota => self.render_quota_settings(window, cx),
                AppPage::Terminal => div().into_any_element(),
                AppPage::Daemon => self.render_daemon_settings(cx),
                AppPage::ComputerUse => self.render_computer_use_settings(cx),
                AppPage::Appearance => self.render_appearance_settings(cx),
            });

        div()
            .track_focus(&self.page_focus)
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .child(
                div()
                    .id("settings-content-scroll")
                    .size_full()
                    .when(!fills_viewport, |element| {
                        element
                            .overflow_y_scroll()
                            .track_scroll(&self.settings_scroll)
                            .pb(px(48.0))
                    })
                    .when(fills_viewport, |element| {
                        element.min_h_0().flex().flex_col()
                    })
                    .px(px(32.0))
                    .child(inner),
            )
            .when(!fills_viewport, |element| {
                element.child(scrollbar::vertical(
                    &self.settings_scroll,
                    &self.settings_scrollbar,
                ))
            })
    }

    fn render_general_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let updater_available = cx
            .try_global::<crate::updater::UpdaterState>()
            .is_some_and(|updater| updater.0.is_some());
        div()
            .child(
                div()
                    .mt(px(15.0))
                    .w_full()
                    .px(px(20.0))
                    .py(px(14.0))
                    .rounded(tokens::radius::lg())
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.raised)
                    .child(
                        div()
                            .text_size(tokens::font::headline())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(tr!("settings.local_by_default")),
                    )
                    .child(
                        div()
                            .mt(px(5.0))
                            .text_size(tokens::font::subhead())
                            .line_height(sp(18.0))
                            .text_color(theme.text_secondary)
                            .child(tr!("settings.local_by_default_description")),
                    ),
            )
            .child(
                div()
                    .mt(px(15.0))
                    .w_full()
                    .min_h(px(60.0))
                    .px(px(20.0))
                    .py(px(12.0))
                    .rounded(tokens::radius::lg())
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.raised)
                    .flex()
                    .items_center()
                    .gap(px(24.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(tokens::font::headline())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(tr!("settings.render_math")),
                            )
                            .child(
                                div()
                                    .mt(px(5.0))
                                    .text_size(tokens::font::subhead())
                                    .line_height(sp(18.0))
                                    .text_color(theme.text_secondary)
                                    .child(tr!("settings.render_math_description")),
                            ),
                    )
                    .child(toggle_switch(
                        "render-math-toggle",
                        tr!("settings.render_math"),
                        self.device.read().render_math,
                        false,
                        theme,
                        cx,
                        {
                            let enabled = self.device.read().render_math;
                            move |this, _, cx| this.set_render_math(!enabled, cx)
                        },
                    )),
            )
            .when(updater_available, |column| {
                let enabled = self.automatic_updates_enabled;
                let toggle = toggle_switch(
                    "automatic-updates-toggle",
                    tr!("settings.automatic_updates"),
                    enabled,
                    false,
                    theme,
                    cx,
                    move |this, _, cx| this.set_automatic_updates_enabled(!enabled, cx),
                );
                column.child(
                    div()
                        .mt(px(15.0))
                        .w_full()
                        .min_h(px(60.0))
                        .px(px(20.0))
                        .py(px(12.0))
                        .rounded(tokens::radius::lg())
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.raised)
                        .flex()
                        .items_center()
                        .gap(px(24.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(tokens::font::headline())
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child(tr!("settings.automatic_updates")),
                                )
                                .child(
                                    div()
                                        .mt(px(5.0))
                                        .text_size(tokens::font::subhead())
                                        .line_height(sp(18.0))
                                        .text_color(theme.text_secondary)
                                        .child(tr!("settings.automatic_updates_description")),
                                ),
                        )
                        .child(toggle),
                )
            })
            .into_any_element()
    }

    fn set_automatic_updates_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.automatic_updates_enabled = enabled;
        if let Some(updater) = cx
            .try_global::<crate::updater::UpdaterState>()
            .and_then(|updater| updater.0.as_ref())
        {
            updater.set_automatically_checks_for_updates(enabled);
        }
        cx.notify();
    }

    fn render_daemon_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        if self.server.daemon.is_remote() {
            return div()
                .mt(px(15.0))
                .w_full()
                .px(px(20.0))
                .py(px(16.0))
                .rounded(tokens::radius::lg())
                .border_1()
                .border_color(theme.border)
                .bg(theme.raised)
                .child(
                    div()
                        .text_size(tokens::font::headline())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(tr!("daemon.external_title")),
                )
                .child(
                    div()
                        .mt(px(5.0))
                        .text_size(tokens::font::subhead())
                        .line_height(sp(18.0))
                        .text_color(theme.text_secondary)
                        .child(tr!("daemon.external_description")),
                )
                .child(self.service_panel(cx))
                .into_any_element();
        }

        let enabled = self.device.read().daemon_exposure.enabled;
        let pending = self.daemon_reconfigure_pending;
        let fields_dirty = self.daemon_exposure_fields_dirty(cx);
        let port = self.device.read().daemon_exposure.port;
        let websocket_url = format!("ws://{}:{port}", self.daemon_hostname);
        let token = self.device.read().daemon_exposure.token.clone();

        let exposure_toggle = toggle_switch(
            "daemon-exposure-toggle",
            tr!("daemon.expose_title"),
            enabled,
            pending,
            theme,
            cx,
            move |this, _, cx| this.set_daemon_exposure_enabled(!enabled, cx),
        );

        let apply_disabled = pending || !fields_dirty;
        let apply_button = button(
            "apply-daemon-settings",
            ButtonVariant::Secondary,
            ButtonSize::Md,
            apply_disabled,
            &theme,
        )
        .when(!apply_disabled, |element| {
            element.on_activation(cx, |this, _, cx| {
                this.apply_daemon_exposure_fields(cx);
            })
        })
        .label(if pending {
            tr!("daemon.restarting")
        } else {
            tr!("daemon.apply")
        });

        let copy_url_feedback_id = "daemon-url";
        let url_copied = self.control_was_copied(copy_url_feedback_id);
        let copy_url = websocket_url.clone();
        let copy_url_button = button(
            "copy-daemon-url",
            ButtonVariant::Secondary,
            ButtonSize::Md,
            false,
            &theme,
        )
        .child(icon(
            if url_copied {
                "icons/check.svg"
            } else {
                "icons/copy.svg"
            },
            tokens::size::ICON_SM,
            theme.text_tertiary,
        ))
        .accessibility_label(tr!("common.copy_named", name = tr!("daemon.websocket_url")))
        .child(if url_copied {
            tr!("common.copied")
        } else {
            tr!("common.copy")
        })
        .on_activation(cx, move |this, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(copy_url.clone()));
            this.show_control_copied(copy_url_feedback_id, cx);
        });

        let copy_token_feedback_id = "daemon-token";
        let token_copied = self.control_was_copied(copy_token_feedback_id);
        let click_token = token.clone();
        let token_revealed = self.daemon_token_revealed;
        let reveal_token_button =
            outlined_icon_button("reveal-daemon-token", ButtonSize::Md, false, &theme)
                .text_color(theme.text_secondary)
                .child(icon(
                    if token_revealed {
                        "icons/eye-off.svg"
                    } else {
                        "icons/eye.svg"
                    },
                    tokens::size::ICON_SM,
                    theme.text_tertiary,
                ))
                .tooltip(if token_revealed {
                    tr!("daemon.hide_token")
                } else {
                    tr!("daemon.reveal_token")
                })
                .on_activation(cx, |this, _, cx| {
                    this.daemon_token_revealed = !this.daemon_token_revealed;
                    cx.notify();
                });
        let copy_token_button = button(
            "copy-daemon-token",
            ButtonVariant::Secondary,
            ButtonSize::Md,
            false,
            &theme,
        )
        .child(icon(
            if token_copied {
                "icons/check.svg"
            } else {
                "icons/copy.svg"
            },
            tokens::size::ICON_SM,
            theme.text_tertiary,
        ))
        .accessibility_label(tr!("common.copy_named", name = tr!("daemon.token")))
        .child(if token_copied {
            tr!("common.copied")
        } else {
            tr!("common.copy")
        })
        .on_activation(cx, move |this, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(click_token.clone()));
            this.show_control_copied(copy_token_feedback_id, cx);
        });

        let regenerate_button = button(
            "regenerate-daemon-token",
            ButtonVariant::Secondary,
            ButtonSize::Md,
            pending,
            &theme,
        )
        .when(!pending, |element| {
            element.on_activation(cx, |this, _, cx| {
                this.regenerate_daemon_token(cx);
            })
        })
        .label(tr!("daemon.regenerate_token"));

        div()
            .mt(px(15.0))
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .min_h(px(66.0))
                    .px(px(20.0))
                    .py(px(13.0))
                    .rounded(tokens::radius::lg())
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.raised)
                    .flex()
                    .items_center()
                    .gap(px(24.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(7.0))
                                    .child(
                                        div()
                                            .text_size(tokens::font::headline())
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.text)
                                            .child(tr!("daemon.expose_title")),
                                    )
                                    .child({
                                        let label = if pending {
                                            tr!("daemon.status_restarting")
                                        } else if enabled {
                                            tr!("daemon.status_exposed")
                                        } else {
                                            tr!("daemon.status_local")
                                        };
                                        let chip = if enabled && !pending {
                                            tag(
                                                theme.success_soft(),
                                                theme.success,
                                                theme.success_border(),
                                            )
                                        } else {
                                            tag(theme.overlay, theme.text_tertiary, theme.border)
                                        };
                                        chip.rounded(px(9999.0)).child(label)
                                    }),
                            )
                            .child(
                                div()
                                    .mt(px(5.0))
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_size(tokens::font::subhead())
                                    .line_height(sp(18.0))
                                    .text_color(theme.text_secondary)
                                    .child(tr!("daemon.expose_description")),
                            ),
                    )
                    .child(exposure_toggle),
            )
            .when(enabled, |column| {
                column.child(self.render_web_ui_settings(cx))
            })
            .when(enabled, |column| {
                column.child(
                    div()
                        .px(px(20.0))
                        .py(px(15.0))
                        .rounded(tokens::radius::lg())
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.raised)
                        .child(
                            div()
                                .text_size(tokens::font::headline())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(tr!("daemon.connection_title")),
                        )
                        .child(
                            div()
                                .mt(px(4.0))
                                .min_w_0()
                                .whitespace_normal()
                                .text_size(tokens::font::subhead())
                                .line_height(sp(16.0))
                                .text_color(theme.text_secondary)
                                .child(tr!("daemon.connection_description")),
                        )
                        .child(
                            div()
                                .mt(px(14.0))
                                .flex()
                                .items_start()
                                .gap(px(24.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_size(tokens::font::subhead())
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.text)
                                                .child(tr!("daemon.port")),
                                        )
                                        .child(
                                            div()
                                                .mt(px(3.0))
                                                .whitespace_normal()
                                                .text_size(tokens::font::subhead())
                                                .line_height(sp(14.0))
                                                .text_color(theme.text_tertiary)
                                                .child(tr!("daemon.port_description")),
                                        ),
                                )
                                .child(
                                    div().flex_1().min_w_0().flex().justify_end().child(
                                        TextField::new(
                                            "daemon-port-field",
                                            self.daemon_port_input.clone(),
                                        )
                                        .w(px(150.0)),
                                    ),
                                ),
                        )
                        .child(
                            div()
                                .mt(px(14.0))
                                .flex()
                                .items_start()
                                .gap(px(24.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_size(tokens::font::subhead())
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.text)
                                                .child(tr!("daemon.allowed_origins")),
                                        )
                                        .child(
                                            div()
                                                .mt(px(3.0))
                                                .whitespace_normal()
                                                .text_size(tokens::font::subhead())
                                                .line_height(sp(14.0))
                                                .text_color(theme.text_tertiary)
                                                .child(tr!("daemon.allowed_origins_description")),
                                        ),
                                )
                                .child(
                                    div().flex_1().min_w_0().flex().justify_end().child(
                                        TextField::new(
                                            "daemon-origins-field",
                                            self.daemon_origins_input.clone(),
                                        )
                                        .w_full()
                                        .max_w(px(360.0)),
                                    ),
                                ),
                        )
                        .child(div().mt(px(13.0)).flex().justify_end().child(apply_button)),
                )
            })
            .when(enabled, |column| {
                column.child(
                    div()
                        .px(px(20.0))
                        .py(px(15.0))
                        .rounded(tokens::radius::lg())
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.raised)
                        .child(
                            div()
                                .text_size(tokens::font::headline())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(tr!("daemon.credentials_title")),
                        )
                        .child(
                            div()
                                .mt(px(4.0))
                                .min_w_0()
                                .whitespace_normal()
                                .text_size(tokens::font::subhead())
                                .line_height(sp(16.0))
                                .text_color(theme.text_secondary)
                                .child(tr!("daemon.credentials_description")),
                        )
                        .child(
                            div()
                                .mt(px(13.0))
                                .py(px(8.0))
                                .flex()
                                .items_center()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .w(px(80.0))
                                        .flex_none()
                                        .text_size(tokens::font::subhead())
                                        .text_color(theme.text_tertiary)
                                        .child(tr!("daemon.websocket_url")),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(crate::assets::MONO_FONT_FAMILY)
                                        .text_size(tokens::font::subhead())
                                        .text_color(theme.text)
                                        .child(SharedString::from(format!(
                                            "ws://{}:{port}",
                                            self.daemon_hostname
                                        ))),
                                )
                                .child(copy_url_button),
                        )
                        .child(
                            div()
                                .py(px(8.0))
                                .border_t_1()
                                .border_color(theme.border)
                                .flex()
                                .items_center()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .w(px(80.0))
                                        .flex_none()
                                        .text_size(tokens::font::subhead())
                                        .text_color(theme.text_tertiary)
                                        .child(tr!("daemon.token")),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(crate::assets::MONO_FONT_FAMILY)
                                        .text_size(tokens::font::subhead())
                                        .text_color(theme.text)
                                        .child(SharedString::from(if token_revealed {
                                            token.clone()
                                        } else {
                                            "••••••••••••••••••••••••••••••••".to_owned()
                                        })),
                                )
                                .child(reveal_token_button)
                                .child(copy_token_button)
                                .child(regenerate_button),
                        )
                        .child(
                            div()
                                .mt(px(7.0))
                                .px(px(10.0))
                                .py(px(8.0))
                                .rounded(tokens::radius::sm())
                                .bg(theme.inset)
                                .w_full()
                                .min_w_0()
                                .flex()
                                .gap(px(8.0))
                                .child(icon("icons/alert.svg", 13.0, theme.warning))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_size(tokens::font::subhead())
                                        .line_height(sp(15.0))
                                        .text_color(theme.text_secondary)
                                        .child(tr!("daemon.security_warning")),
                                ),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_web_ui_settings(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = Theme::current(cx);
        let enabled = self.device.read().daemon_exposure.web_ui_enabled;
        let pending = self.daemon_reconfigure_pending;
        let port = self.device.read().daemon_exposure.port;
        let network_url = format!("http://{}:{port}/", self.daemon_hostname);
        let local_url = format!("http://localhost:{port}/");
        let change_password =
            enabled && !pending && !self.daemon_web_password_input.read(cx).content().is_empty();
        let toggle = toggle_switch(
            "daemon-web-ui",
            tr!("daemon.web_enable"),
            enabled,
            pending,
            theme,
            cx,
            move |this, _, cx| this.configure_web_ui(!enabled, cx),
        );
        div()
            .px(px(20.0))
            .py(px(15.0))
            .rounded(tokens::radius::lg())
            .border_1()
            .border_color(theme.border)
            .bg(theme.raised)
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .text_size(tokens::font::headline())
                            .font_weight(FontWeight::MEDIUM)
                            .child(tr!("daemon.web_enable")),
                    )
                    .child(toggle),
            )
            .child(
                div()
                    .text_size(tokens::font::subhead())
                    .text_color(theme.text_secondary)
                    .child(tr!("daemon.web_hint")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(tokens::font::subhead())
                            .child(tr!("daemon.web_password")),
                    )
                    .child(
                        TextField::new(
                            "daemon-web-password",
                            self.daemon_web_password_input.clone(),
                        )
                        .flex_1(),
                    )
                    .when(enabled, |row| {
                        row.child(
                            button(
                                "daemon-web-change",
                                ButtonVariant::Secondary,
                                ButtonSize::Md,
                                !change_password,
                                &theme,
                            )
                            .label(tr!("daemon.apply"))
                            .when(change_password, |button| {
                                button.on_activation(cx, |this, _, cx| {
                                    this.configure_web_ui(true, cx)
                                })
                            }),
                        )
                    }),
            )
            .when(enabled, |card| {
                card.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .child(
                            button(
                                "daemon-web-open",
                                ButtonVariant::Secondary,
                                ButtonSize::Md,
                                pending,
                                &theme,
                            )
                            .label(tr!("daemon.web_open"))
                            .when(!pending, |button| {
                                button.on_activation(cx, move |_, _, cx| cx.open_url(&local_url))
                            }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(tokens::font::subhead())
                                .child(network_url.clone()),
                        )
                        .child(
                            button(
                                "daemon-web-copy",
                                ButtonVariant::Secondary,
                                ButtonSize::Md,
                                pending,
                                &theme,
                            )
                            .accessibility_label(tr!(
                                "common.copy_named",
                                name = tr!("daemon.web_enable")
                            ))
                            .label(if self.control_was_copied("daemon-web-link") {
                                tr!("common.copied")
                            } else {
                                tr!("common.copy")
                            })
                            .when(!pending, |button| {
                                button.on_activation(cx, move |this, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        network_url.clone(),
                                    ));
                                    this.show_control_copied("daemon-web-link", cx);
                                })
                            }),
                        ),
                )
            })
    }

    pub(super) fn configure_web_ui(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let mut settings = self.device.read().daemon_exposure.clone();
        if !settings.enabled || self.daemon_reconfigure_pending {
            return;
        }
        let value = self.daemon_web_password_input.read(cx).content();
        let password = (enabled && !value.is_empty()).then(|| value.to_string());
        if enabled
            && ((password.is_none() && settings.web_password.is_none())
                || password
                    .as_ref()
                    .is_some_and(|value| value.trim().is_empty() || value.chars().count() < 8))
        {
            self.show_warning_toast(tr!("daemon.web_password_hint"));
            return;
        }
        settings.web_ui_enabled = enabled;
        self.apply_daemon_configuration(settings, password, cx);
    }

    fn daemon_exposure_from_fields(
        &self,
        cx: &App,
    ) -> Result<launcher_client::DaemonExposureSettings, String> {
        let port = self
            .daemon_port_input
            .read(cx)
            .content()
            .trim()
            .parse::<u16>()
            .map_err(|_| tr!("daemon.invalid_port"))?;
        if port == 0 {
            return Err(tr!("daemon.invalid_port"));
        }
        let origins = self.daemon_origins_input.read(cx).content().to_owned();
        let mut settings = self.device.read().daemon_exposure.clone();
        settings.port = port;
        settings
            .with_allowed_origins_text(&origins)
            .and_then(launcher_client::DaemonExposureSettings::validate)
            .map_err(|error| error.to_string())
    }

    fn daemon_exposure_fields_dirty(&self, cx: &App) -> bool {
        self.daemon_exposure_from_fields(cx)
            .map(|settings| {
                settings.port != self.device.read().daemon_exposure.port
                    || settings.allowed_origins
                        != self.device.read().daemon_exposure.allowed_origins
            })
            .unwrap_or(true)
    }

    fn set_daemon_exposure_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if !enabled {
            self.daemon_token_revealed = false;
        }
        let settings = if enabled {
            match self.daemon_exposure_from_fields(cx) {
                Ok(mut settings) => {
                    settings.enabled = true;
                    settings
                }
                Err(error) => {
                    self.show_toast(tr!("daemon.invalid_settings", error = error));
                    return;
                }
            }
        } else {
            let mut settings = self.device.read().daemon_exposure.clone();
            settings.enabled = false;
            settings.web_ui_enabled = false;
            settings
        };
        self.apply_daemon_exposure(settings, cx);
    }

    pub(super) fn apply_daemon_exposure_fields(&mut self, cx: &mut Context<Self>) {
        let settings = match self.daemon_exposure_from_fields(cx) {
            Ok(settings) => settings,
            Err(error) => {
                self.show_toast(tr!("daemon.invalid_settings", error = error));
                return;
            }
        };
        self.apply_daemon_exposure(settings, cx);
    }

    fn regenerate_daemon_token(&mut self, cx: &mut Context<Self>) {
        let mut settings = match self.daemon_exposure_from_fields(cx) {
            Ok(settings) => settings,
            Err(error) => {
                self.show_toast(tr!("daemon.invalid_settings", error = error));
                return;
            }
        };
        settings.token = launcher_client::DaemonExposureSettings::new_token();
        self.daemon_token_revealed = false;
        self.apply_daemon_exposure(settings, cx);
    }

    fn apply_daemon_exposure(
        &mut self,
        settings: launcher_client::DaemonExposureSettings,
        cx: &mut Context<Self>,
    ) {
        self.apply_daemon_configuration(settings, None, cx)
    }

    fn apply_daemon_configuration(
        &mut self,
        mut settings: launcher_client::DaemonExposureSettings,
        password: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.daemon_reconfigure_pending
            || (password.is_none() && settings == self.device.read().daemon_exposure)
        {
            return;
        }
        if self.server.daemon.is_remote() {
            self.show_warning_toast(tr!("daemon.external_description"));
            return;
        }
        if self
            .server
            .state
            .sessions
            .iter()
            .any(|session| !matches!(session.status, SessionStatus::Idle | SessionStatus::Failed))
        {
            self.show_warning_toast(tr!("daemon.stop_active_tasks"));
            return;
        }

        let needs_restart = self.device.read().daemon_exposure.enabled || settings.enabled;
        if !needs_restart {
            self.device.edit().daemon_exposure = settings;
            self.save_device_preferences();
            cx.notify();
            return;
        }

        if self.has_unsynced_work() || !self.server.promptless_runtime_starts.is_empty() {
            self.show_warning_toast(tr!("daemon.service_busy"));
            return;
        }
        self.daemon_reconfigure_pending = true;
        let daemon = self.server.daemon.clone();
        let restart = cx.background_executor().spawn(async move {
            if let Some(password) = password {
                settings.web_password = Some(
                    launcher_protocol::web_password::WebPassword::from_password(&password),
                );
            }
            daemon.reconfigure(settings.clone()).map(|()| settings)
        });
        cx.spawn(async move |this, cx| {
            let result = restart.await;
            let _ = this.update(cx, |this, cx| {
                this.daemon_reconfigure_pending = false;
                match result {
                    Ok(applied) => {
                        this.daemon_web_password_input
                            .update(cx, |input, cx| input.clear(cx));
                        this.device.edit().daemon_exposure = applied.clone();
                        this.server.runtimes.clear();
                        this.daemon_port_input.update(cx, |input, cx| {
                            input.set_content(applied.port.to_string(), cx)
                        });
                        this.daemon_origins_input.update(cx, |input, cx| {
                            input.set_content(applied.allowed_origins_text(), cx)
                        });
                        this.save_device_preferences();
                        this.show_success_toast(tr!("daemon.settings_applied"));
                    }
                    Err(error) => {
                        this.show_toast(tr!("daemon.restart_failed", error = error.to_string()))
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn render_appearance_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let trigger = |id: &'static str| {
            button(id, ButtonVariant::Secondary, ButtonSize::Md, false, &theme).w(px(116.0))
        };
        let theme_selector = choice_menu(
            trigger("theme-selector"),
            tr!("settings.theme"),
            self.device.read().theme,
            &ThemePreference::ALL,
            ThemePreference::label,
            cx,
            Self::set_theme_preference,
        );
        let ui_font_size_selector = choice_menu(
            trigger("ui-font-size-selector"),
            tr!("settings.ui_font_size"),
            self.device.read().ui_font_size,
            &FONT_SIZES,
            font_size_label,
            cx,
            Self::set_ui_font_size,
        );
        let code_font_size_selector = choice_menu(
            trigger("code-font-size-selector"),
            tr!("settings.code_font_size"),
            self.device.read().code_font_size,
            &FONT_SIZES,
            font_size_label,
            cx,
            |this, size, _, cx| this.set_code_font_size(size, cx),
        );
        let language_selector = choice_menu(
            trigger("language-selector"),
            tr!("language.title"),
            self.device.read().language,
            &crate::i18n::AppLanguage::ALL,
            crate::i18n::AppLanguage::label,
            cx,
            Self::set_language,
        );

        div()
            .mt(px(15.0))
            .w_full()
            .flex()
            .flex_col()
            .rounded(tokens::radius::lg())
            .overflow_hidden()
            .border_1()
            .border_color(theme.border)
            .bg(theme.raised)
            .child(
                div()
                    .w_full()
                    .min_h(px(60.0))
                    .px(px(20.0))
                    .py(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(24.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(tokens::font::headline())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(tr!("settings.theme")),
                            )
                            .child(
                                div()
                                    .mt(px(5.0))
                                    .text_size(tokens::font::subhead())
                                    .line_height(sp(18.0))
                                    .text_color(theme.text_secondary)
                                    .child(tr!("settings.theme_description")),
                            ),
                    )
                    .child(theme_selector),
            )
            .child(h_divider(theme.border).mx(px(20.0)))
            .child(
                div()
                    .w_full()
                    .min_h(px(60.0))
                    .px(px(20.0))
                    .py(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(24.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(tokens::font::headline())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(tr!("language.title")),
                            )
                            .child(
                                div()
                                    .mt(px(5.0))
                                    .text_size(tokens::font::subhead())
                                    .line_height(sp(18.0))
                                    .text_color(theme.text_secondary)
                                    .child(tr!("language.description")),
                            ),
                    )
                    .child(language_selector),
            )
            .child(h_divider(theme.border).mx(px(20.0)))
            .child(
                div()
                    .w_full()
                    .min_h(px(60.0))
                    .px(px(20.0))
                    .py(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(24.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(tokens::font::headline())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(tr!("settings.ui_font_size")),
                            )
                            .child(
                                div()
                                    .mt(px(5.0))
                                    .text_size(tokens::font::subhead())
                                    .line_height(sp(18.0))
                                    .text_color(theme.text_secondary)
                                    .child(tr!("settings.ui_font_size_description")),
                            ),
                    )
                    .child(ui_font_size_selector),
            )
            .child(h_divider(theme.border).mx(px(20.0)))
            .child(
                div()
                    .w_full()
                    .min_h(px(60.0))
                    .px(px(20.0))
                    .py(px(12.0))
                    .flex()
                    .items_center()
                    .gap(px(24.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(tokens::font::headline())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(tr!("settings.code_font_size")),
                            )
                            .child(
                                div()
                                    .mt(px(5.0))
                                    .text_size(tokens::font::subhead())
                                    .line_height(sp(18.0))
                                    .text_color(theme.text_secondary)
                                    .child(tr!("settings.code_font_size_description")),
                            ),
                    )
                    .child(code_font_size_selector),
            )
            .into_any_element()
    }

    fn set_render_math(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.device.read().render_math == enabled {
            return;
        }
        self.device.edit().render_math = enabled;
        self.remeasure_font_sized_surfaces();
        self.save_device_preferences();
        Desktop::broadcast_device_change(self.server.key(), registry::DeviceChange::RenderMath, cx);
        cx.notify();
    }

    fn set_ui_font_size(&mut self, size: f32, window: &mut Window, cx: &mut Context<Self>) {
        let size = launcher_client::persistence::sanitized_ui_font_size(size);
        if self.device.read().ui_font_size == size {
            return;
        }
        self.device.edit().ui_font_size = size;
        // Chrome is authored in `sp` rems; the rem size is the setting.
        window.set_rem_size(px(size));
        crate::theme::sync_gpui_component_font_sizes(size, self.device.read().code_font_size, cx);
        self.remeasure_font_sized_surfaces();
        self.save_device_preferences();
        Desktop::broadcast_device_change(
            self.server.key(),
            registry::DeviceChange::UiFontSize(size),
            cx,
        );
        window.refresh();
        cx.notify();
    }

    fn set_code_font_size(&mut self, size: f32, cx: &mut Context<Self>) {
        let size = launcher_client::persistence::sanitized_code_font_size(size);
        if self.device.read().code_font_size == size {
            return;
        }
        self.device.edit().code_font_size = size;
        crate::theme::sync_gpui_component_font_sizes(self.device.read().ui_font_size, size, cx);
        self.remeasure_font_sized_surfaces();
        self.save_device_preferences();
        Desktop::broadcast_device_change(
            self.server.key(),
            registry::DeviceChange::CodeFontSize,
            cx,
        );
        cx.notify();
    }

    /// Drop every cached row height that a font size participates in. The
    /// virtualized lists remember measured heights, so a stale entry would
    /// misplace scroll anchors until the row happened to remeasure. The
    /// sidebar list keeps its uniform row height and needs no reset.
    fn remeasure_font_sized_surfaces(&self) {
        self.reset_transcript_rows(self.transcript_row_count());
        let line_count = self
            .right_panel_diff_snapshot
            .as_ref()
            .map_or(0, |snapshot| snapshot.lines.len());
        self.right_panel_diff_list_state.reset(line_count);
        self.right_panel_diff_tree_list_state
            .reset(self.right_panel_diff_tree_rows.borrow().len());
    }

    /// Commit the binary override edit for the currently open provider page:
    /// empty means detect from PATH. Re-detects that provider and refreshes
    /// every catalog keyed by the executable path.
    pub(super) fn apply_provider_path_override(&mut self, cx: &mut Context<Self>) {
        let Some(AppPage::Provider(provider)) = self.active_page else {
            return;
        };
        let text = self
            .provider_path_input
            .read(cx)
            .content()
            .trim()
            .to_owned();
        let current = self
            .server
            .state
            .provider_binary_overrides
            .get(&provider)
            .cloned()
            .unwrap_or_default();
        if text == current {
            return;
        }
        if text.is_empty() {
            self.server
                .state
                .provider_binary_overrides
                .remove(&provider);
        } else {
            self.server
                .state
                .provider_binary_overrides
                .insert(provider, text);
        }
        self.save_with_daemon_settings();
        self.refresh_provider_detection(Some(provider));
        self.refresh_composer_sources(cx);
        self.ensure_provider_inspection(provider, true, cx);
        cx.notify();
    }

    /// Providers switched off here stop offering models to new sessions;
    /// sessions already locked to them keep working.
    pub(super) fn set_provider_enabled(
        &mut self,
        provider: ProviderKind,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if enabled {
            self.server
                .state
                .disabled_providers
                .retain(|kind| *kind != provider);
        } else if !self.server.state.disabled_providers.contains(&provider) {
            self.server.state.disabled_providers.push(provider);
        }
        if !enabled
            && let Some(fallback) = ProviderKind::ALL
                .into_iter()
                .find(|kind| self.provider_enabled(*kind))
        {
            // New work must land somewhere usable: move the new-session
            // default and any unstarted drafts off the switched-off provider.
            // The remembered model belongs to the old provider, so it resets
            // with it.
            if self.server.state.last_provider == provider {
                self.server.state.last_provider = fallback;
                self.server.state.last_model = None;
                self.server.state.last_reasoning_effort = None;
                self.server.state.last_service_tier = None;
                self.server.state.last_context_window = None;
            }
            let draft_ids = self
                .server
                .state
                .sessions
                .iter()
                .filter(|session| session.provider == provider && !session.has_started())
                .map(|session| session.id)
                .collect::<Vec<_>>();
            for id in draft_ids {
                if let Some(session) = self.server.state.session_mut(id) {
                    session.provider = fallback;
                    session.model = None;
                    session.reasoning_effort = None;
                    session.service_tier = None;
                    session.context_window = None;
                }
            }
        }
        self.save_with_daemon_settings();
        self.sync_quota_availability(cx);
        cx.notify();
    }

    fn render_computer_use_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current(cx);
        let enabled = self.server.state.computer_use_enabled;
        let permissions = self.server.computer_permissions.clone();
        let pending = self.server.computer_permission_request_pending;
        let available = !self.server.computer_peer.is_disconnected()
            && self
                .server
                .computer_peer
                .daemon_info()
                .capabilities
                .iter()
                .any(|cap| cap == "computerUseDev");
        let authorized = available && self.server.computer_peer.computer_authorized();
        let can_manage = authorized && permissions.can_manage == Some(true);
        let host_os = permissions.host_os.as_deref().filter(|_| authorized);
        let helper_name = permissions
            .helper_name
            .as_deref()
            .unwrap_or("Launcher Computer Use");
        let mut allowed_apps = div().flex().flex_col().gap(px(1.0));
        if self.server.state.computer_use_allowed_apps.is_empty() {
            allowed_apps = allowed_apps.child(
                div()
                    .py(px(12.0))
                    .text_size(tokens::font::subhead())
                    .text_color(theme.text_tertiary)
                    .child(tr!("computer_use.no_always_allowed_apps")),
            );
        } else {
            for (index, grant) in self
                .server
                .state
                .computer_use_allowed_apps
                .iter()
                .enumerate()
            {
                let key = grant.key();
                let is_last = index + 1 == self.server.state.computer_use_allowed_apps.len();
                allowed_apps = allowed_apps.child(
                    div()
                        .py(px(9.0))
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .when(!is_last, |element| {
                            element.border_b_1().border_color(theme.border)
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(tokens::font::subhead())
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.text)
                                        .child(SharedString::from(grant.app_name.clone())),
                                )
                                .child(
                                    div()
                                        .mt(px(2.0))
                                        .text_size(tokens::font::subhead())
                                        .text_color(theme.text_tertiary)
                                        .truncate()
                                        .child(SharedString::from(grant.bundle_id.clone())),
                                ),
                        )
                        .child(
                            button(
                                SharedString::from(format!("revoke-computer-app-{key}")),
                                ButtonVariant::Destructive,
                                ButtonSize::Md,
                                !can_manage,
                                &theme,
                            )
                            .label(tr!("common.revoke"))
                            .accessibility_label(format!(
                                "{} · {}",
                                tr!("common.revoke"),
                                grant.app_name
                            ))
                            .on_activation(cx, move |this, _, cx| {
                                this.revoke_computer_app(&key, cx);
                            }),
                        ),
                );
            }
        }

        div()
            .mt(px(15.0))
            .w_full()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .px(px(20.0))
                    .py(px(14.0))
                    .rounded(tokens::radius::lg())
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.raised)
                    .flex()
                    .items_center()
                    .gap(px(20.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(tokens::font::headline())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(tr!("computer_use.allow_apps")),
                            )
                            .child(
                                div()
                                    .mt(px(5.0))
                                    .text_size(tokens::font::subhead())
                                    .line_height(sp(18.0))
                                    .text_color(theme.text_secondary)
                                    .child(if !available {
                                        tr!("computer_use.unavailable_host")
                                    } else if !authorized {
                                        tr!("computer_use.invitation")
                                    } else {
                                        tr!("computer_use.availability")
                                    }),
                            ),
                    )
                    .child(toggle_switch(
                        "computer-use-enabled",
                        tr!("computer_use.allow_apps"),
                        enabled,
                        !can_manage,
                        theme,
                        cx,
                        move |this, _, cx| this.set_computer_use_enabled(!enabled, cx),
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .when(enabled && can_manage, |element| {
                        element.child(
                            button(
                                "invite-computer-use",
                                ButtonVariant::Secondary,
                                ButtonSize::Md,
                                false,
                                &theme,
                            )
                            .label(tr!("computer_use.invite"))
                            .on_activation(cx, |this, _, cx| {
                                this.computer_control(
                                    launcher_client::Command::InviteComputerUse,
                                    cx,
                                )
                            }),
                        )
                    })
                    .when(available && !authorized, |element| {
                        element.child(
                            button(
                                "join-computer-use",
                                ButtonVariant::Secondary,
                                ButtonSize::Md,
                                false,
                                &theme,
                            )
                            .label(tr!("computer_use.paste_invite"))
                            .on_activation(cx, |this, _, cx| {
                                let Some(credential) = cx
                                    .read_from_clipboard()
                                    .and_then(|item| item.text())
                                    .and_then(|text| Uuid::parse_str(text.trim()).ok())
                                else {
                                    this.show_warning_toast(tr!("computer_use.invitation"));
                                    cx.notify();
                                    return;
                                };
                                this.computer_control(
                                    launcher_client::Command::AuthorizeComputerUse { credential },
                                    cx,
                                );
                            }),
                        )
                    }),
            )
            .when(host_os == Some("macos"), |element| {
                element.child(
                    div()
                        .px(px(20.0))
                        .py(px(14.0))
                        .rounded(tokens::radius::lg())
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.raised)
                        .child(
                            div()
                                .text_size(tokens::font::headline())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(tr!("computer_use.macos_access")),
                        )
                        .child(
                            div()
                                .mt(px(4.0))
                                .text_size(tokens::font::subhead())
                                .text_color(theme.text_secondary)
                                .child(SharedString::from(tr!(
                                    "computer_use.helper_access",
                                    helper = helper_name
                                ))),
                        )
                        .child(permission_status_row(
                            tr!("computer_use.screen_recording"),
                            tr!("computer_use.screen_recording_description"),
                            permissions.screen_recording,
                            can_manage,
                            "screen-recording-settings",
                            theme,
                            cx,
                        ))
                        .child(permission_status_row(
                            tr!("computer_use.accessibility"),
                            tr!("computer_use.accessibility_description"),
                            permissions.accessibility,
                            can_manage,
                            "accessibility-settings",
                            theme,
                            cx,
                        ))
                        .child(
                            div().mt(px(11.0)).flex().items_center().gap(px(8.0)).child(
                                button(
                                    "recheck-computer-permissions",
                                    ButtonVariant::Secondary,
                                    ButtonSize::Md,
                                    pending,
                                    &theme,
                                )
                                .label(if pending {
                                    tr!("common.checking")
                                } else {
                                    tr!("common.recheck")
                                })
                                .on_activation(
                                    cx,
                                    |this, _, cx| {
                                        this.request_computer_permissions(false, cx);
                                    },
                                ),
                            ),
                        ),
                )
            })
            .when(matches!(host_os, Some("windows" | "linux")), |element| {
                element.child(
                    div()
                        .px(px(20.0))
                        .py(px(14.0))
                        .rounded(tokens::radius::lg())
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.raised)
                        .child(
                            div()
                                .text_size(tokens::font::headline())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(tr!("computer_use.desktop_access")),
                        )
                        .child(
                            div()
                                .mt(px(5.0))
                                .text_size(tokens::font::subhead())
                                .line_height(sp(18.0))
                                .text_color(theme.text_secondary)
                                .child(if host_os == Some("windows") {
                                    tr!("computer_use.windows_access_description")
                                } else {
                                    tr!("computer_use.linux_access_description")
                                }),
                        ),
                )
            })
            .child(
                div()
                    .px(px(20.0))
                    .py(px(14.0))
                    .rounded(tokens::radius::lg())
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.raised)
                    .child(
                        div()
                            .text_size(tokens::font::headline())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(tr!("computer_use.always_allowed_apps")),
                    )
                    .child(
                        div()
                            .mt(px(4.0))
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text_secondary)
                            .child(tr!("computer_use.always_allowed_apps_description")),
                    )
                    .child(allowed_apps),
            )
            .into_any_element()
    }

    fn set_computer_use_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.computer_control(launcher_client::Command::SetComputerUse { enabled }, cx);
    }

    fn computer_control(&mut self, command: launcher_client::Command, cx: &mut Context<Self>) {
        use launcher_client::{Command, ResponsePayload};
        let client = self.server.daemon.client();
        let origin = client.clone();
        let requested = command.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match command {
                        Command::AuthorizeComputerUse { credential } => {
                            client.authorize_computer(credential)?;
                            Ok(ResponsePayload::Ack)
                        }
                        other => client.request(Uuid::nil(), Uuid::nil(), other),
                    }
                })
                .await;
            let _ = this.update(cx, move |this, cx| {
                if !origin.same_connection(&this.server.daemon.client()) {
                    return;
                }
                match result {
                    Ok(ResponsePayload::ComputerUseInvite { credential }) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(credential.to_string()));
                        this.show_success_toast(tr!("common.copied"));
                    }
                    Ok(ResponsePayload::Ack) => match requested {
                        Command::SetComputerUse { enabled } => {
                            this.server.state.computer_use_enabled = enabled;
                            if enabled
                                && this.server.computer_permissions.host_os.as_deref()
                                    == Some("macos")
                            {
                                this.request_computer_permissions(true, cx);
                            }
                        }
                        Command::RevokeComputerApp { bundle_id } => {
                            this.server
                                .state
                                .computer_use_allowed_apps
                                .retain(|grant| grant.bundle_id != bundle_id);
                        }
                        Command::AuthorizeComputerUse { .. } => {
                            this.request_computer_permissions(false, cx);
                            this.show_success_toast(tr!("computer_use.authorized"));
                            for (session_id, runtime) in &this.server.runtimes {
                                let _ = origin.notify(
                                    *session_id,
                                    runtime.runtime_id,
                                    Command::WatchComputerUse { watching: true },
                                );
                            }
                        }
                        _ => {}
                    },
                    Err(error) => this.show_warning_toast(error.to_string()),
                    _ => this.show_warning_toast(tr!("computer_use.permission_check_failed")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn request_computer_permissions(&mut self, prompt: bool, cx: &mut Context<Self>) {
        let daemon = self.server.computer_peer.clone();
        if !daemon.computer_authorized()
            || !daemon.same_connection(&self.server.daemon.client())
            || (prompt && self.server.computer_permissions.can_manage != Some(true))
            || self.server.computer_permission_request_pending
        {
            return;
        }
        self.server.computer_permission_request_pending = true;
        let tx = self.server.computer_permission_tx.clone();
        let event_wake = self.server.event_wake_tx.clone();
        if std::thread::Builder::new()
            .name("launcher-computer-permission-request".into())
            .spawn(move || {
                let result = match daemon.request(
                    Uuid::nil(),
                    Uuid::nil(),
                    launcher_client::Command::ProbeComputerPermissions { prompt },
                ) {
                    Ok(launcher_client::ResponsePayload::ComputerPermissions { permissions }) => {
                        Ok(permissions)
                    }
                    Ok(_) => Err("the daemon returned an invalid permission response".into()),
                    Err(error) => Err(error.to_string()),
                };
                if tx.send((daemon, result)).is_ok() {
                    signal_event_pump(&event_wake);
                }
            })
            .is_err()
        {
            self.server.computer_permission_request_pending = false;
            self.show_warning_toast(tr!("computer_use.permission_check_failed"));
        }
        cx.notify();
    }

    fn revoke_computer_app(&mut self, key: &str, cx: &mut Context<Self>) {
        self.computer_control(
            launcher_client::Command::RevokeComputerApp {
                bundle_id: key.to_owned(),
            },
            cx,
        );
    }

    fn set_theme_preference(
        &mut self,
        preference: ThemePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.device.read().theme == preference {
            return;
        }
        self.device.edit().theme = preference;
        crate::theme::apply_theme_preference(preference, window, cx);
        self.save_device_preferences();
        Desktop::broadcast_device_change(
            self.server.key(),
            registry::DeviceChange::Theme(preference),
            cx,
        );
        cx.notify();
    }

    pub(super) fn apply_device_change(
        &mut self,
        change: registry::DeviceChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match change {
            registry::DeviceChange::Theme(preference) => {
                crate::theme::apply_theme_preference(preference, window, cx);
                cx.notify();
            }
            registry::DeviceChange::Language => self.refresh_localized_ui(window, cx),
            registry::DeviceChange::UiFontSize(size) => {
                window.set_rem_size(px(size));
                self.remeasure_font_sized_surfaces();
                window.refresh();
                cx.notify();
            }
            registry::DeviceChange::CodeFontSize | registry::DeviceChange::RenderMath => {
                self.remeasure_font_sized_surfaces();
                cx.notify();
            }
            registry::DeviceChange::Sidebar => {
                self.sidebar_rows_fingerprint.set(None);
                self.server.git.sidebar_branch_scan.invalidate();
                cx.notify();
            }
            registry::DeviceChange::Preferences => cx.notify(),
        }
    }

    fn refresh_localized_ui(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.composer.update(cx, |input, cx| {
            input.set_placeholder(tr!("input.do_anything"), cx)
        });
        self.model_search.update(cx, |input, cx| {
            input.set_placeholder(tr!("input.search_models"), cx)
        });
        self.branch_search.update(cx, |input, cx| {
            input.set_placeholder(tr!("input.search_branches"), cx)
        });
        self.branch_create_input.update(cx, |input, cx| {
            input.set_placeholder(tr!("input.new_branch_name"), cx)
        });
        self.project_search.update(cx, |input, cx| {
            input.set_placeholder(tr!("input.search_projects"), cx)
        });
        self.provider_path_input.update(cx, |input, cx| {
            input.set_placeholder(tr!("input.detected_automatically"), cx)
        });
        self.provider_page.filter_input.update(cx, |input, cx| {
            input.set_placeholder(tr!("provider_page.filter_placeholder"), window, cx)
        });
        self.usage_project_filter.update(cx, |input, cx| {
            input.set_placeholder(tr!("input.filter_projects"), window, cx)
        });
        self.refresh_command_palette_localized_text(cx);
        self.refresh_file_search_localized_text(cx);
        self.refresh_transcript_search_localized_text(cx);
        for browser in self.right_panel_browsers.values() {
            browser.update(cx, |browser, cx| browser.refresh_localized_text(cx));
        }
        for terminal in self.right_panel_terminals.values() {
            terminal.update(cx, |terminal, cx| terminal.refresh_localized_text(cx));
        }
        self.terminal_page.for_each_view(|view| {
            view.update(cx, |terminal, cx| terminal.refresh_localized_text(cx));
        });
        for probe in &mut self.server.probes {
            probe.models = crate::model_catalog::fallback_models(probe.provider);
        }
        self.refresh_provider_detection(None);
        self.invalidate_composer_sources(cx);
        self.provider_page.invalidate_inspections();
        if let Some(AppPage::Provider(provider)) = self.active_page {
            self.ensure_provider_inspection(provider, true, cx);
        }
        window.refresh();
        cx.notify();
    }

    fn set_language(
        &mut self,
        language: crate::i18n::AppLanguage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.device.read().language == language {
            return;
        }

        self.device.edit().language = language;
        crate::i18n::set_language(language);
        gpui_component::set_locale(&*rust_i18n::locale());
        self.refresh_localized_ui(window, cx);

        let updater_available = cx
            .try_global::<crate::updater::UpdaterState>()
            .and_then(|updater| updater.0.as_ref())
            .is_some();
        crate::set_app_menus(cx, updater_available);
        self.save_device_preferences();
        Desktop::broadcast_device_change(self.server.key(), registry::DeviceChange::Language, cx);
    }
}

/// Sizes offered by the font-size dropdowns. A hand-edited `app.json` may
/// hold values outside this list; they render as-is and simply select
/// nothing here.
const FONT_SIZES: [f32; 8] = [11.0, 12.0, 13.0, 14.0, 15.0, 16.0, 18.0, 20.0];

fn font_size_label(size: f32) -> String {
    if size.fract() == 0.0 {
        format!("{size:.0} px")
    } else {
        format!("{size} px")
    }
}

/// "Checked …" caption for the Providers page. Recomputed whenever the page
/// redraws; precision beyond the minute is noise here.
pub(super) fn detection_checked_label(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 90 {
        tr!("providers.checked_just_now")
    } else if seconds < 3600 {
        tr!("providers.checked_minutes_ago", count = seconds / 60)
    } else {
        tr!("providers.checked_hours_ago", count = seconds / 3600)
    }
}

/// Keep the full binary path, abbreviating only the user's home directory.
pub(super) fn abbreviate_home_path(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(relative) if relative.as_os_str().is_empty() => "~".to_owned(),
        Some(relative) => format!("~/{}", relative.display()),
        None => path.display().to_string(),
    }
}

fn permission_status_row(
    name: String,
    description: String,
    granted: bool,
    can_manage: bool,
    id: &'static str,
    theme: Theme,
    cx: &mut Context<Launcher>,
) -> Div {
    let status = if granted {
        div()
            .id(id)
            .h(tokens::size::control_md())
            .px(px(4.0))
            .rounded(tokens::radius::sm())
            .flex()
            .items_center()
            .gap(px(5.0))
            .text_size(tokens::font::subhead())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.success)
            .child(icon(
                "icons/check.svg",
                tokens::size::ICON_SM,
                theme.success,
            ))
            .child(tr!("computer_use.access_granted"))
            .into_any_element()
    } else {
        button(
            id,
            ButtonVariant::Secondary,
            ButtonSize::Md,
            !can_manage,
            &theme,
        )
        .label(tr!("computer_use.grant_access"))
        .on_activation(cx, move |this, _, cx| {
            this.request_computer_permissions(true, cx);
        })
        .into_any_element()
    };

    div()
        .mt(px(10.0))
        .pt(px(10.0))
        .border_t_1()
        .border_color(theme.border)
        .flex()
        .items_center()
        .gap(px(10.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .text_size(tokens::font::subhead())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(name),
                )
                .child(
                    div()
                        .mt(px(2.0))
                        .text_size(tokens::font::subhead())
                        .text_color(theme.text_tertiary)
                        .child(description),
                ),
        )
        .child(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[gpui::test]
    fn choice_menu_reopens_with_current_language_selection_and_focus(
        cx: &mut gpui::TestAppContext,
    ) {
        struct Form {
            trigger: FocusHandle,
            chinese: bool,
            dark: bool,
            selections: Vec<bool>,
        }
        impl Render for Form {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                // Use local labels so the parallel suite never changes locale.
                let label: fn(bool) -> String = if self.chinese {
                    |dark| if dark { "深色" } else { "浅色" }.to_owned()
                } else {
                    |dark| if dark { "Dark" } else { "Light" }.to_owned()
                };
                div().size_full().p(px(40.)).child(choice_menu(
                    button(
                        "theme-selector",
                        ButtonVariant::Secondary,
                        ButtonSize::Md,
                        false,
                        &Theme::current(cx),
                    )
                    .track_focus(&self.trigger)
                    .w(px(160.)),
                    if self.chinese { "主题" } else { "Theme" }.to_owned(),
                    self.dark,
                    &[false, true],
                    label,
                    cx,
                    |form, dark, _, cx| {
                        form.selections.push(dark);
                        form.dark = dark;
                        cx.notify();
                    },
                ))
            }
        }

        fn menu_items(cx: &mut gpui::VisualTestContext) -> Vec<(String, bool)> {
            cx.run_until_parked();
            cx.update(|window, cx| {
                window.draw(cx).clear(cx);
                let tree: serde_json::Value =
                    serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
                let mut items: Vec<_> = tree["nodes"]
                    .as_object()
                    .unwrap()
                    .values()
                    .map(|node| &node["aria"])
                    .filter(|aria| aria["role"] == "MenuItem")
                    .map(|aria| {
                        (
                            aria["label"].as_str().unwrap().to_owned(),
                            aria["toggled"] == "True",
                        )
                    })
                    .collect();
                items.sort();
                items
            })
        }

        cx.update(gpui_component::init);
        let (view, cx) = cx.add_window_view(|_, cx| Form {
            trigger: cx.focus_handle(),
            chinese: false,
            dark: false,
            selections: vec![],
        });
        cx.simulate_accessibility_activation();
        let trigger = view.read_with(cx, |form, _| form.trigger.clone());
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.focus(&trigger, cx);
            window.draw(cx).clear(cx);
        });
        cx.simulate_keystrokes("enter");
        assert_eq!(
            menu_items(cx),
            [("Dark".into(), false), ("Light".into(), true)]
        );
        // A fresh popup has no highlighted row until the first arrow key.
        cx.simulate_keystrokes("enter");
        assert_eq!(menu_items(cx).len(), 2);
        cx.simulate_keystrokes("escape");
        assert!(menu_items(cx).is_empty());
        cx.update(|window, _| assert!(trigger.is_focused(window)));

        view.update(cx, |form, cx| {
            assert!(form.selections.is_empty());
            form.chinese = true;
            form.dark = true;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("space");
        assert_eq!(
            menu_items(cx),
            [("浅色".into(), false), ("深色".into(), true)]
        );
        cx.simulate_keystrokes("down enter");
        assert!(menu_items(cx).is_empty());
        cx.update(|window, _| assert!(trigger.is_focused(window)));
        view.read_with(cx, |form, _| assert_eq!(form.selections, [false]));

        for keys in ["down end space", "up home space"] {
            cx.simulate_keystrokes("enter");
            assert_eq!(menu_items(cx).len(), 2);
            cx.simulate_keystrokes(keys);
            assert!(menu_items(cx).is_empty());
            cx.update(|window, _| assert!(trigger.is_focused(window)));
        }
        view.read_with(cx, |form, _| {
            assert_eq!(form.selections, [false, true, false])
        });
    }

    #[test]
    fn provider_paths_abbreviate_only_the_home_prefix() {
        let home = Path::new("/Users/example");

        assert_eq!(
            abbreviate_home_path(Path::new("/Users/example/.local/bin/amp"), Some(home)),
            "~/.local/bin/amp"
        );
        assert_eq!(
            abbreviate_home_path(Path::new("/opt/homebrew/bin/codex"), Some(home)),
            "/opt/homebrew/bin/codex"
        );
    }
}
