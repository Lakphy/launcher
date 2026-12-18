//! Shared on-disk contract for the instance owner and its bootstrap.
use anyhow::{Context, Result, bail, ensure};
use ring::digest::{Context as Digest, SHA256};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Read,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig, crypto,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
};
use uuid::Uuid;

pub const VERSION: &str = env!("LAUNCHER_RELEASE_VERSION");
pub const BUILD: &str = env!("LAUNCHER_BUILD_ID");
pub const PROGRAMS: [&str; 3] = ["launcher-daemon", "launcher-worker", "launcher-manager"];
pub mod storage;
pub mod updates;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    pub schema: u32,
    pub instance_id: Uuid,
    pub bind: SocketAddr,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub allowed_origins: Vec<String>,
    pub background_quota: bool,
}

impl Config {
    pub fn load(root: &Path) -> Result<Self> {
        let config: Self = serde_json::from_slice(&read_private(&root.join("host.json"))?)?;
        ensure!(
            config.schema == 1 && !config.instance_id.is_nil(),
            "unsupported instance configuration"
        );
        Ok(config)
    }

    pub fn tls(&self) -> Result<Option<TlsAcceptor>> {
        match (&self.tls_cert, &self.tls_key) {
            (None, None) if self.bind.ip().is_loopback() => Ok(None),
            (Some(cert), Some(key)) if cert.is_absolute() && key.is_absolute() => {
                let certs = CertificateDer::pem_file_iter(cert)?.collect::<Result<Vec<_>, _>>()?;
                let key = PrivateKeyDer::from_pem_file(key)?;
                // Keep the same TLS backend as launcher-client on all daemon targets.
                #[expect(deprecated, reason = "ring lacks post-quantum key exchange")]
                let provider = crypto::ring::default_provider();
                let config = ServerConfig::builder_with_provider(Arc::new(provider))
                    .with_safe_default_protocol_versions()?
                    .with_no_client_auth()
                    .with_single_cert(certs, key)?;
                Ok(Some(Arc::new(config).into()))
            }
            _ => bail!("non-loopback access requires a TLS certificate and key (absolute paths)"),
        }
    }
}

pub fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
}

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

pub fn digest(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hash = Digest::new(&SHA256);
    let mut buf = [0; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// The bootstrap only accepts a direct child of releases, never a path,
/// executable name or command supplied by a remote request.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Selection {
    pub schema: u32,
    pub version: String,
    pub build_id: String,
    pub sha256: [String; 3],
}

impl Selection {
    pub fn current(root: &Path) -> Result<(Self, PathBuf)> {
        let selected: Self = serde_json::from_slice(
            &read_private(&root.join("current.json"))
                .context("missing instance release selection")?,
        )?;
        let release = selected.verify(root)?;
        Ok((selected, release))
    }

    pub fn verify(&self, root: &Path) -> Result<PathBuf> {
        ensure!(
            self.schema == 1 && valid_id(&self.build_id),
            "invalid release selection"
        );
        let releases = root.join("releases");
        let release = releases.join(&self.build_id);
        ensure!(
            !releases.is_symlink() && !release.is_symlink(),
            "invalid release directory"
        );
        for (name, expected) in PROGRAMS.iter().zip(&self.sha256) {
            let path = release.join(name);
            let metadata = path.symlink_metadata()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                ensure!(
                    metadata.permissions().mode() & 0o100 != 0,
                    "non-executable {name} installation"
                );
            }
            ensure!(
                metadata.is_file() && digest(&path)? == *expected,
                "damaged {name} installation"
            );
        }
        Ok(release)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_unsafe_release_names_and_plaintext_networks() {
        for name in ["", ".", "..", "../bad", "/bad", "a/b", "x\\y"] {
            assert!(!valid_id(name));
        }
        assert!(valid_id(BUILD));
        let mut config = Config {
            schema: 1,
            instance_id: Uuid::new_v4(),
            bind: "0.0.0.0:0".parse().unwrap(),
            tls_cert: None,
            tls_key: None,
            allowed_origins: vec![],
            background_quota: false,
        };
        assert!(config.tls().is_err());
        config.bind = "[::1]:0".parse().unwrap();
        assert!(config.tls().unwrap().is_none());
        config.tls_cert = Some("missing".into());
        assert!(config.tls().is_err());
    }
}
