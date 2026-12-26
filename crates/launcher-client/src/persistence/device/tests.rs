#[cfg(not(debug_assertions))]
use super::super::configuration_directory;
use super::*;

#[test]
fn legacy_editor_preference_is_ignored_and_dropped_on_save() {
    let settings: AppSettings =
        serde_json::from_str(r#"{"open_in_app":"zed","render_math":false}"#).unwrap();
    assert!(!settings.render_math);
    assert!(
        serde_json::to_value(settings)
            .unwrap()
            .get("open_in_app")
            .is_none()
    );
}

#[test]
fn math_rendering_defaults_on_and_persists_as_an_app_preference() {
    let defaults: AppSettings = serde_json::from_str("{}").unwrap();
    assert!(defaults.render_math);
    let mut state = DevicePreferences::default();
    assert!(state.render_math);
    state.render_math = false;
    let settings = serde_json::to_value(state.app_settings()).unwrap();
    assert_eq!(settings["render_math"], false);
    assert!(
        serde_json::to_value(state.app_state())
            .unwrap()
            .get("render_math")
            .is_none()
    );
    let restored = DevicePreferences::from_settings(serde_json::from_value(settings).unwrap());
    assert!(!restored.render_math);
}

#[test]
fn desktop_settings_paths_are_build_specific() {
    let app_settings_path = default_app_settings_path();

    #[cfg(debug_assertions)]
    {
        let state_path = default_app_state_path();
        assert_eq!(app_settings_path, state_path.with_file_name("app.json"));
    }

    #[cfg(not(debug_assertions))]
    {
        assert_eq!(
            app_settings_path,
            configuration_directory().join("app.json")
        );
    }
}

#[test]
fn legacy_app_state_defaults_sidebar_presentation() {
    let state: AppState = serde_json::from_str(r#"{"app_state_version":1}"#).unwrap();

    assert_eq!(state.sidebar_grouping, SidebarGrouping::Updated);
    assert_eq!(state.sidebar_ordering, SidebarOrdering::Newest);
    assert!(
        serde_json::to_value(state)
            .unwrap()
            .get("last_runtime_mode")
            .is_none()
    );
}

const WAIT: Duration = Duration::from_secs(5);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("launcher-prefs-{}", Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn settings(&self) -> PathBuf {
        self.0.join("app.json")
    }
    fn state(&self) -> PathBuf {
        self.0.join("state.json")
    }

    fn open(&self) -> (DeviceStore, DevicePreferences) {
        DeviceStore::open_at(self.settings(), self.state())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while !ready() {
        assert!(Instant::now() < end, "local save did not complete");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn drain(store: &mut DeviceStore, device: &DevicePreferences) -> io::Result<()> {
    let end = Instant::now() + WAIT;
    while store.in_flight.is_some() {
        assert!(Instant::now() < end, "device save did not finish");
        store.poll_saves(device)?;
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[test]
fn legacy_settings_migrate_once_without_copying_host_data() {
    let temp = Scratch::new();
    let legacy = temp.0.join("settings.json");
    fs::write(
        &legacy,
        br#"{"ui_font_size":50,"daemon_exposure":{"token":"existing"},"workspace_pins":["a"]}"#,
    )
    .unwrap();
    let (store, mut device) = temp.open();
    assert_eq!(device.ui_font_size, 24.);
    assert_eq!(device.daemon_exposure.token, "existing");
    fs::write(&legacy, b"unreadable").unwrap();
    device.sidebar_width = 377.;
    smol::block_on(store.snapshot(&device).finish()).unwrap();
    let restored = temp.open().1;
    assert_eq!(restored, device);
    for path in [temp.settings(), temp.state()] {
        let json = fs::read_to_string(path).unwrap();
        for name in [
            "workspace_pins",
            "unread_sessions",
            "pinned_repositories",
            "last_runtime_mode",
            "selected_session",
        ] {
            assert!(!json.contains(name));
        }
    }
}

#[test]
fn unchanged_device_saves_are_skipped_and_edits_coalesce_while_busy() {
    let temp = Scratch::new();
    let (mut store, mut device) = temp.open();
    store.save(&device).unwrap();
    assert!(store.in_flight.is_none());
    let writes = store.writes.clone();
    let held = writes.writer.lock();
    for step in 1..=40 {
        device.sidebar_width = 320. + step as f32;
        store.save(&device).unwrap();
    }
    assert_eq!(store.last_submitted.as_ref().unwrap().sidebar_width, 321.);
    drop(held);
    drain(&mut store, &device).unwrap();
    assert_eq!(temp.open().1.sidebar_width, 360.);
    store.save(&device).unwrap();
    assert!(store.in_flight.is_none());
}

#[test]
fn failing_to_write_settings_still_saves_layout_and_retries_latest() {
    let temp = Scratch::new();
    let (mut store, mut device) = temp.open();
    fs::remove_file(temp.settings()).unwrap();
    fs::create_dir(temp.settings()).unwrap();
    device.sidebar_width = 361.;
    store.save(&device).unwrap();
    assert!(drain(&mut store, &device).is_err());
    assert!(store.save_retry_delay().is_some());
    assert_eq!(
        read_app_state_file(&temp.state()).unwrap().sidebar_width,
        361.
    );
    fs::remove_dir(temp.settings()).unwrap();
    device.ui_font_size = 21.;
    store.retry_at = Some(Instant::now());
    store.poll_saves(&device).unwrap();
    drain(&mut store, &device).unwrap();
    assert!(store.save_retry_delay().is_none());
    assert_eq!(temp.open().1, device);
}

#[test]
fn quit_stages_both_files_even_while_an_older_write_holds_the_lock() {
    let temp = Scratch::new();
    let (mut store, mut device) = temp.open();
    let writes = store.writes.clone();
    let held = writes.writer.lock();
    device.sidebar_width = 355.;
    store.save(&device).unwrap();
    device.sidebar_width = 411.;
    device.ui_font_size = 19.;
    let result = smol::block_on(store.flush_on_quit(&device));
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    let staged = || {
        temp.state().with_extension("json.quit").is_file()
            && temp.settings().with_extension("json.quit").is_file()
    };
    wait_until(staged);
    drop(held);
    drain(&mut store, &device).unwrap();
    wait_until(|| {
        !temp.state().with_extension("json.quit").exists()
            && !temp.settings().with_extension("json.quit").exists()
    });
    // Closing workers release their writer before the scratch dir is removed.
    let _finished = writes.writer.lock();
    assert_eq!(temp.open().1, device);
}

#[test]
fn interrupted_preference_sync_recovers_complete_files_only() {
    let temp = Scratch::new();
    let mut device = temp.open().1;
    let staged_state = temp.state().with_extension("json.quit");
    let staged_settings = temp.settings().with_extension("json.quit");
    device.ui_font_size = 18.;
    device.sidebar_width = 366.;
    write_quit_recovery(&staged_settings, &device.app_settings()).unwrap();
    write_quit_recovery(&staged_state, &device.app_state()).unwrap();
    assert_eq!(temp.open().1, device);
    assert!(!staged_state.exists() && !staged_settings.exists());
    fs::write(&staged_state, b"{").unwrap();
    fs::write(&staged_settings, b"{}").unwrap();
    assert_eq!(temp.open().1, device);
}

#[test]
fn a_superseded_writer_cannot_publish_over_the_last_good_snapshot() {
    let temp = Scratch::new();
    let mut device = temp.open().1;
    device.sidebar_width = 402.;
    write_json_if_current(&temp.state(), &device.app_state(), || false).unwrap();
    assert_eq!(temp.open().1.sidebar_width, DEFAULT_SIDEBAR_WIDTH);
    assert!(!temp.state().with_extension("json.tmp").exists());
}

#[test]
fn unreadable_settings_are_protected_during_normal_saves_and_quit() {
    let temp = Scratch::new();
    fs::write(temp.settings(), b"unreadable").unwrap();
    let (mut store, mut device) = temp.open();
    device.sidebar_width = 388.;
    store.save(&device).unwrap();
    drain(&mut store, &device).unwrap();
    assert_eq!(fs::read(temp.settings()).unwrap(), b"unreadable");
    device.sidebar_width = 399.;
    assert!(smol::block_on(store.snapshot(&device).finish()).is_err());
    assert_eq!(fs::read(temp.settings()).unwrap(), b"unreadable");
    assert!(!temp.settings().with_extension("json.quit").exists());
    assert_eq!(
        read_app_state_file(&temp.state()).unwrap().sidebar_width,
        399.
    );
}
