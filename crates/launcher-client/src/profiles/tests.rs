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
    let mismatch = Err(ProbeError::InstanceMismatch);
    assert_eq!(concurrent.bind(instance, Some(Uuid::new_v4())), mismatch);
    assert_eq!(first.bind(instance, None), mismatch);
    assert_eq!(first.bind(None, store), mismatch);
    let loaded = files.named("home")?;
    assert_eq!(loaded.store_id, store);
    assert_eq!(loaded.key, first.key);
    // Repointing the same alias must also retire a late first-use result.
    files.configure("home", "wss://other.example", None);
    assert_eq!(first.bind(instance, store), mismatch);
    let new = files.named("home")?;
    assert_ne!(new.key, first.key);
    assert_eq!((new.instance_id, new.store_id), (None, None));
    assert_eq!(first.bind(instance, store), mismatch);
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
