//! All authenticated principals have identical permissions. Persist only
//! digests of random device credentials and single-use pairing secrets.
use anyhow::{Context, Result, bail, ensure};
use launcher_client::web_password::WebPassword;
use launcher_manager::read_private;
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use tokio::sync::{Semaphore, watch};
use uuid::Uuid;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn hash(secret: &str) -> String {
    digest(&SHA256, secret.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn equal(a: &str, b: &str) -> bool {
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn validate(secret: &str) -> Result<()> {
    ensure!(
        secret.len() == 64 && secret.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalidCredential"
    );
    Ok(())
}

pub fn private_write(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().context("invalid storage path")?;
    let temp = parent.join(format!(".{}.tmp", Uuid::new_v4()));
    let mut options = fs::File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    let result = (|| -> Result<()> {
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        #[cfg(unix)]
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[derive(Clone, Serialize, Deserialize)]
struct Device {
    id: Uuid,
    digest: String,
    created: u64,
    expires: Option<u64>,
    parent: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Invite {
    digest: String,
    expires: u64,
    issuer: String,
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Registry {
    devices: Vec<Device>,
    invites: Vec<Invite>,
}

struct State {
    primary: String,
    web: Option<(WebPassword, String)>,
    records: Registry,
}

#[derive(Clone)]
pub struct Identity {
    pub id: String,
    pub expires: Option<u64>,
}

impl State {
    fn is_root(&self, id: &str) -> bool {
        equal(id, &self.primary) || self.web.as_ref().is_some_and(|(_, tag)| equal(id, tag))
    }

    // Remembered sessions can only descend from a long-lived credential.
    // Checking the parent on every authentication also covers a crash between
    // the atomic token replacement and compacting obsolete device records.
    fn live(&self, device: &Device) -> bool {
        device.expires.is_none_or(|t| t > now()) && self.parent_valid(device)
    }

    fn parent_valid(&self, device: &Device) -> bool {
        device.parent.as_ref().is_none_or(|parent| {
            self.is_root(parent)
                || self.records.devices.iter().any(|d| {
                    d.parent.is_none() && d.expires.is_none() && d.id.to_string() == *parent
                })
        })
    }

    // Expiry ends login. A confirmed operation remains authorized until
    // its issuing device (or the credential it descended from) is revoked.
    fn reservation_valid(&self, id: &str) -> bool {
        self.is_root(id)
            || self
                .records
                .devices
                .iter()
                .any(|d| d.id.to_string() == id && self.parent_valid(d))
    }

    fn compact(&self, records: &mut Registry, reservation: Option<&str>) {
        records.devices.retain(|d| {
            self.live(d)
                || (reservation.is_some_and(|id| d.id.to_string() == id) && self.parent_valid(d))
        });
    }

    fn valid(&self, id: &str) -> bool {
        self.is_root(id)
            || self
                .records
                .devices
                .iter()
                .any(|d| d.id.to_string() == id && self.live(d))
    }

    fn identify(&self, token: &str) -> Option<Identity> {
        let key = hash(token);
        if equal(&self.primary, &key) {
            return Some(Identity {
                id: self.primary.clone(),
                expires: None,
            });
        }
        self.records
            .devices
            .iter()
            .find(|d| equal(&d.digest, &key) && self.live(d))
            .map(|d| Identity {
                id: d.id.to_string(),
                expires: d.expires,
            })
    }
}

pub struct Access {
    root: PathBuf,
    state: Mutex<State>,
    changes: watch::Sender<u64>,
    password_checks: Semaphore,
}

impl Access {
    pub fn load(root: &Path) -> Result<Arc<Self>> {
        let token = String::from_utf8(read_private(&root.join("token"))?)?;
        let token = token.trim_end_matches(['\r', '\n']);
        validate(token)?;
        let read = |name: &str| -> Result<Option<Vec<u8>>> {
            let path = root.join(name);
            match fs::symlink_metadata(&path) {
                Ok(_) => Ok(Some(read_private(&path)?)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            }
        };
        let records = read("devices.json")?
            .map(|s| serde_json::from_slice(&s))
            .transpose()?
            .unwrap_or_default();
        let web = read("web-verifier.json")?
            .map(|s| {
                serde_json::from_slice(&s).map(|verifier| {
                    (
                        verifier,
                        format!("web-{}", hash(&String::from_utf8_lossy(&s))),
                    )
                })
            })
            .transpose()?;
        Ok(Arc::new(Self {
            root: root.to_owned(),
            state: Mutex::new(State {
                primary: hash(token),
                web,
                records,
            }),
            changes: watch::channel(0).0,
            password_checks: Semaphore::new(3),
        }))
    }

    pub fn watch(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub async fn identify(
        self: &Arc<Self>,
        token: String,
        allow_password: bool,
    ) -> Option<Identity> {
        if token.is_empty() || token.len() > 4096 {
            return None;
        }
        // A normal token lookup is a bounded in-memory digest comparison.
        // A credential update may hold the lock across fsync. Never wait
        // behind it on the single-threaded network runtime.
        if let Ok(state) = self.state.try_lock() {
            let identity = state.identify(&token);
            if identity.is_some() || !allow_password || state.web.is_none() {
                return identity;
            }
        }
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let (web, tag) = {
                let state = this.state.lock().ok()?;
                if let Some(user) = state.identify(&token) {
                    return Some(user);
                }
                if !allow_password {
                    return None;
                }
                state.web.clone()?
            };
            let _permit = this.password_checks.try_acquire().ok()?;
            web.matches(&token).then(|| Identity {
                id: tag,
                expires: None,
            })
        })
        .await
        .ok()
        .flatten()
    }

    pub fn valid(&self, id: &str) -> bool {
        self.state.lock().is_ok_and(|s| s.valid(id))
    }

    pub fn reservation_valid(&self, id: &str) -> bool {
        self.state.lock().is_ok_and(|s| s.reservation_valid(id))
    }

    pub async fn revoked(self: Arc<Self>, mut signal: watch::Receiver<u64>, identity: Identity) {
        loop {
            let left = identity
                .expires
                .map(|t| t.saturating_sub(now()))
                .unwrap_or(86400);
            if left == 0 {
                return;
            }
            let valid = self.state.try_lock().ok().map(|s| s.valid(&identity.id));
            let still_valid = match valid {
                Some(v) => v,
                None => {
                    let this = self.clone();
                    let id = identity.id.clone();
                    tokio::task::spawn_blocking(move || this.valid(&id))
                        .await
                        .unwrap_or(false)
                }
            };
            if !still_valid {
                return;
            }
            tokio::select! {
                result=signal.changed()=> if result.is_err(){return;},
                _=tokio::time::sleep(std::time::Duration::from_secs(left))=>{}
            }
        }
    }

    fn update<T>(&self, mutate: impl FnOnce(&State, &mut Registry) -> Result<T>) -> Result<T> {
        // Read the journal before taking the credential lock. A damaged
        // journal must not prevent explicit revocation.
        let owner = crate::coordinator::active_owner(&self.root);
        let mut state = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("credentialsUnavailable"))?;
        let mut records = state.records.clone();
        if let Ok(owner) = owner {
            state.compact(&mut records, owner.as_deref());
        }
        records
            .invites
            .retain(|i| i.expires > now() && state.valid(&i.issuer));
        let value = mutate(&state, &mut records)?;
        ensure!(
            records.devices.len() <= 48 && records.invites.len() <= 12,
            "deviceLimit"
        );
        let data = serde_json::to_vec(&records)?;
        ensure!(data.len() <= 16384, "deviceLimit");
        private_write(&self.root.join("devices.json"), &data)?;
        state.records = records;
        Ok(value)
    }

    pub fn invite(&self, user: &Identity, code: &str) -> Result<Value> {
        validate(code)?;
        self.update(|state, r| {
            ensure!(state.valid(&user.id), "unauthorized");
            let expires = now() + 300;
            let digest = hash(code);
            ensure!(
                !r.invites.iter().any(|i| i.digest == digest),
                "inviteConflict"
            );
            r.invites.push(Invite {
                digest,
                expires,
                issuer: user.id.clone(),
            });
            Ok(json!({"expiresAt":expires}))
        })
    }

    pub fn redeem(&self, code: &str, credential: &str) -> Result<Value> {
        validate(code)?;
        validate(credential)?;
        self.update(|state, r| {
            let code = hash(code);
            let index = r
                .invites
                .iter()
                .position(|i| equal(&i.digest, &code))
                .context("unauthorized")?;
            r.invites.remove(index);
            ensure!(state.identify(credential).is_none(), "credentialConflict");
            let id = Uuid::new_v4();
            r.devices.push(Device {
                id,
                digest: hash(credential),
                created: now(),
                expires: None,
                parent: None,
            });
            Ok(json!({"deviceId":id}))
        })
    }

    pub fn remember(&self, user: &Identity) -> Result<String> {
        self.update(|state, r| {
            ensure!(state.valid(&user.id), "unauthorized");
            ensure!(user.expires.is_none(), "unauthorized");
            let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            let id = Uuid::new_v4();
            r.devices.push(Device {
                id,
                digest: hash(&token),
                created: now(),
                expires: Some(now() + 30 * 86400),
                parent: Some(user.id.clone()),
            });
            Ok(token)
        })
    }

    pub fn list(&self, user: &Identity) -> Result<Value> {
        let s = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("credentialsUnavailable"))?;
        ensure!(s.valid(&user.id), "unauthorized");
        let records=s.records.devices.iter().filter(|d|s.live(d)).map(|d|json!({
            "deviceId":d.id, "createdAt":d.created,"expiresAt":d.expires,"current":d.id.to_string()==user.id,
            "kind": if d.expires.is_some(){"web"}else{"paired"}
        })).collect::<Vec<_>>();
        Ok(json!({"devices":records}))
    }

    pub fn revoke(&self, user: &Identity, id: Uuid) -> Result<Value> {
        let value = self.update(|s, r| {
            ensure!(s.valid(&user.id), "unauthorized");
            let id_text = id.to_string();
            r.devices
                .retain(|d| d.id != id && d.parent.as_ref() != Some(&id_text));
            r.invites.retain(|i| i.issuer != id_text);
            Ok(json!({"deviceId":id,"revoked":true}))
        })?;
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
        Ok(value)
    }

    pub fn rotate(&self, user: &Identity, token: &str) -> Result<Value> {
        validate(token)?;
        let mut s = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("credentialsUnavailable"))?;
        if !s.valid(&user.id) {
            bail!("unauthorized");
        }
        ensure!(s.identify(token).is_none(), "credentialConflict");
        private_write(&self.root.join("token"), token.as_bytes())?;
        s.primary = hash(token);
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
        Ok(json!({"rotated":true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_expiry_ends_login_while_revocation_also_ends_the_reservation() {
        let ticket = Uuid::new_v4();
        let id = ticket.to_string();
        let mut state = State {
            primary: hash("primary"),
            web: None,
            records: Registry::default(),
        };
        state.records.devices.push(Device {
            id: ticket,
            digest: hash("ticket"),
            created: 0,
            expires: Some(0),
            parent: Some(state.primary.clone()),
        });
        assert!(state.identify("ticket").is_none());
        assert!(!state.valid(&id));
        assert!(state.reservation_valid(&id));
        let mut retained = state.records.clone();
        state.compact(&mut retained, Some(&id));
        assert_eq!(retained.devices.len(), 1);
        state.compact(&mut retained, None);
        assert!(retained.devices.is_empty());
        state.primary = hash("rotated");
        assert!(!state.reservation_valid(&id));
        state.primary = hash("primary");
        state.records.devices.clear();
        assert!(!state.reservation_valid(&id));
    }
}
