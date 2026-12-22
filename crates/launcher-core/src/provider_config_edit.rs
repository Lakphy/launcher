//! Safe daemon-side CRUD operations for provider-native skills (`SKILL.md`)
//! and MCP server configurations (JSON and TOML).
//!
//! All paths are validated against the provider's known writable directories
//! or config files before reading or writing, preventing path traversal and
//! protecting bundled, plugin, or symlinked assets from accidental edits.

use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use anyhow::{Context as _, Result, anyhow, bail};
use launcher_protocol::model::ProviderKind;
use launcher_protocol::provider_inspect::{
    McpTransportKind, ProviderMcpConfig, ProviderSkillDocument,
};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use crate::provider_inspect::{
    claude_config_dir, claude_disabled_mcp_names, claude_json_path, display_path,
    find_claude_project_entry, provider_mcp_config_paths, provider_skill_dirs,
};

const MAX_CONFIG_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SKILL_FILE_BYTES: u64 = 1024 * 1024;

/// Serialize config read-modify-write transactions across concurrent daemon
/// request threads so rapid MCP toggles or skill edits cannot clobber each
/// other.
static CONFIG_EDIT_LOCK: Mutex<()> = Mutex::new(());

fn emit_config_event(
    name: &'static str,
    provider: ProviderKind,
    operation: &'static str,
    started: Option<Instant>,
    error: Option<&anyhow::Error>,
) {
    let mut event = launcher_diagnostics::Event::new(name);
    event.provider = Some(provider.id());
    event.operation = Some(operation);
    event.elapsed_ms = started.map(|t| t.elapsed().as_millis() as u64);
    if let Some(error) = error {
        event.describe_error(error.root_cause());
        event.error();
    } else {
        event.emit();
    }
}

fn emit_path_rejected(provider: ProviderKind, operation: &'static str) {
    let mut event = launcher_diagnostics::Event::new("provider_config.path_rejected");
    event.provider = Some(provider.id());
    event.operation = Some(operation);
    event.describe("invalid data");
    event.warn();
}

fn emit_cleanup_failed(provider: ProviderKind, operation: &'static str, error: &anyhow::Error) {
    let mut event = launcher_diagnostics::Event::new("provider_config.cleanup_failed");
    event.provider = Some(provider.id());
    event.operation = Some(operation);
    event.describe_error(error.root_cause());
    event.warn();
}

// ── Skills CRUD ────────────────────────────────────────────────────────────

pub fn read_provider_skill(
    provider: ProviderKind,
    project_root: Option<&Path>,
    raw_path: &str,
) -> Result<ProviderSkillDocument> {
    let home = dirs::home_dir();
    read_provider_skill_with_home(provider, home.as_deref(), project_root, raw_path)
}

pub fn upsert_provider_skill(
    provider: ProviderKind,
    project_root: Option<&Path>,
    scope: &str,
    original_path: Option<&str>,
    name: &str,
    description: &str,
    body: &str,
) -> Result<()> {
    let started = Instant::now();
    let home = dirs::home_dir();
    let result = upsert_provider_skill_with_home(
        provider,
        home.as_deref(),
        project_root,
        scope,
        original_path,
        name,
        description,
        body,
    );
    match &result {
        Ok(()) => emit_config_event(
            "provider_config.edited",
            provider,
            "skill_upsert",
            Some(started),
            None,
        ),
        Err(error) => emit_config_event(
            "provider_config.edit_failed",
            provider,
            "skill_upsert",
            Some(started),
            Some(error),
        ),
    }
    result
}

pub fn delete_provider_skill(
    provider: ProviderKind,
    project_root: Option<&Path>,
    raw_path: &str,
) -> Result<()> {
    let started = Instant::now();
    let home = dirs::home_dir();
    let result = delete_provider_skill_with_home(provider, home.as_deref(), project_root, raw_path);
    match &result {
        Ok(()) => emit_config_event(
            "provider_config.edited",
            provider,
            "skill_delete",
            Some(started),
            None,
        ),
        Err(error) => emit_config_event(
            "provider_config.edit_failed",
            provider,
            "skill_delete",
            Some(started),
            Some(error),
        ),
    }
    result
}

fn read_provider_skill_with_home(
    provider: ProviderKind,
    home: Option<&Path>,
    project_root: Option<&Path>,
    raw_path: &str,
) -> Result<ProviderSkillDocument> {
    let (skill_file, skill_dir, scope) =
        resolve_existing_editable_skill(provider, home, project_root, raw_path, "skill_read")?;
    let contents = crate::fs_ext::read_file_bounded(&skill_file, MAX_SKILL_FILE_BYTES)
        .with_context(|| format!("Failed to read {}", skill_file.display()))?;
    let dir_name = skill_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_owned();
    let mut front_name = None;
    let mut front_desc = None;
    let body = crate::frontmatter::parse_frontmatter_fields(&contents, |key, value| match key {
        "name" => front_name = Some(value),
        "description" => front_desc = Some(value),
        _ => {}
    })
    .to_owned();
    Ok(ProviderSkillDocument {
        name: front_name.unwrap_or(dir_name),
        description: front_desc.unwrap_or_default(),
        body,
        scope,
        path: display_path(&skill_file, home),
    })
}

#[allow(clippy::too_many_arguments)]
fn upsert_provider_skill_with_home(
    provider: ProviderKind,
    home: Option<&Path>,
    project_root: Option<&Path>,
    scope: &str,
    original_path: Option<&str>,
    name: &str,
    description: &str,
    body: &str,
) -> Result<()> {
    let _guard = CONFIG_EDIT_LOCK.lock();
    let slug = validate_skill_slug(name)?;

    if let Some(original_raw) = original_path.filter(|p| !p.trim().is_empty()) {
        let (orig_file, orig_dir, orig_scope) = resolve_existing_editable_skill(
            provider,
            home,
            project_root,
            original_raw,
            "skill_upsert",
        )?;
        if !scope.is_empty() && scope != orig_scope {
            bail!("Cannot move an existing skill across scopes");
        }
        let existing_contents =
            crate::fs_ext::read_file_bounded(&orig_file, MAX_SKILL_FILE_BYTES).ok();
        let rendered = crate::frontmatter::upsert_frontmatter_fields(
            existing_contents.as_deref(),
            &slug,
            description.trim(),
            body,
        );
        let parent_root = orig_dir
            .parent()
            .ok_or_else(|| anyhow!("Skill directory has no parent root"))?;
        let target_dir = parent_root.join(&slug);
        if target_dir != orig_dir {
            let is_case_only_rename = std::fs::symlink_metadata(&target_dir).is_ok()
                && paths_match(&orig_dir, &target_dir);
            if !is_case_only_rename && std::fs::symlink_metadata(&target_dir).is_ok() {
                bail!("A skill named \"{slug}\" already exists in this scope");
            }
            // Rename the directory in place so companion assets (`scripts/`,
            // `references/`, templates, etc.) are preserved intact.
            rename_skill_dir(
                &orig_dir,
                &target_dir,
                parent_root,
                &slug,
                is_case_only_rename,
            )?;
            if let Err(err) = crate::fs_ext::atomic_write_file(
                &target_dir.join("SKILL.md"),
                rendered.as_bytes(),
                false,
            ) {
                // Roll back the directory rename so a write failure never leaves
                // the skill half-renamed on disk.
                let _ = rename_skill_dir(
                    &target_dir,
                    &orig_dir,
                    parent_root,
                    &slug,
                    is_case_only_rename,
                );
                return Err(err).with_context(|| {
                    format!("Failed to save {}", target_dir.join("SKILL.md").display())
                });
            }
        } else {
            crate::fs_ext::atomic_write_file(&orig_file, rendered.as_bytes(), false)
                .with_context(|| format!("Failed to save {}", orig_file.display()))?;
        }
        return Ok(());
    }

    let rendered =
        crate::frontmatter::upsert_frontmatter_fields(None, &slug, description.trim(), body);
    let root = primary_skill_root_for_scope(provider, scope, home, project_root)?;
    let target_dir = root.join(&slug);
    if std::fs::symlink_metadata(&target_dir).is_ok() {
        bail!("A skill named \"{slug}\" already exists in this scope");
    }
    std::fs::create_dir_all(&target_dir)
        .with_context(|| format!("Failed to create {}", target_dir.display()))?;
    crate::fs_ext::atomic_write_file(&target_dir.join("SKILL.md"), rendered.as_bytes(), false)
        .with_context(|| format!("Failed to save {}", target_dir.join("SKILL.md").display()))?;
    Ok(())
}

fn rename_skill_dir(
    from: &Path,
    to: &Path,
    parent_root: &Path,
    slug: &str,
    is_case_only_rename: bool,
) -> Result<()> {
    if is_case_only_rename {
        let staging = parent_root.join(format!(
            ".{slug}.launcher-rename-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::rename(from, &staging)
            .with_context(|| format!("Failed to rename {}", from.display()))?;
        if let Err(err) = std::fs::rename(&staging, to) {
            let _ = std::fs::rename(&staging, from);
            return Err(err).with_context(|| format!("Failed to rename {}", to.display()));
        }
    } else {
        std::fs::rename(from, to)
            .with_context(|| format!("Failed to rename {}", from.display()))?;
    }
    Ok(())
}

fn delete_provider_skill_with_home(
    provider: ProviderKind,
    home: Option<&Path>,
    project_root: Option<&Path>,
    raw_path: &str,
) -> Result<()> {
    let _guard = CONFIG_EDIT_LOCK.lock();
    let (_skill_file, skill_dir, _scope) =
        resolve_existing_editable_skill(provider, home, project_root, raw_path, "skill_delete")?;
    std::fs::remove_dir_all(&skill_dir)
        .with_context(|| format!("Failed to remove {}", skill_dir.display()))?;
    Ok(())
}

fn validate_skill_slug(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Skill name cannot be empty");
    }
    if trimmed.len() > 64 {
        bail!("Skill name is too long (max 64 characters)");
    }
    if trimmed.starts_with('.') || trimmed.contains("..") {
        bail!("Skill name cannot start with '.' or contain '..'");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("Skill name may only contain letters, numbers, '-', '_', and '.'");
    }
    Ok(trimmed.to_owned())
}

fn writable_skill_roots(
    provider: ProviderKind,
    home: Option<&Path>,
    project_root: Option<&Path>,
) -> Vec<(&'static str, PathBuf)> {
    provider_skill_dirs(provider, home, project_root)
        .into_iter()
        .filter(|(scope, _)| matches!(*scope, "user" | "project" | "crossTool"))
        .collect()
}

fn primary_skill_root_for_scope(
    provider: ProviderKind,
    scope: &str,
    home: Option<&Path>,
    project_root: Option<&Path>,
) -> Result<PathBuf> {
    let roots = writable_skill_roots(provider, home, project_root);
    if let Some((_, path)) = roots.iter().find(|(s, _)| *s == scope) {
        return Ok(path.clone());
    }
    // For providers without a dedicated user/project skill folder (e.g. DeepSeek
    // or Amp project scope), fall back to cross-tool `.agents/skills`.
    if scope == "project"
        && let Some(project) = project_root
    {
        return Ok(project.join(".agents/skills"));
    }
    if scope == "user"
        && let Some(home) = home
    {
        return Ok(home.join(".agents/skills"));
    }
    bail!(
        "Scope \"{scope}\" is not available for {}",
        provider.display_name()
    )
}

fn resolve_existing_editable_skill(
    provider: ProviderKind,
    home: Option<&Path>,
    project_root: Option<&Path>,
    raw_path: &str,
    operation: &'static str,
) -> Result<(PathBuf, PathBuf, String)> {
    let expanded = expand_user_path(raw_path, home);
    // Reject any relative/traversal segments before touching the filesystem so
    // lexical `Path::parent()` can never collapse `skills/../SKILL.md`.
    if expanded
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        emit_path_rejected(provider, operation);
        bail!("Skill path cannot contain '.' or '..' traversal segments");
    }
    if expanded.file_name().and_then(|s| s.to_str()) != Some("SKILL.md") {
        emit_path_rejected(provider, operation);
        bail!("Skill path must point to a SKILL.md file");
    }
    let file_meta = std::fs::symlink_metadata(&expanded)
        .with_context(|| format!("Skill file not found: {}", expanded.display()))?;
    if file_meta.file_type().is_symlink() || !file_meta.is_file() {
        emit_path_rejected(provider, operation);
        bail!("Skill file must be a regular non-symlinked file");
    }
    let skill_dir = expanded
        .parent()
        .ok_or_else(|| anyhow!("Invalid skill path"))?
        .to_path_buf();
    let dir_meta = std::fs::symlink_metadata(&skill_dir)
        .with_context(|| format!("Skill directory not found: {}", skill_dir.display()))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        emit_path_rejected(provider, operation);
        bail!("Skill directory must be a regular non-symlinked directory");
    }
    let Some(dir_name) = skill_dir.file_name().and_then(|s| s.to_str()) else {
        emit_path_rejected(provider, operation);
        bail!("Invalid skill directory name");
    };
    if validate_skill_slug(dir_name).is_err() {
        emit_path_rejected(provider, operation);
        bail!("Skill directory name is not editable");
    }
    let canonical_skill_dir = std::fs::canonicalize(&skill_dir)
        .with_context(|| format!("Failed to resolve {}", skill_dir.display()))?;
    let Some(canonical_parent) = canonical_skill_dir.parent() else {
        emit_path_rejected(provider, operation);
        bail!("Invalid skill root");
    };

    for (scope, allowed_root) in writable_skill_roots(provider, home, project_root) {
        let Ok(canonical_allowed) = std::fs::canonicalize(&allowed_root) else {
            continue;
        };
        if canonical_parent == canonical_allowed {
            return Ok((
                canonical_skill_dir.join("SKILL.md"),
                canonical_skill_dir,
                scope.to_owned(),
            ));
        }
    }
    emit_path_rejected(provider, operation);
    bail!(
        "Skill path is outside writable skill directories for {}",
        provider.display_name()
    )
}

// ── MCP CRUD ───────────────────────────────────────────────────────────────

pub fn read_provider_mcp(
    provider: ProviderKind,
    project_root: Option<&Path>,
    name: &str,
    scope: &str,
    config_path: Option<&str>,
) -> Result<ProviderMcpConfig> {
    let home = dirs::home_dir();
    read_provider_mcp_with_home(
        provider,
        home.as_deref(),
        project_root,
        name,
        scope,
        config_path,
    )
}

pub fn upsert_provider_mcp(
    provider: ProviderKind,
    project_root: Option<&Path>,
    original_name: Option<&str>,
    config: &ProviderMcpConfig,
) -> Result<()> {
    let started = Instant::now();
    let home = dirs::home_dir();
    let result = upsert_provider_mcp_with_home(
        provider,
        home.as_deref(),
        project_root,
        original_name,
        config,
    );
    match &result {
        Ok(()) => emit_config_event(
            "provider_config.edited",
            provider,
            "mcp_upsert",
            Some(started),
            None,
        ),
        Err(error) => emit_config_event(
            "provider_config.edit_failed",
            provider,
            "mcp_upsert",
            Some(started),
            Some(error),
        ),
    }
    result
}

pub fn delete_provider_mcp(
    provider: ProviderKind,
    project_root: Option<&Path>,
    name: &str,
    scope: &str,
    config_path: Option<&str>,
) -> Result<()> {
    let started = Instant::now();
    let home = dirs::home_dir();
    let result = delete_provider_mcp_with_home(
        provider,
        home.as_deref(),
        project_root,
        name,
        scope,
        config_path,
    );
    match &result {
        Ok(()) => emit_config_event(
            "provider_config.edited",
            provider,
            "mcp_delete",
            Some(started),
            None,
        ),
        Err(error) => emit_config_event(
            "provider_config.edit_failed",
            provider,
            "mcp_delete",
            Some(started),
            Some(error),
        ),
    }
    result
}

pub fn set_provider_mcp_enabled(
    provider: ProviderKind,
    project_root: Option<&Path>,
    name: &str,
    scope: &str,
    config_path: Option<&str>,
    enabled: bool,
) -> Result<()> {
    let started = Instant::now();
    let home = dirs::home_dir();
    let result = set_provider_mcp_enabled_with_home(
        provider,
        home.as_deref(),
        project_root,
        name,
        scope,
        config_path,
        enabled,
    );
    match &result {
        Ok(()) => emit_config_event(
            "provider_config.edited",
            provider,
            "mcp_toggle",
            Some(started),
            None,
        ),
        Err(error) => emit_config_event(
            "provider_config.edit_failed",
            provider,
            "mcp_toggle",
            Some(started),
            Some(error),
        ),
    }
    result
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum DisableStyle {
    EnabledBool,
    DisabledBool,
    ClaudeSettings,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum McpStorage {
    StandardJson {
        root_key: &'static str,
        url_key: &'static str,
        disable_style: DisableStyle,
        include_type: bool,
    },
    OpenCodeJson,
    Toml {
        headers_key: &'static str,
    },
}

fn mcp_storage_for(provider: ProviderKind) -> Result<McpStorage> {
    match provider {
        ProviderKind::Claude => Ok(McpStorage::StandardJson {
            root_key: "mcpServers",
            url_key: "url",
            disable_style: DisableStyle::ClaudeSettings,
            include_type: true,
        }),
        ProviderKind::Cursor => Ok(McpStorage::StandardJson {
            root_key: "mcpServers",
            url_key: "url",
            disable_style: DisableStyle::DisabledBool,
            include_type: false,
        }),
        ProviderKind::Antigravity => Ok(McpStorage::StandardJson {
            root_key: "mcpServers",
            url_key: "serverUrl",
            disable_style: DisableStyle::DisabledBool,
            include_type: false,
        }),
        ProviderKind::Pi | ProviderKind::OhMyPi | ProviderKind::Kimi => {
            Ok(McpStorage::StandardJson {
                root_key: "mcpServers",
                url_key: "url",
                disable_style: DisableStyle::EnabledBool,
                include_type: false,
            })
        }
        ProviderKind::Amp => Ok(McpStorage::StandardJson {
            root_key: "amp.mcpServers",
            url_key: "url",
            disable_style: DisableStyle::DisabledBool,
            include_type: false,
        }),
        ProviderKind::OpenCode => Ok(McpStorage::OpenCodeJson),
        ProviderKind::Codex => Ok(McpStorage::Toml {
            headers_key: "http_headers",
        }),
        ProviderKind::Grok => Ok(McpStorage::Toml {
            headers_key: "headers",
        }),
        ProviderKind::DeepSeek | ProviderKind::Fx => {
            bail!(
                "{} does not support MCP configuration",
                provider.display_name()
            )
        }
    }
}

fn resolve_mcp_target_file(
    provider: ProviderKind,
    home: Option<&Path>,
    project_root: Option<&Path>,
    scope: &str,
    requested_path: Option<&str>,
) -> Result<(PathBuf, String)> {
    let allowed = provider_mcp_config_paths(provider, home, project_root);
    if let Some(raw) = requested_path.filter(|p| !p.trim().is_empty()) {
        let expanded = expand_user_path(raw, home);
        for (allowed_scope, allowed_path) in &allowed {
            if paths_match(&expanded, allowed_path) {
                let effective_scope = if scope.is_empty() {
                    (*allowed_scope).to_owned()
                } else {
                    scope.to_owned()
                };
                return Ok((allowed_path.clone(), effective_scope));
            }
        }
        bail!(
            "MCP config path is not a recognized config file for {}",
            provider.display_name()
        );
    }

    if let Some((allowed_scope, path)) = allowed.iter().find(|(s, _)| *s == scope) {
        return Ok((path.clone(), (*allowed_scope).to_owned()));
    }
    bail!(
        "MCP scope \"{scope}\" is not supported for {}",
        provider.display_name()
    )
}

fn canonicalize_with_tail(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut tail = Vec::new();
    let mut cursor = path;
    while let Some(name) = cursor.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for segment in tail.into_iter().rev() {
                canon.push(segment);
            }
            return canon;
        }
        cursor = parent;
    }
    path.to_path_buf()
}

fn paths_match(a: &Path, b: &Path) -> bool {
    a == b || canonicalize_with_tail(a) == canonicalize_with_tail(b)
}

fn validate_mcp_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("MCP server name cannot be empty");
    }
    if trimmed.len() > 80 {
        bail!("MCP server name is too long (max 80 characters)");
    }
    if trimmed.chars().any(char::is_whitespace) || trimmed.contains('/') || trimmed.contains('\\') {
        bail!("MCP server name cannot contain spaces or slashes");
    }
    Ok(trimmed.to_owned())
}

fn validate_mcp_config(config: &ProviderMcpConfig) -> Result<()> {
    validate_mcp_name(&config.name)?;
    match config.transport {
        McpTransportKind::Stdio => {
            if config
                .command
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                bail!("Command is required for stdio MCP servers");
            }
        }
        McpTransportKind::Http | McpTransportKind::Sse => {
            let raw_url = config.url.as_deref().map(str::trim).unwrap_or("");
            let parsed = url::Url::parse(raw_url)
                .map_err(|_| anyhow!("A valid http:// or https:// URL is required"))?;
            if !matches!(parsed.scheme(), "http" | "https") || !parsed.has_host() {
                bail!("A valid http:// or https:// URL is required");
            }
        }
        McpTransportKind::Unknown => {
            bail!("Please select a transport type (stdio, HTTP, or SSE)");
        }
    }
    Ok(())
}

fn read_provider_mcp_with_home(
    provider: ProviderKind,
    home: Option<&Path>,
    project_root: Option<&Path>,
    name: &str,
    scope: &str,
    config_path: Option<&str>,
) -> Result<ProviderMcpConfig> {
    let name = validate_mcp_name(name)?;
    let storage = mcp_storage_for(provider)?;
    let (file_path, effective_scope) =
        resolve_mcp_target_file(provider, home, project_root, scope, config_path)?;
    let display = display_path(&file_path, home);

    match storage {
        McpStorage::StandardJson {
            root_key,
            disable_style,
            ..
        } => {
            let root = read_json_object(&file_path)?;
            let entry = claude_or_root_mcp_map(
                &root,
                provider,
                &effective_scope,
                project_root,
                &file_path,
                home,
                root_key,
            )
            .and_then(|map| map.get(&name))
            .ok_or_else(|| anyhow!("MCP server \"{name}\" not found in {display}"))?;
            let claude_disabled = disable_style == DisableStyle::ClaudeSettings
                && claude_disabled_mcp_names(home).contains(&name);
            let mut config =
                json_entry_to_mcp_config(&name, &effective_scope, display, entry, !claude_disabled);
            if claude_disabled {
                config.enabled = false;
            }
            Ok(config)
        }
        McpStorage::OpenCodeJson => {
            let root = read_json_object(&file_path)?;
            let entry = root
                .get("mcp")
                .and_then(Value::as_object)
                .and_then(|map| map.get(&name))
                .ok_or_else(|| anyhow!("MCP server \"{name}\" not found in {display}"))?;
            Ok(opencode_entry_to_mcp_config(
                &name,
                &effective_scope,
                display,
                entry,
            ))
        }
        McpStorage::Toml { .. } => {
            let text = crate::fs_ext::read_file_bounded(&file_path, MAX_CONFIG_FILE_BYTES)
                .with_context(|| format!("Failed to read {}", file_path.display()))?;
            let parsed: toml::Value = toml::from_str(&text)
                .map_err(|_| anyhow!("Invalid TOML in {}", file_path.display()))?;
            let entry_toml = parsed
                .get("mcp_servers")
                .and_then(toml::Value::as_table)
                .and_then(|map| map.get(&name))
                .ok_or_else(|| anyhow!("MCP server \"{name}\" not found in {display}"))?;
            let entry = serde_json::to_value(entry_toml)
                .map_err(|_| anyhow!("Invalid MCP entry in {}", file_path.display()))?;
            Ok(json_entry_to_mcp_config(
                &name,
                &effective_scope,
                display,
                &entry,
                true,
            ))
        }
    }
}

fn upsert_provider_mcp_with_home(
    provider: ProviderKind,
    home: Option<&Path>,
    project_root: Option<&Path>,
    original_name: Option<&str>,
    config: &ProviderMcpConfig,
) -> Result<()> {
    let _guard = CONFIG_EDIT_LOCK.lock();
    validate_mcp_config(config)?;
    let storage = mcp_storage_for(provider)?;
    let (file_path, effective_scope) = resolve_mcp_target_file(
        provider,
        home,
        project_root,
        &config.scope,
        config.config_path.as_deref(),
    )?;
    let name = config.name.trim();
    let old_name = original_name.map(str::trim).filter(|s| !s.is_empty());

    match storage {
        McpStorage::StandardJson {
            root_key,
            url_key,
            disable_style,
            include_type,
        } => {
            let mut root = read_json_object_or_empty(&file_path)?;
            let is_claude_nested_project = provider == ProviderKind::Claude
                && effective_scope == "project"
                && claude_json_path(home).is_some_and(|p| paths_match(&file_path, &p));
            let map = if is_claude_nested_project {
                let project = project_root
                    .ok_or_else(|| anyhow!("No active project for project-scoped Claude MCP"))?;
                let projects = root
                    .entry("projects")
                    .or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
                    .ok_or_else(|| anyhow!("Expected object for `projects` in .claude.json"))?;
                let project_key = existing_claude_project_key(projects, project)
                    .unwrap_or_else(|| project.to_string_lossy().into_owned());
                projects
                    .entry(project_key)
                    .or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
                    .ok_or_else(|| anyhow!("Expected project entry object in .claude.json"))?
                    .entry(root_key)
                    .or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
                    .ok_or_else(|| anyhow!("Expected object for `{root_key}`"))?
            } else {
                root.entry(root_key)
                    .or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
                    .ok_or_else(|| anyhow!("Expected object for `{root_key}`"))?
            };
            if old_name != Some(name) && map.contains_key(name) {
                bail!("An MCP server named \"{name}\" already exists in this config");
            }
            let existing = old_name
                .and_then(|old| {
                    if old == name {
                        map.remove(name)
                    } else {
                        map.remove(old)
                    }
                })
                .and_then(|val| match val {
                    Value::Object(existing_map) => Some(existing_map),
                    _ => None,
                })
                .unwrap_or_default();
            let entry =
                update_standard_json_entry(existing, config, url_key, disable_style, include_type);
            map.insert(name.to_owned(), entry);
            write_json_object(&file_path, &root)?;
            if disable_style == DisableStyle::ClaudeSettings {
                if let Some(old) = old_name
                    && old != name
                    && let Err(err) = set_claude_mcp_disabled(home, old, false)
                {
                    emit_cleanup_failed(provider, "mcp_rename_cleanup", &err);
                }
                set_claude_mcp_disabled(home, name, !config.enabled)?;
            }
            Ok(())
        }
        McpStorage::OpenCodeJson => {
            let mut root = read_json_object_or_empty(&file_path)?;
            let map = root
                .entry("mcp")
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .ok_or_else(|| anyhow!("Expected object for `mcp` in opencode.json"))?;
            if old_name != Some(name) && map.contains_key(name) {
                bail!("An MCP server named \"{name}\" already exists in this config");
            }
            let existing = old_name
                .and_then(|old| {
                    if old == name {
                        map.remove(name)
                    } else {
                        map.remove(old)
                    }
                })
                .and_then(|val| match val {
                    Value::Object(existing_map) => Some(existing_map),
                    _ => None,
                })
                .unwrap_or_default();
            map.insert(
                name.to_owned(),
                update_opencode_json_entry(existing, config),
            );
            write_json_object(&file_path, &root)
        }
        McpStorage::Toml { headers_key } => {
            let mut doc = read_toml_doc_or_empty(&file_path)?;
            if !doc.contains_key("mcp_servers") {
                let mut table = toml_edit::Table::new();
                table.set_implicit(true);
                doc["mcp_servers"] = toml_edit::Item::Table(table);
            }
            let servers_table = doc["mcp_servers"]
                .as_table_like_mut()
                .ok_or_else(|| anyhow!("Expected [mcp_servers] table in config.toml"))?;
            if old_name != Some(name) && servers_table.contains_key(name) {
                bail!("An MCP server named \"{name}\" already exists in config.toml");
            }
            let mut target_item = old_name
                .and_then(|old| {
                    if old == name {
                        servers_table.remove(name)
                    } else {
                        servers_table.remove(old)
                    }
                })
                .filter(|item| item.as_table_like().is_some())
                .unwrap_or_else(|| toml_edit::Item::Table(toml_edit::Table::new()));
            if let Some(tbl) = target_item.as_table_like_mut() {
                update_toml_mcp_table(tbl, config, headers_key);
            }
            servers_table.insert(name, target_item);
            crate::fs_ext::atomic_write_file(&file_path, doc.to_string().as_bytes(), true)
                .with_context(|| format!("Failed to save {}", file_path.display()))
        }
    }
}

fn delete_provider_mcp_with_home(
    provider: ProviderKind,
    home: Option<&Path>,
    project_root: Option<&Path>,
    name: &str,
    scope: &str,
    config_path: Option<&str>,
) -> Result<()> {
    let _guard = CONFIG_EDIT_LOCK.lock();
    let name = validate_mcp_name(name)?;
    let storage = mcp_storage_for(provider)?;
    let (file_path, effective_scope) =
        resolve_mcp_target_file(provider, home, project_root, scope, config_path)?;

    match storage {
        McpStorage::StandardJson {
            root_key,
            disable_style,
            ..
        } => {
            let mut root = read_json_object(&file_path)?;
            let is_claude_nested_project = provider == ProviderKind::Claude
                && effective_scope == "project"
                && claude_json_path(home).is_some_and(|p| paths_match(&file_path, &p));
            let removed = if is_claude_nested_project {
                let project = project_root
                    .ok_or_else(|| anyhow!("No active project for project-scoped Claude MCP"))?;
                root.get_mut("projects")
                    .and_then(Value::as_object_mut)
                    .and_then(|projects| {
                        let key = existing_claude_project_key(projects, project)?;
                        projects.get_mut(&key)
                    })
                    .and_then(Value::as_object_mut)
                    .and_then(|proj| proj.get_mut(root_key))
                    .and_then(Value::as_object_mut)
                    .and_then(|map| map.remove(&name))
                    .is_some()
            } else {
                root.get_mut(root_key)
                    .and_then(Value::as_object_mut)
                    .and_then(|map| map.remove(&name))
                    .is_some()
            };
            if !removed {
                bail!(
                    "MCP server \"{name}\" was not found in {}",
                    file_path.display()
                );
            }
            write_json_object(&file_path, &root)?;
            if disable_style == DisableStyle::ClaudeSettings
                && let Err(err) = set_claude_mcp_disabled(home, &name, false)
            {
                emit_cleanup_failed(provider, "mcp_delete_cleanup", &err);
            }
            Ok(())
        }
        McpStorage::OpenCodeJson => {
            let mut root = read_json_object(&file_path)?;
            let removed = root
                .get_mut("mcp")
                .and_then(Value::as_object_mut)
                .and_then(|map| map.remove(&name))
                .is_some();
            if !removed {
                bail!(
                    "MCP server \"{name}\" was not found in {}",
                    file_path.display()
                );
            }
            write_json_object(&file_path, &root)
        }
        McpStorage::Toml { .. } => {
            let mut doc = read_toml_doc_or_empty(&file_path)?;
            let removed = doc
                .get_mut("mcp_servers")
                .and_then(toml_edit::Item::as_table_like_mut)
                .and_then(|table| table.remove(&name))
                .is_some();
            if !removed {
                bail!(
                    "MCP server \"{name}\" was not found in {}",
                    file_path.display()
                );
            }
            crate::fs_ext::atomic_write_file(&file_path, doc.to_string().as_bytes(), true)
                .with_context(|| format!("Failed to save {}", file_path.display()))
        }
    }
}

fn set_provider_mcp_enabled_with_home(
    provider: ProviderKind,
    home: Option<&Path>,
    project_root: Option<&Path>,
    name: &str,
    scope: &str,
    config_path: Option<&str>,
    enabled: bool,
) -> Result<()> {
    let _guard = CONFIG_EDIT_LOCK.lock();
    let name = validate_mcp_name(name)?;
    let storage = mcp_storage_for(provider)?;
    let (file_path, effective_scope) =
        resolve_mcp_target_file(provider, home, project_root, scope, config_path)?;

    if matches!(
        storage,
        McpStorage::StandardJson {
            disable_style: DisableStyle::ClaudeSettings,
            ..
        }
    ) {
        if file_path.exists()
            && let Ok(root) = read_json_object(&file_path)
            && claude_or_root_mcp_map(
                &root,
                provider,
                &effective_scope,
                project_root,
                &file_path,
                home,
                "mcpServers",
            )
            .and_then(|map| map.get(&name))
            .is_none()
        {
            bail!(
                "MCP server \"{name}\" was not found in {}",
                file_path.display()
            );
        }
        return set_claude_mcp_disabled(home, &name, !enabled);
    }

    match storage {
        McpStorage::StandardJson {
            root_key,
            disable_style,
            ..
        } => {
            let mut root = read_json_object(&file_path)?;
            let entry = root
                .get_mut(root_key)
                .and_then(Value::as_object_mut)
                .and_then(|map| map.get_mut(&name))
                .and_then(Value::as_object_mut)
                .ok_or_else(|| anyhow!("MCP server \"{name}\" not found"))?;
            match disable_style {
                DisableStyle::EnabledBool => {
                    entry.remove("disabled");
                    entry.insert("enabled".to_owned(), Value::Bool(enabled));
                }
                DisableStyle::DisabledBool => {
                    entry.remove("enabled");
                    if enabled {
                        entry.remove("disabled");
                    } else {
                        entry.insert("disabled".to_owned(), Value::Bool(true));
                    }
                }
                DisableStyle::ClaudeSettings => unreachable!(),
            }
            write_json_object(&file_path, &root)
        }
        McpStorage::OpenCodeJson => {
            let mut root = read_json_object(&file_path)?;
            let entry = root
                .get_mut("mcp")
                .and_then(Value::as_object_mut)
                .and_then(|map| map.get_mut(&name))
                .and_then(Value::as_object_mut)
                .ok_or_else(|| anyhow!("MCP server \"{name}\" not found"))?;
            entry.insert("enabled".to_owned(), Value::Bool(enabled));
            write_json_object(&file_path, &root)
        }
        McpStorage::Toml { .. } => {
            let mut doc = read_toml_doc_or_empty(&file_path)?;
            let table = doc
                .get_mut("mcp_servers")
                .and_then(toml_edit::Item::as_table_like_mut)
                .and_then(|servers| servers.get_mut(&name))
                .and_then(toml_edit::Item::as_table_like_mut)
                .ok_or_else(|| anyhow!("MCP server \"{name}\" not found in config.toml"))?;
            table.remove("disabled");
            table.insert("enabled", toml_edit::value(enabled));
            crate::fs_ext::atomic_write_file(&file_path, doc.to_string().as_bytes(), true)
                .with_context(|| format!("Failed to save {}", file_path.display()))
        }
    }
}

fn existing_claude_project_key(projects: &Map<String, Value>, project: &Path) -> Option<String> {
    let raw_key = project.to_string_lossy();
    let trimmed_raw = raw_key.trim_end_matches(['/', '\\']);
    if projects.contains_key(raw_key.as_ref()) {
        return Some(raw_key.into_owned());
    }
    if projects.contains_key(trimmed_raw) {
        return Some(trimmed_raw.to_owned());
    }
    let canonical = std::fs::canonicalize(project).ok()?;
    let canon_key = canonical.to_string_lossy();
    let trimmed_canon = canon_key.trim_end_matches(['/', '\\']);
    if projects.contains_key(canon_key.as_ref()) {
        return Some(canon_key.into_owned());
    }
    if projects.contains_key(trimmed_canon) {
        return Some(trimmed_canon.to_owned());
    }
    None
}

fn claude_or_root_mcp_map<'a>(
    root: &'a Map<String, Value>,
    provider: ProviderKind,
    scope: &str,
    project_root: Option<&Path>,
    file_path: &Path,
    home: Option<&Path>,
    root_key: &str,
) -> Option<&'a Map<String, Value>> {
    if provider == ProviderKind::Claude
        && scope == "project"
        && claude_json_path(home).is_some_and(|p| paths_match(file_path, &p))
    {
        let project = project_root?;
        return root
            .get("projects")
            .and_then(Value::as_object)
            .and_then(|projects| find_claude_project_entry(projects, project))
            .and_then(Value::as_object)
            .and_then(|proj| proj.get(root_key))
            .and_then(Value::as_object);
    }
    root.get(root_key).and_then(Value::as_object)
}

fn set_claude_mcp_disabled(home: Option<&Path>, name: &str, disabled: bool) -> Result<()> {
    let dir =
        claude_config_dir(home).ok_or_else(|| anyhow!("Could not locate Claude config dir"))?;
    let settings_path = dir.join("settings.json");
    if !disabled && !settings_path.exists() {
        return Ok(());
    }
    let mut root = read_json_object_or_empty(&settings_path)?;
    let list = root
        .entry("disabledMcpjsonServers")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| anyhow!("Expected array for disabledMcpjsonServers"))?;
    let exists = list.iter().any(|v| v.as_str() == Some(name));
    if disabled == exists {
        return Ok(());
    }
    if disabled {
        list.push(Value::String(name.to_owned()));
    } else {
        list.retain(|v| v.as_str() != Some(name));
    }
    write_json_object(&settings_path, &root)
}

fn json_entry_to_mcp_config(
    name: &str,
    scope: &str,
    config_path: String,
    entry: &Value,
    default_enabled: bool,
) -> ProviderMcpConfig {
    let enabled = entry
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            entry
                .get("disabled")
                .and_then(Value::as_bool)
                .map(|d| !d)
                .unwrap_or(default_enabled)
        });
    let declared_type = entry
        .get("type")
        .or_else(|| entry.get("transport"))
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase);
    let url = entry
        .get("url")
        .or_else(|| entry.get("serverUrl"))
        .or_else(|| entry.get("endpoint"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let command = entry
        .get("command")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let args = entry
        .get("args")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let env = extract_kv_pairs(entry.get("env").or_else(|| entry.get("environment")));
    let headers = extract_kv_pairs(entry.get("headers").or_else(|| entry.get("http_headers")));

    let transport = if url.is_some() {
        if declared_type.as_deref() == Some("sse") {
            McpTransportKind::Sse
        } else {
            McpTransportKind::Http
        }
    } else {
        McpTransportKind::Stdio
    };

    ProviderMcpConfig {
        name: name.to_owned(),
        scope: scope.to_owned(),
        config_path: Some(config_path),
        transport,
        command,
        args,
        url,
        env,
        headers,
        enabled,
    }
}

fn opencode_entry_to_mcp_config(
    name: &str,
    scope: &str,
    config_path: String,
    entry: &Value,
) -> ProviderMcpConfig {
    let enabled = entry
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let env = extract_kv_pairs(entry.get("environment").or_else(|| entry.get("env")));
    let headers = extract_kv_pairs(entry.get("headers"));
    if let Some(url) = entry.get("url").and_then(Value::as_str) {
        let transport = if entry
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.eq_ignore_ascii_case("sse"))
        {
            McpTransportKind::Sse
        } else {
            McpTransportKind::Http
        };
        return ProviderMcpConfig {
            name: name.to_owned(),
            scope: scope.to_owned(),
            config_path: Some(config_path),
            transport,
            command: None,
            args: Vec::new(),
            url: Some(url.to_owned()),
            env,
            headers,
            enabled,
        };
    }

    let (command, args) = if let Some(cmd_arr) = entry.get("command").and_then(Value::as_array) {
        let mut iter = cmd_arr.iter().filter_map(Value::as_str).map(str::to_owned);
        (iter.next(), iter.collect())
    } else {
        (
            entry
                .get("command")
                .and_then(Value::as_str)
                .map(str::to_owned),
            entry
                .get("args")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
        )
    };
    ProviderMcpConfig {
        name: name.to_owned(),
        scope: scope.to_owned(),
        config_path: Some(config_path),
        transport: McpTransportKind::Stdio,
        command,
        args,
        url: None,
        env,
        headers,
        enabled,
    }
}

/// Update an existing standard JSON MCP entry in place so provider-specific
/// fields that `ProviderMcpConfig` does not model (`cwd`, `timeout`, `oauth`,
/// `autoApprove`, etc.) are preserved across edits.
fn update_standard_json_entry(
    mut map: Map<String, Value>,
    config: &ProviderMcpConfig,
    url_key: &str,
    disable_style: DisableStyle,
    include_type: bool,
) -> Value {
    match config.transport {
        McpTransportKind::Stdio => {
            for key in ["url", "serverUrl", "endpoint", "headers", "http_headers"] {
                map.remove(key);
            }
            if include_type {
                map.insert("type".to_owned(), Value::String("stdio".to_owned()));
            } else {
                map.remove("type");
            }
            if let Some(cmd) = config.command.as_deref().map(str::trim) {
                map.insert("command".to_owned(), Value::String(cmd.to_owned()));
            }
            if config.args.is_empty() {
                map.remove("args");
            } else {
                map.insert(
                    "args".to_owned(),
                    Value::Array(config.args.iter().cloned().map(Value::String).collect()),
                );
            }
            let env_json = kv_pairs_to_json(&config.env);
            if env_json.as_object().is_none_or(Map::is_empty) {
                map.remove("env");
            } else {
                map.insert("env".to_owned(), env_json);
            }
        }
        McpTransportKind::Http | McpTransportKind::Sse => {
            for key in ["command", "args", "env"] {
                map.remove(key);
            }
            for key in ["url", "serverUrl", "endpoint"] {
                if key != url_key {
                    map.remove(key);
                }
            }
            if include_type || config.transport == McpTransportKind::Sse {
                let kind = if config.transport == McpTransportKind::Sse {
                    "sse"
                } else {
                    "http"
                };
                map.insert("type".to_owned(), Value::String(kind.to_owned()));
            } else {
                map.remove("type");
            }
            if let Some(url) = config.url.as_deref().map(str::trim) {
                map.insert(url_key.to_owned(), Value::String(url.to_owned()));
            }
            let headers_json = kv_pairs_to_json(&config.headers);
            if headers_json.as_object().is_none_or(Map::is_empty) {
                map.remove("headers");
            } else {
                map.insert("headers".to_owned(), headers_json);
            }
        }
        McpTransportKind::Unknown => {}
    }
    match disable_style {
        DisableStyle::EnabledBool => {
            map.remove("disabled");
            if config.enabled {
                map.remove("enabled");
            } else {
                map.insert("enabled".to_owned(), Value::Bool(false));
            }
        }
        DisableStyle::DisabledBool => {
            map.remove("enabled");
            if config.enabled {
                map.remove("disabled");
            } else {
                map.insert("disabled".to_owned(), Value::Bool(true));
            }
        }
        DisableStyle::ClaudeSettings => {
            map.remove("enabled");
            map.remove("disabled");
        }
    }
    Value::Object(map)
}

fn update_opencode_json_entry(mut map: Map<String, Value>, config: &ProviderMcpConfig) -> Value {
    match config.transport {
        McpTransportKind::Stdio => {
            for key in ["url", "headers"] {
                map.remove(key);
            }
            map.insert("type".to_owned(), Value::String("local".to_owned()));
            let mut command = Vec::new();
            if let Some(cmd) = config
                .command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                command.push(Value::String(cmd.to_owned()));
            }
            command.extend(config.args.iter().cloned().map(Value::String));
            map.insert("command".to_owned(), Value::Array(command));
            let env_json = kv_pairs_to_json(&config.env);
            if env_json.as_object().is_none_or(Map::is_empty) {
                map.remove("environment");
            } else {
                map.insert("environment".to_owned(), env_json);
            }
        }
        McpTransportKind::Http | McpTransportKind::Sse => {
            for key in ["command", "environment"] {
                map.remove(key);
            }
            map.insert("type".to_owned(), Value::String("remote".to_owned()));
            if let Some(url) = config.url.as_deref().map(str::trim) {
                map.insert("url".to_owned(), Value::String(url.to_owned()));
            }
            let headers_json = kv_pairs_to_json(&config.headers);
            if headers_json.as_object().is_none_or(Map::is_empty) {
                map.remove("headers");
            } else {
                map.insert("headers".to_owned(), headers_json);
            }
        }
        McpTransportKind::Unknown => {}
    }
    map.insert("enabled".to_owned(), Value::Bool(config.enabled));
    Value::Object(map)
}

/// Update a TOML `[mcp_servers.<name>]` table in place so unknown keys
/// (`startup_timeout_sec`, `bearer_token_env_var`, `enabled_tools`, inline
/// comments, etc.) survive edits.
fn update_toml_mcp_table(
    table: &mut dyn toml_edit::TableLike,
    config: &ProviderMcpConfig,
    headers_key: &str,
) {
    match config.transport {
        McpTransportKind::Stdio => {
            for key in ["url", "type", "headers", "http_headers"] {
                table.remove(key);
            }
            if let Some(cmd) = config.command.as_deref().map(str::trim) {
                table.insert("command", toml_edit::value(cmd));
            }
            if config.args.is_empty() {
                table.remove("args");
            } else {
                let mut arr = toml_edit::Array::new();
                for arg in &config.args {
                    arr.push(arg.as_str());
                }
                table.insert("args", toml_edit::value(arr));
            }
            let mut env_tbl = toml_edit::InlineTable::new();
            for (k, v) in &config.env {
                let key = k.trim();
                if !key.is_empty() {
                    env_tbl.insert(key, v.as_str().into());
                }
            }
            if env_tbl.is_empty() {
                table.remove("env");
            } else {
                table.insert("env", toml_edit::value(env_tbl));
            }
        }
        McpTransportKind::Http | McpTransportKind::Sse => {
            for key in ["command", "args", "env"] {
                table.remove(key);
            }
            if let Some(url) = config.url.as_deref().map(str::trim) {
                table.insert("url", toml_edit::value(url));
            }
            if config.transport == McpTransportKind::Sse {
                table.insert("type", toml_edit::value("sse"));
            } else {
                table.remove("type");
            }
            let mut hdr_tbl = toml_edit::InlineTable::new();
            for (k, v) in &config.headers {
                let key = k.trim();
                if !key.is_empty() {
                    hdr_tbl.insert(key, v.as_str().into());
                }
            }
            if hdr_tbl.is_empty() {
                table.remove(headers_key);
            } else {
                table.insert(headers_key, toml_edit::value(hdr_tbl));
            }
        }
        McpTransportKind::Unknown => {}
    }
    table.remove("disabled");
    if config.enabled {
        table.remove("enabled");
    } else {
        table.insert("enabled", toml_edit::value(false));
    }
}

fn extract_kv_pairs(value: Option<&Value>) -> Vec<(String, String)> {
    let Some(map) = value.and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut pairs: Vec<(String, String)> = map
        .iter()
        .filter_map(|(k, v)| {
            let val = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => return None,
            };
            Some((k.clone(), val))
        })
        .collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    pairs
}

fn kv_pairs_to_json(pairs: &[(String, String)]) -> Value {
    let mut map = Map::new();
    for (k, v) in pairs {
        let key = k.trim();
        if !key.is_empty() {
            map.insert(key.to_owned(), Value::String(v.clone()));
        }
    }
    Value::Object(map)
}

// ── File I/O helpers ───────────────────────────────────────────────────────

fn expand_user_path(raw: &str, home: Option<&Path>) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
        && let Some(home) = home
    {
        return home.join(rest);
    }
    if trimmed == "~"
        && let Some(home) = home
    {
        return home.to_path_buf();
    }
    PathBuf::from(trimmed)
}

fn read_json_object(path: &Path) -> Result<Map<String, Value>> {
    let text = crate::fs_ext::read_file_bounded(path, MAX_CONFIG_FILE_BYTES)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Map::new());
    }
    let value: Value = serde_json::from_str(trimmed)
        .map_err(|_| anyhow!("Invalid JSON syntax in {}", path.display()))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => bail!("Expected a JSON object at top level of {}", path.display()),
    }
}

fn read_json_object_or_empty(path: &Path) -> Result<Map<String, Value>> {
    if !path.exists() {
        return Ok(Map::new());
    }
    read_json_object(path)
}

fn write_json_object(path: &Path, map: &Map<String, Value>) -> Result<()> {
    let mut rendered = serde_json::to_string_pretty(&json!(map))?;
    rendered.push('\n');
    crate::fs_ext::atomic_write_file(path, rendered.as_bytes(), true)
        .with_context(|| format!("Failed to save {}", path.display()))
}

fn read_toml_doc_or_empty(path: &Path) -> Result<toml_edit::DocumentMut> {
    if !path.exists() {
        return Ok(toml_edit::DocumentMut::new());
    }
    let text = crate::fs_ext::read_file_bounded(path, MAX_CONFIG_FILE_BYTES)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    text.parse::<toml_edit::DocumentMut>()
        .map_err(|_| anyhow!("Invalid TOML syntax in {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn skill_crud_create_read_update_rename_delete_and_guard_traversal() {
        let root = temp_root("launcher-skill-crud");
        let home = root.join("home");
        let project = root.join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();

        // Create
        upsert_provider_skill_with_home(
            ProviderKind::Claude,
            Some(&home),
            Some(&project),
            "project",
            None,
            "deploy-check",
            "Verify release steps: staging & prod",
            "# Steps\n\n1. Run tests\n",
        )
        .unwrap();

        let skill_file = project.join(".claude/skills/deploy-check/SKILL.md");
        assert!(skill_file.exists());

        // Read
        let doc = read_provider_skill_with_home(
            ProviderKind::Claude,
            Some(&home),
            Some(&project),
            &skill_file.to_string_lossy(),
        )
        .unwrap();
        assert_eq!(doc.name, "deploy-check");
        assert_eq!(doc.description, "Verify release steps: staging & prod");
        assert_eq!(doc.body, "# Steps\n\n1. Run tests\n");
        assert_eq!(doc.scope, "project");

        // Update + Rename
        upsert_provider_skill_with_home(
            ProviderKind::Claude,
            Some(&home),
            Some(&project),
            "project",
            Some(&doc.path),
            "release-check",
            "Updated desc",
            "New body",
        )
        .unwrap();
        assert!(!project.join(".claude/skills/deploy-check").exists());
        let renamed_file = project.join(".claude/skills/release-check/SKILL.md");
        assert!(renamed_file.exists());

        // Reject path traversal outside writable skill roots
        let outside = root.join("outside/SKILL.md");
        std::fs::create_dir_all(outside.parent().unwrap()).unwrap();
        std::fs::write(&outside, "---\nname: bad\n---\n").unwrap();
        assert!(
            delete_provider_skill_with_home(
                ProviderKind::Claude,
                Some(&home),
                Some(&project),
                &outside.to_string_lossy(),
            )
            .is_err()
        );

        // Delete
        delete_provider_skill_with_home(
            ProviderKind::Claude,
            Some(&home),
            Some(&project),
            &renamed_file.to_string_lossy(),
        )
        .unwrap();
        assert!(!project.join(".claude/skills/release-check").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_crud_preserves_toml_comments_for_codex() {
        let root = temp_root("launcher-mcp-toml");
        let home = root.join("home");
        let codex_dir = home.join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        let config_path = codex_dir.join("config.toml");
        std::fs::write(
            &config_path,
            "# User comment must survive\nmodel = \"gpt-5.4\"\n",
        )
        .unwrap();

        let cfg = ProviderMcpConfig {
            name: "context7".into(),
            scope: "user".into(),
            config_path: Some(config_path.to_string_lossy().into_owned()),
            transport: McpTransportKind::Stdio,
            command: Some("npx".into()),
            args: vec!["-y".into(), "@upstash/context7-mcp".into()],
            url: None,
            env: vec![("API_KEY".into(), "test123".into())],
            headers: Vec::new(),
            enabled: true,
        };
        upsert_provider_mcp_with_home(ProviderKind::Codex, Some(&home), None, None, &cfg).unwrap();

        let text = std::fs::read_to_string(&config_path).unwrap();
        assert!(text.contains("# User comment must survive"));
        assert!(text.contains("model = \"gpt-5.4\""));

        let loaded = read_provider_mcp_with_home(
            ProviderKind::Codex,
            Some(&home),
            None,
            "context7",
            "user",
            Some(&config_path.to_string_lossy()),
        )
        .unwrap();
        assert_eq!(loaded.command.as_deref(), Some("npx"));
        assert_eq!(loaded.args, vec!["-y", "@upstash/context7-mcp"]);
        assert_eq!(loaded.env, vec![("API_KEY".into(), "test123".into())]);
        assert!(loaded.enabled);

        set_provider_mcp_enabled_with_home(
            ProviderKind::Codex,
            Some(&home),
            None,
            "context7",
            "user",
            Some(&config_path.to_string_lossy()),
            false,
        )
        .unwrap();
        let disabled = read_provider_mcp_with_home(
            ProviderKind::Codex,
            Some(&home),
            None,
            "context7",
            "user",
            Some(&config_path.to_string_lossy()),
        )
        .unwrap();
        assert!(!disabled.enabled);

        delete_provider_mcp_with_home(
            ProviderKind::Codex,
            Some(&home),
            None,
            "context7",
            "user",
            Some(&config_path.to_string_lossy()),
        )
        .unwrap();
        let after_delete = std::fs::read_to_string(&config_path).unwrap();
        assert!(after_delete.contains("# User comment must survive"));
        assert!(!after_delete.contains("context7"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_crud_handles_opencode_and_standard_json_formats() {
        let root = temp_root("launcher-mcp-json");
        let home = root.join("home");
        let project = root.join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();

        // OpenCode local + remote
        let oc_cfg = ProviderMcpConfig {
            name: "local_tools".into(),
            scope: "project".into(),
            config_path: None,
            transport: McpTransportKind::Stdio,
            command: Some("uvx".into()),
            args: vec!["mcp-server".into()],
            url: None,
            env: vec![("DEBUG".into(), "1".into())],
            headers: Vec::new(),
            enabled: true,
        };
        upsert_provider_mcp_with_home(
            ProviderKind::OpenCode,
            Some(&home),
            Some(&project),
            None,
            &oc_cfg,
        )
        .unwrap();
        let loaded = read_provider_mcp_with_home(
            ProviderKind::OpenCode,
            Some(&home),
            Some(&project),
            "local_tools",
            "project",
            None,
        )
        .unwrap();
        assert_eq!(loaded.command.as_deref(), Some("uvx"));
        assert_eq!(loaded.args, vec!["mcp-server"]);
        assert_eq!(loaded.env, vec![("DEBUG".into(), "1".into())]);

        // Cursor HTTP with disabled toggle
        let cursor_cfg = ProviderMcpConfig {
            name: "deepwiki".into(),
            scope: "user".into(),
            config_path: None,
            transport: McpTransportKind::Http,
            command: None,
            args: Vec::new(),
            url: Some("https://mcp.deepwiki.com/mcp".into()),
            env: Vec::new(),
            headers: vec![("Authorization".into(), "Bearer xyz".into())],
            enabled: true,
        };
        upsert_provider_mcp_with_home(
            ProviderKind::Cursor,
            Some(&home),
            Some(&project),
            None,
            &cursor_cfg,
        )
        .unwrap();
        set_provider_mcp_enabled_with_home(
            ProviderKind::Cursor,
            Some(&home),
            Some(&project),
            "deepwiki",
            "user",
            None,
            false,
        )
        .unwrap();
        let cursor_loaded = read_provider_mcp_with_home(
            ProviderKind::Cursor,
            Some(&home),
            Some(&project),
            "deepwiki",
            "user",
            None,
        )
        .unwrap();
        assert!(!cursor_loaded.enabled);
        assert_eq!(
            cursor_loaded.url.as_deref(),
            Some("https://mcp.deepwiki.com/mcp")
        );
        assert_eq!(
            cursor_loaded.headers,
            vec![("Authorization".into(), "Bearer xyz".into())]
        );

        // Collision on create must fail instead of silently overwriting.
        assert!(
            upsert_provider_mcp_with_home(
                ProviderKind::Cursor,
                Some(&home),
                Some(&project),
                None,
                &cursor_cfg,
            )
            .is_err()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn skill_traversal_via_parent_dotdot_is_rejected_and_rename_preserves_companions() {
        let root = temp_root("launcher-skill-security");
        let home = root.join("home");
        let skills_dir = home.join(".claude/skills");
        std::fs::create_dir_all(&skills_dir).unwrap();
        let parent_skill = home.join(".claude/SKILL.md");
        std::fs::write(&parent_skill, "---\nname: parent\n---\n").unwrap();

        let traversal_path = format!("{}/../SKILL.md", skills_dir.display());
        assert!(
            delete_provider_skill_with_home(
                ProviderKind::Claude,
                Some(&home),
                None,
                &traversal_path
            )
            .is_err()
        );
        assert!(parent_skill.exists(), "~/.claude must NEVER be deleted!");

        let orig_dir = skills_dir.join("my-skill");
        std::fs::create_dir_all(orig_dir.join("scripts")).unwrap();
        std::fs::write(
            orig_dir.join("SKILL.md"),
            "---\nname: my-skill\ndescription: Original\nallowed-tools: [Bash]\n---\n\nBody\n",
        )
        .unwrap();
        std::fs::write(orig_dir.join("scripts/helper.sh"), "#!/bin/sh\necho hi\n").unwrap();

        upsert_provider_skill_with_home(
            ProviderKind::Claude,
            Some(&home),
            None,
            "user",
            Some(&orig_dir.join("SKILL.md").to_string_lossy()),
            "renamed-skill",
            "Updated:",
            "New body",
        )
        .unwrap();

        let renamed_dir = skills_dir.join("renamed-skill");
        assert!(
            renamed_dir.join("scripts/helper.sh").exists(),
            "companion files must survive skill rename"
        );
        let updated_md = std::fs::read_to_string(renamed_dir.join("SKILL.md")).unwrap();
        assert!(
            updated_md.contains("allowed-tools: [Bash]"),
            "unknown frontmatter fields must be preserved"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_update_preserves_unknown_provider_fields_in_json_and_toml() {
        let root = temp_root("launcher-mcp-preserve");
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let codex_toml = home.join(".codex/config.toml");
        std::fs::write(
            &codex_toml,
            r#"
[mcp_servers.docs]
command = "npx"
args = ["-y", "old-pkg"]
startup_timeout_sec = 30
bearer_token_env_var = "DOCS_TOKEN"
"#,
        )
        .unwrap();

        let updated = ProviderMcpConfig {
            name: "docs".into(),
            scope: "user".into(),
            config_path: Some(codex_toml.to_string_lossy().into_owned()),
            transport: McpTransportKind::Stdio,
            command: Some("npx".into()),
            args: vec!["-y".into(), "new-pkg".into()],
            url: None,
            env: Vec::new(),
            headers: Vec::new(),
            enabled: true,
        };
        upsert_provider_mcp_with_home(
            ProviderKind::Codex,
            Some(&home),
            None,
            Some("docs"),
            &updated,
        )
        .unwrap();

        let text = std::fs::read_to_string(&codex_toml).unwrap();
        assert!(text.contains("startup_timeout_sec = 30"));
        assert!(text.contains("bearer_token_env_var = \"DOCS_TOKEN\""));
        assert!(text.contains("new-pkg"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
