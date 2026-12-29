//! Pure client-side composer matching over daemon-provided command/file lists.

use std::ops::Range;

pub use launcher_protocol::composer::{
    CommandScope, FILE_INDEX_CAP, FILTER_CAP, FileEntry, SlashCommand, Trigger, TriggerKind,
    detect_trigger, expand_command_template, is_mention_boundary_before,
    localized_command_description, merge_reported_commands, resolved_skill_submission,
    resolved_submission,
};
use launcher_protocol::model::{ProviderKind, ProviderModelOption};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Matcher, Utf32Str};

/// Build the slash-prefixed text shown for an autocomplete command.
pub fn command_composer_text(command: &SlashCommand) -> String {
    format!("/{}", command.name)
}

/// Whether the composer submitted Launcher's global terminal-session picker.
/// The command is reserved by daemon-side discovery, so it is intentionally
/// provider-neutral and never crosses into a provider transport.
pub fn is_resume_submission(prompt: &str) -> bool {
    prompt.trim() == "/resume"
}

/// Whether the submitted text resolves to a provider's native fast-mode command
/// (Codex, Amp, or Cursor), which Launcher bridges to the provider's service-tier
/// control. Checking the resolved entry preserves project/user command precedence
/// when one of them intentionally owns `/fast`.
pub fn is_fast_mode_toggle_submission(
    provider: ProviderKind,
    prompt: &str,
    commands: &[SlashCommand],
) -> bool {
    matches!(
        provider,
        ProviderKind::Codex | ProviderKind::Amp | ProviderKind::Cursor
    ) && prompt.trim() == "/fast"
        && commands.iter().any(|command| {
            command.name == "fast"
                && command.scope == CommandScope::Builtin
                && command.bridged
                && command.template.is_none()
        })
}

/// Resolve the next concrete service-tier ID for Codex's Fast toggle. Model
/// metadata may expose the Fast tier as `fast` or as `priority`; the display
/// label is the stable product vocabulary, while the ID is provider-owned.
pub fn toggled_fast_service_tier(
    current: Option<&str>,
    service_tiers: &[ProviderModelOption],
) -> Option<String> {
    let fast = service_tiers.iter().find(|tier| {
        matches!(tier.id.as_str(), "fast" | "priority") || tier.label.eq_ignore_ascii_case("fast")
    })?;
    Some(if current == Some(fast.id.as_str()) {
        "default".to_owned()
    } else {
        fast.id.clone()
    })
}

/// A `/goal` composer submission parsed into its intent.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GoalCommand {
    /// Bare `/goal` — show the current goal (and offer to create one).
    Show,
    Edit,
    Pause,
    Resume,
    Clear,
    /// `/goal <objective>` — start or replace the goal with this objective.
    Set(String),
}

/// Parse the submitted text as Codex's native `/goal` command, which Launcher
/// bridges to `thread/goal/*`. `None` when it is not one — wrong provider,
/// other text, or a project/user command that deliberately owns `/goal`
/// (resolution precedence stands).
pub fn parse_goal_submission(
    provider: ProviderKind,
    prompt: &str,
    commands: &[SlashCommand],
) -> Option<GoalCommand> {
    if provider != ProviderKind::Codex {
        return None;
    }
    let invocation = prompt.trim().strip_prefix('/')?;
    let (name, arguments) = invocation
        .split_once(char::is_whitespace)
        .map_or((invocation, ""), |(name, arguments)| {
            (name, arguments.trim())
        });
    if name != "goal" {
        return None;
    }
    let goal_is_codex_builtin = commands.iter().any(|command| {
        command.name == "goal"
            && command.scope == CommandScope::Builtin
            && command.bridged
            && command.template.is_none()
    });
    if !goal_is_codex_builtin {
        return None;
    }
    Some(match arguments {
        "" => GoalCommand::Show,
        "edit" => GoalCommand::Edit,
        "pause" => GoalCommand::Pause,
        "resume" => GoalCommand::Resume,
        "clear" => GoalCommand::Clear,
        objective => GoalCommand::Set(objective.to_owned()),
    })
}

/// Built-in Launcher workspace/session slash commands executed locally in the app.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LauncherSlashCommand {
    New,
    Clear,
    Model,
    Mode(Option<String>),
    Effort(Option<String>),
    Fork,
    Rename(String),
    Diff,
    Files,
    Terminal,
    Commit,
    Branch,
    Usage,
    Quota,
    Skills,
    Mcp,
    Settings,
}

/// Parse a composer submission into a Launcher-handled slash command (either a
/// `CommandScope::Launcher` workspace command or a `CommandScope::Builtin`
/// entry marked `bridged: true`).
///
/// Provider-native commands (`Builtin` with `bridged: false`), Project, User,
/// and Skill entries always take precedence and are never intercepted here.
///
/// When `from_autocomplete` is `true`, argument-taking commands (`mode`,
/// `effort`, `rename`, `name`) return `None` so accepting the popup
/// row inserts `/cmd ` into the composer instead of firing prematurely.
pub fn parse_launcher_slash_command(
    prompt: &str,
    commands: &[SlashCommand],
    from_autocomplete: bool,
) -> Option<LauncherSlashCommand> {
    let invocation = prompt.trim().strip_prefix('/')?;
    let (name, args) = invocation
        .split_once(char::is_whitespace)
        .map_or((invocation, ""), |(name, args)| (name, args.trim()));
    if name.is_empty() {
        return None;
    }
    let handled_locally = commands.iter().any(|command| {
        command.name == name
            && command.template.is_none()
            && (command.scope == CommandScope::Launcher
                || (command.scope == CommandScope::Builtin && command.bridged))
    });
    if !handled_locally {
        return None;
    }
    match name {
        "new" if args.is_empty() => Some(LauncherSlashCommand::New),
        "clear" if args.is_empty() => Some(LauncherSlashCommand::Clear),
        "model" if args.is_empty() => Some(LauncherSlashCommand::Model),
        "fork" if args.is_empty() => Some(LauncherSlashCommand::Fork),
        "diff" if args.is_empty() => Some(LauncherSlashCommand::Diff),
        "files" if args.is_empty() => Some(LauncherSlashCommand::Files),
        "terminal" if args.is_empty() => Some(LauncherSlashCommand::Terminal),
        "commit" if args.is_empty() => Some(LauncherSlashCommand::Commit),
        "branch" if args.is_empty() => Some(LauncherSlashCommand::Branch),
        "usage" if args.is_empty() => Some(LauncherSlashCommand::Usage),
        "quota" if args.is_empty() => Some(LauncherSlashCommand::Quota),
        "skills" if args.is_empty() => Some(LauncherSlashCommand::Skills),
        "mcp" if args.is_empty() => Some(LauncherSlashCommand::Mcp),
        "settings" if args.is_empty() => Some(LauncherSlashCommand::Settings),
        "mode" if !from_autocomplete => Some(LauncherSlashCommand::Mode(
            (!args.is_empty()).then(|| args.to_owned()),
        )),
        "effort" if !from_autocomplete => Some(LauncherSlashCommand::Effort(
            (!args.is_empty()).then(|| args.to_owned()),
        )),
        "rename" | "name" if !from_autocomplete => {
            Some(LauncherSlashCommand::Rename(args.to_owned()))
        }
        _ => None,
    }
}

pub fn matcher() -> Matcher {
    Matcher::new(nucleo_matcher::Config::DEFAULT.match_paths())
}

#[derive(Clone, Debug)]
pub struct Scored<T> {
    pub item: T,
    pub positions: Vec<u32>,
}

fn filter_scored(
    haystack: &[&str],
    query: &str,
    matcher: &mut Matcher,
    cap: usize,
) -> Vec<(usize, Vec<u32>)> {
    if query.trim().is_empty() {
        return (0..haystack.len().min(cap))
            .map(|index| (index, Vec::new()))
            .collect();
    }
    let pattern = Pattern::parse(query, CaseMatching::Ignore, Normalization::Smart);
    let mut buf = Vec::new();
    let mut scored = Vec::new();
    for (index, text) in haystack.iter().enumerate() {
        if let Some(score) = pattern.score(Utf32Str::new(text, &mut buf), matcher) {
            scored.push((score, index));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.truncate(cap);
    scored
        .into_iter()
        .map(|(_, index)| {
            let mut positions = Vec::new();
            pattern.indices(
                Utf32Str::new(haystack[index], &mut buf),
                matcher,
                &mut positions,
            );
            positions.sort_unstable();
            positions.dedup();
            (index, positions)
        })
        .collect()
}

pub fn filter_commands(
    commands: &[SlashCommand],
    query: &str,
    matcher: &mut Matcher,
) -> Vec<Scored<SlashCommand>> {
    let names = commands
        .iter()
        .map(|command| command.name.as_str())
        .collect::<Vec<_>>();
    filter_scored(&names, query, matcher, FILTER_CAP)
        .into_iter()
        .map(|(index, positions)| Scored {
            item: commands[index].clone(),
            positions,
        })
        .collect()
}

pub fn filter_files(
    files: &[FileEntry],
    query: &str,
    matcher: &mut Matcher,
) -> Vec<Scored<FileEntry>> {
    let paths = files
        .iter()
        .map(|file| file.path.as_str())
        .collect::<Vec<_>>();
    filter_scored(&paths, query, matcher, FILTER_CAP)
        .into_iter()
        .map(|(index, positions)| Scored {
            item: files[index].clone(),
            positions,
        })
        .collect()
}

pub fn highlight_byte_ranges(
    text: &str,
    positions: &[u32],
    char_offset: usize,
) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = Vec::new();
    for (char_index, (byte_index, character)) in (char_offset..).zip(text.char_indices()) {
        if positions.binary_search(&(char_index as u32)).is_ok() {
            let byte_end = byte_index + character.len_utf8();
            match ranges.last_mut() {
                Some(last) if last.end == byte_index => last.end = byte_end,
                _ => ranges.push(byte_index..byte_end),
            }
        }
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_protocol::model::ReportedCommand;

    #[test]
    fn merged_command_picker_puts_builtins_first_and_skills_last() {
        let discovered = vec![
            command("deploy", CommandScope::Skill),
            command("format", CommandScope::User),
            command("lint", CommandScope::Project),
            command("review", CommandScope::Builtin),
            command("resume", CommandScope::Launcher),
        ];
        let reported = vec![ReportedCommand {
            name: "compact".into(),
            description: "Free up context".into(),
        }];

        let merged = merge_reported_commands(&discovered, &reported);
        assert_eq!(
            merged
                .iter()
                .map(|command| (command.scope, command.name.as_str()))
                .collect::<Vec<_>>(),
            [
                (CommandScope::Builtin, "compact"),
                (CommandScope::Launcher, "resume"),
                (CommandScope::Builtin, "review"),
                (CommandScope::Project, "lint"),
                (CommandScope::User, "format"),
                (CommandScope::Skill, "deploy"),
            ]
        );
    }

    #[test]
    fn fast_toggle_is_codex_only_and_respects_command_overrides() {
        let builtin = bridged_command("fast");
        assert!(is_fast_mode_toggle_submission(
            ProviderKind::Codex,
            "/fast ",
            std::slice::from_ref(&builtin),
        ));
        assert!(!is_fast_mode_toggle_submission(
            ProviderKind::Claude,
            "/fast",
            std::slice::from_ref(&builtin),
        ));
        assert!(!is_fast_mode_toggle_submission(
            ProviderKind::Codex,
            "/fast now",
            std::slice::from_ref(&builtin),
        ));
        assert!(!is_fast_mode_toggle_submission(
            ProviderKind::Codex,
            "/fast",
            &[command("fast", CommandScope::Project)],
        ));
        // Native non-bridged `/fast` passes through to the provider instead of toggling locally.
        assert!(!is_fast_mode_toggle_submission(
            ProviderKind::Cursor,
            "/fast",
            &[command("fast", CommandScope::Builtin)],
        ));
    }

    #[test]
    fn resume_is_an_exact_provider_neutral_local_command() {
        assert!(is_resume_submission("/resume"));
        assert!(is_resume_submission("  /resume  "));
        assert!(!is_resume_submission("/resume latest"));
        assert!(!is_resume_submission("please /resume"));
    }

    #[test]
    fn fast_toggle_uses_the_models_concrete_service_tier_id() {
        let tiers = [ProviderModelOption::new("priority", "Fast")];
        assert_eq!(
            toggled_fast_service_tier(Some("default"), &tiers).as_deref(),
            Some("priority")
        );
        assert_eq!(
            toggled_fast_service_tier(Some("priority"), &tiers).as_deref(),
            Some("default")
        );
        assert_eq!(toggled_fast_service_tier(None, &[]), None);
    }

    #[test]
    fn codex_skill_completion_keeps_slash_in_the_composer() {
        let skill = command("mattpocock-skills:to-spec", CommandScope::Skill);
        assert_eq!(command_composer_text(&skill), "/mattpocock-skills:to-spec");
        assert_eq!(
            command_composer_text(&command("fast", CommandScope::Builtin)),
            "/fast"
        );
    }

    #[test]
    fn codex_skill_submission_uses_the_catalog_invocation() {
        let skill = command("mattpocock-skills:to-spec", CommandScope::Skill);
        assert_eq!(
            resolved_submission(
                ProviderKind::Codex,
                "/mattpocock-skills:to-spec carefully",
                std::slice::from_ref(&skill)
            )
            .as_deref(),
            Some("$mattpocock-skills:to-spec carefully")
        );
        assert_eq!(
            resolved_submission(
                ProviderKind::Codex,
                "please run /mattpocock-skills:to-spec on this",
                std::slice::from_ref(&skill)
            )
            .as_deref(),
            Some("please run $mattpocock-skills:to-spec on this")
        );
        let mut template_cmd = command("review", CommandScope::Project);
        template_cmd.template = Some("Review carefully: $ARGUMENTS".into());
        assert_eq!(
            resolved_submission(
                ProviderKind::Codex,
                "/review with /mattpocock-skills:to-spec",
                &[template_cmd, skill.clone()]
            )
            .as_deref(),
            Some("Review carefully: with $mattpocock-skills:to-spec")
        );
        assert_eq!(
            resolved_submission(
                ProviderKind::Claude,
                "/mattpocock-skills:to-spec carefully",
                std::slice::from_ref(&skill)
            ),
            None
        );
    }

    #[test]
    fn fx_skill_submission_uses_the_catalog_invocation() {
        let skill = command("deploy", CommandScope::Skill);
        assert_eq!(
            resolved_submission(
                ProviderKind::Fx,
                "/deploy production",
                std::slice::from_ref(&skill)
            )
            .as_deref(),
            Some("$deploy production")
        );
    }

    #[test]
    fn pi_skill_submission_uses_the_skill_command() {
        for provider in [ProviderKind::Pi, ProviderKind::OhMyPi] {
            for name in ["to-spec", "to-tickets"] {
                let skill = command(name, CommandScope::Skill);
                let expected = format!("/skill:{name} carefully");
                assert_eq!(
                    resolved_skill_submission(provider, &format!("/{name} carefully"), &[skill])
                        .as_deref(),
                    Some(expected.as_str())
                );
            }
        }
    }

    fn command(name: &str, scope: CommandScope) -> SlashCommand {
        SlashCommand {
            name: name.into(),
            description: String::new(),
            scope,
            argument_hint: None,
            template: None,
            bridged: false,
            description_key: None,
        }
    }

    fn bridged_command(name: &str) -> SlashCommand {
        SlashCommand {
            name: name.into(),
            description: String::new(),
            scope: CommandScope::Builtin,
            argument_hint: None,
            template: None,
            bridged: true,
            description_key: None,
        }
    }

    #[test]
    fn goal_submissions_parse_into_their_intent() {
        let builtin = bridged_command("goal");
        let commands = std::slice::from_ref(&builtin);
        let parse = |prompt: &str| parse_goal_submission(ProviderKind::Codex, prompt, commands);

        assert_eq!(parse("/goal"), Some(GoalCommand::Show));
        assert_eq!(parse("/goal "), Some(GoalCommand::Show));
        assert_eq!(parse("/goal edit"), Some(GoalCommand::Edit));
        assert_eq!(parse("/goal pause"), Some(GoalCommand::Pause));
        assert_eq!(parse("/goal resume"), Some(GoalCommand::Resume));
        assert_eq!(parse("/goal clear"), Some(GoalCommand::Clear));
        assert_eq!(
            parse("/goal improve benchmark coverage"),
            Some(GoalCommand::Set("improve benchmark coverage".into()))
        );
        assert_eq!(parse("/goals"), None);
        assert_eq!(parse("ship /goal"), None);
    }

    #[test]
    fn goal_command_is_codex_only_and_respects_overrides() {
        let builtin = bridged_command("goal");
        assert_eq!(
            parse_goal_submission(
                ProviderKind::Claude,
                "/goal",
                std::slice::from_ref(&builtin)
            ),
            None
        );
        // A project command deliberately owning /goal wins the collision.
        let mut project = command("goal", CommandScope::Project);
        project.template = Some("do project things".into());
        assert_eq!(
            parse_goal_submission(ProviderKind::Codex, "/goal", std::slice::from_ref(&project)),
            None
        );
    }

    #[test]
    fn fast_toggle_also_works_for_amp_and_cursor() {
        let builtin = bridged_command("fast");
        for provider in [ProviderKind::Amp, ProviderKind::Cursor] {
            assert!(is_fast_mode_toggle_submission(
                provider,
                "/fast",
                std::slice::from_ref(&builtin),
            ));
        }
    }

    #[test]
    fn launcher_slash_commands_parse_and_respect_overrides_and_autocomplete() {
        let commands = vec![
            bridged_command("new"),
            command("clear", CommandScope::Builtin),
            bridged_command("mode"),
            bridged_command("effort"),
            bridged_command("rename"),
            bridged_command("name"),
            bridged_command("diff"),
            bridged_command("mcp"),
            command("files", CommandScope::Launcher),
        ];

        // Zero-arg commands execute both on autocomplete and explicit submit.
        assert_eq!(
            parse_launcher_slash_command("/new ", &commands, true),
            Some(LauncherSlashCommand::New)
        );
        assert_eq!(
            parse_launcher_slash_command("/diff", &commands, false),
            Some(LauncherSlashCommand::Diff)
        );
        assert_eq!(
            parse_launcher_slash_command("/files", &commands, true),
            Some(LauncherSlashCommand::Files)
        );
        assert_eq!(
            parse_launcher_slash_command("/new extra", &commands, false),
            None
        );

        // Provider-native Builtin `/clear` (bridged == false) is not intercepted.
        assert_eq!(
            parse_launcher_slash_command("/clear", &commands, false),
            None
        );

        // Argument-taking commands wait for submit instead of firing on autocomplete.
        assert_eq!(
            parse_launcher_slash_command("/mode ", &commands, true),
            None
        );
        assert_eq!(
            parse_launcher_slash_command("/mode", &commands, false),
            Some(LauncherSlashCommand::Mode(None))
        );
        assert_eq!(
            parse_launcher_slash_command("/mode auto", &commands, false),
            Some(LauncherSlashCommand::Mode(Some("auto".into())))
        );
        assert_eq!(
            parse_launcher_slash_command("/effort high", &commands, false),
            Some(LauncherSlashCommand::Effort(Some("high".into())))
        );
        assert_eq!(
            parse_launcher_slash_command("/rename Fix auth bug", &commands, false),
            Some(LauncherSlashCommand::Rename("Fix auth bug".into()))
        );
        assert_eq!(
            parse_launcher_slash_command("/name Pi session", &commands, false),
            Some(LauncherSlashCommand::Rename("Pi session".into()))
        );
    }

    #[test]
    fn reported_live_commands_upgrade_non_reserved_launcher_fallbacks() {
        let mut clear = bridged_command("clear");
        clear.argument_hint = Some("[stale]".into());
        clear.description = "Stale bridged copy".into();
        clear.description_key = Some("commands.clear_description".into());
        let discovered = vec![
            command("resume", CommandScope::Launcher),
            command("model", CommandScope::Launcher),
            clear,
        ];
        let reported = vec![
            ReportedCommand {
                name: "resume".into(),
                description: "Provider resume".into(),
            },
            ReportedCommand {
                name: "model".into(),
                description: "Provider model".into(),
            },
            ReportedCommand {
                name: "clear".into(),
                description: "Provider clear".into(),
            },
        ];

        let merged = merge_reported_commands(&discovered, &reported);
        let find = |name: &str| merged.iter().find(|c| c.name == name).unwrap();
        assert_eq!(find("resume").scope, CommandScope::Launcher);
        assert_eq!(find("model").scope, CommandScope::Launcher);
        assert_eq!(find("clear").scope, CommandScope::Builtin);
        assert!(!find("clear").bridged);
        assert_eq!(find("clear").description, "Provider clear");
        assert_eq!(find("clear").argument_hint, None);
        assert_eq!(find("clear").description_key, None);
    }

    #[test]
    fn localized_description_uses_description_key_regardless_of_daemon_locale() {
        let mut cmd = command("compact", CommandScope::Builtin);
        cmd.description = "压缩对话历史以释放上下文".into();
        cmd.description_key = Some("commands.compact_description".into());
        assert_eq!(
            localized_command_description(&cmd),
            launcher_protocol::i18n::translate("commands.compact_description")
        );
    }

    #[test]
    fn file_filter_ranks_and_caps_matches() {
        let files = vec![
            FileEntry {
                path: "src/".into(),
                is_dir: true,
            },
            FileEntry {
                path: "src/app.rs".into(),
                is_dir: false,
            },
            FileEntry {
                path: "docs/appendix.md".into(),
                is_dir: false,
            },
            FileEntry {
                path: "README.md".into(),
                is_dir: false,
            },
        ];
        let mut matcher = matcher();
        let matched = filter_files(&files, "app", &mut matcher);
        let app = matched
            .iter()
            .find(|scored| scored.item.path == "src/app.rs")
            .expect("src/app.rs must match");
        assert_eq!(app.positions, vec![4, 5, 6]);
        assert!(matched.iter().all(|scored| scored.item.path != "README.md"));

        let all = filter_files(&files, "", &mut matcher);
        assert_eq!(all[0].item.path, "src/");
        assert!(all[0].positions.is_empty());
        assert_eq!(all.len(), 4);
    }

    #[test]
    fn command_filter_matches_names() {
        let commands = vec![SlashCommand {
            name: "security-review".into(),
            description: "Review security".into(),
            scope: CommandScope::Builtin,
            argument_hint: None,
            template: None,
            bridged: false,
            description_key: None,
        }];
        let mut matcher = matcher();
        let matched = filter_commands(&commands, "sec", &mut matcher);
        assert_eq!(matched[0].item.name, "security-review");
        assert_eq!(matched[0].positions, vec![0, 1, 2]);
        assert_eq!(
            filter_commands(&commands, "", &mut matcher).len(),
            commands.len()
        );
    }

    #[test]
    fn highlight_ranges_merge_and_respect_segment_offsets() {
        let positions = vec![4, 5, 6, 8];
        assert_eq!(
            highlight_byte_ranges("app.rs", &positions, 4),
            vec![0..3, 4..5]
        );
        assert_eq!(
            highlight_byte_ranges("src", &positions, 0),
            Vec::<Range<usize>>::new()
        );
        assert_eq!(highlight_byte_ranges("é.rs", &[0, 1], 0), vec![0..3]);
    }
}
