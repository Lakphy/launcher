//! User-level registration only. Instance data and releases belong to the
//! bootstrapper. A stopped service stays registered for the next login.
use anyhow::Result;
use serde_json::Value;
use std::path::Path;

#[cfg(any(target_os = "linux", target_os = "macos", all(test, unix)))]
use anyhow::{Context, ensure};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    process::{Command, Stdio},
};

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn control(_action: &str, _name: &str, _root: &Path) -> Result<Value> {
    anyhow::bail!("user services require Linux systemd or macOS launchd")
}

#[cfg(any(target_os = "linux", target_os = "macos", all(test, unix)))]
fn text(path: &Path) -> Result<&str> {
    let value = path.to_str().context("service paths must be UTF-8")?;
    ensure!(
        path.is_absolute() && !value.contains(char::is_control),
        "expected an absolute service path without control characters"
    );
    Ok(value)
}

// A service outlives the shell and the npm installation. Never capture the
// installer PATH, which can contain temporary node_modules/.bin directories.
#[cfg(any(target_os = "linux", target_os = "macos", all(test, unix)))]
fn search_path(home: &Path) -> Result<String> {
    let home = text(home)?;
    ensure!(
        !home.contains(':'),
        "cannot add this home directory to PATH"
    );
    Ok(format!(
        "{home}/.local/bin:{home}/.cargo/bin:{home}/.bun/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
    ))
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn systemd_unit(name: &str, program: &Path, home: &Path, data_home: &Path) -> Result<String> {
    let program = text(program)?;
    // systemd 249 rejects quotes and backslashes in the executable name,
    // including escaped ones. The ':' prefix disables $VAR expansion in argv.
    ensure!(
        !program.contains(['"', '\'', '\\']),
        "unsupported systemd executable path"
    );
    let escape = |s: &str| {
        s.replace('%', "%%")
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    };
    let program = escape(program);
    let path = escape(&search_path(home)?);
    let data = escape(text(data_home)?);
    Ok(format!(
        r#"[Unit]
Description=Launcher daemon ({name})

[Service]
Type=exec
Environment="PATH={path}"
Environment="XDG_DATA_HOME={data}"
ExecStart=":{program}" service run --instance "{name}"
Restart=on-failure
RestartSec=5
KillMode=mixed
UMask=0077

[Install]
WantedBy=default.target
"#
    ))
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn launch_agent(label: &str, name: &str, program: &Path, home: &Path) -> Result<String> {
    let xml = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let program = xml(text(program)?);
    let path = xml(&search_path(home)?);
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{program}</string>
    <string>service</string><string>run</string>
    <string>--instance</string><string>{name}</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict><key>PATH</key><string>{path}</string></dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>5</integer>
</dict>
</plist>
"#
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn manager(args: &[&str]) -> Result<()> {
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut command = Command::new("/usr/bin/systemctl");
        command.args(["--user", "--no-pager"]);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = Command::new("/bin/launchctl");
    let output = command
        .args(args)
        .stdout(Stdio::null())
        .output()
        .context("could not execute the user service manager")?;
    ensure!(
        output.status.success(),
        "service manager {} failed ({}): {}",
        args[0],
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

#[cfg(target_os = "macos")]
fn launch_agent_loaded(target: &str) -> Result<bool> {
    let status = Command::new("/bin/launchctl")
        .args(["print", target])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    match status.code() {
        Some(0) => Ok(true),
        // launchctl print returns 113 for an unknown service in a valid
        // domain. A permission or lookup error must never permit uninstall.
        Some(113) => Ok(false),
        _ => anyhow::bail!("could not query launchd registration ({status})"),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn registration(action: &str, file: &Path, expected: &str) -> Result<()> {
    // Never overwrite or unlink a hand-written unit, redirected file, or
    // registration for a different installation using the same instance name.
    match fs::symlink_metadata(file) {
        Ok(meta) => {
            ensure!(
                meta.is_file()
                    && meta.len() == expected.len() as u64
                    && fs::read_to_string(file)? == expected,
                "unexpected service registration at {}",
                file.display()
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && action == "install" => {
            fs::create_dir_all(file.parent().context("missing service directory")?)?;
            let mut output = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(file)?;
            if let Err(err) = output
                .write_all(expected.as_bytes())
                .and_then(|()| output.sync_all())
            {
                let _ = fs::remove_file(file);
                return Err(err.into());
            }
        }
        Err(err) => return Err(err).context("no readable registration, run service install first"),
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn control(action: &str, name: &str, root: &Path) -> Result<Value> {
    ensure!(
        matches!(action, "install" | "start" | "stop" | "uninstall"),
        "unknown service action"
    );
    ensure!(
        (1..=64).contains(&name.len())
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "invalid service instance name"
    );
    let home = dirs::home_dir().context("no home directory")?;
    let program = root.join("launcher-bootstrap");
    if matches!(action, "install" | "start") {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::symlink_metadata(&program).context("missing launcher-bootstrap")?;
        ensure!(
            meta.is_file() && meta.permissions().mode() & 0o111 != 0,
            "invalid launcher-bootstrap"
        );
    }
    // SAFETY: geteuid takes no arguments and has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let label = format!("dev.lakphy.launcher.daemon.{name}");

    #[cfg(target_os = "linux")]
    let (kind, file, linger) = {
        manager(&["show", "--property=Version", "--value"]).with_context(|| format!(
            "systemd user session unavailable. Try service run --instance {name} in the foreground without autostart"
        ))?;
        let unit = format!("{label}.service");
        let file = dirs::config_dir()
            .context("no configuration directory")?
            .join("systemd/user")
            .join(&unit);
        let data = dirs::data_local_dir().context("no data directory")?;
        registration(action, &file, &systemd_unit(name, &program, &home, &data)?)?;
        match action {
            "install" => {
                manager(&["daemon-reload"])?;
                manager(&["enable", text(&file)?])?;
            }
            "start" | "stop" => manager(&[action, &unit])?,
            "uninstall" => {
                manager(&["disable", "--now", &unit])?;
                fs::remove_file(&file)?;
                manager(&["daemon-reload"])?;
            }
            _ => unreachable!(),
        }
        // Query only. Enabling linger affects every user service on the host.
        let linger = Command::new("/usr/bin/loginctl")
            .args([
                "show-user",
                &uid.to_string(),
                "--property=Linger",
                "--value",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| match o.stdout.trim_ascii() {
                b"yes" => Some(true),
                b"no" => Some(false),
                _ => None,
            });
        ("systemd-user", file, linger)
    };

    #[cfg(target_os = "macos")]
    let (kind, file, linger) = {
        let domain = format!("gui/{uid}");
        let target = format!("{domain}/{label}");
        manager(&["print", &domain]).with_context(|| format!(
            "launchd requires a GUI login. Try service run --instance {name} in the foreground without autostart"
        ))?;
        let file = home
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"));
        registration(action, &file, &launch_agent(&label, name, &program, &home)?)?;
        match action {
            "install" => manager(&["enable", &target])?,
            "start" => {
                if launch_agent_loaded(&target)? {
                    manager(&["kickstart", &target])?;
                } else {
                    manager(&["bootstrap", &domain, text(&file)?])?;
                }
            }
            "stop" | "uninstall" => {
                if launch_agent_loaded(&target)? {
                    manager(&["bootout", &target])?;
                }
                if action == "uninstall" {
                    fs::remove_file(&file)?;
                }
            }
            _ => unreachable!(),
        }
        ("launchd", file, Some(false))
    };

    let (autostart, hint) = if action == "uninstall" {
        (
            "disabled",
            "Registration removed. Instance data was preserved.",
        )
    } else {
        match linger {
            Some(true) => (
                "boot",
                "User lingering is enabled. Starts at boot and can run after logout.",
            ),
            Some(false) if kind == "launchd" => (
                "login",
                "Starts at GUI login and stops on logout. No unattended startup after reboot.",
            ),
            Some(false) => (
                "login",
                "User lingering is disabled. Starts at login and may stop after logout. No unattended startup after reboot.",
            ),
            None => (
                "unknown",
                "Could not verify user lingering. Unattended startup and logout behavior are unknown.",
            ),
        }
    };
    Ok(serde_json::json!({
        "schema": 1, "instance": name, "action": action, "serviceManager": kind,
        "registrationPath": file, "autostart": autostart, "hint": hint,
        "survivesLogout": if action == "uninstall" { Some(false) } else { linger },
        "dataPreserved": true,
    }))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn unit_preserves_literal_paths_and_instance() -> Result<()> {
        let unit = systemd_unit(
            "dev_1",
            Path::new("/a %u/$HOME/launcher-bootstrap"),
            Path::new("/home/My User"),
            Path::new("/data 10%"),
        )?;
        assert!(unit.contains(
            r#"ExecStart=":/a %%u/$HOME/launcher-bootstrap" service run --instance "dev_1""#
        ));
        assert!(unit.contains(r#"Environment="XDG_DATA_HOME=/data 10%%""#));
        assert!(unit.contains(r#"Environment="PATH=/home/My User/.local/bin:"#));
        assert!(unit.contains("WantedBy=default.target"));
        assert!(!unit.contains("node_modules"));
        Ok(())
    }

    #[test]
    fn plist_has_separate_arguments_and_escaped_xml() -> Result<()> {
        let plist = launch_agent(
            "test.home",
            "home",
            Path::new("/A & <B>/launcher-bootstrap"),
            Path::new("/Users/A & B"),
        )?;
        assert!(plist.contains("<string>/A &amp; &lt;B&gt;/launcher-bootstrap</string>"));
        assert!(plist.contains("<string>--instance</string><string>home</string>"));
        assert!(plist.contains("<string>/Users/A &amp; B/.local/bin:"));
        assert!(plist.contains("<key>RunAtLoad</key><true/>"));
        Ok(())
    }

    #[test]
    fn unsupported_paths_fail_before_registration() {
        let home = Path::new("/home/test");
        for path in ["relative", "/home/bad\n[Install]", "/bad\0"] {
            assert!(systemd_unit("a", Path::new(path), home, home).is_err());
            assert!(launch_agent("test.a", "a", Path::new(path), home).is_err());
        }
        assert!(systemd_unit("a", Path::new("/bad\"path"), home, home).is_err());
    }
}
