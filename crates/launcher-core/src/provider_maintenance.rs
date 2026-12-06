//! Explicit user actions against the configured agent installation.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context as _, bail};

use crate::command_env::{command, run_capture};
use crate::model::ProviderKind;

pub(crate) fn update_client(provider: ProviderKind, binary: &Path) -> anyhow::Result<()> {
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
            return run(&mut update, Duration::from_secs(95));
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
    run(command(binary).args(args), Duration::from_secs(95))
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
        run(command(binary).args(args), Duration::from_secs(30))?;
    }
    Ok(())
}

fn run(command: &mut Command, timeout: Duration) -> anyhow::Result<()> {
    // Keep package managers and agent configuration discovery outside the
    // selected project, even when Launcher was started from its checkout.
    if let Some(home) = dirs::home_dir() {
        command.current_dir(home);
    }
    let output = run_capture(command, timeout)?;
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
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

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
