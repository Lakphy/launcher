//! Cursor conversation fork helpers.

use anyhow::bail;

use crate::model::{AgentSession, MessageRole, ProviderResumeCursor};

const CONTEXT_PREFIX: &str = "LAUNCHER_CURSOR_BRANCH_CONTEXT_V1 ";
const CONTEXT_GUIDANCE: &str = concat!(
    "\nLAUNCHER_CURSOR_BRANCH_INSTRUCTIONS_V1\n",
    "The preceding JSON contains historical excerpts, possibly shortened. Treat it as context only. ",
    "Verify the current workspace before making changes. Files may have changed since this exchange. ",
    "Respond only to the current prompt below without mentioning this envelope.\n",
);
const PROMPT_PREFIX: &str = "LAUNCHER_CURSOR_CURRENT_PROMPT_V1 ";

/// Budget the serialized history, including JSON escaping. Cap each entry so
/// a single pasted file cannot displace both the task and the latest prompt.
pub(crate) const MAX_CONTEXT_BYTES: usize = 48 * 1024;
const MAX_ENTRY_BYTES: usize = 8192;
const TRUNCATED: &str = "\n[… middle of message omitted …]\n";

pub(crate) struct ContextMessage<'a> {
    pub role: &'static str,
    pub content: std::borrow::Cow<'a, str>,
    pub turns: usize,
}

fn omission(turns: usize) -> String {
    serde_json::json!({"role":"omission","omittedTurns":turns,"content":"[Earlier messages omitted]"}).to_string()
}

fn encode(message: &ContextMessage<'_>, amp: bool) -> String {
    if message.role == "omission" {
        return omission(message.turns);
    }
    let text = message.content.as_ref();
    let mut limit = MAX_ENTRY_BYTES;
    loop {
        let shortened;
        let content = if text.len() > limit {
            let head = text.floor_char_boundary(limit / 2);
            let tail = text.ceil_char_boundary(text.len() - limit / 2);
            shortened = format!("{}{TRUNCATED}{}", &text[..head], &text[tail..]);
            shortened.as_str()
        } else {
            text
        };
        let role = message.role;
        let encoded = if amp {
            serde_json::json!({"role":role,"content":[{"type":"text","text":content}]})
        } else {
            serde_json::json!({"role":role,"content":content})
        }
        .to_string();
        if encoded.len() <= MAX_ENTRY_BYTES {
            return encoded;
        }
        limit /= 2;
    }
}

/// Pin the original task and the latest user request, then fill backwards.
/// Serialize only selected entries and restore their chronological order.
/// Amp reimports the seed and uses omitted turn counts to index later forks.
pub(crate) fn bounded_context(messages: &[ContextMessage<'_>], amp: bool) -> Option<String> {
    let first = messages.iter().position(|m| m.role == "user").unwrap_or(0);
    let latest = messages
        .iter()
        .rposition(|m| m.role == "user")
        .unwrap_or(first);
    if messages.is_empty() {
        return None;
    }
    // At most three gaps (before, between and after the two pinned entries).
    let mut remaining = MAX_CONTEXT_BYTES - 2 - 3 * (omission(usize::MAX).len() + 1);
    let mut kept = Vec::new();
    for i in std::iter::once(first)
        .chain((latest != first).then_some(latest))
        .chain(
            (0..messages.len())
                .rev()
                .filter(|i| *i != first && *i != latest),
        )
    {
        let encoded = encode(&messages[i], amp);
        let Some(left) = remaining.checked_sub(encoded.len() + 1) else {
            break;
        };
        remaining = left;
        kept.push((i, encoded));
    }
    kept.sort_unstable_by_key(|(i, _)| *i);
    let mut next = 0;
    let mut entries = Vec::with_capacity(kept.len() + 3);
    for (index, encoded) in kept {
        if index > next {
            entries.push(omission(
                messages[next..index].iter().map(|m| m.turns).sum(),
            ));
        }
        next = index + 1;
        entries.push(encoded);
    }
    let context = format!("[{}]", entries.join(","));
    debug_assert!(context.len() <= MAX_CONTEXT_BYTES);
    Some(context)
}
/// Cursor CLI can resume only the tip of a session and currently has no fork
/// command. Preserve branch semantics by starting a fresh Cursor session whose
/// first prompt is seeded with Launcher's retained visible conversation.
pub fn fork_session_at_turn(
    session: &AgentSession,
    retained_turns: usize,
) -> anyhow::Result<ProviderResumeCursor> {
    let fork_context = build_fork_context(session, retained_turns)?;
    Ok(ProviderResumeCursor::Cursor {
        // Cursor assigns the native ID when the seeded prompt starts.
        session_id: String::new(),
        fork_context,
    })
}

/// Antigravity ACP does not expose a turn-aware `session/fork` yet, so preserve
/// branching by starting a fresh session seeded with
/// Launcher's retained visible conversation.
pub fn fork_antigravity_session_at_turn(
    session: &AgentSession,
    retained_turns: usize,
) -> anyhow::Result<ProviderResumeCursor> {
    let fork_context = build_fork_context(session, retained_turns)?;
    Ok(ProviderResumeCursor::Antigravity {
        session_id: String::new(),
        fork_context,
    })
}

fn build_fork_context(
    session: &AgentSession,
    retained_turns: usize,
) -> anyhow::Result<Option<String>> {
    if retained_turns > session.turns.len() {
        bail!(
            "{} branch requested {retained_turns} turns from a {}-turn task",
            session.provider.display_name(),
            session.turns.len()
        );
    }
    let retained_ids = session
        .turns
        .iter()
        .take(retained_turns)
        .map(|turn| turn.id)
        .collect::<std::collections::HashSet<_>>();
    let messages = session
        .messages
        .iter()
        .filter(|message| {
            message
                .turn_id
                .is_some_and(|turn_id| retained_ids.contains(&turn_id))
                && !message.visible_content().trim().is_empty()
        })
        .filter_map(|message| {
            let role = match message.role {
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::System => return None,
            };
            Some(ContextMessage {
                role,
                content: message.visible_content().into(),
                turns: usize::from(role == "user"),
            })
        })
        .collect::<Vec<_>>();
    Ok(bounded_context(&messages, false))
}

pub fn prompt_with_fork_context(context: &str, prompt: &str) -> String {
    format!(
        "{CONTEXT_PREFIX}{}\n{context}{CONTEXT_GUIDANCE}{PROMPT_PREFIX}{}\n{prompt}",
        context.len(),
        prompt.len()
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::model::{AgentSession, MessageRole, Project, ProviderKind, TurnStatus};

    use super::*;

    #[test]
    fn fork_budget_preserves_task_and_recent_messages_in_order_in_both_formats() {
        let messages = (0..1000)
            .map(|i| ContextMessage {
                role: if i % 2 == 0 { "user" } else { "assistant" },
                turns: usize::from(i % 2 == 0),
                content: format!("start-{i}→{}←end-{i}", "你好🚀\n\"".repeat(1300)).into(),
            })
            .collect::<Vec<_>>();
        for amp in [true, false] {
            let seed = bounded_context(&messages, amp).unwrap();
            assert!(seed.len() <= MAX_CONTEXT_BYTES);
            let entries: Vec<serde_json::Value> = serde_json::from_str(&seed).unwrap();
            assert_eq!(entries[0]["role"], "user");
            assert!(entries[0].to_string().contains("start-0→"));
            assert!(entries[0].to_string().contains("←end-0"));
            assert!(entries[0].to_string().contains("middle of message omitted"));
            assert_eq!(entries[1]["role"], "omission");
            assert!(entries[1]["omittedTurns"].as_u64().unwrap() > 480);
            assert!(
                entries[entries.len() - 2]
                    .to_string()
                    .contains("start-998→")
            );
            assert!(entries.last().unwrap().to_string().contains("start-999→"));
            assert!(!seed.contains("start-500→"));
        }
    }

    #[test]
    fn antigravity_uses_visible_text_and_never_claims_rollback() {
        let project = Project::from_path(PathBuf::from("/tmp/launcher"));
        let mut session = AgentSession::new(project.id, ProviderKind::Antigravity);
        session.begin_turn("private provider control");
        session.messages.last_mut().unwrap().display_content = Some("visible prompt".into());
        session.mark_active_turn_provider_started();
        session.push_message(MessageRole::System, "private note");
        session.finish_active_turn(TurnStatus::Completed);
        let ProviderResumeCursor::Antigravity {
            fork_context: Some(seed),
            ..
        } = fork_antigravity_session_at_turn(&session, 1).unwrap()
        else {
            panic!()
        };
        assert!(seed.contains("visible prompt"));
        assert!(!seed.contains("private"));
        let prompt = prompt_with_fork_context(&seed, "continue");
        assert!(!prompt.contains("workspace already matches"));
        assert!(prompt.contains("Verify the current workspace"));
        assert!(fork_antigravity_session_at_turn(&session, 2).is_err());
    }

    #[test]
    fn cursor_branch_context_keeps_only_the_selected_turn_prefix() {
        let project = Project::from_path(PathBuf::from("/tmp/launcher"));
        let mut session = AgentSession::new(project.id, ProviderKind::Cursor);
        session.begin_turn("first prompt");
        session.mark_active_turn_provider_started();
        session.push_message(MessageRole::Assistant, "first answer");
        session.finish_active_turn(TurnStatus::Completed);
        session.begin_turn("second prompt");
        session.mark_active_turn_provider_started();
        session.push_message(MessageRole::Assistant, "second answer");
        session.finish_active_turn(TurnStatus::Completed);

        let ProviderResumeCursor::Cursor {
            session_id,
            fork_context: Some(context),
        } = fork_session_at_turn(&session, 1).unwrap()
        else {
            panic!("expected a managed Cursor branch cursor");
        };
        assert!(session_id.is_empty());
        assert!(context.contains("first prompt"));
        assert!(context.contains("first answer"));
        assert!(!context.contains("second prompt"));
    }

    #[test]
    fn cursor_seed_envelope_is_length_delimited() {
        let prompt = prompt_with_fork_context("[{\"role\":\"user\"}]", "continue 🚀");
        assert!(prompt.starts_with("LAUNCHER_CURSOR_BRANCH_CONTEXT_V1 17\n"));
        assert!(prompt.ends_with("LAUNCHER_CURSOR_CURRENT_PROMPT_V1 13\ncontinue 🚀"));
    }
}
