//! Daemon-owned Git commit/push operations and one-shot agent commit-message
//! generation. Every entry point performs process I/O and must run on the
//! background executor; render code consumes only the returned snapshots.

use crate::command_env::{CapturedOutput, run_capture};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail, ensure};
use uuid::Uuid;

use crate::model::ProviderKind;
use crate::repo_sync::Checkout;
pub use launcher_protocol::git::{AgentInvocation, CommitSnapshot as Snapshot};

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
    let root = crate::repo_sync::root(cwd)?;
    let checkout = Checkout::open(&root)?;
    let mut snapshot = inspect_checkout(&checkout)?;
    let scope = worktree_scope(&root, cwd)?;
    let (working, paths) = crate::workspace::staging_plan(&checkout, &scope)?;
    // With no staging targets, the confirmed tree is exactly the index.
    if !paths.is_empty()
        && let Some(revision) = &mut snapshot.revision
    {
        revision.push(':');
        revision.push_str(&working);
    }
    let status = worktree_status(&checkout, &scope)?;
    snapshot.has_unstaged = status
        .lines()
        .any(|line| line.as_bytes().get(1).is_some_and(|y| *y != b' '));
    let tracked = |base: &[&str]| {
        let mut args = vec![
            "diff",
            "--numstat",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
        ];
        args.extend_from_slice(base);
        args.extend_from_slice(&["--", scope.as_str()]);
        numstat(&checkout, &args)
    };
    // A commit always consumes the entire index. Only automatic staging is
    // restricted to the workspace directory when it is below the root.
    if let Ok((mut additions, mut deletions)) = tracked(&["HEAD"]) {
        if scope != "." && snapshot.has_staged {
            let outside = scope.replacen(":(literal)", ":(exclude,literal)", 1);
            let (added, removed) = numstat(
                &checkout,
                &[
                    "diff",
                    "--cached",
                    "--numstat",
                    "--no-renames",
                    "--",
                    &outside,
                ],
            )?;
            additions += added;
            deletions += removed;
        }
        snapshot.additions = additions;
        snapshot.deletions = deletions;
    } else {
        let (added, removed) = tracked(&[])?;
        snapshot.additions += added;
        snapshot.deletions += removed;
    }
    if status.lines().any(|line| line.starts_with("?? ")) {
        snapshot.additions += crate::git_branch::untracked_line_additions(cwd);
    }
    Ok(snapshot)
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
    commit_and_push(
        &crate::repo_sync::root(cwd)?,
        message,
        include_unstaged.then_some(cwd),
        false,
        None,
    )
    .map(|_| ())
}

pub fn push(cwd: &Path) -> anyhow::Result<()> {
    push_checkout(&crate::repo_sync::root(cwd)?, None)
}

/// Review and ordinary commits share the same target and push rules.
pub(crate) fn inspect_review(cwd: &Path) -> anyhow::Result<Snapshot> {
    inspect_checkout(&Checkout::open(cwd)?)
}

fn inspect_checkout(checkout: &Checkout<'_>) -> anyhow::Result<Snapshot> {
    let target = CommitTarget::read(checkout)?;
    let revision = Some(target.revision(checkout)?);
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
    let (push_destination, can_push) =
        if let (Some(branch), Some(push)) = (&target.branch, &target.push) {
            let destination = format!("{}/{branch}", push.remote);
            let tracking = format!("refs/remotes/{destination}");
            let can_push = target.head.is_some()
                && (push.set_upstream
                    || !checkout
                        .run(&["merge-base", "--is-ancestor", "HEAD", &tracking])?
                        .status
                        .success());
            (Some(destination), can_push)
        } else {
            (None, false)
        };
    let branch = match target.branch {
        Some(branch) => branch,
        None => git_stdout(checkout, &["rev-parse", "--short", "HEAD"])?,
    };
    Ok(Snapshot {
        revision,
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

struct CommitTarget {
    branch: Option<String>,
    head: Option<String>,
    push: Option<ReviewPushTarget>,
}

impl CommitTarget {
    fn read(checkout: &Checkout<'_>) -> anyhow::Result<Self> {
        let branch = review_branch(checkout)?;
        let output = checkout.run(&["rev-parse", "--verify", "--quiet", "HEAD"])?;
        let head = match output.status.code() {
            Some(0) => Some(String::from_utf8(output.stdout)?.trim_end().to_owned()),
            Some(1) if branch.is_some() => None,
            _ => bail!("Git repository unavailable"),
        };
        // A repository without a usable remote can still be committed locally.
        let push = branch
            .as_deref()
            .and_then(|name| review_push_target(checkout, name).ok());
        Ok(Self { branch, head, push })
    }

    fn revision(&self, checkout: &Checkout<'_>) -> anyhow::Result<String> {
        let mut digest = Sha256::new();
        digest.update(checkout.root.canonicalize()?.as_os_str().as_encoded_bytes());
        for field in [&self.branch, &self.head] {
            digest.update([0]);
            digest.update(field.as_deref().unwrap_or_default().as_bytes());
        }
        digest.update([0]);
        if let Some(target) = &self.push {
            digest.update(target.remote.as_bytes());
            digest.update([0, u8::from(target.set_upstream)]);
            digest.update(target.urls_digest);
        }
        digest.update([0]);
        // Stream the entire NUL-delimited diff. A bounded command capture
        // would silently miss changes beyond the first MiB of a large index.
        let (exit, revision) = crate::repo_status::run(
            checkout.command().args([
                "diff",
                "--cached",
                "--raw",
                "-z",
                "--no-abbrev",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=none",
                "--",
            ]),
            checkout.deadline,
            move |mut input| {
                let mut chunk = [0; 8192];
                loop {
                    let n = input.read(&mut chunk)?;
                    if n == 0 {
                        return Ok(format!("{:x}", digest.finalize()));
                    }
                    digest.update(&chunk[..n]);
                }
            },
        )?;
        ensure!(exit.success(), "could not inspect staged changes");
        Ok(revision)
    }

    fn verify(&self, checkout: &Checkout<'_>, expected: Option<&str>) -> anyhow::Result<()> {
        if let Some(expected) = expected {
            ensure!(
                self.revision(checkout)?
                    == expected
                        .split_once(':')
                        .map_or(expected, |(index, _)| index),
                "Git target changed since inspection"
            );
        }
        Ok(())
    }
}

/// Only an ordinary workspace commit can request staging. Keep the checkout,
/// write permit and deadline across validation, optional add, commit and push.
pub(crate) fn commit_and_push(
    root: &Path,
    message: &str,
    add_from: Option<&Path>,
    push: bool,
    expected_revision: Option<&str>,
) -> anyhow::Result<crate::WorkspaceResult> {
    let checkout = Checkout::open(root)?;
    let _write = checkout.begin_write()?;
    let message = message.trim();
    ensure!(!message.is_empty(), "enter a commit message");
    let target = CommitTarget::read(&checkout)?;
    target.verify(&checkout, expected_revision)?;
    if let Some(cwd) = add_from {
        let scope = worktree_scope(root, cwd)?;
        let (working, paths) = crate::workspace::staging_plan(&checkout, &scope)?;
        if let Some(expected) = expected_revision {
            ensure!(
                expected
                    .split_once(':')
                    .map_or(paths.is_empty(), |(_, proof)| proof == working),
                "Git working tree changed since inspection"
            );
        }
        // Never pass a directory or an empty pathspec to git add. A new file
        // created after verification must stay outside the confirmed commit.
        if !paths.is_empty() {
            let result = checkout.capture(
                checkout.command().args(crate::repo_sync::ADD_ARGS),
                Some(paths),
            )?;
            ensure!(result.status.success(), "could not stage workspace changes");
        }
    }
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
    if push && let Err(error) = push_after_commit(&checkout, &target) {
        return Ok(crate::WorkspaceResult::CommitPushFailed {
            target_changed: error.to_string() == "Git target changed since inspection",
        });
    }
    Ok(crate::WorkspaceResult::Ack)
}

fn review_branch(checkout: &Checkout<'_>) -> anyhow::Result<Option<String>> {
    let output = checkout.run(&["branch", "--show-current"])?;
    ensure!(output.status.success(), "Git repository unavailable");
    let name = String::from_utf8(output.stdout)?.trim_end().to_owned();
    Ok((!name.is_empty()).then_some(name))
}

#[derive(PartialEq, Eq)]
struct ReviewPushTarget {
    remote: String,
    set_upstream: bool,
    urls_digest: [u8; 32],
}

fn review_push_target(checkout: &Checkout<'_>, branch: &str) -> anyhow::Result<ReviewPushTarget> {
    let branch_ref = format!("refs/heads/{branch}");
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
    // Changing the push URL under the same remote name also invalidates a
    // confirmation. Never return a credential-bearing URL in the snapshot.
    let urls = checkout.run(&["remote", "get-url", "--push", "--all", "--", remote])?;
    ensure!(
        urls.status.success(),
        "could not inspect Git push configuration"
    );
    Ok(ReviewPushTarget {
        remote: remote.to_owned(),
        set_upstream: merge.is_none() || tracking_remote.is_none(),
        urls_digest: Sha256::digest(&urls.stdout).into(),
    })
}

pub(crate) fn push_checkout(root: &Path, expected_revision: Option<&str>) -> anyhow::Result<()> {
    let checkout = Checkout::open(root)?;
    let _write = checkout.begin_write()?;
    let target = CommitTarget::read(&checkout)?;
    target.verify(&checkout, expected_revision)?;
    push_target(&checkout, &target)
}

fn push_after_commit(checkout: &Checkout<'_>, before: &CommitTarget) -> anyhow::Result<()> {
    // A post-commit hook may have switched branches or changed a remote.
    let after = CommitTarget::read(checkout)?;
    ensure!(
        before.branch == after.branch && before.push == after.push,
        "Git target changed since inspection"
    );
    push_target(checkout, &after)
}

fn push_target(checkout: &Checkout<'_>, current: &CommitTarget) -> anyhow::Result<()> {
    let branch = current
        .branch
        .as_deref()
        .context("cannot push a detached HEAD")?;
    ensure!(current.head.is_some(), "cannot push an unborn branch");
    let target = current
        .push
        .as_ref()
        .context("no Git remote is configured for this branch")?;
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
    let root = if include_unstaged {
        crate::repo_sync::root(cwd)?
    } else {
        cwd.to_owned()
    };
    let checkout = Checkout::open(&root)?;
    let staged = git_stdout(
        &checkout,
        &[
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--",
        ],
    )?;
    let (status, unstaged) = if include_unstaged {
        let scope = worktree_scope(&root, cwd)?;
        (
            worktree_status(&checkout, &scope)?,
            git_stdout(
                &checkout,
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--",
                    &scope,
                ],
            )?,
        )
    } else {
        (
            git_stdout(&checkout, &["diff", "--cached", "--name-status", "--"])?,
            String::new(),
        )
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

fn worktree_scope(root: &Path, cwd: &Path) -> anyhow::Result<String> {
    let directory = cwd.canonicalize()?;
    let relative = directory.strip_prefix(root)?;
    if relative.as_os_str().is_empty() {
        return Ok(".".into());
    }
    let path = relative.to_str().context("invalid workspace path")?;
    // Git consumes slash-separated pathspecs, including those read from stdin.
    // Backslashes are valid filename characters on Unix.
    #[cfg(windows)]
    let path = path.replace('\\', "/");
    Ok(format!(":(literal){path}"))
}

fn worktree_status(checkout: &Checkout<'_>, scope: &str) -> anyhow::Result<String> {
    // Preserve the leading space marking an unstaged-only path. With -uall
    // a trailing slash on an untracked record denotes a separate checkout.
    let status = git_stdout(
        checkout,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--",
            scope,
            crate::fs_ext::exclude_write_temps(),
        ],
    )?;
    Ok(status
        .lines()
        .filter(|line| !(line.starts_with("?? ") && (line.ends_with('/') || line.ends_with("/\""))))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn numstat(cwd: &Checkout<'_>, args: &[&str]) -> anyhow::Result<(u64, u64)> {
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

fn git_stdout(checkout: &Checkout<'_>, args: &[&str]) -> anyhow::Result<String> {
    let output = checkout.run(args)?;
    ensure!(output.status.success(), "Git command failed");
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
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

    fn git_stdout(cwd: &Path, args: &[&str]) -> anyhow::Result<String> {
        let output = crate::test_git::git_command(cwd).args(args).output()?;
        ensure!(output.status.success(), "Git command failed");
        Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
    }

    fn run_git(cwd: &Path, args: &[&str]) {
        let _ = crate::test_git::run(cwd, args);
    }

    fn repository() -> PathBuf {
        let root = std::env::temp_dir().join(format!("launcher-commit-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        crate::test_git::init_repo(&root, "main");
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
    fn staging_rejects_different_bytes_or_files_without_touching_the_index() {
        let root = repository();
        fs::write(root.join("README.md"), "one\ntwo\n").unwrap();
        let before = inspect(&root).unwrap();
        let submit =
            || commit_and_push(&root, "old", Some(&root), false, before.revision.as_deref());
        fs::write(root.join("README.md"), "one\nsix\n").unwrap();
        assert!(submit().is_err());
        fs::write(root.join("README.md"), "one\ntwo\n").unwrap();
        fs::write(root.join("unseen.txt"), "later").unwrap();
        assert!(submit().is_err());
        assert!(!inspect(&root).unwrap().has_staged);
        assert_eq!(
            git_stdout(&root, &["show", "HEAD:README.md"]).unwrap(),
            "one"
        );
        fs::remove_dir_all(root).unwrap();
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
    fn ordinary_commit_keeps_the_message_and_excludes_child_repositories_and_siblings() {
        let root = repository();
        let cwd = root.join("outer").join("sub [project]");
        let nested = cwd.join("child [1]");
        fs::create_dir_all(&nested).unwrap();
        crate::test_git::init_repo(&nested, "main");
        fs::write(nested.join("secret"), "other checkout\n").unwrap();
        fs::write(cwd.join("changed.txt"), "in scope\n").unwrap();
        fs::write(root.join("README.md"), "outside scope\n").unwrap();
        let preview = inspect(&cwd).unwrap();
        assert!(!preview.has_staged && preview.has_unstaged);
        assert_eq!((preview.additions, preview.deletions), (1, 0));
        let prompt = commit_prompt(&cwd, true).unwrap();
        assert!(prompt.contains("changed.txt"));
        assert!(!prompt.contains("README.md") && !prompt.contains("outside scope"));
        let expected_revision = preview.revision;
        assert!(expected_revision.is_some());
        let message = "A subject.\n\nA second line.";
        execute(WorkspaceOperation::Commit {
            cwd,
            message: message.to_owned(),
            include_unstaged: true,
            push: false,
            expected_revision,
        })
        .unwrap();
        assert_eq!(
            git_stdout(&root, &["log", "-1", "--pretty=%B"]).unwrap(),
            message
        );
        assert_eq!(
            git_stdout(&root, &["show", "HEAD:README.md"]).unwrap(),
            "one"
        );
        assert_eq!(
            git_stdout(&root, &["ls-files"]).unwrap(),
            "README.md\nouter/sub [project]/changed.txt"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn confirmations_reject_changed_content_even_when_counts_match_and_do_not_stage() {
        let root = repository();
        fs::write(root.join("README.md"), "first\n").unwrap();
        run_git(&root, &["add", "README.md"]);
        let preview = inspect_review(&root).unwrap();
        assert!(preview.revision.is_some());
        assert_eq!(preview.revision, inspect(&root).unwrap().revision);
        fs::write(root.join("README.md"), "second\n").unwrap();
        run_git(&root, &["add", "README.md"]);
        fs::write(root.join("README.md"), "third\n").unwrap();
        let updated = inspect_review(&root).unwrap();
        assert_eq!(preview.staged_additions, updated.staged_additions);
        assert_ne!(preview.revision, updated.revision);
        for operation in [
            WorkspaceOperation::ReviewCommit {
                cwd: root.clone(),
                repository: root.clone(),
                message: "stale".into(),
                push: false,
                expected_revision: preview.revision.clone(),
            },
            WorkspaceOperation::Commit {
                cwd: root.clone(),
                message: "stale".into(),
                include_unstaged: true,
                push: true,
                expected_revision: preview.revision,
            },
        ] {
            assert_eq!(
                execute(operation).unwrap_err().to_string(),
                "Git target changed since inspection"
            );
        }
        assert_eq!(
            git_stdout(&root, &["show", ":README.md"]).unwrap(),
            "second"
        );
        assert_eq!(
            git_stdout(&root, &["show", "HEAD:README.md"]).unwrap(),
            "one"
        );
        execute(WorkspaceOperation::ReviewCommit {
            cwd: root.clone(),
            repository: root.clone(),
            message: "confirmed".into(),
            push: false,
            expected_revision: updated.revision,
        })
        .unwrap();
        assert_eq!(
            git_stdout(&root, &["show", "HEAD:README.md"]).unwrap(),
            "second"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn push_confirmation_is_bound_to_remote_url_branch_and_head() {
        let root = repository();
        crate::test_git::init_bare_repo(&root, "other.git", None);
        run_git(&root, &["remote", "add", "origin", "./unavailable.git"]);
        let before = inspect_review(&root).unwrap();
        assert_eq!(before.push_destination.as_deref(), Some("origin/main"));
        assert_eq!(before.revision.as_ref().unwrap().len(), 64);
        run_git(
            &root,
            &["remote", "set-url", "--push", "origin", "./other.git"],
        );
        let redirected = inspect_review(&root).unwrap();
        assert_eq!(before.push_destination, redirected.push_destination);
        assert_ne!(before.revision, redirected.revision);
        for operation in [
            WorkspaceOperation::ReviewPush {
                cwd: root.clone(),
                repository: root.clone(),
                expected_revision: before.revision.clone(),
            },
            WorkspaceOperation::Push {
                cwd: root.clone(),
                expected_revision: before.revision,
            },
        ] {
            assert_eq!(
                execute(operation).unwrap_err().to_string(),
                "Git target changed since inspection"
            );
        }
        assert!(
            git_stdout(&root.join("other.git"), &["for-each-ref"])
                .unwrap()
                .is_empty()
        );
        run_git(&root, &["switch", "-c", "topic"]);
        let switched = inspect_review(&root).unwrap();
        assert_ne!(switched.revision, redirected.revision);
        run_git(&root, &["commit", "--allow-empty", "-m", "changed head"]);
        assert_eq!(
            push_checkout(&root, switched.revision.as_deref())
                .unwrap_err()
                .to_string(),
            "Git target changed since inspection",
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn review_commit_uses_only_the_selected_checkout_index_even_on_an_unborn_branch() {
        let parent = repository();
        fs::write(parent.join("README.md"), "parent\n").unwrap();
        run_git(&parent, &["add", "README.md"]);
        let child = parent.join("child");
        fs::create_dir(&child).unwrap();
        assert!(commit_and_push(&child, "must not reach parent", None, false, None).is_err());
        assert!(push_checkout(&child, None).is_err());

        crate::test_git::init_repo(&child, "main");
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
        assert!(commit_and_push(&child, "  ", None, false, None).is_err());
        let partial = execute(WorkspaceOperation::ReviewCommit {
            expected_revision: None,
            cwd: parent.clone(),
            repository: child.clone(),
            message: "Initial change\n\nMore detail.".into(),
            push: true,
        })
        .unwrap();
        assert!(matches!(
            partial,
            crate::WorkspaceResult::CommitPushFailed { .. }
        ));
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
        assert!(commit_and_push(&child, "no more staged changes", None, false, None).is_err());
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
        crate::test_git::init_bare_repo(&checkout, "publish.git", Some("main"));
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
                expected_revision: None,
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
            git_stdout(&checkout, &["rev-parse", "--abbrev-ref", "@{upstream}"]).unwrap(),
            "publish/main"
        );
        assert!(!inspect_review(&checkout).unwrap().can_push);
        fs::write(checkout.join("README.md"), "new\n").unwrap();
        run_git(&checkout, &["add", "README.md"]);
        commit_and_push(&checkout, "Update", None, false, None).unwrap();
        assert!(inspect_review(&checkout).unwrap().can_push);
        push_checkout(&checkout, None).unwrap();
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
            push_checkout(&checkout, None).unwrap_err().to_string(),
            "Git push failed"
        );
        run_git(&checkout, &["checkout", "--detach"]);
        let detached = inspect_review(&checkout).unwrap();
        assert!(!detached.can_push && detached.push_destination.is_none());
        assert!(!inspect(&checkout).unwrap().can_push);
        assert!(push_checkout(&checkout, None).is_err());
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
