//! Profile files only reference credentials. Never accept a token in argv.
pub(super) mod operations;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use launcher_client::profiles::{SavedRemote, file_token, profile_path};
use launcher_client::{DAEMON_TOKEN_ENV, DaemonClient, ProbeError, management};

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
    let (mut profile, token, save) = match action {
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
                SavedRemote {
                    instance_id: None,
                    store_id: None,
                    address: address.to_owned(),
                    token_file,
                },
                token,
                true,
            )
        }
        "version" if target.contains(':') => {
            DaemonClient::validate_address(target)?;
            let token = token_file.as_deref().map_or_else(input_token, file_token)?;
            (
                SavedRemote {
                    instance_id: None,
                    store_id: None,
                    address: target.to_owned(),
                    token_file,
                },
                token,
                false,
            )
        }
        "version" => {
            ensure!(
                token_file.is_none(),
                "named remotes use their saved credential"
            );
            let profile = SavedRemote::load(target)?;
            let token = profile.secret(target)?;
            (profile, token, false)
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
    if save {
        profile.instance_id = info.instance_id;
        profile.save(target, &token)?;
    }
    Ok(info)
}
