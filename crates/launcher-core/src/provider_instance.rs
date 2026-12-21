//! Daemon-only provider identity. The instance survives CLI upgrades and
//! token rotation. A catalog has a shorter lifetime and also tracks changes
//! to the executable, configuration and credential files.
use crate::model::ProviderKind;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Instance {
    pub id: String,
    pub catalog: String,
}

fn add(hash: &mut Sha256, value: &[u8]) {
    hash.update((value.len() as u64).to_le_bytes());
    hash.update(value);
}

fn stamp(hash: &mut Sha256, file: &Path) {
    add(hash, file.as_os_str().as_encoded_bytes());
    if let Ok(meta) = file.metadata() {
        hash.update(meta.len().to_le_bytes());
        if let Some(age) = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        {
            hash.update(age.as_nanos().to_le_bytes());
        }
    }
}

// Deserialize just the stable account identifiers used by the CLI. A Pi
// profile may contain several unrelated providers in the same document.
fn account_from_json(provider: ProviderKind, bytes: &[u8]) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Codex {
        tokens: CodexLogin,
    }
    #[derive(serde::Deserialize)]
    struct CodexLogin {
        account_id: String,
    }
    #[derive(serde::Deserialize)]
    struct Pi {
        #[serde(rename = "openai-codex")]
        login: PiLogin,
    }
    #[derive(serde::Deserialize)]
    struct PiLogin {
        #[serde(rename = "accountId")]
        account_id: String,
    }
    #[derive(serde::Deserialize)]
    struct Claude {
        #[serde(rename = "oauthAccount")]
        login: ClaudeLogin,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ClaudeLogin {
        account_uuid: String,
        organization_uuid: Option<String>,
    }
    let id = match provider {
        ProviderKind::Codex => {
            serde_json::from_slice::<Codex>(bytes)
                .ok()?
                .tokens
                .account_id
        }
        ProviderKind::Pi => serde_json::from_slice::<Pi>(bytes).ok()?.login.account_id,
        ProviderKind::Claude => {
            let login = serde_json::from_slice::<Claude>(bytes).ok()?.login;
            if login.account_uuid.trim().is_empty() {
                return None;
            }
            format!(
                "{}:{}",
                login.account_uuid,
                login.organization_uuid.unwrap_or_default()
            )
        }
        _ => return None,
    };
    (!id.trim().is_empty()).then_some(id)
}

// Discovery and quota may request the same identity many times per second.
// Keep one account identifier per provider, never the credential document.
// Do not hold the cache lock while reading or parsing a profile.
fn account(provider: ProviderKind, path: &Path) -> Option<String> {
    use std::collections::HashMap;
    use std::sync::LazyLock;
    #[derive(PartialEq)]
    struct Version {
        path: PathBuf,
        len: u64,
        modified: std::time::SystemTime,
        #[cfg(unix)]
        inode: u64,
    }
    type Profiles = HashMap<ProviderKind, (Version, Option<String>)>;
    static PROFILES: LazyLock<parking_lot::Mutex<Profiles>> = LazyLock::new(Default::default);
    let limit = if provider == ProviderKind::Claude {
        4 * 1024 * 1024
    } else {
        128 * 1024
    };
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > limit {
        return None;
    }
    let version = Version {
        path: path.to_owned(),
        len: metadata.len(),
        modified: metadata.modified().ok()?,
        #[cfg(unix)]
        inode: std::os::unix::fs::MetadataExt::ino(&metadata),
    };
    if let Some((cached, id)) = PROFILES.lock().get(&provider)
        && cached == &version
    {
        return id.clone();
    }
    let mut bytes = Vec::with_capacity(version.len as usize);
    std::fs::File::open(path)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 != version.len {
        return None;
    }
    let id = account_from_json(provider, &bytes);
    PROFILES.lock().insert(provider, (version, id.clone()));
    id
}

pub(crate) fn env_value(name: &str) -> Option<std::ffi::OsString> {
    crate::command_env::cached_login_shell_variable(name.as_ref())
        .or_else(|| std::env::var_os(name))
}

pub(crate) fn env_dir(name: &str) -> Option<PathBuf> {
    env_value(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

#[cfg(target_os = "macos")]
pub(crate) fn claude_keychain_directory() -> Option<PathBuf> {
    // An explicitly empty secure storage override selects the default service.
    env_value("CLAUDE_SECURESTORAGE_CONFIG_DIR")
        .or_else(|| env_value("CLAUDE_CONFIG_DIR"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn configured_executable(
    provider: ProviderKind,
    binary_override: Option<&str>,
) -> Option<PathBuf> {
    match binary_override {
        Some(spec) => crate::command_env::resolve_binary_override(spec),
        None => crate::command_env::find_executable(provider.command()),
    }
}

pub(crate) fn configured_binary(provider: ProviderKind, binary_override: Option<&str>) -> PathBuf {
    configured_executable(provider, binary_override)
        .unwrap_or_else(|| PathBuf::from(binary_override.unwrap_or(provider.command())))
}

// Quota reads only need the stable prefix. Avoid statting every executable,
// config and credentials file for every history tab on every read.
pub(crate) fn quota_key(provider: ProviderKind, binary_override: Option<&str>) -> String {
    let binary = configured_binary(provider, binary_override);
    let (hash, _, _) = Instance::identity(provider, &binary);
    format!("{}:{:x}", provider.id(), hash.finalize())
}

impl Instance {
    fn identity(provider: ProviderKind, binary: &Path) -> (Sha256, PathBuf, Option<PathBuf>) {
        let home = dirs::home_dir().unwrap_or_default();
        let config = match provider {
            ProviderKind::Grok => env_dir("GROK_HOME"),
            ProviderKind::OpenCode => env_dir("XDG_CONFIG_HOME").map(|d| d.join("opencode")),
            _ => None,
        }
        .or_else(|| crate::provider_inspect::provider_config_dir(provider, Some(&home)))
        .unwrap_or_default();
        // Unit tests run against fixture roots only. Avoid reading the
        // developer's credentials when starting a mock driver.
        let account = if cfg!(test) {
            None
        } else {
            match provider {
                ProviderKind::Codex | ProviderKind::Pi => {
                    account(provider, &config.join("auth.json"))
                }
                ProviderKind::Claude => {
                    let legacy = config.join(".config.json");
                    let path = if legacy.is_file() {
                        legacy
                    } else {
                        crate::provider_inspect::claude_json_path(Some(&home)).unwrap_or_default()
                    };
                    account(provider, &path)
                }
                _ => None,
            }
        };
        Self::at(provider, binary, &home, &config, account.as_deref())
    }

    fn at(
        provider: ProviderKind,
        binary: &Path,
        home: &Path,
        config: &Path,
        account: Option<&str>,
    ) -> (Sha256, PathBuf, Option<PathBuf>) {
        let mut hash = Sha256::new();
        add(&mut hash, provider.id().as_bytes());
        for path in [binary, home, config] {
            add(&mut hash, path.as_os_str().as_encoded_bytes());
        }
        // These providers can relocate account storage independently of
        // their normal configuration directory.
        let auth_override = match provider {
            ProviderKind::OpenCode => {
                let data = env_dir("XDG_DATA_HOME")
                    .unwrap_or_else(|| home.join(".local/share"))
                    .join("opencode");
                let db = data.join(env_dir("OPENCODE_DB").unwrap_or_else(|| "opencode.db".into()));
                add(&mut hash, db.as_os_str().as_encoded_bytes());
                Some(data.join("auth.json"))
            }
            ProviderKind::Grok => env_dir("GROK_AUTH_PATH"),
            #[cfg(target_os = "macos")]
            ProviderKind::Claude => {
                if let Some(dir) = claude_keychain_directory() {
                    add(&mut hash, dir.as_os_str().as_encoded_bytes());
                }
                None
            }
            _ => None,
        };
        if let Some(file) = &auth_override {
            add(&mut hash, file.as_os_str().as_encoded_bytes());
        }
        add(&mut hash, account.unwrap_or_default().as_bytes());
        (hash, config.to_owned(), auth_override)
    }

    pub fn resolve(provider: ProviderKind, binary: &Path) -> Self {
        Self::with_catalog(provider, binary, Self::identity(provider, binary))
    }

    fn with_catalog(
        provider: ProviderKind,
        binary: &Path,
        (mut hash, config, auth_override): (Sha256, PathBuf, Option<PathBuf>),
    ) -> Self {
        let id = format!("{:x}", hash.clone().finalize());
        stamp(&mut hash, binary);
        if let Some(file) = &auth_override {
            stamp(&mut hash, file);
        }
        let files: &[&str] = match provider {
            ProviderKind::Codex | ProviderKind::Grok => &["auth.json", "config.toml"],
            ProviderKind::Claude => &[".credentials.json", "settings.json"],
            ProviderKind::Cursor => &["auth.json", "cli-config.json"],
            ProviderKind::Pi | ProviderKind::OhMyPi => {
                &["auth.json", "models.json", "settings.json"]
            }
            ProviderKind::Kimi => &["credentials/kimi-code.json", "config.toml", "region"],
            ProviderKind::DeepSeek => &[".credentials.yaml", "settings.yaml"],
            ProviderKind::Fx => &["api-key"],
            ProviderKind::OpenCode => &["opencode.json", "opencode.jsonc"],
            ProviderKind::Amp => &["settings.json"],
            ProviderKind::Antigravity => {
                if let Some(gemini) = config.parent() {
                    stamp(&mut hash, &gemini.join("antigravity-cli/settings.json"));
                }
                &["settings.json"]
            }
        };
        for name in files {
            stamp(&mut hash, &config.join(name));
        }
        Self {
            id,
            catalog: format!("{:x}", hash.finalize()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_selection_uses_provider_and_organization_not_other_credentials() {
        let profile = br#"{
            "tokens":{"account_id":"codex","access_token":"private"},
            "openai-codex":{"accountId":"pi","access":"secret"},
            "oauthAccount":{"accountUuid":"user","organizationUuid":"org"}
        }"#;
        for (provider, id) in [
            (ProviderKind::Codex, "codex"),
            (ProviderKind::Pi, "pi"),
            (ProviderKind::Claude, "user:org"),
        ] {
            assert_eq!(account_from_json(provider, profile).as_deref(), Some(id));
        }
        let other = br#"{"oauthAccount":{"accountUuid":"user","organizationUuid":"other"}}"#;
        assert_ne!(
            account_from_json(ProviderKind::Claude, other),
            account_from_json(ProviderKind::Claude, profile)
        );
        assert!(account_from_json(ProviderKind::Codex, other).is_none());
    }

    #[test]
    fn quota_key_matches_runtime_identity_without_catalog_metadata() {
        let binary = std::env::current_exe().unwrap();
        for provider in ProviderKind::ALL {
            let instance = Instance::resolve(provider, &binary);
            assert_eq!(
                quota_key(provider, binary.to_str()),
                format!("{}:{}", provider.id(), instance.id)
            );
        }
    }

    #[test]
    fn antigravity_cli_settings_invalidate_only_catalog() {
        let home = std::env::temp_dir().join(format!("launcher-agy-{}", uuid::Uuid::new_v4()));
        let cli = home.join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&cli).unwrap();
        let binary = home.join("agy");
        let provider = ProviderKind::Antigravity;
        let instance = || {
            Instance::with_catalog(
                provider,
                &binary,
                Instance::at(
                    provider,
                    &binary,
                    &home,
                    &home.join(".gemini/antigravity"),
                    None,
                ),
            )
        };
        let before = instance();
        std::fs::write(cli.join("settings.json"), "{}").unwrap();
        let after = instance();
        assert_eq!(before.id, after.id);
        assert_ne!(before.catalog, after.catalog);
        std::fs::remove_dir_all(home).unwrap();
    }
    #[test]
    fn instances_are_scoped_but_token_rotation_and_upgrades_do_not_break_resume() {
        let home = std::env::temp_dir().join(format!("launcher-instance-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&home).unwrap();
        let binary = home.join("codex");
        let auth = home.join("auth.json");
        let instance = || {
            Instance::with_catalog(
                ProviderKind::Codex,
                &binary,
                Instance::at(
                    ProviderKind::Codex,
                    &binary,
                    &home,
                    &home,
                    account(ProviderKind::Codex, &auth).as_deref(),
                ),
            )
        };
        std::fs::write(
            &auth,
            r#"{"tokens":{"account_id":"acme","access_token":"secret"}}"#,
        )
        .unwrap();
        let first = instance();
        std::fs::write(
            &auth,
            r#"{"tokens":{"account_id":"acme","access_token":"rotated"}}"#,
        )
        .unwrap();
        let rotated = instance();
        assert_eq!(rotated.id, first.id);
        assert_ne!(rotated.catalog, first.catalog);
        std::fs::write(&binary, "upgrade").unwrap();
        assert_eq!(instance().id, first.id);
        assert_ne!(instance().catalog, rotated.catalog);
        std::fs::write(&auth, r#"{"tokens":{"account_id":"other"}}"#).unwrap();
        assert_ne!(instance().id, first.id);
        std::fs::write(
            &auth,
            r#"{"openai-codex":{"accountId":"pi-account","access":"ignored"}}"#,
        )
        .unwrap();
        assert_eq!(
            account(ProviderKind::Pi, &auth).as_deref(),
            Some("pi-account")
        );
        for provider in ProviderKind::ALL {
            let key = |bin: &Path, config: &Path| {
                Instance::with_catalog(
                    provider,
                    bin,
                    Instance::at(provider, bin, &home, config, None),
                )
            };
            assert_ne!(key(&binary, &home).id, key(&home.join("other"), &home).id);
            assert_ne!(key(&binary, &home).id, key(&binary, &home.join("other")).id);
        }
        std::fs::remove_dir_all(home).unwrap();
    }
}
