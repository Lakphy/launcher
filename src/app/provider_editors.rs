//! Modals and off-thread daemon mutations for creating, editing, toggling, and
//! deleting provider-native skills (`SKILL.md`) and MCP server entries.
//!
//! Persistent editor inputs and in-flight state belong to Launcher. The Kit
//! window root owns the dialog layer, focus trap, scrolling and focus restore.

use std::path::PathBuf;

use gpui::actions;
use gpui_component::WindowExt as _;
use gpui_component::dialog::{Dialog, DialogEntrance, DialogFooter, DialogId};
use gpui_component::radio::{Radio, RadioGroup};
use launcher_protocol::provider_inspect::{McpTransportKind, ProviderMcpConfig};

use super::*;
use crate::platform::key_binding;

actions!(launcher_provider_editor, [ConfirmProviderEditor]);

const DIALOG_CONTEXT: &str = "ProviderEditor";
const DIALOG_INPUT_CONTEXT: &str = "ProviderEditor > TextInput";

pub fn init(cx: &mut App) {
    cx.bind_keys([
        key_binding(
            "secondary-enter",
            ConfirmProviderEditor,
            Some(DIALOG_INPUT_CONTEXT),
            cx,
        ),
        key_binding(
            "secondary-enter",
            ConfirmProviderEditor,
            Some(DIALOG_CONTEXT),
            cx,
        ),
    ]);
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum PendingDeleteTarget {
    Skill {
        provider: ProviderKind,
        path: String,
    },
    Mcp {
        provider: ProviderKind,
        name: String,
        scope: String,
        config_path: Option<String>,
    },
}

pub(super) fn mcp_toggle_key(
    provider: ProviderKind,
    scope: &str,
    name: &str,
    config_path: Option<&str>,
) -> String {
    format!(
        "{}:{}:{}:{}",
        provider.id(),
        scope,
        config_path.unwrap_or(""),
        name
    )
}

pub(super) enum ProviderEditorModal {
    Skill(SkillEditorState),
    Mcp(McpEditorState),
}

impl ProviderEditorModal {
    fn id(&self) -> Uuid {
        match self {
            Self::Skill(s) => s.id,
            Self::Mcp(m) => m.id,
        }
    }

    fn is_loading(&self) -> bool {
        match self {
            Self::Skill(s) => s.loading,
            Self::Mcp(m) => m.loading,
        }
    }

    fn card_focus(&self) -> &FocusHandle {
        match self {
            Self::Skill(s) => &s.card_focus,
            Self::Mcp(m) => &m.card_focus,
        }
    }

    fn name_focus(&self, cx: &App) -> Option<FocusHandle> {
        match self {
            Self::Skill(s) if !s.load_failed => Some(s.name_input.read(cx).focus()),
            Self::Mcp(m) if !m.load_failed => Some(m.name_input.read(cx).focus()),
            _ => None,
        }
    }

    pub(super) fn is_saving(&self) -> bool {
        match self {
            Self::Skill(s) => s.saving,
            Self::Mcp(m) => m.saving,
        }
    }
}

pub(super) struct SkillEditorState {
    source: launcher_client::DaemonClient,
    pub(super) id: Uuid,
    pub(super) provider: ProviderKind,
    pub(super) project_root: Option<PathBuf>,
    pub(super) original_path: Option<String>,
    pub(super) scope: String,
    pub(super) available_scopes: Vec<String>,
    pub(super) card_focus: FocusHandle,
    pub(super) name_input: Entity<TextInput>,
    pub(super) description_input: Entity<TextInput>,
    pub(super) body_input: Entity<TextInput>,
    pub(super) loading: bool,
    pub(super) load_failed: bool,
    pub(super) saving: bool,
    pub(super) error: Option<String>,
}

pub(super) struct McpEditorState {
    source: launcher_client::DaemonClient,
    pub(super) id: Uuid,
    pub(super) provider: ProviderKind,
    pub(super) project_root: Option<PathBuf>,
    pub(super) original_name: Option<String>,
    pub(super) config_path: Option<String>,
    pub(super) scope: String,
    pub(super) available_scopes: Vec<String>,
    pub(super) transport: McpTransportKind,
    pub(super) enabled: bool,
    pub(super) card_focus: FocusHandle,
    pub(super) name_input: Entity<TextInput>,
    pub(super) command_input: Entity<TextInput>,
    pub(super) args_input: Entity<TextInput>,
    pub(super) url_input: Entity<TextInput>,
    pub(super) env_input: Entity<TextInput>,
    pub(super) headers_input: Entity<TextInput>,
    pub(super) loading: bool,
    pub(super) load_failed: bool,
    pub(super) saving: bool,
    pub(super) error: Option<String>,
}

fn provider_supports_project_mcp(provider: ProviderKind) -> bool {
    matches!(
        provider,
        ProviderKind::Claude
            | ProviderKind::Cursor
            | ProviderKind::OpenCode
            | ProviderKind::Pi
            | ProviderKind::OhMyPi
            | ProviderKind::Amp
            | ProviderKind::Kimi
    )
}

fn writable_skill_scopes_for(provider: ProviderKind, has_project: bool) -> Vec<String> {
    let mut scopes = Vec::new();
    let has_native_user = !matches!(provider, ProviderKind::DeepSeek);
    let has_native_project = matches!(
        provider,
        ProviderKind::Claude
            | ProviderKind::Codex
            | ProviderKind::OpenCode
            | ProviderKind::Cursor
            | ProviderKind::Fx
            | ProviderKind::Pi
            | ProviderKind::OhMyPi
            | ProviderKind::Antigravity
    );
    if has_native_user {
        scopes.push("user".to_owned());
    }
    if has_project && has_native_project {
        scopes.push("project".to_owned());
    }
    scopes.push("crossTool".to_owned());
    scopes
}

fn writable_mcp_scopes_for(provider: ProviderKind, has_project: bool) -> Vec<String> {
    let mut scopes = vec!["user".to_owned()];
    if has_project && provider_supports_project_mcp(provider) {
        scopes.push("project".to_owned());
    }
    scopes
}

fn scope_display_label(scope: &str) -> String {
    match scope {
        "user" => tr!("provider_page.scope_user"),
        "project" => tr!("provider_page.scope_project"),
        "crossTool" => tr!("provider_page.source_cross_tool"),
        other => other.to_owned(),
    }
}

fn emit_editor_failure(provider: ProviderKind, name: &'static str, error: &anyhow::Error) {
    let mut event = launcher_diagnostics::Event::new(name);
    event.provider = Some(provider.id());
    event.describe_error(error.root_cause());
    event.error();
}

fn build_skill_inputs(
    window: &mut Window,
    cx: &mut Context<Launcher>,
) -> (Entity<TextInput>, Entity<TextInput>, Entity<TextInput>) {
    let name_input = cx.new(|cx| {
        TextInput::new(window, cx)
            .tab_stop()
            .placeholder(tr!("provider_page.skill_name_placeholder"))
    });
    let description_input = cx.new(|cx| {
        TextInput::new(window, cx)
            .tab_stop()
            .placeholder(tr!("provider_page.skill_description_placeholder"))
    });
    let body_input = cx.new(|cx| {
        TextInput::new(window, cx)
            .tab_stop()
            .multi_line()
            .placeholder(tr!("provider_page.skill_body_placeholder"))
    });
    (name_input, description_input, body_input)
}

fn build_mcp_inputs(
    window: &mut Window,
    cx: &mut Context<Launcher>,
) -> (
    Entity<TextInput>,
    Entity<TextInput>,
    Entity<TextInput>,
    Entity<TextInput>,
    Entity<TextInput>,
    Entity<TextInput>,
) {
    let name_input = cx.new(|cx| {
        TextInput::new(window, cx)
            .tab_stop()
            .placeholder(tr!("provider_page.mcp_name_placeholder"))
    });
    let command_input = cx.new(|cx| {
        TextInput::new(window, cx)
            .tab_stop()
            .placeholder(tr!("provider_page.mcp_command_placeholder"))
    });
    let args_input = cx.new(|cx| {
        TextInput::new(window, cx)
            .tab_stop()
            .placeholder(tr!("provider_page.mcp_args_placeholder"))
    });
    let url_input = cx.new(|cx| {
        TextInput::new(window, cx)
            .tab_stop()
            .placeholder(tr!("provider_page.mcp_url_placeholder"))
    });
    let env_input = cx.new(|cx| {
        TextInput::new(window, cx)
            .tab_stop()
            .multi_line()
            .placeholder(tr!("provider_page.mcp_env_placeholder"))
    });
    let headers_input = cx.new(|cx| {
        TextInput::new(window, cx)
            .tab_stop()
            .multi_line()
            .placeholder(tr!("provider_page.mcp_headers_placeholder"))
    });
    (
        name_input,
        command_input,
        args_input,
        url_input,
        env_input,
        headers_input,
    )
}

fn set_skill_inputs_read_only(
    editor: &SkillEditorState,
    read_only: bool,
    cx: &mut Context<Launcher>,
) {
    editor
        .name_input
        .update(cx, |i, _| i.set_read_only(read_only));
    editor
        .description_input
        .update(cx, |i, _| i.set_read_only(read_only));
    editor
        .body_input
        .update(cx, |i, _| i.set_read_only(read_only));
}

fn set_mcp_inputs_read_only(editor: &McpEditorState, read_only: bool, cx: &mut Context<Launcher>) {
    editor
        .name_input
        .update(cx, |i, _| i.set_read_only(read_only));
    editor
        .command_input
        .update(cx, |i, _| i.set_read_only(read_only));
    editor
        .args_input
        .update(cx, |i, _| i.set_read_only(read_only));
    editor
        .url_input
        .update(cx, |i, _| i.set_read_only(read_only));
    editor
        .env_input
        .update(cx, |i, _| i.set_read_only(read_only));
    editor
        .headers_input
        .update(cx, |i, _| i.set_read_only(read_only));
}

/// Split CLI arguments supporting single/double quotes and backslash escapes
/// inside double quotes while preserving explicit empty quoted arguments (`""`).
pub(super) fn parse_cli_args(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut token_started = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\'
                && q == '"'
                && let Some(&next) = chars.peek()
            {
                current.push(next);
                chars.next();
            } else {
                current.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
            token_started = true;
        } else if ch.is_whitespace() {
            if token_started {
                args.push(std::mem::take(&mut current));
                token_started = false;
            }
        } else {
            current.push(ch);
            token_started = true;
        }
    }
    if token_started {
        args.push(current);
    }
    args
}

pub(super) fn format_cli_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            let needs_quotes = arg.is_empty()
                || arg
                    .chars()
                    .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\'));
            if needs_quotes {
                let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
                format!("\"{escaped}\"")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse lines of `KEY=VALUE` for environment variables.
pub(super) fn parse_env_lines(raw: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = trimmed.split_once('=') {
            let key = key.trim();
            if !key.is_empty() {
                pairs.push((key.to_owned(), value.trim().to_owned()));
            }
        }
    }
    pairs
}

/// Parse lines of `Header-Name: value` for HTTP headers.
///
/// Splits on `:` first so header values containing `=` (such as Base64 padding
/// or query/cookie pairs like `X-Fixture: a=b`) are preserved intact. Falls
/// back to `=` only when a line has no `:`.
pub(super) fn parse_header_lines(raw: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let split = trimmed.split_once(':').or_else(|| trimmed.split_once('='));
        if let Some((key, value)) = split {
            let key = key.trim();
            if !key.is_empty() {
                pairs.push((key.to_owned(), value.trim().to_owned()));
            }
        }
    }
    pairs
}

pub(super) fn format_kv_lines(pairs: &[(String, String)], sep: &str) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{k}{sep}{v}"))
        .collect::<Vec<_>>()
        .join("\n")
}

impl Launcher {
    // ── Open & close modals ────────────────────────────────────────────────

    pub(super) fn open_create_skill_modal(
        &mut self,
        provider: ProviderKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.provider_page.editor_modal.is_some() {
            return;
        }
        let project_root = self.active_provider_project_root();
        let available_scopes = writable_skill_scopes_for(provider, project_root.is_some());
        let scope = available_scopes
            .first()
            .cloned()
            .unwrap_or_else(|| "user".to_owned());
        let (name_input, description_input, body_input) = build_skill_inputs(window, cx);
        self.provider_page.pending_delete = None;
        self.provider_page.editor_modal = Some(ProviderEditorModal::Skill(SkillEditorState {
            source: self.server.daemon.client(),
            id: Uuid::new_v4(),
            provider,
            project_root,
            original_path: None,
            scope,
            available_scopes,
            card_focus: cx.focus_handle(),
            name_input,
            description_input,
            body_input,
            loading: false,
            load_failed: false,
            saving: false,
            error: None,
        }));
        self.mount_provider_editor(window, cx);
        cx.notify();
    }

    pub(super) fn open_edit_skill_modal(
        &mut self,
        provider: ProviderKind,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.provider_page.editor_modal.is_some() {
            return;
        }
        let project_root = self.active_provider_project_root();
        let id = Uuid::new_v4();
        let (name_input, description_input, body_input) = build_skill_inputs(window, cx);
        self.provider_page.pending_delete = None;
        self.provider_page.editor_modal = Some(ProviderEditorModal::Skill(SkillEditorState {
            source: self.server.daemon.client(),
            id,
            provider,
            project_root: project_root.clone(),
            original_path: Some(path.clone()),
            scope: "user".to_owned(),
            available_scopes: Vec::new(),
            card_focus: cx.focus_handle(),
            name_input,
            description_input,
            body_input,
            loading: true,
            load_failed: false,
            saving: false,
            error: None,
        }));
        self.mount_provider_editor(window, cx);
        cx.notify();

        let daemon = self.server.daemon.client();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        launcher_client::Command::ReadProviderSkill {
                            provider,
                            project_root,
                            path,
                        },
                    )? {
                        launcher_client::ResponsePayload::ProviderSkillDocument { document } => {
                            Ok(document)
                        }
                        other => anyhow::bail!(
                            "{}",
                            tr!(
                                "errors.unexpected_daemon_response",
                                expected = "ProviderSkillDocument",
                                actual = format!("{other:?}")
                            )
                        ),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(ProviderEditorModal::Skill(editor)) =
                    this.provider_page.editor_modal.as_mut()
                else {
                    return;
                };
                if editor.id != id {
                    return;
                }
                editor.loading = false;
                match result {
                    Ok(doc) => {
                        editor.load_failed = false;
                        editor.scope = doc.scope;
                        editor.original_path = Some(doc.path);
                        editor
                            .name_input
                            .update(cx, |input, cx| input.set_content(doc.name, cx));
                        editor
                            .description_input
                            .update(cx, |input, cx| input.set_content(doc.description, cx));
                        editor
                            .body_input
                            .update(cx, |input, cx| input.set_content(doc.body, cx));
                    }
                    Err(error) => {
                        emit_editor_failure(provider, "provider.skill_read_failed", &error);
                        editor.load_failed = true;
                        editor.error = Some(error.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn submit_skill_editor(&mut self, cx: &mut Context<Self>) {
        let Some(ProviderEditorModal::Skill(editor)) = self.provider_page.editor_modal.as_mut()
        else {
            return;
        };
        if editor.loading || editor.load_failed || editor.saving {
            return;
        }
        let daemon = editor.source.clone();
        if daemon.is_disconnected() || !daemon.same_connection(&self.server.daemon.client()) {
            editor.error =
                Some("Host connection changed. Reopen this editor before saving.".into());
            cx.notify();
            return;
        }
        let id = editor.id;
        let provider = editor.provider;
        let project_root = editor.project_root.clone();
        let original_path = editor.original_path.clone();
        let is_edit = original_path.is_some();
        let scope = editor.scope.clone();
        let name = editor.name_input.read(cx).content().trim().to_owned();
        let description = editor
            .description_input
            .read(cx)
            .content()
            .trim()
            .to_owned();
        let body = editor.body_input.read(cx).content().to_owned();
        if name.is_empty() {
            editor.error = Some(tr!("provider_page.validation_skill_name_required"));
            cx.notify();
            return;
        }
        editor.saving = true;
        editor.error = None;
        if let Some(ProviderEditorModal::Skill(editor)) = self.provider_page.editor_modal.as_ref() {
            set_skill_inputs_read_only(editor, true, cx);
        }
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        launcher_client::Command::UpsertProviderSkill {
                            provider,
                            project_root,
                            scope,
                            original_path,
                            name: name.clone(),
                            description,
                            body,
                        },
                    )?;
                    Ok::<String, anyhow::Error>(name)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(saved_name) => {
                        if matches!(
                            this.provider_page.editor_modal.as_ref(),
                            Some(ProviderEditorModal::Skill(e)) if e.id == id
                        ) {
                            this.provider_page.editor_modal = None;
                        }
                        this.show_success_toast(if is_edit {
                            tr!("provider_page.skill_updated", name = saved_name)
                        } else {
                            tr!("provider_page.skill_created", name = saved_name)
                        });
                        this.invalidate_composer_sources(cx);
                        this.ensure_provider_inspection(provider, true, cx);
                    }
                    Err(error) => {
                        emit_editor_failure(provider, "provider.skill_save_failed", &error);
                        if let Some(ProviderEditorModal::Skill(editor)) =
                            this.provider_page.editor_modal.as_mut()
                            && editor.id == id
                        {
                            editor.saving = false;
                            editor.error = Some(error.to_string());
                        } else {
                            this.show_toast(error.to_string());
                        }
                        if let Some(ProviderEditorModal::Skill(editor)) =
                            this.provider_page.editor_modal.as_ref()
                            && editor.id == id
                        {
                            set_skill_inputs_read_only(editor, false, cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn delete_provider_skill(
        &mut self,
        provider: ProviderKind,
        path: String,
        name: String,
        cx: &mut Context<Self>,
    ) {
        let target = PendingDeleteTarget::Skill {
            provider,
            path: path.clone(),
        };
        if !self.provider_page.pending_deletes.insert(target.clone()) {
            return;
        }
        let project_root = self.active_provider_project_root();
        self.provider_page.pending_delete = None;
        cx.notify();

        let daemon = self.server.daemon.client();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        launcher_client::Command::DeleteProviderSkill {
                            provider,
                            project_root,
                            path,
                        },
                    )?;
                    Ok::<(), anyhow::Error>(())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.provider_page.pending_deletes.remove(&target);
                match result {
                    Ok(()) => {
                        this.show_success_toast(tr!("provider_page.skill_deleted", name = name));
                        this.invalidate_composer_sources(cx);
                        this.ensure_provider_inspection(provider, true, cx);
                    }
                    Err(error) => {
                        emit_editor_failure(provider, "provider.skill_delete_failed", &error);
                        this.show_toast(error.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ── MCP CRUD ───────────────────────────────────────────────────────────

    pub(super) fn open_create_mcp_modal(
        &mut self,
        provider: ProviderKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.provider_page.editor_modal.is_some() {
            return;
        }
        let project_root = self.active_provider_project_root();
        let available_scopes = writable_mcp_scopes_for(provider, project_root.is_some());
        let scope = available_scopes
            .first()
            .cloned()
            .unwrap_or_else(|| "user".to_owned());
        let (name_input, command_input, args_input, url_input, env_input, headers_input) =
            build_mcp_inputs(window, cx);
        self.provider_page.pending_delete = None;
        self.provider_page.editor_modal = Some(ProviderEditorModal::Mcp(McpEditorState {
            source: self.server.daemon.client(),
            id: Uuid::new_v4(),
            provider,
            project_root,
            original_name: None,
            config_path: None,
            scope,
            available_scopes,
            transport: McpTransportKind::Stdio,
            enabled: true,
            card_focus: cx.focus_handle(),
            name_input,
            command_input,
            args_input,
            url_input,
            env_input,
            headers_input,
            loading: false,
            load_failed: false,
            saving: false,
            error: None,
        }));
        self.mount_provider_editor(window, cx);
        cx.notify();
    }

    pub(super) fn open_edit_mcp_modal(
        &mut self,
        provider: ProviderKind,
        name: String,
        scope: String,
        config_path: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.provider_page.editor_modal.is_some() {
            return;
        }
        let project_root = self.active_provider_project_root();
        let id = Uuid::new_v4();
        let (name_input, command_input, args_input, url_input, env_input, headers_input) =
            build_mcp_inputs(window, cx);
        self.provider_page.pending_delete = None;
        self.provider_page.editor_modal = Some(ProviderEditorModal::Mcp(McpEditorState {
            source: self.server.daemon.client(),
            id,
            provider,
            project_root: project_root.clone(),
            original_name: Some(name.clone()),
            config_path: config_path.clone(),
            scope: scope.clone(),
            available_scopes: Vec::new(),
            transport: McpTransportKind::Stdio,
            enabled: true,
            card_focus: cx.focus_handle(),
            name_input,
            command_input,
            args_input,
            url_input,
            env_input,
            headers_input,
            loading: true,
            load_failed: false,
            saving: false,
            error: None,
        }));
        self.mount_provider_editor(window, cx);
        cx.notify();

        let daemon = self.server.daemon.client();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        launcher_client::Command::ReadProviderMcp {
                            provider,
                            project_root,
                            name,
                            scope,
                            config_path,
                        },
                    )? {
                        launcher_client::ResponsePayload::ProviderMcpConfig { config } => {
                            Ok(config)
                        }
                        other => anyhow::bail!(
                            "{}",
                            tr!(
                                "errors.unexpected_daemon_response",
                                expected = "ProviderMcpConfig",
                                actual = format!("{other:?}")
                            )
                        ),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(ProviderEditorModal::Mcp(editor)) =
                    this.provider_page.editor_modal.as_mut()
                else {
                    return;
                };
                if editor.id != id {
                    return;
                }
                editor.loading = false;
                match result {
                    Ok(cfg) => {
                        editor.load_failed = false;
                        editor.scope = cfg.scope;
                        editor.config_path = cfg.config_path;
                        editor.transport = match cfg.transport {
                            McpTransportKind::Unknown => McpTransportKind::Stdio,
                            other => other,
                        };
                        editor.enabled = cfg.enabled;
                        editor
                            .name_input
                            .update(cx, |input, cx| input.set_content(cfg.name, cx));
                        editor.command_input.update(cx, |input, cx| {
                            input.set_content(cfg.command.unwrap_or_default(), cx)
                        });
                        editor.args_input.update(cx, |input, cx| {
                            input.set_content(format_cli_args(&cfg.args), cx)
                        });
                        editor.url_input.update(cx, |input, cx| {
                            input.set_content(cfg.url.unwrap_or_default(), cx)
                        });
                        editor.env_input.update(cx, |input, cx| {
                            input.set_content(format_kv_lines(&cfg.env, "="), cx)
                        });
                        editor.headers_input.update(cx, |input, cx| {
                            input.set_content(format_kv_lines(&cfg.headers, ": "), cx)
                        });
                    }
                    Err(error) => {
                        emit_editor_failure(provider, "provider.mcp_read_failed", &error);
                        editor.load_failed = true;
                        editor.error = Some(error.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn submit_mcp_editor(&mut self, cx: &mut Context<Self>) {
        let Some(ProviderEditorModal::Mcp(editor)) = self.provider_page.editor_modal.as_mut()
        else {
            return;
        };
        if editor.loading || editor.load_failed || editor.saving {
            return;
        }
        let daemon = editor.source.clone();
        if daemon.is_disconnected() || !daemon.same_connection(&self.server.daemon.client()) {
            editor.error =
                Some("Host connection changed. Reopen this editor before saving.".into());
            cx.notify();
            return;
        }
        let id = editor.id;
        let provider = editor.provider;
        let project_root = editor.project_root.clone();
        let original_name = editor.original_name.clone();
        let is_edit = original_name.is_some();
        let name = editor.name_input.read(cx).content().trim().to_owned();
        let command = editor.command_input.read(cx).content().trim().to_owned();
        let args = parse_cli_args(editor.args_input.read(cx).content());
        let url = editor.url_input.read(cx).content().trim().to_owned();
        let env = parse_env_lines(editor.env_input.read(cx).content());
        let headers = parse_header_lines(editor.headers_input.read(cx).content());

        if name.is_empty() {
            editor.error = Some(tr!("provider_page.validation_mcp_name_required"));
            cx.notify();
            return;
        }
        match editor.transport {
            McpTransportKind::Stdio if command.is_empty() => {
                editor.error = Some(tr!("provider_page.validation_mcp_command_required"));
                cx.notify();
                return;
            }
            McpTransportKind::Http | McpTransportKind::Sse => {
                let valid_url = url::Url::parse(&url)
                    .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.has_host());
                if !valid_url {
                    editor.error = Some(tr!("provider_page.validation_mcp_url_required"));
                    cx.notify();
                    return;
                }
            }
            _ => {}
        }

        let config = ProviderMcpConfig {
            name: name.clone(),
            scope: editor.scope.clone(),
            config_path: editor.config_path.clone(),
            transport: editor.transport,
            command: (editor.transport == McpTransportKind::Stdio).then_some(command),
            args: if editor.transport == McpTransportKind::Stdio {
                args
            } else {
                Vec::new()
            },
            url: matches!(
                editor.transport,
                McpTransportKind::Http | McpTransportKind::Sse
            )
            .then_some(url),
            env: if editor.transport == McpTransportKind::Stdio {
                env
            } else {
                Vec::new()
            },
            headers: if matches!(
                editor.transport,
                McpTransportKind::Http | McpTransportKind::Sse
            ) {
                headers
            } else {
                Vec::new()
            },
            enabled: editor.enabled,
        };

        editor.saving = true;
        editor.error = None;
        if let Some(ProviderEditorModal::Mcp(editor)) = self.provider_page.editor_modal.as_ref() {
            set_mcp_inputs_read_only(editor, true, cx);
        }
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        launcher_client::Command::UpsertProviderMcp {
                            provider,
                            project_root,
                            original_name,
                            config,
                        },
                    )?;
                    Ok::<String, anyhow::Error>(name)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(saved_name) => {
                        if matches!(
                            this.provider_page.editor_modal.as_ref(),
                            Some(ProviderEditorModal::Mcp(e)) if e.id == id
                        ) {
                            this.provider_page.editor_modal = None;
                        }
                        this.show_success_toast(if is_edit {
                            tr!("provider_page.mcp_updated", name = saved_name)
                        } else {
                            tr!("provider_page.mcp_created", name = saved_name)
                        });
                        this.ensure_provider_inspection(provider, true, cx);
                    }
                    Err(error) => {
                        emit_editor_failure(provider, "provider.mcp_save_failed", &error);
                        if let Some(ProviderEditorModal::Mcp(editor)) =
                            this.provider_page.editor_modal.as_mut()
                            && editor.id == id
                        {
                            editor.saving = false;
                            editor.error = Some(error.to_string());
                        } else {
                            this.show_toast(error.to_string());
                        }
                        if let Some(ProviderEditorModal::Mcp(editor)) =
                            this.provider_page.editor_modal.as_ref()
                            && editor.id == id
                        {
                            set_mcp_inputs_read_only(editor, false, cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn delete_provider_mcp(
        &mut self,
        provider: ProviderKind,
        name: String,
        scope: String,
        config_path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let target = PendingDeleteTarget::Mcp {
            provider,
            name: name.clone(),
            scope: scope.clone(),
            config_path: config_path.clone(),
        };
        if !self.provider_page.pending_deletes.insert(target.clone()) {
            return;
        }
        let project_root = self.active_provider_project_root();
        self.provider_page.pending_delete = None;
        cx.notify();

        let daemon = self.server.daemon.client();
        let display_name = name.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        launcher_client::Command::DeleteProviderMcp {
                            provider,
                            project_root,
                            name,
                            scope,
                            config_path,
                        },
                    )?;
                    Ok::<(), anyhow::Error>(())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.provider_page.pending_deletes.remove(&target);
                match result {
                    Ok(()) => {
                        this.show_success_toast(tr!(
                            "provider_page.mcp_deleted",
                            name = display_name
                        ));
                        this.ensure_provider_inspection(provider, true, cx);
                    }
                    Err(error) => {
                        emit_editor_failure(provider, "provider.mcp_delete_failed", &error);
                        this.show_toast(error.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn toggle_provider_mcp_enabled(
        &mut self,
        provider: ProviderKind,
        name: String,
        scope: String,
        config_path: Option<String>,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let project_root = self.active_provider_project_root();
        let toggle_key = mcp_toggle_key(provider, &scope, &name, config_path.as_deref());
        if !self
            .provider_page
            .mcp_toggle_pending
            .insert(toggle_key.clone())
        {
            return;
        }
        cx.notify();

        let daemon = self.server.daemon.client();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    daemon.request(
                        Uuid::nil(),
                        Uuid::nil(),
                        launcher_client::Command::SetProviderMcpEnabled {
                            provider,
                            project_root,
                            name,
                            scope,
                            config_path,
                            enabled,
                        },
                    )?;
                    Ok::<(), anyhow::Error>(())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.provider_page.mcp_toggle_pending.remove(&toggle_key);
                match result {
                    Ok(()) => {
                        this.ensure_provider_inspection(provider, true, cx);
                    }
                    Err(error) => {
                        emit_editor_failure(provider, "provider.mcp_toggle_failed", &error);
                        this.show_toast(error.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn mount_provider_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.provider_page.editor_modal.as_ref() else {
            return;
        };
        let id = editor.id();
        close_editor_dialog(&mut self.provider_page.editor_dialog, window, cx);
        let card_focus = editor.card_focus().clone();
        let pending = Cell::new(true);
        let dialog_id = open_editor_dialog(window, cx, move |this, dialog, window, cx| {
            let Some(editor) = this
                .provider_page
                .editor_modal
                .as_ref()
                .filter(|editor| editor.id() == id)
            else {
                return dialog;
            };
            // Never refocus on an ordinary rebuild, or after a newer
            // dialog has taken focus while this record was loading.
            if !editor.is_loading()
                && pending.replace(false)
                && editor.card_focus().is_focused(window)
                && let Some(name) = editor.name_focus(cx)
            {
                window.focus(&name, cx);
            }
            let theme = Theme::current(cx);
            let owner = cx.entity().downgrade();
            let dialog = dialog.on_cancel(move |_, window, cx| {
                let _ = owner.update(cx, |this, cx| {
                    if this
                        .provider_page
                        .editor_modal
                        .as_ref()
                        .is_some_and(|editor| editor.id() == id)
                    {
                        this.close_provider_editor_modal(window, cx);
                    }
                });
                // Always close by the captured editor's ID, never pop a
                // possibly newer dialog through Kit's default handler.
                false
            });
            this.render_provider_dialog(dialog, editor, &theme, cx)
        });
        // Keep Escape available during a read. Once loaded, focus the
        // first field only if the user has not tabbed to another control.
        window.focus(&card_focus, cx);
        self.provider_page.editor_dialog = Some(dialog_id);
    }

    /// Successful async saves and route changes can clear the editor outside
    /// a window callback. Retire only its own layer before the next paint.
    pub(super) fn close_finished_provider_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.provider_page.editor_modal.is_none() {
            close_editor_dialog(&mut self.provider_page.editor_dialog, window, cx);
        }
    }

    fn close_provider_editor_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .provider_page
            .editor_modal
            .as_ref()
            .is_some_and(ProviderEditorModal::is_saving)
        {
            return;
        }
        self.provider_page.editor_modal = None;
        self.close_finished_provider_editor(window, cx);
        cx.notify();
    }

    fn confirm_provider_editor(&mut self, cx: &mut Context<Self>) {
        match self.provider_page.editor_modal.as_ref() {
            Some(ProviderEditorModal::Skill(_)) => self.submit_skill_editor(cx),
            Some(ProviderEditorModal::Mcp(_)) => self.submit_mcp_editor(cx),
            None => {}
        }
    }

    // ── Modal rendering ────────────────────────────────────────────────────

    fn render_provider_dialog(
        &self,
        dialog: Dialog,
        editor: &ProviderEditorModal,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Dialog {
        let (prefix, title, provider, load_failed, error) = match editor {
            ProviderEditorModal::Skill(skill) => (
                "skill-editor",
                if skill.original_path.is_some() {
                    tr!("provider_page.edit_skill")
                } else {
                    tr!("provider_page.new_skill")
                },
                skill.provider,
                skill.load_failed,
                &skill.error,
            ),
            ProviderEditorModal::Mcp(mcp) => (
                "mcp-editor",
                if mcp.original_name.is_some() {
                    tr!("provider_page.edit_mcp")
                } else {
                    tr!("provider_page.add_mcp")
                },
                mcp.provider,
                mcp.load_failed,
                &mcp.error,
            ),
        };
        let loading = editor.is_loading();
        let saving = editor.is_saving();
        let body = if loading {
            div()
                .p(px(28.0))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .text_size(tokens::font::subhead())
                .text_color(theme.text_secondary)
                .child(spinner(tokens::size::ICON_SM, theme.text_secondary))
                .child(tr!("common.loading"))
        } else if load_failed {
            div()
                .p(px(20.0))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(tokens::font::subhead())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(tr!("provider_page.editor_load_failed")),
                )
                .child(modal_error_banner(error.as_deref().unwrap_or_default()))
        } else {
            let form = match editor {
                ProviderEditorModal::Skill(skill) => {
                    self.render_skill_editor_form(skill, theme, cx)
                }
                ProviderEditorModal::Mcp(mcp) => self.render_mcp_editor_form(mcp, theme, cx),
            };
            form.when_some(error.as_deref(), |form, error| {
                form.child(modal_error_banner(error))
            })
        };
        let body = editor_actions(
            div()
                .id(SharedString::from(format!("{prefix}-card")))
                .track_focus(editor.card_focus())
                .w_full()
                .child(body),
            cx,
        );
        let footer = modal_footer(prefix, saving, loading, load_failed, theme, cx);
        let footer = editor_actions(div().id("provider-editor-footer").child(footer), cx);
        editor_dialog(
            dialog,
            format!("{title} · {}", provider.display_name()),
            saving,
            theme,
        )
        .child(body)
        .footer(footer)
    }

    fn render_skill_editor_form(
        &self,
        editor: &SkillEditorState,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let is_edit = editor.original_path.is_some();
        let disabled = editor.saving;

        let scope_control: AnyElement = if is_edit || editor.available_scopes.len() <= 1 {
            div()
                .flex()
                .items_center()
                .child(modal_pill_static(
                    scope_display_label(&editor.scope),
                    true,
                    theme,
                ))
                .into_any_element()
        } else {
            editor_scope_group(
                "skill-scope",
                &editor.available_scopes,
                &editor.scope,
                disabled,
            )
            .on_change(cx.listener(|this, index: &usize, _, cx| {
                if let Some(ProviderEditorModal::Skill(ed)) =
                    this.provider_page.editor_modal.as_mut()
                    && !ed.saving
                    && let Some(value) = ed.available_scopes.get(*index)
                {
                    ed.scope.clone_from(value);
                    cx.notify();
                }
            }))
            .into_any_element()
        };

        let body_box = multiline_mono_box(
            px(190.0),
            px(8.0),
            tokens::font::subhead(),
            sp(18.0),
            editor.body_input.clone(),
            theme,
        );

        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(modal_field(
                tr!("provider_page.field_scope"),
                scope_control,
                theme,
            ))
            .child(modal_field(
                tr!("provider_page.field_skill_name"),
                TextField::new("skill-editor-name", editor.name_input.clone()).into_any_element(),
                theme,
            ))
            .child(modal_field(
                tr!("provider_page.field_skill_description"),
                TextField::new("skill-editor-desc", editor.description_input.clone())
                    .into_any_element(),
                theme,
            ))
            .child(modal_field(
                tr!("provider_page.field_skill_body"),
                body_box.into_any_element(),
                theme,
            ))
    }

    fn render_mcp_editor_form(
        &self,
        editor: &McpEditorState,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let is_edit = editor.original_name.is_some();
        let disabled = editor.saving;

        let scope_control: AnyElement = if is_edit || editor.available_scopes.len() <= 1 {
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(modal_pill_static(
                    scope_display_label(&editor.scope),
                    true,
                    theme,
                ))
                .when_some(editor.config_path.as_deref(), |row, path| {
                    row.child(
                        div()
                            .font_family(crate::md::render::MONO_FAMILY)
                            .text_size(tokens::font::caption())
                            .text_color(theme.text_tertiary)
                            .truncate()
                            .child(SharedString::from(path.to_owned())),
                    )
                })
                .into_any_element()
        } else {
            editor_scope_group(
                "mcp-scope",
                &editor.available_scopes,
                &editor.scope,
                disabled,
            )
            .on_change(cx.listener(|this, index: &usize, _, cx| {
                if let Some(ProviderEditorModal::Mcp(ed)) = this.provider_page.editor_modal.as_mut()
                    && !ed.saving
                    && let Some(value) = ed.available_scopes.get(*index)
                {
                    ed.scope.clone_from(value);
                    cx.notify();
                }
            }))
            .into_any_element()
        };

        const TRANSPORTS: [McpTransportKind; 3] = [
            McpTransportKind::Stdio,
            McpTransportKind::Http,
            McpTransportKind::Sse,
        ];
        let transport_row = RadioGroup::horizontal("mcp-transport")
            .flex_none()
            .disabled(disabled)
            .selected_index(TRANSPORTS.iter().position(|&kind| kind == editor.transport))
            .children(
                TRANSPORTS
                    .into_iter()
                    .map(|kind| Radio::new(kind.label()).label(kind.label())),
            )
            .on_change(cx.listener(|this, index: &usize, _, cx| {
                if let Some(ProviderEditorModal::Mcp(ed)) = this.provider_page.editor_modal.as_mut()
                    && !ed.saving
                    && let Some(kind) = TRANSPORTS.get(*index)
                {
                    ed.transport = *kind;
                    ed.error = None;
                    cx.notify();
                }
            }));

        let mut form = div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(modal_field(
                tr!("provider_page.field_mcp_name"),
                TextField::new("mcp-editor-name", editor.name_input.clone()).into_any_element(),
                theme,
            ))
            .child(modal_field(
                tr!("provider_page.field_scope"),
                scope_control,
                theme,
            ))
            .child(modal_field(
                tr!("provider_page.field_mcp_transport"),
                transport_row.into_any_element(),
                theme,
            ));

        if editor.transport == McpTransportKind::Stdio {
            let env_box = multiline_mono_box(
                px(76.0),
                px(7.0),
                tokens::font::caption(),
                sp(16.0),
                editor.env_input.clone(),
                theme,
            );
            form = form
                .child(modal_field(
                    tr!("provider_page.field_mcp_command"),
                    TextField::new("mcp-editor-command", editor.command_input.clone())
                        .into_any_element(),
                    theme,
                ))
                .child(modal_field(
                    tr!("provider_page.field_mcp_args"),
                    TextField::new("mcp-editor-args", editor.args_input.clone()).into_any_element(),
                    theme,
                ))
                .child(modal_field(
                    tr!("provider_page.field_mcp_env"),
                    env_box.into_any_element(),
                    theme,
                ));
        } else {
            let headers_box = multiline_mono_box(
                px(76.0),
                px(7.0),
                tokens::font::caption(),
                sp(16.0),
                editor.headers_input.clone(),
                theme,
            );
            form = form
                .child(modal_field(
                    tr!("provider_page.field_mcp_url"),
                    TextField::new("mcp-editor-url", editor.url_input.clone()).into_any_element(),
                    theme,
                ))
                .child(modal_field(
                    tr!("provider_page.field_mcp_headers"),
                    headers_box.into_any_element(),
                    theme,
                ));
        }

        let enabled_now = editor.enabled;
        form.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .pt(px(2.0))
                .child(
                    div()
                        .text_size(tokens::font::subhead())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text)
                        .child(tr!("provider_page.toggle_enabled")),
                )
                .child(toggle_switch(
                    "mcp-editor-enabled-toggle",
                    tr!("provider_page.toggle_enabled"),
                    enabled_now,
                    disabled,
                    *theme,
                    cx,
                    move |this, _, cx| {
                        if let Some(ProviderEditorModal::Mcp(ed)) =
                            this.provider_page.editor_modal.as_mut()
                            && !ed.saving
                        {
                            ed.enabled = !enabled_now;
                            cx.notify();
                        }
                    },
                )),
        )
    }
}

/// Root builds its window layers after the application view has returned.
/// Borrow the owner for that build only, so callbacks see current data and
/// the dialog cannot keep a closed page alive.
fn open_editor_dialog<E: 'static>(
    window: &mut Window,
    cx: &mut Context<E>,
    build: impl Fn(&E, Dialog, &mut Window, &mut Context<E>) -> Dialog + 'static,
) -> DialogId {
    let owner = cx.entity().downgrade();
    window.open_dialog(cx, move |dialog, window, cx| {
        let Some(owner) = owner.upgrade() else {
            return dialog;
        };
        owner.update(cx, |this, cx| build(this, dialog, window, cx))
    })
}

fn close_editor_dialog(slot: &mut Option<DialogId>, window: &mut Window, cx: &mut App) {
    if let Some(dialog) = slot.take() {
        window.close_dialog_by_id(dialog, cx);
    }
}

fn editor_dialog(dialog: Dialog, title: String, busy: bool, theme: &Theme) -> Dialog {
    dialog
        .title(title)
        .w(px(540.0))
        .centered()
        .entrance(DialogEntrance::None)
        .bg(theme.raised)
        .border_color(theme.border_strong)
        .rounded(tokens::radius::lg())
        .overlay_closable(!busy)
        .close_button(!busy)
        .when(busy, |dialog| dialog.on_cancel(|_, _, _| false))
        // A plain Enter belongs to the focused input. Only the Save button
        // or the platform's primary Enter shortcut may submit this form.
        .on_ok(|_, _, _| false)
}

fn editor_actions(content: Stateful<Div>, cx: &mut Context<Launcher>) -> Stateful<Div> {
    content.key_context(DIALOG_CONTEXT).on_action(cx.listener(
        |this, _: &ConfirmProviderEditor, _, cx| {
            this.confirm_provider_editor(cx);
        },
    ))
}

fn multiline_mono_box(
    height: Pixels,
    pad_y: Pixels,
    font_size: gpui::Rems,
    line_height: gpui::Rems,
    input: Entity<TextInput>,
    theme: &Theme,
) -> Div {
    div()
        .h(height)
        .px(px(10.0))
        .py(pad_y)
        .rounded(tokens::radius::md())
        .border_1()
        .border_color(theme.border_strong)
        .bg(theme.inset)
        .font_family(crate::md::render::MONO_FAMILY)
        .text_size(font_size)
        .line_height(line_height)
        .text_color(theme.text)
        .child(input)
}

fn modal_error_banner(error: &str) -> gpui_component::alert::Alert {
    use gpui_component::Sizable as _;
    gpui_component::alert::Alert::error(
        "provider-editor-error",
        SharedString::from(error.to_owned()),
    )
    .small()
}

fn modal_footer(
    id_prefix: &'static str,
    saving: bool,
    loading: bool,
    load_failed: bool,
    theme: &Theme,
    cx: &mut Context<Launcher>,
) -> DialogFooter {
    let mut footer = DialogFooter::new()
        .pt(px(12.0))
        .flex_none()
        .border_t_1()
        .border_color(theme.border)
        .flex()
        .items_center()
        .justify_end()
        .gap(px(8.0))
        .child(
            button(
                SharedString::from(format!("{id_prefix}-cancel")),
                ButtonVariant::Secondary,
                ButtonSize::Md,
                saving,
                theme,
            )
            .label(if load_failed {
                tr!("common.close")
            } else {
                tr!("common.cancel")
            })
            .when(!saving, |el| {
                el.on_activation(cx, |this, window, cx| {
                    this.close_provider_editor_modal(window, cx)
                })
            }),
        );
    if !load_failed {
        footer = footer.child(primary_action_button(
            SharedString::from(format!("{id_prefix}-save")),
            if saving {
                tr!("common.saving")
            } else {
                tr!("common.save")
            },
            loading || saving,
            saving,
            theme,
            cx,
            |this, _, cx| this.confirm_provider_editor(cx),
        ));
    }
    footer
}

fn modal_field(label: String, control: AnyElement, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .child(
            div()
                .text_size(tokens::font::caption())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_secondary)
                .child(SharedString::from(label)),
        )
        .child(control)
}

fn modal_pill_static(label: String, selected: bool, theme: &Theme) -> gpui_component::tag::Tag {
    let (bg, fg, border) = if selected {
        (
            theme.accent.opacity(0.12),
            theme.accent,
            theme.accent.opacity(0.45),
        )
    } else {
        (theme.inset, theme.text_secondary, theme.border)
    };
    tag(bg, fg, border)
        .h(px(26.0))
        .px(px(10.0))
        .rounded(tokens::radius::sm())
        .child(SharedString::from(label))
}

fn editor_scope_group(
    id: &'static str,
    scopes: &[String],
    selected: &str,
    disabled: bool,
) -> RadioGroup {
    RadioGroup::horizontal(id)
        .flex_none()
        .disabled(disabled)
        .selected_index(scopes.iter().position(|s| s == selected))
        .children(scopes.iter().map(|scope| {
            Radio::new(SharedString::from(scope.clone())).label(scope_display_label(scope))
        }))
}

pub(super) fn primary_action_button(
    id: impl Into<gpui::ElementId>,
    label: String,
    disabled: bool,
    spinning: bool,
    theme: &Theme,
    cx: &mut Context<Launcher>,
    on_activate: impl Fn(&mut Launcher, &mut Window, &mut Context<Launcher>) + 'static,
) -> gpui_component::button::Button {
    button(
        id,
        ButtonVariant::Primary,
        ButtonSize::Md,
        disabled || spinning,
        theme,
    )
    .when(spinning, |el| {
        el.child(spinner(tokens::size::ICON_SM, theme.on_inverse))
    })
    .when(!disabled, |el| el.on_activation(cx, on_activate))
    .accessibility_label(label.clone())
    .child(SharedString::from(label))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn editor_dialog_reserves_submit_and_blocks_dismissal_only_while_saving(
        cx: &mut gpui::TestAppContext,
    ) {
        // Like Launcher, the entity that owns the editor also renders the
        // content under Root. Re-borrow it in the dialog builder every draw.
        struct Host {
            origin: FocusHandle,
            dialog: Option<DialogId>,
            saving: bool,
            finished: bool,
            submits: usize,
        }
        impl Render for Host {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                if self.finished {
                    close_editor_dialog(&mut self.dialog, window, cx);
                }
                div()
                    .id("provider-page")
                    .size_full()
                    .track_focus(&self.origin)
            }
        }
        impl Host {
            fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) -> FocusHandle {
                let input = cx.new(|cx| TextInput::new(window, cx).tab_stop());
                let focus = input.read(cx).focus();
                self.dialog = Some(open_editor_dialog(
                    window,
                    cx,
                    move |this, dialog, _, cx| {
                        let owner = cx.entity().downgrade();
                        let dialog = dialog.on_cancel(move |_, window, cx| {
                            let _ = owner.update(cx, |this, cx| {
                                close_editor_dialog(&mut this.dialog, window, cx)
                            });
                            false
                        });
                        editor_dialog(dialog, "New Skill".into(), this.saving, &Theme::current(cx))
                            .child(
                                div()
                                    .id("skill-editor-card")
                                    .key_context(DIALOG_CONTEXT)
                                    .on_action(cx.listener(
                                        |this, _: &ConfirmProviderEditor, _, cx| {
                                            this.submits += 1;
                                            this.saving = true;
                                            cx.notify();
                                        },
                                    ))
                                    .child(input.clone()),
                            )
                    },
                ));
                window.focus(&focus, cx);
                cx.notify();
                focus
            }
        }
        cx.update(|cx| {
            gpui_component::init(cx);
            crate::input::init(cx);
            init(cx);
        });
        let host = cx.new(|cx| Host {
            origin: cx.focus_handle(),
            dialog: None,
            saving: false,
            finished: false,
            submits: 0,
        });
        let (_, cx) =
            cx.add_window_view(|window, cx| gpui_component::Root::new(host.clone(), window, cx));
        let focus = cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.focus(&host.read(cx).origin.clone(), cx);
            let focus = host.update(cx, |this, cx| this.open(window, cx));
            window.draw(cx).clear(cx);
            window.draw(cx).clear(cx);
            focus
        });
        cx.simulate_keystrokes("enter");
        host.read_with(cx, |host, _| assert_eq!(host.submits, 0));
        cx.simulate_keystrokes("secondary-enter");
        host.read_with(cx, |host, _| assert_eq!(host.submits, 1));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("escape");
        cx.simulate_click(point(px(4.), px(80.)), gpui::Modifiers::none());
        cx.update(|window, cx| {
            assert!(window.has_active_dialog(cx));
            assert!(focus.is_focused(window));
            host.update(cx, |this, cx| {
                this.saving = false;
                cx.notify();
            });
            window.draw(cx).clear(cx);
        });
        cx.simulate_keystrokes("escape");
        cx.update(|window, cx| {
            assert!(!window.has_active_dialog(cx));
            assert!(host.read(cx).origin.is_focused(window));
            // An async save can finish beneath a second dialog. Closing the
            // editor from the host's next render must leave that dialog up.
            host.update(cx, |this, cx| this.open(window, cx));
            window.draw(cx).clear(cx);
            let other = window.open_dialog(cx, |dialog, _, _| {
                dialog.title("Other").entrance(DialogEntrance::None)
            });
            host.update(cx, |this, cx| {
                this.finished = true;
                cx.notify();
            });
            window.draw(cx).clear(cx);
            assert!(window.has_active_dialog(cx));
            assert!(host.read(cx).dialog.is_none());
            window.close_dialog_by_id(other, cx);
            assert!(!window.has_active_dialog(cx));
            assert!(host.read(cx).origin.is_focused(window));
        });
    }

    #[test]
    fn cli_args_round_trip_preserves_empty_quoted_and_special_tokens() {
        let cases: &[&[&str]] = &[
            &["-y", "@upstash/context7-mcp"],
            &["--empty", "", "--flag=foo\"bar", "a\\b", "two words"],
            &["--quote='single'", "--path", "/tmp/my dir/file"],
            &[
                "C:\\Program Files\\My Tool\\server.exe",
                "C:\\trailing\\",
                "",
            ],
        ];
        for case in cases {
            let input: Vec<String> = case.iter().map(|s| (*s).to_owned()).collect();
            let formatted = format_cli_args(&input);
            let reparsed = parse_cli_args(&formatted);
            assert_eq!(
                reparsed, input,
                "failed round-trip for formatted: {formatted}"
            );
        }
    }

    #[test]
    fn header_and_env_parsers_preserve_equals_and_colons() {
        let headers = vec![
            ("X-Fixture".to_owned(), "a=b".to_owned()),
            ("Authorization".to_owned(), "Bearer dGVzdA==".to_owned()),
            (
                "X-Url".to_owned(),
                "https://example.com:8443/path?k=v".to_owned(),
            ),
        ];
        let formatted_headers = format_kv_lines(&headers, ": ");
        assert_eq!(parse_header_lines(&formatted_headers), headers);

        let env = vec![
            (
                "API_URL".to_owned(),
                "https://example.com:8443/api".to_owned(),
            ),
            ("TOKEN".to_owned(), "abc==def".to_owned()),
        ];
        let formatted_env = format_kv_lines(&env, "=");
        assert_eq!(parse_env_lines(&formatted_env), env);
    }
}
