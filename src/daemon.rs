//! Desktop ownership of the launcher-daemon process.

use std::path::PathBuf;

use anyhow::{Context as _, anyhow, bail};

use launcher_client::{
    DaemonSupervisor,
    profiles::{RemoteProfile, ServerKey},
};

/// Compatibility entry point for callers that only need one supervisor.
pub fn start_process(token: Option<String>) -> anyhow::Result<DaemonSupervisor> {
    ServerTarget::from_environment(token)?.start()
}

/// Resolve identity before starting a worker so a second open can reuse it.
pub(crate) enum ServerTarget {
    Local,
    Remote(RemoteProfile),
}

impl ServerTarget {
    pub(crate) fn from_environment(token: Option<String>) -> anyhow::Result<Self> {
        let address = std::env::var(launcher_client::DAEMON_ADDRESS_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty());
        let token = token.filter(|value| !value.is_empty());
        match (address, token) {
            (Some(address), Some(token)) => {
                let profile = RemoteProfile::environment(address.trim(), token)?;
                return Ok(Self::Remote(profile));
            }
            (Some(_), None) => bail!(
                "{} is set but {} is missing",
                launcher_client::DAEMON_ADDRESS_ENV,
                launcher_client::DAEMON_TOKEN_ENV
            ),
            (None, Some(_)) => bail!(
                "{} is set but {} is missing",
                launcher_client::DAEMON_TOKEN_ENV,
                launcher_client::DAEMON_ADDRESS_ENV
            ),
            (None, None) => Ok(Self::Local),
        }
    }

    pub(crate) fn key(&self) -> ServerKey {
        match self {
            Self::Local => ServerKey::LOCAL,
            Self::Remote(profile) => profile.key,
        }
    }

    pub(crate) fn start(self) -> anyhow::Result<DaemonSupervisor> {
        if let Self::Remote(profile) = self {
            return DaemonSupervisor::connect_profile_in_background(profile);
        }
        let app_settings = launcher_client::persistence::load_or_create_app_settings()
            .context("could not load desktop daemon settings")?;
        let supervisor = DaemonSupervisor::spawn_configured(
            &daemon_executable_path()?,
            cfg!(debug_assertions),
            app_settings.daemon_exposure,
        )?;
        Ok(supervisor)
    }
}

/// Resolve the local host name once during app construction. Settings can
/// then show a useful LAN URL without touching the OS from a render frame.
pub fn local_hostname() -> Option<String> {
    #[cfg(unix)]
    {
        let mut buffer = [0_u8; 256];
        let result = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
        if result == 0 {
            let length = buffer
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(buffer.len());
            let hostname = String::from_utf8_lossy(&buffer[..length]).trim().to_owned();
            if !hostname.is_empty() {
                return Some(hostname);
            }
        }
    }
    // `COMPUTERNAME` is the Windows equivalent and is always set; `HOSTNAME`
    // covers the shells that export it.
    ["COMPUTERNAME", "HOSTNAME"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|hostname| hostname.trim().to_owned())
        .find(|hostname| !hostname.is_empty())
}

fn daemon_executable_path() -> anyhow::Result<PathBuf> {
    if let Some(path) = std::env::var_os("LAUNCHER_DAEMON_PATH").filter(|path| !path.is_empty()) {
        return Ok(path.into());
    }
    let executable = format!("launcher-daemon{}", std::env::consts::EXE_SUFFIX);
    let current = std::env::current_exe().context("could not locate the Launcher executable")?;

    // Development keeps the daemon beside Cargo's debug artifacts rather than
    // inside Launcher Debug.app. The supervisor watches this file and swaps only
    // the daemon when the development watcher relinks it.
    #[cfg(debug_assertions)]
    if let Some(debug_directory) = current
        .ancestors()
        .find(|candidate| candidate.file_name().is_some_and(|name| name == "debug"))
    {
        let external = debug_directory.join(&executable);
        if external.is_file() {
            return Ok(external);
        }
    }

    let sibling = current
        .parent()
        .map(|directory| directory.join(&executable))
        .ok_or_else(|| anyhow!("Launcher executable has no parent directory"))?;
    if sibling.is_file() {
        return Ok(sibling);
    }
    #[cfg(debug_assertions)]
    bail!(
        "launcher-daemon was not found in Cargo's debug directory or next to the app executable: {}",
        sibling.display(),
    );
    #[cfg(not(debug_assertions))]
    bail!(
        "launcher-daemon is missing next to the app executable: {}",
        sibling.display(),
    )
}
