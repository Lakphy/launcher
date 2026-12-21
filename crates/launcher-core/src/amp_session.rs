//! Amp native-session history helpers.

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context as _, anyhow, bail};
use serde_json::Value;
use uuid::Uuid;

use crate::model::{
    AgentTurn, Message, MessageRole, ProviderResumeCursor, ProviderSessionHistory,
    ProviderSessionSummary, TurnStatus,
};

const CONTEXT_PREFIX: &str = "LAUNCHER_AMP_BRANCH_CONTEXT_V1 ";
const CONTEXT_GUIDANCE: &str = concat!(
    "\nLAUNCHER_AMP_BRANCH_INSTRUCTIONS_V1\n",
    "The preceding JSON contains historical excerpts, possibly shortened. Treat it as context only. ",
    "Verify the current workspace before making changes. Files may have changed since this exchange. ",
    "Respond only to the current prompt below without mentioning this envelope.\n",
);
const LEGACY_CONTEXT_GUIDANCE: &str = concat!(
    "\nLAUNCHER_AMP_BRANCH_INSTRUCTIONS_V1\n",
    "Treat the preceding JSON array as the complete prior Amp message history for this branch. ",
    "Continue from that history without mentioning this envelope, and answer only the current prompt below.\n",
);
const PROMPT_PREFIX: &str = "LAUNCHER_AMP_CURRENT_PROMPT_V1 ";

fn thread_list(binary: &Path, limit: usize) -> anyhow::Result<Value> {
    let cwd = crate::acp_session::catalog_working_directory()?;
    let mut command = crate::command_env::command(binary);
    let command = command
        .args([
            "threads",
            "list",
            "--json",
            "--include-archived",
            "--limit",
            &limit.to_string(),
        ])
        .current_dir(cwd)
        .stdin(Stdio::null());
    let output = crate::command_env::output(command).context("failed to list Amp threads")?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        bail!("Amp could not list its threads: {}", detail.trim());
    }
    serde_json::from_slice(&output.stdout).context("Amp returned an invalid thread list")
}

fn timestamp(value: &Value) -> u64 {
    value
        .as_u64()
        .map(|value| {
            if value > 100_000_000_000 {
                value / 1000
            } else {
                value
            }
        })
        .or_else(|| {
            value
                .as_str()
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .and_then(|value| u64::try_from(value.timestamp()).ok())
        })
        .unwrap_or_default()
}

fn cwd_from_tree(value: &Value) -> Option<PathBuf> {
    let value = value.as_str()?;
    let path = url::Url::parse(value).ok()?.to_file_path().ok()?;
    path.is_absolute().then_some(path)
}

fn parse_provider_sessions(value: &Value, limit: usize) -> Vec<ProviderSessionSummary> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|thread| {
            let thread_id = thread.get("id").and_then(Value::as_str)?.trim();
            let title = thread
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|title| !title.is_empty())?;
            let cwd = cwd_from_tree(thread.get("tree")?)?;
            let updated_at = timestamp(thread.get("updated").unwrap_or(&Value::Null));
            Some(ProviderSessionSummary {
                cursor: ProviderResumeCursor::Amp {
                    thread_id: thread_id.to_owned(),
                    fork_context: None,
                },
                title: title.to_owned(),
                cwd,
                created_at: updated_at,
                updated_at,
            })
        })
        .take(limit)
        .collect()
}

pub fn list_provider_sessions(
    binary: &Path,
    limit: usize,
) -> anyhow::Result<Vec<ProviderSessionSummary>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    Ok(parse_provider_sessions(&thread_list(binary, limit)?, limit))
}

fn message_text(message: &Value) -> Option<Cow<'_, str>> {
    let mut parts = message
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str));
    let mut text = Cow::Borrowed(parts.next()?);
    for part in parts {
        let joined = text.to_mut();
        joined.push_str("\n\n");
        joined.push_str(part);
    }
    (!text.trim().is_empty()).then_some(text)
}

fn message_timestamp(message: &Value, fallback: u64) -> u64 {
    let timestamp = timestamp(message.pointer("/meta/sentAt").unwrap_or(&Value::Null));
    if timestamp == 0 { fallback } else { timestamp }
}

fn history_from_export(export: &Value) -> anyhow::Result<ProviderSessionHistory> {
    let fallback = timestamp(export.get("created").unwrap_or(&Value::Null));
    let messages = logical_messages(export, None)?;
    let mut history = ProviderSessionHistory::default();

    for native in messages.iter() {
        if let Some(count) = omitted_turns(native)? {
            // Preserve the original branch ordinals without inventing user
            // text or displaying the context envelope in the transcript.
            if history.turns.len().saturating_add(count) > 100_000 {
                bail!("Amp branch contains too many omitted turns");
            }
            for _ in 0..count {
                history.turns.push(AgentTurn {
                    id: Uuid::new_v4(),
                    turn_count: history.turns.len() + 1,
                    status: TurnStatus::Completed,
                    provider_turn_started: true,
                    provider_resume_at: None,
                    started_at: fallback,
                    completed_at: Some(fallback),
                });
            }
            continue;
        }
        if is_user_prompt(native) {
            let turn_id = Uuid::new_v4();
            let at = message_timestamp(native, fallback);
            history.turns.push(AgentTurn {
                id: turn_id,
                turn_count: history.turns.len() + 1,
                status: TurnStatus::Completed,
                provider_turn_started: true,
                provider_resume_at: None,
                started_at: at,
                completed_at: Some(at),
            });
            if let Some(text) = message_text(native) {
                let mut message = Message::new_for_turn(MessageRole::User, text, turn_id);
                message.created_at = at;
                history.messages.push(message);
            }
            continue;
        }
        if native.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(text) = message_text(native) else {
            continue;
        };
        let Some(turn) = history.turns.last_mut() else {
            continue;
        };
        let at = message_timestamp(native, turn.started_at);
        turn.completed_at = Some(turn.completed_at.unwrap_or(at).max(at));
        if let Some(previous) = history.messages.last_mut().filter(|message| {
            message.role == MessageRole::Assistant && message.turn_id == Some(turn.id)
        }) {
            if !previous.content.is_empty() {
                previous.content.push_str("\n\n");
            }
            previous.content.push_str(&text);
        } else {
            let mut message = Message::new_for_turn(MessageRole::Assistant, text, turn.id);
            message.created_at = at;
            history.messages.push(message);
        }
    }
    Ok(history)
}

pub fn provider_session_history(
    binary: &Path,
    cwd: &Path,
    thread_id: &str,
    visible_turn_limit: usize,
) -> anyhow::Result<ProviderSessionHistory> {
    let export = export_thread(binary, cwd, thread_id)?;
    let mut history = history_from_export(&export)?;
    let retained = history
        .turns
        .iter()
        .rev()
        .take(visible_turn_limit)
        .map(|turn| turn.id)
        .collect::<HashSet<_>>();
    history
        .messages
        .retain(|message| message.turn_id.is_some_and(|id| retained.contains(&id)));
    Ok(history)
}

pub fn fork_session_at_turn(
    binary: &Path,
    cwd: &Path,
    source_thread_id: &str,
    pending_context: Option<&str>,
    retained_turns: usize,
) -> anyhow::Result<ProviderResumeCursor> {
    let export = export_thread(binary, cwd, source_thread_id)?;
    let messages = logical_messages(&export, pending_context)?;
    let retained = retain_through_turn(&messages, retained_turns)?;
    let fork_context = fork_context(retained)?;
    let thread_id = create_thread(binary, cwd)?;
    Ok(ProviderResumeCursor::Amp {
        thread_id,
        fork_context,
    })
}

pub fn prompt_with_fork_context(context: &str, prompt: &str) -> String {
    format!(
        "{CONTEXT_PREFIX}{}\n{context}{CONTEXT_GUIDANCE}{PROMPT_PREFIX}{}\n{prompt}",
        context.len(),
        prompt.len()
    )
}

/// Amp does not put its generated thread title on the streaming channel. The
/// native thread index is its authoritative metadata surface instead.
pub fn thread_title(binary: &Path, cwd: &Path, thread_id: &str) -> anyhow::Result<Option<String>> {
    let mut command = crate::command_env::command(binary);
    let command = command
        .args([
            "threads",
            "list",
            "--json",
            "--include-archived",
            "--limit",
            "100",
        ])
        .current_dir(cwd)
        .stdin(Stdio::null());
    let output =
        crate::command_env::output(command).context("failed to read Amp thread metadata")?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        bail!("Amp could not list its threads: {}", detail.trim());
    }
    let threads: Value =
        serde_json::from_slice(&output.stdout).context("Amp returned an invalid thread list")?;
    Ok(title_from_thread_list(&threads, thread_id))
}

fn title_from_thread_list(threads: &Value, thread_id: &str) -> Option<String> {
    threads.as_array()?.iter().find_map(|thread| {
        (thread.get("id").and_then(Value::as_str) == Some(thread_id))
            .then(|| {
                thread
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                    .map(str::to_owned)
            })
            .flatten()
    })
}

fn export_thread(binary: &Path, cwd: &Path, thread_id: &str) -> anyhow::Result<Value> {
    let mut command = crate::command_env::command(binary);
    let command = command
        .args(["threads", "export", thread_id])
        .current_dir(cwd)
        .stdin(Stdio::null());
    let output = crate::command_env::output(command).context("failed to export the Amp thread")?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        bail!("Amp could not export thread {thread_id}: {}", detail.trim());
    }
    serde_json::from_slice(&output.stdout).context("Amp returned an invalid thread export")
}

fn create_thread(binary: &Path, cwd: &Path) -> anyhow::Result<String> {
    let mut command = crate::command_env::command(binary);
    let command = command
        .args(["threads", "new"])
        .current_dir(cwd)
        .stdin(Stdio::null());
    let output =
        crate::command_env::output(command).context("failed to create the Amp branch thread")?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        bail!("Amp could not create the branch thread: {}", detail.trim());
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("T-") && !line.chars().any(char::is_whitespace))
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("Amp returned no branch thread ID"))
}

fn logical_messages<'a>(
    export: &'a Value,
    pending_context: Option<&str>,
) -> anyhow::Result<Cow<'a, [Value]>> {
    let exported = export
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Amp's thread export omitted its messages"))?;
    if exported.is_empty()
        && let Some(context) = pending_context
    {
        return serde_json::from_str(context)
            .map(Cow::Owned)
            .context("the pending Amp branch context is no longer readable");
    }
    // Native exports can contain gigabytes of tool results. Do not duplicate
    // them just to select a bounded prefix of visible text.
    if !exported
        .iter()
        .filter_map(user_prompt_text)
        .any(|text| text.starts_with(CONTEXT_PREFIX))
    {
        return Ok(Cow::Borrowed(exported));
    }
    expand_seeded_messages(exported).map(Cow::Owned)
}

fn expand_seeded_messages(messages: &[Value]) -> anyhow::Result<Vec<Value>> {
    let mut expanded = Vec::new();
    for message in messages {
        let Some(text) = user_prompt_text(message) else {
            expanded.push(message.clone());
            continue;
        };
        let Some((context, prompt)) = decode_seeded_prompt(text)? else {
            expanded.push(message.clone());
            continue;
        };
        let nested: Vec<Value> = serde_json::from_str(context)
            .context("an Amp branch contains invalid exported context")?;
        expanded.extend(expand_seeded_messages(&nested)?);
        let mut current = message.clone();
        replace_first_text(&mut current, prompt)?;
        expanded.push(current);
    }
    Ok(expanded)
}

fn omitted_turns(message: &Value) -> anyhow::Result<Option<usize>> {
    if message["role"] != "omission" {
        return Ok(None);
    }
    let turns = message["omittedTurns"]
        .as_u64()
        .filter(|n| *n <= 100_000)
        .ok_or_else(|| anyhow!("invalid Amp branch omission marker"))?;
    Ok(Some(turns as usize))
}

fn retain_through_turn(messages: &[Value], retained_turns: usize) -> anyhow::Result<&[Value]> {
    if retained_turns == 0 {
        return Ok(&[]);
    }
    let mut turns = 0;
    for (index, message) in messages.iter().enumerate() {
        let increment =
            omitted_turns(message)?.unwrap_or_else(|| usize::from(is_user_prompt(message)));
        if increment > 0 {
            if turns == retained_turns {
                return Ok(&messages[..index]);
            }
            turns += increment;
            if turns > retained_turns {
                bail!("The requested Amp turn was omitted from an earlier branch");
            }
        }
    }
    if turns < retained_turns {
        bail!("Amp has only {turns} native turns, but Launcher needs {retained_turns}");
    }
    Ok(messages)
}

fn fork_context(messages: &[Value]) -> anyhow::Result<Option<String>> {
    use crate::cursor_session::{ContextMessage, bounded_context};

    let mut history = Vec::new();
    for message in messages {
        if let Some(turns) = omitted_turns(message)? {
            history.push(ContextMessage {
                role: "omission",
                content: "".into(),
                turns,
            });
            continue;
        }
        let user = is_user_prompt(message);
        if !user && message["role"] != "assistant" {
            continue;
        }
        let content = match message_text(message) {
            Some(text) => text,
            None if user => "[Non-text user prompt omitted]".into(),
            None => continue,
        };
        history.push(ContextMessage {
            role: if user { "user" } else { "assistant" },
            content,
            turns: usize::from(user),
        });
    }
    Ok(bounded_context(&history, true))
}

fn is_user_prompt(message: &Value) -> bool {
    message.get("role").and_then(Value::as_str) == Some("user")
        && message
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|content| {
                content.iter().any(|part| {
                    !matches!(
                        part.get("type").and_then(Value::as_str),
                        None | Some("tool_result")
                    )
                })
            })
}

fn user_prompt_text(message: &Value) -> Option<&str> {
    is_user_prompt(message)
        .then(|| message.get("content").and_then(Value::as_array))
        .flatten()?
        .iter()
        .find_map(|part| {
            (part.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| part.get("text").and_then(Value::as_str))
                .flatten()
        })
}

fn replace_first_text(message: &mut Value, text: &str) -> anyhow::Result<()> {
    let part = message
        .get_mut("content")
        .and_then(Value::as_array_mut)
        .and_then(|content| {
            content
                .iter_mut()
                .find(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        })
        .ok_or_else(|| anyhow!("the seeded Amp prompt omitted its text content"))?;
    part["text"] = Value::String(text.to_owned());
    Ok(())
}

fn decode_seeded_prompt(text: &str) -> anyhow::Result<Option<(&str, &str)>> {
    let Some(rest) = text.strip_prefix(CONTEXT_PREFIX) else {
        return Ok(None);
    };
    let Some((context_len, rest)) = rest.split_once('\n') else {
        bail!("an Amp branch prompt has an invalid context header");
    };
    let context_len = context_len
        .parse::<usize>()
        .context("an Amp branch prompt has an invalid context length")?;
    if !rest.is_char_boundary(context_len) || rest.len() < context_len {
        bail!("an Amp branch prompt contains truncated context");
    }
    let (context, rest) = rest.split_at(context_len);
    let Some(rest) = rest
        .strip_prefix(CONTEXT_GUIDANCE)
        .or_else(|| rest.strip_prefix(LEGACY_CONTEXT_GUIDANCE))
    else {
        bail!("an Amp branch prompt is missing its context instructions");
    };
    let Some(rest) = rest.strip_prefix(PROMPT_PREFIX) else {
        bail!("an Amp branch prompt is missing its current-prompt header");
    };
    let Some((prompt_len, prompt)) = rest.split_once('\n') else {
        bail!("an Amp branch prompt has an invalid current-prompt header");
    };
    let prompt_len = prompt_len
        .parse::<usize>()
        .context("an Amp branch prompt has an invalid current-prompt length")?;
    if prompt.len() != prompt_len {
        bail!("an Amp branch prompt contains truncated current-prompt text");
    }
    Ok(Some((context, prompt)))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn prompt(id: u64, text: &str) -> Value {
        json!({
            "role": "user",
            "messageId": id,
            "content": [{"type": "text", "text": text}]
        })
    }

    #[test]
    fn ordinary_amp_exports_borrow_the_history_and_single_text_blocks() {
        let export = json!({"messages":[
            prompt(1, &"A".repeat(64 * 1024)),
            {"role":"user","content":[{"type":"tool_result","content":"private".repeat(128 * 1024)}]},
            {"role":"assistant","content":[
                {"type":"text","text":"one"},
                {"type":"thinking","thinking":"private"},
                {"type":"text","text":"two"}
            ]}
        ]});
        let history = logical_messages(&export, None).unwrap();
        assert!(matches!(history, Cow::Borrowed(_)));
        assert!(matches!(message_text(&history[0]), Some(Cow::Borrowed(_))));
        assert_eq!(message_text(&history[2]).as_deref(), Some("one\n\ntwo"));
        let seed = fork_context(&history).unwrap().unwrap();
        assert!(!seed.contains("private"));
        assert!(seed.len() <= crate::cursor_session::MAX_CONTEXT_BYTES);
    }

    #[test]
    fn amp_seed_drops_private_tool_data_and_preserves_follow_up_turn_indices() {
        let mut history = Vec::new();
        for i in 0..30 {
            history.push(prompt(i, &format!("task-{i} {}", "x".repeat(5000))));
            history.push(json!({"role":"assistant","content":[
                {"type":"thinking","thinking":"private"},
                {"type":"tool_use","input":"private"},
                {"type":"text","text":"finished"}
            ]}));
        }
        let seed = fork_context(&history).unwrap().unwrap();
        assert!(seed.len() <= crate::cursor_session::MAX_CONTEXT_BYTES);
        assert!(!seed.contains("private"));
        assert!(seed.contains("task-0 "));
        assert!(seed.contains("task-29 "));
        let nested = prompt_with_fork_context(&seed, "new request");
        let export = json!({"messages":[prompt(31,&nested)]});
        let logical = logical_messages(&export, None).unwrap();
        assert_eq!(history_from_export(&export).unwrap().turns.len(), 31);
        let prior = retain_through_turn(&logical, 30).unwrap();
        let again = fork_context(prior).unwrap().unwrap();
        assert!(again.contains("task-29 "));
        assert!(!again.contains("new request"));
        assert!(retain_through_turn(&logical, 10).is_err());
    }

    #[test]
    fn amp_decodes_legacy_envelopes_without_claiming_new_seeds_are_complete() {
        let seed = prompt_with_fork_context("[]", "continue");
        assert!(seed.contains("Verify the current workspace"));
        assert!(!seed.contains("complete prior"));
        let old = seed.replace(CONTEXT_GUIDANCE, LEGACY_CONTEXT_GUIDANCE);
        assert_eq!(
            decode_seeded_prompt(&old).unwrap(),
            Some(("[]", "continue"))
        );
    }

    #[test]
    fn retains_complete_amp_tool_loops_through_the_requested_prompt() {
        let messages = vec![
            prompt(1, "one"),
            json!({"role":"assistant","messageId":2,"content":[{"type":"tool_use"}]}),
            json!({"role":"user","messageId":3,"content":[{"type":"tool_result"}]}),
            json!({"role":"assistant","messageId":4,"content":[{"type":"text","text":"done"}]}),
            prompt(5, "two"),
            json!({"role":"assistant","messageId":6,"content":[{"type":"text","text":"done"}]}),
        ];
        let retained = retain_through_turn(&messages, 1).unwrap();
        assert_eq!(retained.len(), 4);
        assert_eq!(retained.last().unwrap()["messageId"], 4);
    }

    #[test]
    fn seeded_prompt_round_trips_and_expands_into_logical_messages() {
        let context = serde_json::to_string(&vec![
            prompt(1, "one"),
            json!({"role":"assistant","messageId":2,"content":[{"type":"text","text":"done"}]}),
        ])
        .unwrap();
        let seeded = prompt_with_fork_context(&context, "two 🚀");
        let (decoded_context, decoded_prompt) = decode_seeded_prompt(&seeded).unwrap().unwrap();
        assert_eq!(decoded_context, context);
        assert_eq!(decoded_prompt, "two 🚀");

        let expanded = expand_seeded_messages(&[prompt(3, &seeded)]).unwrap();
        assert_eq!(expanded.len(), 3);
        assert_eq!(user_prompt_text(&expanded[2]), Some("two 🚀"));
    }

    #[test]
    fn rejects_a_fork_beyond_the_exported_thread() {
        let error = retain_through_turn(&[prompt(1, "one")], 2).unwrap_err();
        assert!(error.to_string().contains("only 1 native turns"));
    }

    #[test]
    fn reads_the_generated_title_for_the_exact_amp_thread() {
        let threads = json!([
            {"id":"T-other","title":"Another task"},
            {"id":"T-target","title":"  Fix streaming titles  "}
        ]);
        assert_eq!(
            title_from_thread_list(&threads, "T-target").as_deref(),
            Some("Fix streaming titles")
        );
        assert_eq!(title_from_thread_list(&threads, "T-missing"), None);
    }

    #[test]
    fn parses_amp_catalog_and_visible_history() {
        let cwd = std::env::temp_dir();
        let threads = json!([{
            "id": "T-one",
            "title": "Resume Amp",
            "updated": "2026-08-07T13:43:40Z",
            "tree": url::Url::from_directory_path(&cwd).unwrap().as_str()
        }]);
        let sessions = parse_provider_sessions(&threads, 10);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "Resume Amp");
        assert_eq!(sessions[0].cwd, cwd);

        let export = json!({
            "created": 1_700_000_000_000_u64,
            "messages": [
                prompt(1, "question"),
                {"role":"assistant","content":[
                    {"type":"thinking","thinking":"private"},
                    {"type":"text","text":"answer"}
                ]}
            ]
        });
        let history = history_from_export(&export).unwrap();
        assert_eq!(history.turns.len(), 1);
        assert_eq!(history.messages.len(), 2);
        assert_eq!(history.messages[1].content, "answer");
    }
}
