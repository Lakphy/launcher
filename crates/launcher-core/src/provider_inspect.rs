//! Daemon-side inspection of a single provider's platform-native capabilities:
//! configuration directories, built-in and custom slash commands, platform
//! skills, and platform-recognized MCP servers.
//!
//! All functions here perform filesystem or bounded subprocess work and must
//! run on background workers, never on the UI thread.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use launcher_protocol::composer::{CommandScope, SlashCommand};
use launcher_protocol::model::ProviderKind;
use launcher_protocol::provider_inspect::{
    McpTransportKind, ProviderDirectoryInfo, ProviderInspectSnapshot, ProviderMcpServer,
    ProviderSkillInfo,
};
use serde_json::Value;

const MCP_CLI_TIMEOUT: Duration = Duration::from_secs(6);
const SKILL_SCAN_CAP: usize = 500;
const SKILL_FILE_MAX_BYTES: u64 = 1024 * 1024;
const CONFIG_FILE_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Inspect a provider's platform-recognized commands, skills, MCP servers, and
/// configuration locations on the daemon host.
pub fn inspect_provider(
    provider: ProviderKind,
    project_root: Option<&Path>,
    binary_override: Option<&str>,
) -> ProviderInspectSnapshot {
    let started = Instant::now();
    let home = dirs::home_dir();
    let binary = match binary_override {
        Some(override_value) => crate::command_env::resolve_binary_override(override_value),
        None => crate::command_env::find_executable(provider.command()),
    };
    let effective_cwd = project_root
        .map(Path::to_path_buf)
        .or_else(|| home.clone())
        .unwrap_or_else(std::env::temp_dir);

    let config_dir = provider_config_dir(provider, home.as_deref());
    let command_dirs = provider_command_dirs(provider, home.as_deref(), project_root);
    let skill_dirs =
        dedup_scoped_paths(provider_skill_dirs(provider, home.as_deref(), project_root));
    let mcp_config_paths = dedup_scoped_paths(provider_mcp_config_paths(
        provider,
        home.as_deref(),
        project_root,
    ));

    // Run slash-command CLI discovery and MCP discovery concurrently so
    // worst-case probe latency is max(cmd, mcp) rather than their sum.
    // Skip filesystem skill scanning inside `discover_slash_commands_with_options`
    // because `discover_provider_skills` scans `skill_dirs` right below.
    let (discovered, (mcp_servers, mcp_error)) = std::thread::scope(|scope| {
        let cmd_handle = scope.spawn(|| {
            crate::composer_complete::discover_slash_commands_with_options(
                provider,
                project_root,
                binary_override,
                false,
            )
        });
        let mcp_result = if provider.supports_mcp() {
            discover_provider_mcp(
                provider,
                home.as_deref(),
                project_root,
                binary.as_deref(),
                &effective_cwd,
            )
        } else {
            (Vec::new(), None)
        };
        let discovered = cmd_handle.join().unwrap_or_default();
        (discovered, mcp_result)
    });

    let commands = discovered
        .iter()
        .filter(|command| command.scope != CommandScope::Skill)
        .cloned()
        .collect::<Vec<_>>();
    let cli_skill_commands = discovered
        .iter()
        .filter(|command| command.scope == CommandScope::Skill)
        .cloned()
        .collect::<Vec<_>>();

    let skills =
        discover_provider_skills(provider, home.as_deref(), &skill_dirs, &cli_skill_commands);

    let mut event = launcher_diagnostics::Event::new("provider_inspect.completed");
    event.provider = Some(provider.id());
    event.operation = Some("inspect_provider");
    event.elapsed_ms = Some(started.elapsed().as_millis() as u64);
    event.emit();

    ProviderInspectSnapshot {
        provider,
        config_dir: config_dir.map(|path| display_path(&path, home.as_deref())),
        command_dirs: command_dirs
            .into_iter()
            .map(|(scope, path)| ProviderDirectoryInfo {
                scope: scope.to_owned(),
                exists: path.exists(),
                path: display_path(&path, home.as_deref()),
            })
            .collect(),
        skill_dirs: skill_dirs
            .into_iter()
            .map(|(scope, path)| ProviderDirectoryInfo {
                scope: scope.to_owned(),
                exists: path.exists(),
                path: display_path(&path, home.as_deref()),
            })
            .collect(),
        mcp_config_paths: mcp_config_paths
            .into_iter()
            .map(|(scope, path)| ProviderDirectoryInfo {
                scope: scope.to_owned(),
                exists: path.exists(),
                path: display_path(&path, home.as_deref()),
            })
            .collect(),
        commands,
        commands_session_scoped: provider.commands_are_session_scoped(),
        skills,
        mcp_servers,
        mcp_error,
    }
}

fn dedup_scoped_paths(paths: Vec<(&'static str, PathBuf)>) -> Vec<(&'static str, PathBuf)> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(paths.len());
    for (scope, path) in paths {
        let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen.insert(key) {
            out.push((scope, path));
        }
    }
    out
}

fn env_dir(name: &str) -> Option<PathBuf> {
    crate::command_env::cached_login_shell_variable(name.as_ref())
        .or_else(|| std::env::var_os(name))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn claude_config_dir(home: Option<&Path>) -> Option<PathBuf> {
    env_dir("CLAUDE_CONFIG_DIR")
        .filter(|path| path.is_absolute())
        .or_else(|| home.map(|home| home.join(".claude")))
}

pub(crate) fn claude_config_dir_opt(home: Option<&Path>) -> Option<PathBuf> {
    claude_config_dir(home)
}

/// Resolve Claude Code's `.claude.json` file. When `CLAUDE_CONFIG_DIR` is set,
/// Claude Code keeps `.claude.json` inside that directory; otherwise it lives
/// at `~/.claude.json`.
pub(crate) fn claude_json_path(home: Option<&Path>) -> Option<PathBuf> {
    if let Some(custom_dir) = env_dir("CLAUDE_CONFIG_DIR").filter(|p| p.is_absolute()) {
        return Some(custom_dir.join(".claude.json"));
    }
    home.map(|h| h.join(".claude.json"))
}

pub(crate) fn codex_home_dir(home: Option<&Path>) -> Option<PathBuf> {
    env_dir("CODEX_HOME").or_else(|| home.map(|home| home.join(".codex")))
}

pub(crate) fn codex_home_opt(home: Option<&Path>) -> Option<PathBuf> {
    codex_home_dir(home)
}

pub(crate) fn kimi_home_dir(home: Option<&Path>) -> Option<PathBuf> {
    env_dir("KIMI_CODE_HOME").or_else(|| home.map(|home| home.join(".kimi-code")))
}

pub(crate) fn pi_home_dir(home: Option<&Path>) -> Option<PathBuf> {
    env_dir("PI_CODING_AGENT_DIR").or_else(|| home.map(|home| home.join(".pi/agent")))
}

pub(crate) fn pi_agent_dir_opt(home: Option<&Path>) -> Option<PathBuf> {
    pi_home_dir(home)
}

fn dsh_home_dir(home: Option<&Path>) -> Option<PathBuf> {
    env_dir("DSH_HOME").or_else(|| home.map(|home| home.join(".dsh")))
}

pub(crate) fn fx_home_opt(home: Option<&Path>) -> Option<PathBuf> {
    fx_home_dir(home)
}

fn fx_home_dir(home: Option<&Path>) -> Option<PathBuf> {
    env_dir("FX_HOME").or_else(|| home.map(|home| home.join(".fx")))
}

pub(crate) fn provider_config_dir(provider: ProviderKind, home: Option<&Path>) -> Option<PathBuf> {
    match provider {
        ProviderKind::Claude => claude_config_dir(home),
        ProviderKind::Codex => codex_home_dir(home),
        ProviderKind::Cursor => home.map(|home| home.join(".cursor")),
        ProviderKind::Antigravity => home.map(|home| home.join(".gemini/antigravity")),
        ProviderKind::OpenCode => home.map(|home| home.join(".config/opencode")),
        ProviderKind::Grok => home.map(|home| home.join(".grok")),
        ProviderKind::Kimi => kimi_home_dir(home),
        ProviderKind::DeepSeek => dsh_home_dir(home),
        ProviderKind::Amp => home.map(|home| home.join(".config/amp")),
        ProviderKind::Fx => fx_home_dir(home),
        ProviderKind::Pi => pi_home_dir(home),
        ProviderKind::OhMyPi => home.map(|home| home.join(".omp/agent")),
    }
}

fn provider_command_dirs(
    provider: ProviderKind,
    home: Option<&Path>,
    project_root: Option<&Path>,
) -> Vec<(&'static str, PathBuf)> {
    let mut dirs = Vec::new();
    match provider {
        ProviderKind::Claude => {
            if let Some(project) = project_root {
                dirs.push(("project", project.join(".claude/commands")));
            }
            if let Some(config) = claude_config_dir(home) {
                dirs.push(("user", config.join("commands")));
            }
        }
        ProviderKind::Codex => {
            if let Some(codex_home) = codex_home_dir(home) {
                dirs.push(("user", codex_home.join("prompts")));
            }
        }
        ProviderKind::OpenCode => {
            if let Some(project) = project_root {
                dirs.push(("project", project.join(".opencode/commands")));
                dirs.push(("project", project.join(".opencode/command")));
            }
            if let Some(home) = home {
                dirs.push(("user", home.join(".config/opencode/commands")));
                dirs.push(("user", home.join(".config/opencode/command")));
            }
        }
        ProviderKind::Cursor => {
            if let Some(project) = project_root {
                dirs.push(("project", project.join(".cursor/commands")));
            }
            if let Some(home) = home {
                dirs.push(("user", home.join(".cursor/commands")));
            }
        }
        ProviderKind::Pi => {
            if let Some(project) = project_root {
                dirs.push(("project", project.join(".pi/prompts")));
            }
            if let Some(pi_home) = pi_home_dir(home) {
                dirs.push(("user", pi_home.join("prompts")));
            }
        }
        ProviderKind::OhMyPi => {
            if let Some(project) = project_root {
                dirs.push(("project", project.join(".omp/commands")));
            }
            if let Some(home) = home {
                dirs.push(("user", home.join(".omp/agent/commands")));
            }
        }
        ProviderKind::Amp
        | ProviderKind::Antigravity
        | ProviderKind::DeepSeek
        | ProviderKind::Fx
        | ProviderKind::Grok
        | ProviderKind::Kimi => {}
    }
    if let Some(project) = project_root {
        dirs.push(("launcher", project.join(".launcher/commands")));
    }
    if let Some(home) = home {
        dirs.push(("launcher", home.join(".config/launcher/commands")));
    }
    dirs
}

pub(crate) fn provider_skill_dirs(
    provider: ProviderKind,
    home: Option<&Path>,
    project_root: Option<&Path>,
) -> Vec<(&'static str, PathBuf)> {
    let mut dirs = Vec::new();
    match provider {
        ProviderKind::Claude => {
            if let Some(project) = project_root {
                dirs.push(("project", project.join(".claude/skills")));
            }
            if let Some(config) = claude_config_dir(home) {
                dirs.push(("user", config.join("skills")));
            }
        }
        ProviderKind::Codex => {
            if let Some(project) = project_root {
                dirs.push(("project", project.join(".codex/skills")));
            }
            if let Some(codex_home) = codex_home_dir(home) {
                dirs.push(("user", codex_home.join("skills")));
            }
        }
        ProviderKind::OpenCode => {
            if let Some(project) = project_root {
                dirs.push(("project", project.join(".opencode/skills")));
                dirs.push(("project", project.join(".claude/skills")));
            }
            if let Some(home) = home {
                dirs.push(("user", home.join(".config/opencode/skills")));
                dirs.push(("user", home.join(".claude/skills")));
            }
        }
        ProviderKind::Cursor => {
            if let Some(project) = project_root {
                dirs.push(("project", project.join(".cursor/skills")));
            }
            if let Some(home) = home {
                dirs.push(("user", home.join(".cursor/skills")));
                dirs.push(("builtin", home.join(".cursor/skills-cursor")));
            }
        }
        ProviderKind::Fx => {
            if let Some(project) = project_root {
                for suffix in [
                    "skills",
                    ".opencode/skills",
                    ".codex/skills",
                    ".claude/skills",
                    ".claw/skills",
                ] {
                    dirs.push(("project", project.join(suffix)));
                }
            }
            if let Some(fx_home) = fx_home_dir(home) {
                dirs.push(("user", fx_home.join("skills")));
            }
            if let Some(home) = home {
                for suffix in [
                    ".config/opencode/skills",
                    ".codex/skills",
                    ".claude/skills",
                    ".claw/skills",
                ] {
                    dirs.push(("user", home.join(suffix)));
                }
            }
        }
        ProviderKind::Pi => {
            if let Some(project) = project_root {
                dirs.push(("project", project.join(".pi/skills")));
            }
            if let Some(pi_home) = pi_home_dir(home) {
                dirs.push(("user", pi_home.join("skills")));
            }
        }
        ProviderKind::OhMyPi => {
            if let Some(project) = project_root {
                dirs.push(("project", project.join(".omp/skills")));
            }
            if let Some(home) = home {
                dirs.push(("user", home.join(".omp/agent/skills")));
            }
        }
        ProviderKind::Amp => {
            if let Some(home) = home {
                dirs.push(("user", home.join(".config/agents/skills")));
            }
        }
        ProviderKind::Antigravity => {
            if let Some(project) = project_root {
                dirs.push(("project", project.join(".agent/skills")));
            }
            if let Some(home) = home {
                dirs.push(("user", home.join(".gemini/config/skills")));
                dirs.push(("builtin", home.join(".gemini/antigravity/builtin/skills")));
            }
        }
        ProviderKind::Kimi => {
            if let Some(kimi_home) = kimi_home_dir(home) {
                dirs.push(("user", kimi_home.join("skills")));
            }
        }
        ProviderKind::Grok => {
            if let Some(home) = home {
                dirs.push(("user", home.join(".grok/skills")));
            }
        }
        ProviderKind::DeepSeek => {}
    }
    if let Some(project) = project_root {
        dirs.push(("crossTool", project.join(".agents/skills")));
    }
    if let Some(home) = home {
        dirs.push(("crossTool", home.join(".agents/skills")));
    }
    dirs
}

pub(crate) fn provider_mcp_config_paths(
    provider: ProviderKind,
    home: Option<&Path>,
    project_root: Option<&Path>,
) -> Vec<(&'static str, PathBuf)> {
    let mut paths = Vec::new();
    match provider {
        ProviderKind::Claude => {
            if let Some(claude_json) = claude_json_path(home) {
                paths.push(("user", claude_json));
            }
            if let Some(project) = project_root {
                paths.push(("project", project.join(".mcp.json")));
            }
        }
        ProviderKind::Codex => {
            if let Some(codex_home) = codex_home_dir(home) {
                paths.push(("user", codex_home.join("config.toml")));
            }
        }
        ProviderKind::Cursor => {
            if let Some(home) = home {
                paths.push(("user", home.join(".cursor/mcp.json")));
            }
            if let Some(project) = project_root {
                paths.push(("project", project.join(".cursor/mcp.json")));
            }
        }
        ProviderKind::Antigravity => {
            if let Some(home) = home {
                paths.push(("user", home.join(".gemini/antigravity/mcp_config.json")));
                paths.push(("user", home.join(".gemini/antigravity-cli/settings.json")));
            }
        }
        ProviderKind::OpenCode => {
            if let Some(home) = home {
                paths.push(("user", home.join(".config/opencode/opencode.json")));
            }
            if let Some(project) = project_root {
                paths.push(("project", project.join("opencode.json")));
            }
        }
        ProviderKind::Grok => {
            if let Some(home) = home {
                paths.push(("user", home.join(".grok/config.toml")));
            }
        }
        ProviderKind::Pi => {
            if let Some(pi_home) = pi_home_dir(home) {
                paths.push(("user", pi_home.join("mcp.json")));
            }
            if let Some(project) = project_root {
                paths.push(("project", project.join(".pi/mcp.json")));
            }
        }
        ProviderKind::OhMyPi => {
            if let Some(home) = home {
                paths.push(("user", home.join(".omp/agent/mcp.json")));
            }
            if let Some(project) = project_root {
                paths.push(("project", project.join(".omp/mcp.json")));
            }
        }
        ProviderKind::Amp => {
            if let Some(home) = home {
                paths.push(("user", home.join(".config/amp/settings.json")));
            }
            if let Some(project) = project_root {
                paths.push(("project", project.join(".amp/settings.json")));
            }
        }
        ProviderKind::Kimi => {
            if let Some(kimi_home) = kimi_home_dir(home) {
                paths.push(("user", kimi_home.join("mcp.json")));
            }
            if let Some(home) = home {
                paths.push(("user", home.join(".kimi/mcp.json")));
            }
            if let Some(project) = project_root {
                paths.push(("project", project.join(".kimi/mcp.json")));
            }
        }
        ProviderKind::DeepSeek | ProviderKind::Fx => {}
    }
    paths
}

// ── Skills ─────────────────────────────────────────────────────────────────

fn native_skill_invocation(provider: ProviderKind, name: &str) -> Option<String> {
    match provider {
        ProviderKind::Codex | ProviderKind::Fx => Some(format!("${name}")),
        ProviderKind::Pi | ProviderKind::OhMyPi => Some(format!("/skill:{name}")),
        _ => None,
    }
}

fn discover_provider_skills(
    provider: ProviderKind,
    home: Option<&Path>,
    skill_dirs: &[(&'static str, PathBuf)],
    cli_skills: &[SlashCommand],
) -> Vec<ProviderSkillInfo> {
    let mut by_name: BTreeMap<String, ProviderSkillInfo> = BTreeMap::new();
    let mut plugin_cache: HashMap<PathBuf, Option<String>> = HashMap::new();
    let mut cap_reached = false;

    for (scope, root) in skill_dirs {
        if scan_skill_directory(provider, root, scope, home, &mut by_name, &mut plugin_cache) {
            cap_reached = true;
            break;
        }
    }

    // Merge skills reported directly by the provider CLI (for example Codex
    // bundled/plugin skills, Amp built-in skills, or Pi/OMP extension skills).
    for command in cli_skills {
        by_name
            .entry(command.name.clone())
            .and_modify(|existing| {
                if existing.description.is_empty() && !command.description.is_empty() {
                    existing.description = command.description.clone();
                }
            })
            .or_insert_with(|| ProviderSkillInfo {
                name: command.name.clone(),
                description: command.description.clone(),
                source: if command.name.contains(':') {
                    "plugin".to_owned()
                } else {
                    "cli".to_owned()
                },
                path: None,
                enabled: true,
                slash_invocation: format!("/{}", command.name),
                native_invocation: native_skill_invocation(provider, &command.name),
                editable: false,
            });
    }

    if cap_reached || by_name.len() > SKILL_SCAN_CAP {
        let mut event = launcher_diagnostics::Event::new("provider_inspect.skill_cap_reached");
        event.provider = Some(provider.id());
        event.warn();
    }

    let mut skills: Vec<ProviderSkillInfo> = by_name.into_values().collect();
    skills.sort_by(|a, b| {
        (skill_source_rank(&a.source), a.name.to_ascii_lowercase())
            .cmp(&(skill_source_rank(&b.source), b.name.to_ascii_lowercase()))
    });
    skills.truncate(SKILL_SCAN_CAP);
    skills
}

fn skill_source_rank(source: &str) -> u8 {
    match source {
        "project" => 0,
        "user" => 1,
        "plugin" => 2,
        "cli" => 3,
        "builtin" => 4,
        "crossTool" => 5,
        _ => 6,
    }
}

fn scan_skill_directory(
    provider: ProviderKind,
    root: &Path,
    scope: &str,
    home: Option<&Path>,
    by_name: &mut BTreeMap<String, ProviderSkillInfo>,
    plugin_cache: &mut HashMap<PathBuf, Option<String>>,
) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    for entry in entries.flatten() {
        if by_name.len() >= SKILL_SCAN_CAP {
            return true;
        }
        let path = entry.path();
        let entry_file_type = entry.file_type().ok();
        let dir_is_symlink = entry_file_type.map(|ft| ft.is_symlink()).unwrap_or(true);
        let is_dir = if dir_is_symlink {
            path.is_dir()
        } else {
            entry_file_type.is_some_and(|ft| ft.is_dir())
        };
        if !is_dir {
            continue;
        }
        let Some(dir_name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if dir_name.starts_with('.') {
            continue;
        }
        let skill_file = path.join("SKILL.md");
        let Ok(contents) = crate::fs_ext::read_file_bounded(&skill_file, SKILL_FILE_MAX_BYTES)
        else {
            continue;
        };
        let mut front_name = None;
        let mut front_desc = None;
        crate::frontmatter::parse_frontmatter_fields(&contents, |key, value| match key {
            "name" => front_name = Some(value),
            "description" => front_desc = Some(value),
            _ => {}
        });
        let short_name = front_name.unwrap_or(dir_name);
        let plugin_name = (provider == ProviderKind::Codex)
            .then(|| crate::composer_complete::codex_plugin_name_cached(&path, plugin_cache))
            .flatten();
        let (name, effective_source) = match plugin_name.as_deref() {
            Some(plugin) if !short_name.contains(':') => {
                (format!("{plugin}:{short_name}"), "plugin".to_owned())
            }
            _ => (short_name, scope.to_owned()),
        };
        let description = front_desc.unwrap_or_default();
        let display = display_path(&skill_file, home);
        let file_is_symlink = std::fs::symlink_metadata(&skill_file)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(true);
        let editable = matches!(effective_source.as_str(), "user" | "project" | "crossTool")
            && !dir_is_symlink
            && !file_is_symlink;

        by_name
            .entry(name.clone())
            .or_insert_with(|| ProviderSkillInfo {
                slash_invocation: format!("/{name}"),
                native_invocation: native_skill_invocation(provider, &name),
                name,
                description,
                source: effective_source,
                path: Some(display),
                enabled: true,
                editable,
            });
    }
    false
}

// ── MCP servers ────────────────────────────────────────────────────────────

#[derive(Default)]
struct McpDiscoveryErrors(Vec<String>);

impl McpDiscoveryErrors {
    fn push(&mut self, message: impl Into<String>) {
        let message = message.into();
        if !self.0.contains(&message) {
            self.0.push(message);
        }
    }

    fn into_option(self) -> Option<String> {
        (!self.0.is_empty()).then(|| self.0.join("; "))
    }
}

fn read_mcp_config_text(
    provider: ProviderKind,
    path: &Path,
    home: Option<&Path>,
    errors: &mut McpDiscoveryErrors,
) -> Option<String> {
    match crate::fs_ext::read_file_bounded(path, CONFIG_FILE_MAX_BYTES) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            let mut event = launcher_diagnostics::Event::new("provider_inspect.config_read_failed");
            event.provider = Some(provider.id());
            event.operation = Some("read_mcp_config");
            event.describe_error(&err);
            event.warn();
            errors.push(format!(
                "Failed to read {} ({})",
                display_path(path, home),
                err.kind()
            ));
            None
        }
    }
}

fn discover_provider_mcp(
    provider: ProviderKind,
    home: Option<&Path>,
    project_root: Option<&Path>,
    binary: Option<&Path>,
    cwd: &Path,
) -> (Vec<ProviderMcpServer>, Option<String>) {
    let mut servers = Vec::new();
    let mut errors = McpDiscoveryErrors::default();

    match provider {
        ProviderKind::Claude => {
            discover_claude_mcp(home, project_root, &mut servers, &mut errors);
        }
        ProviderKind::Codex => {
            let mut file_servers = Vec::new();
            if let Some(codex_home) = codex_home_dir(home) {
                parse_toml_mcp_table(
                    provider,
                    &codex_home.join("config.toml"),
                    home,
                    "user",
                    &mut file_servers,
                    &mut errors,
                );
            }
            if let Some(binary) = binary
                && let Some(mut cli_servers) = discover_codex_mcp_cli(binary, cwd, &mut errors)
            {
                mark_file_backed_mcp(&mut cli_servers, &file_servers);
                servers.extend(cli_servers);
                servers.extend(file_servers);
            } else {
                servers.extend(file_servers);
            }
        }
        ProviderKind::Cursor => {
            if let Some(home) = home {
                parse_json_mcp_servers(
                    provider,
                    &home.join(".cursor/mcp.json"),
                    &["mcpServers"],
                    Some(home),
                    "user",
                    &mut servers,
                    &mut errors,
                );
            }
            if let Some(project) = project_root {
                parse_json_mcp_servers(
                    provider,
                    &project.join(".cursor/mcp.json"),
                    &["mcpServers"],
                    home,
                    "project",
                    &mut servers,
                    &mut errors,
                );
            }
            if let Some(binary) = binary {
                enrich_cursor_mcp_status(binary, cwd, &mut servers, &mut errors);
            }
        }
        ProviderKind::Antigravity => {
            if let Some(home) = home {
                parse_json_mcp_servers(
                    provider,
                    &home.join(".gemini/antigravity/mcp_config.json"),
                    &["mcpServers"],
                    Some(home),
                    "user",
                    &mut servers,
                    &mut errors,
                );
                parse_json_mcp_servers(
                    provider,
                    &home.join(".gemini/antigravity-cli/settings.json"),
                    &["mcpServers"],
                    Some(home),
                    "user",
                    &mut servers,
                    &mut errors,
                );
            }
            if let Some(binary) = binary {
                discover_agy_mcp_cli(binary, cwd, &mut servers, &mut errors);
            }
        }
        ProviderKind::OpenCode => {
            let mut file_servers = Vec::new();
            if let Some(home) = home {
                parse_opencode_json_mcp(
                    provider,
                    &home.join(".config/opencode/opencode.json"),
                    Some(home),
                    "user",
                    &mut file_servers,
                    &mut errors,
                );
            }
            if let Some(project) = project_root {
                parse_opencode_json_mcp(
                    provider,
                    &project.join("opencode.json"),
                    home,
                    "project",
                    &mut file_servers,
                    &mut errors,
                );
            }
            if let Some(binary) = binary
                && let Some(mut service_servers) =
                    discover_opencode_mcp_api(binary, cwd, &mut errors)
            {
                mark_file_backed_mcp(&mut service_servers, &file_servers);
                servers.extend(service_servers);
            }
            servers.extend(file_servers);
        }
        ProviderKind::Grok => {
            let mut file_servers = Vec::new();
            if let Some(home) = home {
                parse_toml_mcp_table(
                    provider,
                    &home.join(".grok/config.toml"),
                    Some(home),
                    "user",
                    &mut file_servers,
                    &mut errors,
                );
            }
            if let Some(binary) = binary
                && let Some(mut cli_servers) = discover_grok_mcp_cli(binary, cwd, &mut errors)
            {
                mark_file_backed_mcp(&mut cli_servers, &file_servers);
                servers.extend(cli_servers);
                servers.extend(file_servers);
            } else {
                servers.extend(file_servers);
            }
        }
        ProviderKind::Pi => {
            let mut file_servers = Vec::new();
            if let Some(pi_home) = pi_home_dir(home) {
                parse_json_mcp_servers(
                    provider,
                    &pi_home.join("mcp.json"),
                    &["mcpServers"],
                    home,
                    "user",
                    &mut file_servers,
                    &mut errors,
                );
            }
            if let Some(project) = project_root {
                parse_json_mcp_servers(
                    provider,
                    &project.join(".pi/mcp.json"),
                    &["mcpServers"],
                    home,
                    "project",
                    &mut file_servers,
                    &mut errors,
                );
            }
            if let Some(binary) = binary
                && let Some(mut cli_servers) = discover_pi_mcp_cli(binary, cwd, &mut errors)
            {
                mark_file_backed_mcp(&mut cli_servers, &file_servers);
                servers.extend(cli_servers);
            }
            servers.extend(file_servers);
        }
        ProviderKind::OhMyPi => {
            if let Some(home) = home {
                parse_json_mcp_servers(
                    provider,
                    &home.join(".omp/agent/mcp.json"),
                    &["mcpServers"],
                    Some(home),
                    "user",
                    &mut servers,
                    &mut errors,
                );
            }
            if let Some(project) = project_root {
                parse_json_mcp_servers(
                    provider,
                    &project.join(".omp/mcp.json"),
                    &["mcpServers"],
                    home,
                    "project",
                    &mut servers,
                    &mut errors,
                );
            }
        }
        ProviderKind::Amp => {
            if let Some(home) = home {
                parse_json_mcp_servers(
                    provider,
                    &home.join(".config/amp/settings.json"),
                    &["amp.mcpServers"],
                    Some(home),
                    "user",
                    &mut servers,
                    &mut errors,
                );
            }
            if let Some(project) = project_root {
                parse_json_mcp_servers(
                    provider,
                    &project.join(".amp/settings.json"),
                    &["amp.mcpServers"],
                    home,
                    "project",
                    &mut servers,
                    &mut errors,
                );
            }
        }
        ProviderKind::Kimi => {
            if let Some(kimi_home) = kimi_home_dir(home) {
                parse_json_mcp_servers(
                    provider,
                    &kimi_home.join("mcp.json"),
                    &["mcpServers"],
                    home,
                    "user",
                    &mut servers,
                    &mut errors,
                );
            }
            if let Some(home) = home {
                parse_json_mcp_servers(
                    provider,
                    &home.join(".kimi/mcp.json"),
                    &["mcpServers"],
                    Some(home),
                    "user",
                    &mut servers,
                    &mut errors,
                );
            }
            if let Some(project) = project_root {
                parse_json_mcp_servers(
                    provider,
                    &project.join(".kimi/mcp.json"),
                    &["mcpServers"],
                    home,
                    "project",
                    &mut servers,
                    &mut errors,
                );
            }
        }
        ProviderKind::DeepSeek | ProviderKind::Fx => {}
    }

    // Filter out Launcher's internal transient MCP servers and deduplicate.
    servers.retain(|server| !is_launcher_internal_mcp(&server.name));
    let servers = deduplicate_mcp_servers(servers);
    (servers, errors.into_option())
}

fn is_launcher_internal_mcp(name: &str) -> bool {
    matches!(name, "launcher_js_repl" | "launcher_computer_use")
}

/// Annotate CLI/service-reported MCP entries with `editable` and `config_path`
/// whenever the same server exists in a writable local config file, while
/// preserving live runtime status from the CLI.
fn mark_file_backed_mcp(
    live_servers: &mut [ProviderMcpServer],
    file_servers: &[ProviderMcpServer],
) {
    for live in live_servers.iter_mut() {
        let matched = file_servers
            .iter()
            .find(|file| {
                file.name.eq_ignore_ascii_case(&live.name)
                    && (live.scope.is_none() || file.scope == live.scope)
            })
            .or_else(|| {
                file_servers
                    .iter()
                    .find(|file| file.name.eq_ignore_ascii_case(&live.name))
            });
        if let Some(file) = matched {
            live.editable = file.editable;
            live.config_path = file.config_path.clone();
            if live.scope.is_none() {
                live.scope = file.scope.clone();
            }
            if live.target.is_empty() && !file.target.is_empty() {
                live.target = file.target.clone();
            }
            if live.transport == McpTransportKind::Unknown {
                live.transport = file.transport;
            }
        }
    }
}

fn deduplicate_mcp_servers(servers: Vec<ProviderMcpServer>) -> Vec<ProviderMcpServer> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for server in servers {
        let key = (
            server.name.to_ascii_lowercase(),
            server.scope.clone().unwrap_or_default(),
        );
        if seen.insert(key) {
            result.push(server);
        }
    }
    result.sort_by(|a, b| {
        (
            !a.enabled,
            a.name.to_ascii_lowercase(),
            a.scope.clone().unwrap_or_default(),
        )
            .cmp(&(
                !b.enabled,
                b.name.to_ascii_lowercase(),
                b.scope.clone().unwrap_or_default(),
            ))
    });
    result
}

pub(crate) fn claude_disabled_mcp_names(home: Option<&Path>) -> HashSet<String> {
    let mut disabled_names = HashSet::new();
    let Some(config_dir) = claude_config_dir(home) else {
        return disabled_names;
    };
    let settings_path = config_dir.join("settings.json");
    let Ok(text) = crate::fs_ext::read_file_bounded(&settings_path, CONFIG_FILE_MAX_BYTES) else {
        return disabled_names;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        emit_config_parse_failed(ProviderKind::Claude, "parse_claude_settings");
        return disabled_names;
    };
    for name in value
        .get("disabledMcpjsonServers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        disabled_names.insert(name.to_owned());
    }
    disabled_names
}

pub(crate) fn find_claude_project_entry<'a>(
    projects: &'a serde_json::Map<String, Value>,
    project: &Path,
) -> Option<&'a Value> {
    let raw_key = project.to_string_lossy();
    let trimmed_raw = raw_key.trim_end_matches(['/', '\\']);
    if let Some(entry) = projects
        .get(raw_key.as_ref())
        .or_else(|| projects.get(trimmed_raw))
    {
        return Some(entry);
    }
    let canonical = std::fs::canonicalize(project).ok()?;
    let canon_key = canonical.to_string_lossy();
    let trimmed_canon = canon_key.trim_end_matches(['/', '\\']);
    projects
        .get(canon_key.as_ref())
        .or_else(|| projects.get(trimmed_canon))
}

fn discover_claude_mcp(
    home: Option<&Path>,
    project_root: Option<&Path>,
    servers: &mut Vec<ProviderMcpServer>,
    errors: &mut McpDiscoveryErrors,
) {
    let disabled_names = claude_disabled_mcp_names(home);

    if let Some(claude_json) = claude_json_path(home)
        && let Some(text) = read_mcp_config_text(ProviderKind::Claude, &claude_json, home, errors)
    {
        match serde_json::from_str::<Value>(&text) {
            Ok(value) => {
                let source = display_path(&claude_json, home);
                if let Some(map) = value.get("mcpServers").and_then(Value::as_object) {
                    for (name, entry) in map {
                        let is_disabled = disabled_names.contains(name);
                        let mut server = parse_json_mcp_entry(
                            name,
                            entry,
                            &source,
                            "user",
                            !is_disabled,
                            Some(&source),
                        );
                        if is_disabled {
                            server.enabled = false;
                        }
                        servers.push(server);
                    }
                }
                if let Some(project) = project_root
                    && let Some(projects) = value.get("projects").and_then(Value::as_object)
                    && let Some(map) = find_claude_project_entry(projects, project)
                        .and_then(|entry| entry.get("mcpServers"))
                        .and_then(Value::as_object)
                {
                    let project_source = format!("{source} (project)");
                    for (name, entry) in map {
                        let is_disabled = disabled_names.contains(name);
                        let mut server = parse_json_mcp_entry(
                            name,
                            entry,
                            &project_source,
                            "project",
                            !is_disabled,
                            Some(&source),
                        );
                        if is_disabled {
                            server.enabled = false;
                        }
                        servers.push(server);
                    }
                }
            }
            Err(_) => {
                emit_config_parse_failed(ProviderKind::Claude, "parse_mcp_json");
                errors.push(format!(
                    "Failed to parse {}",
                    display_path(&claude_json, home)
                ));
            }
        }
    }

    if let Some(project) = project_root {
        let mcp_json = project.join(".mcp.json");
        if let Some(text) = read_mcp_config_text(ProviderKind::Claude, &mcp_json, home, errors) {
            match serde_json::from_str::<Value>(&text) {
                Ok(value) => {
                    if let Some(map) = value.get("mcpServers").and_then(Value::as_object) {
                        let source = display_path(&mcp_json, home);
                        for (name, entry) in map {
                            let is_disabled = disabled_names.contains(name);
                            let mut server = parse_json_mcp_entry(
                                name,
                                entry,
                                &source,
                                "project",
                                !is_disabled,
                                Some(&source),
                            );
                            if is_disabled {
                                server.enabled = false;
                            }
                            servers.push(server);
                        }
                    }
                }
                Err(_) => {
                    emit_config_parse_failed(ProviderKind::Claude, "parse_mcp_json");
                    errors.push(format!("Failed to parse {}", display_path(&mcp_json, home)));
                }
            }
        }
    }
}

fn emit_mcp_probe_failed(
    provider: ProviderKind,
    operation: &'static str,
    started: Instant,
    cause_hint: &'static str,
) {
    let mut event = launcher_diagnostics::Event::new("provider_inspect.mcp_probe_failed");
    event.provider = Some(provider.id());
    event.operation = Some(operation);
    event.elapsed_ms = Some(started.elapsed().as_millis() as u64);
    event.describe(cause_hint);
    event.warn();
}

fn emit_config_parse_failed(provider: ProviderKind, operation: &'static str) {
    let mut event = launcher_diagnostics::Event::new("provider_inspect.config_parse_failed");
    event.provider = Some(provider.id());
    event.operation = Some(operation);
    event.describe("invalid data");
    event.warn();
}

fn discover_codex_mcp_cli(
    binary: &Path,
    cwd: &Path,
    errors: &mut McpDiscoveryErrors,
) -> Option<Vec<ProviderMcpServer>> {
    let started = Instant::now();
    let mut cmd = crate::command_env::command(binary);
    cmd.args(["mcp", "list", "--json"]).current_dir(cwd);
    let output = match crate::command_env::run_capture(&mut cmd, MCP_CLI_TIMEOUT) {
        Ok(output) => output,
        Err(_) => {
            emit_mcp_probe_failed(ProviderKind::Codex, "mcp_cli_probe", started, "timeout");
            errors.push("codex mcp list timed out or failed to start");
            return None;
        }
    };
    if !output.status.success() {
        emit_mcp_probe_failed(ProviderKind::Codex, "mcp_cli_probe", started, "exited");
        errors.push("codex mcp list exited with an error");
        return None;
    }
    let value: Value = match serde_json::from_slice(&output.stdout) {
        Ok(value) => value,
        Err(_) => {
            emit_mcp_probe_failed(ProviderKind::Codex, "mcp_cli_probe", started, "invalid");
            errors.push("codex mcp list returned unreadable output");
            return None;
        }
    };
    Some(parse_codex_mcp_json(&value))
}

fn parse_codex_mcp_json(value: &Value) -> Vec<ProviderMcpServer> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let name = entry.get("name")?.as_str()?.trim();
            if name.is_empty() {
                return None;
            }
            let enabled = entry
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let transport_obj = entry.get("transport");
            let (transport, target) = parse_transport_object(transport_obj.unwrap_or(entry));
            let status = entry
                .get("disabled_reason")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    entry
                        .get("auth_status")
                        .and_then(Value::as_str)
                        .filter(|status| *status != "unsupported")
                        .map(str::to_owned)
                });
            Some(ProviderMcpServer {
                name: name.to_owned(),
                transport,
                target,
                enabled,
                source: "codex mcp".to_owned(),
                status,
                scope: Some("user".to_owned()),
                editable: false,
                config_path: None,
            })
        })
        .collect()
}

fn discover_grok_mcp_cli(
    binary: &Path,
    cwd: &Path,
    errors: &mut McpDiscoveryErrors,
) -> Option<Vec<ProviderMcpServer>> {
    let started = Instant::now();
    let mut cmd = crate::command_env::command(binary);
    cmd.args(["mcp", "list", "--json"]).current_dir(cwd);
    let output = match crate::command_env::run_capture(&mut cmd, MCP_CLI_TIMEOUT) {
        Ok(output) => output,
        Err(_) => {
            emit_mcp_probe_failed(ProviderKind::Grok, "mcp_cli_probe", started, "timeout");
            errors.push("grok mcp list timed out or failed to start");
            return None;
        }
    };
    if !output.status.success() {
        emit_mcp_probe_failed(ProviderKind::Grok, "mcp_cli_probe", started, "exited");
        errors.push("grok mcp list exited with an error");
        return None;
    }
    let value: Value = match serde_json::from_slice(&output.stdout) {
        Ok(value) => value,
        Err(_) => {
            emit_mcp_probe_failed(ProviderKind::Grok, "mcp_cli_probe", started, "invalid");
            errors.push("grok mcp list returned unreadable output");
            return None;
        }
    };
    Some(parse_grok_mcp_json(&value))
}

fn parse_grok_mcp_json(value: &Value) -> Vec<ProviderMcpServer> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let name = entry.get("name")?.as_str()?.trim();
            if name.is_empty() {
                return None;
            }
            let enabled = entry
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let (transport, target) = parse_transport_object(entry);
            let source = entry
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("grok mcp")
                .to_owned();
            let scope = entry
                .get("scope")
                .and_then(Value::as_str)
                .map(str::to_owned);
            Some(ProviderMcpServer {
                name: name.to_owned(),
                transport,
                target,
                enabled,
                source,
                status: None,
                scope,
                editable: false,
                config_path: None,
            })
        })
        .collect()
}

fn discover_pi_mcp_cli(
    binary: &Path,
    cwd: &Path,
    errors: &mut McpDiscoveryErrors,
) -> Option<Vec<ProviderMcpServer>> {
    let mut cmd = crate::command_env::command(binary);
    let started = Instant::now();
    cmd.args(["mcp", "list", "--json"])
        .env("PI_SKIP_VERSION_CHECK", "1")
        .current_dir(cwd);
    let output = match crate::command_env::run_capture(&mut cmd, MCP_CLI_TIMEOUT) {
        Ok(output) => output,
        Err(_) => {
            emit_mcp_probe_failed(ProviderKind::Pi, "mcp_cli_probe", started, "timeout");
            errors.push("pi mcp list timed out or failed to start");
            return None;
        }
    };
    if !output.status.success() {
        emit_mcp_probe_failed(ProviderKind::Pi, "mcp_cli_probe", started, "exited");
        errors.push("pi mcp list exited with an error");
        return None;
    }
    let value: Value = match serde_json::from_slice(&output.stdout) {
        Ok(value) => value,
        Err(_) => {
            emit_mcp_probe_failed(ProviderKind::Pi, "mcp_cli_probe", started, "invalid");
            errors.push("pi mcp list returned unreadable output");
            return None;
        }
    };
    let entries = value.get("servers").and_then(Value::as_array)?;
    Some(
        entries
            .iter()
            .filter_map(|entry| {
                let name = entry.get("name")?.as_str()?.trim();
                if name.is_empty() {
                    return None;
                }
                let (transport, target) = parse_transport_object(entry);
                let enabled = entry
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let status = entry
                    .get("state")
                    .or_else(|| entry.get("status"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let scope = entry
                    .get("scope")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                Some(ProviderMcpServer {
                    name: name.to_owned(),
                    transport,
                    target,
                    enabled,
                    source: "pi mcp".to_owned(),
                    status,
                    scope,
                    editable: false,
                    config_path: None,
                })
            })
            .collect(),
    )
}

fn discover_opencode_mcp_api(
    binary: &Path,
    cwd: &Path,
    errors: &mut McpDiscoveryErrors,
) -> Option<Vec<ProviderMcpServer>> {
    // Read-only inspection must never spawn an OpenCode background server;
    // attach only to an already-running daemon and fall back to opencode.json.
    let started = Instant::now();
    let canonical = std::fs::canonicalize(cwd).ok()?;
    let service = crate::opencode_service::attached(binary).ok().flatten()?;
    let entries =
        match crate::opencode_api::list_mcp(&service.endpoint(), &canonical.to_string_lossy()) {
            Ok(entries) => entries,
            Err(_) => {
                emit_mcp_probe_failed(
                    ProviderKind::OpenCode,
                    "mcp_api_probe",
                    started,
                    "disconnected",
                );
                errors.push("OpenCode MCP status query failed");
                return None;
            }
        };
    let mut servers = Vec::new();
    for entry in entries {
        let Some(name) = entry
            .get("name")
            .or_else(|| entry.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let config = entry.get("config").unwrap_or(&entry);
        let (transport, target) = parse_transport_object(config);
        let status = entry
            .get("status")
            .and_then(|s| {
                s.as_str()
                    .or_else(|| s.get("status").and_then(Value::as_str))
            })
            .map(str::to_owned);
        let enabled = config
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| status.as_deref() != Some("disabled"));
        servers.push(ProviderMcpServer {
            name: name.to_owned(),
            transport,
            target,
            enabled,
            source: "OpenCode".to_owned(),
            status,
            scope: Some("user".to_owned()),
            editable: false,
            config_path: None,
        });
    }
    Some(servers)
}

fn enrich_cursor_mcp_status(
    binary: &Path,
    cwd: &Path,
    servers: &mut Vec<ProviderMcpServer>,
    errors: &mut McpDiscoveryErrors,
) {
    let started = Instant::now();
    let mut cmd = crate::command_env::command(binary);
    cmd.args(["mcp", "list"]).current_dir(cwd);
    let output = match crate::command_env::run_capture(&mut cmd, MCP_CLI_TIMEOUT) {
        Ok(output) => output,
        Err(_) => {
            emit_mcp_probe_failed(ProviderKind::Cursor, "mcp_cli_probe", started, "timeout");
            errors.push("cursor-agent mcp list timed out or failed to start");
            return;
        }
    };
    if !output.status.success() {
        emit_mcp_probe_failed(ProviderKind::Cursor, "mcp_cli_probe", started, "exited");
        errors.push("cursor-agent mcp list exited with an error");
        return;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut statuses: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((name, status)) = trimmed.split_once(':') {
            let name = name.trim();
            let status = status.trim();
            if !name.is_empty() && !status.is_empty() && !name.contains(' ') {
                statuses.insert(name.to_owned(), status.to_owned());
            }
        }
    }
    for server in servers.iter_mut() {
        if let Some(status) = statuses.remove(&server.name) {
            if status.eq_ignore_ascii_case("disabled") {
                server.enabled = false;
            }
            server.status = Some(status);
        }
    }
    for (name, status) in statuses {
        let enabled = !status.eq_ignore_ascii_case("disabled");
        servers.push(ProviderMcpServer {
            name,
            transport: McpTransportKind::Unknown,
            target: String::new(),
            enabled,
            source: "cursor-agent mcp".to_owned(),
            status: Some(status),
            scope: Some("user".to_owned()),
            editable: false,
            config_path: None,
        });
    }
}

fn discover_agy_mcp_cli(
    binary: &Path,
    cwd: &Path,
    servers: &mut Vec<ProviderMcpServer>,
    errors: &mut McpDiscoveryErrors,
) {
    let started = Instant::now();
    let mut cmd = crate::command_env::command(binary);
    cmd.args(["mcp", "list"]).current_dir(cwd);
    let output = match crate::command_env::run_capture(&mut cmd, MCP_CLI_TIMEOUT) {
        Ok(output) => output,
        Err(_) => {
            emit_mcp_probe_failed(
                ProviderKind::Antigravity,
                "mcp_cli_probe",
                started,
                "timeout",
            );
            errors.push("agy mcp list timed out or failed to start");
            return;
        }
    };
    if !output.status.success() {
        emit_mcp_probe_failed(
            ProviderKind::Antigravity,
            "mcp_cli_probe",
            started,
            "exited",
        );
        errors.push("agy mcp list exited with an error");
        return;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("No MCP")
            || trimmed.starts_with("NAME")
            || trimmed.starts_with("---")
        {
            continue;
        }
        if let Some((name, detail)) = trimmed.split_once(':') {
            let name = name.trim();
            let detail = detail.trim();
            if !name.is_empty() && !name.contains(' ') {
                let enabled = !detail.to_ascii_lowercase().contains("disabled");
                servers.push(ProviderMcpServer {
                    name: name.to_owned(),
                    transport: if detail.starts_with("http://") || detail.starts_with("https://") {
                        McpTransportKind::Http
                    } else {
                        McpTransportKind::Unknown
                    },
                    target: if detail.starts_with("http://") || detail.starts_with("https://") {
                        sanitize_mcp_url(detail)
                    } else {
                        sanitize_stdio_command_target(detail)
                    },
                    enabled,
                    source: "agy mcp".to_owned(),
                    status: None,
                    scope: Some("user".to_owned()),
                    editable: false,
                    config_path: None,
                });
            }
        }
    }
}

fn parse_json_mcp_servers(
    provider: ProviderKind,
    path: &Path,
    key_path: &[&str],
    home: Option<&Path>,
    scope: &str,
    servers: &mut Vec<ProviderMcpServer>,
    errors: &mut McpDiscoveryErrors,
) {
    let Some(text) = read_mcp_config_text(provider, path, home, errors) else {
        return;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        emit_config_parse_failed(provider, "parse_mcp_json");
        errors.push(format!("Failed to parse {}", display_path(path, home)));
        return;
    };
    let mut cursor = &value;
    for key in key_path {
        let Some(next) = cursor.get(*key) else {
            return;
        };
        cursor = next;
    }
    let Some(map) = cursor.as_object() else {
        return;
    };
    let source = display_path(path, home);
    for (name, entry) in map {
        servers.push(parse_json_mcp_entry(
            name,
            entry,
            &source,
            scope,
            true,
            Some(&source),
        ));
    }
}

fn parse_opencode_json_mcp(
    provider: ProviderKind,
    path: &Path,
    home: Option<&Path>,
    scope: &str,
    servers: &mut Vec<ProviderMcpServer>,
    errors: &mut McpDiscoveryErrors,
) {
    let Some(text) = read_mcp_config_text(provider, path, home, errors) else {
        return;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        emit_config_parse_failed(provider, "parse_mcp_json");
        errors.push(format!("Failed to parse {}", display_path(path, home)));
        return;
    };
    let Some(map) = value.get("mcp").and_then(Value::as_object) else {
        return;
    };
    let source = display_path(path, home);
    for (name, entry) in map {
        servers.push(parse_json_mcp_entry(
            name,
            entry,
            &source,
            scope,
            true,
            Some(&source),
        ));
    }
}

fn parse_toml_mcp_table(
    provider: ProviderKind,
    path: &Path,
    home: Option<&Path>,
    scope: &str,
    servers: &mut Vec<ProviderMcpServer>,
    errors: &mut McpDiscoveryErrors,
) {
    let Some(text) = read_mcp_config_text(provider, path, home, errors) else {
        return;
    };
    let Ok(parsed) = toml::from_str::<toml::Value>(&text) else {
        emit_config_parse_failed(provider, "parse_mcp_toml");
        errors.push(format!("Failed to parse {}", display_path(path, home)));
        return;
    };
    // Read only `[mcp_servers]` directly from `toml::Value` so non-JSON TOML
    // values (like `inf`/`nan` floats or datetimes) elsewhere in `config.toml`
    // cannot break MCP inspection.
    let Some(table) = parsed.get("mcp_servers").and_then(toml::Value::as_table) else {
        return;
    };
    let source = display_path(path, home);
    for (name, entry) in table {
        if let Ok(json_entry) = serde_json::to_value(entry) {
            servers.push(parse_json_mcp_entry(
                name,
                &json_entry,
                &source,
                scope,
                true,
                Some(&source),
            ));
        }
    }
}

fn parse_json_mcp_entry(
    name: &str,
    entry: &Value,
    source: &str,
    scope: &str,
    default_enabled: bool,
    config_path: Option<&str>,
) -> ProviderMcpServer {
    let enabled = entry
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            entry
                .get("disabled")
                .and_then(Value::as_bool)
                .map(|disabled| !disabled)
                .unwrap_or(default_enabled)
        });
    let (transport, target) = parse_transport_object(entry);
    ProviderMcpServer {
        name: name.to_owned(),
        transport,
        target,
        enabled,
        source: source.to_owned(),
        status: None,
        scope: Some(scope.to_owned()),
        editable: config_path.is_some(),
        config_path: config_path.map(str::to_owned),
    }
}

fn parse_transport_object(entry: &Value) -> (McpTransportKind, String) {
    let declared_type = entry
        .get("type")
        .or_else(|| entry.get("transport"))
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase);

    if let Some(url) = entry
        .get("url")
        .or_else(|| entry.get("serverUrl"))
        .or_else(|| entry.get("endpoint"))
        .and_then(Value::as_str)
    {
        let transport = match declared_type.as_deref() {
            Some("sse") => McpTransportKind::Sse,
            _ => McpTransportKind::Http,
        };
        return (transport, sanitize_mcp_url(url));
    }

    if let Some(command_array) = entry.get("command").and_then(Value::as_array) {
        let parts = command_array
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();
        return (McpTransportKind::Stdio, sanitize_stdio_args(&parts));
    }

    if let Some(command) = entry.get("command").and_then(Value::as_str) {
        let mut parts = vec![command];
        if let Some(args) = entry.get("args").and_then(Value::as_array) {
            for arg in args.iter().filter_map(Value::as_str) {
                parts.push(arg);
            }
        }
        return (McpTransportKind::Stdio, sanitize_stdio_args(&parts));
    }

    let transport = match declared_type.as_deref() {
        Some("stdio" | "local") => McpTransportKind::Stdio,
        Some("sse") => McpTransportKind::Sse,
        Some("http" | "streamable_http" | "streamable-http" | "remote") => McpTransportKind::Http,
        _ => McpTransportKind::Unknown,
    };
    (transport, String::new())
}

fn is_sensitive_key_name(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "token",
        "secret",
        "key",
        "auth",
        "pass",
        "pwd",
        "jwt",
        "bearer",
        "sig",
        "signature",
        "credential",
        "pat",
        "cookie",
        "session",
        "header",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn looks_like_inline_secret(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.starts_with("sk-")
        || lower.starts_with("ghp_")
        || lower.starts_with("github_pat_")
        || lower.starts_with("bearer ")
        || lower.contains("authorization:")
        || lower.contains("x-api-key:")
}

fn sanitize_stdio_args(parts: &[&str]) -> String {
    let mut sanitized = Vec::with_capacity(parts.len());
    let mut redact_next = false;
    for &part in parts {
        if redact_next {
            sanitized.push("REDACTED".to_owned());
            redact_next = false;
            continue;
        }
        if part.contains("://") {
            sanitized.push(sanitize_mcp_url(part));
            continue;
        }
        if let Some((flag, value)) = part.split_once('=') {
            if is_sensitive_key_name(flag) || looks_like_inline_secret(value) {
                sanitized.push(format!("{flag}=REDACTED"));
            } else if value.contains("://") {
                sanitized.push(format!("{flag}={}", sanitize_mcp_url(value)));
            } else {
                sanitized.push(part.to_owned());
            }
            continue;
        }
        if part.starts_with('-') && is_sensitive_key_name(part) {
            sanitized.push(part.to_owned());
            redact_next = true;
            continue;
        }
        if looks_like_inline_secret(part) {
            sanitized.push("REDACTED".to_owned());
            continue;
        }
        sanitized.push(part.to_owned());
    }
    sanitized.join(" ")
}

fn sanitize_stdio_command_target(raw: &str) -> String {
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.is_empty() {
        String::new()
    } else {
        sanitize_stdio_args(&parts)
    }
}

/// Redact sensitive query parameters, fragments, and embedded credentials from
/// an MCP URL so bearer/API tokens never surface in settings UI or logs.
pub(crate) fn sanitize_mcp_url(raw: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(raw) else {
        // Never return an unparseable URL verbatim — strip authority credentials,
        // query strings, and fragments defensively.
        let without_frag = raw.split('#').next().unwrap_or(raw);
        let without_query = without_frag.split('?').next().unwrap_or(without_frag);
        if let Some((scheme, rest)) = without_query.split_once("://") {
            if let Some((_, host_part)) = rest.split_once('@') {
                return format!("{scheme}://{host_part}");
            }
        }
        return without_query.to_owned();
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
    }
    if parsed.fragment().is_some() {
        parsed.set_fragment(None);
    }
    if parsed.query().is_some() {
        let pairs: Vec<(String, String)> = parsed
            .query_pairs()
            .map(|(k, v)| {
                if is_sensitive_key_name(&k) || looks_like_inline_secret(&v) {
                    (k.into_owned(), "REDACTED".to_owned())
                } else {
                    (k.into_owned(), v.into_owned())
                }
            })
            .collect();
        parsed.query_pairs_mut().clear().extend_pairs(pairs);
    }
    parsed.to_string()
}

pub(crate) fn display_path(path: &Path, home: Option<&Path>) -> String {
    match home.and_then(|home| path.strip_prefix(home).ok()) {
        Some(relative) if relative.as_os_str().is_empty() => "~".to_owned(),
        Some(relative) => format!("~/{}", relative.display()),
        None => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sanitize_mcp_url_redacts_secret_query_params_and_credentials() {
        assert_eq!(
            sanitize_mcp_url("http://localhost:31418/mcp?sc_token=c8e68b2dc9f5&mode=full"),
            "http://localhost:31418/mcp?sc_token=REDACTED&mode=full"
        );
        assert_eq!(
            sanitize_mcp_url("https://user:pass@mcp.example.com/v1?api_key=xyz"),
            "https://mcp.example.com/v1?api_key=REDACTED"
        );
        assert_eq!(
            sanitize_mcp_url("https://mcp.example.com/mcp"),
            "https://mcp.example.com/mcp"
        );
    }

    #[test]
    fn parses_codex_and_grok_mcp_json_shapes() {
        let codex = parse_codex_mcp_json(&json!([
            {
                "name": "context7",
                "enabled": true,
                "transport": {
                    "type": "stdio",
                    "command": "npx",
                    "args": ["-y", "@upstash/context7-mcp"]
                },
                "auth_status": "unsupported"
            },
            {
                "name": "codex_app",
                "enabled": false,
                "disabled_reason": "off",
                "transport": {
                    "type": "streamable_http",
                    "url": "https://example.com/mcp?token=secret123"
                }
            }
        ]));
        assert_eq!(codex.len(), 2);
        assert_eq!(codex[0].name, "context7");
        assert_eq!(codex[0].transport, McpTransportKind::Stdio);
        assert_eq!(codex[0].target, "npx -y @upstash/context7-mcp");
        assert!(codex[0].enabled);
        assert_eq!(codex[0].status, None);
        assert_eq!(codex[1].transport, McpTransportKind::Http);
        assert!(!codex[1].enabled);
        assert!(!codex[1].target.contains("secret123"));

        let grok = parse_grok_mcp_json(&json!([
            {
                "name": "deepwiki",
                "command": "npx",
                "args": ["-y", "mcp-deepwiki@latest"],
                "enabled": true,
                "scope": "user",
                "source": "~/.cursor/mcp.json"
            }
        ]));
        assert_eq!(grok.len(), 1);
        assert_eq!(grok[0].source, "~/.cursor/mcp.json");
        assert_eq!(grok[0].scope.as_deref(), Some("user"));
    }

    #[test]
    fn parses_toml_mcp_table_and_opencode_array_commands() {
        let dir = std::env::temp_dir().join(format!("launcher-inspect-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let toml_path = dir.join("config.toml");
        std::fs::write(
            &toml_path,
            r#"
[mcp_servers.context7]
command = "npx"
args = ["-y", "@upstash/context7-mcp"]

[mcp_servers.disabled_one]
url = "https://mcp.example.com/sse"
type = "sse"
enabled = false
"#,
        )
        .unwrap();
        let mut servers = Vec::new();
        let mut errors = McpDiscoveryErrors::default();
        parse_toml_mcp_table(
            ProviderKind::Codex,
            &toml_path,
            None,
            "user",
            &mut servers,
            &mut errors,
        );
        assert!(errors.into_option().is_none());
        assert_eq!(servers.len(), 2);
        let c7 = servers.iter().find(|s| s.name == "context7").unwrap();
        assert_eq!(c7.transport, McpTransportKind::Stdio);
        assert_eq!(c7.target, "npx -y @upstash/context7-mcp");
        let dis = servers.iter().find(|s| s.name == "disabled_one").unwrap();
        assert_eq!(dis.transport, McpTransportKind::Sse);
        assert!(!dis.enabled);

        let oc_path = dir.join("opencode.json");
        std::fs::write(
            &oc_path,
            r#"{"mcp": {"local_srv": {"type": "local", "command": ["uvx", "mcp-server"]}}}"#,
        )
        .unwrap();
        let mut oc_servers = Vec::new();
        let mut oc_errors = McpDiscoveryErrors::default();
        parse_opencode_json_mcp(
            ProviderKind::OpenCode,
            &oc_path,
            None,
            "project",
            &mut oc_servers,
            &mut oc_errors,
        );
        assert!(oc_errors.into_option().is_none());
        assert_eq!(oc_servers.len(), 1);
        assert_eq!(oc_servers[0].transport, McpTransportKind::Stdio);
        assert_eq!(oc_servers[0].target, "uvx mcp-server");

        // Malformed config populates `mcp_error` without leaking file contents,
        // while a non-existent file stays silent.
        let broken_path = dir.join("broken.json");
        std::fs::write(
            &broken_path,
            r#"{"mcpServers": { "secret": "sk-super-secret" "#,
        )
        .unwrap();
        let mut broken_servers = Vec::new();
        let mut broken_errors = McpDiscoveryErrors::default();
        parse_json_mcp_servers(
            ProviderKind::Cursor,
            &broken_path,
            &["mcpServers"],
            None,
            "project",
            &mut broken_servers,
            &mut broken_errors,
        );
        parse_json_mcp_servers(
            ProviderKind::Cursor,
            &dir.join("does-not-exist.json"),
            &["mcpServers"],
            None,
            "project",
            &mut broken_servers,
            &mut broken_errors,
        );
        let err = broken_errors
            .into_option()
            .expect("malformed JSON should surface mcp_error");
        assert!(err.contains("Failed to parse"));
        assert!(!err.contains("sk-super-secret"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn native_skill_invocation_matches_provider_transport_rules() {
        assert_eq!(
            native_skill_invocation(ProviderKind::Codex, "review").as_deref(),
            Some("$review")
        );
        assert_eq!(
            native_skill_invocation(ProviderKind::Pi, "verify").as_deref(),
            Some("/skill:verify")
        );
        assert_eq!(
            native_skill_invocation(ProviderKind::Claude, "review"),
            None
        );
    }

    #[test]
    fn sanitize_stdio_args_and_urls_redact_secrets_and_fragments() {
        let target = sanitize_stdio_args(&[
            "npx",
            "mcp-remote",
            "https://user:pass@mcp.example.com/sse?api_key=secret123#access_token=abc",
            "--token",
            "ghp_supersecret",
            "--header=Authorization:Bearer tok",
        ]);
        assert!(!target.contains("pass"));
        assert!(!target.contains("secret123"));
        assert!(!target.contains("access_token"));
        assert!(!target.contains("ghp_supersecret"));
        assert!(!target.contains("Bearer tok"));
        assert!(target.contains("REDACTED"));

        // Unparseable URL still strips credentials/query/fragment defensively.
        let malformed = sanitize_mcp_url("https://alice:hunter2@bad host/mcp?token=xyz#frag");
        assert!(!malformed.contains("hunter2"));
        assert!(!malformed.contains("xyz"));
        assert!(!malformed.contains("frag"));
    }
}
