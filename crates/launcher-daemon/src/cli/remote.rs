//! Profile files only reference credentials. Never accept a token in argv.
pub(super) mod operations;
use launcher_manager::read_private;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use launcher_client::{DAEMON_TOKEN_ENV, DaemonClient, ProbeError, management};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Profile {
    address: String,
    instance_id: Option<Uuid>,
    token_file: Option<PathBuf>,
}

fn profile_path(name: &str) -> Result<PathBuf> {
    ensure!(
        (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "remote name must contain only letters, digits, '-' or '_'"
    );
    Ok(dirs::home_dir()
        .context("no home directory")?
        .join(".launcher/remotes")
        .join(format!("{name}.json")))
}

fn file_token(path: &Path) -> Result<String> {
    ensure!(path.is_absolute(), "--token-file requires an absolute path");
    let raw = read_private(path)?;
    let value = std::str::from_utf8(&raw)
        .context("invalid token encoding")?
        .trim_end_matches(['\r', '\n']);
    ensure!(
        !value.trim().is_empty() && !value.contains(['\r', '\n', '\0']),
        "expected one nonempty token"
    );
    Ok(value.to_owned())
}

#[cfg(target_os = "macos")]
const SERVICE: &str = "dev.lakphy.launcher.daemon";

fn input_token() -> Result<String> {
    if let Ok(token) = std::env::var(DAEMON_TOKEN_ENV) {
        ensure!(!token.trim().is_empty(), ProbeError::Authentication);
        return Ok(token);
    }
    #[cfg(target_os = "macos")]
    {
        use std::io::IsTerminal;
        if std::io::stdin().is_terminal() {
            // Darwin <readpassphrase.h>. Echo is off by default. Require a
            // controlling terminal so prompting cannot fall back to a pipe.
            const RPP_REQUIRE_TTY: libc::c_int = 0x02;
            unsafe extern "C" {
                fn readpassphrase(
                    prompt: *const libc::c_char,
                    buf: *mut libc::c_char,
                    bufsiz: usize,
                    flags: libc::c_int,
                ) -> *mut libc::c_char;
            }
            let mut buf = [0_u8; 4096];
            // SAFETY: static NUL-terminated prompt and a writable buffer valid for the call.
            let result = unsafe {
                readpassphrase(
                    c"Launcher token: ".as_ptr(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    RPP_REQUIRE_TTY,
                )
            };
            if !result.is_null()
                && let Ok(text) = std::ffi::CStr::from_bytes_until_nul(&buf)
                && let Ok(token) = text.to_str()
                && !token.is_empty()
            {
                return Ok(token.to_owned());
            }
        }
    }
    bail!("set LAUNCHER_DAEMON_TOKEN or use --token-file PATH")
}

impl Profile {
    fn secret(&self, name: &str) -> Result<String> {
        if let Some(path) = &self.token_file {
            return file_token(path);
        }
        #[cfg(target_os = "macos")]
        {
            use security_framework::passwords::{PasswordOptions, generic_password};
            let account = format!("{name}@{}", self.address);
            let token = generic_password(PasswordOptions::new_generic_password(SERVICE, &account))
                .context("could not read Launcher token from Keychain")?;
            Ok(std::str::from_utf8(&token)
                .context("invalid Keychain entry")?
                .to_owned())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = name;
            bail!("use an explicit --token-file on this host")
        }
    }

    fn save(&self, name: &str, path: &Path, token: &str) -> Result<()> {
        let parent = path.parent().context("invalid profile directory")?;
        let mut dir = fs::DirBuilder::new();
        dir.recursive(true);
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            dir.mode(0o700);
            options.mode(0o600);
        }
        dir.create(parent)?;
        let temp = parent.join(format!(".{}.tmp", Uuid::new_v4()));
        let mut file = options.open(&temp)?;
        let result = (|| -> Result<()> {
            file.write_all(&serde_json::to_vec(self)?)?;
            file.sync_all()?;
            if self.token_file.is_none() {
                #[cfg(target_os = "macos")]
                security_framework::passwords::set_generic_password(
                    SERVICE,
                    &format!("{name}@{}", self.address),
                    token.as_bytes(),
                )
                .context("cannot store token in Keychain, use --token-file PATH")?;
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = (name, token);
                    bail!("use an explicit --token-file on this host");
                }
            }
            fs::rename(&temp, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}

pub fn query(args: &[String]) -> Result<management::Status> {
    let mut args = args.iter().map(String::as_str);
    let action = args
        .next()
        .context("expected remote add or remote version")?;
    let target = args.next().context("expected a remote name or address")?;
    let mut address = None;
    let mut token_file = None;
    while let Some(key) = args.next() {
        match key {
            "--address" if action == "add" && address.is_none() => {
                address = Some(args.next().context("expected address")?)
            }
            "--token-file" if token_file.is_none() => {
                token_file = Some(PathBuf::from(args.next().context("expected token path")?))
            }
            _ => bail!("invalid remote option (use --help)"),
        }
    }
    let (mut profile, token, save_as) = match action {
        "add" => {
            let path = profile_path(target)?;
            ensure!(!path.try_exists()?, "remote name already exists");
            let address = address.context("remote add requires --address")?;
            DaemonClient::validate_address(address)?;
            #[cfg(not(target_os = "macos"))]
            ensure!(
                token_file.is_some(),
                "remote add requires --token-file on this host"
            );
            let token = token_file.as_deref().map_or_else(input_token, file_token)?;
            (
                Profile {
                    instance_id: None,
                    address: address.to_owned(),
                    token_file,
                },
                token,
                Some(path),
            )
        }
        "version" if target.contains(':') => {
            DaemonClient::validate_address(target)?;
            let token = token_file.as_deref().map_or_else(input_token, file_token)?;
            (
                Profile {
                    instance_id: None,
                    address: target.to_owned(),
                    token_file,
                },
                token,
                None,
            )
        }
        "version" => {
            ensure!(
                token_file.is_none(),
                "named remotes use their saved credential"
            );
            let profile: Profile = serde_json::from_slice(&read_private(&profile_path(target)?)?)
                .context("invalid saved remote")?;
            DaemonClient::validate_address(&profile.address)?;
            let token = profile.secret(target)?;
            (profile, token, None)
        }
        _ => bail!("unsupported remote command (use --help)"),
    };
    let info = management::status(
        &profile.address,
        &token,
        profile.instance_id,
        Duration::from_secs(5),
    )?;
    // Never retain a credential for an endpoint that rejected the handshake.
    if let Some(path) = save_as {
        profile.instance_id = info.instance_id;
        profile.save(target, &path, &token)?;
    }
    Ok(info)
}
