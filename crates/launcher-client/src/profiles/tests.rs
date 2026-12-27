use super::*;
use serde_json::json;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("launcher-profiles-{}", Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn index(&self) -> PathBuf {
        self.0.join("index.json")
    }

    fn configure(&self, name: &str, address: &str, instance: Option<Uuid>) {
        // A pre-migration file. The token doesn't need to exist yet.
        let data = json!({
            "address": address, "instanceId": instance, "tokenFile": self.0.join("token")
        });
        write_json_atomically(&self.0.join(name), &data).unwrap();
    }

    fn named(&self, name: &str) -> Result<RemoteProfile> {
        RemoteProfile::named_at(name, self.0.join(name), self.index())
    }

    fn env(&self, address: &str, token: &str) -> Result<RemoteProfile> {
        RemoteProfile::environment_at(address, token.into(), self.index())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn offline_keys_are_independent_of_credentials_and_display_format() -> Result<()> {
    let files = Fixture::new();
    let address = "127.0.0.1:9001";
    files.configure("a", address, None);
    files.configure("b", address, None);
    let named = files.named("a")?;
    assert!(named.secret().is_err());
    let env = files.env(address, "first-secret")?;
    let other = files.env("127.0.0.1:9002", "first-secret")?;
    let keys = [
        ServerKey::LOCAL,
        named.key,
        files.named("b")?.key,
        env.key,
        other.key,
    ];
    assert_eq!(HashSet::from(keys).len(), keys.len());
    env.bind(None, Some(Uuid::new_v4()))?;
    let rotated = files.env("ws://127.0.0.1:9001/v1", "second-secret")?;
    assert_eq!(rotated.key, env.key);
    assert_eq!(rotated.store_id, None);
    assert_eq!(rotated.secret()?, "second-secret");
    assert_eq!(files.named("a")?.key, named.key);
    let index = fs::read_to_string(files.index())?;
    assert!(!index.contains("secret") && !index.contains("token"));
    Ok(())
}

#[test]
fn relabeling_preserves_keys_pins_and_credential_references() -> Result<()> {
    let files = Fixture::new();
    let instance = Some(Uuid::new_v4());
    let store = Some(Uuid::new_v4());
    files.configure("office", "wss://home.example", instance);
    let before = fs::read(files.0.join("office"))?;
    let mut original = files.named("office")?;
    original.bind(instance, store)?;
    original.rename("办公室")?;
    let reloaded = files.named("office")?;
    assert_eq!(reloaded.display_name(), "办公室");
    assert_eq!(reloaded.key, original.key);
    assert_eq!(reloaded.store_id, store);
    assert_eq!(reloaded.instance_id, instance);
    assert_eq!(fs::read(files.0.join("office"))?, before);
    files.configure("office", "wss://new.example", None);
    let replacement = files.named("office")?;
    assert_eq!(replacement.display_name(), "office");
    assert!(original.rename("stale").is_err());
    Ok(())
}

#[test]
fn named_pins_survive_restart_and_cannot_be_overwritten_or_downgraded() -> Result<()> {
    let files = Fixture::new();
    let instance = Some(Uuid::new_v4());
    let store = Some(Uuid::new_v4());
    files.configure("home", "wss://home.example", instance);
    let first = files.named("home")?;
    let concurrent = files.named("home")?;
    assert_eq!(first.instance_id, instance);
    first.bind(instance, store)?;
    assert_eq!(first.pins(), (instance, store));
    assert_eq!(
        concurrent.bind(instance, Some(Uuid::new_v4())),
        Err(ProbeError::StoreMismatch)
    );
    assert_eq!(first.bind(instance, None), Err(ProbeError::StoreMismatch));
    assert_eq!(first.bind(None, store), Err(ProbeError::InstanceMismatch));
    let loaded = files.named("home")?;
    assert_eq!(loaded.store_id, store);
    assert_eq!(loaded.key, first.key);
    // Repointing the same alias must also retire a late first-use result.
    files.configure("home", "wss://other.example", None);
    assert_eq!(first.bind(instance, store), Err(ProbeError::InstanceMismatch));
    let new = files.named("home")?;
    assert_ne!(new.key, first.key);
    assert_eq!((new.instance_id, new.store_id), (None, None));
    assert_eq!(first.bind(instance, store), Err(ProbeError::InstanceMismatch));
    Ok(())
}

#[test]
fn invalid_index_cannot_silently_allocate_new_keys_or_replace_pins() -> Result<()> {
    let files = Fixture::new();
    let address = "wss://home.example";
    let record = Record::new(address.to_string());
    for value in [
        json!({"a": record, "b": record}),
        json!({"a": {"key": null}}),
    ] {
        write_json_atomically(&files.index(), &value)?;
        assert!(files.env(address, "never-logged").is_err());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(files.index())?)?,
            value
        );
    }
    Ok(())
}

#[test]
fn saved_credentials_keep_cli_file_checks_and_stay_out_of_json() -> Result<()> {
    let files = Fixture::new();
    let token = files.0.join("token");
    let path = files.0.join("saved");
    let profile = SavedRemote {
        address: "wss://home.example".into(),
        instance_id: None,
        store_id: Some(Uuid::new_v4()),
        token_file: Some(token.clone()),
    };
    profile.write("saved", &path, "never-logged")?;
    assert!(!fs::read_to_string(&path)?.contains("never-logged"));
    assert_eq!(files.named("saved")?.store_id, profile.store_id);
    fs::write(&token, "never-logged\r\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        fs::set_permissions(&token, fs::Permissions::from_mode(0o644))?;
        assert!(file_token(&token).is_err());
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600))?;
        let link = files.0.join("link");
        symlink(&token, &link)?;
        assert!(file_token(&link).is_err());
    }
    let named = files.named("saved")?;
    assert_eq!(named.secret()?, "never-logged");
    fs::write(&token, "one\ntwo")?;
    assert!(named.secret().is_err());
    fs::write(&token, [b'x'; 16_385])?;
    assert!(named.secret().is_err());
    assert!(file_token(Path::new("relative")).is_err());
    assert!(profile_path("../outside").is_err());
    Ok(())
}

#[test]
fn forgetting_retires_one_route_without_deleting_a_shared_credential() -> Result<()> {
    let files = Fixture::new();
    files.configure("office", "wss://office.example", None);
    let original = files.named("office")?;
    let other = files.env("wss://home.example", "other")?;
    let credential = fs::read(files.0.join("office"))?;
    original.clone().forget()?;
    assert_eq!(fs::read(files.0.join("office"))?, credential);
    let reopened = files.named("office")?;
    assert_ne!(original.key, reopened.key);
    assert!(original.forget().is_err());
    assert_eq!(files.named("office")?.key, reopened.key);
    assert_eq!(files.env("wss://home.example", "other")?.key, other.key);
    Ok(())
}

#[test]
fn forgetting_clears_unused_address_binding_and_keeps_shared_ones() -> Result<()> {
    let files = Fixture::new();
    let bindings = files.0.join("remote-instances.json");
    let address = "wss://office.example";
    let instance = Uuid::new_v4();
    let canonical = probe_url(address)?.to_string();
    write_json_atomically(&bindings, &BTreeMap::from([(canonical.clone(), instance)]))?;
    files.configure("first", address, Some(instance));
    files.configure("second", address, Some(instance));
    let first = RemoteProfile::named_with_bindings(
        "first",
        files.0.join("first"),
        files.index(),
        Some(bindings.clone()),
    )?;
    let second = RemoteProfile::named_with_bindings(
        "second",
        files.0.join("second"),
        files.index(),
        Some(bindings.clone()),
    )?;
    assert_eq!(RemoteProfile::list_at(&files.index())?.len(), 2);
    // Still referenced by `second`, so the address binding stays intact.
    first.forget()?;
    let saved: BTreeMap<String, Uuid> = serde_json::from_slice(&fs::read(&bindings)?)?;
    assert_eq!(saved.get(&canonical), Some(&instance));
    // Removing the last profile for that address clears the stale binding.
    second.forget()?;
    let saved: BTreeMap<String, Uuid> = serde_json::from_slice(&fs::read(&bindings)?)?;
    assert!(!saved.contains_key(&canonical));
    Ok(())
}

#[test]
fn bind_keeps_in_memory_pins_synchronized_for_secret_checks() -> Result<()> {
    let files = Fixture::new();
    let token = files.0.join("token");
    fs::write(&token, "top-secret\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&token, fs::Permissions::from_mode(0o600))?;
    }
    let remotes_dir = files.0.join("remotes");
    let path = remotes_dir.join("office.json");
    let mut saved = SavedRemote {
        address: "wss://office.example".into(),
        instance_id: None,
        store_id: None,
        token_file: Some(token),
    };
    saved.write("office", &path, "")?;
    let profile = RemoteProfile::named_at("office", path.clone(), files.index())?;
    let store_id = Uuid::new_v4();
    profile.bind(None, Some(store_id))?;
    // Updating the saved remote on disk with the learned store_id must not
    // cause the existing in-memory RemoteProfile handle to reject secret().
    saved.store_id = Some(store_id);
    saved.write("office", &path, "")?;
    assert_eq!(profile.secret()?, "top-secret");
    assert_eq!(SavedRemote::list_names_in(&remotes_dir)?, vec!["office"]);
    SavedRemote::remove_at("office", &path)?;
    assert!(SavedRemote::list_names_in(&remotes_dir)?.is_empty());
    Ok(())
}
