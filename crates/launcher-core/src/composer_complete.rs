//! Process-neutral composer autocompletion and daemon-side discovery.
//!
//! Everything here is plain data work — trigger parsing over the composer's
//! text, provider-owned command discovery, fuzzy filtering — so the popup
//! itself can stay a pure view. Discovery walks directories and starts agent
//! CLIs, which means it runs on the background executor only; the render path
//! reads the cached results and nothing else.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use crate::model::ProviderKind;
pub use launcher_protocol::composer::{
    CommandScope, FILE_INDEX_CAP, FILTER_CAP, FileEntry, SlashCommand, Trigger, TriggerKind,
    dedup_commands_by_precedence, detect_trigger, expand_command_template,
    is_reserved_launcher_command, merge_reported_commands, resolved_skill_submission,
    resolved_submission, sort_commands_for_display,
};

const COMMAND_SCAN_CAP: usize = 500;
const COMMAND_FILE_MAX_BYTES: u64 = 64 * 1024;
const WALK_MAX_DEPTH: usize = 8;

// ── Slash commands ─────────────────────────────────────────────────────────

/// Discover the slash commands available to `provider` inside `project_root`.
///
/// Filesystem and subprocess work throughout — background executor only. The
/// installed CLI is authoritative for providers that expose a safe,
/// sessionless catalog:
///
/// - Claude Code's SDK initialization control request reports built-ins,
///   plugins, commands, skills, descriptions, and argument hints.
/// - Codex app-server's `experimentalFeature/list` and `skills/list`, Amp's
///   `skill list --json`, OpenCode's HTTP command catalogues, and Pi/Oh My
///   Pi's RPC registries report the commands their non-TUI transports can
///   actually invoke.
/// - Cursor, Fx, Grok, Kimi Code, and Harness expose commands only after a real
///   session exists, so their drivers merge the live registry instead of this
///   function creating disposable provider sessions.
///
/// Filesystem discovery remains as graceful fallback metadata for configured
/// commands and skills when a CLI is missing or an older version cannot report
/// them. Sources follow each provider's conventions:
///
/// - Claude Code: `.claude/commands` and `.claude/skills` in the project and
///   the config dir (`$CLAUDE_CONFIG_DIR`, default `~/.claude`).
/// - Codex: `~/.codex/prompts`, expanded by Launcher at submit.
/// - OpenCode: `.opencode/command(s)` and `~/.config/opencode/command(s)`,
///   resolved by the server's native command endpoint.
/// - Cursor: `.cursor/commands` in the project and home, expanded by Launcher.
/// - Pi: prompt templates in `.pi/prompts` and `~/.pi/agent/prompts`,
///   expanded by Launcher, plus skills in `.pi/skills` and `~/.pi/agent/skills`.
/// - Oh My Pi: the same layout under its own root — commands in
///   `.omp/commands` and `~/.omp/agent/commands`, skills in `.omp/skills`
///   and `~/.omp/agent/skills`.
/// - Amp registers commands through TypeScript plugins and Grok publishes no
///   file convention, so neither has a native command scan; Amp's skills in
///   `~/.config/agents/skills` are listed.
///
/// Skills — `SKILL.md` directories in each ecosystem's locations and the
/// cross-tool `.agents/skills` / `~/.agents/skills` — are listed for every
/// provider and always sent raw using its native invocation. Codex plugin
/// skills retain the qualified `plugin:skill` catalog key so the client can
/// translate its composer slash to `$plugin:skill` at the transport boundary.
/// Pi and Oh My Pi skills retain their short name and resolve to
/// `/skill:name` there.
///
/// On top of provider sources, every provider reads Launcher's user-defined layer
/// (`.launcher/commands` and `~/.config/launcher/commands`).
pub fn discover_slash_commands(
    provider: ProviderKind,
    project_root: &Path,
    binary_override: Option<&str>,
) -> Vec<SlashCommand> {
    discover_slash_commands_with_options(provider, Some(project_root), binary_override, true)
}

/// Discover slash commands for `provider` when `project_root` may be absent
/// (for example in Settings -> Provider inspection). When `include_fs_skills`
/// is `false`, filesystem skill scans are skipped so callers that inspect
/// skill directories separately do not walk disk twice.
pub(crate) fn discover_slash_commands_with_options(
    provider: ProviderKind,
    project_root: Option<&Path>,
    binary_override: Option<&str>,
    include_fs_skills: bool,
) -> Vec<SlashCommand> {
    let probe_cwd = project_root
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .unwrap_or_else(std::env::temp_dir);
    let cli_commands = match binary_override {
        Some(binary) => crate::command_env::resolve_binary_override(binary),
        None => crate::command_env::find_executable(provider.command()),
    }
    .as_deref()
    .and_then(|binary| crate::slash_command_catalog::discover(provider, binary, &probe_cwd))
    .unwrap_or_default();
    assemble_slash_commands_with_options(provider, project_root, cli_commands, include_fs_skills)
}

#[cfg(test)]
fn assemble_slash_commands(
    provider: ProviderKind,
    project_root: &Path,
    cli_commands: Vec<SlashCommand>,
) -> Vec<SlashCommand> {
    assemble_slash_commands_with_options(provider, Some(project_root), cli_commands, true)
}

fn assemble_slash_commands_with_options(
    provider: ProviderKind,
    project_root: Option<&Path>,
    cli_commands: Vec<SlashCommand>,
    include_fs_skills: bool,
) -> Vec<SlashCommand> {
    let home = dirs::home_dir();
    let claude_config_dir = crate::provider_inspect::claude_config_dir_opt(home.as_deref());
    let codex_home = crate::provider_inspect::codex_home_opt(home.as_deref());
    let pi_agent_dir = crate::provider_inspect::pi_agent_dir_opt(home.as_deref());
    let fx_home = crate::provider_inspect::fx_home_opt(home.as_deref());
    let mut commands = Vec::new();
    let mut plugin_cache: HashMap<PathBuf, Option<String>> = HashMap::new();
    let scan_skills = |root: &Path,
                       commands: &mut Vec<SlashCommand>,
                       plugin_cache: &mut HashMap<PathBuf, Option<String>>| {
        if include_fs_skills {
            scan_skill_files(provider, root, commands, plugin_cache);
        }
    };
    match provider {
        ProviderKind::Claude => {
            if let Some(project_root) = project_root {
                scan_command_files(
                    &project_root.join(".claude/commands"),
                    CommandScope::Project,
                    false,
                    &mut commands,
                );
                scan_skills(
                    &project_root.join(".claude/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
            }
            if let Some(config_dir) = claude_config_dir.as_deref() {
                scan_command_files(
                    &config_dir.join("commands"),
                    CommandScope::User,
                    false,
                    &mut commands,
                );
                scan_skills(&config_dir.join("skills"), &mut commands, &mut plugin_cache);
            }
        }
        ProviderKind::Codex => {
            if let Some(project_root) = project_root {
                scan_skills(
                    &project_root.join(".codex/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
            }
            if let Some(codex_home) = codex_home.as_deref() {
                scan_command_files(
                    &codex_home.join("prompts"),
                    CommandScope::User,
                    true,
                    &mut commands,
                );
                scan_skills(&codex_home.join("skills"), &mut commands, &mut plugin_cache);
            }
        }
        ProviderKind::OpenCode => {
            if let Some(project_root) = project_root {
                // OpenCode reads both spellings of its command directory.
                for directory in [".opencode/command", ".opencode/commands"] {
                    scan_command_files(
                        &project_root.join(directory),
                        CommandScope::Project,
                        false,
                        &mut commands,
                    );
                }
                scan_skills(
                    &project_root.join(".opencode/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
                // OpenCode also loads Claude-compatible skill trees.
                scan_skills(
                    &project_root.join(".claude/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
            }
            if let Some(home) = home.as_deref() {
                for directory in [".config/opencode/command", ".config/opencode/commands"] {
                    scan_command_files(
                        &home.join(directory),
                        CommandScope::User,
                        false,
                        &mut commands,
                    );
                }
                scan_skills(
                    &home.join(".config/opencode/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
                scan_skills(
                    &home.join(".claude/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
            }
        }
        ProviderKind::Cursor => {
            if let Some(project_root) = project_root {
                scan_command_files(
                    &project_root.join(".cursor/commands"),
                    CommandScope::Project,
                    true,
                    &mut commands,
                );
                scan_skills(
                    &project_root.join(".cursor/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
            }
            if let Some(home) = home.as_deref() {
                scan_command_files(
                    &home.join(".cursor/commands"),
                    CommandScope::User,
                    true,
                    &mut commands,
                );
                scan_skills(
                    &home.join(".cursor/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
                scan_skills(
                    &home.join(".cursor/skills-cursor"),
                    &mut commands,
                    &mut plugin_cache,
                );
            }
        }
        ProviderKind::Fx => {
            // Fx discovers plain `skills/` plus compatibility roots from the
            // workspace, and keeps managed installs under ~/.fx/skills.
            if let Some(project_root) = project_root {
                for suffix in [
                    "skills",
                    ".opencode/skills",
                    ".codex/skills",
                    ".claude/skills",
                    ".claw/skills",
                ] {
                    scan_skills(&project_root.join(suffix), &mut commands, &mut plugin_cache);
                }
            }
            if let Some(fx_home) = fx_home.as_deref() {
                scan_skills(&fx_home.join("skills"), &mut commands, &mut plugin_cache);
            }
            if let Some(home) = home.as_deref() {
                scan_skills(
                    &home.join(".config/opencode/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
                scan_skills(
                    &home.join(".codex/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
                scan_skills(
                    &home.join(".claude/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
                scan_skills(&home.join(".claw/skills"), &mut commands, &mut plugin_cache);
            }
        }
        ProviderKind::Pi => {
            if let Some(project_root) = project_root {
                scan_command_files(
                    &project_root.join(".pi/prompts"),
                    CommandScope::Project,
                    true,
                    &mut commands,
                );
                scan_skills(
                    &project_root.join(".pi/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
            }
            if let Some(pi_dir) = pi_agent_dir.as_deref() {
                scan_command_files(
                    &pi_dir.join("prompts"),
                    CommandScope::User,
                    true,
                    &mut commands,
                );
                scan_skills(&pi_dir.join("skills"), &mut commands, &mut plugin_cache);
            }
        }
        ProviderKind::OhMyPi => {
            if let Some(project_root) = project_root {
                scan_command_files(
                    &project_root.join(".omp/commands"),
                    CommandScope::Project,
                    true,
                    &mut commands,
                );
                scan_skills(
                    &project_root.join(".omp/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
            }
            if let Some(home) = home.as_deref() {
                scan_command_files(
                    &home.join(".omp/agent/commands"),
                    CommandScope::User,
                    true,
                    &mut commands,
                );
                scan_skills(
                    &home.join(".omp/agent/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
            }
        }
        ProviderKind::Amp => {
            if let Some(home) = home.as_deref() {
                scan_skills(
                    &home.join(".config/agents/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
            }
        }
        ProviderKind::Antigravity => {
            if let Some(project_root) = project_root {
                scan_skills(
                    &project_root.join(".agent/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
            }
            if let Some(home) = home.as_deref() {
                scan_skills(
                    &home.join(".gemini/config/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
                scan_skills(
                    &home.join(".gemini/antigravity/builtin/skills"),
                    &mut commands,
                    &mut plugin_cache,
                );
            }
        }
        ProviderKind::Kimi => {
            if let Some(kimi_home) = crate::kimi_session::session_home() {
                scan_skills(&kimi_home.join("skills"), &mut commands, &mut plugin_cache);
            }
        }
        ProviderKind::Grok => {
            if let Some(home) = home.as_deref() {
                scan_skills(&home.join(".grok/skills"), &mut commands, &mut plugin_cache);
            }
        }
        // Harness commands are session-scoped and reported live by the Host.
        ProviderKind::DeepSeek => {}
    }
    // The cross-tool skill standard, read by Amp and OpenCode among others;
    // Launcher lists it for every provider.
    if let Some(project_root) = project_root {
        scan_skills(
            &project_root.join(".agents/skills"),
            &mut commands,
            &mut plugin_cache,
        );
        scan_command_files(
            &project_root.join(".launcher/commands"),
            CommandScope::Project,
            true,
            &mut commands,
        );
    }
    if let Some(home) = home.as_deref() {
        scan_skills(
            &home.join(".agents/skills"),
            &mut commands,
            &mut plugin_cache,
        );
        scan_command_files(
            &home.join(".config/launcher/commands"),
            CommandScope::User,
            true,
            &mut commands,
        );
    }
    commands.extend(cli_commands);
    // Provider-native capabilities bridged by Launcher (e.g. mode, effort,
    // fork, rename, diff, mcp, skills) join as `Builtin (bridged: true)`
    // so they appear under the native `built-in` scope while automatically
    // yielding to any provider-native CLI command (`bridged: false`) or
    // Project/User/Skill command with the same name.
    commands.extend(provider_bridged_builtin_commands(provider));
    // Pure Launcher desktop workspace commands remain in `CommandScope::Launcher`.
    commands.extend(launcher_workspace_commands());
    dedup_commands_by_precedence(&mut commands);
    // `/resume` and `/model` belong to Launcher's GUI pickers rather than any
    // headless provider transport. Reserve them after dedup so every composer
    // exposes the same pickers reliably.
    commands.retain(|command| !is_reserved_launcher_command(&command.name));
    commands.push(launcher_cmd("resume", "commands.resume_description", None));
    commands.push(launcher_cmd("model", "commands.model_description", None));
    sort_commands_for_display(&mut commands);
    commands
}

fn provider_bridged_builtin_commands(provider: ProviderKind) -> Vec<SlashCommand> {
    let mut list = vec![
        bridged_builtin_cmd("new", "commands.new_description", None),
        bridged_builtin_cmd("clear", "commands.clear_description", None),
        bridged_builtin_cmd(
            "mode",
            "commands.mode_description",
            Some("[ask|edits|auto|full]"),
        ),
        bridged_builtin_cmd(
            "effort",
            "commands.effort_description",
            Some("[low|medium|high|xhigh|max]"),
        ),
        bridged_builtin_cmd("rename", "commands.rename_description", Some("<title>")),
        bridged_builtin_cmd("diff", "commands.diff_description", None),
        bridged_builtin_cmd("skills", "commands.skills_description", None),
        bridged_builtin_cmd("quota", "commands.quota_description", None),
    ];
    if provider == ProviderKind::Pi {
        list.push(bridged_builtin_cmd(
            "name",
            "commands.rename_description",
            Some("<title>"),
        ));
    }
    if provider.supports_usage_history() {
        list.push(bridged_builtin_cmd(
            "usage",
            "commands.usage_description",
            None,
        ));
    }
    if matches!(provider, ProviderKind::Amp | ProviderKind::Cursor) {
        list.push(bridged_builtin_cmd(
            "fast",
            "commands.fast_description",
            None,
        ));
    }
    if provider.supports_conversation_fork() {
        list.push(bridged_builtin_cmd(
            "fork",
            "commands.fork_description",
            None,
        ));
    }
    if provider.supports_mcp() {
        list.push(bridged_builtin_cmd("mcp", "commands.mcp_description", None));
    }
    list
}

fn launcher_workspace_commands() -> Vec<SlashCommand> {
    vec![
        launcher_cmd("files", "commands.files_description", None),
        launcher_cmd("terminal", "commands.terminal_description", None),
        launcher_cmd("commit", "commands.commit_description", None),
        launcher_cmd("branch", "commands.branch_description", None),
        launcher_cmd("settings", "commands.settings_description", None),
    ]
}

fn bridged_builtin_cmd(name: &str, desc_key: &str, argument_hint: Option<&str>) -> SlashCommand {
    SlashCommand {
        name: name.to_owned(),
        description: crate::i18n::translate(desc_key),
        scope: CommandScope::Builtin,
        argument_hint: argument_hint.map(str::to_owned),
        template: None,
        bridged: true,
        description_key: Some(desc_key.to_owned()),
    }
}

fn launcher_cmd(name: &str, desc_key: &str, argument_hint: Option<&str>) -> SlashCommand {
    SlashCommand {
        name: name.to_owned(),
        description: crate::i18n::translate(desc_key),
        scope: CommandScope::Launcher,
        argument_hint: argument_hint.map(str::to_owned),
        template: None,
        bridged: false,
        description_key: Some(desc_key.to_owned()),
    }
}

/// Collect `*.md` command files under `root`, one command per file, with
/// subdirectories namespacing the name (`a/b.md` → `a:b`).
fn scan_command_files(
    root: &Path,
    scope: CommandScope,
    expand: bool,
    commands: &mut Vec<SlashCommand>,
) {
    let mut stack = vec![(root.to_path_buf(), Vec::<String>::new())];
    while let Some((dir, namespace)) = stack.pop() {
        if namespace.len() > 3 || commands.len() >= COMMAND_SCAN_CAP {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if commands.len() >= COMMAND_SCAN_CAP {
                return;
            }
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            // `Path::is_dir` and `fs::metadata` follow symlinks, which
            // `DirEntry::file_type` does not — command and skill trees are
            // routinely symlinked out of dotfile repos.
            if path.is_dir() {
                let mut namespace = namespace.clone();
                namespace.push(name.to_owned());
                stack.push((path, namespace));
                continue;
            }
            let Some(stem) = name.strip_suffix(".md") else {
                continue;
            };
            if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > COMMAND_FILE_MAX_BYTES) {
                continue;
            }
            let Ok(contents) = std::fs::read_to_string(&path) else {
                continue;
            };
            let front = parse_frontmatter(&contents);
            let name = namespace
                .iter()
                .map(String::as_str)
                .chain([stem])
                .collect::<Vec<_>>()
                .join(":");
            commands.push(SlashCommand {
                name,
                description: front
                    .description
                    .unwrap_or_else(|| first_line_summary(front.body)),
                scope,
                argument_hint: front.argument_hint,
                template: expand.then(|| front.body.trim().to_owned()),
                bridged: false,
                description_key: None,
            });
        }
    }
}

/// Collect skills — one directory per skill with a `SKILL.md` — as provider
/// commands. Always passthrough: the provider-native invocation goes through
/// verbatim, and its own skill machinery resolves it.
fn scan_skill_files(
    provider: ProviderKind,
    root: &Path,
    commands: &mut Vec<SlashCommand>,
    plugin_cache: &mut HashMap<PathBuf, Option<String>>,
) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if commands.len() >= COMMAND_SCAN_CAP {
            return;
        }
        // Follows symlinks — skills are routinely linked into place.
        if !entry.path().is_dir() {
            continue;
        }
        let Some(dir_name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if dir_name.starts_with('.') {
            continue;
        }
        let skill_path = entry.path().join("SKILL.md");
        if std::fs::metadata(&skill_path)
            .is_ok_and(|meta| !meta.is_file() || meta.len() > COMMAND_FILE_MAX_BYTES)
        {
            continue;
        }
        let Ok(contents) = std::fs::read_to_string(&skill_path) else {
            continue;
        };
        let front = parse_frontmatter(&contents);
        let short_name = front.name.unwrap_or(dir_name);
        let plugin_name = (provider == ProviderKind::Codex)
            .then(|| codex_plugin_name_cached(&entry.path(), plugin_cache))
            .flatten();
        let name = match plugin_name.as_deref() {
            Some(plugin_name) if !short_name.contains(':') => {
                format!("{plugin_name}:{short_name}")
            }
            _ => short_name,
        };
        commands.push(SlashCommand {
            name,
            description: front.description.unwrap_or_default(),
            scope: CommandScope::Skill,
            argument_hint: None,
            template: None,
            bridged: false,
            description_key: None,
        });
    }
}

/// Resolve Codex's plugin namespace from the nearest plugin manifest above a
/// skill's canonical directory, memoized by canonical parent directory so
/// scanning dozens of skills in the same tree does not re-read manifests.
pub(crate) fn codex_plugin_name_cached(
    skill_dir: &Path,
    cache: &mut HashMap<PathBuf, Option<String>>,
) -> Option<String> {
    let canonical = std::fs::canonicalize(skill_dir).ok()?;
    let cache_key = canonical
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| canonical.clone());
    if let Some(cached) = cache.get(&cache_key) {
        return cached.clone();
    }
    let resolved = codex_plugin_name_uncached(&canonical);
    cache.insert(cache_key, resolved.clone());
    resolved
}

fn codex_plugin_name_uncached(canonical: &Path) -> Option<String> {
    for ancestor in canonical.ancestors().take(WALK_MAX_DEPTH + 1) {
        for relative_manifest in [".codex-plugin/plugin.json", ".claude-plugin/plugin.json"] {
            let Ok(contents) = std::fs::read_to_string(ancestor.join(relative_manifest)) else {
                continue;
            };
            let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&contents) else {
                continue;
            };
            let Some(name) = manifest.get("name").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let name = name.trim();
            if !name.is_empty() {
                return Some(name.to_owned());
            }
        }
    }
    None
}

struct Frontmatter<'a> {
    name: Option<String>,
    description: Option<String>,
    argument_hint: Option<String>,
    body: &'a str,
}

/// Pull the few keys the picker shows out of a leading YAML block. The shared
/// frontmatter reader understands simple scalar values and block strings, and
/// skips unsupported lines so an extra key never costs the command its listing.
fn parse_frontmatter(contents: &str) -> Frontmatter<'_> {
    let mut front = Frontmatter {
        name: None,
        description: None,
        argument_hint: None,
        body: contents,
    };
    front.body = crate::frontmatter::parse_frontmatter_fields(contents, |key, value| match key {
        "name" => front.name = Some(value),
        "description" => front.description = Some(value),
        "argument-hint" => front.argument_hint = Some(value),
        _ => {}
    });
    front
}

/// A command file with no description still deserves a one-line gloss: its
/// opening prose, clipped to a row's worth.
fn first_line_summary(body: &str) -> String {
    let line = body
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or_default();
    let mut summary = String::with_capacity(line.len().min(100));
    for (count, character) in line.chars().enumerate() {
        if count >= 100 {
            summary.push('…');
            break;
        }
        summary.push(character);
    }
    summary
}

// ── Workspace file index ───────────────────────────────────────────────────

/// Index the project's files for `@` mentions. Background executor only.
///
/// `git ls-files` — tracked plus unignored untracked — is the authoritative
/// listing for a repository and costs one subprocess for the whole tree. A
/// plain directory gets a bounded walk instead.
pub fn list_project_files(root: &Path, cap: usize) -> Vec<FileEntry> {
    let files = git_listed_files(root, cap).unwrap_or_else(|| walked_files(root, cap));
    let mut directories = BTreeSet::new();
    for file in &files {
        let mut path = file.as_str();
        while let Some(index) = path.rfind('/') {
            path = &path[..index];
            if !directories.insert(path) {
                break;
            }
        }
    }
    let mut entries = directories
        .into_iter()
        .map(|directory| FileEntry {
            path: format!("{directory}/"),
            is_dir: true,
        })
        .chain(files.iter().map(|file| FileEntry {
            path: file.clone(),
            is_dir: false,
        }))
        .collect::<Vec<_>>();
    // Shallow entries first, so an empty query opens on the project's own
    // top level rather than deep generated paths.
    entries.sort_by(|a, b| {
        let depth = |entry: &FileEntry| entry.path.matches('/').count() - usize::from(entry.is_dir);
        (depth(a), &a.path).cmp(&(depth(b), &b.path))
    });
    entries.truncate(cap);
    entries
}

fn git_listed_files(root: &Path, cap: usize) -> Option<Vec<String>> {
    let output = crate::repo_sync::plain_git()
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            ".",
            crate::fs_ext::exclude_write_temps(),
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let listing = String::from_utf8(output.stdout).ok()?;
    Some(
        listing
            .split('\0')
            .filter(|path| !path.is_empty())
            .take(cap)
            .map(str::to_owned)
            .collect(),
    )
}

/// Directories a non-git walk never descends into: dependency and build output
/// trees drown the useful paths and can be arbitrarily large.
const WALK_SKIP: [&str; 7] = [
    "node_modules",
    "target",
    "dist",
    "build",
    "out",
    "vendor",
    "__pycache__",
];

fn walked_files(root: &Path, cap: usize) -> Vec<String> {
    let mut files = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new(), 0usize)];
    while let Some((dir, prefix, depth)) = stack.pop() {
        if depth > WALK_MAX_DEPTH || files.len() >= cap {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if files.len() >= cap {
                break;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with('.') || WALK_SKIP.contains(&name.as_str()) {
                continue;
            }
            let relative = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            // `fs::metadata` follows symlinks; the depth cap bounds any
            // symlink cycle a walk could wander into.
            match std::fs::metadata(entry.path()) {
                Ok(meta) if meta.is_dir() => stack.push((entry.path(), relative, depth + 1)),
                Ok(meta) if meta.is_file() => files.push(relative),
                _ => {}
            }
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ReportedCommand;

    fn dedup_and_sort_commands(mut commands: Vec<SlashCommand>) -> Vec<SlashCommand> {
        dedup_commands_by_precedence(&mut commands);
        sort_commands_for_display(&mut commands);
        commands
    }

    #[test]
    fn slash_distinguishes_prompt_start_commands_from_inline_skills() {
        let trigger = detect_trigger("/com", 4).expect("slash at start triggers");
        assert_eq!(trigger.kind, TriggerKind::Command);
        assert_eq!(trigger.query, "com");
        assert_eq!(trigger.range, 0..4);

        // Leading whitespace still counts as empty prompt start.
        let trigger = detect_trigger("  /com", 6).expect("indented start slash triggers command");
        assert_eq!(trigger.kind, TriggerKind::Command);
        assert_eq!(trigger.query, "com");
        assert_eq!(trigger.range, 2..6);

        // Mid-prompt slash after whitespace triggers skills only.
        let trigger = detect_trigger("fix this /now", 13).expect("mid-prompt slash triggers skill");
        assert_eq!(trigger.kind, TriggerKind::Skill);
        assert_eq!(trigger.query, "now");
        assert_eq!(trigger.range, 9..13);

        // Embedded path separators do not trigger mid-prompt skills.
        assert!(detect_trigger("check /usr/local", 16).is_none());
        assert!(detect_trigger("/compact the log", 16).is_none());
        // Mid-token cursor completes the typed half only.
        assert_eq!(detect_trigger("/compact", 4).unwrap().query, "com");
        // A slash on a later line after content triggers skills, not session commands.
        let trigger = detect_trigger("first\n/rev", 10).expect("later line slash triggers skill");
        assert_eq!(trigger.kind, TriggerKind::Skill);
        assert_eq!(trigger.range, 6..10);
    }

    #[test]
    fn at_triggers_on_whitespace_cjk_and_after_slash_commands() {
        let trigger = detect_trigger("see @src/ap", 11).expect("token-start @ triggers");
        assert_eq!(trigger.kind, TriggerKind::File);
        assert_eq!(trigger.query, "src/ap");
        assert_eq!(trigger.range, 4..11);

        let trigger = detect_trigger("@", 1).expect("bare @ triggers");
        assert_eq!(trigger.query, "");

        let trigger = detect_trigger("@/Users/test", 12).expect("absolute @/ triggers");
        assert_eq!(trigger.kind, TriggerKind::File);
        assert_eq!(trigger.query, "/Users/test");
        assert_eq!(trigger.range, 0..12);

        // CJK text without a space before `@` still triggers.
        let text = "看看@src";
        let trigger = detect_trigger(text, text.len()).expect("cjk prefix @ triggers");
        assert_eq!(trigger.kind, TriggerKind::File);
        assert_eq!(trigger.query, "src");
        assert_eq!(trigger.range, "看看".len()..text.len());

        // `@` after a slash command on the same line still triggers.
        let trigger = detect_trigger("/review @src/lib", 16).expect("@ after slash triggers");
        assert_eq!(trigger.kind, TriggerKind::File);
        assert_eq!(trigger.query, "src/lib");
        assert_eq!(trigger.range, 8..16);

        assert!(detect_trigger("mail user@host", 14).is_none());
        assert!(detect_trigger("see @src done", 13).is_none());
        // Cursor before the sigil is not inside the token.
        assert!(detect_trigger("@src", 0).is_none());
    }

    #[test]
    fn frontmatter_yields_metadata_and_body() {
        let front = parse_frontmatter(
            "---\ndescription: \"Run the review\"\nargument-hint: [pr-number]\n---\nReview PR $1.",
        );
        assert_eq!(front.description.as_deref(), Some("Run the review"));
        assert_eq!(front.argument_hint.as_deref(), Some("[pr-number]"));
        assert_eq!(front.body, "Review PR $1.");

        let folded = parse_frontmatter(
            "---\ndescription: >-\n  Run the review\n  across changed files.\nargument-hint: [pr-number]\n---\nReview PR $1.",
        );
        assert_eq!(
            folded.description.as_deref(),
            Some("Run the review across changed files.")
        );
        assert_eq!(folded.argument_hint.as_deref(), Some("[pr-number]"));

        let indented = parse_frontmatter(
            "---\ndescription: >-\n  Run:\n    cargo test\n  before merging.\n---\nBody",
        );
        assert_eq!(
            indented.description.as_deref(),
            Some("Run:\n  cargo test\nbefore merging.")
        );

        let plain = parse_frontmatter("Just a prompt body.");
        assert!(plain.description.is_none());
        assert_eq!(plain.body, "Just a prompt body.");
        assert_eq!(
            first_line_summary("# Title\n\nThe real summary."),
            "The real summary."
        );
    }

    #[test]
    fn templates_substitute_positionals_and_arguments() {
        assert_eq!(
            expand_command_template("Review $1 against $2.", "src/a.rs main"),
            "Review src/a.rs against main."
        );
        assert_eq!(
            expand_command_template("Fix: $ARGUMENTS", "the login bug"),
            "Fix: the login bug"
        );
        // Pi templates spell the same thing `$@`.
        assert_eq!(
            expand_command_template("Fix: $@", "the bug"),
            "Fix: the bug"
        );
        // No placeholders: the arguments still arrive, appended.
        assert_eq!(
            expand_command_template("Run the linter.", "src only"),
            "Run the linter.\n\nsrc only"
        );
        // Every `$1`–`$9` is a placeholder — unfilled ones vanish, matching
        // the CLIs' own dialect — while non-positional dollar text survives.
        assert_eq!(
            expand_command_template("cost is $5 and $1", ""),
            "cost is  and "
        );
        assert_eq!(
            expand_command_template("literal $x or $0", ""),
            "literal $x or $0"
        );
    }

    #[test]
    fn submission_expands_template_commands_only() {
        let commands = vec![
            SlashCommand {
                name: "fix".into(),
                description: String::new(),
                scope: CommandScope::User,
                argument_hint: None,
                template: Some("Fix $ARGUMENTS carefully.".into()),
                bridged: false,
                description_key: None,
            },
            SlashCommand {
                name: "compact".into(),
                description: String::new(),
                scope: CommandScope::Builtin,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
            SlashCommand {
                name: "mattpocock-skills:to-spec".into(),
                description: String::new(),
                scope: CommandScope::Skill,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
        ];
        assert_eq!(
            resolved_submission(ProviderKind::OpenCode, "/fix the tests", &commands).as_deref(),
            Some("Fix the tests carefully.")
        );
        assert_eq!(
            resolved_submission(ProviderKind::OpenCode, "/compact", &commands),
            None
        );
        assert_eq!(
            resolved_submission(ProviderKind::OpenCode, "/unknown thing", &commands),
            None
        );
        assert_eq!(
            resolved_submission(ProviderKind::OpenCode, "plain prompt", &commands),
            None
        );
        assert_eq!(
            resolved_submission(
                ProviderKind::Codex,
                "/mattpocock-skills:to-spec carefully",
                &commands
            )
            .as_deref(),
            Some("$mattpocock-skills:to-spec carefully")
        );
    }

    #[test]
    fn reported_commands_join_without_displacing_discovered_metadata() {
        let discovered = vec![
            SlashCommand {
                name: "compact".into(),
                description: "Free up context".into(),
                scope: CommandScope::Builtin,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
            SlashCommand {
                name: "bare".into(),
                description: String::new(),
                scope: CommandScope::Project,
                argument_hint: None,
                template: Some("body".into()),
                bridged: false,
                description_key: None,
            },
        ];
        let reported = vec![
            ReportedCommand {
                name: "compact".into(),
                description: "Provider copy".into(),
            },
            ReportedCommand {
                name: "bare".into(),
                description: "Filled in".into(),
            },
            ReportedCommand {
                name: "statusline".into(),
                description: String::new(),
            },
        ];
        let merged = merge_reported_commands(&discovered, &reported);
        assert_eq!(merged.len(), 3);
        assert_eq!(
            merged
                .iter()
                .map(|command| command.name.as_str())
                .collect::<Vec<_>>(),
            ["compact", "statusline", "bare"]
        );
        // Discovered metadata wins; a report only fills gaps.
        let compact = merged.iter().find(|c| c.name == "compact").unwrap();
        assert_eq!(compact.description, "Free up context");
        let bare = merged.iter().find(|c| c.name == "bare").unwrap();
        assert_eq!(bare.description, "Filled in");
        assert!(bare.template.is_some(), "templates must survive the merge");
        assert!(merged.iter().any(|c| c.name == "statusline"));
    }

    #[test]
    fn name_collisions_resolve_to_the_most_specific_scope() {
        let commands = dedup_and_sort_commands(vec![
            SlashCommand {
                name: "deploy".into(),
                description: "user copy".into(),
                scope: CommandScope::User,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
            SlashCommand {
                name: "deploy".into(),
                description: "project copy".into(),
                scope: CommandScope::Project,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
        ]);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].description, "project copy");
    }

    #[test]
    fn command_picker_puts_builtins_first_and_skills_last() {
        let commands = dedup_and_sort_commands(vec![
            SlashCommand {
                name: "deploy".into(),
                description: String::new(),
                scope: CommandScope::Skill,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
            SlashCommand {
                name: "format".into(),
                description: String::new(),
                scope: CommandScope::User,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
            SlashCommand {
                name: "lint".into(),
                description: String::new(),
                scope: CommandScope::Project,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
            SlashCommand {
                name: "review".into(),
                description: String::new(),
                scope: CommandScope::Builtin,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
            SlashCommand {
                name: "commit".into(),
                description: String::new(),
                scope: CommandScope::Builtin,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
        ]);
        assert_eq!(
            commands
                .iter()
                .map(|command| (command.scope, command.name.as_str()))
                .collect::<Vec<_>>(),
            [
                (CommandScope::Builtin, "commit"),
                (CommandScope::Builtin, "review"),
                (CommandScope::Project, "lint"),
                (CommandScope::User, "format"),
                (CommandScope::Skill, "deploy"),
            ]
        );
    }

    #[test]
    fn provider_cli_catalog_entries_join_the_composer_index() {
        let root =
            std::env::temp_dir().join(format!("launcher-cli-catalog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let commands = assemble_slash_commands(
            ProviderKind::Claude,
            &root,
            vec![SlashCommand {
                name: "launcher-test-dynamic-command".into(),
                description: "Reported by the CLI".into(),
                scope: CommandScope::Builtin,
                argument_hint: Some("[target]".into()),
                template: None,
                bridged: false,
                description_key: None,
            }],
        );
        let command = commands
            .iter()
            .find(|command| command.name == "launcher-test-dynamic-command")
            .expect("CLI command must join the index");
        assert_eq!(command.description, "Reported by the CLI");
        assert_eq!(command.argument_hint.as_deref(), Some("[target]"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn opencode_commands_use_native_dispatch_while_launcher_templates_still_expand() {
        let root =
            std::env::temp_dir().join(format!("launcher-native-commands-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(".opencode/commands")).unwrap();
        std::fs::create_dir_all(root.join(".launcher/commands")).unwrap();
        std::fs::write(
            root.join(".opencode/commands/native-review.md"),
            "Review $ARGUMENTS",
        )
        .unwrap();
        std::fs::write(
            root.join(".launcher/commands/launcher-review.md"),
            "Review $ARGUMENTS",
        )
        .unwrap();
        let commands = assemble_slash_commands(
            ProviderKind::OpenCode,
            &root,
            vec![SlashCommand {
                name: "init".into(),
                description: "Initialize".into(),
                scope: CommandScope::Builtin,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            }],
        );
        assert_eq!(
            resolved_submission(ProviderKind::OpenCode, "/native-review changes", &commands),
            None
        );
        assert_eq!(
            resolved_submission(ProviderKind::OpenCode, "/init", &commands),
            None
        );
        assert_eq!(
            resolved_submission(
                ProviderKind::OpenCode,
                "/launcher-review changes",
                &commands
            )
            .as_deref(),
            Some("Review changes")
        );
        assert!(
            commands
                .iter()
                .position(|command| command.name == "init")
                .unwrap()
                < commands
                    .iter()
                    .position(|command| command.name == "native-review")
                    .unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shared_skills_are_listed_raw_on_every_provider() {
        let root = std::env::temp_dir().join(format!("launcher-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".agents/skills/deploy-runbook")).unwrap();
        std::fs::write(
            root.join(".agents/skills/deploy-runbook/SKILL.md"),
            "---\nname: deploy-runbook\ndescription: How we deploy\n---\nSteps…",
        )
        .unwrap();
        for provider in ProviderKind::ALL {
            let commands = assemble_slash_commands(provider, &root, Vec::new());
            let skill = commands
                .iter()
                .find(|command| command.name == "deploy-runbook")
                .unwrap_or_else(|| panic!("{} misses the shared skill", provider.display_name()));
            assert_eq!(skill.scope, CommandScope::Skill);
            assert!(
                skill.template.is_none(),
                "skills are sent raw, never expanded"
            );
        }
        // Raw passthrough end to end: no expansion applies at submit.
        let commands = assemble_slash_commands(ProviderKind::Amp, &root, Vec::new());
        assert_eq!(
            resolved_submission(ProviderKind::Amp, "/deploy-runbook staging", &commands),
            None
        );
        assert_eq!(
            resolved_submission(ProviderKind::Pi, "/deploy-runbook staging", &commands).as_deref(),
            Some("/skill:deploy-runbook staging")
        );
        assert_eq!(
            resolved_submission(ProviderKind::OhMyPi, "/deploy-runbook staging", &commands)
                .as_deref(),
            Some("/skill:deploy-runbook staging")
        );
        assert_eq!(
            resolved_submission(ProviderKind::Fx, "/deploy-runbook staging", &commands).as_deref(),
            Some("$deploy-runbook staging")
        );

        // Each ecosystem's own project-level skill tree is read too.
        for (provider, dir) in [
            (ProviderKind::Codex, ".codex/skills"),
            (ProviderKind::Cursor, ".cursor/skills"),
            (ProviderKind::Fx, "skills"),
            (ProviderKind::OpenCode, ".opencode/skills"),
            (ProviderKind::Pi, ".pi/skills"),
            (ProviderKind::OhMyPi, ".omp/skills"),
        ] {
            let skill_dir = root.join(dir).join("native-skill");
            std::fs::create_dir_all(&skill_dir).unwrap();
            std::fs::write(
                skill_dir.join("SKILL.md"),
                "---\nname: native-skill\n---\nX",
            )
            .unwrap();
            assert!(
                assemble_slash_commands(provider, &root, Vec::new())
                    .iter()
                    .any(|command| command.name == "native-skill"),
                "{} misses its project skill tree",
                provider.display_name()
            );
            let _ = std::fs::remove_dir_all(root.join(dir));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn launcher_resume_is_reserved_and_listed_for_every_provider() {
        let root =
            std::env::temp_dir().join(format!("launcher-resume-command-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".launcher/commands")).unwrap();
        std::fs::write(
            root.join(".launcher/commands/resume.md"),
            "Project override",
        )
        .unwrap();

        for provider in ProviderKind::ALL {
            let commands = assemble_slash_commands(provider, &root, Vec::new());
            let resume = commands
                .iter()
                .filter(|command| command.name == "resume")
                .collect::<Vec<_>>();
            assert_eq!(
                resume.len(),
                1,
                "{provider:?} has duplicate Resume commands",
            );
            assert_eq!(resume[0].scope, CommandScope::Launcher);
            assert_eq!(resume[0].template, None);
            assert_eq!(
                resume[0].description,
                crate::i18n::translate("commands.resume_description")
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    // Windows gates symlink creation behind Developer Mode.
    #[cfg(unix)]
    #[test]
    fn symlinked_skills_and_command_dirs_are_discovered() {
        let root = std::env::temp_dir().join(format!("launcher-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // The real content lives outside the scanned roots, linked in — the
        // dotfile-repo layout that a `DirEntry::file_type` check misses.
        std::fs::create_dir_all(root.join("real/my-skill")).unwrap();
        std::fs::write(
            root.join("real/my-skill/SKILL.md"),
            "---\nname: my-skill\ndescription: linked skill\n---\nBody",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("real/commands")).unwrap();
        std::fs::write(root.join("real/commands/deploy.md"), "Ship it.").unwrap();
        std::fs::create_dir_all(root.join("skills")).unwrap();
        std::os::unix::fs::symlink(root.join("real/my-skill"), root.join("skills/my-skill"))
            .unwrap();
        std::os::unix::fs::symlink(root.join("real/commands"), root.join("commands")).unwrap();

        let mut commands = Vec::new();
        let mut plugin_cache = HashMap::new();
        scan_skill_files(
            ProviderKind::Claude,
            &root.join("skills"),
            &mut commands,
            &mut plugin_cache,
        );
        assert!(
            commands.iter().any(|c| c.name == "my-skill"),
            "symlinked skill missing: {commands:?}"
        );
        scan_command_files(
            &root.join("commands"),
            CommandScope::User,
            true,
            &mut commands,
        );
        assert!(
            commands.iter().any(|c| c.name == "deploy"),
            "commands under a symlinked root missing: {commands:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // Windows gates symlink creation behind Developer Mode.
    #[cfg(unix)]
    #[test]
    fn codex_plugin_skill_uses_qualified_catalog_key() {
        let root = std::env::temp_dir().join(format!(
            "launcher-codex-plugin-skill-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let plugin = root.join("plugin");
        let skill = plugin.join("skills/to-spec");
        std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            plugin.join(".claude-plugin/plugin.json"),
            r#"{"name":"mattpocock-skills","skills":["./skills/to-spec"]}"#,
        )
        .unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: to-spec\ndescription: Turn this into a spec\n---\nBody",
        )
        .unwrap();
        std::fs::create_dir_all(root.join(".agents/skills")).unwrap();
        std::os::unix::fs::symlink(&skill, root.join(".agents/skills/to-spec")).unwrap();

        let commands = assemble_slash_commands(ProviderKind::Codex, &root, Vec::new());
        assert!(
            commands
                .iter()
                .any(|command| command.name == "mattpocock-skills:to-spec"),
            "Codex plugin skill is missing its catalog key: {commands:?}"
        );
        let claude_commands = assemble_slash_commands(ProviderKind::Claude, &root, Vec::new());
        assert!(
            claude_commands
                .iter()
                .any(|command| command.name == "to-spec"),
            "non-Codex providers must preserve the skill's native short name"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn derived_directories_join_the_file_index() {
        let root = std::env::temp_dir().join(format!("launcher-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::write(root.join("src/deep/lib.rs"), "x").unwrap();
        std::fs::write(root.join("main.rs"), "x").unwrap();
        let entries = list_project_files(&root, 100);
        let paths = entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>();
        assert!(paths.contains(&"src/"), "derived dir missing: {paths:?}");
        assert!(paths.contains(&"src/deep/lib.rs"));
        // Shallow entries lead.
        assert_eq!(paths[0], "main.rs");
        assert!(
            paths.iter().position(|p| *p == "main.rs").unwrap()
                < paths.iter().position(|p| *p == "src/deep/lib.rs").unwrap()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn universal_launcher_commands_yield_to_native_and_reserve_gui_pickers() {
        let root = std::env::temp_dir().join(format!("launcher-univ-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let cli_commands = vec![
            SlashCommand {
                name: "clear".into(),
                description: "Native clear".into(),
                scope: CommandScope::Builtin,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
            SlashCommand {
                name: "model".into(),
                description: "CLI model".into(),
                scope: CommandScope::Builtin,
                argument_hint: None,
                template: None,
                bridged: false,
                description_key: None,
            },
        ];

        let commands = assemble_slash_commands(ProviderKind::Claude, &root, cli_commands);
        let find = |name: &str| {
            commands
                .iter()
                .find(|cmd| cmd.name == name)
                .unwrap_or_else(|| panic!("missing /{name}"))
        };
        // Native /clear beats bridged fallback.
        assert_eq!(find("clear").scope, CommandScope::Builtin);
        assert!(!find("clear").bridged);
        assert_eq!(find("clear").description, "Native clear");
        // /resume and /model stay reserved for Launcher GUI pickers.
        assert_eq!(find("resume").scope, CommandScope::Launcher);
        assert_eq!(find("model").scope, CommandScope::Launcher);
        // Agent-native bridged capabilities show as Builtin (`bridged: true`).
        for name in [
            "new", "mode", "effort", "rename", "diff", "usage", "quota", "skills", "mcp", "fork",
        ] {
            let cmd = find(name);
            assert_eq!(
                cmd.scope,
                CommandScope::Builtin,
                "/{name} should be Builtin"
            );
            assert!(cmd.bridged, "/{name} should be marked bridged");
        }
        // Only desktop workspace tools remain in CommandScope::Launcher.
        for name in ["files", "terminal", "commit", "branch", "settings"] {
            assert_eq!(find(name).scope, CommandScope::Launcher);
        }
        // Amp and Cursor advertise bridged /fast.
        for provider in [ProviderKind::Amp, ProviderKind::Cursor] {
            let list = assemble_slash_commands(provider, &root, Vec::new());
            let fast = list
                .iter()
                .find(|cmd| cmd.name == "fast")
                .expect("missing /fast");
            assert_eq!(fast.scope, CommandScope::Builtin);
            assert!(fast.bridged);
        }
        // Pi advertises native /name alias, and DeepSeek omits /mcp and /usage.
        let pi_list = assemble_slash_commands(ProviderKind::Pi, &root, Vec::new());
        assert!(
            pi_list
                .iter()
                .any(|cmd| cmd.name == "name" && cmd.scope == CommandScope::Builtin)
        );
        let ds_list = assemble_slash_commands(ProviderKind::DeepSeek, &root, Vec::new());
        assert!(!ds_list.iter().any(|cmd| cmd.name == "mcp"));
        assert!(!ds_list.iter().any(|cmd| cmd.name == "usage"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
