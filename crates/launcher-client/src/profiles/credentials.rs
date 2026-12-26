//! Shared saved remotes, Keychain and private file handling for Launcher clients.
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[cfg(not(target_os = "macos"))]
use anyhow::bail;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::DaemonClient;

/// Refuse links, devices and credentials readable by other users. Validate the
/// open descriptor so checks and reads apply to the same file.
pub fn read_private(path: &Path) -> Result<Vec<u8>> {
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .context("could not open profile or token file")?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "expected a regular file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid takes no arguments and has no preconditions.
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0,
            "profile and token files must be owner-only (chmod 600)"
        );
    }
    let mut contents = Vec::new();
    file.take(16385).read_to_end(&mut contents)?;
    ensure!(
        contents.len() <= 16384,
        "profile or token file is too large"
    );
    Ok(contents)
}

/// The CLI file holds only credential references. Optional pins can be
/// provisioned offline, before establishing the first connection.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SavedRemote {
    pub address: String,
    pub instance_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store_id: Option<Uuid>,
    pub token_file: Option<PathBuf>,
}

pub fn profile_path(name: &str) -> Result<PathBuf> {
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

pub fn file_token(path: &Path) -> Result<String> {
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

impl SavedRemote {
    pub fn load(name: &str) -> Result<Self> {
        Self::read(&profile_path(name)?)
    }

    pub(super) fn read(path: &Path) -> Result<Self> {
        let profile: Self = serde_json::from_slice(&read_private(path)?)
            .map_err(|_| anyhow::anyhow!("invalid saved remote"))?;
        DaemonClient::validate_address(&profile.address)?;
        ensure!(
            !profile.instance_id.is_some_and(|id| id.is_nil())
                && !profile.store_id.is_some_and(|id| id.is_nil()),
            "invalid remote identity"
        );
        Ok(profile)
    }

    pub fn secret(&self, name: &str) -> Result<String> {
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

    pub fn save(&self, name: &str, token: &str) -> Result<()> {
        self.write(name, &profile_path(name)?, token)
    }

    pub(super) fn write(&self, name: &str, path: &Path, token: &str) -> Result<()> {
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
            drop(file);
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
