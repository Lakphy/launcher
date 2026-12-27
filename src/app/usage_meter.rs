//! The usage meter under the composer: a circular context-window gauge that
//! opens a panel with the session's context occupancy and the account's
//! rate-limit lanes, mirroring Claude Code's `/usage` rows. Context numbers
//! stream in from provider transports. The Quota page shares the same
//! daemon probes. Codex also sends live limits during a turn.

use super::*;
use crate::usage::{PlanUsage, format_tokens, reset_label};
use gpui_component::{Sizable as _, alert::Alert};

const USAGE_METER_MENU_ID: &str = "usage-meter";

/// On-demand refresh backoff for composer/panel checks. Periodic full-provider
/// collection lives in `launcher-daemon`'s background scheduler.
const PLAN_USAGE_REFRESH_STALE: Duration = Duration::from_secs(30);
const PLAN_USAGE_RETRY: Duration = Duration::from_secs(90);

pub(super) fn poll_interval(provider: ProviderKind) -> Duration {
    crate::usage::quota_poll_interval(provider)
}

impl Launcher {
    /// A disabled or removed CLI must also lose its in-flight request identity.
    /// A late response cannot repopulate the meter after a quick off/on toggle.
    pub(super) fn sync_quota_availability(&mut self, cx: &mut Context<Self>) {
        for provider in ProviderKind::ALL {
            if !self.provider_enabled(provider) {
                self.clear_plan_usage(provider);
            }
        }
        self.sync_quota_selection(cx);
    }

    pub(super) fn clear_plan_usage(&mut self, provider: ProviderKind) {
        self.server.plan_usage_pending.remove(&provider);
        self.server.plan_usage.remove(&provider);
        self.server.plan_usage_error.remove(&provider);
        self.server.plan_usage_unconfigured.remove(&provider);
        self.server.plan_usage_checked_at.remove(&provider);
        self.server.plan_usage_received_at.remove(&provider);
        self.server.plan_usage_stale.remove(&provider);
    }

    pub(super) fn instance_status(&self, provider: ProviderKind) -> Option<String> {
        let probe = self.provider_probe(provider)?;
        let id = probe.instance_id.as_deref()?.get(..8)?;
        let login = if self.server.plan_usage_checked_at.contains_key(&provider)
            && self.server.plan_usage.contains_key(&provider)
            && !self.server.plan_usage_error.contains_key(&provider)
            && !self.server.plan_usage_stale.contains(&provider)
        {
            tr!("provider_page.login_verified")
        } else {
            tr!("provider_page.login_unknown")
        };
        let instance = tr!("provider_page.instance", id = id);
        let catalog = match probe.catalog_source {
            Some(launcher_protocol::model::CatalogSource::Live) => {
                tr!("provider_page.catalog_live")
            }
            Some(launcher_protocol::model::CatalogSource::Cached) => {
                tr!("provider_page.catalog_cached")
            }
            _ => tr!("provider_page.catalog_builtin"),
        };
        Some(format!("{instance} · {login} · {catalog}"))
    }

    /// Fetch plan usage for one provider from the daemon. When `force` is
    /// false the daemon reuses its short-lived cache and coalesces concurrent
    /// callers via singleflight.
    pub(super) fn refresh_plan_usage_for(
        &mut self,
        provider: ProviderKind,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.provider_enabled(provider)
            || self.server.plan_usage_pending.contains_key(&provider)
        {
            return;
        }
        let request_id = Uuid::new_v4();
        self.server.plan_usage_pending.insert(provider, request_id);
        let tx = self.server.plan_usage_tx.clone();
        let event_wake = self.server.event_wake_tx.clone();
        let cli_version = self
            .server
            .provider_versions
            .get(&provider)
            .cloned()
            .flatten();
        let binary_override = self
            .server
            .state
            .provider_binary_overrides
            .get(&provider)
            .cloned();
        let origin = self.server.applied_connection();
        let daemon = origin.client.clone();
        cx.background_executor()
            .spawn(async move {
                let result = match daemon.request(
                    Uuid::nil(),
                    Uuid::nil(),
                    launcher_client::Command::FetchPlanUsage {
                        provider,
                        binary_override,
                        cli_version,
                        force,
                    },
                ) {
                    Ok(launcher_client::ResponsePayload::PlanUsage { usage }) => Ok(usage),
                    Ok(_) => Err(anyhow::anyhow!(
                        "the daemon returned an invalid plan usage response"
                    )),
                    Err(error) => Err(error),
                };
                if tx
                    .send((
                        origin,
                        provider,
                        request_id,
                        result.map_err(|error| format!("{error:#}")),
                    ))
                    .is_ok()
                {
                    signal_event_pump(&event_wake);
                }
            })
            .detach();
    }

    /// Request fresh quota only for the provider the user is actively viewing
    /// (the composer's current session or the Quota page's active tab). All
    /// periodic multi-provider sampling is owned by the daemon scheduler.
    pub(super) fn maybe_refresh_plan_usage(&mut self, cx: &mut Context<Self>) {
        let target = if self.is_viewing_quota() {
            self.quota_page.provider
        } else {
            self.selected_session().map(|session| session.provider)
        };
        let Some(provider) = target else {
            return;
        };
        if !self.provider_enabled(provider)
            || self.server.plan_usage_pending.contains_key(&provider)
        {
            return;
        }
        let interval = if self.server.plan_usage_error.contains_key(&provider) {
            PLAN_USAGE_RETRY
        } else if self.server.plan_usage_stale.contains(&provider) {
            PLAN_USAGE_REFRESH_STALE
        } else {
            poll_interval(provider)
        };
        if self
            .server
            .plan_usage_checked_at
            .get(&provider)
            .is_some_and(|checked| checked.elapsed().is_ok_and(|elapsed| elapsed < interval))
        {
            return;
        }
        self.refresh_plan_usage_for(provider, false, cx);
    }

    pub(super) fn drain_plan_usage_events(&mut self, cx: &mut Context<Self>) -> bool {
        let mut changed = false;
        let mut reload_chart = false;
        while let Ok((origin, provider, request_id, result)) =
            self.server.plan_usage_events.try_recv()
        {
            if !self.server.accepts(&origin)
                || self.server.plan_usage_pending.get(&provider) != Some(&request_id)
            {
                continue;
            }
            self.server.plan_usage_pending.remove(&provider);
            self.server.plan_usage_stale.remove(&provider);
            self.server
                .plan_usage_checked_at
                .insert(provider, std::time::SystemTime::now());
            if self.is_viewing_quota() {
                changed = true;
                reload_chart |= self.quota_page.provider == Some(provider)
                    || self.server.plan_usage_pending.is_empty()
                    || (self.quota_page.has_observations.get(&provider) != Some(&true)
                        && matches!(&result, Ok(Some(plan)) if plan.has_quota()));
            }
            match result {
                Ok(Some(usage)) => {
                    changed |= self.server.plan_usage.get(&provider) != Some(&usage)
                        || self.server.plan_usage_error.contains_key(&provider)
                        || self.server.plan_usage_unconfigured.contains(&provider);
                    self.server.plan_usage.insert(provider, usage);
                    self.server
                        .plan_usage_received_at
                        .insert(provider, unix_time() as i64);
                    self.server.plan_usage_error.remove(&provider);
                    self.server.plan_usage_unconfigured.remove(&provider);
                }
                Ok(None) => {
                    self.server.plan_usage_received_at.remove(&provider);
                    let had_usage = self.server.plan_usage.remove(&provider).is_some();
                    let had_error = self.server.plan_usage_error.remove(&provider).is_some();
                    let newly_unconfigured = self.server.plan_usage_unconfigured.insert(provider);
                    changed |= had_usage || had_error || newly_unconfigured;
                }
                Err(error) => {
                    let was_unconfigured = self.server.plan_usage_unconfigured.remove(&provider);
                    changed |= self.server.plan_usage_error.get(&provider) != Some(&error)
                        || was_unconfigured;
                    // Keep any previous snapshot; stale meters with reset
                    // times still self-correct visually.
                    self.server.plan_usage_error.insert(provider, error);
                }
            }
        }
        if reload_chart {
            self.load_quota_history(cx);
        }
        changed
    }

    /// Whether the footer shows the gauge. Always true with a session
    /// selected — an empty ring is the honest "nothing measured yet" state,
    /// and hiding it would make the control feel intermittent.
    pub(super) fn usage_meter_available(&self) -> bool {
        self.selected_session().is_some()
    }

    /// Primary modifier + U: toggle the usage panel as if its footer trigger were clicked.
    pub(super) fn toggle_usage_panel_action(
        &mut self,
        _: &ToggleUsagePanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_page.is_some() || !self.usage_meter_available() {
            return;
        }
        let menus = self.menus.borrow();
        let Some(handle) = menus.get(USAGE_METER_MENU_ID).cloned() else {
            return;
        };
        // A keyboard toggle produces no mouse-down for another open menu's
        // dismiss-on-down-out to see, so close the rest here.
        let other_open: Vec<_> = menus
            .iter()
            .filter(|(id, other)| id.as_ref() != USAGE_METER_MENU_ID && other.is_open())
            .map(|(_, other)| other.clone())
            .collect();
        drop(menus);
        window.defer(cx, move |window, cx| {
            for menu in other_open {
                menu.close(window, cx);
            }
            crate::ui::menu::toggle_popover(&handle, MenuAlign::AboveRight, window, cx);
        });
    }

    /// The footer's circular context gauge plus its anchored panel. `None`
    /// while there is nothing to show for the selected session's provider.
    pub(super) fn render_usage_meter(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.usage_meter_available() {
            return None;
        }
        let session = self.selected_session()?;
        let provider = session.provider;
        let context = session.context_usage;
        let theme = Theme::current(cx);
        let error = self.server.plan_usage_error.get(&provider);
        let weak = cx.weak_entity();
        let handle = self.menu_handle_with(USAGE_METER_MENU_ID, cx, move |open, window, cx| {
            if open {
                let mut card_handle = None;
                let _ = weak.update(cx, |this, cx| {
                    // An opening panel wants fresh numbers; the pump honors
                    // the stale flag on its next tick once the backoff allows.
                    if let Some(provider) = this.selected_session().map(|session| session.provider)
                        && this.provider_enabled(provider)
                    {
                        this.server.plan_usage_stale.insert(provider);
                    }
                    this.maybe_refresh_plan_usage(cx);
                    card_handle = this.menus.borrow().get(USAGE_METER_MENU_ID).cloned();
                    cx.notify();
                });
                if let Some(card) = card_handle {
                    card.focus_card_after_open(window);
                }
            } else {
                let mut composer_focus = None;
                let _ = weak.update(cx, |this, cx| {
                    composer_focus = Some(this.composer.read(cx).focus());
                    cx.notify();
                });
                if let Some(focus) = composer_focus {
                    window.focus(&focus, cx);
                }
            }
        });

        let percent = context.and_then(context_percent);
        let fill = match percent {
            Some(percent) if percent >= 95.0 => theme.danger,
            Some(percent) if percent >= 80.0 => theme.warning,
            _ => theme.gauge,
        };
        let tooltip = match (error, percent) {
            (Some(error), _) => SharedString::from(tr!("usage.refresh_failed", error = error)),
            (None, Some(percent)) => SharedString::from(tr!(
                "usage.context_used",
                percent = format!("{percent:.0}"),
                shortcut = crate::platform::primary_shortcut("⌘U", "Ctrl+U")
            )),
            (None, None) => SharedString::from(tr!(
                "usage.shortcut",
                shortcut = crate::platform::primary_shortcut("⌘U", "Ctrl+U")
            )),
        };

        let trigger = div()
            .id("usage-meter")
            .role(gpui::Role::Button)
            .aria_label(tooltip.clone())
            .aria_expanded(handle.is_open())
            .focus_visible(|style| style.bg(theme.overlay_strong))
            .h(tokens::size::control_xs())
            .px(px(5.0))
            .rounded(tokens::radius::xs())
            .flex()
            .items_center()
            .flex_none()
            .cursor_pointer()
            .hover(|element| element.bg(theme.overlay))
            .active(|element| element.bg(theme.overlay_strong))
            .when(handle.is_open(), |element| element.bg(theme.overlay_strong))
            .tooltip(Tooltip::text(tooltip))
            .child(context_gauge(percent, theme.border_strong, fill));

        let owner = cx.weak_entity();
        Some(popover(
            trigger,
            &handle,
            MenuAlign::AboveRight,
            move |handle, _, cx| {
                // This builder runs only for an open card. Borrow the plan
                // here so ordinary composer frames never clone its lanes.
                let Some(owner) = owner.upgrade() else {
                    return div().into_any_element();
                };
                let launcher = owner.read(cx);
                let plan = launcher.server.plan_usage.get(&provider);
                let error = launcher.server.plan_usage_error.get(&provider);
                let panel_error = error.map(|error| {
                    if plan.is_some() {
                        launcher.quota_failure_status(provider)
                    } else {
                        tr!("usage.unavailable", error = error)
                    }
                });
                let plan_loading = launcher.provider_enabled(provider)
                    && plan.is_none()
                    && error.is_none()
                    && !launcher.server.plan_usage_unconfigured.contains(&provider);
                usage_panel(
                    handle,
                    provider,
                    context,
                    plan,
                    panel_error.as_deref(),
                    plan_loading,
                    cx,
                )
            },
        ))
    }
}

/// Fraction of the window in use, capped at 100%. A provider (notably
/// OpenCode) can report a lifetime/cumulative token counter that exceeds the
/// model's window; the context can never be more than fully used, so anything
/// past the window reads as full rather than an impossible percentage.
fn context_percent(usage: ContextUsage) -> Option<f64> {
    usage
        .window
        .filter(|window| *window > 0)
        .map(|window| (usage.tokens as f64 * 100.0 / window as f64).min(100.0))
}

/// The trigger glyph backed by `gpui_component::progress::ProgressCircle`:
/// a ring whose arc fills clockwise as the context window does, over a faint
/// full track. An unknown fraction draws the track alone.
fn context_gauge(percent: Option<f64>, track: Hsla, fill: Hsla) -> AnyElement {
    let Some(value) = meter_value(percent) else {
        // An unknown window has no numeric value to announce to AccessKit.
        return div()
            .size_4()
            .rounded_full()
            .border_2()
            .border_color(track)
            .flex_none()
            .into_any_element();
    };
    crate::ui::motion::meter_reading(
        value,
        gpui_component::progress::ProgressCircle::new("usage-meter-gauge")
            .accessibility_label(tr!("usage.context_window"))
            .value(value)
            .color(fill)
            .flex_none(),
    )
}

fn meter_value(percent: Option<f64>) -> Option<f32> {
    percent
        .filter(|p| p.is_finite())
        .map(|p| p.clamp(0., 100.) as f32)
}

fn usage_panel(
    handle: &ContextMenuHandle,
    provider: ProviderKind,
    context: Option<ContextUsage>,
    plan: Option<&PlanUsage>,
    error: Option<&str>,
    plan_loading: bool,
    cx: &App,
) -> AnyElement {
    let theme = Theme::current(cx);
    let now = unix_time() as i64;
    let mut panel = div()
        // Focused on open so the surrounding menu context sees `escape`.
        .track_focus(handle.focus_handle())
        .w(px(320.0))
        .p(px(14.0))
        .rounded(tokens::radius::md())
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.raised)
        .flex()
        .flex_col()
        .gap(tokens::space::md())
        .text_size(tokens::font::subhead());

    // Keep the row visible while waiting for the first measurement.
    let usage = context.unwrap_or_default();
    let percent = context_percent(usage);
    let value = match (usage.window, percent) {
        (Some(window), Some(percent)) => format!(
            "{} / {} ({percent:.0}%)",
            format_tokens(usage.tokens.min(window)),
            format_tokens(window)
        ),
        // The transport reports occupancy but not the window size.
        _ if context.is_some() => format_tokens(usage.tokens),
        _ => "—".to_owned(),
    };
    panel = panel.child(
        div()
            .flex()
            .flex_col()
            .gap(px(7.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_color(theme.text)
                            .child(tr!("usage.context_window")),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text_tertiary)
                            .child(SharedString::from(value)),
                    ),
            )
            .child(meter_bar(
                "usage-meter-context",
                tr!("usage.context_window"),
                &theme,
                percent,
            )),
    );
    if plan.is_some() || error.is_some() || plan_loading {
        panel = panel.child(h_divider(theme.border));
    }

    if let Some(plan) = plan {
        if let Some(status) = error {
            panel = panel.child(
                Alert::warning("usage-panel-warning", SharedString::from(status.to_owned()))
                    .small(),
            );
        }
        let header = match &plan.plan_label {
            Some(label) => tr!("usage.plan_limits_named", plan = label),
            None => tr!("usage.plan_limits"),
        };
        let usage_url = match provider {
            ProviderKind::Claude => Some("https://claude.ai/settings/usage"),
            ProviderKind::Codex => Some("https://chatgpt.com/codex/settings/usage"),
            _ => None,
        };
        let header_row = div().flex().items_center().gap(px(6.0)).child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .truncate()
                .text_size(tokens::font::subhead())
                .text_color(theme.text_tertiary)
                .child(SharedString::from(header)),
        );
        panel = panel.child(match usage_url {
            Some(url) => button(
                "plan-usage-link",
                ButtonVariant::Ghost,
                ButtonSize::Sm,
                false,
                &theme,
            )
            .role(gpui::Role::Link)
            .w_full()
            .p_0()
            .tooltip(tr!("usage.open_account_settings"))
            .on_click(move |_, _, cx| cx.open_url(url))
            .child(header_row.w_full().child(icon(
                "icons/arrow-right.svg",
                10.0,
                theme.text_tertiary,
            )))
            .into_any_element(),
            None => header_row.into_any_element(),
        });
        for balance in &plan.balances {
            panel = panel.child(
                div()
                    .flex()
                    .justify_between()
                    .child(balance.display_label())
                    .child(format!(
                        "{:.2} {}",
                        balance.remaining,
                        balance.display_unit()
                    )),
            );
        }
        for (idx, window) in plan.windows.iter().enumerate() {
            let label = SharedString::from(window.display_label());
            panel = panel.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                // A long lane label gives way — truncated
                                // with an ellipsis — rather than pushing the
                                // reset time and percent past the card edge.
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_color(theme.text)
                                    .child(label.clone()),
                            )
                            .children(window.resets_at.map(|resets_at| {
                                div()
                                    .flex_none()
                                    .text_size(tokens::font::subhead())
                                    .text_color(theme.text_tertiary)
                                    .child(SharedString::from(reset_label(resets_at, now)))
                            }))
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(tokens::font::subhead())
                                    .text_color(theme.text_secondary)
                                    .child(SharedString::from(format!("{:.0}%", window.percent))),
                            ),
                    )
                    .child(meter_bar(
                        ("usage-meter-plan", idx),
                        label,
                        &theme,
                        Some(window.percent),
                    )),
            );
        }
        for reset in &plan.banked_resets {
            let summary = match reset.usable_now {
                Some(usable) => format!(
                    "{} · {}",
                    tr!("quota.banked", provider = reset.source, count = reset.count),
                    tr!("quota.usable_now", count = usable)
                ),
                None => tr!("quota.banked", provider = reset.source, count = reset.count),
            };
            panel = panel.child(
                div()
                    .text_size(tokens::font::subhead())
                    .text_color(theme.text_secondary)
                    .child(SharedString::from(summary)),
            );
        }
    } else if plan_loading {
        panel = panel.child(plan_skeleton(&theme));
    } else if let Some(error) = error {
        panel = panel.child(
            Alert::error("usage-panel-error", SharedString::from(error.to_owned()))
                .title(tr!("usage.plan_limits"))
                .small(),
        );
    }

    panel.into_any_element()
}

/// Placeholder for the plan section while its first fetch is in flight:
/// a header bar and two quota rows, pulsing gently via the shared skeleton
/// pulse clock (which honors Reduce Motion automatically).
fn plan_skeleton(theme: &Theme) -> AnyElement {
    let row = |label_width: f32, value_width: f32| {
        div()
            .flex()
            .flex_col()
            .gap(px(9.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(skeleton::line(label_width, 9.0, theme))
                    .child(div().flex_1())
                    .child(skeleton::line(value_width, 9.0, theme)),
            )
            .child(skeleton::track(theme))
    };
    skeleton::pulse(
        div()
            .flex()
            .flex_col()
            .gap(tokens::space::md())
            .child(skeleton::line(132.0, 9.0, theme))
            .child(row(96.0, 64.0))
            .child(row(120.0, 64.0)),
    )
}

/// An unknown quota draws only the empty track. Known values, including
/// sub-percent usage, stay exact in both the fill and the accessibility tree.
fn meter_bar(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    theme: &Theme,
    percent: Option<f64>,
) -> AnyElement {
    let Some(percent) = meter_value(percent) else {
        return div()
            .w_full()
            .h(px(3.0))
            .flex_none()
            .rounded_full()
            .bg(theme.overlay)
            .into_any_element();
    };
    let fill = if percent >= 95.0 {
        theme.danger
    } else if percent >= 80.0 {
        theme.warning
    } else {
        theme.gauge
    };
    crate::ui::motion::meter_reading(
        percent,
        gpui_component::progress::Progress::new(id)
            .accessibility_label(label)
            .value(percent)
            .color(fill)
            .h(px(3.0))
            .flex_none(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn live_meter_updates_preserve_accessibility_without_animation_frames(
        cx: &mut gpui::TestAppContext,
    ) {
        struct Meters {
            value: f64,
        }
        impl Render for Meters {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let theme = Theme::current(cx);
                div()
                    .w(px(180.))
                    .flex()
                    .flex_col()
                    .child(context_gauge(
                        Some(self.value),
                        theme.border_strong,
                        theme.gauge,
                    ))
                    .child(meter_bar(
                        "usage-meter-context",
                        "Context",
                        &theme,
                        Some(self.value),
                    ))
                    .child(meter_bar("usage-meter-plan", "Plan", &theme, Some(1.)))
            }
        }

        cx.update(gpui_component::init);
        cx.update(|cx| cx.set_reduce_motion(false));
        let (view, cx) = cx.add_window_view(|_, _| Meters { value: 0. });
        cx.simulate_accessibility_activation();
        cx.run_until_parked();
        let mut ids = None;
        // Two changing controls cross the fixed plan reading of 1%.
        // The three meters must remain distinct throughout.
        for value in [0., 0.5, 0.75, 1., 1.25] {
            view.update(cx, |meters, cx| {
                meters.value = value;
                cx.notify();
            });
            cx.run_until_parked();
            cx.update(|window, cx| {
                assert_eq!(window.simulate_next_frame(cx), 0);
                let tree: serde_json::Value =
                    serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
                let meters: Vec<_> = tree["nodes"]
                    .as_object()
                    .unwrap()
                    .values()
                    .filter(|node| node["aria"]["role"] == "ProgressIndicator")
                    .collect();
                assert_eq!(meters.len(), 3);
                let mut current = Vec::new();
                for node in meters {
                    let aria = &node["aria"];
                    let expected = if aria["label"] == "Plan" { 1. } else { value };
                    assert_eq!(aria["numeric_value"].as_f64(), Some(expected));
                    current.push((
                        aria["label"].as_str().unwrap().to_owned(),
                        node["accesskit_id"].as_str().unwrap().to_owned(),
                    ));
                }
                current.sort();
                assert_eq!(ids.get_or_insert_with(|| current.clone()), &current);
            });
        }
    }

    #[test]
    fn meter_values_distinguish_unknown_zero_and_small_measurements() {
        assert_eq!(meter_value(None), None);
        assert_eq!(meter_value(Some(f64::NAN)), None);
        assert_eq!(meter_value(Some(0.)), Some(0.));
        assert_eq!(meter_value(Some(0.125)), Some(0.125));
        assert_eq!(meter_value(Some(1.)), Some(1.));
        assert_eq!(meter_value(Some(200.)), Some(100.));
        assert_eq!(meter_value(Some(-1.)), Some(0.));
    }

    #[test]
    fn context_percent_caps_at_full_when_provider_over_reports() {
        // OpenCode reports lifetime/cumulative session counters that can run
        // far past the model's window; the meter must read "full", never an
        // impossible percentage like 472%.
        let usage = ContextUsage {
            tokens: 4_718_002,
            window: Some(1_000_000),
        };
        assert_eq!(context_percent(usage), Some(100.0));
    }

    #[test]
    fn context_percent_reports_partial_usage_verbatim() {
        let usage = ContextUsage {
            tokens: 250_000,
            window: Some(1_000_000),
        };
        assert_eq!(context_percent(usage), Some(25.0));
    }

    #[test]
    fn context_percent_is_none_without_a_positive_window() {
        assert_eq!(
            context_percent(ContextUsage {
                tokens: 4_718_002,
                window: None,
            }),
            None
        );
        assert_eq!(
            context_percent(ContextUsage {
                tokens: 4_718_002,
                window: Some(0),
            }),
            None
        );
    }
}
