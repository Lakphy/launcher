use super::*;

mod history;
mod overview;

const MAX_BACKGROUND_OUTPUT_BYTES: usize = 512 * 1024;
const MAX_SETTLED_BACKGROUND_ITEMS: usize = 24;
const OUTPUT_CACHE_REFRESH_INTERVAL: Duration = Duration::from_millis(100);
/// How long a parked session keeps waiting for its provider's wake after the
/// last detached work settled. Claude re-enters the model a few seconds after
/// the settle; a first token that slow is a wake in progress, not a no-show.
const BACKGROUND_RESUME_GRACE: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct BackgroundWorkRegistry {
    history: Option<Box<history::History>>,
    finished_expanded: bool,
    items: HashMap<BackgroundWorkKey, BackgroundWorkItem>,
    order: Vec<BackgroundWorkKey>,
    // One tool can launch or wait for several agents. Build the index on
    // updates so each visible activity row only visits its own children.
    by_activity: HashMap<String, Vec<BackgroundWorkKey>>,
    /// GPUI's shared text makes repainting a long log O(1). It is rebuilt only
    /// when provider output changes, never from the panel's render path.
    rendered_output: HashMap<BackgroundWorkKey, SharedString>,
    dirty_output: HashSet<BackgroundWorkKey>,
    pending_output: HashMap<BackgroundWorkKey, Uuid>,
    last_output_cache_refresh: Option<Instant>,
    output_viewports: HashMap<BackgroundWorkKey, BackgroundOutputViewport>,
    selection: TranscriptSelection,
}

#[derive(Clone)]
struct BackgroundOutputViewport {
    scroll_handle: ScrollHandle,
    scrollbar: Rc<ScrollbarState>,
}

impl Default for BackgroundOutputViewport {
    fn default() -> Self {
        Self {
            scroll_handle: ScrollHandle::new(),
            scrollbar: ScrollbarState::new(),
        }
    }
}

impl BackgroundWorkRegistry {
    fn apply(&mut self, event: BackgroundWorkEvent) {
        match event {
            BackgroundWorkEvent::Upsert(item) => self.upsert(item),
            BackgroundWorkEvent::OutputDelta { key, delta } => {
                return self.append_output(&key, &delta);
            }
            BackgroundWorkEvent::ReconcileProcesses { items } => self.reconcile_processes(items),
            BackgroundWorkEvent::ReconcileLive { items } => self.reconcile_live(items),
            BackgroundWorkEvent::StopRequested(key) => {
                if let Some(item) = self.items.get_mut(&key)
                    && can_stop_work(item)
                {
                    item.status = BackgroundWorkStatus::Stopping;
                    item.updated_at_ms = unix_time_millis();
                }
            }
            BackgroundWorkEvent::StopFailed {
                key,
                control_id,
                message,
            } => {
                if let Some(item) = self.items.get_mut(&key)
                    && item.status.is_live()
                    && (control_id.is_none() || control_id == item.control_id)
                {
                    item.status = match item.key.kind {
                        BackgroundWorkKind::Monitor => BackgroundWorkStatus::Monitoring,
                        BackgroundWorkKind::Process | BackgroundWorkKind::Subagent => {
                            BackgroundWorkStatus::Running
                        }
                    };
                    item.detail = Some(message);
                    item.updated_at_ms = unix_time_millis();
                }
            }
        }
        self.trim_settled();
    }

    fn upsert(&mut self, mut incoming: BackgroundWorkItem) {
        let key = incoming.key.clone();
        // ListSubagents already includes live runs. Re-read its metadata on
        // lifecycle changes only, never on streamed output or identical polls.
        if key.kind == BackgroundWorkKind::Subagent
            && let Some(history) = self.history.as_mut()
            && self
                .items
                .get(&key)
                .is_none_or(|current| current.status != incoming.status)
        {
            history.list_dirty = true;
        }
        // Short foreground commands belong in the transcript. Show them while
        // running, then remove them instead of turning this surface into a
        // duplicate command history.
        let already_background = self
            .items
            .get(&incoming.key)
            .is_some_and(|item| item.background);
        if !incoming.background
            && !already_background
            && !incoming.status.is_live()
            && matches!(
                incoming.key.kind,
                BackgroundWorkKind::Process | BackgroundWorkKind::Monitor
            )
        {
            self.remove(&incoming.key);
            return;
        }

        bound_output(&mut incoming);
        if let Some(origin) = incoming.origin_activity_id.as_deref()
            && self
                .items
                .get(&key)
                .and_then(|item| item.origin_activity_id.as_deref())
                != Some(origin)
        {
            self.unlink_activity(&key);
            self.by_activity
                .entry(origin.to_owned())
                .or_default()
                .push(key.clone());
        }
        self.output_viewports.entry(key.clone()).or_default();
        let output_changed;
        if let Some(current) = self.items.get_mut(&incoming.key) {
            let preserve_stopping = current.status == BackgroundWorkStatus::Stopping
                && incoming.status.is_stoppable()
                && (current.control_id == incoming.control_id
                    || (key.kind != BackgroundWorkKind::Subagent && incoming.control_id.is_none()));
            if incoming.title.is_empty() {
                incoming.title.clone_from(&current.title);
            }
            current.title = incoming.title;
            merge_option(&mut current.detail, incoming.detail);
            merge_option(&mut current.command, incoming.command);
            merge_option(&mut current.cwd, incoming.cwd);
            if let Some(output) = incoming.output
                && !(key.kind == BackgroundWorkKind::Subagent
                    && incoming.output_truncated
                    && current
                        .output
                        .as_ref()
                        .is_some_and(|old| old.ends_with(&output)))
            {
                // Attach snapshots have a smaller log budget. A matching
                // truncated suffix must not discard the longer local log.
                output_changed = current.output.as_ref() != Some(&output)
                    || current.output_truncated != incoming.output_truncated;
                current.output = Some(output);
                current.output_truncated = incoming.output_truncated;
            } else {
                output_changed = false;
            }
            merge_option(&mut current.duration_ms, incoming.duration_ms);
            merge_option(&mut current.exit_code, incoming.exit_code);
            if key.kind == BackgroundWorkKind::Subagent {
                // A snapshot can revoke control of a still-running agent.
                current.control_id = incoming.control_id;
            } else {
                merge_option(&mut current.control_id, incoming.control_id);
            }
            merge_option(&mut current.origin_activity_id, incoming.origin_activity_id);
            merge_option(&mut current.role, incoming.role);
            merge_option(&mut current.model, incoming.model);
            merge_option(&mut current.parent_id, incoming.parent_id);
            current.started_at_ms = current.started_at_ms.min(incoming.started_at_ms);
            current.updated_at_ms = current.updated_at_ms.max(incoming.updated_at_ms);
            current.background |= incoming.background;
            current.can_stop = incoming.status.is_live()
                && (incoming.can_stop
                    || (key.kind != BackgroundWorkKind::Subagent && current.can_stop));
            if !preserve_stopping {
                current.status = incoming.status;
            }
        } else {
            output_changed = incoming.output.is_some();
            self.order.push(incoming.key.clone());
            self.items.insert(incoming.key.clone(), incoming);
        }
        if output_changed {
            self.dirty_output.insert(key);
        }
    }

    fn append_output(&mut self, key: &BackgroundWorkKey, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let Some(item) = self.items.get_mut(key) else {
            return;
        };
        self.output_viewports.entry(key.clone()).or_default();
        // Trim before copying. Draining after a large append would keep
        // the entire allocation alive for the lifetime of the command.
        let output = item.output.get_or_insert_with(String::new);
        let tail = output_tail(delta, MAX_BACKGROUND_OUTPUT_BYTES);
        let keep = output_tail(output, MAX_BACKGROUND_OUTPUT_BYTES - tail.len()).len();
        item.output_truncated |= keep < output.len() || tail.len() < delta.len();
        output.drain(..output.len() - keep);
        output.push_str(tail);
        item.updated_at_ms = unix_time_millis();
        self.dirty_output.insert(key.clone());
    }

    fn restore_subagents(&mut self, items: Vec<BackgroundWorkItem>) {
        if let Some(history) = self.history.as_mut() {
            history.list_dirty = true;
        }
        // The daemon owns both the current turn id and any in-flight stop.
        // Mark missing live children lost, and clear stale local "stopping"
        // before applying authoritative statuses. Leave process controls alone.
        for item in self.items.values_mut() {
            if item.key.kind == BackgroundWorkKind::Subagent && item.status.is_live() {
                item.status = BackgroundWorkStatus::Lost;
                item.can_stop = false;
                item.control_id = None;
            }
        }
        for item in items {
            self.upsert(item);
        }
        self.trim_settled();
    }

    fn reconcile_processes(&mut self, items: Vec<BackgroundWorkItem>) {
        let present = items
            .iter()
            .map(|item| item.key.clone())
            .collect::<HashSet<_>>();
        let now = unix_time_millis();
        for item in self.items.values_mut() {
            if matches!(
                item.key.kind,
                BackgroundWorkKind::Process | BackgroundWorkKind::Monitor
            ) && item.background
                && item.status.is_live()
                && !present.contains(&item.key)
            {
                item.status = BackgroundWorkStatus::Lost;
                item.can_stop = false;
                item.updated_at_ms = now;
            }
        }
        for item in items {
            self.upsert(item);
        }
    }

    fn reconcile_live(&mut self, items: Vec<BackgroundWorkItem>) {
        let present = items
            .iter()
            .map(|item| item.key.clone())
            .collect::<HashSet<_>>();
        let now = unix_time_millis();
        for item in self.items.values_mut() {
            if (item.background || item.key.kind == BackgroundWorkKind::Subagent)
                && item.status.is_live()
                && !present.contains(&item.key)
            {
                if item.key.kind == BackgroundWorkKind::Subagent
                    && let Some(history) = self.history.as_mut()
                {
                    history.list_dirty = true;
                }
                item.status = BackgroundWorkStatus::Lost;
                item.can_stop = false;
                item.updated_at_ms = now;
            }
        }
        for item in items {
            self.upsert(item);
        }
    }

    fn unlink_activity(&mut self, key: &BackgroundWorkKey) {
        if let Some(origin) = self
            .items
            .get(key)
            .and_then(|item| item.origin_activity_id.as_ref())
            && let Some(keys) = self.by_activity.get_mut(origin)
        {
            keys.retain(|candidate| candidate != key);
            if keys.is_empty() {
                self.by_activity.remove(origin);
            }
        }
    }

    fn remove(&mut self, key: &BackgroundWorkKey) {
        self.unlink_activity(key);
        self.items.remove(key);
        self.rendered_output.remove(key);
        self.dirty_output.remove(key);
        self.pending_output.remove(key);
        self.output_viewports.remove(key);
        self.order.retain(|entry| entry != key);
    }

    fn trim_settled(&mut self) {
        if self.items.len() <= MAX_SETTLED_BACKGROUND_ITEMS {
            return;
        }
        let mut settled = self
            .order
            .iter()
            .filter_map(|key| self.items.get(key))
            .filter(|item| !item.status.is_live())
            .collect::<Vec<_>>();
        if settled.len() <= MAX_SETTLED_BACKGROUND_ITEMS {
            return;
        }
        // A long-running child may start first and finish last.
        settled.sort_by_key(|item| item.updated_at_ms);
        let stale = settled[..settled.len() - MAX_SETTLED_BACKGROUND_ITEMS]
            .iter()
            .map(|item| item.key.clone())
            .collect::<Vec<_>>();
        for key in stale {
            self.remove(&key);
        }
    }

    fn mark_live_lost(&mut self) {
        let now = unix_time_millis();
        for item in self.items.values_mut().filter(|item| item.status.is_live()) {
            if item.key.kind == BackgroundWorkKind::Subagent
                && let Some(history) = self.history.as_mut()
            {
                history.list_dirty = true;
            }
            item.status = BackgroundWorkStatus::Lost;
            item.can_stop = false;
            item.updated_at_ms = now;
        }
        self.trim_settled();
    }

    fn settle_foreground(&mut self, status: BackgroundWorkStatus) {
        let keys = self
            .items
            .values()
            .filter(|item| !item.background && item.status.is_live())
            .map(|item| item.key.clone())
            .collect::<Vec<_>>();
        let now = unix_time_millis();
        for key in keys {
            if key.kind == BackgroundWorkKind::Subagent {
                if let Some(history) = self.history.as_mut() {
                    history.list_dirty = true;
                }
                if let Some(item) = self.items.get_mut(&key) {
                    item.status = status;
                    item.can_stop = false;
                    item.updated_at_ms = now;
                }
            } else {
                self.remove(&key);
            }
        }
        self.trim_settled();
    }

    fn has_live(&self) -> bool {
        self.items.values().any(|item| item.status.is_live())
    }

    fn has_live_detached(&self) -> bool {
        self.items
            .values()
            .any(|item| item.background && item.status.is_live())
    }

    pub(super) fn selected_text(&self) -> Option<String> {
        self.selection.selection.borrow().selected_text()
    }

    fn begin_output_refresh(&mut self, key: &BackgroundWorkKey) -> Option<(Uuid, String)> {
        if self.output_refresh_delay(key)? != Duration::ZERO {
            return None;
        }
        self.dirty_output.remove(key);
        let text = self.items.get(key)?.output.clone()?;
        let request = Uuid::new_v4();
        self.pending_output.insert(key.clone(), request);
        self.last_output_cache_refresh = Some(Instant::now());
        Some((request, text))
    }

    fn finish_output_refresh(
        &mut self,
        key: &BackgroundWorkKey,
        request: Uuid,
        text: String,
    ) -> bool {
        if self.pending_output.get(key) != Some(&request) {
            return false;
        }
        self.pending_output.remove(key);
        self.rendered_output.insert(key.clone(), text.into());
        if let Some(viewport) = self.output_viewports.get(key) {
            viewport.scroll_handle.scroll_to_bottom();
        }
        true
    }

    fn output_refresh_delay(&self, key: &BackgroundWorkKey) -> Option<Duration> {
        if !self.dirty_output.contains(key) || self.pending_output.contains_key(key) {
            return None;
        }
        // The first look at a different task should not wait for its sibling.
        Some(
            self.last_output_cache_refresh
                .filter(|_| self.rendered_output.contains_key(key))
                .map(|last| OUTPUT_CACHE_REFRESH_INTERVAL.saturating_sub(last.elapsed()))
                .unwrap_or_default(),
        )
    }
}

fn merge_option<T>(target: &mut Option<T>, incoming: Option<T>) {
    if incoming.is_some() {
        *target = incoming;
    }
}

fn can_stop_work(item: &BackgroundWorkItem) -> bool {
    item.status.is_stoppable()
        && item.can_stop
        && item
            .control_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
}

fn output_tail(text: &str, limit: usize) -> &str {
    let start = text.len().saturating_sub(limit);
    &text[text.ceil_char_boundary(start)..]
}

fn bound_output(item: &mut BackgroundWorkItem) {
    if let Some(output) = item.output.as_mut()
        && output.len() > MAX_BACKGROUND_OUTPUT_BYTES
    {
        *output = output_tail(output, MAX_BACKGROUND_OUTPUT_BYTES).to_owned();
        item.output_truncated = true;
    }
}

fn strip_ansi(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            clean.push(character);
        }
    }
    clean
}

pub(super) fn work_status_label(status: BackgroundWorkStatus) -> String {
    match status {
        BackgroundWorkStatus::Starting => tr!("background.status.starting"),
        BackgroundWorkStatus::Running => tr!("background.status.running"),
        BackgroundWorkStatus::Monitoring => tr!("background.status.monitoring"),
        BackgroundWorkStatus::Stopping => tr!("background.status.stopping"),
        BackgroundWorkStatus::Completed => tr!("background.status.completed"),
        BackgroundWorkStatus::Failed => tr!("background.status.failed"),
        BackgroundWorkStatus::Stopped => tr!("background.status.stopped"),
        BackgroundWorkStatus::Lost => tr!("background.status.lost"),
    }
}

fn work_status_icon(status: BackgroundWorkStatus) -> &'static str {
    match status {
        BackgroundWorkStatus::Starting
        | BackgroundWorkStatus::Running
        | BackgroundWorkStatus::Monitoring => "icons/loader-circle.svg",
        BackgroundWorkStatus::Stopping | BackgroundWorkStatus::Stopped => "icons/stop.svg",
        BackgroundWorkStatus::Completed => "icons/check.svg",
        BackgroundWorkStatus::Failed => "icons/x.svg",
        BackgroundWorkStatus::Lost => "icons/alert.svg",
    }
}

fn rendered_work_status_icon(status: BackgroundWorkStatus, size: f32, color: Hsla) -> AnyElement {
    let icon = icon(work_status_icon(status), size, color);
    if matches!(
        status,
        BackgroundWorkStatus::Starting
            | BackgroundWorkStatus::Running
            | BackgroundWorkStatus::Monitoring
    ) {
        motion::spin_task(icon)
    } else {
        icon.into_any_element()
    }
}

pub(super) fn work_status_color(status: BackgroundWorkStatus, theme: Theme) -> Hsla {
    match status {
        BackgroundWorkStatus::Starting
        | BackgroundWorkStatus::Running
        | BackgroundWorkStatus::Monitoring => theme.accent,
        BackgroundWorkStatus::Completed => theme.success,
        BackgroundWorkStatus::Failed | BackgroundWorkStatus::Lost => theme.danger,
        BackgroundWorkStatus::Stopping | BackgroundWorkStatus::Stopped => theme.text_tertiary,
    }
}

pub(super) fn work_kind_icon(kind: BackgroundWorkKind) -> &'static str {
    match kind {
        BackgroundWorkKind::Subagent => "icons/bot.svg",
        BackgroundWorkKind::Process | BackgroundWorkKind::Monitor => "icons/terminal-square.svg",
    }
}

fn work_elapsed(item: &BackgroundWorkItem) -> String {
    let duration_ms = item.duration_ms.unwrap_or_else(|| {
        let end = if item.status.is_live() {
            unix_time_millis()
        } else {
            item.updated_at_ms
        };
        end.saturating_sub(item.started_at_ms)
    });
    let seconds = duration_ms / 1_000;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 60 * 60 {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {:02}m", seconds / 3_600, (seconds % 3_600) / 60)
    }
}

impl Launcher {
    fn visible_background_output(&self) -> Option<(Uuid, &BackgroundWorkKey)> {
        if !self.right_panel_visible || self.active_page.is_some() {
            return None;
        }
        let RightPanelSurface::BackgroundWork { key, .. } = self.active_right_panel_surface()?
        else {
            return None;
        };
        Some((self.state.selected_session?, key))
    }

    pub(super) fn background_output_refresh_delay(&self) -> Option<Duration> {
        let (session_id, key) = self.visible_background_output()?;
        self.background_work
            .get(&session_id)?
            .output_refresh_delay(key)
    }

    fn refresh_visible_background_output(&mut self, cx: &mut Context<Self>) {
        let Some((session_id, key)) = self.visible_background_output() else {
            return;
        };
        let key = key.clone();
        let Some((request, text)) = self
            .background_work
            .get_mut(&session_id)
            .and_then(|registry| registry.begin_output_refresh(&key))
        else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let output = cx
                .background_executor()
                .spawn(async move {
                    if text.contains('\u{1b}') {
                        strip_ansi(&text)
                    } else {
                        text
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(registry) = this.background_work.get_mut(&session_id)
                    && registry.finish_output_refresh(&key, request, output)
                    && this.visible_background_output() == Some((session_id, &key))
                {
                    if this.background_output_refresh_delay().is_some() {
                        signal_event_pump(&this.event_wake_tx);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn observe_foreground_command_activity(
        &mut self,
        session_id: Uuid,
        activity: &ActivityItem,
    ) {
        if activity.kind != crate::model::ActivityKind::Command
            || self
                .state
                .sessions
                .iter()
                .find(|session| session.id == session_id)
                .is_some_and(|session| {
                    matches!(session.provider, ProviderKind::Codex | ProviderKind::Claude)
                })
        {
            return;
        }
        let provider_id = activity
            .source_id
            .clone()
            .unwrap_or_else(|| activity.id.to_string());
        let status = if !activity.complete {
            BackgroundWorkStatus::Running
        } else if activity.failed {
            BackgroundWorkStatus::Failed
        } else {
            BackgroundWorkStatus::Completed
        };
        let mut item = BackgroundWorkItem::new(
            BackgroundWorkKind::Process,
            provider_id.clone(),
            activity.title.clone(),
            status,
        );
        item.command = activity.display_target.clone();
        item.detail = activity.detail.clone();
        if let Some(output) = activity.output.as_deref() {
            let tail = output_tail(output, MAX_BACKGROUND_OUTPUT_BYTES);
            item.output_truncated = tail.len() < output.len();
            item.output = Some(tail.to_owned());
        }
        item.origin_activity_id = Some(provider_id);
        self.handle_background_work_event(session_id, BackgroundWorkEvent::Upsert(item));
    }

    pub(super) fn handle_background_work_event(
        &mut self,
        session_id: Uuid,
        event: BackgroundWorkEvent,
    ) {
        self.background_work
            .entry(session_id)
            .or_default()
            .apply(event);
    }

    pub(super) fn restore_subagents(&mut self, session_id: Uuid, items: Vec<BackgroundWorkItem>) {
        self.background_work
            .entry(session_id)
            .or_default()
            .restore_subagents(items);
    }

    pub(super) fn mark_background_work_lost(&mut self, session_id: Uuid) {
        if let Some(registry) = self.background_work.get_mut(&session_id) {
            registry.mark_live_lost();
        }
    }

    pub(super) fn settle_foreground_work(
        &mut self,
        session_id: Uuid,
        status: BackgroundWorkStatus,
    ) {
        if let Some(registry) = self.background_work.get_mut(&session_id) {
            registry.settle_foreground(status);
        }
    }

    pub(super) fn session_has_live_background_work(&self, session_id: Uuid) -> bool {
        self.background_work
            .get(&session_id)
            .is_some_and(BackgroundWorkRegistry::has_live)
    }

    pub(super) fn session_has_live_detached_work(&self, session_id: Uuid) -> bool {
        self.background_work
            .get(&session_id)
            .is_some_and(BackgroundWorkRegistry::has_live_detached)
    }

    pub(super) fn background_work_for_activity(
        &self,
        session_id: Uuid,
        activity_id: &str,
    ) -> Vec<&BackgroundWorkItem> {
        let Some(registry) = self.background_work.get(&session_id) else {
            return Vec::new();
        };
        registry
            .by_activity
            .get(activity_id)
            .into_iter()
            .flatten()
            .filter_map(|key| registry.items.get(key))
            .collect()
    }

    pub(super) fn maybe_refresh_background_work(&mut self, cx: &mut Context<Self>) {
        self.refresh_visible_background_output(cx);
        let selected = self.state.selected_session;
        for (session_id, runtime) in &mut self.runtimes {
            let should_refresh = selected == Some(*session_id)
                || self
                    .background_work
                    .get(session_id)
                    .is_some_and(BackgroundWorkRegistry::has_live);
            if should_refresh
                && runtime.last_background_refresh_at.elapsed() >= BACKGROUND_WORK_REFRESH_INTERVAL
            {
                runtime.last_background_refresh_at = Instant::now();
                runtime.driver.refresh_background_work();
            }
        }

        if self.last_background_work_tick.elapsed() >= BACKGROUND_WORK_TICK_INTERVAL
            && selected.is_some_and(|session_id| self.session_has_live_background_work(session_id))
        {
            self.last_background_work_tick = Instant::now();
            cx.notify();
        }

        // A parked turn waits for its provider to wake it, which Claude does
        // within seconds of a settle. Past that grace with no detached work
        // left there is nothing to wait for, so the held turn settles the way
        // its result would have — through the ordinary finish path.
        let unparked = self
            .runtimes
            .iter()
            .filter(|(_, runtime)| runtime.last_active_at.elapsed() >= BACKGROUND_RESUME_GRACE)
            .map(|(session_id, _)| *session_id)
            .filter(|session_id| {
                !self.session_has_live_detached_work(*session_id)
                    && self
                        .state
                        .sessions
                        .iter()
                        .find(|session| session.id == *session_id)
                        .is_some_and(|session| session.status == SessionStatus::Background)
            })
            .collect::<Vec<_>>();
        for session_id in unparked {
            let Some(mut runtime) = self.runtimes.remove(&session_id) else {
                continue;
            };
            let keep_runtime = self.handle_driver_event(
                session_id,
                &mut runtime,
                DriverEvent::TurnFinished {
                    success: true,
                    summary: None,
                },
                true,
                cx,
            );
            if keep_runtime {
                self.runtimes.insert(session_id, runtime);
            }
            self.state.mark_session_dirty(session_id);
            cx.notify();
        }
    }

    pub(super) fn stop_background_work(
        &mut self,
        session_id: Uuid,
        key: BackgroundWorkKey,
        cx: &mut Context<Self>,
    ) {
        let control_id = self
            .background_work
            .get(&session_id)
            .and_then(|registry| registry.items.get(&key))
            .filter(|item| can_stop_work(item))
            .and_then(|item| item.control_id.clone());
        let Some(control_id) = control_id else {
            return;
        };
        let Some(driver) = self
            .runtimes
            .get(&session_id)
            .map(|runtime| runtime.driver.clone())
        else {
            self.mark_background_work_lost(session_id);
            cx.notify();
            return;
        };
        self.handle_background_work_event(
            session_id,
            BackgroundWorkEvent::StopRequested(key.clone()),
        );
        driver.stop_background_work(key, control_id);
        cx.notify();
    }

    pub(super) fn open_background_work_surface(
        &mut self,
        session_id: Uuid,
        key: BackgroundWorkKey,
        cx: &mut Context<Self>,
    ) {
        let Some(title) = self
            .background_work
            .get(&session_id)
            .and_then(|registry| registry.items.get(&key))
            .map(|item| item.title.clone())
        else {
            return;
        };
        if self.state.selected_session != Some(session_id) {
            self.select_session(session_id, cx);
        }
        self.open_right_panel_surface(RightPanelSurface::BackgroundWork { key, title }, cx);
    }

    pub(super) fn render_background_work_surface(
        &self,
        key: &BackgroundWorkKey,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current(cx);
        let session_id = self.state.selected_session;
        let registry = session_id.and_then(|session_id| self.background_work.get(&session_id));
        let item = registry.and_then(|registry| registry.items.get(key));
        let Some(item) = item else {
            return div()
                .id("background-work-surface")
                .tab_group()
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(7.0))
                        .child(icon(work_kind_icon(key.kind), 22.0, theme.text_ghost))
                        .child(
                            div()
                                .text_size(tokens::font::subhead())
                                .text_color(theme.text_secondary)
                                .child(tr!("background.no_work")),
                        ),
                );
        };
        let output = registry
            .and_then(|registry| registry.rendered_output.get(key))
            .cloned();
        let output_viewport = registry
            .and_then(|registry| registry.output_viewports.get(key))
            .cloned()
            .unwrap_or_default();
        let selection = registry
            .map(|registry| registry.selection.clone())
            .unwrap_or_default();
        let stop = session_id.and_then(|session_id| {
            can_stop_work(item).then(|| {
                let focus = self.transcript_control_focus(
                    format!(
                        "background-surface-stop-{}-{}",
                        item.key.provider_id, item.key.kind as u8
                    ),
                    cx,
                );
                let click_key = item.key.clone();
                let click_weak = cx.entity().downgrade();
                let key_key = item.key.clone();
                let key_weak = cx.entity().downgrade();
                div()
                    .id(SharedString::from(format!(
                        "background-surface-stop-{}-{}",
                        item.key.provider_id, item.key.kind as u8
                    )))
                    .track_focus(&focus)
                    .tab_index(0)
                    .h(px(26.0))
                    .px(px(9.0))
                    .rounded(tokens::radius::sm())
                    .border_1()
                    .border_color(theme.border_strong)
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .cursor_pointer()
                    .text_size(tokens::font::subhead())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_secondary)
                    .hover(|style| style.bg(theme.danger.opacity(0.10)))
                    .active(|style| style.bg(theme.danger.opacity(0.16)))
                    .focus_visible(|style| style.border_color(theme.accent))
                    .tooltip(Tooltip::text(tr!("background.stop")))
                    .child(icon("icons/stop-filled.svg", 11.0, theme.danger))
                    .child(tr!("background.stop"))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = click_weak.update(cx, |this, cx| {
                            this.stop_background_work(session_id, click_key.clone(), cx);
                        });
                    })
                    .on_key_down(move |event: &KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            let _ = key_weak.update(cx, |this, cx| {
                                this.stop_background_work(session_id, key_key.clone(), cx);
                            });
                            cx.stop_propagation();
                        }
                    })
            })
        });
        div()
            .id("background-work-surface")
            .tab_group()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(12.0))
            .child(self.render_work_card(item, output, Some(output_viewport), selection, stop, cx))
    }

    fn render_work_card(
        &self,
        item: &BackgroundWorkItem,
        output: Option<SharedString>,
        output_viewport: Option<BackgroundOutputViewport>,
        selection: TranscriptSelection,
        stop: Option<Stateful<Div>>,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let status_color = work_status_color(item.status, theme);
        div()
            .w_full()
            .flex_none()
            .flex()
            .flex_col()
            .rounded(tokens::radius::md())
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .bg(theme.surface)
            .child(
                div()
                    .min_h(px(54.0))
                    .px(px(11.0))
                    .py(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(9.0))
                    .child(icon(
                        work_kind_icon(item.key.kind),
                        15.0,
                        theme.text_secondary,
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(tokens::font::subhead())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(single_line_label(&item.title)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.0))
                                    .text_size(tokens::font::subhead())
                                    .text_color(theme.text_tertiary)
                                    .child(rendered_work_status_icon(
                                        item.status,
                                        9.0,
                                        status_color,
                                    ))
                                    .child(work_status_label(item.status))
                                    .child("·")
                                    .child(work_elapsed(item)),
                            ),
                    )
                    .when_some(stop, |header, stop| header.child(stop)),
            )
            .child(self.render_background_work_detail(item, output, output_viewport, selection, cx))
    }

    fn render_background_work_detail(
        &self,
        item: &BackgroundWorkItem,
        output: Option<SharedString>,
        output_viewport: Option<BackgroundOutputViewport>,
        selection: TranscriptSelection,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = Theme::current(cx);
        let mut detail = div().w_full().flex().flex_col().bg(theme.surface);
        let mut metadata = Vec::new();
        // A subagent's "command" is the prompt it was launched with.
        let command_label = match item.key.kind {
            BackgroundWorkKind::Subagent => tr!("background.prompt"),
            BackgroundWorkKind::Process | BackgroundWorkKind::Monitor => tr!("background.command"),
        };
        for (label, value) in [
            (command_label, item.command.as_ref()),
            (tr!("background.cwd"), item.cwd.as_ref()),
            (tr!("background.role"), item.role.as_ref()),
            (tr!("background.model"), item.model.as_ref()),
            (tr!("background.latest_update"), item.detail.as_ref()),
        ] {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                metadata.push((label, value.clone()));
            }
        }
        if let Some(exit_code) = item.exit_code {
            metadata.push((tr!("background.exit_code"), exit_code.to_string()));
        }
        for (label, value) in metadata {
            detail = detail.child(
                div()
                    .border_t_1()
                    .border_color(theme.border)
                    .px(px(10.0))
                    .py(px(7.0))
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .text_size(tokens::font::subhead())
                            .text_color(theme.text_tertiary)
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(tokens::font::subhead())
                            .font_family(md::render::MONO_FAMILY)
                            .text_color(theme.text_secondary)
                            .child(value),
                    ),
            );
        }
        let output = output.unwrap_or_else(|| SharedString::from(tr!("background.no_output")));
        let output_flat = md::render::flatten_plain(
            output,
            md::render::MONO_FAMILY,
            FontWeight::NORMAL,
            theme.text_secondary,
        );
        let output_text = md::render::selectable_flat_text(
            &output_flat,
            crate::md::selection::TextKey::new(
                format!(
                    "background-output-{}-{}",
                    item.key.provider_id, item.key.kind as u8
                ),
                0,
            ),
            selection.clone(),
            theme.code_wash,
            theme.selection,
            false,
        );
        detail.child(
            div()
                .border_t_1()
                .border_color(theme.border)
                .p(px(10.0))
                .flex()
                .flex_col()
                .gap(px(5.0))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(tokens::font::subhead())
                        .text_color(theme.text_tertiary)
                        .child(tr!("background.output"))
                        .when(item.output_truncated, |header| {
                            header.child(tr!("background.output_truncated"))
                        }),
                )
                .child(
                    div()
                        .relative()
                        .when(output_viewport.is_some(), |el| el.max_h(px(320.0)))
                        .rounded(tokens::radius::sm())
                        .overflow_hidden()
                        .bg(theme.terminal)
                        .child(md::render::frame_reset(selection.clone()))
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "background-output-scroll-{}-{}",
                                    item.key.provider_id, item.key.kind as u8
                                )))
                                .when_some(output_viewport.as_ref(), |el, viewport| {
                                    let scroll = viewport.scroll_handle.clone();
                                    el.max_h(px(320.0))
                                        .overflow_y_scroll()
                                        .track_scroll(&scroll)
                                        .on_scroll_wheel(move |_, _, cx| {
                                            contain_scroll(&scroll, cx)
                                        })
                                })
                                .p(px(8.0))
                                .text_size(tokens::font::subhead())
                                .line_height(sp(15.0))
                                .font_family(md::render::MONO_FAMILY)
                                .text_color(theme.text_secondary)
                                .child(output_text),
                        )
                        .when_some(output_viewport, |el, viewport| {
                            el.child(scrollbar::vertical(
                                &viewport.scroll_handle,
                                &viewport.scrollbar,
                            ))
                        })
                        .child(background_work_selection_input(selection)),
                ),
        )
    }
}

fn background_work_selection_input(selection: TranscriptSelection) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |_, _, window, _| md::render::install_selection_input(window, &selection),
    )
    .absolute()
    .w(px(0.0))
    .h(px(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, status: BackgroundWorkStatus, background: bool) -> BackgroundWorkItem {
        let mut item = BackgroundWorkItem::new(
            BackgroundWorkKind::Process,
            id,
            format!("process {id}"),
            status,
        );
        item.background = background;
        item
    }

    #[test]
    fn settled_foreground_commands_leave_the_registry() {
        let mut registry = BackgroundWorkRegistry::default();
        registry.upsert(item("one", BackgroundWorkStatus::Running, false));
        assert!(registry.has_live());
        registry.upsert(item("one", BackgroundWorkStatus::Completed, false));
        assert!(registry.items.is_empty());
    }

    #[test]
    fn reconciliation_marks_disappeared_background_process_lost() {
        let mut registry = BackgroundWorkRegistry::default();
        registry.upsert(item("one", BackgroundWorkStatus::Running, true));
        registry.reconcile_processes(Vec::new());
        assert_eq!(
            registry.items[&BackgroundWorkKey::new(BackgroundWorkKind::Process, "one")].status,
            BackgroundWorkStatus::Lost
        );
    }

    #[test]
    fn polling_does_not_reopen_a_pending_stop() {
        let mut registry = BackgroundWorkRegistry::default();
        let key = BackgroundWorkKey::new(BackgroundWorkKind::Process, "one");
        let mut process = item("one", BackgroundWorkStatus::Running, true);
        process.control_id = Some("process".into());
        process.can_stop = true;
        registry.upsert(process);
        registry.apply(BackgroundWorkEvent::StopRequested(key.clone()));
        registry.upsert(item("one", BackgroundWorkStatus::Running, true));
        assert_eq!(registry.items[&key].status, BackgroundWorkStatus::Stopping);
        assert!(!registry.items[&key].status.is_stoppable());
    }

    #[test]
    fn one_activity_keeps_all_agents_and_refresh_can_revoke_control() {
        let mut registry = BackgroundWorkRegistry::default();
        let agent = |id: &str| {
            let mut work = BackgroundWorkItem::new(
                BackgroundWorkKind::Subagent,
                id,
                id,
                BackgroundWorkStatus::Running,
            );
            work.origin_activity_id = Some("spawn".into());
            work.background = true;
            work
        };
        let mut first = agent("one");
        let key = first.key.clone();
        first.can_stop = true;
        assert!(!can_stop_work(&first));
        first.control_id = Some("task-1".into());
        registry.upsert(first);
        assert!(can_stop_work(&registry.items[&key]));
        registry.upsert(agent("two"));
        registry.append_output(&key, "progress");
        let mut partial = agent("one");
        partial.output = Some("gress".into());
        partial.output_truncated = true;
        registry.upsert(partial);
        assert_eq!(registry.items[&key].output.as_deref(), Some("progress"));
        assert!(!registry.items[&key].output_truncated);
        registry.upsert(agent("one"));
        assert!(!can_stop_work(&registry.items[&key]));
        assert_eq!(registry.items[&key].control_id, None);
        assert_eq!(registry.by_activity["spawn"].len(), 2);
        registry.settle_foreground(BackgroundWorkStatus::Completed);
        assert_eq!(registry.overview_counts(), (0, 2));
        let mut snapshot = agent("one");
        snapshot.status = BackgroundWorkStatus::Completed;
        snapshot.output = Some("final".into());
        registry.upsert(snapshot);
        registry.apply(BackgroundWorkEvent::StopFailed {
            key: key.clone(),
            control_id: None,
            message: "late".into(),
        });
        assert_eq!(registry.items[&key].output.as_deref(), Some("final"));
        assert_eq!(registry.items[&key].status, BackgroundWorkStatus::Completed);
        registry.remove(&key);
        assert_eq!(registry.by_activity["spawn"], vec![agent("two").key]);
    }

    #[test]
    fn replacing_a_stop_target_drops_the_old_request_and_ignores_its_failure() {
        for kind in [BackgroundWorkKind::Process, BackgroundWorkKind::Subagent] {
            let mut registry = BackgroundWorkRegistry::default();
            let mut work =
                BackgroundWorkItem::new(kind, "id", "Work", BackgroundWorkStatus::Running);
            let key = work.key.clone();
            work.control_id = Some("old".into());
            work.can_stop = true;
            registry.upsert(work.clone());
            registry.apply(BackgroundWorkEvent::StopRequested(key.clone()));
            work.control_id = Some("new".into());
            registry.upsert(work);
            assert!(can_stop_work(&registry.items[&key]));
            registry.apply(BackgroundWorkEvent::StopRequested(key.clone()));
            registry.apply(BackgroundWorkEvent::StopFailed {
                key: key.clone(),
                control_id: Some("old".into()),
                message: "late".into(),
            });
            assert_eq!(registry.items[&key].status, BackgroundWorkStatus::Stopping);
            assert_eq!(registry.items[&key].detail, None);
            registry.apply(BackgroundWorkEvent::StopFailed {
                key: key.clone(),
                control_id: Some("new".into()),
                message: "denied".into(),
            });
            assert!(can_stop_work(&registry.items[&key]));
            assert_eq!(registry.items[&key].detail.as_deref(), Some("denied"));
        }
    }

    #[test]
    fn restoring_children_clears_stale_stops_and_leaves_processes_alone() {
        let mut registry = BackgroundWorkRegistry::default();
        let mut child = BackgroundWorkItem::new(
            BackgroundWorkKind::Subagent,
            "a",
            "Worker",
            BackgroundWorkStatus::Running,
        );
        child.control_id = Some("old".into());
        child.can_stop = true;
        let process = item("shell", BackgroundWorkStatus::Running, true);
        registry.upsert(process.clone());
        registry.upsert(child.clone());
        registry.apply(BackgroundWorkEvent::StopRequested(child.key.clone()));
        assert_eq!(
            registry.items[&child.key].status,
            BackgroundWorkStatus::Stopping
        );
        child.control_id = Some("new".into());
        registry.restore_subagents(vec![child.clone()]);
        assert!(can_stop_work(&registry.items[&child.key]));
        registry.restore_subagents(vec![]);
        assert_eq!(
            registry.items[&child.key].status,
            BackgroundWorkStatus::Lost
        );
        assert_eq!(
            registry.items[&process.key].status,
            BackgroundWorkStatus::Running
        );
    }

    #[test]
    fn output_is_bounded_on_utf8_boundaries() {
        let mut registry = BackgroundWorkRegistry::default();
        registry.upsert(item("one", BackgroundWorkStatus::Running, true));
        registry.append_output(
            &BackgroundWorkKey::new(BackgroundWorkKind::Process, "one"),
            &"界".repeat(MAX_BACKGROUND_OUTPUT_BYTES),
        );
        let output = registry.items.values().next().unwrap();
        let text = output.output.as_ref().unwrap();
        assert_eq!(text.len(), MAX_BACKGROUND_OUTPUT_BYTES / 3 * 3);
        assert!(text.capacity() <= MAX_BACKGROUND_OUTPUT_BYTES);
        assert!(output.output_truncated);
    }

    #[test]
    fn only_the_open_log_is_prepared_and_late_output_cannot_repopulate_a_reused_key() {
        let mut registry = BackgroundWorkRegistry::default();
        let mut keys = Vec::new();
        for id in ["one", "two"] {
            let mut child = BackgroundWorkItem::new(
                BackgroundWorkKind::Subagent,
                id,
                id,
                BackgroundWorkStatus::Running,
            );
            child.output = Some(id.into());
            keys.push(child.key.clone());
            registry.upsert(child);
        }
        let (request, text) = registry.begin_output_refresh(&keys[0]).unwrap();
        registry.append_output(&keys[0], " more");
        assert_eq!(registry.output_refresh_delay(&keys[0]), None);
        assert!(registry.finish_output_refresh(&keys[0], request, text));
        assert!(registry.output_refresh_delay(&keys[0]).is_some());
        assert!(!registry.rendered_output.contains_key(&keys[1]));
        let (old, text) = registry.begin_output_refresh(&keys[1]).unwrap();
        let child = registry.items[&keys[1]].clone();
        registry.remove(&keys[1]);
        registry.upsert(child);
        let (new, fresh) = registry.begin_output_refresh(&keys[1]).unwrap();
        assert!(!registry.finish_output_refresh(&keys[1], old, text));
        assert!(registry.finish_output_refresh(&keys[1], new, fresh));
    }

    #[test]
    fn output_cache_strips_split_ansi_sequences() {
        let mut registry = BackgroundWorkRegistry::default();
        let key = BackgroundWorkKey::new(BackgroundWorkKind::Process, "one");
        registry.upsert(item("one", BackgroundWorkStatus::Running, true));
        registry.append_output(&key, "\u{1b}");
        registry.append_output(&key, "[31mred\u{1b}[0m");
        let (request, text) = registry.begin_output_refresh(&key).unwrap();
        assert!(registry.finish_output_refresh(&key, request, strip_ansi(&text)));
        assert_eq!(registry.rendered_output[&key].as_ref(), "red");
    }

    #[test]
    fn output_cache_requests_a_retry_only_while_dirty() {
        let mut registry = BackgroundWorkRegistry::default();
        let key = BackgroundWorkKey::new(BackgroundWorkKind::Process, "one");
        registry.upsert(item("one", BackgroundWorkStatus::Running, true));
        registry.append_output(&key, "first");
        assert_eq!(registry.output_refresh_delay(&key), Some(Duration::ZERO));
        let (request, text) = registry.begin_output_refresh(&key).unwrap();
        assert!(registry.finish_output_refresh(&key, request, text));
        assert_eq!(registry.output_refresh_delay(&key), None);

        registry.append_output(&key, " second");
        let delay = registry
            .output_refresh_delay(&key)
            .expect("new output should request one cache refresh");
        assert!(delay <= OUTPUT_CACHE_REFRESH_INTERVAL);
        assert!(registry.begin_output_refresh(&key).is_none());
    }

    #[test]
    fn unchanged_process_snapshots_do_not_rebuild_output() {
        let mut registry = BackgroundWorkRegistry::default();
        let mut process = item("one", BackgroundWorkStatus::Running, true);
        process.output = Some("same output".to_owned());
        let key = process.key.clone();
        registry.upsert(process.clone());
        let (request, text) = registry.begin_output_refresh(&key).unwrap();
        assert!(registry.finish_output_refresh(&key, request, text));

        registry.upsert(process);
        assert_eq!(registry.output_refresh_delay(&key), None);
    }

    #[test]
    fn turn_settlement_keeps_detached_work_live() {
        let mut registry = BackgroundWorkRegistry::default();
        registry.upsert(item("foreground", BackgroundWorkStatus::Running, false));
        registry.upsert(item("background", BackgroundWorkStatus::Running, true));
        registry.settle_foreground(BackgroundWorkStatus::Completed);
        assert!(!registry.items.contains_key(&BackgroundWorkKey::new(
            BackgroundWorkKind::Process,
            "foreground"
        )));
        assert_eq!(
            registry.items[&BackgroundWorkKey::new(BackgroundWorkKind::Process, "background")]
                .status,
            BackgroundWorkStatus::Running
        );
    }
}
