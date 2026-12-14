//! A single locally pinned Ed25519 key signs the exact UTF-8 metadata bytes.
//! No address, filename, command or key is supplied by a management request.
use super::*;
use crate::{PROGRAMS, valid_id};
use flate2::read::GzDecoder;
use ring::signature::{ED25519, UnparsedPublicKey};
use std::{
    collections::HashSet,
    io::Read,
    process::{Command, Stdio},
};
use url::Url;

const LIMIT: u64 = 128 * 1024 * 1024;
const MANIFEST: u64 = 32 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Trust {
    schema: u32,
    source: String,
    public_key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    payload: String,
    signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Binary {
    size: u64,
    sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Target {
    schema: u32,
    channel: String,
    product: String,
    package_name: String,
    platform: String,
    pub version: String,
    pub build_id: String,
    pub sequence: u64,
    pub expires_at: u64,
    pub revoked: bool,
    pub source_version: String,
    pub source_build_id: String,
    bootstrap_version: u32,
    protocol_version: u32,
    management_protocol: u32,
    pub database_migrations: u32,
    archive_size: u64,
    pub archive_sha256: String,
    binaries: [Binary; 3],
}

fn bytes<const N: usize>(hex: &str) -> Result<[u8; N]> {
    ensure!(
        hex.len() == N * 2 && hex.is_ascii(),
        "invalidUpdateMetadata"
    );
    let mut value = [0; N];
    for (i, byte) in value.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).context("invalidUpdateMetadata")?;
    }
    Ok(value)
}

pub(super) fn platform() -> Result<(&'static str, &'static str)> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") if cfg!(target_env = "gnu") => {
            Ok(("x86_64-unknown-linux-gnu", "linux-x64-gnu"))
        }
        ("linux", "aarch64") if cfg!(target_env = "gnu") => {
            Ok(("aarch64-unknown-linux-gnu", "linux-arm64-gnu"))
        }
        ("macos", "aarch64") => Ok(("aarch64-apple-darwin", "darwin-arm64")),
        _ => bail!("unsupportedPlatform"),
    }
}

impl Trust {
    fn read(root: &Path) -> Result<Self> {
        let data = crate::read_private(&root.join("updates/trust.json"))
            .context("updateSourceUnavailable")?;
        let trust: Self = serde_json::from_slice(&data).context("invalidUpdateTrust")?;
        ensure!(trust.schema == 1, "invalidUpdateTrust");
        Ok(trust)
    }

    fn fetch(&self, file: &str, max: u64) -> Result<Vec<u8>> {
        ensure!(valid_id(file) && max <= LIMIT, "invalidUpdateMetadata");
        let mut buf = Vec::new();
        let source = Path::new(&self.source);
        if source.is_absolute() {
            let path = source.join(file);
            ensure!(path.symlink_metadata()?.is_file(), "invalidUpdateSource");
            File::open(path)?.take(max + 1).read_to_end(&mut buf)?;
        } else {
            let mut url = Url::parse(&self.source)?;
            ensure!(
                url.scheme() == "https"
                    && url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "invalidUpdateSource"
            );
            url.path_segments_mut()
                .map_err(|()| anyhow::anyhow!("invalidUpdateSource"))?
                .pop_if_empty()
                .push(file);
            // Use only the system HTTPS client. Disable rc files, proxy env,
            // redirects, credentials and shell interpolation; bound both body
            // size (also for chunked responses) and transfer time.
            let mut child = Command::new("/usr/bin/curl")
                .env_clear()
                .args([
                    "-q",
                    "--silent",
                    "--fail",
                    "--proto",
                    "=https",
                    "--connect-timeout",
                    "4",
                    "--max-time",
                    "30",
                    "--max-filesize",
                    &max.to_string(),
                    "--url",
                    url.as_str(),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let read = child
                .stdout
                .take()
                .context("updateSourceUnavailable")?
                .take(max + 1)
                .read_to_end(&mut buf);
            if read.is_err() || buf.len() as u64 > max {
                let _ = child.kill();
            }
            ensure!(child.wait()?.success(), "updateSourceUnavailable");
            read?;
        }
        ensure!(buf.len() as u64 <= max, "updateTooLarge");
        Ok(buf)
    }
}

impl Target {
    pub(super) fn same_release(&self, other: &Self) -> bool {
        let mut refreshed = other.clone();
        refreshed.sequence = self.sequence;
        refreshed.expires_at = self.expires_at;
        self == &refreshed
    }

    pub fn read(root: &Path) -> Result<Self> {
        let trust = Trust::read(root)?;
        let raw = trust
            .fetch("stable.json", MANIFEST)
            .context("updateSourceUnavailable")?;
        let envelope: Envelope = serde_json::from_slice(&raw).context("invalidUpdateMetadata")?;
        let key = UnparsedPublicKey::new(&ED25519, bytes::<32>(&trust.public_key)?);
        key.verify(
            envelope.payload.as_bytes(),
            &bytes::<64>(&envelope.signature)?,
        )
        .map_err(|_| anyhow::anyhow!("invalidSignature"))?;
        let target: Self =
            serde_json::from_str(&envelope.payload).context("invalidUpdateMetadata")?;
        target.validate()?;
        Ok(target)
    }

    fn validate(&self) -> Result<()> {
        let (triple, suffix) = platform()?;
        ensure!(
            self.schema == 1
                && self.product == "Launcher"
                && self.channel == "stable"
                && self.package_name == format!("@lakphy/launcher-daemon-{suffix}")
                && self.platform == triple
                && valid_id(&self.build_id)
                && valid_id(&self.source_build_id)
                && self.build_id != self.source_build_id
                && self.sequence > 0,
            "invalidUpdateMetadata"
        );
        ensure!(self.expires_at > now(), "expiredUpdate");
        let version = semver::Version::parse(&self.version).context("invalidUpdateMetadata")?;
        let from = semver::Version::parse(&self.source_version).context("invalidUpdateMetadata")?;
        ensure!(
            version.pre.is_empty() && version.cmp_precedence(&from).is_gt(),
            "downgradeDenied"
        );
        ensure!(self.database_migrations > 0, "invalidUpdateMetadata");
        ensure!(
            (1..=LIMIT).contains(&self.archive_size),
            "invalidUpdateMetadata"
        );
        bytes::<32>(&self.archive_sha256)?;
        for binary in &self.binaries {
            ensure!((1..=LIMIT).contains(&binary.size), "invalidUpdateMetadata");
            bytes::<32>(&binary.sha256)?;
        }
        Ok(())
    }

    pub(super) fn compatible(&self) -> bool {
        self.bootstrap_version == 1
            && self.protocol_version == launcher_client::PROTOCOL_VERSION
            && self.management_protocol == launcher_client::management::MANAGEMENT_VERSION
    }

    pub fn selection(&self) -> Selection {
        Selection {
            schema: 1,
            version: self.version.clone(),
            build_id: self.build_id.clone(),
            sha256: self.binaries.clone().map(|b| b.sha256),
        }
    }

    pub fn install(&self, root: &Path) -> Result<()> {
        let releases = root.join("releases");
        ensure!(releases.symlink_metadata()?.is_dir(), "invalidInstallation");
        let final_path = releases.join(&self.build_id);
        if final_path.try_exists()? {
            self.selection().verify(root).context("damagedCandidate")?;
            return Ok(());
        }
        // The archive stays in memory. Account for the three extracted files
        // on the actual installation filesystem before opening the transfer.
        let unpacked = self.binaries.iter().map(|b| b.size).sum();
        crate::storage::require_space(&releases, unpacked)?;
        let (_, suffix) = platform()?;
        let file = format!("lakphy-launcher-daemon-{suffix}-{}.tgz", self.version);
        let package = Trust::read(root)?
            .fetch(&file, self.archive_size)
            .context("updateSourceUnavailable")?;
        ensure!(
            package.len() as u64 == self.archive_size
                && hex_digest(&package) == self.archive_sha256,
            "invalidArchive"
        );
        let staging = root.join("staging");
        ensure!(staging.symlink_metadata()?.is_dir(), "invalidInstallation");
        let path = staging.join(Uuid::new_v4().to_string());
        fs::create_dir(&path)?;
        let result = (|| {
            self.extract(&package, &path).context("invalidArchive")?;
            sync_dir(&path)?;
            self.test(&path)?;
            fs::rename(&path, final_path)?;
            sync_dir(&releases)
        })();
        let _ = fs::remove_dir_all(path);
        result
    }

    fn extract(&self, package: &[u8], path: &Path) -> Result<()> {
        let stream = GzDecoder::new(package).take(LIMIT * 3 + 4 * 1024 * 1024);
        let mut archive = tar::Archive::new(stream);
        let mut seen = HashSet::new();
        // Never call unpack. Reject links, extended headers, duplicates and
        // paths outside the npm allowlist. Only fixed executable names land.
        for entry in archive.entries()?.raw(true) {
            let mut entry = entry?;
            let name = String::from_utf8(entry.path_bytes().to_vec())?;
            ensure!(
                entry.header().entry_type().is_file() && seen.insert(name.clone()),
                "invalidArchive"
            );
            if let Some(i) = PROGRAMS
                .iter()
                .position(|p| name == format!("package/bin/{p}"))
            {
                let expected = &self.binaries[i];
                ensure!(entry.size() == expected.size, "invalidArchive");
                let dest = path.join(PROGRAMS[i]);
                let mut output = new_private(&dest)?;
                ensure!(
                    std::io::copy(&mut entry, &mut output)? == expected.size,
                    "invalidArchive"
                );
                ensure!(crate::digest(&dest)? == expected.sha256, "invalidArchive");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    output.set_permissions(fs::Permissions::from_mode(0o700))?;
                }
                output.sync_all()?;
            } else {
                ensure!(entry.size() <= 1024 * 1024, "invalidArchive");
                match name.as_str() {
                    "package/LICENSE" | "package/NOTICE" => {}
                    "package/package.json" => {
                        let info: Value = serde_json::from_reader(entry)?;
                        ensure!(
                            info["name"] == self.package_name && info["version"] == self.version,
                            "invalidArchive"
                        );
                    }
                    "package/build-manifest.json" => {
                        let info: Value = serde_json::from_reader(entry)?;
                        ensure!(
                            info["schema"] == 1
                                && info["version"] == self.version
                                && info["buildId"] == self.build_id
                                && info["target"] == self.platform
                                && info["protocolVersion"] == self.protocol_version
                                && info["managementProtocol"] == self.management_protocol,
                            "invalidArchive"
                        );
                        for (name, binary) in PROGRAMS.iter().zip(&self.binaries) {
                            ensure!(
                                info["sha256"][format!("bin/{name}")] == binary.sha256,
                                "invalidArchive"
                            );
                        }
                    }
                    _ => bail!("invalidArchive"),
                }
            }
        }
        ensure!(seen.len() == 7, "invalidArchive");
        Ok(())
    }

    fn test(&self, path: &Path) -> Result<()> {
        let home = path.join("isolation");
        fs::create_dir(&home)?;
        for (i, name) in PROGRAMS.iter().enumerate() {
            let mut child = Command::new(path.join(name))
                .args(["--version", "--json"])
                .env_clear()
                .env("HOME", &home)
                .env("XDG_DATA_HOME", &home)
                .current_dir(&home)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if child.try_wait()?.is_some() {
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("candidateTimeout");
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let out = child.wait_with_output()?;
            ensure!(
                out.status.success() && out.stdout.len() <= 16384,
                "candidateSelfTestFailed"
            );
            let info: Value = serde_json::from_slice(&out.stdout)?;
            let field = ["cliVersion", "releaseVersion", "managerVersion"][i];
            ensure!(
                info["buildId"] == self.build_id && info[field] == self.version,
                "candidateSelfTestFailed"
            );
            if i == 2 {
                ensure!(
                    info["managementProtocol"] == self.management_protocol,
                    "candidateSelfTestFailed"
                );
            } else {
                ensure!(
                    info["protocolVersion"] == self.protocol_version,
                    "candidateSelfTestFailed"
                );
            }
        }
        fs::remove_dir_all(home)?;
        Ok(())
    }
}
