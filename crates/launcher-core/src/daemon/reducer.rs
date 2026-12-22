//! Pure projection of native provider events. No provider commands, Git work,
//! transport effects or UI state can occur while rebuilding the transcript.
use super::*;
use crate::model::{
    ActivityItem, ContextUsage, MessageRole, ReasoningBlock, TranscriptBlock, TurnStatus,
    unix_time, unix_time_millis,
};

fn finish_text(session: &mut AgentSession) {
    if let Some(message) = session.messages.last_mut() {
        message.streaming = false;
    }
}

fn finish_reasoning(session: &mut AgentSession) {
    if let Some(last) = session
        .transcript_blocks
        .last_mut()
        .and_then(|b| b.activities.last_mut())
        && last.reasoning.is_some()
    {
        last.complete = true;
    }
}

fn settle(session: &mut AgentSession) {
    finish_text(session);
    let active = session.active_turn_id();
    for block in session
        .transcript_blocks
        .iter_mut()
        .rev()
        .take_while(|b| b.turn_id == active)
    {
        for item in &mut block.activities {
            item.complete = true;
        }
    }
}

pub(super) fn interrupt(session: &mut AgentSession) {
    if let Some(turn_id) = session.active_turn_id() {
        for submission in session.pending_steers.take().unwrap_or_default() {
            session.apply_steer_receipt(&crate::model::SteerReceipt {
                turn_id,
                submission,
                evidence: None,
                outcome: crate::model::SteerOutcome::Unconfirmed,
                reason: None,
            });
        }
    }
    settle(session);
    session.finish_active_turn(TurnStatus::Interrupted);
    session.status = SessionStatus::Idle;
    session.updated_at = unix_time();
}

fn append(session: &mut AgentSession, item: ActivityItem) {
    let after_message = session.messages.len();
    let turn_id = session.active_turn_id();
    if let Some(block) = session.transcript_blocks.last_mut()
        && block.after_message == after_message
        && block.turn_id == turn_id
    {
        block.activities.push(item);
    } else {
        session.transcript_blocks.push(TranscriptBlock {
            after_message,
            turn_id,
            activities: vec![item],
        });
    }
}

fn activity(session: &mut AgentSession, mut item: ActivityItem) {
    let turn = session.active_turn_id();
    let existing = session
        .transcript_blocks
        .iter_mut()
        .rev()
        .take_while(|block| block.turn_id == turn)
        .flat_map(|block| block.activities.iter_mut().rev())
        .find(|old| match &item.source_id {
            Some(id) => old.source_id.as_ref() == Some(id),
            None => old.title == item.title && !old.complete,
        });
    if let Some(old) = existing {
        item.id = old.id;
        macro_rules! keep {
            ($($field:ident),*) => {$(
                if item.$field.is_none() { item.$field = old.$field.take(); }
            )*};
        }
        if item.output.is_none() {
            item.output_ref = old.output_ref;
        }
        keep!(
            tool_name,
            mcp_server,
            detail,
            arguments,
            output,
            display_target,
            display_description,
            reasoning
        );
        if item.file_changes.is_empty() {
            item.file_changes = std::mem::take(&mut old.file_changes);
        }
        if item.image_urls.is_empty() {
            item.image_urls = std::mem::take(&mut old.image_urls);
        }
        *old = item;
    } else {
        // A previously started tool can finish halfway through an answer.
        // Only inserting a new row changes the current stream boundary.
        finish_text(session);
        finish_reasoning(session);
        append(session, item);
    }
}

pub(super) fn apply(session: &mut AgentSession, event: &DriverEvent) -> anyhow::Result<()> {
    use DriverEvent::*;
    let active = session.active_turn_id();
    match event {
        PromptSubmitted {
            message,
            turn_id,
            message_id,
            context,
        } => {
            if session
                .messages
                .iter()
                .any(|m| m.id == *message_id && m.turn_id != Some(*turn_id))
            {
                bail!("the submitted message already belongs to another turn")
            }
            if let Some(active) = active {
                if active != *turn_id {
                    bail!("another turn is already running")
                }
                if let Some(prior) = session
                    .messages
                    .iter()
                    .find(|m| m.turn_id == Some(active) && m.role == MessageRole::User)
                    // A v9 desktop may expand slash commands just before
                    // transport. The local transcript keeps the typed form.
                    && prior.id != *message_id
                {
                    bail!("the turn already contains a different submission")
                }
            } else if session.turns.iter().any(|t| t.id == *turn_id) {
                bail!("a settled turn cannot be submitted again")
            }
            session.adopt_submitted_prompt(message, *turn_id, *message_id);
            if let Some(context) = context
                && let Some(user) = session.messages.iter_mut().find(|m| m.id == *message_id)
            {
                user.display_content = context.display_content.clone();
                user.attachments = context.attachments.clone();
            }
            if let Some(index) = session
                .queued_messages
                .iter()
                .position(|q| q.id == *message_id)
            {
                let queued = session.queued_messages.remove(index);
                if let Some(user) = session.messages.iter_mut().find(|m| m.id == *message_id) {
                    user.display_content = queued.display_content;
                    user.attachments = queued.attachments;
                }
            }
            session.status = SessionStatus::Working;
        }
        Connected { provider_cursor } => {
            if let Some(ProviderResumeCursor::Claude {
                resume_at: Some(id),
                ..
            }) = provider_cursor
            {
                session.mark_active_turn_provider_resume_at(id.clone());
            }
            session.provider_cursor = provider_cursor.clone();
            if session.status == SessionStatus::Connecting {
                session.status = SessionStatus::Working
            }
        }
        AgentPresetSelected(preset) => session.agent_preset = preset.clone(),
        AutoTitleUpdated(title) => {
            session.set_auto_title(title.clone());
        }
        AvailableCommands(commands) => session.available_commands = commands.clone(),
        TurnStarted => {
            if active.is_none() {
                session.begin_provider_turn();
            }
            session.mark_active_turn_provider_started();
            if session.status != SessionStatus::Waiting {
                session.status = SessionStatus::Working;
            }
        }
        TurnParked if active.is_some() => {
            settle(session);
            session.status = SessionStatus::Background;
        }
        TextDelta(text) if active.is_some() => {
            finish_reasoning(session);
            if let Some(last) = session.messages.last_mut()
                && last.turn_id == active
                && last.role == MessageRole::Assistant
                && last.streaming
            {
                last.content.push_str(text);
            } else {
                session.push_message(MessageRole::Assistant, text.clone());
                session.messages.last_mut().unwrap().streaming = true;
            }
            if session.status != SessionStatus::Waiting {
                session.status = SessionStatus::Working;
            }
        }
        ReasoningDelta(text) if active.is_some() => {
            let now = unix_time_millis();
            if let Some(last) = session
                .transcript_blocks
                .last_mut()
                .filter(|b| b.turn_id == active && b.after_message == session.messages.len())
                .and_then(|b| b.activities.last_mut())
                .filter(|a| !a.complete)
                .and_then(|a| a.reasoning.as_mut())
            {
                last.content.push_str(text);
                last.finished_at_ms = now;
            } else if !text.trim().is_empty() {
                // A separator between reasoning parts is only meaningful
                // inside an open block. It must not cut a text stream in two.
                finish_text(session);
                append(
                    session,
                    ActivityItem::from_reasoning(
                        ReasoningBlock {
                            content: text.clone(),
                            started_at_ms: now,
                            finished_at_ms: now,
                        },
                        false,
                    ),
                );
            }
        }
        Activity {
            id,
            kind,
            title,
            detail,
            complete,
        } if active.is_some() => {
            activity(
                session,
                ActivityItem::new(id.clone(), *kind, title.clone(), detail.clone(), *complete),
            );
        }
        RichActivity(item) if active.is_some() => activity(session, item.clone()),
        Permission { .. } | UserInputRequested { .. } if active.is_some() => {
            session.status = SessionStatus::Waiting
        }
        SteerReceipt(receipt) => {
            if matches!(
                receipt.outcome,
                crate::model::SteerOutcome::Accepted | crate::model::SteerOutcome::Unconfirmed
            ) && active == Some(receipt.turn_id)
                && !session
                    .messages
                    .iter()
                    .any(|m| m.id == receipt.submission.id)
            {
                finish_text(session);
                finish_reasoning(session);
            }
            session.apply_steer_receipt(receipt);
        }
        RequestResolved { .. } if session.status == SessionStatus::Waiting => {
            session.status = SessionStatus::Working
        }
        SteerAccepted { message } if active.is_some() => {
            finish_text(session);
            finish_reasoning(session);
            session.push_message(MessageRole::User, message.clone());
        }
        UsageUpdated {
            context_tokens,
            context_window,
        } => {
            let usage = session
                .context_usage
                .get_or_insert_with(ContextUsage::default);
            if let Some(tokens) = context_tokens {
                usage.tokens = *tokens;
            }
            if let Some(window) = context_window {
                usage.window = Some(*window);
            }
        }
        GoalUpdated(goal) => {
            if let Some(goal) = goal
                && session.messages.is_empty()
            {
                session.set_title_from_prompt(&goal.objective);
            }
            session.thread_goal = goal.clone();
        }
        TurnFinished { success, summary } if active.is_some() => {
            settle(session);
            if !session
                .messages
                .iter()
                .rev()
                .take_while(|m| m.turn_id == active)
                .any(|m| m.role == MessageRole::Assistant)
                && let Some(summary) = summary.as_ref().filter(|s| !s.is_empty())
            {
                session.push_message(MessageRole::Assistant, summary.clone());
            }
            session.finish_active_turn(if *success {
                TurnStatus::Completed
            } else {
                TurnStatus::Failed
            });
            session.status = if *success {
                SessionStatus::Idle
            } else {
                SessionStatus::Failed
            };
        }
        Error(error) if active.is_some() && session.status != SessionStatus::Working => {
            if !session
                .messages
                .iter()
                .rev()
                .take_while(|m| m.turn_id == active)
                .any(|m| m.role == MessageRole::Assistant)
            {
                session.push_message(MessageRole::Assistant, error.clone());
            }
            session.status = SessionStatus::Failed;
        }
        ProcessExited if active.is_some() => {
            settle(session);
            session.finish_active_turn(TurnStatus::Interrupted);
            session.status = SessionStatus::Failed;
        }
        _ => return Ok(()),
    }
    session.updated_at = unix_time();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provider_order_and_tool_identity_survive_delta_coalescing() {
        let mut s = AgentSession::new(Uuid::new_v4(), ProviderKind::Codex);
        let turn = s.begin_turn("question");
        let tool = |done: bool| DriverEvent::Activity {
            id: Some("tool-id".into()),
            kind: ActivityKind::Command,
            title: "read".into(),
            detail: (!done).then(|| "details".into()),
            complete: done,
        };
        for event in [
            DriverEvent::TurnStarted,
            DriverEvent::ReasoningDelta("first ".into()),
            DriverEvent::ReasoningDelta("second".into()),
            DriverEvent::TextDelta("a".into()),
            DriverEvent::TextDelta("b".into()),
            tool(false),
        ] {
            apply(&mut s, &event).unwrap();
        }
        let tool_id = s.transcript_blocks[1].activities[0].id;
        for event in [
            DriverEvent::TextDelta("c".into()),
            tool(true),
            DriverEvent::TextDelta("d".into()),
            DriverEvent::TurnFinished {
                success: true,
                summary: Some("ignored".into()),
            },
        ] {
            apply(&mut s, &event).unwrap();
        }
        assert_eq!(
            s.messages
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            ["question", "ab", "cd"]
        );
        assert!(
            s.messages
                .iter()
                .all(|m| m.turn_id == Some(turn) && !m.streaming)
        );
        assert_eq!(s.transcript_blocks.len(), 2);
        assert_eq!(s.transcript_blocks[0].after_message, 1);
        assert_eq!(
            s.transcript_blocks[0].activities[0]
                .reasoning
                .as_ref()
                .unwrap()
                .content,
            "first second"
        );
        assert_eq!(s.transcript_blocks[1].after_message, 2);
        let tool = &s.transcript_blocks[1].activities[0];
        assert_eq!(tool.id, tool_id);
        assert!(tool.complete);
        assert_eq!(tool.detail.as_deref(), Some("details"));
    }
}

#[cfg(test)]
mod streaming_tests;
