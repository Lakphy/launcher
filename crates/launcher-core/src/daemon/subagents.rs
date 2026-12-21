//! Project each provider update once. History gets the original output,
//! reconnects get a bounded tail, and only live controls may stop work.
use crate::model::{
    BackgroundWorkEvent, BackgroundWorkItem, BackgroundWorkKey, BackgroundWorkKind,
    BackgroundWorkStatus, unix_time_millis,
};
use crate::persistence::subagents::{ChildChange, merge_metadata};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

const OUTPUT_LIMIT: usize = 128 * 1024;
const SETTLED_LIMIT: usize = 24;

#[derive(Default)]
pub(super) struct BackgroundState {
    pub live: HashSet<BackgroundWorkKey>,
    pub generation: Uuid,
    agents: HashMap<String, BackgroundWorkItem>,
}

// Capture a status change without copying the live tail back into history.
fn record_status(item: &mut BackgroundWorkItem, changes: &mut Vec<ChildChange>) {
    let tail = item.output.take();
    let mut record = item.clone();
    item.output = tail;
    record.output_truncated = false;
    changes.push(ChildChange::Upsert(Box::new(record)));
}

fn bound(item: &mut BackgroundWorkItem) {
    if let Some(text) = item.output.as_mut()
        && text.len() > OUTPUT_LIMIT
    {
        // Leave some headroom to amortize UTF-8 prefix removal during a long log.
        let start = text.ceil_char_boundary(text.len() - OUTPUT_LIMIT * 7 / 8);
        *text = text[start..].to_owned();
        item.output_truncated = true;
    }
}

impl BackgroundState {
    fn upsert(&mut self, item: &mut BackgroundWorkItem, changes: &mut Vec<ChildChange>) {
        if item.status.is_live() {
            self.live.insert(item.key.clone());
        } else {
            self.live.remove(&item.key);
        }
        if item.key.kind != BackgroundWorkKind::Subagent {
            return;
        }
        // Move a full snapshot into the transaction. Neither the live
        // event nor the reconnect cache needs an unbounded copy of it.
        let raw = item.output.take();
        let mut update = item.clone();
        if let Some(old) = self.agents.get_mut(&item.key.provider_id) {
            merge_metadata(&mut update, old);
            if raw.is_none() {
                update.output = old.output.take();
                update.output_truncated = old.output_truncated;
            }
        }
        if let Some(text) = raw {
            let mut record = update.clone();
            let tail = |limit: usize| {
                text[text.ceil_char_boundary(text.len().saturating_sub(limit))..].to_owned()
            };
            update.output = Some(tail(OUTPUT_LIMIT));
            update.output_truncated |= text.len() > OUTPUT_LIMIT;
            const LIVE_LIMIT: usize = 512 * 1024;
            item.output = Some(tail(LIVE_LIMIT));
            item.output_truncated |= text.len() > LIVE_LIMIT;
            record.output = Some(text);
            changes.push(ChildChange::Upsert(Box::new(record)));
        } else {
            record_status(&mut update, changes);
        }
        self.agents.insert(item.key.provider_id.clone(), update);
    }

    pub fn observe(&mut self, event: &mut BackgroundWorkEvent, changes: &mut Vec<ChildChange>) {
        match event {
            BackgroundWorkEvent::Upsert(item) => {
                self.upsert(item, changes);
                if item.key.kind != BackgroundWorkKind::Subagent || item.status.is_live() {
                    return;
                }
            }
            BackgroundWorkEvent::OutputDelta { key, delta } => {
                if key.kind == BackgroundWorkKind::Subagent && !delta.is_empty() {
                    // Late output may arrive after eviction from the live cache.
                    changes.push(ChildChange::Append {
                        provider_id: key.provider_id.clone(),
                        text: delta.clone(),
                    });
                    if let Some(item) = self.agents.get_mut(&key.provider_id) {
                        item.output.get_or_insert_with(String::new).push_str(delta);
                        bound(item);
                    }
                }
                return;
            }
            BackgroundWorkEvent::ReconcileLive { items } => {
                self.live.clear();
                for item in items {
                    self.upsert(item, changes);
                }
                for item in self.agents.values_mut() {
                    if item.status.is_live() && !self.live.contains(&item.key) {
                        item.status = BackgroundWorkStatus::Lost;
                        item.can_stop = false;
                        item.control_id = None;
                        item.updated_at_ms = unix_time_millis();
                        record_status(item, changes);
                    }
                }
            }
            BackgroundWorkEvent::ReconcileProcesses { items } => {
                self.live
                    .retain(|key| key.kind == BackgroundWorkKind::Subagent);
                for item in items {
                    self.upsert(item, changes);
                }
            }
            BackgroundWorkEvent::StopFailed {
                key,
                control_id,
                message,
            } => {
                if key.kind == BackgroundWorkKind::Subagent
                    && let Some(item) = self.agents.get_mut(&key.provider_id)
                    && item.status.is_live()
                    && (control_id.is_none() || item.control_id == *control_id)
                {
                    item.detail = Some(message.clone());
                    item.updated_at_ms = unix_time_millis();
                }
                return;
            }
            // Clients display this optimistic state until the provider replies.
            BackgroundWorkEvent::StopRequested(_) => return,
        }
        self.trim();
    }

    pub fn settle_foreground(&mut self, success: bool, changes: &mut Vec<ChildChange>) {
        for item in self.agents.values_mut() {
            if !item.background && item.status.is_live() {
                item.status = if success {
                    BackgroundWorkStatus::Completed
                } else {
                    BackgroundWorkStatus::Failed
                };
                item.can_stop = false;
                item.control_id = None;
                item.updated_at_ms = unix_time_millis();
                self.live.remove(&item.key);
                record_status(item, changes);
            }
        }
        self.trim();
    }

    fn trim(&mut self) {
        if self.agents.len() <= SETTLED_LIMIT {
            return;
        }
        let mut settled = self
            .agents
            .iter()
            .filter(|(_, i)| !i.status.is_live())
            .map(|(id, i)| (i.updated_at_ms, id.clone()))
            .collect::<Vec<_>>();
        if settled.len() > SETTLED_LIMIT {
            settled.sort_unstable();
            for (_, id) in &settled[..settled.len() - SETTLED_LIMIT] {
                self.agents.remove(id);
            }
        }
    }

    pub fn stoppable(&self, key: &BackgroundWorkKey, control_id: &str) -> bool {
        self.agents.get(&key.provider_id).is_some_and(|item| {
            item.key == *key
                && item.can_stop
                && item.status.is_stoppable()
                && item.control_id.as_deref() == Some(control_id)
        })
    }

    pub fn snapshot(&self) -> Vec<BackgroundWorkItem> {
        let mut items = self.agents.values().cloned().collect::<Vec<_>>();
        items.sort_unstable_by(|a, b| {
            (a.started_at_ms, &a.key.provider_id).cmp(&(b.started_at_ms, &b.key.provider_id))
        });
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl BackgroundState {
        fn apply(&mut self, mut event: BackgroundWorkEvent) {
            self.observe(&mut event, &mut Vec::new());
        }
    }

    #[test]
    fn many_parallel_children_retain_live_controls_and_recent_results() {
        let mut state = BackgroundState::default();
        for i in 0..64 {
            let mut agent = BackgroundWorkItem::new(
                BackgroundWorkKind::Subagent,
                i.to_string(),
                "worker",
                BackgroundWorkStatus::Running,
            );
            agent.can_stop = true;
            agent.control_id = Some(i.to_string());
            agent.updated_at_ms = i;
            state.apply(BackgroundWorkEvent::Upsert(agent));
        }
        assert_eq!(state.snapshot().len(), 64);
        for mut item in state.snapshot() {
            if item.updated_at_ms >= 8 {
                item.status = BackgroundWorkStatus::Completed;
                item.can_stop = false;
                state.apply(BackgroundWorkEvent::Upsert(item));
            }
        }
        assert_eq!(state.live.len(), 8);
        assert_eq!(state.snapshot().len(), 8 + SETTLED_LIMIT);
        assert!(
            state
                .snapshot()
                .iter()
                .all(|i| i.updated_at_ms >= 40 || i.status.is_live())
        );
    }

    #[test]
    fn restore_keeps_output_and_only_current_child_controls() {
        let mut state = BackgroundState::default();
        let mut agent = BackgroundWorkItem::new(
            BackgroundWorkKind::Subagent,
            "a",
            "Explore",
            BackgroundWorkStatus::Running,
        );
        agent.control_id = Some("second".into());
        agent.can_stop = true;
        agent.background = true;
        state.apply(BackgroundWorkEvent::Upsert(agent.clone()));
        state.apply(BackgroundWorkEvent::OutputDelta {
            key: agent.key.clone(),
            delta: "测".repeat(OUTPUT_LIMIT),
        });
        state.apply(BackgroundWorkEvent::ReconcileProcesses { items: vec![] });
        state.settle_foreground(true, &mut Vec::new());
        assert!(state.stoppable(&agent.key, "second"));
        assert!(!state.stoppable(&agent.key, "first"));
        state.apply(BackgroundWorkEvent::StopFailed {
            key: agent.key.clone(),
            control_id: Some("first".into()),
            message: "old stop".into(),
        });
        assert_eq!(state.snapshot()[0].detail, None);
        agent.status = BackgroundWorkStatus::Completed;
        agent.title.clear();
        state.apply(BackgroundWorkEvent::Upsert(agent.clone()));
        let restored = &state.snapshot()[0];
        assert_eq!(restored.title, "Explore");
        assert!(restored.output_truncated);
        assert!(restored.output.as_ref().unwrap().len() <= OUTPUT_LIMIT);
        assert!(!state.stoppable(&agent.key, "second"));
        assert!(state.live.is_empty());
    }
}
