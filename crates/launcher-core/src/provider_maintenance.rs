//! Explicit user actions against the configured agent installation.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use launcher_protocol::{ProviderUpdateFailure, ProviderUpdateStage, ResponsePayload};
use parking_lot::Mutex;
use uuid::Uuid;

use anyhow::{Context as _, bail};

use crate::command_env::{command, run_capture};
use crate::model::ProviderKind;

pub(crate) const UPDATE_TIMEOUT: Duration = Duration::from_secs(95);

#[derive(Default)]
pub(crate) struct Updates(Mutex<HashMap<ProviderKind, ActiveUpdate>>);

struct ActiveUpdate {
    request: Uuid,
    cancel: Arc<AtomicBool>,
}

pub(crate) struct Update<'a> {
    registry: &'a Updates,
    provider: ProviderKind,
    request: Uuid,
    cancel: Arc<AtomicBool>,
}

impl Drop for Update<'_> {
    fn drop(&mut self) {
        self.registry.0.lock().remove(&self.provider);
    }
}

impl Updates {
    pub fn len(&self) -> usize {
        self.0.lock().len()
    }

    pub fn begin(&self, provider: ProviderKind, request: Uuid) -> anyhow::Result<Update<'_>> {
        let mut active = self.0.lock();
        if active.contains_key(&provider) {
            bail!("{} is already updating", provider.display_name());
        }
        let cancel = Arc::new(AtomicBool::new(false));
        active.insert(
            provider,
            ActiveUpdate {
                request,
                cancel: cancel.clone(),
            },
        );
        Ok(Update {
            registry: self,
            provider,
            request,
            cancel,
        })
    }

    // A delayed cancel must never interrupt a newer installation.
    pub fn cancel(&self, provider: ProviderKind, request: Uuid) {
        if let Some(active) = self.0.lock().get(&provider)
            && !request.is_nil()
            && active.request == request
        {
            active.cancel.store(true, Ordering::Release);
        }
    }
}

impl Update<'_> {
    pub fn run(
        &self,
        mut probe: crate::model::ProviderProbe,
        timeout: Duration,
        progress: impl Fn(ProviderUpdateStage),
    ) -> anyhow::Result<ResponsePayload> {
        let provider = self.provider;
        let binary = probe
            .path
            .as_deref()
            .context("Agent client is no longer installed")?;
        let (mut installer, stage) = update_command(provider, binary)?;
        let mut event = launcher_diagnostics::Event::new("provider.update_finished");
        event.provider = Some(provider.id());
        event.request = Some(self.request);
        event.operation = Some(match stage {
            ProviderUpdateStage::InstallingNpm => "npm_install",
            _ => "client_update",
        });
        progress(stage);
        let started = Instant::now();
        let result = run(&mut installer, timeout, Some(&self.cancel));
        event.stage_ms = Some(started.elapsed().as_millis() as u64);

        // Installers can replace the binary before a post-install step hangs.
        // Verify the selected path even on failure. Never probe a different
        // installation that happened to become first on PATH during the update.
        progress(ProviderUpdateStage::Verifying);
        if !binary.is_file() {
            probe.path = None;
            probe.installed = false;
        }
        let version = probe
            .path
            .as_deref()
            .and_then(crate::model::probe_provider_version);
        event.elapsed_ms = Some(started.elapsed().as_millis() as u64);
        event.source = Some(if !probe.installed {
            "missing"
        } else if version.is_some() {
            "verified"
        } else {
            "unknown_version"
        });
        event.set_cli_version(version.as_deref());
        let result = result.and_then(|()| {
            anyhow::ensure!(
                probe.installed,
                "Agent client is no longer installed at the selected path"
            );
            Ok(())
        });
        let payload = match result {
            Ok(()) => ResponsePayload::ProviderProbe { probe, version },
            Err(error) => {
                let failure = match error.downcast_ref::<std::io::Error>().map(|err| err.kind()) {
                    Some(std::io::ErrorKind::TimedOut) => {
                        event.cause = Some("timeout");
                        ProviderUpdateFailure::TimedOut
                    }
                    Some(std::io::ErrorKind::Interrupted)
                        if self.cancel.load(Ordering::Acquire) =>
                    {
                        event.cause = Some("cancelled");
                        ProviderUpdateFailure::Cancelled
                    }
                    _ => {
                        event.cause = Some("installer_failed");
                        ProviderUpdateFailure::Failed {
                            message: error.to_string(),
                        }
                    }
                };
                ResponsePayload::ProviderUpdateFailed {
                    probe,
                    version,
                    failure,
                }
            }
        };
        match event.cause {
            None | Some("cancelled") => event.emit(),
            Some(_) => event.error(),
        }
        Ok(payload)
    }
}

fn update_command(
    provider: ProviderKind,
    binary: &Path,
) -> anyhow::Result<(Command, ProviderUpdateStage)> {
    // A machine may have several global npm prefixes (nvm, fnm, system
    // Node). Resolving npm from PATH alone can update a different copy.
    let packages: &[&str] = match provider {
        ProviderKind::Codex => &["@openai/codex"],
        ProviderKind::Claude => &["@anthropic-ai/claude-code"],
        ProviderKind::DeepSeek => &["@deepseek-ai/dsh"],
        ProviderKind::Pi => &[
            "@earendil-works/pi-coding-agent",
            "@mariozechner/pi-coding-agent",
        ],
        _ => &[],
    };
    for package in packages {
        if let Some(prefix) = npm_install_prefix(binary, package) {
            #[cfg(unix)]
            let local_npm = prefix.join("bin/npm");
            #[cfg(windows)]
            let local_npm = prefix.join("npm.cmd");
            let npm = if local_npm.is_file() {
                local_npm
            } else {
                crate::command_env::find_executable("npm").context("npm was not found")?
            };
            let mut update = command(npm);
            update
                .args(["install", "--global", "--prefix"])
                .arg(prefix)
                .arg(format!("{package}@latest"));
            return Ok((update, ProviderUpdateStage::InstallingNpm));
        }
    }
    let args: &[&str] = match provider {
        ProviderKind::Amp
        | ProviderKind::Antigravity
        | ProviderKind::Claude
        | ProviderKind::Codex
        | ProviderKind::Cursor
        | ProviderKind::Grok
        | ProviderKind::OhMyPi => &["update"],
        ProviderKind::Pi => &["update", "--self"],
        ProviderKind::Kimi => &["upgrade", "--yes"],
        ProviderKind::Fx | ProviderKind::OpenCode => &["upgrade"],
        ProviderKind::DeepSeek => {
            bail!("Update this DeepSeek Harness installation with its original package manager")
        }
    };
    let mut update = command(binary);
    update.args(args);
    Ok((update, ProviderUpdateStage::Installing))
}

#[cfg(unix)]
fn npm_install_prefix(binary: &Path, package: &str) -> Option<PathBuf> {
    let resolved = binary.canonicalize().ok()?;
    let suffix = Path::new("lib/node_modules").join(package);
    let root = resolved.ancestors().find(|dir| dir.ends_with(&suffix))?;
    // Strip the verified suffix, including both parts of a scoped name.
    root.ancestors()
        .nth(suffix.components().count())
        .map(Path::to_owned)
}

#[cfg(windows)]
fn npm_install_prefix(binary: &Path, package: &str) -> Option<PathBuf> {
    // npm's Windows .cmd shim lives beside node_modules.
    let prefix = binary.parent()?;
    (binary.extension()?.eq_ignore_ascii_case("cmd")
        && prefix
            .join("node_modules")
            .join(package)
            .join("package.json")
            .is_file())
    .then(|| prefix.to_owned())
}

pub(crate) fn refresh_catalog_source(provider: ProviderKind, binary: &Path) -> anyhow::Result<()> {
    // These CLIs distinguish refreshing their own catalog from listing it.
    // Older clients may only support listing through their normal protocol.
    let (help_args, capability, args): (&[&str], &str, &[&str]) = match provider {
        ProviderKind::Codex => (
            &["debug", "models", "--help"],
            "--bundled",
            &["debug", "models"],
        ),
        ProviderKind::Pi => (&["update", "--help"], "--models", &["update", "--models"]),
        _ => return Ok(()),
    };
    let help = run_capture(command(binary).args(help_args), Duration::from_secs(5))?;
    if help.status.success() && String::from_utf8_lossy(&help.stdout).contains(capability) {
        run(command(binary).args(args), Duration::from_secs(30), None)?;
    }
    Ok(())
}

fn run(
    command: &mut Command,
    timeout: Duration,
    cancelled: Option<&AtomicBool>,
) -> anyhow::Result<()> {
    // Keep package managers and agent configuration discovery outside the
    // selected project, even when Launcher was started from its checkout.
    if let Some(home) = dirs::home_dir() {
        command.current_dir(home);
    }
    let output = crate::command_env::run_capture_cancellable(command, timeout, None, cancelled)?;
    if !output.status.success() {
        let detail = [&output.stderr, &output.stdout]
            .into_iter()
            .map(|bytes| String::from_utf8_lossy(bytes))
            .find_map(|text| {
                text.lines()
                    .rev()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(|line| line.chars().take(300).collect::<String>())
            })
            .unwrap_or_default();
        bail!("{} {detail}", output.status);
    }
    Ok(())
}

#[cfg(all(test, unix))]
pub(crate) fn link_update_fixture(binary: &Path) {
    // A parallel fork on Linux can inherit a freshly written script's writer,
    // making exec fail with ETXTBSY. Only the test's state files are writable.
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/driver/fixtures/pi_update.sh");
    std::os::unix::fs::symlink(fixture, binary).unwrap();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn update_client(provider: ProviderKind, binary: &Path) -> anyhow::Result<()> {
        let (mut installer, _) = update_command(provider, binary)?;
        run(&mut installer, UPDATE_TIMEOUT, None)
    }

    #[test]
    fn timeout_covers_inherited_pipes_rechecks_the_binary_and_allows_a_safe_retry() {
        use ProviderUpdateStage::*;
        let root = std::env::temp_dir().join(format!("launcher-update-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let binary = root.join("fake pi");
        link_update_fixture(&binary);
        let provider = ProviderKind::Pi;
        let probe = crate::model::provider_probe(provider, binary.to_str());
        let updates = Updates::default();
        let request = Uuid::new_v4();
        let stages = Mutex::new(Vec::new());
        let start = Instant::now();
        let result = updates
            .begin(provider, request)
            .unwrap()
            .run(probe.clone(), Duration::from_millis(500), |stage| {
                stages.lock().push(stage);
                // No second installation during verification either.
                assert!(updates.begin(provider, Uuid::new_v4()).is_err());
            })
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(*stages.lock(), [Installing, Verifying]);
        assert!(matches!(result, ResponsePayload::ProviderUpdateFailed {
            failure: ProviderUpdateFailure::TimedOut, version: Some(v), ..
        } if v == "2.0.0"));
        assert_eq!(updates.len(), 0);
        let retry = updates
            .begin(provider, Uuid::new_v4())
            .unwrap()
            .run(probe, Duration::from_secs(5), |_| {
                updates.cancel(provider, request)
            })
            .unwrap();
        assert!(
            matches!(retry, ResponsePayload::ProviderProbe { version: Some(v), .. } if v == "3.0.0")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn updates_only_the_npm_prefix_owning_the_selected_symlink() {
        use std::os::unix::fs::symlink;
        let prefix = std::env::temp_dir().join(format!("node prefix {}", uuid::Uuid::new_v4()));
        let bin = prefix.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let package = prefix.join("lib/node_modules/@openai/codex");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("codex.js"), "").unwrap();
        let binary = bin.join("codex");
        symlink(package.join("codex.js"), &binary).unwrap();
        let npm = bin.join("npm");
        std::fs::write(&npm, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\n").unwrap();
        std::fs::set_permissions(&npm, std::fs::Permissions::from_mode(0o700)).unwrap();
        update_client(ProviderKind::Codex, &binary).unwrap();
        let args = std::fs::read_to_string(bin.join("npm.args")).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [
                "install",
                "--global",
                "--prefix",
                prefix.canonicalize().unwrap().to_str().unwrap(),
                "@openai/codex@latest"
            ]
        );
        std::fs::remove_dir_all(prefix).unwrap();
    }

    #[test]
    fn explicit_actions_use_the_selected_client_and_propagate_failures() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let binary = dir.join("pi with spaces");
        std::fs::write(
            &binary,
            r#"#!/bin/sh
case "$*" in
  'update --help') echo 'Usage: pi update --self | --models' ;;
  'update --self') echo 'pi 2.0.0' > "$0.version" ;;
  '--version') cat "$0.version" ;;
  'update --models') echo refreshed > "$0.catalog" ;;
  *) echo "unexpected arguments" >&2; exit 17 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        update_client(ProviderKind::Pi, &binary).unwrap();
        assert_eq!(
            crate::model::probe_provider_version(&binary).as_deref(),
            Some("2.0.0")
        );
        refresh_catalog_source(ProviderKind::Pi, &binary).unwrap();
        assert_eq!(
            std::fs::read_to_string(binary.with_extension("catalog"))
                .unwrap()
                .trim(),
            "refreshed"
        );
        assert!(
            update_client(ProviderKind::Fx, &binary)
                .unwrap_err()
                .to_string()
                .contains("unexpected arguments")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
