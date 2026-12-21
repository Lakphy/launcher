//! Account limits and the daemon's observed history. History preparation and
//! I/O happen on a worker; the canvas shares one prepared history across all series.
mod model;
mod plot;

use std::collections::HashSet;

use super::*;
use crate::usage::QuotaSample;

use self::model::{
    QuotaAnchor, QuotaRange, QuotaView, format_local_datetime, local_stamp, ordered_quota_tabs,
    parse_custom_range, quota_reset_summary, quota_tab_target,
};
use self::plot::{QuotaPlot, series_color, series_key};

pub(super) struct QuotaPage {
    pub provider: Option<ProviderKind>,
    manual_provider: Option<ProviderKind>,
    // Missing entries have not been checked yet.
    pub(super) has_observations: HashMap<ProviderKind, bool>,
    range: QuotaRange,
    range_editor: Option<RangeEditor>,
    samples: Option<Arc<[QuotaSample]>>,
    history: Option<QuotaView>,
    error: Option<String>,
    generation: u64,
    hidden_series: HashSet<String>,
    hovered_series: Option<String>,
    refresh_focus: FocusHandle,
    tab_focus: Vec<FocusHandle>,
}

impl QuotaPage {
    pub fn new(cx: &mut Context<Launcher>) -> Self {
        Self {
            provider: None,
            manual_provider: None,
            has_observations: HashMap::new(),
            range: QuotaRange::Week,
            range_editor: None,
            samples: None,
            history: None,
            error: None,
            generation: 0,
            hidden_series: HashSet::new(),
            hovered_series: None,
            refresh_focus: cx.focus_handle(),
            tab_focus: ProviderKind::ALL
                .iter()
                .map(|_| cx.focus_handle())
                .collect(),
        }
    }
}

struct RangeEditor {
    start: Entity<TextInput>,
    end: Entity<TextInput>,
    invalid: bool,
}

impl Launcher {
    fn enabled_quota_tabs(&self) -> impl Iterator<Item = (usize, ProviderKind)> + '_ {
        ordered_quota_tabs(&self.quota_page.has_observations)
            .filter(|(_, p)| self.provider_enabled(*p))
    }

    pub(super) fn reset_instance_quota(&mut self, provider: ProviderKind) {
        self.clear_plan_usage(provider);
        self.quota_page.has_observations.remove(&provider);
        if self.quota_page.provider == Some(provider) {
            self.quota_page.generation += 1;
            self.quota_page.samples = None;
            self.quota_page.history = None;
            self.quota_page.error = None;
        }
    }

    pub(super) fn open_quota_history(&mut self, cx: &mut Context<Self>) {
        self.quota_page.manual_provider = None;
        self.load_quota_history(cx);
    }

    /// Load quota history focused on a single provider (used by the per-provider
    /// settings page's Quota tab).
    pub(super) fn open_quota_history_for(
        &mut self,
        provider: ProviderKind,
        cx: &mut Context<Self>,
    ) {
        self.quota_page.manual_provider = Some(provider);
        if self.quota_page.provider != Some(provider) {
            self.quota_page.provider = Some(provider);
            self.quota_page.samples = None;
            self.quota_page.history = None;
            self.quota_page.error = None;
            self.quota_page.hidden_series.clear();
            self.quota_page.hovered_series = None;
        }
        self.load_quota_history_for(provider, cx);
    }

    fn update_quota_selection(&mut self) -> bool {
        // When viewing a specific provider's Quota tab, stay locked to that provider.
        if let Some(AppPage::Provider(provider)) = self.active_page {
            if self.quota_page.provider == Some(provider) {
                return false;
            }
            self.quota_page.provider = Some(provider);
            self.quota_page.generation += 1;
            self.quota_page.samples = None;
            self.quota_page.history = None;
            self.quota_page.error = None;
            self.quota_page.hidden_series.clear();
            self.quota_page.hovered_series = None;
            return true;
        }
        self.quota_page.manual_provider = self
            .quota_page
            .manual_provider
            .filter(|p| self.provider_enabled(*p));
        let selected = self
            .quota_page
            .manual_provider
            .or_else(|| self.enabled_quota_tabs().next().map(|(_, p)| p));
        if self.quota_page.provider == selected {
            return false;
        }
        self.quota_page.provider = selected;
        self.quota_page.generation += 1;
        self.quota_page.samples = None;
        self.quota_page.history = None;
        self.quota_page.error = None;
        self.quota_page.hidden_series.clear();
        self.quota_page.hovered_series = None;
        true
    }

    pub(super) fn sync_quota_selection(&mut self, cx: &mut Context<Self>) {
        if self.update_quota_selection() && self.is_viewing_quota() {
            self.load_quota_history(cx);
        }
    }

    pub(super) fn load_quota_history(&mut self, cx: &mut Context<Self>) {
        self.update_quota_selection();
        let Some(provider) = self.quota_page.provider else {
            return;
        };
        self.load_quota_history_for(provider, cx);
    }

    fn load_quota_history_for(&mut self, provider: ProviderKind, cx: &mut Context<Self>) {
        self.quota_page.generation += 1;
        let generation = self.quota_page.generation;
        let daemon = self.daemon.client();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        launcher_client::Command::LoadQuotaHistory { provider },
                    )? {
                        launcher_client::ResponsePayload::QuotaHistory {
                            samples,
                            providers_with_data,
                        } => {
                            let availability = match providers_with_data {
                                Some(providers) => ProviderKind::ALL
                                    .into_iter()
                                    .map(|kind| (kind, providers.contains(&kind)))
                                    .collect::<Vec<_>>(),
                                // Older daemons only return the selected provider's samples.
                                None => vec![(
                                    provider,
                                    samples.iter().any(|s| {
                                        s.usage
                                            .as_ref()
                                            .is_some_and(crate::usage::PlanUsage::has_quota)
                                    }),
                                )],
                            };
                            Ok((Arc::<[QuotaSample]>::from(samples), availability))
                        }
                        _ => anyhow::bail!("unexpected quota history response"),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.quota_page.generation != generation {
                    return;
                }
                match result {
                    Ok((samples, availability)) => {
                        this.quota_page.has_observations.extend(availability);
                        // Mirror the latest persisted snapshot into `plan_usage`
                        // if we have not fetched this provider live yet.
                        if !this.plan_usage.contains_key(&provider)
                            && let Some((at, latest)) = samples
                                .iter()
                                .rev()
                                .find_map(|s| s.usage.as_ref().map(|usage| (s.at, usage)))
                        {
                            this.plan_usage_received_at.insert(provider, at);
                            this.plan_usage.insert(provider, latest.clone());
                        }
                        this.quota_page.samples = Some(samples);
                        this.quota_page.error = None;
                        this.sync_quota_selection(cx);
                        if this.quota_page.provider == Some(provider) {
                            this.prepare_quota_view(cx);
                        }
                    }
                    Err(e) => this.quota_page.error = Some(e.to_string()),
                }
                if this.is_viewing_quota() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn prepare_quota_view(&self, cx: &mut Context<Self>) {
        let (Some(provider), Some(samples)) =
            (self.quota_page.provider, self.quota_page.samples.clone())
        else {
            return;
        };
        let range = self.quota_page.range;
        cx.spawn(async move |this, cx| {
            let (samples, view) = cx
                .background_executor()
                .spawn(async move {
                    let view = range.prepare(
                        &samples,
                        usage_meter::poll_interval(provider),
                        Utc::now().timestamp(),
                    );
                    (samples, view)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.quota_page.range == range
                    && this
                        .quota_page
                        .samples
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &samples))
                {
                    this.quota_page.history = Some(view);
                    if this.is_viewing_quota() {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn set_quota_range(&mut self, range: QuotaRange, cx: &mut Context<Self>) {
        self.quota_page.range_editor = None;
        if self.quota_page.range != range {
            self.quota_page.range = range;
            self.quota_page.history = None;
            self.prepare_quota_view(cx);
        }
        cx.notify();
    }

    fn edit_quota_range(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (from, until) = self.quota_page.range.bounds(Utc::now().timestamp());
        let mut field = |at| {
            cx.new(|cx| {
                let mut input = TextInput::new(window, cx);
                input.set_content(format_local_datetime(at, "%Y-%m-%d %H:%M"), cx);
                input
            })
        };
        let start = field(from);
        let end = field(until);
        for field in [&start, &end] {
            cx.subscribe(field, |this, _, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Submit(_)) {
                    this.apply_quota_range(cx);
                }
            })
            .detach();
        }
        let focus = start.read(cx).focus();
        self.quota_page.range_editor = Some(RangeEditor {
            start,
            end,
            invalid: false,
        });
        window.on_next_frame(move |window, cx| window.focus(&focus, cx));
        cx.notify();
    }

    fn apply_quota_range(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.quota_page.range_editor else {
            return;
        };
        if let Some(range) = parse_custom_range(
            editor.start.read(cx).content(),
            editor.end.read(cx).content(),
        ) {
            self.set_quota_range(range, cx);
        } else {
            editor.invalid = true;
            cx.notify();
        }
    }

    fn toggle_quota_series(&mut self, key: String, total_series: usize, cx: &mut Context<Self>) {
        if total_series <= 1 {
            return;
        }
        if !self.quota_page.hidden_series.remove(&key) {
            // Keep at least one series visible so the chart never becomes blank.
            let visible_count = total_series.saturating_sub(self.quota_page.hidden_series.len());
            if visible_count <= 1 {
                return;
            }
            if self.quota_page.hovered_series.as_deref() == Some(key.as_str()) {
                self.quota_page.hovered_series = None;
            }
            self.quota_page.hidden_series.insert(key);
        }
        cx.notify();
    }

    fn set_hovered_quota_series(&mut self, key: Option<String>, cx: &mut Context<Self>) {
        if self.quota_page.hovered_series != key {
            self.quota_page.hovered_series = key;
            cx.notify();
        }
    }

    fn select_quota_provider(&mut self, provider: ProviderKind, cx: &mut Context<Self>) {
        if !self.provider_enabled(provider) {
            return;
        }
        self.quota_page.manual_provider = Some(provider);
        self.sync_quota_selection(cx);
        if !self.plan_usage.contains_key(&provider)
            && !self.plan_usage_unconfigured.contains(&provider)
            && !self.plan_usage_pending.contains_key(&provider)
        {
            self.refresh_plan_usage_for(provider, false, cx);
        }
        cx.notify();
    }

    fn refresh_quotas(&mut self, cx: &mut Context<Self>) {
        // Trigger a forced refresh for every enabled provider that is not
        // already in flight, so one slow CLI probe never blocks refreshing
        // the rest. History reloads when daemon updates or responses land.
        let mut started = false;
        if let Some(selected) = self.quota_page.provider
            && self.provider_enabled(selected)
            && !self.plan_usage_pending.contains_key(&selected)
        {
            self.refresh_plan_usage_for(selected, true, cx);
            started = true;
        }
        for provider in ProviderKind::ALL {
            if Some(provider) == self.quota_page.provider {
                continue;
            }
            if self.provider_enabled(provider) && !self.plan_usage_pending.contains_key(&provider) {
                self.refresh_plan_usage_for(provider, true, cx);
                started = true;
            }
        }
        if started {
            cx.notify();
        }
    }

    pub(super) fn quota_failure_status(&self, provider: ProviderKind) -> String {
        let mut status = tr!("quota.failed");
        if let Some(at) = self.plan_usage_received_at.get(&provider) {
            status.push_str(" · ");
            status.push_str(&tr!("quota.last_success", time = local_stamp(*at)));
        }
        status
    }

    fn quota_status(&self, provider: ProviderKind) -> Option<String> {
        if self.plan_usage_error.contains_key(&provider) {
            return Some(self.quota_failure_status(provider));
        }
        if self.plan_usage_unconfigured.contains(&provider) {
            return Some(match provider {
                ProviderKind::OpenCode => tr!("quota.no_go"),
                ProviderKind::Pi => tr!("quota.no_pi"),
                ProviderKind::Fx => tr!("quota.no_fx"),
                ProviderKind::DeepSeek => tr!("quota.no_deepseek"),
                _ => tr!("quota.no_account"),
            });
        }
        match self.plan_usage.get(&provider) {
            None => Some(tr!("quota.waiting")),
            Some(plan) if !plan.has_quota() => Some(tr!("quota.no_values")),
            Some(_) => None,
        }
    }

    pub(super) fn render_quota_settings(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current(cx);
        let Some(provider) = self
            .quota_page
            .provider
            .filter(|p| self.provider_enabled(*p))
        else {
            let message = if self.provider_detection_checked_at.is_none()
                && self.provider_detection_remaining > 0
            {
                tr!("common.checking")
            } else {
                tr!("models.no_providers_description")
            };
            return div()
                .mt(px(16.))
                .text_size(tokens::font::body())
                .text_color(theme.text_secondary)
                .child(message)
                .into_any_element();
        };
        let mut tabs = div()
            .w_full()
            .flex()
            .flex_wrap()
            .gap(px(4.))
            .pb(px(10.))
            .border_b_1()
            .border_color(theme.border);
        let fade = if theme.is_dark { 0.65 } else { 0.30 };
        let muted_label = theme
            .text_secondary
            .blend(theme.text_tertiary.opacity(fade));
        for (index, agent) in self.enabled_quota_tabs() {
            let selected = agent == provider;
            let no_data = self.quota_page.has_observations.get(&agent) == Some(&false);
            let mark_opacity = if no_data { 0.45 } else { 1.0 };
            tabs = tabs.child(
                div()
                    .id(("quota-agent", index))
                    .track_focus(&self.quota_page.tab_focus[index])
                    .tab_index(0)
                    .tab_stop(selected)
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .h(px(tokens::size::ROW_STANDARD))
                    .px(px(10.))
                    .rounded(tokens::radius::sm())
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .cursor_pointer()
                    .text_size(tokens::font::subhead())
                    .line_height(tokens::font::subhead_line())
                    .text_color(match (no_data, selected) {
                        (true, false) => muted_label,
                        (false, true) => theme.text,
                        _ => theme.text_secondary,
                    })
                    .when(selected, |el| {
                        el.bg(theme.overlay)
                            .border_color(theme.border_strong)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .hover(|el| {
                        let style = el.bg(theme.overlay);
                        if no_data {
                            style.text_color(theme.text_secondary)
                        } else {
                            style
                        }
                    })
                    .active(|el| el.bg(theme.overlay_strong))
                    .focus_visible(|el| el.border_color(theme.accent))
                    .child(provider_brand_mark(agent, 15., mark_opacity, &theme))
                    .child(agent.short_name())
                    .when(no_data, |el| el.child("–"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        window.focus(&this.quota_page.tab_focus[index], cx);
                        this.select_quota_provider(agent, cx);
                    }))
                    .on_key_down(cx.listener(move |this, e: &KeyDownEvent, window, cx| {
                        if e.keystroke.modifiers.modified() {
                            return;
                        }
                        let tabs: Vec<_> = this.enabled_quota_tabs().collect();
                        let Some((next, provider)) =
                            quota_tab_target(&tabs, agent, &e.keystroke.key)
                        else {
                            return;
                        };
                        window.focus(&this.quota_page.tab_focus[next], cx);
                        this.select_quota_provider(provider, cx);
                        cx.stop_propagation();
                    })),
            );
        }
        div()
            .tab_group()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(16.))
            .mt(px(12.))
            .text_size(tokens::font::subhead())
            .text_color(theme.text_secondary)
            .child(tabs)
            .child(self.render_quota_provider_body(provider, true, window, cx))
            .into_any_element()
    }

    /// Provider-scoped quota body (controls, status, live history chart,
    /// anchor card, banked resets) shared by the Quota dashboard and each
    /// provider's Quota settings tab.
    pub(super) fn render_quota_provider_body(
        &self,
        provider: ProviderKind,
        show_provider_title: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let selected_pending = self.plan_usage_pending.contains_key(&provider);
        let provider_view = matches!(self.active_page, Some(AppPage::Provider(_)));
        let refresh_disabled = provider_view && !self.provider_enabled(provider);
        let refresh_glyph: AnyElement = if selected_pending {
            motion::spin(icon(
                "icons/loader-circle.svg",
                tokens::size::ICON_SM,
                theme.text_secondary,
            ))
        } else {
            icon(
                "icons/rotate-cw.svg",
                tokens::size::ICON_SM,
                theme.text_secondary,
            )
            .into_any_element()
        };
        let refresh = button(
            "quota-refresh",
            ButtonVariant::Secondary,
            ButtonSize::Md,
            refresh_disabled,
            &theme,
        )
        .track_focus(&self.quota_page.refresh_focus)
        .tab_stop(true)
        .child(refresh_glyph)
        .child(if selected_pending {
            tr!("quota.refreshing")
        } else {
            tr!("common.refresh")
        })
        .when(!refresh_disabled, |el| {
            el.on_activation(cx, move |s, _, cx| {
                if matches!(s.active_page, Some(AppPage::Provider(_))) {
                    if s.provider_enabled(provider) && !s.plan_usage_pending.contains_key(&provider)
                    {
                        s.refresh_plan_usage_for(provider, true, cx);
                        cx.notify();
                    }
                } else {
                    s.refresh_quotas(cx);
                }
            })
        });
        let selected = self.quota_page.range;
        let custom_open = self.quota_page.range_editor.is_some();
        let custom_selected = custom_open || matches!(selected, QuotaRange::Custom { .. });
        let seg_count = QuotaRange::CHOICES.len() + 1;
        let mut range_bar = segmented::group(&theme);
        for (index, range) in QuotaRange::CHOICES.into_iter().enumerate() {
            let is_selected = !custom_open && selected == range;
            range_bar = range_bar.child(
                segmented::item(
                    SharedString::from(format!("quota-range-{index}")),
                    index,
                    seg_count,
                    is_selected,
                    false,
                    &theme,
                )
                .child(range.short_label())
                .on_activation(cx, move |this, _, cx| {
                    this.set_quota_range(range, cx);
                }),
            );
        }
        range_bar = range_bar.child(
            segmented::item(
                "quota-range-custom",
                QuotaRange::CHOICES.len(),
                seg_count,
                custom_selected,
                false,
                &theme,
            )
            .child(tr!("quota.range_custom_short"))
            .on_activation(cx, |this, window, cx| {
                if this.quota_page.range_editor.is_some() {
                    this.quota_page.range_editor = None;
                    cx.notify();
                } else {
                    this.edit_quota_range(window, cx);
                }
            }),
        );
        let plan_label = self
            .plan_usage
            .get(&provider)
            .and_then(|p| p.plan_label.as_ref());
        let title = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .when(show_provider_title, |row| {
                row.child(
                    div()
                        .text_size(tokens::font::title())
                        .text_color(theme.text)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(provider.display_name()),
                )
            })
            .children(plan_label.map(|label| {
                div()
                    .px(px(8.))
                    .py(px(2.))
                    .rounded_full()
                    .bg(theme.overlay)
                    .border_1()
                    .border_color(theme.border)
                    .text_size(tokens::font::caption())
                    .line_height(tokens::font::caption_line())
                    .text_color(theme.text_secondary)
                    .child(label.clone())
            }));
        let chart_height = (f32::from(window.viewport_size().height) * 0.44).clamp(270., 460.);
        let mut page = div()
            .when(!show_provider_title, |el| el.tab_group())
            .w_full()
            .flex()
            .flex_col()
            .gap(px(14.))
            .text_size(tokens::font::subhead())
            .text_color(theme.text_secondary)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(10.))
                    .child(title)
                    .child(range_bar)
                    .child(refresh),
            );
        if let Some(editor) = &self.quota_page.range_editor {
            let field = |id: &'static str, label: String, input: &Entity<TextInput>| {
                div()
                    .flex()
                    .flex_col()
                    .gap(tokens::space::xs())
                    .child(
                        div()
                            .text_size(tokens::font::caption())
                            .text_color(theme.text_secondary)
                            .child(label),
                    )
                    .child(
                        TextField::new(id, input.clone())
                            .w(px(164.0))
                            .invalid(editor.invalid),
                    )
            };
            page = page.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_end()
                    .gap(px(10.))
                    .px(px(14.))
                    .py(px(10.))
                    .rounded(tokens::radius::md())
                    .bg(theme.composer)
                    .border_1()
                    .border_color(theme.border)
                    .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
                        if e.keystroke.key == "escape" {
                            this.quota_page.range_editor = None;
                            cx.notify();
                            cx.stop_propagation();
                        }
                    }))
                    .child(field(
                        "quota-start",
                        tr!("quota.range_start"),
                        &editor.start,
                    ))
                    .child(field("quota-end", tr!("quota.range_end"), &editor.end))
                    .child(
                        button(
                            "quota-apply",
                            ButtonVariant::Secondary,
                            ButtonSize::Md,
                            false,
                            &theme,
                        )
                        .tab_stop(true)
                        .child(tr!("quota.apply"))
                        .on_activation(cx, |this, _, cx| this.apply_quota_range(cx)),
                    ),
            );
            if editor.invalid {
                page = page.child(
                    div()
                        .text_color(theme.warning)
                        .child(tr!("quota.invalid_range")),
                );
            }
        } else if let QuotaRange::Custom { start, end } = selected {
            page = page.child(
                div()
                    .text_size(tokens::font::caption())
                    .text_color(theme.text_tertiary)
                    .child(format!(
                        "{} – {}",
                        format_local_datetime(start, "%Y-%m-%d %H:%M"),
                        format_local_datetime(end, "%Y-%m-%d %H:%M")
                    )),
            );
        }
        if let Some(instance) = self.instance_status(provider) {
            page = page.child(instance);
        }
        // Account state can change while older observations are still available.
        if let Some(status) = self.quota_status(provider) {
            page = page.child(status);
        }
        for error in [
            self.plan_usage_error.get(&provider),
            self.quota_page.error.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            page = page.child(div().text_color(theme.warning).child(error.clone()));
        }
        if let Some(view) = &self.quota_page.history {
            let history = &view.history;
            let now = Utc::now().timestamp();
            if !history.observations.is_empty() {
                let total_series = history.series.len();
                let mut visible_mask = 0u64;
                for (idx, series) in history.series.iter().enumerate() {
                    if idx < 64 && !self.quota_page.hidden_series.contains(&series.key) {
                        visible_mask |= 1u64 << idx;
                    }
                }
                if visible_mask == 0 && total_series > 0 {
                    visible_mask = u64::MAX;
                }
                let focused_series = self.quota_page.hovered_series.as_deref().and_then(|key| {
                    history.series.iter().position(|s| {
                        s.key == key && !self.quota_page.hidden_series.contains(&s.key)
                    })
                });

                let latest_measured_at = history.observations.last().map(|obs| obs.at);
                let mut legend = div().w_full().flex().flex_wrap().gap(px(10.));
                for (idx, series) in history.series.iter().enumerate() {
                    let latest = series.points.last().expect("series has readings");
                    let reset_caption = series
                        .reset
                        .filter(|t| *t > now)
                        .map(|reset| quota_reset_summary(reset, now));
                    let style = series.style_index;
                    let ink = series_color(style, theme);
                    let is_hidden = idx < 64 && (visible_mask & (1u64 << idx)) == 0;
                    let is_focused = focused_series == Some(idx);
                    let can_toggle = total_series > 1;
                    let delta = latest.value - series.first_value;
                    let delta_badge = series.formatted_delta(delta).map(|text| {
                        let (fg, bg) = if delta > 0. {
                            (theme.success, theme.success_soft())
                        } else {
                            (theme.text_secondary, theme.overlay)
                        };
                        div()
                            .flex_none()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded_full()
                            .bg(bg)
                            .text_size(sp(10.5))
                            .line_height(sp(14.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .child(text)
                    });
                    let (obs_min, obs_max) = series.observed_bounds;
                    let range_whisper = ((obs_max - obs_min).abs()
                        >= if series.currency.is_some() { 0.01 } else { 1.0 })
                    .then(|| {
                        tr!(
                            "quota.low_high",
                            min = series.formatted_compact(obs_min),
                            max = series.formatted_compact(obs_max)
                        )
                    });
                    let progress_bar = series.currency.is_none().then(|| {
                        let ratio = (latest.value as f32 / 100.).clamp(0., 1.);
                        div()
                            .w_full()
                            .h(px(3.5))
                            .rounded_full()
                            .bg(theme.overlay_strong)
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui::relative(ratio))
                                    .rounded_full()
                                    .bg(if is_hidden { theme.text_ghost } else { ink }),
                            )
                    });
                    let card_key_toggle = series.key.clone();
                    let card_key_hover = series.key.clone();
                    let tile_bg = theme.inset;
                    let border_col = if is_focused {
                        ink.opacity(if theme.is_dark { 0.55 } else { 0.48 })
                    } else {
                        theme.border
                    };
                    legend = legend.child(
                        div()
                            .id(("quota-series-card", idx))
                            .flex_1()
                            .min_w(px(196.))
                            .px(px(13.))
                            .py(px(10.))
                            .rounded(tokens::radius::md())
                            .bg(tile_bg)
                            .border_1()
                            .border_color(border_col)
                            .when(can_toggle, |el| {
                                el.tab_index(0)
                                    .tab_stop(true)
                                    .cursor_pointer()
                                    .focus_visible(|s| s.border_color(theme.accent))
                                    .on_activation(cx, move |this, _, cx| {
                                        this.toggle_quota_series(
                                            card_key_toggle.clone(),
                                            total_series,
                                            cx,
                                        );
                                    })
                            })
                            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                let next = if *hovered {
                                    Some(card_key_hover.clone())
                                } else if this.quota_page.hovered_series.as_deref()
                                    == Some(card_key_hover.as_str())
                                {
                                    None
                                } else {
                                    return;
                                };
                                this.set_hovered_quota_series(next, cx);
                            }))
                            .when(is_hidden, |el| el.opacity(0.48))
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap(px(7.))
                                            .child(series_key(
                                                style,
                                                if is_hidden { theme.text_ghost } else { ink },
                                                tile_bg,
                                            ))
                                            .child(
                                                div()
                                                    .truncate()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(theme.text_secondary)
                                                    .child(series.label.clone()),
                                            ),
                                    )
                                    .children(if is_hidden {
                                        Some(
                                            div()
                                                .flex_none()
                                                .px(px(6.))
                                                .py(px(1.))
                                                .rounded_full()
                                                .bg(theme.overlay)
                                                .text_size(sp(10.5))
                                                .line_height(sp(14.))
                                                .text_color(theme.text_tertiary)
                                                .child(tr!("quota.series_hidden")),
                                        )
                                    } else {
                                        delta_badge
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .justify_between()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_size(tokens::font::page_title())
                                            .line_height(tokens::font::page_title_line())
                                            .text_color(theme.text)
                                            .child(series.formatted(latest.value)),
                                    )
                                    .children(range_whisper.map(|text| {
                                        div()
                                            .text_size(tokens::font::caption())
                                            .text_color(theme.text_tertiary)
                                            .child(text)
                                    })),
                            )
                            .children(progress_bar)
                            .children(reset_caption.map(|text| {
                                div()
                                    .text_size(tokens::font::caption())
                                    .line_height(tokens::font::caption_line())
                                    .text_color(theme.text_tertiary)
                                    .child(text)
                            })),
                    );
                }

                let footer_note = match latest_measured_at {
                    Some(at) => format!(
                        "{} · {}",
                        tr!("quota.measured", time = local_stamp(at)),
                        tr!("quota.legend")
                    ),
                    None => tr!("quota.legend"),
                };
                page = page.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .bg(theme.composer)
                        .border_1()
                        .border_color(theme.border)
                        .rounded(tokens::radius::lg())
                        .px(px(18.))
                        .py(px(16.))
                        .child(legend.pb(px(14.)).border_b_1().border_color(theme.border))
                        .child(div().pt(px(8.)).child(QuotaPlot {
                            history: Arc::clone(history),
                            ticks: view.ticks.clone(),
                            start: view.start,
                            end: view.end,
                            height: chart_height,
                            theme,
                            provider,
                            visible_mask,
                            focused_series,
                        }))
                        .child(
                            div()
                                .mt(px(10.))
                                .pt(px(10.))
                                .border_t_1()
                                .border_color(theme.border)
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .text_size(tokens::font::caption())
                                .text_color(theme.text_tertiary)
                                .child(footer_note)
                                .when(total_series > 1, |el| {
                                    el.child(tr!("quota.click_to_toggle"))
                                }),
                        ),
                );
            } else if let Some(anchor) = &view.anchor {
                page = page.child(render_anchor_card(anchor, now, theme));
            } else if view.resets.as_ref().is_none_or(|(_, r)| r.is_empty()) {
                page = page.child(tr!("quota.empty"));
            }
            if let Some((at, resets)) = &view.resets {
                for reset in resets {
                    page = page.child(render_banked_resets_block(*at, reset, theme));
                }
            }
        } else if self.quota_page.error.is_none() {
            page = page.child(quota_skeleton(&theme));
        }
        page.child(
            div()
                .text_size(tokens::font::caption())
                .line_height(tokens::font::caption_line())
                .text_color(theme.text_tertiary)
                .child(tr!("quota.cadence")),
        )
    }
}

fn quota_skeleton(theme: &Theme) -> AnyElement {
    skeleton::pulse(
        div()
            .flex()
            .flex_col()
            .gap(tokens::space::md())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(tokens::space::lg())
                    .child(skeleton::line(120.0, 12.0, theme))
                    .child(skeleton::line(96.0, 12.0, theme)),
            )
            .child(skeleton::block(220.0, tokens::radius::md(), theme))
            .child(skeleton::line(210.0, 9.0, theme)),
    )
}

fn render_anchor_card(anchor: &QuotaAnchor, now: i64, theme: Theme) -> impl IntoElement {
    let tile_bg = theme.inset;
    let mut metrics = div().w_full().flex().flex_wrap().gap(px(10.));
    let mut style = 0usize;
    for lane in &anchor.usage.windows {
        let ink = series_color(style, theme);
        let remaining = (100. - lane.percent).clamp(0., 100.);
        let subtitle = lane
            .resets_at
            .filter(|t| *t > now)
            .map(|reset| quota_reset_summary(reset, now));
        metrics = metrics.child(
            div()
                .flex_1()
                .min_w(px(188.))
                .px(px(13.))
                .py(px(10.))
                .rounded(tokens::radius::md())
                .bg(tile_bg)
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .child(series_key(style, ink, tile_bg))
                        .child(
                            div()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text_secondary)
                                .child(lane.display_label()),
                        ),
                )
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(tokens::font::page_title())
                        .line_height(tokens::font::page_title_line())
                        .text_color(theme.text)
                        .child(format!("{remaining:.0}%")),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(3.5))
                        .rounded_full()
                        .bg(theme.overlay_strong)
                        .child(
                            div()
                                .h_full()
                                .w(gpui::relative((remaining as f32 / 100.).clamp(0., 1.)))
                                .rounded_full()
                                .bg(ink),
                        ),
                )
                .children(subtitle.map(|s| {
                    div()
                        .text_size(tokens::font::caption())
                        .text_color(theme.text_tertiary)
                        .child(s)
                })),
        );
        style += 1;
    }
    for balance in &anchor.usage.balances {
        let ink = series_color(style, theme);
        metrics = metrics.child(
            div()
                .flex_1()
                .min_w(px(188.))
                .px(px(13.))
                .py(px(10.))
                .rounded(tokens::radius::md())
                .bg(tile_bg)
                .border_1()
                .border_color(theme.border)
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(7.))
                        .child(series_key(style, ink, tile_bg))
                        .child(
                            div()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text_secondary)
                                .child(balance.display_label()),
                        ),
                )
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(tokens::font::page_title())
                        .line_height(tokens::font::page_title_line())
                        .text_color(theme.text)
                        .child(format!(
                            "{:.2} {}",
                            balance.remaining,
                            balance.display_unit()
                        )),
                ),
        );
        style += 1;
    }
    let mut card = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(12.))
        .bg(theme.composer)
        .border_1()
        .border_color(theme.border)
        .rounded(tokens::radius::lg())
        .px(px(18.))
        .py(px(16.))
        .child(div().text_size(tokens::font::subhead()).child(tr!(
            "quota.last_observed",
            time = format_local_datetime(anchor.at, "%Y-%m-%d %H:%M")
        )));
    if !anchor.usage.windows.is_empty() || !anchor.usage.balances.is_empty() {
        card = card.child(metrics);
    }
    for reset in &anchor.usage.banked_resets {
        card = card.child(render_banked_resets_block(anchor.at, reset, theme));
    }
    card
}

fn render_banked_resets_block(
    at: i64,
    reset: &crate::usage::BankedResets,
    theme: Theme,
) -> impl IntoElement {
    let mut block = div().flex().flex_col().gap(px(8.)).child(
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(tr!(
                        "quota.banked",
                        provider = reset.source,
                        count = reset.count
                    )),
            )
            .children(reset.usable_now.map(|n| tr!("quota.usable_now", count = n)))
            .child(tr!("quota.measured", time = local_stamp(at))),
    );
    if reset.count > 0 {
        let mut details = div().flex().flex_col().gap(px(8.));
        for grant in &reset.grants {
            details = details.child(reset_grant_row(grant, theme));
        }
        let listed = reset.grants.iter().map(|g| u64::from(g.count)).sum::<u64>();
        if listed < u64::from(reset.count) {
            details = details.child(tr!(
                "quota.grants_missing",
                count = u64::from(reset.count) - listed
            ));
        }
        block = block.child(details);
    }
    block
}

fn reset_grant_row(grant: &crate::usage::ResetGrant, theme: Theme) -> impl IntoElement {
    let stamp = |at| {
        let formatted = format_local_datetime(at, "%Y-%m-%d %H:%M");
        (!formatted.is_empty()).then_some(formatted)
    };
    let name = grant
        .title
        .clone()
        .unwrap_or_else(|| tr!("quota.reset_grant"));
    let mut dates = div().flex().flex_wrap().gap_x(px(16.)).gap_y(px(3.));
    if let Some(at) = grant.granted_at.and_then(stamp) {
        dates = dates.child(tr!("quota.granted_at", time = at));
    }
    if let Some(at) = grant.starts_at.and_then(stamp) {
        dates = dates.child(tr!("quota.starts_at", time = at));
    }
    dates = dates.child(match grant.expires_at.and_then(stamp) {
        Some(at) => tr!("quota.expires_at", time = at),
        None => tr!("quota.expiry_unspecified"),
    });
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .border_l_1()
        .border_color(theme.border_strong)
        .pl(px(10.))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text)
                .child(if grant.count > 1 {
                    format!("{name} × {}", grant.count)
                } else {
                    name
                }),
        )
        .children(grant.description.clone())
        .child(dates)
}
