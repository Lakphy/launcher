//! Daemon-owned, user-editable configuration.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use launcher_protocol::model::ProviderKind;
pub use launcher_protocol::settings::DaemonSettings;
use parking_lot::Mutex;
use uuid::Uuid;

pub struct DaemonSettingsStore {
    path: PathBuf,
    settings: Mutex<StoredSettings>,
}

struct StoredSettings {
    document: DaemonSettings,
    // Changes to unrelated preferences must not invalidate a running probe.
    provider_revisions: HashMap<ProviderKind, u64>,
}

impl StoredSettings {
    fn quota_revision(&self, provider: ProviderKind) -> Option<u64> {
        (!self.document.disabled_providers.contains(&provider))
            .then(|| self.provider_revisions.get(&provider).copied().unwrap_or(0))
    }
}

impl DaemonSettingsStore {
    pub fn open(path: PathBuf) -> io::Result<Self> {
        Self::open_with_legacy(path, std::iter::empty())
    }

    /// Open the daemon document, importing the first old combined settings
    /// file only when the new path does not exist. The source is left intact
    /// so the desktop can independently migrate its app-owned fields.
    pub fn open_with_legacy(
        path: PathBuf,
        legacy_paths: impl IntoIterator<Item = PathBuf>,
    ) -> io::Result<Self> {
        let (mut settings, write_current) = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(settings) => (settings, false),
                Err(error) => {
                    launcher_diagnostics::Event::new("settings.invalid_json").error();
                    let backup = quarantine_corrupt_settings(&path)?;
                    eprintln!(
                        "launcher-daemon moved invalid settings to {}: {error}",
                        backup.display()
                    );
                    (DaemonSettings::default(), true)
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut restored: Option<DaemonSettings> = None;
                for legacy_path in legacy_paths {
                    if legacy_path == path {
                        continue;
                    }
                    match fs::read(legacy_path) {
                        Ok(bytes) => {
                            if let Ok(settings) = serde_json::from_slice(&bytes) {
                                restored = Some(settings);
                                break;
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                }
                let migrated = restored.is_some();
                (restored.unwrap_or_default(), migrated)
            }
            Err(error) => return Err(error),
        };
        settings.discard_legacy_app_keys();
        if write_current {
            write_atomic(&path, &settings)?;
        }
        Ok(Self {
            path,
            settings: Mutex::new(StoredSettings {
                document: settings,
                provider_revisions: HashMap::new(),
            }),
        })
    }

    pub fn get(&self) -> DaemonSettings {
        self.settings.lock().document.clone()
    }

    pub fn quota_revision(&self, provider: ProviderKind) -> Option<u64> {
        self.settings.lock().quota_revision(provider)
    }

    /// A probe's revision and binary must come from the same settings snapshot.
    pub(crate) fn quota_target(&self, provider: ProviderKind) -> Option<(u64, Option<String>)> {
        let state = self.settings.lock();
        Some((
            state.quota_revision(provider)?,
            state
                .document
                .provider_binary_overrides
                .get(&provider)
                .cloned(),
        ))
    }

    /// Store the turn that raised each flag so an old acknowledgement
    /// cannot clear the next reply in the same task. None removes a deleted
    /// task. Provider commits run on the daemon worker, independent of peers.
    pub(crate) fn set_unread_turn(&self, id: Uuid, turn: Option<Uuid>) -> io::Result<bool> {
        let mut current = self.settings.lock();
        let mut document = current.document.clone();
        let mut ids = document
            .extra
            .get("workspace_unread")
            .map(|value| serde_json::from_value::<Vec<Uuid>>(value.clone()))
            .transpose()
            .map_err(to_io_error)?
            .unwrap_or_default();
        let id_key = id.to_string();
        let mut turns = document
            .extra
            .get("workspace_unread_turns")
            .and_then(|value| value.as_object())
            .cloned()
            .unwrap_or_default();
        if let Some(turn) = turn {
            let turn = serde_json::json!(turn);
            if turns.get(&id_key) == Some(&turn) {
                return Ok(false);
            }
            turns.insert(id_key, turn);
            if !ids.contains(&id) {
                ids.push(id);
            }
        } else {
            if turns.remove(&id_key).is_none() && !ids.contains(&id) {
                return Ok(false);
            }
            ids.retain(|v| v != &id);
        }
        document
            .extra
            .insert("workspace_unread".into(), serde_json::json!(ids));
        document
            .extra
            .insert("workspace_unread_turns".into(), turns.into());
        self.commit(&mut current, document)?;
        Ok(true)
    }

    pub fn patch(
        &self,
        base: &DaemonSettings,
        next: &DaemonSettings,
    ) -> io::Result<DaemonSettings> {
        let mut current = self.settings.lock();
        let mut merged = current.document.clone();
        for provider in ProviderKind::ALL {
            let before = base.provider_binary_overrides.get(&provider);
            let after = next.provider_binary_overrides.get(&provider);
            if before != after {
                let value = merged.provider_binary_overrides.get(&provider);
                if value != before && value != after {
                    return Err(io::Error::other(format!(
                        "{} executable changed on another client. Refresh settings before saving.",
                        provider.display_name()
                    )));
                }
                if let Some(binary) = after {
                    merged
                        .provider_binary_overrides
                        .insert(provider, binary.clone());
                } else {
                    merged.provider_binary_overrides.remove(&provider);
                }
            }
            let disabled = next.disabled_providers.contains(&provider);
            if base.disabled_providers.contains(&provider) != disabled {
                merged.disabled_providers.retain(|p| *p != provider);
                if disabled {
                    merged.disabled_providers.push(provider);
                }
            }
        }
        // A snapshot that did not observe a pin or unread task cannot remove it.
        for key in ["workspace_pins", "workspace_unread"] {
            if base.extra.get(key) == next.extra.get(key) {
                continue;
            }
            let entries = |settings: &DaemonSettings| -> io::Result<Vec<String>> {
                match settings.extra.get(key) {
                    Some(value) => serde_json::from_value(value.clone()).map_err(to_io_error),
                    None => Ok(Vec::new()),
                }
            };
            let before = entries(base)?
                .into_iter()
                .collect::<std::collections::HashSet<_>>();
            let after = entries(next)?;
            let keep = after.iter().collect::<std::collections::HashSet<_>>();
            let mut values = entries(&merged)?;
            values.retain(|v| {
                if !before.contains(v) || keep.contains(v) {
                    return true;
                }
                if key == "workspace_unread" {
                    let observed = base
                        .extra
                        .get("workspace_unread_turns")
                        .and_then(|turns| turns.get(v.as_str()));
                    let current = merged
                        .extra
                        .get("workspace_unread_turns")
                        .and_then(|turns| turns.get(v.as_str()));
                    if observed != current {
                        return true;
                    }
                    if let Some(turns) = merged
                        .extra
                        .get_mut("workspace_unread_turns")
                        .and_then(|v| v.as_object_mut())
                    {
                        turns.remove(v);
                    }
                }
                false
            });
            let mut seen = values
                .iter()
                .cloned()
                .collect::<std::collections::HashSet<_>>();
            for v in after {
                // Legacy clients mirrored completions. They must not resurrect
                // a flag already acknowledged by another device.
                if key != "workspace_unread" && !before.contains(&v) && seen.insert(v.clone()) {
                    values.push(v);
                }
            }
            if values.len() > 100_000
                || values.iter().any(|v| {
                    v.len() > 32768 || (key == "workspace_unread" && Uuid::parse_str(v).is_err())
                })
            {
                return Err(io::Error::other("Invalid workspace settings"));
            }
            merged.extra.insert(key.into(), serde_json::json!(values));
        }
        if merged != current.document {
            self.commit(&mut current, merged.clone())?;
        }
        Ok(merged)
    }

    pub fn set_computer_use_enabled(&self, enabled: bool) -> io::Result<()> {
        let mut current = self.settings.lock();
        let mut document = current.document.clone();
        document.computer_use_enabled = enabled;
        self.commit(&mut current, document)
    }

    pub fn set_computer_use_allowed_apps(
        &self,
        apps: Vec<launcher_protocol::computer_use::ComputerAppGrant>,
    ) -> io::Result<()> {
        let mut current = self.settings.lock();
        let mut document = current.document.clone();
        document.computer_use_allowed_apps = apps;
        self.commit(&mut current, document)
    }

    pub fn replace(&self, settings: DaemonSettings) -> io::Result<()> {
        self.commit(&mut self.settings.lock(), settings)
    }

    fn commit(&self, current: &mut StoredSettings, mut settings: DaemonSettings) -> io::Result<()> {
        settings.discard_legacy_app_keys();
        write_atomic(&self.path, &settings)?;
        if current.document.disabled_providers != settings.disabled_providers
            || current.document.provider_binary_overrides != settings.provider_binary_overrides
        {
            for provider in ProviderKind::ALL {
                let disabled_changed = current.document.disabled_providers.contains(&provider)
                    != settings.disabled_providers.contains(&provider);
                let binary_changed = current.document.provider_binary_overrides.get(&provider)
                    != settings.provider_binary_overrides.get(&provider);
                if disabled_changed || binary_changed {
                    *current.provider_revisions.entry(provider).or_default() += 1;
                }
            }
        }
        current.document = settings;
        Ok(())
    }
}

fn quarantine_corrupt_settings(path: &Path) -> io::Result<PathBuf> {
    let extension = format!("json.corrupt-{}", Uuid::new_v4().simple());
    let backup = path.with_extension(extension);
    fs::rename(path, &backup)?;
    Ok(backup)
}

fn write_atomic(path: &Path, settings: &DaemonSettings) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let data = serde_json::to_vec_pretty(settings).map_err(to_io_error)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, data)?;
    fs::rename(temporary, path)
}

fn to_io_error(error: impl std::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use uuid::Uuid;

    #[test]
    fn field_edits_merge_and_cannot_restore_host_permissions() {
        let path = std::env::temp_dir().join(format!("launcher-settings-{}.json", Uuid::new_v4()));
        let store = DaemonSettingsStore::open(path.clone()).unwrap();
        store.set_computer_use_enabled(true).unwrap();
        let base = store.get();
        let mut first = base.clone();
        first
            .provider_binary_overrides
            .insert(ProviderKind::Codex, "one".into());
        let mut second = base.clone();
        second.disabled_providers.push(ProviderKind::Claude);
        store.set_computer_use_enabled(false).unwrap();
        store.patch(&base, &first).unwrap();
        let merged = store.patch(&base, &second).unwrap();
        assert!(!merged.computer_use_enabled);
        assert!(merged.disabled_providers.contains(&ProviderKind::Claude));
        assert_eq!(
            merged.provider_binary_overrides[&ProviderKind::Codex],
            "one"
        );
        second
            .provider_binary_overrides
            .insert(ProviderKind::Codex, "two".into());
        assert!(store.patch(&base, &second).is_err());
        assert_eq!(store.get(), merged);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn quota_probe_expires_only_when_its_provider_is_toggled() {
        let path = std::env::temp_dir().join(format!("launcher-settings-{}.json", Uuid::new_v4()));
        let store = DaemonSettingsStore::open(path.clone()).unwrap();
        let original = store.quota_revision(ProviderKind::Codex).unwrap();
        let mut settings = store.get();
        settings.disabled_providers.push(ProviderKind::Claude);
        store.replace(settings.clone()).unwrap();
        assert_eq!(store.quota_revision(ProviderKind::Codex), Some(original));
        settings.disabled_providers.push(ProviderKind::Codex);
        store.replace(settings.clone()).unwrap();
        assert_eq!(store.quota_revision(ProviderKind::Codex), None);
        assert_eq!(store.quota_target(ProviderKind::Codex), None);
        settings.disabled_providers.clear();
        store.replace(settings).unwrap();
        assert_ne!(store.quota_revision(ProviderKind::Codex).unwrap(), original);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn binary_override_invalidates_only_that_provider_quota_revision() {
        let path = std::env::temp_dir().join(format!("launcher-settings-{}.json", Uuid::new_v4()));
        let store = DaemonSettingsStore::open(path.clone()).unwrap();
        let codex_rev = store.quota_revision(ProviderKind::Codex).unwrap();
        let claude_rev = store.quota_revision(ProviderKind::Claude).unwrap();
        let mut settings = store.get();
        settings
            .provider_binary_overrides
            .insert(ProviderKind::Codex, "/opt/bin/codex".into());
        store.replace(settings).unwrap();
        assert_ne!(
            store.quota_revision(ProviderKind::Codex).unwrap(),
            codex_rev
        );
        let (revision, binary) = store.quota_target(ProviderKind::Codex).unwrap();
        assert_eq!(Some(revision), store.quota_revision(ProviderKind::Codex));
        assert_eq!(binary.as_deref(), Some("/opt/bin/codex"));
        assert_eq!(
            store.quota_target(ProviderKind::Claude),
            Some((claude_rev, None))
        );
        assert_eq!(
            store.quota_revision(ProviderKind::Claude).unwrap(),
            claude_rev
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn legacy_combined_settings_keep_only_daemon_fields() {
        let path = std::env::temp_dir().join(format!("launcher-settings-{}.json", Uuid::new_v4()));
        fs::write(
            &path,
            r#"{"theme":"dark","analytics_enabled":false,"computer_use_enabled":true,"future":42}"#,
        )
        .unwrap();

        let store = DaemonSettingsStore::open(path.clone()).unwrap();
        let settings = store.get();
        assert!(settings.computer_use_enabled);
        assert_eq!(settings.extra.get("future"), Some(&Value::from(42)));
        assert!(!settings.extra.contains_key("theme"));
        store.replace(settings).unwrap();

        let value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(value.get("theme").is_none());
        assert!(value.get("analytics_enabled").is_none());
        assert_eq!(value["future"], 42);
        fs::remove_file(path).ok();
    }

    #[test]
    fn imports_daemon_fields_from_a_debug_combined_settings_file() {
        let directory = std::env::temp_dir().join(format!("launcher-settings-{}", Uuid::new_v4()));
        let path = directory.join("home/settings.json");
        let legacy = directory.join("checkout/temp/settings.json");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(
            &legacy,
            r#"{"theme":"dark","disabled_providers":["claude"]}"#,
        )
        .unwrap();

        let store = DaemonSettingsStore::open_with_legacy(path.clone(), [legacy.clone()]).unwrap();

        assert_eq!(store.get().disabled_providers, vec![ProviderKind::Claude]);
        let migrated: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(migrated["disabled_providers"][0], "claude");
        assert!(migrated.get("theme").is_none());
        assert!(legacy.exists());
        fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn corrupt_current_settings_are_quarantined_and_replaced() {
        let directory = std::env::temp_dir().join(format!("launcher-settings-{}", Uuid::new_v4()));
        let path = directory.join("settings.json");
        fs::create_dir_all(&directory).unwrap();
        fs::write(&path, b"{ definitely not json").unwrap();

        let store = DaemonSettingsStore::open(path.clone()).unwrap();

        assert_eq!(store.get(), DaemonSettings::default());
        assert!(serde_json::from_slice::<DaemonSettings>(&fs::read(&path).unwrap()).is_ok());
        assert!(fs::read_dir(&directory).unwrap().flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("settings.json.corrupt-")
        }));
        fs::remove_dir_all(directory).ok();
    }
}
