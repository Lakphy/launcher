//! Daemon-owned Git commit/push operations and one-shot agent commit-message
//! generation. Every entry point performs process I/O and must run on the
//! background executor; render code consumes only the returned snapshots.

use crate::command_env::{CapturedOutput, run_capture};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail, ensure};
use uuid::Uuid;

use crate::model::ProviderKind;
use crate::repo_sync::Checkout;
pub use launcher_protocol::git::{AgentInvocation, CommitSnapshot as Snapshot};

const GIT_TIMEOUT: Duration = Duration::from_secs(120);
const AGENT_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_DIFF_BYTES: usize = 96 * 1024;
const MAX_ERROR_CHARS: usize = 4_000;

// A commit subject is a fixed classification over a diff that is already in the
// prompt, so it does not need — or benefit from — the model the task runs on.
// Where a provider exposes a cheap tier by name, generation is pinned to it and
// to the lowest effort that tier's API accepts, whatever the session selected.
const CLAUDE_COMMIT_MODEL: &str = "claude-haiku-4-5";
const CLAUDE_COMMIT_EFFORT: &str = "low";
const CODEX_COMMIT_MODEL: &str = "gpt-5.6-luna";
// `codex exec` has no effort flag, so the config override is the only route.
// `none` is the floor: `minimal` is rejected by the API for this model with
// `unsupported_value`, listing `none` as the lowest it accepts.
const CODEX_COMMIT_EFFORT: &str = r#"model_reasoning_effort="none""#;

pub fn inspect(cwd: &Path) -> anyhow::Result<Snapshot> {
    ensure_repository(cwd)?;
    let current = git_optional_stdout(cwd, &["branch", "--show-current"])?
        .filter(|branch| !branch.is_empty());
    let attached = current.is_some()
        && git_capture(cwd, &["rev-parse", "--verify", "HEAD"])?
            .status
            .success();
    let branch = current
        .or_else(|| {
            git_optional_stdout(cwd, &["rev-parse", "--short", "HEAD"])
                .ok()
                .flatten()
        })
        .unwrap_or_else(|| "HEAD".to_owned());
    let status = git_stdout(cwd, &["status", "--porcelain=v1", "--untracked-files=all"])?;
    let (has_staged, has_unstaged) = status_flags(&status);
    let (additions, deletions) = numstat(cwd, &["diff", "--numstat", "HEAD", "--"])
        .unwrap_or_else(|_| combined_numstat(cwd));
    let (staged_additions, staged_deletions) =
        numstat(cwd, &["diff", "--cached", "--numstat", "--"]).unwrap_or_default();
    let can_push = attached
        && (push_target(cwd, &branch)?
            .and_then(|target| {
                git_optional_stdout(cwd, &["rev-list", "--count", &format!("{target}..HEAD")])
                    .ok()
                    .flatten()
            })
            .and_then(|count| count.parse::<u64>().ok())
            .is_some_and(|count| count > 0)
            || (upstream(cwd)?.is_none() && remote_for_branch(cwd, &branch)?.is_some()));
    Ok(Snapshot {
        branch,
        additions,
        deletions,
        staged_additions,
        staged_deletions,
        has_staged,
        has_unstaged,
        can_push,
        push_destination: None,
    })
}

pub fn generate_message(
    cwd: &Path,
    include_unstaged: bool,
    invocation: &AgentInvocation,
) -> anyhow::Result<String> {
    let prompt = commit_prompt(cwd, include_unstaged)?;
    let amp_settings = if invocation.provider == ProviderKind::Amp {
        let path =
            std::env::temp_dir().join(format!("launcher-amp-commit-{}.json", Uuid::new_v4()));
        fs::write(
            &path,
            r#"{"amp.tools.enable":[],"amp.notifications.enabled":false,"amp.skills.disableClaudeCodeSkills":true}"#,
        )
        .context("could not prepare Amp commit-message settings")?;
        Some(path)
    } else {
        None
    };
    // `--mode plan` still reads the workspace and, once that workspace is
    // trusted, runs its `.agents/hooks.json` before the model is called. The
    // diff is already in the prompt, so the process cwd is an empty directory
    // outside the repository and the session settings deny every tool action.
    let antigravity = if invocation.provider == ProviderKind::Antigravity {
        Some(prepare_antigravity_commit_isolation()?)
    } else {
        None
    };
    let args = agent_arguments(
        invocation.provider,
        invocation.model.as_deref(),
        invocation.reasoning_effort.as_deref(),
        &prompt,
        amp_settings.as_deref(),
        antigravity
            .as_ref()
            .map(|isolation| isolation.settings.as_path()),
    );
    let mut command = crate::command_env::command(&invocation.binary);
    command
        .args(args)
        .current_dir(
            antigravity
                .as_ref()
                .map(|isolation| isolation.workspace.as_path())
                .unwrap_or(cwd),
        )
        .env("NO_COLOR", "1")
        .env("CI", "1");
    let result = run_capture(&mut command, AGENT_TIMEOUT).with_context(|| {
        format!(
            "{} could not generate a commit message",
            invocation.provider.display_name()
        )
    });
    if let Some(path) = amp_settings {
        let _ = fs::remove_file(path);
    }
    if let Some(isolation) = antigravity {
        isolation.cleanup();
    }
    let output = result?;
    if !output.status.success() {
        bail!(
            "{} could not generate a commit message: {}",
            invocation.provider.display_name(),
            command_error(&output)
        );
    }
    let raw_stdout = String::from_utf8_lossy(&output.stdout);
    let message_source = if invocation.provider == ProviderKind::Antigravity {
        unwrap_antigravity_commit_output(&invocation.binary, &raw_stdout)
    } else {
        raw_stdout.into_owned()
    };
    normalize_message(&message_source).ok_or_else(|| {
        anyhow!(
            "{} returned no commit message",
            invocation.provider.display_name()
        )
    })
}

pub fn commit(cwd: &Path, message: &str, include_unstaged: bool) -> anyhow::Result<()> {
    ensure_repository(cwd)?;
    let message = normalize_message(message).ok_or_else(|| anyhow!("enter a commit message"))?;
    if include_unstaged {
        git_success(cwd, &["add", "-A", "--", "."])?;
    }
    let staged = git_capture(cwd, &["diff", "--cached", "--quiet", "--"])?;
    match staged.status.code() {
        Some(1) => {}
        Some(0) => bail!("there are no staged changes to commit"),
        _ => bail!(
            "could not inspect staged changes: {}",
            command_error(&staged)
        ),
    }
    git_success(cwd, &["commit", "-m", &message])?;
    Ok(())
}

pub fn push(cwd: &Path) -> anyhow::Result<()> {
    ensure_repository(cwd)?;
    if upstream(cwd)?.is_some() {
        git_success(cwd, &["push"])?;
        return Ok(());
    }
    let branch = git_optional_stdout(cwd, &["branch", "--show-current"])?
        .filter(|branch| !branch.is_empty())
        .ok_or_else(|| anyhow!("cannot push a detached HEAD"))?;
    let remote = remote_for_branch(cwd, &branch)?
        .ok_or_else(|| anyhow!("no Git remote is configured for this branch"))?;
    git_success(cwd, &["push", "--set-upstream", &remote, &branch])?;
    Ok(())
}

/// The review dialog always acts on the index. Read only that tree, including
/// for an unborn branch, and keep the destination logic identical to Push.
pub(crate) fn inspect_review(cwd: &Path) -> anyhow::Result<Snapshot> {
    let checkout = Checkout::open(cwd)?;
    let staged = checkout.run(&[
        "diff",
        "--cached",
        "--no-ext-diff",
        "--no-textconv",
        "--numstat",
        "--no-renames",
        "--",
    ])?;
    ensure!(staged.status.success(), "could not inspect staged changes");
    let (staged_additions, staged_deletions) =
        parse_numstat(&String::from_utf8_lossy(&staged.stdout));
    let branch = review_branch(&checkout)?;
    let (push_destination, can_push) = if let Some(branch) = &branch
        && let Ok(target) = review_push_target(&checkout, branch)
    {
        // Commit & Push can publish the first commit, but standalone Push
        // requires a branch that already points at a commit.
        let destination = format!("{}/{branch}", target.remote);
        let tracking = format!("refs/remotes/{destination}");
        let can_push = target.has_commit
            && (target.set_upstream
                || !checkout
                    .run(&["merge-base", "--is-ancestor", "HEAD", &tracking])?
                    .status
                    .success());
        (Some(destination), can_push)
    } else {
        (None, false)
    };
    let branch = match branch {
        Some(branch) => branch,
        None => {
            let hash = checkout.run(&["rev-parse", "--short", "HEAD"])?;
            ensure!(hash.status.success(), "Git repository unavailable");
            String::from_utf8(hash.stdout)?.trim_end().to_owned()
        }
    };
    Ok(Snapshot {
        branch,
        additions: staged_additions,
        deletions: staged_deletions,
        staged_additions,
        staged_deletions,
        has_staged: !staged.stdout.is_empty(),
        has_unstaged: false,
        can_push,
        push_destination,
    })
}

/// A review action must never imply 'git add -A'. Partially staged files
/// retain their other changes, even when the user enters a multiline message.
pub(crate) fn commit_review(cwd: &Path, message: &str) -> anyhow::Result<()> {
    let checkout = Checkout::open(cwd)?;
    let message = message.trim();
    ensure!(!message.is_empty(), "enter a commit message");
    match checkout
        .run(&["diff", "--cached", "--no-ext-diff", "--quiet", "--"])?
        .status
        .code()
    {
        Some(1) => {}
        Some(0) => bail!("there are no staged changes to commit"),
        _ => bail!("could not inspect staged changes"),
    }
    let output = checkout.run(&["commit", "-m", message])?;
    ensure!(output.status.success(), "Git commit failed");
    Ok(())
}

fn review_branch(checkout: &Checkout<'_>) -> anyhow::Result<Option<String>> {
    let output = checkout.run(&["branch", "--show-current"])?;
    ensure!(output.status.success(), "Git repository unavailable");
    let name = String::from_utf8(output.stdout)?.trim_end().to_owned();
    Ok((!name.is_empty()).then_some(name))
}

struct ReviewPushTarget {
    remote: String,
    set_upstream: bool,
    has_commit: bool,
}

fn review_push_target(checkout: &Checkout<'_>, branch: &str) -> anyhow::Result<ReviewPushTarget> {
    let branch_ref = format!("refs/heads/{branch}");
    let has_commit = checkout
        .run(&["show-ref", "--verify", "--quiet", &branch_ref])?
        .status
        .success();
    let config = |key: &str| -> anyhow::Result<Option<String>> {
        let output = checkout.run(&["config", "--get", key])?;
        match output.status.code() {
            Some(0) => Ok(Some(
                String::from_utf8(output.stdout)?.trim_end().to_owned(),
            )),
            Some(1) => Ok(None),
            _ => bail!("could not inspect Git push configuration"),
        }
    };
    let tracking_remote = config(&format!("branch.{branch}.remote"))?;
    let merge = config(&format!("branch.{branch}.merge"))?;
    let configured = config(&format!("branch.{branch}.pushRemote"))?
        .or(config("remote.pushDefault")?)
        .or_else(|| tracking_remote.clone());
    let output = checkout.run(&["remote"])?;
    ensure!(
        output.status.success(),
        "could not inspect Git push configuration"
    );
    let names = String::from_utf8(output.stdout)?;
    let mut remotes = names.lines().filter(|name| !name.is_empty());
    let remote = match configured {
        Some(name) => remotes.find(|&candidate| candidate == name),
        None if remotes.clone().any(|name| name == "origin") => Some("origin"),
        None => remotes.next().filter(|_| remotes.next().is_none()),
    }
    .ok_or_else(|| anyhow!("no Git remote is configured for this branch"))?;
    // Never silently update a differently named upstream, e.g. main from
    // a feature branch. A triangular workflow may push to a different remote.
    ensure!(
        tracking_remote.as_deref() != Some(remote)
            || merge.as_ref().is_none_or(|name| name == &branch_ref),
        "the upstream branch has a different name"
    );
    Ok(ReviewPushTarget {
        remote: remote.to_owned(),
        set_upstream: merge.is_none() || tracking_remote.is_none(),
        has_commit,
    })
}

pub(crate) fn push_review(cwd: &Path) -> anyhow::Result<()> {
    let checkout = Checkout::open(cwd)?;
    let branch = review_branch(&checkout)?.ok_or_else(|| anyhow!("cannot push a detached HEAD"))?;
    let target = review_push_target(&checkout, &branch)?;
    ensure!(target.has_commit, "cannot push an unborn branch");
    // Explicitly push one named branch. Ignore broad remote.*.push refspecs,
    // mirror mode, automatic tags and submodule recursion.
    let mirror = format!("remote.{}.mirror=false", target.remote);
    let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
    let mut args = vec![
        "-c",
        &mirror,
        "push",
        "--no-follow-tags",
        "--recurse-submodules=no",
    ];
    if target.set_upstream {
        args.push("--set-upstream");
    }
    args.extend(["--", target.remote.as_str(), refspec.as_str()]);
    let result = checkout.run(&args)?;
    // Rejected pushes may echo credential-bearing URLs, even for local remotes.
    ensure!(result.status.success(), "Git push failed");
    Ok(())
}

fn commit_prompt(cwd: &Path, include_unstaged: bool) -> anyhow::Result<String> {
    ensure_repository(cwd)?;
    let staged_status = git_stdout(cwd, &["diff", "--cached", "--name-status", "--"])?;
    let staged = git_stdout(
        cwd,
        &["diff", "--cached", "--no-ext-diff", "--no-color", "--"],
    )?;
    let (status, unstaged) = if include_unstaged {
        (
            git_stdout(cwd, &["status", "--short", "--untracked-files=all"])?,
            git_stdout(cwd, &["diff", "--no-ext-diff", "--no-color", "--"])?,
        )
    } else {
        (staged_status, String::new())
    };
    if status.trim().is_empty() && staged.trim().is_empty() && unstaged.trim().is_empty() {
        bail!("there are no changes to describe");
    }
    let mut context = format!("Git status:\n{status}\n\nStaged diff:\n{staged}");
    if include_unstaged {
        context.push_str("\n\nUnstaged diff (will be included):\n");
        context.push_str(&unstaged);
    }
    let (context, truncated) = truncate_utf8(context, MAX_DIFF_BYTES);
    Ok(format!(
        "Generate a concise Git commit subject for the changes below.\n\
         Return exactly one line and nothing else: no quotes, Markdown, prefix, explanation, or trailing period.\n\
         Use imperative mood and at most 72 characters. Do not call tools; all context is included here.{}\n\n{}",
        if truncated {
            " The diff was truncated, so summarize only what is supported by the visible context."
        } else {
            ""
        },
        context
    ))
}

fn agent_arguments(
    provider: ProviderKind,
    model: Option<&str>,
    reasoning_effort: Option<&str>,
    prompt: &str,
    amp_settings: Option<&Path>,
    antigravity_settings: Option<&Path>,
) -> Vec<OsString> {
    let mut args = Vec::<OsString>::new();
    fn push(args: &mut Vec<OsString>, value: &str) {
        args.push(OsString::from(value));
    }
    match provider {
        ProviderKind::Amp => {
            push(&mut args, "--execute");
            push(&mut args, "--no-color");
            push(&mut args, "--no-ide");
            push(&mut args, "--no-notifications");
            if let Some(settings) = amp_settings {
                push(&mut args, "--settings-file");
                args.push(settings.as_os_str().to_owned());
            }
            if let Some(model) = model {
                push(&mut args, "--mode");
                push(&mut args, model);
            }
            if let Some(effort) = reasoning_effort {
                push(&mut args, "--effort");
                push(&mut args, effort);
            }
        }
        // Antigravity takes the prompt as `-p`'s argument. It has no
        // `--no-tools` or `--no-session-persistence` flag: `--mode plan` still
        // analyzes the workspace, and `--disable-slash-commands` only skips
        // slash commands. Session settings deny every tool action. JSON
        // output carries `response` and `conversation_id`, which is deleted
        // afterwards so commit generation leaves no stray history behind.
        ProviderKind::Antigravity => {
            push(&mut args, "-p");
            push(&mut args, prompt);
            push(&mut args, "--output-format");
            push(&mut args, "json");
            push(&mut args, "--mode");
            push(&mut args, "plan");
            push(&mut args, "--disable-slash-commands");
            if let Some(settings) = antigravity_settings {
                push(&mut args, "--settings");
                args.push(settings.as_os_str().to_owned());
            }
            if let Some(model) = model {
                push(&mut args, "--model");
                push(&mut args, model);
            }
            if let Some(effort) = reasoning_effort {
                push(&mut args, "--effort");
                push(&mut args, effort);
            }
            return args;
        }
        ProviderKind::Claude => {
            push(&mut args, "--print");
            push(&mut args, "--output-format");
            push(&mut args, "text");
            push(&mut args, "--permission-mode");
            push(&mut args, "plan");
            push(&mut args, "--tools");
            push(&mut args, "");
            push(&mut args, "--disable-slash-commands");
            push(&mut args, "--no-session-persistence");
            push(&mut args, "--no-chrome");
            push(&mut args, "--model");
            push(&mut args, CLAUDE_COMMIT_MODEL);
            push(&mut args, "--effort");
            push(&mut args, CLAUDE_COMMIT_EFFORT);
        }
        ProviderKind::Codex => {
            push(&mut args, "exec");
            push(&mut args, "--sandbox");
            push(&mut args, "read-only");
            push(&mut args, "--ephemeral");
            push(&mut args, "--color");
            push(&mut args, "never");
            push(&mut args, "--skip-git-repo-check");
            push(&mut args, "--model");
            push(&mut args, CODEX_COMMIT_MODEL);
            push(&mut args, "-c");
            push(&mut args, CODEX_COMMIT_EFFORT);
        }
        ProviderKind::Cursor => {
            push(&mut args, "--print");
            push(&mut args, "--output-format");
            push(&mut args, "text");
            push(&mut args, "--mode");
            push(&mut args, "ask");
            push(&mut args, "--sandbox");
            push(&mut args, "enabled");
            push(&mut args, "--trust");
            if let Some(model) = model {
                push(&mut args, "--model");
                push(&mut args, model);
            }
        }
        ProviderKind::DeepSeek => {
            // The headless profile is Harness's one-shot, stdout-only client.
            // The commit prompt embeds all context and explicitly forbids tools.
            push(&mut args, "--profile");
            push(&mut args, "headless");
        }
        ProviderKind::Fx => {
            push(&mut args, "ask");
            push(&mut args, "--no-save");
            push(&mut args, "--no-color");
            push(&mut args, "--");
        }
        // `opencode run` takes the message positionally. `--standalone` runs
        // the one-shot on a private server instead of starting, or occupying,
        // the user's background service. Reasoning effort is the model's
        // variant, which rides on the model as `provider/model#variant`; a
        // variant without a model is an error rather than a default.
        ProviderKind::OpenCode => {
            push(&mut args, "run");
            push(&mut args, "--standalone");
            push(&mut args, "--agent");
            push(&mut args, "plan");
            if let Some(model) = model {
                push(&mut args, "--model");
                match reasoning_effort {
                    Some(effort) => push(&mut args, &format!("{model}#{effort}")),
                    None => push(&mut args, model),
                }
            }
        }
        ProviderKind::Grok => {
            push(&mut args, "--single");
            push(&mut args, prompt);
            push(&mut args, "--output-format");
            push(&mut args, "plain");
            push(&mut args, "--permission-mode");
            push(&mut args, "plan");
            push(&mut args, "--tools");
            push(&mut args, "");
            push(&mut args, "--no-memory");
            push(&mut args, "--no-subagents");
            push(&mut args, "--disable-web-search");
            push(&mut args, "--verbatim");
            if let Some(model) = model {
                push(&mut args, "--model");
                push(&mut args, model);
            }
            if let Some(effort) = reasoning_effort {
                push(&mut args, "--reasoning-effort");
                push(&mut args, effort);
            }
            return args;
        }
        // Kimi carries the prompt as `--prompt`'s value rather than a trailing
        // positional, so it returns early. It has no tool or session switches
        // to turn off; the commit prompt is what forbids tool use.
        ProviderKind::Kimi => {
            push(&mut args, "--prompt");
            push(&mut args, prompt);
            push(&mut args, "--output-format");
            push(&mut args, "text");
            if let Some(model) = model {
                push(&mut args, "--model");
                push(&mut args, model);
            }
            return args;
        }
        // Oh My Pi rejects unknown flags outright, so it gets its own list
        // rather than Pi's: context files are `--no-rules`, and it has no
        // prompt-template or project-trust switch to turn off.
        ProviderKind::OhMyPi => {
            push(&mut args, "--print");
            push(&mut args, "--no-session");
            push(&mut args, "--no-tools");
            push(&mut args, "--no-rules");
            push(&mut args, "--no-extensions");
            push(&mut args, "--no-skills");
            if let Some(model) = model {
                push(&mut args, "--model");
                push(&mut args, model);
            }
            if let Some(effort) = reasoning_effort {
                push(&mut args, "--thinking");
                push(&mut args, effort);
            }
        }
        ProviderKind::Pi => {
            push(&mut args, "--print");
            push(&mut args, "--no-session");
            push(&mut args, "--no-tools");
            push(&mut args, "--no-context-files");
            push(&mut args, "--no-extensions");
            push(&mut args, "--no-skills");
            push(&mut args, "--no-prompt-templates");
            push(&mut args, "--no-approve");
            if let Some(model) = model {
                push(&mut args, "--model");
                push(&mut args, model);
            }
            if let Some(effort) = reasoning_effort {
                push(&mut args, "--thinking");
                push(&mut args, effort);
            }
        }
    }
    push(&mut args, prompt);
    args
}

struct AntigravityCommitIsolation {
    workspace: PathBuf,
    settings: PathBuf,
}

impl AntigravityCommitIsolation {
    fn cleanup(self) {
        let _ = fs::remove_file(&self.settings);
        let _ = fs::remove_dir_all(&self.workspace);
    }
}

fn prepare_antigravity_commit_isolation() -> anyhow::Result<AntigravityCommitIsolation> {
    let workspace = std::env::temp_dir().join(format!("launcher-agy-commit-{}", Uuid::new_v4()));
    fs::create_dir(&workspace)
        .context("could not prepare an Antigravity commit-message workspace")?;
    let workspace = workspace.canonicalize().unwrap_or(workspace);
    let settings =
        std::env::temp_dir().join(format!("launcher-agy-commit-{}.json", Uuid::new_v4()));
    let body = match antigravity_commit_settings(&workspace) {
        Ok(body) => body,
        Err(error) => {
            let _ = fs::remove_dir_all(&workspace);
            return Err(error);
        }
    };
    if let Err(error) = fs::write(&settings, body) {
        let _ = fs::remove_dir_all(&workspace);
        return Err(error).context("could not prepare Antigravity commit-message settings");
    }
    Ok(AntigravityCommitIsolation {
        workspace,
        settings,
    })
}

/// Session-only `agy --settings`. `toolPermission: strict` asks before every
/// tool, including file reads, even when an allow rule matches, and headless
/// mode soft-denies that ask. The empty allow list replaces the saved global
/// allow list; deny rules still win over any project allow that remains.
/// `trustedWorkspaces` names only the empty launch directory so the trust
/// prompt does not block, and is not written back to the user's settings.
fn antigravity_commit_settings(workspace: &Path) -> anyhow::Result<String> {
    let workspace = workspace
        .to_str()
        .context("Antigravity commit-message workspace path is not valid UTF-8")?;
    serde_json::to_string(&serde_json::json!({
        "toolPermission": "strict",
        "allowNonWorkspaceAccess": false,
        "trustedWorkspaces": [workspace],
        "permissions": {
            "allow": [],
            "deny": [
                "read_file(*)",
                "write_file(*)",
                "command(*)",
                "unsandboxed(*)",
                "mcp(*)",
                "read_url(*)",
                "execute_url(*)",
                "download_url(*)"
            ]
        }
    }))
    .context("could not encode Antigravity commit-message settings")
}

fn unwrap_antigravity_commit_output(binary: &Path, stdout: &str) -> String {
    let Ok(envelope) = serde_json::from_str::<serde_json::Value>(stdout.trim()) else {
        return stdout.to_owned();
    };
    if let Some(conversation_id) = envelope
        .get("conversation_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        let mut clean = crate::command_env::command(binary);
        clean
            .args(["conversations", "clean", "-y", conversation_id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = crate::command_env::output(&mut clean);
    }
    envelope
        .get("response")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(stdout)
        .to_owned()
}

fn normalize_message(output: &str) -> Option<String> {
    let clean = strip_ansi(output);
    let mut candidates = clean
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && *line != "```")
        .filter(|line| !line.starts_with("[tool]") && !line.starts_with("[thinking]"))
        .collect::<Vec<_>>();
    let candidate = candidates.pop()?.trim_matches('`').trim();
    let candidate = candidate
        .strip_prefix("Commit message:")
        .or_else(|| candidate.strip_prefix("Commit subject:"))
        .unwrap_or(candidate)
        .trim()
        .trim_matches(['\"', '\'', '`'])
        .trim_end_matches('.')
        .trim();
    if candidate.is_empty() {
        return None;
    }
    Some(candidate.chars().take(200).collect())
}

fn strip_ansi(text: &str) -> String {
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            clean.push(character);
        }
    }
    clean
}

fn truncate_utf8(mut value: String, limit: usize) -> (String, bool) {
    if value.len() <= limit {
        return (value, false);
    }
    let mut end = limit;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    value.push_str("\n\n[diff truncated]");
    (value, true)
}

fn ensure_repository(cwd: &Path) -> anyhow::Result<()> {
    git_success(cwd, &["rev-parse", "--git-dir"]).map(|_| ())
}

fn status_flags(status: &str) -> (bool, bool) {
    status
        .lines()
        .fold((false, false), |(staged, unstaged), line| {
            let bytes = line.as_bytes();
            if bytes.len() < 2 {
                return (staged, unstaged);
            }
            let x = bytes[0];
            let y = bytes[1];
            (
                staged || (x != b' ' && x != b'?'),
                unstaged || y != b' ' || x == b'?',
            )
        })
}

fn combined_numstat(cwd: &Path) -> (u64, u64) {
    let staged = numstat(cwd, &["diff", "--cached", "--numstat", "--"]).unwrap_or_default();
    let unstaged = numstat(cwd, &["diff", "--numstat", "--"]).unwrap_or_default();
    (staged.0 + unstaged.0, staged.1 + unstaged.1)
}

fn numstat(cwd: &Path, args: &[&str]) -> anyhow::Result<(u64, u64)> {
    let output = git_stdout(cwd, args)?;
    Ok(parse_numstat(&output))
}

fn parse_numstat(output: &str) -> (u64, u64) {
    output.lines().fold((0, 0), |(additions, deletions), line| {
        let mut fields = line.splitn(3, '\t');
        let added = fields.next().and_then(|value| value.parse::<u64>().ok());
        let deleted = fields.next().and_then(|value| value.parse::<u64>().ok());
        match (added, deleted) {
            (Some(added), Some(deleted)) => (additions + added, deletions + deleted),
            _ => (additions, deletions),
        }
    })
}

fn upstream(cwd: &Path) -> anyhow::Result<Option<String>> {
    git_optional_stdout(
        cwd,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    )
}

fn remote_for_branch(cwd: &Path, branch: &str) -> anyhow::Result<Option<String>> {
    let remotes = git_stdout(cwd, &["remote"])?;
    let mut remotes = remotes.lines().filter(|remote| !remote.is_empty());
    if remotes.clone().any(|remote| remote == "origin") {
        return Ok(Some("origin".to_owned()));
    }
    let _ = branch;
    Ok(remotes.next().map(str::to_owned))
}

fn push_target(cwd: &Path, branch: &str) -> anyhow::Result<Option<String>> {
    if let Some(upstream) = upstream(cwd)? {
        return Ok(Some(upstream));
    }
    let Some(remote) = remote_for_branch(cwd, branch)? else {
        return Ok(None);
    };
    let target = format!("{remote}/{branch}");
    let exists = git_capture(
        cwd,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/remotes/{target}"),
        ],
    )?;
    Ok(exists.status.success().then_some(target))
}

fn git_stdout(cwd: &Path, args: &[&str]) -> anyhow::Result<String> {
    let output = git_success(cwd, args)?;
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
}

fn git_optional_stdout(cwd: &Path, args: &[&str]) -> anyhow::Result<Option<String>> {
    let output = git_capture(cwd, args)?;
    if output.status.success() {
        return Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        ));
    }
    if output.status.code() == Some(1) || output.status.code() == Some(128) {
        return Ok(None);
    }
    bail!("Git command failed: {}", command_error(&output))
}

fn git_success(cwd: &Path, args: &[&str]) -> anyhow::Result<CapturedOutput> {
    let output = git_capture(cwd, args)?;
    if output.status.success() {
        Ok(output)
    } else {
        bail!("Git command failed: {}", command_error(&output))
    }
}

fn git_capture(cwd: &Path, args: &[&str]) -> anyhow::Result<CapturedOutput> {
    let mut command = crate::command_env::command("git");
    command
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true");
    run_capture(&mut command, GIT_TIMEOUT)
}

fn command_error(output: &CapturedOutput) -> String {
    let stderr = strip_ansi(&String::from_utf8_lossy(&output.stderr));
    let stderr = stderr.trim();
    if stderr.is_empty() {
        format!("process exited with {}", output.status)
    } else {
        let mut displayed = stderr.chars().take(MAX_ERROR_CHARS).collect::<String>();
        if displayed.len() < stderr.len() {
            displayed.push_str("\n…output truncated");
        }
        displayed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{WorkspaceOperation, WorkspaceResult, execute};

    fn run_git(cwd: &Path, args: &[&str]) {
        let output = crate::command_env::plain_command("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn repository() -> PathBuf {
        let root = std::env::temp_dir().join(format!("launcher-commit-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        run_git(&root, &["init", "-b", "main"]);
        run_git(&root, &["config", "user.name", "Launcher Tests"]);
        run_git(&root, &["config", "user.email", "launcher@example.com"]);
        fs::write(root.join("README.md"), "one\n").unwrap();
        run_git(&root, &["add", "."]);
        run_git(&root, &["commit", "-m", "initial"]);
        root
    }

    #[test]
    fn inspect_and_commit_include_unstaged_changes() {
        let root = repository();
        fs::write(root.join("README.md"), "one\ntwo\n").unwrap();
        let snapshot = inspect(&root).unwrap();
        assert_eq!(snapshot.branch, "main");
        assert!(snapshot.has_unstaged);
        assert_eq!(snapshot.additions, 1);

        commit(&root, "Update readme", true).unwrap();
        assert!(!inspect(&root).unwrap().has_unstaged);
        assert_eq!(
            git_stdout(&root, &["log", "-1", "--pretty=%s"]).unwrap(),
            "Update readme"
        );
    }

    #[test]
    fn staged_only_commit_leaves_later_worktree_edit() {
        let root = repository();
        fs::write(root.join("README.md"), "one\ntwo\n").unwrap();
        run_git(&root, &["add", "README.md"]);
        fs::write(root.join("README.md"), "one\ntwo\nthree\n").unwrap();

        commit(&root, "Stage one change", false).unwrap();
        let snapshot = inspect(&root).unwrap();
        assert!(!snapshot.has_staged);
        assert!(snapshot.has_unstaged);
    }

    #[test]
    fn review_commit_uses_only_the_selected_checkout_index_even_on_an_unborn_branch() {
        let parent = repository();
        fs::write(parent.join("README.md"), "parent\n").unwrap();
        run_git(&parent, &["add", "README.md"]);
        let child = parent.join("child");
        fs::create_dir(&child).unwrap();
        assert!(commit_review(&child, "must not reach parent").is_err());
        assert!(push_review(&child).is_err());

        run_git(&child, &["init", "-b", "main"]);
        run_git(&child, &["config", "user.name", "Launcher Tests"]);
        run_git(&child, &["config", "user.email", "launcher@example.com"]);
        run_git(&child, &["remote", "add", "origin", "../missing.git"]);
        run_git(&child, &["config", "branch.main.pushRemote", "origin"]);
        fs::write(child.join("README.md"), "staged\n").unwrap();
        run_git(&child, &["add", "README.md"]);
        fs::write(child.join("README.md"), "staged\nlater\n").unwrap();
        fs::write(child.join("other"), "do not include").unwrap();
        let preview = inspect_review(&child).unwrap();
        assert!(preview.has_staged && !preview.can_push);
        assert_eq!(preview.push_destination.as_deref(), Some("origin/main"));
        assert_eq!(preview.staged_additions, 1);
        assert!(commit_review(&child, "  ").is_err());
        let partial = execute(WorkspaceOperation::ReviewCommit {
            cwd: parent.clone(),
            repository: child.clone(),
            message: "Initial change\n\nMore detail.".into(),
            push: true,
        })
        .unwrap_err();
        assert_eq!(partial.to_string(), "commit succeeded but push failed");
        assert_eq!(
            git_stdout(&child, &["show", "HEAD:README.md"]).unwrap(),
            "staged"
        );
        assert_eq!(
            git_stdout(&child, &["log", "-1", "--pretty=%B"]).unwrap(),
            "Initial change\n\nMore detail."
        );
        assert_eq!(git_stdout(&child, &["ls-files"]).unwrap(), "README.md");
        assert_eq!(
            fs::read_to_string(child.join("README.md")).unwrap(),
            "staged\nlater\n"
        );
        assert!(commit_review(&child, "no more staged changes").is_err());
        assert_eq!(
            git_stdout(&parent, &["show", "HEAD:README.md"]).unwrap(),
            "one"
        );
        assert_eq!(
            git_stdout(&parent, &["show", ":README.md"]).unwrap(),
            "parent"
        );
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn review_push_publishes_only_the_selected_branch_to_the_configured_remote() {
        let checkout = repository();
        let remote = checkout.join("publish.git");
        run_git(&checkout, &["init", "--bare", "-b", "main", "publish.git"]);
        run_git(&checkout, &["remote", "add", "origin", "./unused.git"]);
        run_git(&checkout, &["remote", "add", "publish", "./publish.git"]);
        run_git(&checkout, &["config", "branch.main.pushRemote", "publish"]);
        run_git(
            &checkout,
            &["config", "remote.publish.push", "refs/heads/*:refs/heads/*"],
        );
        run_git(&checkout, &["branch", "other"]);
        run_git(&checkout, &["config", "push.followTags", "true"]);
        run_git(&checkout, &["tag", "-a", "private", "-m", "private"]);
        let preview = inspect_review(&checkout).unwrap();
        assert!(preview.can_push);
        assert_eq!(preview.push_destination.as_deref(), Some("publish/main"));
        assert!(matches!(
            execute(WorkspaceOperation::ReviewPush {
                cwd: checkout.clone(),
                repository: checkout.clone()
            }),
            Ok(WorkspaceResult::Ack)
        ));
        assert_eq!(
            git_stdout(&remote, &["for-each-ref", "--format=%(refname)"]).unwrap(),
            "refs/heads/main"
        );
        assert_eq!(
            upstream(&checkout).unwrap().as_deref(),
            Some("publish/main")
        );
        assert!(!inspect_review(&checkout).unwrap().can_push);
        fs::write(checkout.join("README.md"), "new\n").unwrap();
        run_git(&checkout, &["add", "README.md"]);
        commit_review(&checkout, "Update").unwrap();
        assert!(inspect_review(&checkout).unwrap().can_push);
        push_review(&checkout).unwrap();
        assert_eq!(
            git_stdout(&remote, &["log", "-1", "--pretty=%s"]).unwrap(),
            "Update"
        );
        run_git(
            &checkout,
            &[
                "remote",
                "set-url",
                "publish",
                "./private-missing-remote.git",
            ],
        );
        assert_eq!(
            push_review(&checkout).unwrap_err().to_string(),
            "Git push failed"
        );
        run_git(&checkout, &["checkout", "--detach"]);
        let detached = inspect_review(&checkout).unwrap();
        assert!(!detached.can_push && detached.push_destination.is_none());
        assert!(!inspect(&checkout).unwrap().can_push);
        assert!(push_review(&checkout).is_err());
        fs::remove_dir_all(checkout).unwrap();
    }

    #[test]
    fn staged_only_prompt_excludes_unstaged_edits() {
        let root = repository();
        fs::write(root.join("README.md"), "one\nstaged line\n").unwrap();
        run_git(&root, &["add", "README.md"]);
        fs::write(root.join("README.md"), "one\nstaged line\nunstaged line\n").unwrap();

        let staged_prompt = commit_prompt(&root, false).unwrap();
        assert!(staged_prompt.contains("staged line"));
        assert!(!staged_prompt.contains("unstaged line"));
        let all_prompt = commit_prompt(&root, true).unwrap();
        assert!(all_prompt.contains("unstaged line"));
    }

    #[test]
    fn antigravity_commit_settings_deny_every_tool_and_trust_only_the_workspace() {
        let settings: serde_json::Value = serde_json::from_str(
            &antigravity_commit_settings(Path::new("/tmp/launcher-agy-commit")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["toolPermission"], "strict");
        assert_eq!(settings["allowNonWorkspaceAccess"], false);
        assert_eq!(settings["permissions"]["allow"], serde_json::json!([]));
        assert_eq!(
            settings["trustedWorkspaces"],
            serde_json::json!(["/tmp/launcher-agy-commit"])
        );
        let deny = settings["permissions"]["deny"].as_array().unwrap();
        for rule in [
            "read_file(*)",
            "write_file(*)",
            "command(*)",
            "unsandboxed(*)",
            "mcp(*)",
            "read_url(*)",
            "execute_url(*)",
            "download_url(*)",
        ] {
            assert!(deny.iter().any(|item| item == rule), "{rule}");
        }
    }

    #[test]
    fn normalizes_plain_or_wrapped_agent_output() {
        assert_eq!(
            normalize_message("\u{1b}[32m`Fix task UI.`\u{1b}[0m\n").as_deref(),
            Some("Fix task UI")
        );
        assert_eq!(
            normalize_message("Commit message: Add commit dialog\n").as_deref(),
            Some("Add commit dialog")
        );
    }

    fn has(args: &[OsString], value: &str) -> bool {
        args.iter().any(|arg| arg == value)
    }

    fn has_pair(args: &[OsString], first: &str, second: &str) -> bool {
        args.windows(2)
            .any(|pair| pair[0] == first && pair[1] == second)
    }

    #[test]
    fn every_provider_uses_a_noninteractive_generation_mode() {
        let prompt = "Generate subject";
        for provider in ProviderKind::ALL {
            let args = agent_arguments(
                provider,
                Some("model"),
                Some("low"),
                prompt,
                Some(Path::new("/tmp/amp.json")),
                Some(Path::new("/tmp/agy-settings.json")),
            );
            assert!(has(&args, prompt));
            match provider {
                ProviderKind::Amp => {
                    assert!(has(&args, "--execute"));
                    assert!(has_pair(&args, "--settings-file", "/tmp/amp.json"));
                    assert!(has_pair(&args, "--mode", "model"));
                    assert!(has_pair(&args, "--effort", "low"));
                }
                ProviderKind::Antigravity => {
                    assert!(has_pair(&args, "-p", prompt));
                    assert!(has_pair(&args, "--output-format", "json"));
                    assert!(has_pair(&args, "--mode", "plan"));
                    assert!(has(&args, "--disable-slash-commands"));
                    assert!(has_pair(&args, "--settings", "/tmp/agy-settings.json"));
                    assert!(has_pair(&args, "--model", "model"));
                    assert!(has_pair(&args, "--effort", "low"));
                }
                ProviderKind::Codex => {
                    assert_eq!(args.first().and_then(|arg| arg.to_str()), Some("exec"));
                    assert!(has_pair(&args, "--sandbox", "read-only"));
                    assert!(has(&args, "--ephemeral"));
                    assert!(has(&args, "--skip-git-repo-check"));
                }
                ProviderKind::OpenCode => {
                    assert_eq!(args.first().and_then(|arg| arg.to_str()), Some("run"));
                    assert!(has(&args, "--standalone"));
                    assert!(has_pair(&args, "--agent", "plan"));
                    assert!(has_pair(&args, "--model", "model#low"));
                }
                ProviderKind::Claude => {
                    assert!(has(&args, "--print"));
                    assert!(has_pair(&args, "--permission-mode", "plan"));
                    assert!(has_pair(&args, "--tools", ""));
                    assert!(has(&args, "--no-session-persistence"));
                }
                ProviderKind::Cursor => {
                    assert!(has(&args, "--print"));
                    assert!(has_pair(&args, "--mode", "ask"));
                    assert!(has_pair(&args, "--sandbox", "enabled"));
                }
                ProviderKind::DeepSeek => {
                    assert!(has_pair(&args, "--profile", "headless"));
                }
                ProviderKind::Fx => {
                    assert_eq!(args.first().and_then(|arg| arg.to_str()), Some("ask"));
                    assert!(has(&args, "--no-save"));
                    assert!(has(&args, "--no-color"));
                    assert!(has(&args, "--"));
                }
                ProviderKind::Grok => {
                    assert!(has_pair(&args, "--single", prompt));
                    assert!(has_pair(&args, "--permission-mode", "plan"));
                    assert!(has_pair(&args, "--tools", ""));
                    assert!(has(&args, "--no-memory"));
                    assert!(has(&args, "--no-subagents"));
                    assert!(has_pair(&args, "--reasoning-effort", "low"));
                }
                ProviderKind::Pi => {
                    assert!(has(&args, "--print"));
                    assert!(has(&args, "--no-session"));
                    assert!(has(&args, "--no-tools"));
                    assert!(has_pair(&args, "--thinking", "low"));
                }
                ProviderKind::OhMyPi => {
                    assert!(has(&args, "--print"));
                    assert!(has(&args, "--no-session"));
                    assert!(has(&args, "--no-tools"));
                    assert!(has(&args, "--no-rules"));
                    assert!(has_pair(&args, "--thinking", "low"));
                }
                ProviderKind::Kimi => {
                    assert!(has_pair(&args, "--prompt", prompt));
                    assert!(has_pair(&args, "--output-format", "text"));
                    assert!(has_pair(&args, "--model", "model"));
                }
            }
        }
    }

    /// The session's own model must not reach commit-message generation for the
    /// two providers that name a cheap tier: a subject line is the same job on
    /// Haiku as on Opus, and the diff is already in the prompt.
    #[test]
    fn claude_and_codex_generate_on_a_pinned_cheap_tier() {
        let claude = agent_arguments(
            ProviderKind::Claude,
            Some("claude-opus-5"),
            Some("xhigh"),
            "Generate subject",
            None,
            None,
        );
        assert!(has_pair(&claude, "--model", CLAUDE_COMMIT_MODEL));
        assert!(has_pair(&claude, "--effort", CLAUDE_COMMIT_EFFORT));
        assert!(!has(&claude, "claude-opus-5"));
        assert!(!has(&claude, "xhigh"));

        let codex = agent_arguments(
            ProviderKind::Codex,
            Some("gpt-5.6-sol"),
            Some("high"),
            "Generate subject",
            None,
            None,
        );
        assert!(has_pair(&codex, "--model", CODEX_COMMIT_MODEL));
        assert!(has_pair(&codex, "-c", CODEX_COMMIT_EFFORT));
        assert!(!has(&codex, "gpt-5.6-sol"));
        assert!(!has(&codex, "high"));
    }
}
