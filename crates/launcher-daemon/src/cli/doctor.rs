use launcher_core::{DaemonSettings, command_env, host_health};
use launcher_manager::{Config, Selection, read_private, storage, updates};
use launcher_protocol::model::ProviderKind;
use serde_json::{Value, json};
use std::{fs, path::Path};

pub(super) fn report(name: &str, root: &Path, config: &Config, selection: &Selection) -> Value {
    let data = root.join("data");
    let directory_ok = data.symlink_metadata().is_ok_and(|m| m.is_dir());
    let present = directory_ok
        && data
            .join("app.db")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file());
    let database = if present {
        host_health::database_health(&data).unwrap_or_else(|_| json!({"state":"unverified"}))
    } else {
        json!({"state":"missingOrUnsafe"})
    };
    let settings: Option<DaemonSettings> = directory_ok
        .then(|| {
            let path = data.join("settings.json");
            match path.symlink_metadata() {
                Ok(m) if m.is_file() => serde_json::from_slice(&fs::read(path).ok()?).ok(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    Some(DaemonSettings::default())
                }
                _ => None,
            }
        })
        .flatten();
    // Never execute a provider, start a sign-in flow, or dump its configuration.
    let providers: Vec<_> = ProviderKind::ALL
        .into_iter()
        .map(|provider| {
            let override_path = settings
                .as_ref()
                .and_then(|s| s.provider_binary_overrides.get(&provider));
            let path = match override_path {
                Some(p) => command_env::resolve_binary_override(p),
                None => command_env::find_executable(provider.command()),
            };
            json!({
                "provider":provider, "installed":path.is_some(), "path":path,
                "disabled":settings.as_ref().map(|s| s.disabled_providers.contains(&provider)),
                "authentication":"notProbed"
            })
        })
        .collect();
    let update = match root.join("updates/journal.json").try_exists() {
        Ok(false) => json!({"state":"idle"}),
        Ok(true) => {
            updates::get(root, None, None).unwrap_or_else(|_| json!({"state":"needsRecovery"}))
        }
        Err(_) => json!({"state":"needsRecovery"}),
    };
    let token = root.join("token");
    let token_ok = read_private(&token)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .is_some_and(|s| {
            let raw = s.trim_end_matches(['\r', '\n']);
            raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit())
        });
    let available = storage::available_bytes(root);
    json!({
        "schema":1,"instance":name,"instanceId":config.instance_id,"root":root,
        "selectedVersion":selection.version,"selectedBuildId":selection.build_id,
        "componentsVerified":true,"address":config.bind,"tls":config.tls_cert.is_some(),
        "databasePresent":present,"database":database,"dataDirectoryVerified":directory_ok,
        "tokenFile":token,"credentialVerified":token_ok,"settingsVerified":settings.is_some(),
        "availableBytes":available,"git":command_env::find_executable("git"),"providers":providers,
        "update":update,"trustConfigured":root.join("updates/trust.json").is_file()
    })
}
