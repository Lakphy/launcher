//! Device-local routing identity and credentials. Resolve profiles during
//! startup or on a worker. Neither navigation nor rendering needs the network,
//! the Keychain, or a token file to identify an offline server.
mod credentials;

pub use credentials::{SavedRemote, file_token, profile_path, read_private};

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ProbeError;
use crate::client::probe_url;
use crate::persistence::{default_app_settings_path, write_json_atomically};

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

/// Deliberately neither serializable nor printable. A named credential remains
/// a reference until a connection is requested.
#[derive(Clone)]
pub struct RemoteProfile {
    pub key: ServerKey,
    pub address: String,
    pub instance_id: Option<Uuid>,
    pub store_id: Option<Uuid>,
    display_name: Option<String>,
    source: Source,
    index: PathBuf,
}

fn index_path() -> PathBuf {
    default_app_settings_path().with_file_name("server-profiles.json")
}

impl RemoteProfile {
    pub fn named(name: &str) -> Result<Self> {
        Self::named_at(name, profile_path(name)?, index_path())
    }

    fn named_at(name: &str, path: PathBuf, index: PathBuf) -> Result<Self> {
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
            display_name: record.display_name,
            source: Source::Named {
                name: name.into(),
                path,
            },
            index,
        })
    }

    pub fn environment(address: &str, token: String) -> Result<Self> {
        Self::environment_at(address, token, index_path())
    }

    fn environment_at(address: &str, token: String, index: PathBuf) -> Result<Self> {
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
            display_name: record.display_name,
            source: Source::Environment(token),
            index,
        })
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
    /// A delayed request for an older binding cannot remove its successor.
    pub fn forget(self) -> Result<()> {
        edit_record(&self.index, self.slot(), |old| {
            self.current_record(old)?;
            Ok(None)
        })?;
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
                check_pin(saved.instance_id, self.instance_id)?;
                check_pin(saved.store_id, self.store_id)?;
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
        update_record(&self.index, name, |old| {
            let mut record = self.current_record(old)?;
            let saved = SavedRemote::read(path)?;
            ensure!(
                probe_url(&saved.address)?.as_str() == record.address,
                ProbeError::InstanceMismatch
            );
            record.merge_config(&saved)?;
            check_pin(record.instance_id, instance_id)?;
            check_pin(record.store_id, store_id)?;
            record.instance_id = instance_id;
            record.store_id = store_id;
            Ok(record)
        })
        .map(|_| ())
        .map_err(|error| {
            error
                .downcast::<ProbeError>()
                .unwrap_or(ProbeError::InvalidResponse)
        })
    }
}

fn check_pin(expected: Option<Uuid>, observed: Option<Uuid>) -> Result<(), ProbeError> {
    if observed.is_some_and(|id| id.is_nil()) || expected.is_some() && expected != observed {
        return Err(ProbeError::InstanceMismatch);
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
        check_pin(saved.instance_id, instance)?;
        check_pin(saved.store_id, store)?;
        self.instance_id = instance;
        self.store_id = store;
        Ok(())
    }
}

// Serialize read/modify/write across processes as well as supervisors. Atomic
// replacement alone would still lose another profile's concurrently added pin.
fn update_record(
    path: &Path,
    slot: &str,
    update: impl FnOnce(Option<Record>) -> Result<Record>,
) -> Result<Record> {
    edit_record(path, slot, |old| update(old).map(Some))?.context("missing updated profile")
}

fn edit_record(
    path: &Path,
    slot: &str,
    update: impl FnOnce(Option<Record>) -> Result<Option<Record>>,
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
    let current = records.get(slot);
    let next = update(current.cloned())?;
    if current != next.as_ref() {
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
