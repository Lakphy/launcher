//! Device-local routing identity and credentials. Resolve profiles during
//! startup or on a worker. Neither navigation nor rendering needs the network,
//! the Keychain, or a token file to identify an offline server.
mod credentials;

pub use credentials::{SavedRemote, file_token, profile_path, read_private};

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ProbeError;
use crate::client::probe_url;
use crate::persistence::{
    clear_service_binding_at, default_app_settings_path, default_service_bindings_path,
    write_json_atomically,
};

/// Identifies a local configuration, independent of remote identity and of
/// the lifetime of any socket. The built-in daemon has a single reserved key.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(transparent)]
pub struct ServerKey(Uuid);

impl ServerKey {
    pub const LOCAL: Self = Self(Uuid::nil());

    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for ServerKey {
    fn default() -> Self {
        Self::new()
    }
}

impl std::str::FromStr for ServerKey {
    type Err = uuid::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse().map(Self)
    }
}

impl std::fmt::Display for ServerKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Clone)]
enum Source {
    Environment(String),
    Named { name: String, path: PathBuf },
}

/// Public metadata for a profile stored in `server-profiles.json`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfileSummary {
    pub key: ServerKey,
    pub slot: String,
    pub address: String,
    pub display_name: Option<String>,
    pub instance_id: Option<Uuid>,
    pub store_id: Option<Uuid>,
    pub is_named: bool,
}

/// Deliberately neither serializable nor printable. A named credential remains
/// a reference until a connection is requested.
#[derive(Clone)]
pub struct RemoteProfile {
    pub key: ServerKey,
    pub address: String,
    pub instance_id: Option<Uuid>,
    pub store_id: Option<Uuid>,
    observed_pins: Arc<Mutex<(Option<Uuid>, Option<Uuid>)>>,
    display_name: Option<String>,
    source: Source,
    index: PathBuf,
    bindings: Option<PathBuf>,
}

fn index_path() -> PathBuf {
    default_app_settings_path().with_file_name("server-profiles.json")
}

impl RemoteProfile {
    pub fn named(name: &str) -> Result<Self> {
        Self::named_with_bindings(
            name,
            profile_path(name)?,
            index_path(),
            Some(default_service_bindings_path()),
        )
    }

    pub fn list() -> Result<Vec<ProfileSummary>> {
        Self::list_at(&index_path())
    }

    fn list_at(index: &Path) -> Result<Vec<ProfileSummary>> {
        let records = read_records_locked(index)?;
        Ok(records
            .into_iter()
            .map(|(slot, record)| {
                let is_named = !slot.contains("://");
                ProfileSummary {
                    key: record.key,
                    slot,
                    address: record.address,
                    display_name: record.display_name,
                    instance_id: record.instance_id,
                    store_id: record.store_id,
                    is_named,
                }
            })
            .collect())
    }

    #[cfg(test)]
    fn named_at(name: &str, path: PathBuf, index: PathBuf) -> Result<Self> {
        Self::named_with_bindings(name, path, index, None)
    }

    fn named_with_bindings(
        name: &str,
        path: PathBuf,
        index: PathBuf,
        bindings: Option<PathBuf>,
    ) -> Result<Self> {
        // The CLI name is a stable credential reference, independent of the
        // display label. Repointing it retires its old key and pins.
        let record = update_record(&index, name, |old| {
            let saved = SavedRemote::read(&path)?;
            let address = probe_url(&saved.address)?.to_string();
            let mut record = old
                .filter(|entry| entry.address == address)
                .unwrap_or_else(|| Record::new(address));
            record.merge_config(&saved)?;
            Ok(record)
        })?;
        Ok(Self {
            key: record.key,
            address: record.address,
            instance_id: record.instance_id,
            store_id: record.store_id,
            observed_pins: Arc::new(Mutex::new((record.instance_id, record.store_id))),
            display_name: record.display_name,
            source: Source::Named {
                name: name.into(),
                path,
            },
            index,
            bindings,
        })
    }

    pub fn environment(address: &str, token: String) -> Result<Self> {
        Self::environment_with_bindings(
            address,
            token,
            index_path(),
            Some(default_service_bindings_path()),
        )
    }

    #[cfg(test)]
    fn environment_at(address: &str, token: String, index: PathBuf) -> Result<Self> {
        Self::environment_with_bindings(address, token, index, None)
    }

    fn environment_with_bindings(
        address: &str,
        token: String,
        index: PathBuf,
        bindings: Option<PathBuf>,
    ) -> Result<Self> {
        ensure!(!token.is_empty(), ProbeError::Authentication);
        let address = probe_url(address)?.to_string();
        // An environment endpoint has no alias. A URL cannot be a legal CLI
        // name. Rotating its token never creates a new workspace.
        let record = update_record(&index, &address, |old| {
            Ok(old.unwrap_or_else(|| Record::new(address.clone())))
        })?;
        ensure!(record.address == address, ProbeError::InstanceMismatch);
        Ok(Self {
            key: record.key,
            address,
            instance_id: None,
            store_id: None,
            observed_pins: Arc::new(Mutex::new((None, None))),
            display_name: record.display_name,
            source: Source::Environment(token),
            index,
            bindings,
        })
    }

    pub fn pins(&self) -> (Option<Uuid>, Option<Uuid>) {
        *self.observed_pins.lock()
    }

    fn slot(&self) -> &str {
        match &self.source {
            Source::Environment(_) => &self.address,
            Source::Named { name, .. } => name,
        }
    }

    pub fn display_name(&self) -> &str {
        self.display_name.as_deref().unwrap_or_else(|| self.slot())
    }

    /// Rename the client label without changing the CLI filename or the
    /// Keychain account. Empty input restores the default label.
    pub fn rename(&mut self, alias: &str) -> Result<()> {
        let alias = alias.trim();
        ensure!(
            !alias.chars().any(char::is_control),
            "invalid profile label"
        );
        let record = update_record(&self.index, self.slot(), |old| {
            let mut record = self.current_record(old)?;
            record.display_name = (!alias.is_empty()).then(|| alias.to_owned());
            Ok(record)
        })?;
        self.display_name = record.display_name;
        Ok(())
    }

    /// Retire the desktop routing key after disconnecting. This operation
    /// never removes a CLI credential, changes the daemon or edits its data.
    /// When no remaining profile still targets this canonical address, its
    /// address->instance binding is also cleared so a rebuilt host can be
    /// explicitly re-trusted. A delayed request for an older binding cannot
    /// remove its successor.
    pub fn forget(self) -> Result<()> {
        let mut address_still_referenced = false;
        edit_record_with_all(&self.index, self.slot(), |old, all| {
            self.current_record(old)?;
            address_still_referenced = all
                .iter()
                .any(|(slot, entry)| slot != self.slot() && entry.address == self.address);
            Ok(None)
        })?;
        if !address_still_referenced && let Some(bindings) = &self.bindings {
            clear_service_binding_at(bindings, &self.address)?;
        }
        Ok(())
    }

    fn current_record(&self, old: Option<Record>) -> Result<Record> {
        let record = old.ok_or(ProbeError::InstanceMismatch)?;
        ensure!(
            record.key == self.key && record.address == self.address,
            ProbeError::InstanceMismatch
        );
        Ok(record)
    }

    pub fn secret(&self) -> Result<String> {
        match &self.source {
            Source::Environment(token) => Ok(token.clone()),
            Source::Named { name, path } => {
                let saved = SavedRemote::read(path)?;
                ensure!(
                    probe_url(&saved.address)?.as_str() == self.address,
                    ProbeError::InstanceMismatch
                );
                let (instance_id, store_id) = self.pins();
                check_pin(saved.instance_id, instance_id, ProbeError::InstanceMismatch)?;
                check_pin(saved.store_id, store_id, ProbeError::StoreMismatch)?;
                saved.secret(name)
            }
        }
    }

    /// Only after authentication, management/worker agreement and a successful
    /// settings read. A stale connection cannot pin a replacement alias.
    pub fn bind(
        &self,
        instance_id: Option<Uuid>,
        store_id: Option<Uuid>,
    ) -> Result<(), ProbeError> {
        let Source::Named { name, path } = &self.source else {
            // An explicit launch with environment credentials may select a
            // different standalone database. Its store pin lives in the
            // supervisor. Managed address bindings still apply.
            return Ok(());
        };
        let record = update_record(&self.index, name, |old| {
            let mut record = self.current_record(old)?;
            let saved = SavedRemote::read(path)?;
            ensure!(
                probe_url(&saved.address)?.as_str() == record.address,
                ProbeError::InstanceMismatch
            );
            record.merge_config(&saved)?;
            check_pin(record.instance_id, instance_id, ProbeError::InstanceMismatch)?;
            check_pin(record.store_id, store_id, ProbeError::StoreMismatch)?;
            record.instance_id = instance_id;
            record.store_id = store_id;
            Ok(record)
        })
        .map_err(|error| {
            error
                .downcast::<ProbeError>()
                .unwrap_or(ProbeError::InvalidResponse)
        })?;
        *self.observed_pins.lock() = (record.instance_id, record.store_id);
        Ok(())
    }
}

fn check_pin(
    expected: Option<Uuid>,
    observed: Option<Uuid>,
    error: ProbeError,
) -> Result<(), ProbeError> {
    if observed.is_some_and(|id| id.is_nil()) || expected.is_some() && expected != observed {
        return Err(error);
    }
    Ok(())
}

/// Only public connection metadata belongs in the index. Keep it separate
/// from app preferences and from legacy credential-bearing configuration.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Record {
    key: ServerKey,
    address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    instance_id: Option<Uuid>,
    store_id: Option<Uuid>,
}

impl Record {
    fn new(address: String) -> Self {
        Self {
            key: ServerKey::new(),
            address,
            display_name: None,
            instance_id: None,
            store_id: None,
        }
    }

    fn merge_config(&mut self, saved: &SavedRemote) -> Result<(), ProbeError> {
        let instance = self.instance_id.or(saved.instance_id);
        let store = self.store_id.or(saved.store_id);
        check_pin(saved.instance_id, instance, ProbeError::InstanceMismatch)?;
        check_pin(saved.store_id, store, ProbeError::StoreMismatch)?;
        self.instance_id = instance;
        self.store_id = store;
        Ok(())
    }
}

fn read_records_locked(path: &Path) -> Result<BTreeMap<String, Record>> {
    if !path.try_exists()? {
        return Ok(BTreeMap::new());
    }
    fs::create_dir_all(path.parent().context("missing profile directory")?)?;
    let mut options = File::options();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let lock = options.open(path.with_extension("lock"))?;
    lock.lock()?;
    let records: BTreeMap<String, Record> = match fs::read(path) {
        Ok(data) => serde_json::from_slice(&data)
            .map_err(|_| anyhow::anyhow!("invalid server profile index"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => return Err(error.into()),
    };
    let mut keys = HashSet::from([ServerKey::LOCAL]);
    ensure!(
        records.values().all(|entry| keys.insert(entry.key)),
        "duplicate server key"
    );
    Ok(records)
}

// Serialize read/modify/write across processes as well as supervisors. Atomic
// replacement alone would still lose another profile's concurrently added pin.
fn update_record(
    path: &Path,
    slot: &str,
    update: impl FnOnce(Option<Record>) -> Result<Record>,
) -> Result<Record> {
    edit_record_with_all(path, slot, |old, _| update(old).map(Some))?
        .context("missing updated profile")
}

fn edit_record_with_all(
    path: &Path,
    slot: &str,
    update: impl FnOnce(Option<Record>, &BTreeMap<String, Record>) -> Result<Option<Record>>,
) -> Result<Option<Record>> {
    fs::create_dir_all(path.parent().context("missing profile directory")?)?;
    let mut options = File::options();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let lock = options.open(path.with_extension("lock"))?;
    lock.lock()?;
    let mut records: BTreeMap<String, Record> = match fs::read(path) {
        Ok(data) => serde_json::from_slice(&data)
            .map_err(|_| anyhow::anyhow!("invalid server profile index"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => return Err(error.into()),
    };
    let mut keys = HashSet::from([ServerKey::LOCAL]);
    ensure!(
        records.values().all(|entry| keys.insert(entry.key)),
        "duplicate server key"
    );
    let current = records.get(slot).cloned();
    let next = update(current.clone(), &records)?;
    if current != next {
        if let Some(record) = &next {
            records.insert(slot.to_owned(), record.clone());
        } else {
            records.remove(slot);
        }
        write_json_atomically(path, &records)?;
    }
    Ok(next)
}

#[cfg(test)]
mod tests;
