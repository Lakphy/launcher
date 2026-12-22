use anyhow::Result;
use serde_json::Value;
use std::{fs, process::Command};
use uuid::Uuid;

#[test]
fn startup_failure_is_flushed_to_the_instance_without_private_data() -> Result<()> {
    let root = std::env::temp_dir().join(format!("private-instance-{}", Uuid::new_v4()));
    fs::create_dir(&root)?;
    let selection = root.join("current.json");
    fs::write(&selection, br#"{"private-selection-name":true}"#)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&selection, fs::Permissions::from_mode(0o600))?;
    }
    let output = Command::new(env!("CARGO_BIN_EXE_launcher-manager"))
        .env("LAUNCHER_LOG_ERROR_DETAILS", "1")
        .arg("--instance-root")
        .arg(&root)
        .output()?;
    let records = fs::read_dir(root.join("logs/manager"))?
        .next()
        .expect("manager log segment")?;
    let text = fs::read_to_string(records.path())?;
    fs::remove_dir_all(&root)?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!text.contains("private-selection-name"));
    assert!(!text.contains("private-instance-"));
    let events = text
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<Value>, _>>()?;
    assert!(events.iter().all(|e| e["process"] == "manager"));
    assert!(events.iter().any(|e| e["name"] == "manager.failed"
        && e["level"] == "error"
        && e["operation"] == "verify_release"
        && e["cause"] == "invalid_json"
        && e.get("error_excerpt").is_none()));
    assert!(events.iter().any(|e| e["name"] == "process.stop"));
    Ok(())
}
