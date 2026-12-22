//! Account plan-usage limits per provider, read the way CodexBar reads them:
//! Claude's OAuth credential (macOS keychain first, then
//! `~/.claude/.credentials.json`) calls `api.anthropic.com/api/oauth/usage`; Codex's
//! `~/.codex/auth.json` token calls the ChatGPT backend's usage endpoint;
//! OpenCode Go's API key calls `opencode.ai/zen/go/v1/usage`; Grok answers
//! the `x.ai/billing` extension request on a short-lived `grok agent stdio`
//! probe. Payload shapes were verified against live responses or the
//! providers' own schemas, not guessed.
//!
//! Everything in this module blocks on subprocesses and the network and must
//! run on the background executor. Render reads only the parsed snapshot the
//! app entity stores.

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;

#[cfg(target_os = "macos")]
use std::process::Command;
use std::time::Duration;

use anyhow::{Context as _, anyhow};
use serde_json::{Value, json};

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CLAUDE_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
/// The usage endpoint rejects requests without this beta header.
const OAUTH_BETA_HEADER: &str = "oauth-2025-04-20";
/// User-Agent when the CLI's probed version is not known yet.
const FALLBACK_CLI_VERSION: &str = "2.1.0";

/// The absolute path keeps a shadowed `curl` on `PATH` out of the credential
/// exchange. Windows 10 build 17063 and later ship the same tool in System32.
#[cfg(not(windows))]
const CURL_PATH: &str = "/usr/bin/curl";
#[cfg(windows)]
const CURL_PATH: &str = r"C:\Windows\System32\curl.exe";

const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";

mod providers;
pub use launcher_protocol::usage::{
    BankedResets, PlanBalance, PlanUsage, PlanWindow, PlanWindowLabel, PlanWindowPeriod,
    ResetGrant, format_tokens, is_cli_quota_provider, quota_poll_interval, reset_label,
};
pub use providers::fetch_provider_quota;

// Keep the machine-readable reason across translation and anyhow contexts.
// The display text still belongs to the caller and can include remote content.
#[derive(Debug)]
struct ProbeFailure {
    message: String,
    cause: &'static str,
    http_status: Option<u16>,
    exit_code: Option<i32>,
}

impl std::fmt::Display for ProbeFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProbeFailure {}

fn probe_failure(cause: &'static str, message: String) -> ProbeFailure {
    ProbeFailure {
        cause,
        message,
        http_status: None,
        exit_code: None,
    }
}

fn usage_status(status: u16, provider: &str) -> anyhow::Result<()> {
    let (cause, message) = match status {
        200 => return Ok(()),
        401 | 403 => (
            if status == 401 {
                "authentication"
            } else {
                "forbidden"
            },
            tr!(
                "usage_error.signin_cannot_read",
                provider = provider,
                status = status
            ),
        ),
        429 => ("rate_limited", tr!("usage_error.rate_limited")),
        _ => (
            if status >= 500 {
                "server_error"
            } else {
                "http_status"
            },
            tr!("usage_error.http_status", status = status),
        ),
    };
    Err(ProbeFailure {
        http_status: Some(status),
        ..probe_failure(cause, message)
    }
    .into())
}

pub(crate) fn describe_probe_failure(
    event: &mut launcher_diagnostics::Event,
    error: &anyhow::Error,
) {
    if let Some(failure) = error.downcast_ref::<ProbeFailure>() {
        event.cause = Some(failure.cause);
        event.http_status = failure.http_status;
        event.exit_code = failure.exit_code;
    } else {
        event.classify_error_only(error.root_cause());
    }
}

struct OauthCredentials {
    access_token: String,
    subscription_type: Option<String>,
    rate_limit_tier: Option<String>,
}

/// Fetch the Claude account's plan usage. Blocking: keychain read, then one
/// HTTPS round trip. Never call from the UI thread.
pub fn fetch_claude_plan_usage(cli_version: Option<&str>) -> anyhow::Result<PlanUsage> {
    let credentials = read_credentials()?;
    claude_usage_with_credentials(credentials, cli_version)
}

fn claude_usage_with_credentials(
    credentials: OauthCredentials,
    cli_version: Option<&str>,
) -> anyhow::Result<PlanUsage> {
    let version = cli_version.unwrap_or(FALLBACK_CLI_VERSION);
    let user_agent = format!("claude-code/{version}");
    let fetch = |url: &str, agent: &str| {
        http_get(
            url,
            &[
                format!("Authorization: Bearer {}", credentials.access_token),
                format!("anthropic-beta: {OAUTH_BETA_HEADER}"),
                "Accept: application/json".to_owned(),
                format!("User-Agent: {agent}"),
            ],
        )
    };
    let (mut status, mut body) = fetch(
        &format!("{CLAUDE_USAGE_URL}?cedar_ember=1"),
        &format!("claude-cli/{version} (external, cli)"),
    )?;
    if status == 400 || (status == 403 && !body.contains("user:profile")) {
        // Some accounts allow the base usage request but reject the optional reset inventory.
        (status, body) = fetch(CLAUDE_USAGE_URL, &user_agent)?;
    }
    usage_status(status, "Claude Code")?;
    let body: Value = serde_json::from_str(&body).context(tr!("usage_error.invalid_json"))?;
    let mut usage = parse_plan_usage(&body, &credentials);
    // The stored credential's tier is login-time metadata and survives plan
    // changes unchanged — verified live: a keychain saying `max_5x` against a
    // profile reporting `max_20x`. The profile's organization tier is the
    // account's current plan, so it wins; the credential label stays as the
    // fallback when the profile is unreachable.
    if let Some(label) = fetch_claude_profile_plan_label(&credentials.access_token, &user_agent) {
        usage.plan_label = Some(label);
    }
    Ok(usage)
}

fn fetch_claude_profile_plan_label(access_token: &str, user_agent: &str) -> Option<String> {
    let (status, body) = http_get(
        CLAUDE_PROFILE_URL,
        &[
            format!("Authorization: Bearer {access_token}"),
            "Accept: application/json".to_owned(),
            format!("User-Agent: {user_agent}"),
        ],
    )
    .ok()?;
    if status != 200 {
        return None;
    }
    profile_plan_label(&serde_json::from_str(&body).ok()?)
}

/// "Max (20x)" from the profile's organization: `organization_type`
/// ("claude_max") names the plan, `rate_limit_tier`
/// ("default_claude_max_20x") carries the usage multiple.
fn profile_plan_label(body: &Value) -> Option<String> {
    let organization = body.get("organization")?;
    let tier = organization.get("rate_limit_tier").and_then(Value::as_str);
    let subscription = organization
        .get("organization_type")
        .and_then(Value::as_str)
        .and_then(|organization_type| organization_type.strip_prefix("claude_"));
    plan_label(subscription, tier)
}

/// Fetch the ChatGPT account's Codex rate limits: `~/.codex/auth.json` holds
/// the OAuth token and account id, and the ChatGPT backend answers with the
/// same primary/secondary windows the CLI's own status view shows. Blocking.
pub fn fetch_codex_plan_usage() -> anyhow::Result<PlanUsage> {
    let directory = crate::command_env::cached_login_shell_variable("CODEX_HOME".as_ref())
        .or_else(|| std::env::var_os("CODEX_HOME"))
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|p| p.join(".codex")))
        .context(tr!("usage_error.no_home_directory"))?;
    let path = directory.join("auth.json");
    let auth: Value = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .with_context(|| tr!("usage_error.read_file", path = path.display()))?,
    )
    .context(tr!("usage_error.codex_auth_invalid"))?;
    let access_token = auth
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            probe_failure(
                "credentials_missing",
                tr!("usage_error.codex_access_token_missing"),
            )
        })?;
    codex_usage_with_token(
        access_token,
        auth.pointer("/tokens/account_id").and_then(Value::as_str),
    )
}

fn codex_usage_with_token(
    access_token: &str,
    account_id: Option<&str>,
) -> anyhow::Result<PlanUsage> {
    let mut headers = vec![
        format!("Authorization: Bearer {access_token}"),
        "Accept: application/json".to_owned(),
        "User-Agent: launcher".to_owned(),
    ];
    if let Some(account_id) = account_id {
        headers.push(format!("ChatGPT-Account-Id: {account_id}"));
    }
    let (status, body) = http_get(CODEX_USAGE_URL, &headers)?;
    usage_status(status, "Codex")?;
    let body: Value = serde_json::from_str(&body).context(tr!("usage_error.invalid_json"))?;
    let mut usage = parse_codex_plan_usage(&body)
        .ok_or_else(|| probe_failure("missing_values", tr!("quota.no_values")))?;
    if let Some(reset) = usage.banked_resets.first_mut().filter(|r| r.count > 0)
        && let Ok((200, detail)) = http_get(
            "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits",
            &headers,
        )
        && let Ok(detail) = serde_json::from_str::<Value>(&detail)
    {
        reset.grants = codex_reset_grants(&detail, reset.count);
    }
    Ok(usage)
}

/// Fetch OpenCode Go's rolling, weekly, and monthly subscription limits.
/// `None` means OpenCode has no Go credential, which is normal for people
/// using Zen or any of OpenCode's many other providers. Blocking.
pub fn fetch_opencode_go_plan_usage() -> anyhow::Result<Option<PlanUsage>> {
    let Some(api_key) = opencode_go_api_key() else {
        return Ok(None);
    };
    let (status, body) = http_get(
        OPENCODE_GO_USAGE_URL,
        &[
            format!("Authorization: Bearer {api_key}"),
            "Accept: application/json".to_owned(),
            "User-Agent: launcher".to_owned(),
        ],
    )?;
    // An accepted key without a Go subscription needs a different remedy.
    if matches!(status, 401 | 403) {
        let (cause, message) = if status == 401 {
            (
                "authentication",
                tr!("usage_error.opencode_go_key_rejected", status = status),
            )
        } else {
            (
                "not_entitled",
                usage_error_detail(&body)
                    .unwrap_or_else(|| tr!("usage_error.opencode_go_not_entitled")),
            )
        };
        return Err(ProbeFailure {
            http_status: Some(status),
            ..probe_failure(cause, message)
        }
        .into());
    }
    usage_status(status, "OpenCode Go")?;
    let body: Value = serde_json::from_str(&body).context(tr!("usage_error.invalid_json"))?;
    parse_opencode_go_plan_usage(&body)
        .map(Some)
        .ok_or_else(|| {
            probe_failure("missing_values", tr!("usage_error.no_rate_limit_windows")).into()
        })
}

/// The endpoint's own sentence, when it sent one.
///
/// These bodies are `{"type":"error","error":{"type":..,"message":..}}`, and
/// the message is the only part that says what to actually do — an
/// `EntitlementError` and a revoked key are both HTTP 403 otherwise.
fn usage_error_detail(body: &str) -> Option<String> {
    serde_json::from_str::<Value>(body)
        .ok()?
        .pointer("/error/message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
}

/// Match OpenCode's credential precedence closely enough for its Go provider:
/// `OPENCODE_AUTH_CONTENT` replaces the stored credentials, a stored provider
/// entry overrides the catalog environment key, and `OPENCODE_API_KEY` remains
/// the fallback.
///
/// OpenCode keeps credentials in its own database, which it seeds once from
/// the older `auth.json` and never writes back. The database is therefore
/// authoritative wherever it exists — a key removed there must not return from
/// the file — and `auth.json` only answers for a machine that has not started
/// OpenCode since upgrading.
fn opencode_go_api_key() -> Option<String> {
    let stored = match crate::provider_instance::env_value("OPENCODE_AUTH_CONTENT")
        .and_then(|value| value.into_string().ok())
        .and_then(|payload| serde_json::from_str::<Value>(&payload).ok())
    {
        Some(auth) => opencode_go_api_key_from_auth(Some(&auth)),
        None => opencode_data_directory().and_then(|data| {
            opencode_go_api_key_from_store(&opencode_database_path(&data)).unwrap_or_else(|| {
                let payload = std::fs::read_to_string(data.join("auth.json")).ok()?;
                let auth = serde_json::from_str::<Value>(&payload).ok()?;
                opencode_go_api_key_from_auth(Some(&auth))
            })
        }),
    };
    stored.or_else(|| {
        crate::provider_instance::env_value("OPENCODE_API_KEY")
            .and_then(|value| value.into_string().ok())
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty())
    })
}

/// `${XDG_DATA_HOME:-~/.local/share}/opencode`, on every platform.
fn opencode_data_directory() -> Option<PathBuf> {
    let data_home = crate::provider_instance::env_dir("XDG_DATA_HOME")
        .or_else(|| dirs::home_dir().map(|home| home.join(".local/share")))?;
    Some(data_home.join("opencode"))
}

/// OpenCode's database, which `OPENCODE_DB` can move. A relative override is
/// resolved against the data directory, as OpenCode itself resolves it.
fn opencode_database_path(data: &Path) -> PathBuf {
    match crate::provider_instance::env_dir("OPENCODE_DB") {
        Some(path) => data.join(path),
        None => data.join("opencode.db"),
    }
}

/// The Go key in OpenCode's credential store: `None` when there is no store
/// to read, `Some(None)` when the store holds no usable Go key.
///
/// Opened read-only: the store belongs to the user's running OpenCode
/// service, and Launcher must never write to it.
fn opencode_go_api_key_from_store(database: &Path) -> Option<Option<String>> {
    let connection = rusqlite::Connection::open_with_flags(
        database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = connection.busy_timeout(Duration::from_millis(500));
    // A database without the table predates OpenCode's credential store.
    let mut statement = connection
        .prepare(
            "SELECT value FROM credential WHERE integration_id = 'opencode-go' \
             ORDER BY active DESC, time_updated DESC",
        )
        .ok()?;
    let values = statement
        .query_map([], |row| row.get::<_, String>(0))
        .ok()?
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    Some(values.iter().find_map(|value| {
        let credential = serde_json::from_str::<Value>(value).ok()?;
        if credential.get("type").and_then(Value::as_str) != Some("key") {
            return None;
        }
        credential
            .get("key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
    }))
}

fn opencode_go_api_key_from_auth(auth: Option<&Value>) -> Option<String> {
    let entry = auth?.get("opencode-go")?;
    if entry.get("type").and_then(Value::as_str) != Some("api") {
        return None;
    }
    entry
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
}

/// Live shape verified on 2026-08-12. Standard Zen has no corresponding
/// `/zen/v1/usage` route, so these rows deliberately represent Go only.
fn parse_opencode_go_plan_usage(body: &Value) -> Option<PlanUsage> {
    let usage = body.get("usage")?;
    let windows = [
        (
            "rolling",
            PlanWindowLabel::Period {
                period: PlanWindowPeriod::Hours { count: 5 },
                scope: None,
                prefix: None,
            },
        ),
        (
            "weekly",
            PlanWindowLabel::Period {
                period: PlanWindowPeriod::Weekly,
                scope: None,
                prefix: None,
            },
        ),
        (
            "monthly",
            PlanWindowLabel::Period {
                period: PlanWindowPeriod::Monthly,
                scope: None,
                prefix: None,
            },
        ),
    ]
    .into_iter()
    .filter_map(|(key, label_kind)| {
        let window = usage.get(key)?;
        Some(PlanWindow::with_label_kind(
            key,
            label_kind,
            window.get("percent").and_then(Value::as_f64)?,
            window
                .get("resetsAt")
                .and_then(Value::as_str)
                .and_then(|reset| chrono::DateTime::parse_from_rfc3339(reset).ok())
                .map(|date| date.timestamp()),
        ))
    })
    .collect::<Vec<_>>();
    if windows.is_empty() {
        return None;
    }
    Some(PlanUsage {
        banked_resets: Vec::new(),
        balances: Vec::new(),
        plan_label: Some("Go".to_owned()),
        windows,
    })
}

/// Fetch Grok's plan usage by asking the agent itself: a short-lived
/// `grok agent stdio` process answers the `x.ai/billing` extension request
/// with the account's monthly quota. Blocking, bounded by timeouts, and the
/// probe process is always torn down.
pub fn fetch_grok_plan_usage(binary: &std::path::Path) -> anyhow::Result<PlanUsage> {
    let mut command = crate::command_env::command(binary);
    let command = command
        .args(["agent", "stdio"])
        .env("GROK_OAUTH2_REFERRER", "launcher")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child =
        crate::command_env::spawn(command).context(tr!("usage_error.start_grok_probe"))?;
    let result = grok_billing_over_stdio(&mut child);
    // The probe has no shutdown request; ending it is the protocol.
    let _ = child.kill();
    let _ = child.wait();
    result.and_then(|billing| parse_grok_billing(&billing))
}

fn grok_billing_over_stdio(child: &mut std::process::Child) -> anyhow::Result<Value> {
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!(tr!("usage_error.grok_stdin_unavailable")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!(tr!("usage_error.grok_stdout_unavailable")))?;
    let (lines_tx, lines) = crossbeam_channel::unbounded::<Value>();
    std::thread::Builder::new()
        .name("launcher-grok-usage-probe".into())
        .spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line)
                    && lines_tx.send(value).is_err()
                {
                    break;
                }
            }
        })
        .context(tr!("usage_error.start_grok_reader"))?;

    let mut send = |id: u64, method: &str, params: Value| -> anyhow::Result<()> {
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        serde_json::to_writer(&mut stdin, &message)?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        Ok(())
    };
    let wait_for = |id: u64| -> anyhow::Result<Value> {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let timeout = || {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    tr!("usage_error.grok_billing_timeout"),
                )
            };
            let remaining = deadline
                .checked_duration_since(std::time::Instant::now())
                .ok_or_else(timeout)?;
            let message = lines.recv_timeout(remaining).map_err(|error| match error {
                crossbeam_channel::RecvTimeoutError::Timeout => timeout(),
                crossbeam_channel::RecvTimeoutError::Disconnected => std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    tr!("usage_error.grok_stdout_unavailable"),
                ),
            })?;
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = message.pointer("/error/message").and_then(Value::as_str) {
                return Err(anyhow!(tr!("usage_error.grok_answered", error = error)));
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    };

    // The same initialize the ACP session sends; billing is only served on an
    // initialized connection.
    send(
        1,
        "initialize",
        json!({
            "protocolVersion": "1",
            "clientCapabilities": {
                "fs": {"readTextFile": false, "writeTextFile": false},
                "terminal": false
            }
        }),
    )?;
    wait_for(1)?;
    send(2, "_x.ai/billing", json!({}))?;
    wait_for(2)
}

/// Map `_x.ai/billing` into the panel's rows. Verified live: current builds
/// wrap the billing config in a `config` object beside `subscription_tier`,
/// and unified-billing accounts may report a period without any percent
/// meter — the tier still names the plan then. Older flat shapes carry
/// `monthlyLimit`/`usage` totals instead of `creditUsagePercent`.
fn parse_grok_billing(billing: &Value) -> anyhow::Result<PlanUsage> {
    let config = billing
        .get("config")
        .filter(|config| config.is_object())
        .unwrap_or(billing);
    let plan_label = billing
        .get("subscription_tier")
        .or_else(|| config.get("subscription_tier"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|tier| !tier.is_empty())
        .map(str::to_owned);
    let percent = config
        .get("creditUsagePercent")
        .and_then(Value::as_f64)
        .or_else(|| {
            let limit = config
                .pointer("/monthlyLimit/val")
                .and_then(Value::as_f64)
                .filter(|limit| *limit > 0.0)?;
            let used = config
                .pointer("/usage/totalUsed/val")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            Some(used * 100.0 / limit)
        });

    let mut windows = Vec::new();
    if let Some(percent) = percent {
        let period = match config
            .pointer("/currentPeriod/type")
            .and_then(Value::as_str)
        {
            Some(period) if period.contains("WEEKLY") => PlanWindowPeriod::Weekly,
            Some(period) if period.contains("DAILY") => PlanWindowPeriod::Daily,
            _ => PlanWindowPeriod::Monthly,
        };
        let resets_at = config
            .get("billingPeriodEnd")
            .or_else(|| config.pointer("/currentPeriod/end"))
            .or_else(|| config.pointer("/billingCycle/billingPeriodEnd"))
            .and_then(Value::as_str)
            .and_then(|end| chrono::DateTime::parse_from_rfc3339(end).ok())
            .map(|date| date.timestamp());
        windows.push(PlanWindow::with_label_kind(
            config
                .pointer("/currentPeriod/type")
                .and_then(Value::as_str)
                .unwrap_or("monthly"),
            PlanWindowLabel::Period {
                period,
                scope: None,
                prefix: None,
            },
            percent,
            resets_at,
        ));
    }
    if plan_label.is_none() && windows.is_empty() {
        return Err(anyhow!(tr!("usage_error.grok_no_billing_data")));
    }
    Ok(PlanUsage {
        banked_resets: Vec::new(),
        balances: Vec::new(),
        plan_label,
        windows,
    })
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str()?.parse().ok())
        .filter(|n| n.is_finite())
}

/// Both the usage endpoint and app-server report the account balance under
/// `credits.balance`. A missing amount or unlimited account has no numeric sample.
pub(crate) fn codex_credit_balance(credits: &Value) -> Option<PlanBalance> {
    if credits["unlimited"].as_bool() == Some(true) {
        return None;
    }
    number(&credits["balance"]).map(PlanBalance::credits)
}

/// Map the ChatGPT backend's usage response (primary/secondary windows in
/// seconds, plus model-scoped `additional_rate_limits`) into the panel's
/// rows.
fn parse_codex_plan_usage(body: &Value) -> Option<PlanUsage> {
    let mut windows = Vec::new();
    if let Some(rate_limit) = body.get("rate_limit") {
        push_codex_windows(&mut windows, rate_limit, None);
    }
    for entry in body
        .get("additional_rate_limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(rate_limit) = entry.get("rate_limit") else {
            continue;
        };
        let name = entry
            .get("limit_name")
            .and_then(Value::as_str)
            .unwrap_or("Model");
        push_codex_windows(&mut windows, rate_limit, Some(name));
    }
    let credit = codex_credit_balance(&body["credits"]);
    if let Some(review) = body.get("code_review_rate_limit") {
        push_codex_windows(&mut windows, review, Some("Code review"));
    }
    let resets = &body["rate_limit_reset_credits"];
    let banked = resets["available_count"]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .map(|count| BankedResets {
            source: "Codex".into(),
            grants: Vec::new(),
            count,
            usable_now: resets["applicable_available_count"]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .filter(|n| *n <= count),
        });
    if windows.is_empty() && credit.is_none() && banked.is_none() {
        return None;
    }
    Some(PlanUsage {
        banked_resets: banked.into_iter().collect(),
        balances: credit.into_iter().collect(),
        plan_label: openai_plan_label(body.get("plan_type").and_then(Value::as_str)),
        windows,
    })
}

/// The account-wide lanes read "5-hour limit"; a model-scoped lane reads
/// "Weekly · GPT-5.3-Codex-Spark", mirroring the Claude panel's scoped rows.
fn push_codex_windows(windows: &mut Vec<PlanWindow>, rate_limit: &Value, scope: Option<&str>) {
    for key in ["primary_window", "secondary_window"] {
        let Some(window) = rate_limit.get(key).filter(|window| !window.is_null()) else {
            continue;
        };
        let Some(percent) = window.get("used_percent").and_then(Value::as_f64) else {
            continue;
        };
        let minutes = window
            .get("limit_window_seconds")
            .and_then(Value::as_i64)
            .map(|seconds| seconds / 60);
        let label_kind = PlanWindowLabel::Period {
            period: PlanWindowPeriod::from_minutes(minutes),
            scope: scope.map(str::to_owned),
            prefix: None,
        };
        windows.push(PlanWindow::with_label_kind(
            PlanWindow::codex_id(key, minutes, scope),
            label_kind,
            percent,
            window.get("reset_at").and_then(Value::as_i64),
        ));
    }
}

/// "5-hour limit" / "Weekly limit" from a window duration, shared by the
/// Codex stream notification (minutes) and the ChatGPT usage endpoint
/// (seconds, converted by the caller).
pub fn window_label_from_minutes(minutes: Option<i64>) -> String {
    PlanWindowPeriod::from_minutes(minutes).display_label()
}

/// ChatGPT plan names, shared by the Codex stream notification and the usage
/// endpoint. The tier strings themselves encode the usage multiple — plain
/// `pro` is the 20x plan and `prolite` the 5x one (CodexBar ships the same
/// mapping). Unknown tiers stay unlabeled rather than guessing.
pub fn openai_plan_label(plan: Option<&str>) -> Option<String> {
    Some(
        match plan? {
            "free" | "free_workspace" | "guest" => "Free",
            "go" => "Go",
            "plus" => "Plus",
            "pro" => "Pro (20x)",
            "prolite" | "pro_lite" => "Pro (5x)",
            "team" => "Team",
            "business" | "self_serve_business_usage_based" => "Business",
            "enterprise" | "ent26" | "enterprise_cbp_usage_based" => "Enterprise",
            "edu" | "education" | "k12" => "Edu",
            _ => return None,
        }
        .to_owned(),
    )
}

/// The Claude Code OAuth blob: keychain on macOS, with the credentials file as
/// the cross-platform fallback. Claude Code stores the macOS item via
/// `security`, so `security` is on its ACL and this read does not prompt.
fn read_credentials() -> anyhow::Result<OauthCredentials> {
    #[cfg(target_os = "macos")]
    let payload = keychain_payload().or_else(|keychain_error| {
        credentials_file_payload()
            .map_err(|_| keychain_error.context(tr!("usage_error.claude_credentials_missing")))
    })?;
    #[cfg(not(target_os = "macos"))]
    let payload =
        credentials_file_payload().context(tr!("usage_error.claude_credentials_missing"))?;
    parse_credentials(&payload)
}

#[cfg(target_os = "macos")]
fn keychain_service(directory: Option<&Path>) -> String {
    use sha2::{Digest, Sha256};
    use unicode_normalization::UnicodeNormalization;

    // Match Claude Code's secure storage service suffix for custom profiles.
    let Some(directory) = directory else {
        return KEYCHAIN_SERVICE.to_owned();
    };
    let normalized = directory.to_string_lossy().nfc().collect::<String>();
    let suffix = format!("{:x}", Sha256::digest(normalized.as_bytes()));
    format!("{KEYCHAIN_SERVICE}-{}", &suffix[..8])
}

#[cfg(target_os = "macos")]
fn keychain_payload() -> anyhow::Result<String> {
    let service =
        keychain_service(crate::provider_instance::claude_keychain_directory().as_deref());
    let output = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", &service, "-w"])
        .stdin(Stdio::null())
        .output()
        .context(tr!("usage_error.run_security"))?;
    if !output.status.success() {
        return Err(ProbeFailure {
            exit_code: output.status.code(),
            ..probe_failure(
                "keychain_unavailable",
                tr!("usage_error.keychain_item_missing", service = service),
            )
        }
        .into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn credentials_file_payload() -> anyhow::Result<String> {
    let path = crate::provider_inspect::claude_config_dir(dirs::home_dir().as_deref())
        .ok_or_else(|| anyhow!(tr!("usage_error.no_home_directory")))?
        .join(".credentials.json");
    std::fs::read_to_string(&path)
        .with_context(|| tr!("usage_error.read_file", path = path.display()))
}

fn parse_credentials(payload: &str) -> anyhow::Result<OauthCredentials> {
    let value: Value = serde_json::from_str(payload.trim())
        .context(tr!("usage_error.claude_credentials_invalid"))?;
    let oauth = value.get("claudeAiOauth").ok_or_else(|| {
        probe_failure(
            "credentials_missing",
            tr!("usage_error.claude_oauth_missing"),
        )
    })?;
    let access_token = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            probe_failure(
                "credentials_missing",
                tr!("usage_error.claude_access_token_missing"),
            )
        })?
        .to_owned();
    let field = |name: &str| {
        oauth
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|value| !value.is_empty())
    };
    Ok(OauthCredentials {
        access_token,
        subscription_type: field("subscriptionType"),
        rate_limit_tier: field("rateLimitTier"),
    })
}

/// GET `url` with the given header lines. Headers travel to curl as a config
/// on stdin, never on argv, so bearer tokens cannot show up in the process
/// table. Shared with the usage-history rate-table fetch.
pub fn http_get(url: &str, headers: &[String]) -> anyhow::Result<(u16, String)> {
    http_request(url, headers, None)
}

fn escape_curl_config_value(value: &str) -> anyhow::Result<String> {
    anyhow::ensure!(
        !value.chars().any(char::is_control),
        "invalid curl config value"
    );
    Ok(value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn http_request(
    url: &str,
    headers: &[String],
    json_body: Option<&Value>,
) -> anyhow::Result<(u16, String)> {
    let mut command = crate::command_env::plain_command(CURL_PATH);
    command.args([
        "-q",
        "-sS",
        "--max-time",
        "15",
        "--suppress-connect-headers",
        "-D",
        "-",
        "-K",
        "-",
    ]);
    let mut child = command
        .arg(url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context(tr!("usage_error.run_curl"))?;
    {
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| anyhow!(tr!("usage_error.curl_stdin_unavailable")))?;
        for header in headers {
            let header = escape_curl_config_value(header)?;
            writeln!(stdin, "header = \"{header}\"").context(tr!("usage_error.configure_curl"))?;
        }
        if let Some(body) = json_body {
            // Avoid `--json` (requires curl >= 7.82, absent on Ubuntu 22.04) and keep
            // the request payload off argv by passing it through the `-K -` config.
            writeln!(stdin, "header = \"Content-Type: application/json\"")
                .context(tr!("usage_error.configure_curl"))?;
            let encoded = escape_curl_config_value(&body.to_string())?;
            writeln!(stdin, "data-raw = \"{encoded}\"")
                .context(tr!("usage_error.configure_curl"))?;
        }
    }
    let output = child
        .wait_with_output()
        .context(tr!("usage_error.curl_did_not_finish"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let error = stderr
            .lines()
            .last()
            .map(str::trim)
            .filter(|error| !error.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| tr!("usage_error.unknown_error"));
        return Err(ProbeFailure {
            exit_code: output.status.code(),
            ..probe_failure("curl_failed", tr!("usage_error.curl_failed", error = error))
        }
        .into());
    }
    split_status_and_body(&String::from_utf8_lossy(&output.stdout))
}

/// `-D -` prefixes the body with the response headers; the status code is on
/// the first line and the body follows the blank separator line.
fn split_status_and_body(raw: &str) -> anyhow::Result<(u16, String)> {
    let status = raw
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| anyhow!(tr!("usage_error.curl_no_status")))?;
    let body = raw
        .split_once("\r\n\r\n")
        .or_else(|| raw.split_once("\n\n"))
        .map(|(_, body)| body)
        .unwrap_or_default();
    Ok((status, body.to_owned()))
}

fn grant_text(row: &Value, key: &str) -> Option<String> {
    row[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn codex_reset_grants(body: &Value, count: u32) -> Vec<ResetGrant> {
    // Inventory may change between the two reads. Keep the successful usage
    // sample even when its optional detail response no longer matches.
    if body["available_count"]
        .as_u64()
        .is_some_and(|n| n != u64::from(count))
    {
        return Vec::new();
    }
    body["credits"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["status"] == "available")
        .map(|row| ResetGrant {
            count: 1,
            title: grant_text(row, "title"),
            description: grant_text(row, "description"),
            granted_at: parse_reset(row.get("granted_at")),
            expires_at: parse_reset(row.get("expires_at")),
            starts_at: None,
        })
        .take(count as usize)
        .collect()
}

fn claude_banked_resets(status: &Value, now: i64) -> Option<BankedResets> {
    if status["eligible"] != true {
        return None;
    }
    let mut grants = Vec::new();
    let mut count = 0u32;
    let mut usable_now = Some(0u32);
    for grant in status["grants"].as_array()? {
        if grant["paused"].as_bool()? {
            continue;
        }
        let bound = |key: &str| {
            if grant[key].is_null() {
                Some(None)
            } else {
                parse_reset(grant.get(key)).map(Some)
            }
        };
        let starts_at = bound("starts_at")?;
        let expires_at = bound("ends_at")?;
        if starts_at.is_some_and(|at| at > now) || expires_at.is_some_and(|at| at <= now) {
            continue;
        }
        let left = u32::try_from(grant["resets_left"].as_u64()?).ok()?;
        if left == 0 {
            continue;
        }
        count = count.checked_add(left)?;
        grants.push(ResetGrant {
            count: left,
            title: grant_text(grant, "title"),
            description: grant_text(grant, "description"),
            granted_at: parse_reset(grant.get("granted_at")),
            starts_at,
            expires_at,
        });
        usable_now = match grant["usable_now"].as_bool() {
            Some(true) => usable_now.map(|n| n + left),
            Some(false) => usable_now,
            None => None,
        };
    }
    Some(BankedResets {
        source: "Claude".into(),
        grants,
        count,
        usable_now,
    })
}

fn claude_cloud_balance(cloud: &Value, now: i64) -> Option<PlanBalance> {
    if cloud["locked_reason"]
        .as_str()
        .is_some_and(|reason| !reason.trim().is_empty())
        || (!cloud["resets_at"].is_null() && parse_reset(cloud.get("resets_at"))? <= now)
    {
        return None;
    }
    let limit = number(&cloud["limit_dollars"]).filter(|n| *n > 0.)?;
    let remaining = number(&cloud["remaining_dollars"])
        .or_else(|| Some(limit - number(&cloud["used_dollars"])?))?;
    (0. ..=limit).contains(&remaining).then(|| PlanBalance {
        label: "Cloud credits".into(),
        currency: "USD".into(),
        remaining,
    })
}

fn parse_plan_usage(body: &Value, credentials: &OauthCredentials) -> PlanUsage {
    let now = chrono::Utc::now().timestamp();
    let mut windows = limit_entry_windows(body);
    if windows.is_empty() {
        windows = flat_field_windows(body);
    }
    if body["extra_usage"]["is_enabled"] == true
        && let Some(used) = number(&body["extra_usage"]["utilization"])
    {
        windows.push(PlanWindow::with_label_kind(
            "extra_usage",
            PlanWindowLabel::ExtraUsage { prefix: None },
            used,
            None,
        ));
    }
    PlanUsage {
        banked_resets: claude_banked_resets(&body["cedar_ember"], now)
            .into_iter()
            .collect(),
        balances: claude_cloud_balance(&body["iguana_necktie"], now)
            .into_iter()
            .collect(),
        plan_label: plan_label(
            credentials.subscription_type.as_deref(),
            credentials.rate_limit_tier.as_deref(),
        ),
        windows,
    }
}

/// The modern shape: a `limits` array whose entries carry a `kind` and, for
/// model-scoped lanes, the model's display name.
fn limit_entry_windows(body: &Value) -> Vec<PlanWindow> {
    let Some(limits) = body.get("limits").and_then(Value::as_array) else {
        return Vec::new();
    };
    limits
        .iter()
        .filter_map(|entry| {
            let (id, label_kind) = match entry.get("kind").and_then(Value::as_str)? {
                "session" => (
                    "five_hour".to_owned(),
                    PlanWindowLabel::Period {
                        period: PlanWindowPeriod::Hours { count: 5 },
                        scope: None,
                        prefix: None,
                    },
                ),
                "weekly_all" => (
                    "seven_day".to_owned(),
                    PlanWindowLabel::WeeklyAllModels { prefix: None },
                ),
                "weekly_scoped" => {
                    let model = entry
                        .pointer("/scope/model/display_name")
                        .and_then(Value::as_str)
                        .unwrap_or("model");
                    (
                        format!("seven_day_{}", model.to_lowercase()),
                        PlanWindowLabel::WeeklyModel {
                            model: model.to_owned(),
                            prefix: None,
                        },
                    )
                }
                // Overage/credit lanes render elsewhere if ever wanted; the
                // meter mirrors the CLI's three quota rows.
                _ => return None,
            };
            Some(PlanWindow::with_label_kind(
                id,
                label_kind,
                entry.get("percent").and_then(Value::as_f64)?,
                parse_reset(entry.get("resets_at")),
            ))
        })
        .collect()
}

/// The older flat shape, kept as a fallback for accounts the `limits` array
/// has not reached.
fn flat_field_windows(body: &Value) -> Vec<PlanWindow> {
    [
        "five_hour",
        "seven_day",
        "seven_day_opus",
        "seven_day_sonnet",
    ]
    .into_iter()
    .filter_map(|key| {
        let window = body.get(key)?;
        let label_kind = match key {
            "five_hour" => PlanWindowLabel::Period {
                period: PlanWindowPeriod::Hours { count: 5 },
                scope: None,
                prefix: None,
            },
            "seven_day" => PlanWindowLabel::WeeklyAllModels { prefix: None },
            "seven_day_opus" => PlanWindowLabel::WeeklyModel {
                model: "Opus".into(),
                prefix: None,
            },
            "seven_day_sonnet" => PlanWindowLabel::WeeklyModel {
                model: "Sonnet".into(),
                prefix: None,
            },
            _ => return None,
        };
        Some(PlanWindow::with_label_kind(
            key,
            label_kind,
            window.get("utilization").and_then(Value::as_f64)?,
            parse_reset(window.get("resets_at")),
        ))
    })
    .collect()
}

fn parse_reset(value: Option<&Value>) -> Option<i64> {
    let text = value?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|date| date.timestamp())
}

/// "Max (5x)" from `subscriptionType: "max"` + `rateLimitTier:
/// "default_claude_max_5x"`, matching how the CLI titles its usage panel.
fn plan_label(subscription_type: Option<&str>, rate_limit_tier: Option<&str>) -> Option<String> {
    let tier_words = rate_limit_tier
        .map(|tier| {
            tier.to_ascii_lowercase()
                .split(['_', '-', ' '])
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let base = subscription_type.map(str::to_ascii_lowercase).or_else(|| {
        ["max", "pro", "team", "enterprise"]
            .into_iter()
            .find(|plan| tier_words.iter().any(|word| word == plan))
            .map(str::to_owned)
    })?;
    let mut label = match base.as_str() {
        "max" => "Max".to_owned(),
        "pro" => "Pro".to_owned(),
        "team" => "Team".to_owned(),
        "enterprise" => "Enterprise".to_owned(),
        other => {
            let mut chars = other.chars();
            let first = chars.next()?;
            first.to_uppercase().collect::<String>() + chars.as_str()
        }
    };
    if base == "max"
        && let Some(position) = tier_words.iter().position(|word| word == "max")
        && let Some(multiplier) = tier_words.get(position + 1)
        && multiplier.ends_with('x')
        && multiplier[..multiplier.len() - 1].parse::<u32>().is_ok()
    {
        label = format!("{label} ({multiplier})");
    }
    Some(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn claude_keychain_service_tracks_the_profile_and_normalizes_unicode() {
        assert_eq!(keychain_service(None), "Claude Code-credentials");
        assert_eq!(
            keychain_service(Some(Path::new("/Users/profile/.claude-alt"))),
            "Claude Code-credentials-0a0c4465"
        );
        assert_eq!(
            keychain_service(Some(Path::new("/tmp/cafe\u{301}"))),
            keychain_service(Some(Path::new("/tmp/café")))
        );
    }

    /// Trimmed from a live response captured on 2026-08-07.
    const LIVE_BODY: &str = r#"{
        "five_hour": {"utilization": 41.0, "resets_at": "2026-08-07T14:59:59.729061+00:00"},
        "seven_day": {"utilization": 20.0, "resets_at": "2026-08-13T11:59:59.729091+00:00"},
        "seven_day_opus": null,
        "limits": [
            {"kind": "session", "group": "session", "percent": 41, "severity": "normal",
             "resets_at": "2026-08-07T14:59:59.729061+00:00", "scope": null, "is_active": true},
            {"kind": "weekly_all", "group": "weekly", "percent": 20, "severity": "normal",
             "resets_at": "2026-08-13T11:59:59.729091+00:00", "scope": null, "is_active": false},
            {"kind": "weekly_scoped", "group": "weekly", "percent": 38, "severity": "normal",
             "resets_at": "2026-08-13T11:59:59.729307+00:00",
             "scope": {"model": {"id": null, "display_name": "Fable"}, "surface": null},
             "is_active": false}
        ]
    }"#;

    fn credentials(tier: Option<&str>, subscription: Option<&str>) -> OauthCredentials {
        OauthCredentials {
            access_token: "token".into(),
            subscription_type: subscription.map(str::to_owned),
            rate_limit_tier: tier.map(str::to_owned),
        }
    }

    #[test]
    fn parses_the_limits_array_into_the_three_quota_rows() {
        let body: Value = serde_json::from_str(LIVE_BODY).unwrap();
        let usage = parse_plan_usage(
            &body,
            &credentials(Some("default_claude_max_5x"), Some("max")),
        );
        assert_eq!(usage.plan_label.as_deref(), Some("Max (5x)"));
        let rows = usage
            .windows
            .iter()
            .map(|window| (window.label.as_str(), window.percent))
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [
                ("5-hour limit", 41.0),
                ("Weekly · all models", 20.0),
                ("Weekly · Fable", 38.0),
            ]
        );
        assert!(
            usage
                .windows
                .iter()
                .all(|window| window.resets_at.is_some())
        );
    }

    #[test]
    fn falls_back_to_flat_fields_when_the_limits_array_is_missing() {
        let body: Value = serde_json::from_str(
            r#"{
                "five_hour": {"utilization": 12.5, "resets_at": "2026-08-07T14:59:59+00:00"},
                "seven_day": {"utilization": 3.0, "resets_at": "2026-08-13T11:59:59+00:00"},
                "seven_day_opus": {"utilization": 7.0, "resets_at": "2026-08-13T11:59:59+00:00"}
            }"#,
        )
        .unwrap();
        let usage = parse_plan_usage(&body, &credentials(None, Some("pro")));
        assert_eq!(usage.plan_label.as_deref(), Some("Pro"));
        assert_eq!(
            usage
                .windows
                .iter()
                .map(|window| window.label.as_str())
                .collect::<Vec<_>>(),
            ["5-hour limit", "Weekly · all models", "Weekly · Opus"]
        );
    }

    #[test]
    fn the_profile_organization_names_the_live_plan() {
        // Shape captured live on 2026-08-07: the keychain still said 5x while
        // the profile reported the account's actual 20x tier.
        let body: Value = serde_json::from_str(
            r#"{
                "account": {"has_claude_max": true},
                "organization": {
                    "organization_type": "claude_max",
                    "billing_type": "stripe_subscription",
                    "rate_limit_tier": "default_claude_max_20x"
                }
            }"#,
        )
        .unwrap();
        assert_eq!(profile_plan_label(&body).as_deref(), Some("Max (20x)"));
        assert_eq!(profile_plan_label(&serde_json::json!({})), None);
    }

    #[test]
    fn plan_labels_cover_tier_multipliers_and_missing_metadata() {
        assert_eq!(
            plan_label(Some("max"), Some("default_claude_max_20x")).as_deref(),
            Some("Max (20x)")
        );
        // The tier alone still names the plan.
        assert_eq!(
            plan_label(None, Some("default_claude_max_5x")).as_deref(),
            Some("Max (5x)")
        );
        assert_eq!(plan_label(Some("pro"), None).as_deref(), Some("Pro"));
        assert_eq!(plan_label(None, None), None);
    }

    #[test]
    fn probe_diagnostics_survive_context_and_translation() {
        for (status, cause) in [
            (401, "authentication"),
            (403, "forbidden"),
            (429, "rate_limited"),
            (503, "server_error"),
        ] {
            let error = usage_status(status, "private input")
                .unwrap_err()
                .context("private context");
            let mut event = launcher_diagnostics::Event::new("quota.fetch_failed");
            describe_probe_failure(&mut event, &error);
            assert_eq!(event.cause, Some(cause));
            assert_eq!(event.http_status, Some(status));
            assert!(!serde_json::to_string(&event).unwrap().contains("private"));
        }
        let mut event = launcher_diagnostics::Event::new("quota.fetch_failed");
        let error = parse_credentials("{}").err().unwrap();
        describe_probe_failure(&mut event, &error);
        assert_eq!(event.cause, Some("credentials_missing"));
    }

    #[test]
    fn credentials_parse_reads_the_keychain_blob_shape() {
        let parsed = parse_credentials(
            r#"{"claudeAiOauth": {"accessToken": "sk-ant-oat01-abc",
                "subscriptionType": "max", "rateLimitTier": "default_claude_max_5x"}}"#,
        )
        .unwrap();
        assert_eq!(parsed.access_token, "sk-ant-oat01-abc");
        assert_eq!(parsed.subscription_type.as_deref(), Some("max"));
        assert!(parse_credentials(r#"{"mcpOAuth": {}}"#).is_err());
    }

    #[test]
    fn status_line_and_body_split_from_curl_header_dump() {
        let (status, body) =
            split_status_and_body("HTTP/2 200 \r\ncontent-type: application/json\r\n\r\n{\"a\":1}")
                .unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, "{\"a\":1}");
    }

    #[test]
    fn codex_usage_endpoint_maps_windows_and_plan() {
        // Shape mirrors the ChatGPT backend response CodexBar decodes.
        let body: Value = serde_json::from_str(
            r#"{
                "plan_type": "plus",
                "rate_limit": {
                    "primary_window":
                        {"used_percent": 37, "reset_at": 1800000000, "limit_window_seconds": 18000},
                    "secondary_window":
                        {"used_percent": 8, "reset_at": 1800500000, "limit_window_seconds": 604800}
                }
            }"#,
        )
        .unwrap();
        let usage = parse_codex_plan_usage(&body).expect("both windows should map");
        assert_eq!(usage.plan_label.as_deref(), Some("Plus"));
        assert_eq!(
            usage
                .windows
                .iter()
                .map(|window| (window.label.as_str(), window.percent, window.resets_at))
                .collect::<Vec<_>>(),
            [
                ("5-hour limit", 37.0, Some(1_800_000_000)),
                ("Weekly limit", 8.0, Some(1_800_500_000)),
            ]
        );
        assert!(parse_codex_plan_usage(&serde_json::json!({"plan_type": "plus"})).is_none());
    }

    #[test]
    fn codex_accepts_credit_only_snapshots_and_preserves_observed_zero() {
        for (balance, expected) in [
            (json!("62500.0000000000"), 62500.),
            (json!(3.25), 3.25),
            (json!("0"), 0.),
        ] {
            let usage = parse_codex_plan_usage(&json!({
                "credits": {"has_credits": expected > 0., "unlimited": false, "balance": balance}
            }))
            .unwrap();
            assert_eq!(usage.balances, [PlanBalance::credits(expected)]);
            assert!(usage.windows.is_empty());
        }
        for credits in [
            Value::Null,
            json!({"has_credits": false}),
            json!({"balance": null}),
            json!({"balance": "NaN"}),
            json!({"balance": "unknown"}),
            json!({"balance": "0", "unlimited": true}),
        ] {
            assert!(parse_codex_plan_usage(&json!({"credits": credits})).is_none());
        }
    }

    #[test]
    fn codex_reset_details_keep_available_grants_and_ignore_redemption_handles() {
        let data = json!({"available_count":2,"credits":[
            {"status":"redeemed","id":"old"},
            {"status":"available","id":"secret-handle","title":"Full reset","description":"Bonus","granted_at":"2026-11-12T22:52:48.109492Z","expires_at":"2026-12-12T22:52:48.109492Z"},
            {"status":"available","granted_at":"2026-11-26T06:25:54Z","expires_at":null}
        ]});
        let grants = codex_reset_grants(&data, 2);
        assert_eq!(grants.len(), 2);
        assert_eq!(grants[0].title.as_deref(), Some("Full reset"));
        assert_eq!(
            grants[0].expires_at.unwrap() - grants[0].granted_at.unwrap(),
            30 * 86400
        );
        assert!(grants[1].expires_at.is_none());
        assert!(
            !serde_json::to_string(&grants)
                .unwrap()
                .contains("secret-handle")
        );
        assert!(codex_reset_grants(&data, 1).is_empty());
        let old: BankedResets =
            serde_json::from_value(json!({"source":"Codex","count":2})).unwrap();
        assert!(old.grants.is_empty());
    }

    #[test]
    fn banked_resets_distinguish_inventory_from_immediate_eligibility() {
        let plan = parse_codex_plan_usage(&json!({"rate_limit_reset_credits": {"available_count":2, "applicable_available_count":0}})).unwrap();
        assert_eq!(
            (
                plan.banked_resets[0].count,
                plan.banked_resets[0].usable_now
            ),
            (2, Some(0))
        );
        assert!(plan.windows.is_empty() && plan.balances.is_empty());
        assert!(parse_codex_plan_usage(&json!({"rate_limit_reset_credits":{}})).is_none());
        let grants = json!({"eligible":true,"grants":[
            {"paused":false,"resets_left":2,"usable_now":false,"starts_at":"2025-01-01T00:00:00Z","ends_at":"2027-01-01T00:00:00Z"},
            {"paused":false,"resets_left":1,"usable_now":true},
            {"paused":true,"resets_left":4},
            {"paused":false,"resets_left":3,"ends_at":"2025-01-01T00:00:00Z"},
            {"paused":false,"resets_left":3,"starts_at":"2027-01-01T00:00:00Z"}
        ]});
        let reset = claude_banked_resets(&grants, 1_780_000_000).unwrap();
        assert_eq!((reset.count, reset.usable_now), (3, Some(1)));
        assert_eq!(reset.grants.len(), 2);
        assert_eq!(reset.grants[0].count, 2);
        assert!(reset.grants[0].granted_at.is_none());
        assert!(reset.grants[0].starts_at.is_some() && reset.grants[0].expires_at.is_some());
        assert!(claude_banked_resets(&json!({"eligible":false,"grants":[]}), 0).is_none());
        let usage = parse_plan_usage(
            &json!({"extra_usage":{"is_enabled":true,"utilization":50},"iguana_necktie":{"limit_dollars":20, "remaining_dollars":0}}),
            &credentials(None, None),
        );
        assert_eq!(usage.windows[0].percent, 50.);
        assert_eq!(usage.balances[0].remaining, 0.);
        assert!(
            claude_cloud_balance(
                &json!({"limit_dollars":10,"remaining_dollars":9,"locked_reason":"expired"}),
                0
            )
            .is_none()
        );
    }

    #[test]
    fn codex_model_scoped_limits_include_promotional_quota() {
        // Shape captured live on 2026-08-07: a Pro account with a weekly
        // account lane plus model-scoped weekly lanes.
        let body: Value = serde_json::from_str(
            r#"{
                "plan_type": "pro",
                "rate_limit": {
                    "primary_window":
                        {"used_percent": 99, "limit_window_seconds": 604800, "reset_at": 1786160310},
                    "secondary_window": null
                },
                "additional_rate_limits": [{
                    "limit_name": "GPT-5.3-Codex-Spark",
                    "rate_limit": {
                        "primary_window":
                            {"used_percent": 0, "limit_window_seconds": 604800, "reset_at": 1786720969}
                    }
                }, {
                    "limit_name": "GPT-5.3-Codex",
                    "rate_limit": {
                        "primary_window":
                            {"used_percent": 12, "limit_window_seconds": 604800, "reset_at": 1786720969}
                    }
                }]
            }"#,
        )
        .unwrap();
        let usage = parse_codex_plan_usage(&body).unwrap();
        assert_eq!(usage.plan_label.as_deref(), Some("Pro (20x)"));
        assert_eq!(
            usage
                .windows
                .iter()
                .map(|window| (window.label.as_str(), window.percent))
                .collect::<Vec<_>>(),
            [
                ("Weekly limit", 99.0),
                ("Weekly · GPT-5.3-Codex-Spark", 0.0),
                ("Weekly · GPT-5.3-Codex", 12.0)
            ]
        );
    }

    /// The verbatim 403 body opencode.ai/zen/go/v1/usage returns for a valid
    /// key on an account without the subscription. Reporting this as a
    /// rejected key sent the user to reconnect, which cannot fix an
    /// entitlement.
    #[test]
    fn usage_error_detail_reads_the_endpoints_own_sentence() {
        let body = r#"{"type":"error","error":{"type":"EntitlementError","message":"OpenCode Go subscription required."}}"#;
        assert_eq!(
            usage_error_detail(body).as_deref(),
            Some("OpenCode Go subscription required.")
        );
    }

    #[test]
    fn usage_error_detail_ignores_a_bodyless_or_shapeless_error() {
        assert_eq!(usage_error_detail(""), None);
        assert_eq!(usage_error_detail("not json"), None);
        assert_eq!(usage_error_detail(r#"{"error":{"type":"X"}}"#), None);
        assert_eq!(usage_error_detail(r#"{"error":{"message":"   "}}"#), None);
    }

    #[test]
    fn opencode_go_usage_maps_live_subscription_windows() {
        // Exact response shape captured from the live Go endpoint on
        // 2026-08-12. Percentages vary by account; the envelope and reset
        // timestamps are the contract this parser relies on.
        let body: Value = serde_json::from_str(
            r#"{
                "usage": {
                    "rolling": {
                        "status": "ok",
                        "percent": 0,
                        "resetsAt": "2026-08-12T05:52:15.153Z"
                    },
                    "weekly": {
                        "status": "ok",
                        "percent": 8,
                        "resetsAt": "2026-08-17T00:00:00.153Z"
                    },
                    "monthly": {
                        "status": "ok",
                        "percent": 36,
                        "resetsAt": "2026-09-01T13:40:30.153Z"
                    }
                }
            }"#,
        )
        .unwrap();
        let usage = parse_opencode_go_plan_usage(&body).expect("all Go windows should map");
        assert_eq!(usage.plan_label.as_deref(), Some("Go"));
        assert_eq!(
            usage
                .windows
                .iter()
                .map(|window| (window.label.as_str(), window.percent))
                .collect::<Vec<_>>(),
            [
                ("5-hour limit", 0.0),
                ("Weekly limit", 8.0),
                ("Monthly limit", 36.0),
            ]
        );
        assert!(
            usage
                .windows
                .iter()
                .all(|window| window.resets_at.is_some())
        );
        assert!(parse_opencode_go_plan_usage(&serde_json::json!({"usage": {}})).is_none());
    }

    #[test]
    fn opencode_credential_store_answers_for_the_go_integration_only() {
        let directory =
            std::env::temp_dir().join(format!("launcher-opencode-store-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let database = directory.join("opencode.db");

        // No database at all: nothing to say, so `auth.json` gets to answer.
        assert_eq!(opencode_go_api_key_from_store(&database), None);

        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch("CREATE TABLE kv (key text PRIMARY KEY, value text NOT NULL);")
            .unwrap();
        // A database from before the credential store is not authoritative.
        assert_eq!(opencode_go_api_key_from_store(&database), None);

        // The exact table OpenCode creates.
        connection
            .execute_batch(
                "CREATE TABLE credential (
                    id text PRIMARY KEY,
                    integration_id text,
                    label text NOT NULL,
                    value text NOT NULL,
                    connector_id text,
                    method_id text,
                    active integer,
                    time_created integer NOT NULL,
                    time_updated integer NOT NULL
                );",
            )
            .unwrap();
        // A store without a Go key is authoritative: no stale fallback.
        assert_eq!(opencode_go_api_key_from_store(&database), Some(None));

        let insert = |id: &str,
                      integration: &str,
                      value: &str,
                      active: Option<i64>,
                      updated: i64| {
            connection
                .execute(
                    "INSERT INTO credential (id, integration_id, label, value, active, time_created, time_updated)
                     VALUES (?1, ?2, 'API key', ?3, ?4, 0, ?5)",
                    rusqlite::params![id, integration, value, active, updated],
                )
                .unwrap();
        };
        insert(
            "crd_zen",
            "opencode",
            r#"{"type":"key","key":"zen-key"}"#,
            None,
            9,
        );
        insert(
            "crd_old",
            "opencode-go",
            r#"{"type":"key","key":"old-key"}"#,
            None,
            1,
        );
        insert(
            "crd_new",
            "opencode-go",
            r#"{"type":"key","key":" new-key "}"#,
            None,
            2,
        );
        assert_eq!(
            opencode_go_api_key_from_store(&database),
            Some(Some("new-key".to_owned())),
            "the newest key wins when none is marked active"
        );
        insert(
            "crd_active",
            "opencode-go",
            r#"{"type":"key","key":"active-key"}"#,
            Some(1),
            0,
        );
        assert_eq!(
            opencode_go_api_key_from_store(&database),
            Some(Some("active-key".to_owned()))
        );

        drop(connection);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn opencode_auth_uses_only_the_go_provider_entry() {
        let auth = serde_json::json!({
            "opencode": {"type": "api", "key": "zen-key"},
            "opencode-go": {"type": "api", "key": " go-key "}
        });
        assert_eq!(
            opencode_go_api_key_from_auth(Some(&auth)).as_deref(),
            Some("go-key")
        );
        assert_eq!(
            opencode_go_api_key_from_auth(Some(&serde_json::json!({
                "opencode": {"type": "api", "key": "zen-key"}
            }))),
            None
        );
        assert_eq!(
            opencode_go_api_key_from_auth(Some(&serde_json::json!({
                "opencode-go": {"type": "oauth", "key": "wrong-kind"}
            }))),
            None
        );
    }

    #[test]
    fn grok_billing_maps_to_a_monthly_window() {
        // Older flat shape (CodexBar's GrokBillingResponse fixture).
        let billing: Value = serde_json::from_str(
            r#"{
                "billingCycle": {
                    "billingPeriodStart": "2026-05-01T00:00:00Z",
                    "billingPeriodEnd": "2026-06-01T00:00:00Z"
                },
                "monthlyLimit": {"val": 99900},
                "usage": {"includedUsed": {"val": 49950}, "totalUsed": {"val": 49950}}
            }"#,
        )
        .unwrap();
        let usage = parse_grok_billing(&billing).expect("the monthly lane should map");
        assert_eq!(usage.windows.len(), 1);
        assert_eq!(usage.windows[0].label, "Monthly limit");
        assert_eq!(usage.windows[0].percent, 50.0);
        assert_eq!(usage.windows[0].resets_at, Some(1_780_272_000));
        // Nothing reported means signed out, not a zero-width meter.
        assert!(parse_grok_billing(&serde_json::json!({"usage": {}})).is_err());
    }

    #[test]
    fn grok_unified_billing_keeps_the_tier_without_meters() {
        // Captured live from `_x.ai/billing` on 2026-08-07: the config is
        // enveloped, the period is weekly, and no percent meter is exposed.
        let billing: Value = serde_json::from_str(
            r#"{
                "config": {
                    "currentPeriod": {
                        "type": "USAGE_PERIOD_TYPE_WEEKLY",
                        "start": "2026-08-06T15:32:05.102798+00:00",
                        "end": "2026-08-13T15:32:05.102798+00:00"
                    },
                    "onDemandCap": {"val": 0},
                    "isUnifiedBillingUser": true,
                    "billingPeriodStart": "2026-08-06T15:32:05.102798+00:00",
                    "billingPeriodEnd": "2026-08-13T15:32:05.102798+00:00"
                },
                "subscription_tier": "X Premium"
            }"#,
        )
        .unwrap();
        let usage = parse_grok_billing(&billing).expect("the tier alone still labels the plan");
        assert_eq!(usage.plan_label.as_deref(), Some("X Premium"));
        assert!(usage.windows.is_empty());

        // The same envelope with a percent produces a weekly lane.
        let mut with_percent = billing.clone();
        with_percent["config"]["creditUsagePercent"] = serde_json::json!(37.5);
        let usage = parse_grok_billing(&with_percent).unwrap();
        assert_eq!(usage.windows.len(), 1);
        assert_eq!(usage.windows[0].label, "Weekly limit");
        assert_eq!(usage.windows[0].percent, 37.5);
        assert!(usage.windows[0].resets_at.is_some());
    }

    #[test]
    fn token_counts_format_like_the_cli_meter() {
        assert_eq!(format_tokens(950), "950");
        assert_eq!(format_tokens(87_650), "87.7k");
        assert_eq!(format_tokens(999_600), "1.0M");
        assert_eq!(format_tokens(1_000_000), "1.0M");
    }

    #[test]
    fn reset_labels_stay_relative_until_a_day_out() {
        let now = 1_700_000_000;
        assert_eq!(reset_label(now + 49 * 60, now), "Resets in 49 min");
        assert_eq!(
            reset_label(now + 3 * 3600 + 120, now),
            "Resets in 3 hr 2 min"
        );
        assert_eq!(reset_label(now - 5, now), "Resets soon");
        // Beyond a day the label goes absolute in local time; the exact text
        // depends on the machine's zone, so assert only the shape.
        let far = reset_label(now + 3 * 24 * 3600, now);
        assert!(far.starts_with("Resets ") && !far.contains(" in "), "{far}");
    }
}
