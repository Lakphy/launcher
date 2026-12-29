use std::collections::HashMap;
use std::ops::Range;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::model::{ProviderKind, ReportedCommand};

/// How many rows a filter pass returns. The popup shows a screenful and the
/// keyboard walks the rest; past this the tail is noise, not choice.
pub const FILTER_CAP: usize = 64;

/// Upper bound on indexed workspace files. A generated monorepo can exceed any
/// budget; past this the index is best-effort rather than exhaustive.
pub const FILE_INDEX_CAP: usize = 50_000;

/// Global Launcher GUI picker commands that are always reserved and never
/// replaced by provider-reported commands of the same name.
pub fn is_reserved_launcher_command(name: &str) -> bool {
    matches!(name, "resume" | "model")
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize, TS)]
pub enum CommandScope {
    Project,
    User,
    Skill,
    Builtin,
    Launcher,
}

impl CommandScope {
    /// Presentation order in the composer picker. Resolution precedence is
    /// separate: project and user commands can still override less-specific
    /// commands with the same name.
    pub const fn display_rank(self) -> u8 {
        match self {
            Self::Builtin | Self::Launcher => 0,
            Self::Project => 1,
            Self::User => 2,
            Self::Skill => 3,
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::Project => tr!("command_scope.project"),
            Self::User => tr!("command_scope.user"),
            Self::Skill => tr!("command_scope.skill"),
            Self::Builtin => tr!("command_scope.builtin"),
            Self::Launcher => tr!("command_scope.launcher"),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
    pub scope: CommandScope,
    pub argument_hint: Option<String>,
    pub template: Option<String>,
    /// True when this `Builtin` command is bridged by Launcher to a provider
    /// control/RPC or native view rather than passed through as raw prompt
    /// text. A provider-native command with the same name takes precedence and
    /// clears this flag.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bridged: bool,
    /// Optional i18n message key for Launcher-synthesized command descriptions.
    /// Allows clients running in a different locale than the daemon (or after a
    /// live UI language switch) to localize descriptions without English string
    /// matching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description_key: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
pub struct FileEntry {
    pub path: String,
    pub is_dir: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TriggerKind {
    Command,
    Skill,
    File,
}

/// An autocompletion site under the caret: the token being typed, and the byte
/// range an accepted choice replaces (including the `/` or `@` sigil).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Trigger {
    pub kind: TriggerKind,
    pub query: String,
    pub range: Range<usize>,
}

/// Whether the character immediately before `@` allows starting a file mention.
/// Email local-parts end in ASCII `[A-Za-z0-9._%+-]`, whereas whitespace,
/// CJK characters, and opening punctuation cleanly delimit an `@` mention.
pub fn is_mention_boundary_before(ch: char) -> bool {
    !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+'))
}

/// The trigger at `cursor`, if the text under it is one.
///
/// A `/` at the start of the composer (only whitespace before it) triggers full
/// slash commands + skills ([`TriggerKind::Command`]). A `/` after existing
/// content (at a whitespace boundary, without embedded `/` path separators)
/// triggers inline skills ([`TriggerKind::Skill`]).
///
/// An `@` mention triggers at the start of a token or after any non-email
/// boundary character (whitespace, CJK text, punctuation), so `see @src/`,
/// `/review @src/`, and `看看@/Users` all complete while `user@host` does not.
pub fn detect_trigger(text: &str, cursor: usize) -> Option<Trigger> {
    let cursor = cursor.min(text.len());
    if !text.is_char_boundary(cursor) {
        return None;
    }

    let token_start = text[..cursor]
        .rfind(char::is_whitespace)
        .map_or(0, |index| {
            index + text[index..].chars().next().unwrap().len_utf8()
        });
    let token = &text[token_start..cursor];

    if let Some(query) = token.strip_prefix('/') {
        let at_prompt_start = text[..token_start].trim().is_empty();
        if at_prompt_start {
            return Some(Trigger {
                kind: TriggerKind::Command,
                query: query.to_owned(),
                range: token_start..cursor,
            });
        }
        if !query.contains('/') {
            return Some(Trigger {
                kind: TriggerKind::Skill,
                query: query.to_owned(),
                range: token_start..cursor,
            });
        }
        return None;
    }

    let rel_at = token.rfind('@')?;
    let at_pos = token_start + rel_at;
    let boundary_ok = at_pos == 0
        || text[..at_pos]
            .chars()
            .next_back()
            .is_some_and(is_mention_boundary_before);
    if !boundary_ok {
        return None;
    }
    let query = &text[at_pos + 1..cursor];
    Some(Trigger {
        kind: TriggerKind::File,
        query: query.to_owned(),
        range: at_pos..cursor,
    })
}

/// Sort commands for presentation in the composer picker and settings list.
pub fn sort_commands_for_display(commands: &mut [SlashCommand]) {
    commands
        .sort_by(|a, b| (a.scope.display_rank(), &a.name).cmp(&(b.scope.display_rank(), &b.name)));
}

/// Deduplicate commands by name using resolution precedence
/// (`Project > User > Skill > Builtin(native) > Builtin(bridged) > Launcher`).
/// Caller should invoke `sort_commands_for_display` once all post-dedup
/// additions (such as reserved pickers) are complete.
pub fn dedup_commands_by_precedence(commands: &mut Vec<SlashCommand>) {
    commands.sort_by(|a, b| (&a.name, a.scope, a.bridged).cmp(&(&b.name, b.scope, b.bridged)));
    commands.dedup_by(|later, kept| later.name == kept.name);
}

/// Fold the commands a live process reported into the discovered list in
/// O(N + M) time.
///
/// Discovered entries keep their metadata — gaining a description when only the
/// report has one — while bridged built-in fallbacks and non-reserved Launcher
/// commands upgrade cleanly to native passthrough built-ins without leaking
/// stale Launcher argument hints or description keys.
pub fn merge_reported_commands(
    discovered: &[SlashCommand],
    reported: &[ReportedCommand],
) -> Vec<SlashCommand> {
    let mut merged = discovered.to_vec();
    let mut index_by_name: HashMap<String, usize> = HashMap::with_capacity(merged.len());
    for (idx, command) in merged.iter().enumerate() {
        index_by_name.entry(command.name.clone()).or_insert(idx);
    }

    for report in reported {
        if let Some(&idx) = index_by_name.get(&report.name) {
            let known = &mut merged[idx];
            let replaceable = (known.scope == CommandScope::Launcher
                && !is_reserved_launcher_command(&known.name))
                || (known.scope == CommandScope::Builtin && known.bridged);
            if replaceable {
                known.scope = CommandScope::Builtin;
                known.bridged = false;
                known.argument_hint = None;
                known.template = None;
                known.description_key = None;
                known.description = report.description.clone();
            } else if known.description.is_empty() && !report.description.is_empty() {
                known.description = report.description.clone();
            }
        } else {
            let idx = merged.len();
            index_by_name.insert(report.name.clone(), idx);
            merged.push(SlashCommand {
                name: report.name.clone(),
                description: report.description.clone(),
                scope: CommandScope::Builtin,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            });
        }
    }
    sort_commands_for_display(&mut merged);
    merged
}

/// Resolve the localized description for a slash command using the caller's
/// active UI language.
pub fn localized_command_description(command: &SlashCommand) -> String {
    if let Some(key) = command.description_key.as_deref() {
        return crate::i18n::translate(key);
    }
    command.description.clone()
}

/// Substitute `$ARGUMENTS` and `$1`–`$9` — the dialect Claude Code and Codex
/// share — plus Pi's `$@`, in a command template. A template that consumes
/// nothing gets the arguments appended instead, so plain prompt files still
/// take input.
pub fn expand_command_template(template: &str, args: &str) -> String {
    let positional = args.split_whitespace().collect::<Vec<_>>();
    let mut expanded = String::with_capacity(template.len() + args.len());
    let mut consumed_args = false;
    let mut rest = template;
    while let Some(index) = rest.find('$') {
        expanded.push_str(&rest[..index]);
        let after = &rest[index + 1..];
        if let Some(tail) = after.strip_prefix("ARGUMENTS") {
            expanded.push_str(args);
            consumed_args = true;
            rest = tail;
        } else if let Some(tail) = after.strip_prefix('@') {
            expanded.push_str(args);
            consumed_args = true;
            rest = tail;
        } else if let Some(digit) = after
            .chars()
            .next()
            .and_then(|character| character.to_digit(10))
            .filter(|digit| (1..=9).contains(digit))
        {
            if let Some(argument) = positional.get(digit as usize - 1) {
                expanded.push_str(argument);
            }
            consumed_args = true;
            rest = &after[1..];
        } else {
            expanded.push('$');
            rest = after;
        }
    }
    expanded.push_str(rest);
    if !consumed_args && !args.is_empty() {
        expanded.push_str("\n\n");
        expanded.push_str(args);
    }
    expanded
}

/// Resolve composer text into the exact prompt expected by the provider.
///
/// Template commands expand to their body. Skills keep a slash in the
/// composer and transcript, then resolve to each provider's native syntax at
/// the transport boundary.
pub fn resolved_submission(
    provider: ProviderKind,
    prompt: &str,
    commands: &[SlashCommand],
) -> Option<String> {
    let expanded = prompt.strip_prefix('/').and_then(|invocation| {
        let (name, args) = invocation
            .split_once(char::is_whitespace)
            .map_or((invocation, ""), |(name, args)| (name, args.trim()));
        let command = commands.iter().find(|command| command.name == name)?;
        let template = command.template.as_deref()?;
        Some(expand_command_template(template, args))
    });
    match expanded {
        Some(text) => Some(resolved_skill_submission(provider, &text, commands).unwrap_or(text)),
        None => resolved_skill_submission(provider, prompt, commands),
    }
}

/// Resolve only provider-native skill syntax, without expanding templates.
///
/// Matches `/skill-name` both at the beginning of the prompt and mid-prompt at
/// whitespace boundaries so inline skill tags work across providers.
pub fn resolved_skill_submission(
    provider: ProviderKind,
    prompt: &str,
    commands: &[SlashCommand],
) -> Option<String> {
    if !matches!(
        provider,
        ProviderKind::Codex | ProviderKind::Fx | ProviderKind::Pi | ProviderKind::OhMyPi
    ) {
        return None;
    }
    let mut out = String::with_capacity(prompt.len() + 8);
    let mut changed = false;
    let mut cursor = 0;
    while cursor < prompt.len() {
        let Some(ws_rel) = prompt[cursor..].find(|c: char| !c.is_whitespace()) else {
            out.push_str(&prompt[cursor..]);
            break;
        };
        let token_start = cursor + ws_rel;
        out.push_str(&prompt[cursor..token_start]);
        let token_end = prompt[token_start..]
            .find(char::is_whitespace)
            .map_or(prompt.len(), |idx| token_start + idx);
        let token = &prompt[token_start..token_end];
        if let Some(name) = token.strip_prefix('/')
            && !name.is_empty()
            && commands
                .iter()
                .any(|command| command.name == name && command.scope == CommandScope::Skill)
        {
            match provider {
                ProviderKind::Codex | ProviderKind::Fx => {
                    out.push('$');
                    out.push_str(name);
                }
                ProviderKind::Pi | ProviderKind::OhMyPi => {
                    out.push_str("/skill:");
                    out.push_str(name);
                }
                _ => unreachable!("non-native skill providers returned above"),
            }
            changed = true;
        } else {
            out.push_str(token);
        }
        cursor = token_end;
    }
    changed.then_some(out)
}
