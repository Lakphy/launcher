//! Daemon-discovered platform metadata for a single coding-agent provider:
//! config paths, built-in and custom slash commands, platform-recognized
//! skills, and platform-recognized MCP servers.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::composer::{CommandScope, SlashCommand};
use crate::model::ProviderKind;

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDirectoryInfo {
    /// Human-readable scope key (e.g. "user", "project", "builtin", "crossTool", "launcher").
    pub scope: String,
    /// Path on the daemon host (may be abbreviated with `~` or absolute).
    pub path: String,
    /// Whether the directory currently exists on disk.
    pub exists: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSkillInfo {
    pub name: String,
    pub description: String,
    /// Origin category: "builtin", "user", "project", "plugin", "crossTool", or "cli".
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub path: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Invocation in Launcher's composer (always `/name`).
    pub slash_invocation: String,
    /// Provider-native transport syntax when different from `/name`
    /// (for example `$name` on Codex/Fx or `/skill:name` on Pi/Oh My Pi).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub native_invocation: Option<String>,
    /// Whether this skill is backed by a writable local `SKILL.md` file
    /// (excludes bundled, plugin, CLI-only, and symlinked skills).
    #[serde(default)]
    pub editable: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub enum McpTransportKind {
    Stdio,
    Http,
    Sse,
    Unknown,
}

impl McpTransportKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "HTTP",
            Self::Sse => "SSE",
            Self::Unknown => "MCP",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ProviderMcpServer {
    pub name: String,
    pub transport: McpTransportKind,
    /// Command with arguments (for stdio) or sanitized endpoint URL (for HTTP/SSE).
    pub target: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Config file or service that reported this server.
    pub source: String,
    /// Optional status reported by the provider CLI/service (e.g. "ready", "connected", error).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub status: Option<String>,
    /// Optional scope ("user", "project", "builtin", "plugin").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub scope: Option<String>,
    /// Whether this server entry is backed by a writable local config file.
    #[serde(default)]
    pub editable: bool,
    /// Exact config file path on the daemon host (may use `~`) when editable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub config_path: Option<String>,
}

/// Editable skill document loaded from a local `SKILL.md`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSkillDocument {
    pub name: String,
    pub description: String,
    pub body: String,
    pub scope: String,
    pub path: String,
}

/// Structured MCP server configuration for creating or editing a server entry.
///
/// Custom `Debug` redacts URLs, environment variable values, and HTTP header
/// values so secrets never leak through debug formatting or panic traces.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ProviderMcpConfig {
    pub name: String,
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub config_path: Option<String>,
    pub transport: McpTransportKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub url: Option<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl std::fmt::Debug for ProviderMcpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env_keys: Vec<&str> = self.env.iter().map(|(k, _)| k.as_str()).collect();
        let header_keys: Vec<&str> = self.headers.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("ProviderMcpConfig")
            .field("name", &self.name)
            .field("scope", &self.scope)
            .field("config_path", &self.config_path)
            .field("transport", &self.transport)
            .field("command", &self.command)
            .field("args_len", &self.args.len())
            .field("url", &self.url.as_ref().map(|_| "<redacted>"))
            .field("env_keys", &env_keys)
            .field("header_keys", &header_keys)
            .field("enabled", &self.enabled)
            .finish()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ProviderInspectSnapshot {
    pub provider: ProviderKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub config_dir: Option<String>,
    #[serde(default)]
    pub command_dirs: Vec<ProviderDirectoryInfo>,
    #[serde(default)]
    pub skill_dirs: Vec<ProviderDirectoryInfo>,
    #[serde(default)]
    pub mcp_config_paths: Vec<ProviderDirectoryInfo>,
    /// Built-in, Launcher-bridged, project, and user slash commands (excluding skills).
    #[serde(default)]
    pub commands: Vec<SlashCommand>,
    /// Whether the provider only advertises its full built-in command list once
    /// a live session starts (ACP and Harness drivers).
    #[serde(default)]
    pub commands_session_scoped: bool,
    /// Skills recognized by this agent platform.
    #[serde(default)]
    pub skills: Vec<ProviderSkillInfo>,
    /// MCP servers recognized by this agent platform.
    #[serde(default)]
    pub mcp_servers: Vec<ProviderMcpServer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mcp_error: Option<String>,
}

impl ProviderInspectSnapshot {
    pub fn empty(provider: ProviderKind) -> Self {
        Self {
            provider,
            config_dir: None,
            command_dirs: Vec::new(),
            skill_dirs: Vec::new(),
            mcp_config_paths: Vec::new(),
            commands: Vec::new(),
            commands_session_scoped: provider.commands_are_session_scoped(),
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            mcp_error: None,
        }
    }

    /// Count of non-skill commands of the given scope.
    pub fn command_count_in(&self, scope: CommandScope) -> usize {
        self.commands.iter().filter(|c| c.scope == scope).count()
    }
}
