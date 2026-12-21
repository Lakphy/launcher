//! App-server multiplexes descendant turns onto the connection that opened
//! the root. Child events must never mutate the root transcript or its usage.
use super::*;
use crate::driver::subagent;
use BackgroundWorkStatus as Status;

#[derive(Default)]
pub(super) struct Subagents {
    children: HashMap<String, Child>,
}

struct Child {
    work: BackgroundWorkItem,
    // Retain the last turn id even after completion to reject late frames.
    turn: Option<String>,
    seen_turns: HashSet<String>,
    text: MessageStream,
    citations: Citations,
    commands: HashMap<String, subagent::StreamedText>,
    buffered: String,
}

impl Child {
    fn publish(&mut self, events: &impl DriverEventSink) {
        self.work.updated_at_ms = unix_time_millis();
        subagent::publish(events, self.work.clone());
    }

    fn flush(&mut self, events: &impl DriverEventSink) {
        subagent::append(events, &self.work.key.provider_id, &self.buffered);
        self.buffered.clear();
    }

    fn finish(
        &mut self,
        status: Status,
        rpc: &Mutex<BackgroundRpcState>,
        events: &impl DriverEventSink,
    ) {
        self.flush(events);
        self.text = MessageStream::default();
        self.citations = Citations::default();
        self.commands.clear();
        self.work.status = status;
        self.work.control_id = None;
        self.work.can_stop = false;
        rpc.lock().child_turns.remove(&self.work.key.provider_id);
        self.publish(events);
    }

    fn output(&mut self, text: &str, events: &impl DriverEventSink) {
        self.buffered
            .push_str(&self.citations.rewrite_citation_delta(text));
        // Bound traffic from many concurrent children. Flush short messages
        // and interrupted answers at their lifecycle boundary.
        if self.buffered.len() >= 256 {
            self.flush(events);
        }
    }

    fn tool_result(&mut self, item: &Value, events: &impl DriverEventSink) {
        self.flush(events);
        let id = &self.work.key.provider_id;
        // The foreground activity formatter shortens long previews. Read the
        // public output fields directly here so history keeps the full text.
        match item["type"].as_str() {
            Some("commandExecution") => {
                let streamed =
                    non_empty_string(item.get("id")).and_then(|key| self.commands.remove(key));
                let aggregate = item["aggregatedOutput"].as_str().unwrap_or_default();
                if streamed.is_some() || !aggregate.is_empty() {
                    // When app-server caps the aggregate, the deltas already
                    // contain the complete log. Do not append the summary.
                    if let Some(rest) = streamed.unwrap_or_default().missing_suffix(aggregate) {
                        subagent::append(events, id, rest);
                    }
                    if !aggregate.ends_with('\n') {
                        subagent::append(events, id, "\n");
                    }
                }
                if let Some(code) = item["exitCode"].as_i64() {
                    subagent::append(
                        events,
                        id,
                        &format!("{}\n", tr!("activity.exit_code", code = code)),
                    );
                }
            }
            Some("mcpToolCall" | "dynamicToolCall") => {
                if let Some(error) = item.pointer("/error/message").and_then(Value::as_str) {
                    subagent::append(events, id, error);
                    subagent::append(events, id, "\n");
                    return;
                }
                let content = item
                    .get("contentItems")
                    .unwrap_or(&item["result"]["content"]);
                let mut text = subagent::public_text(content).peekable();
                if text.peek().is_none()
                    && let Some(structured) = item
                        .pointer("/result/structuredContent")
                        .filter(|s| !s.is_null())
                    && let Ok(value) = serde_json::to_string_pretty(structured)
                {
                    subagent::append(events, id, &value);
                    subagent::append(events, id, "\n");
                }
                for value in text {
                    subagent::append(events, id, value);
                    subagent::append(events, id, "\n");
                }
            }
            _ => {}
        }
    }
}

impl Subagents {
    pub(super) fn flush(&mut self, events: &impl DriverEventSink) {
        for child in self.children.values_mut() {
            child.flush(events);
        }
    }

    pub(super) fn ensure_child(&mut self, root: &str, id: &str) {
        if !self.children.contains_key(id) {
            let mut work = subagent::new(id, None, None, Status::Starting);
            work.parent_id = Some(root.to_owned());
            work.background = true;
            self.register(work);
        }
    }

    fn register(&mut self, work: BackgroundWorkItem) -> &mut Child {
        // Keep recent identities for late wait results and follow-ups. Live
        // turns are never evicted, including while their parent is idle.
        if self.children.len() >= 64
            && !self.children.contains_key(&work.key.provider_id)
            && let Some(oldest) = self
                .children
                .values()
                .filter(|child| !child.work.status.is_live())
                .min_by_key(|child| child.work.updated_at_ms)
                .map(|child| child.work.key.provider_id.clone())
        {
            self.children.remove(&oldest);
        }
        self.children
            .entry(work.key.provider_id.clone())
            .or_insert_with(|| Child {
                work,
                turn: None,
                seen_turns: HashSet::new(),
                text: MessageStream::default(),
                citations: Citations::default(),
                commands: HashMap::new(),
                buffered: String::new(),
            })
    }

    // v1 reports receivers and snapshots on collab calls. v2 announces each
    // child separately, often without a prompt. A finished spawn is not a
    // finished child, and wait/send snapshots may predate its current turn.
    pub(super) fn observe_item(
        &mut self,
        root: &str,
        parent: &str,
        item: &Value,
        events: &impl DriverEventSink,
    ) {
        let kind = item.get("kind").and_then(Value::as_str);
        let tool = item.get("tool").and_then(Value::as_str);
        for mut work in codex_subagent_work(item) {
            let id = &work.key.provider_id;
            if id == root || id == parent {
                continue;
            }
            let spawn = tool == Some("spawnAgent") || kind == Some("started");
            if parent != root && !spawn && !self.children.contains_key(id) {
                continue;
            }
            work.parent_id = Some(parent.to_owned());
            let status = work.status;
            let detail = work.detail.take();
            let child = self.register(work.clone());
            if spawn {
                child.work.title = work.title;
                child.work.origin_activity_id = work.origin_activity_id;
                child.work.parent_id = work.parent_id;
                if work.role.is_some() {
                    child.work.role = work.role;
                }
                if work.command.is_some() {
                    child.work.command = work.command;
                }
            }
            if work.model.is_some() {
                child.work.model = work.model;
            }
            if detail.is_some() && child.work.control_id.is_none() {
                child.work.detail = detail;
            }
            // Collaboration snapshots do not identify a child turn.
            // A delayed completion must not finish a newer turn. Once we
            // have a child stream, use its own turn/completed instead.
            if child.turn.is_none() && child.work.status.is_live() {
                child.work.status = if tool == Some("closeAgent") && item["status"] == "completed" {
                    Status::Stopped
                } else {
                    status
                };
                if !child.work.status.is_live() {
                    child.flush(events);
                }
            }
            child.publish(events);
        }
    }

    pub(super) fn observe_thread(
        &mut self,
        root: &str,
        thread: &Value,
        events: &impl DriverEventSink,
    ) {
        let (Some(id), Some(parent)) = (
            non_empty_string(thread.get("id")),
            non_empty_string(thread.get("parentThreadId")),
        ) else {
            return;
        };
        if id == root || (parent != root && !self.children.contains_key(parent)) {
            return;
        }
        let nickname = non_empty_string(thread.get("agentNickname"));
        let mut work = subagent::new(id, nickname, None, Status::Starting);
        work.parent_id = Some(parent.into());
        work.background = true;
        let child = self.register(work);
        if let Some(role) = non_empty_string(thread.get("agentRole")).or(nickname) {
            child.work.role = Some(role.to_owned());
        }
        if let Some(model) = non_empty_string(thread.get("model")) {
            child.work.model = Some(model.into());
        }
        child.publish(events);
    }

    pub(super) fn handle(
        &mut self,
        root: &str,
        id: &str,
        method: &str,
        params: &Value,
        rpc: &Mutex<BackgroundRpcState>,
        events: &impl DriverEventSink,
    ) {
        let Some(child) = self.children.get_mut(id) else {
            return;
        };
        let turn = params
            .get("turnId")
            .or_else(|| params.pointer("/turn/id"))
            .and_then(Value::as_str);
        if method == "turn/started" {
            let Some(turn) = turn else { return };
            if !child.seen_turns.insert(turn.to_owned()) {
                return;
            }
            child.flush(events);
            child.text = MessageStream::default();
            child.citations = Citations::default();
            child.commands.clear();
            child.turn = Some(turn.into());
            child.work.status = Status::Running;
            child.work.control_id = Some(turn.into());
            child.work.can_stop = true;
            child.work.duration_ms = None;
            rpc.lock().child_turns.insert(id.into(), turn.into());
            child.publish(events);
            return;
        }
        if !child.work.status.is_live()
            || turn.zip(child.turn.as_deref()).is_some_and(|(a, b)| a != b)
        {
            return;
        }
        match method {
            "turn/completed" => {
                if child.turn.is_none()
                    && let Some(turn) = turn
                {
                    // Even a completion without a start retires that control.
                    child.seen_turns.insert(turn.to_owned());
                    child.turn = Some(turn.to_owned());
                }
                let status = match params.pointer("/turn/status").and_then(Value::as_str) {
                    Some("failed") => Status::Failed,
                    Some("interrupted") => Status::Stopped,
                    _ => Status::Completed,
                };
                if let Some(error) = non_empty_string(params.pointer("/turn/error/message")) {
                    child.work.detail = Some(error.to_owned());
                }
                child.finish(status, rpc, events);
            }
            "thread/closed" | "thread/archived" => child.finish(Status::Lost, rpc, events),
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                if let (Some(key), Some(delta)) = (
                    non_empty_string(params.get("itemId")),
                    params["delta"].as_str().filter(|s| !s.is_empty()),
                ) {
                    child.flush(events);
                    if method == "item/commandExecution/outputDelta" {
                        child
                            .commands
                            .entry(key.to_owned())
                            .or_default()
                            .push(delta);
                    }
                    subagent::append(events, id, delta);
                }
            }
            "item/agentMessage/delta" => {
                if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                    let item_id = non_empty_string(params.get("itemId"));
                    if child.text.delta(item_id, delta) {
                        child.output(delta, events);
                    }
                }
            }
            "item/started" | "item/completed" => {
                let item = &params["item"];
                let complete = method == "item/completed";
                child.citations.capture_citations(item);
                match item.get("type").and_then(Value::as_str) {
                    Some("agentMessage") => {
                        if let Some(suffix) = child.text.snapshot(item, complete) {
                            child.output(suffix, events);
                            if complete {
                                child.buffered.push_str("\n\n");
                                child.flush(events);
                                child.citations.citation_buffer.clear();
                            }
                        }
                    }
                    Some("userMessage") if child.work.command.is_none() => {
                        if let Some(prompt) = non_empty_string(item.pointer("/content/0/text")) {
                            child.work.command = Some(prompt.into());
                            child.publish(events);
                        }
                    }
                    _ if codex_activity_kind(item).is_some() => {
                        if !complete {
                            child.flush(events);
                            subagent::append(
                                events,
                                id,
                                &format!("› {}\n", codex_item_title(item)),
                            );
                        } else {
                            child.tool_result(item, events);
                        }
                    }
                    _ => {}
                }
                self.observe_item(root, id, item, events);
            }
            _ => {}
        }
    }
}
