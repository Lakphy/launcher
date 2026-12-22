//! Share equivalent concurrent discovery reads. Never keep a settled snapshot.
use super::*;
use std::sync::OnceLock;
use std::time::Instant;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Key {
    Branches(PathBuf),
    Repositories(PathBuf),
    Files(PathBuf, usize),
    Commands(PathBuf, ProviderKind, Option<String>, String),
    Probe {
        provider: ProviderKind,
        binary: Option<String>,
        catalog: String,
        models: bool,
        version: bool,
    },
}

impl Key {
    pub(crate) fn for_command(command: &Command) -> Option<Self> {
        match command {
            Command::ProbeProvider {
                provider,
                binary_override,
                discover_models,
                probe_version,
            } => Some(Self::Probe {
                provider: *provider,
                binary: binary_override.clone(),
                catalog: catalog_key(*provider, binary_override.as_deref()),
                models: *discover_models,
                version: *probe_version,
            }),
            Command::Workspace { operation } => match operation {
                WorkspaceOperation::InspectBranches { cwd, recursive } => {
                    Some(if recursive.unwrap_or(false) {
                        Self::Repositories(cwd.clone())
                    } else {
                        Self::Branches(cwd.clone())
                    })
                }
                WorkspaceOperation::ListProjectFiles { root, cap } => {
                    Some(Self::Files(root.clone(), *cap))
                }
                WorkspaceOperation::DiscoverSlashCommands {
                    provider,
                    project_root,
                    binary_override,
                } => Some(Self::Commands(
                    project_root.clone(),
                    *provider,
                    binary_override.clone(),
                    catalog_key(*provider, binary_override.as_deref()),
                )),
                _ => None,
            },
            _ => None,
        }
    }
}

fn catalog_key(provider: ProviderKind, binary_override: Option<&str>) -> String {
    let binary = crate::provider_instance::configured_binary(provider, binary_override);
    crate::provider_instance::Instance::resolve(provider, &binary).catalog
}

/// Classify replay eligibility without a second filesystem probe.
pub(crate) fn is_discovery(command: &Command) -> bool {
    matches!(
        command,
        Command::ProbeProvider { .. }
            | Command::Workspace {
                operation: WorkspaceOperation::InspectBranches { .. }
                    | WorkspaceOperation::ListProjectFiles { .. }
                    | WorkspaceOperation::DiscoverSlashCommands { .. }
            }
    )
}

pub(crate) fn invalidates(command: &Command) -> bool {
    match command {
        Command::Workspace { operation } => operation.is_mutation(),
        Command::UpdateProviderClient { .. } | Command::RefreshProviderModels { .. } => true,
        _ => false,
    }
}

struct Scan {
    id: Uuid,
    result: OnceLock<Result<ResponsePayload, String>>,
}

#[derive(Default)]
pub(super) struct Discovery {
    scans: Mutex<HashMap<Key, Arc<Scan>>>,
}

impl Discovery {
    pub(super) fn run(
        &self,
        request: Request,
        execute: impl FnOnce(Request) -> anyhow::Result<ResponsePayload>,
    ) -> anyhow::Result<ResponsePayload> {
        let Some(key) = Key::for_command(&request.command) else {
            let invalidates = invalidates(&request.command);
            let result = execute(request);
            if invalidates {
                // An older scan may finish later. Existing subscribers retain
                // their Arc but post-mutation callers must start fresh.
                self.scans.lock().clear();
            }
            return result;
        };
        let scan = self
            .scans
            .lock()
            .entry(key.clone())
            .or_insert_with(|| {
                Arc::new(Scan {
                    id: Uuid::new_v4(),
                    result: OnceLock::new(),
                })
            })
            .clone();
        let mut event = launcher_diagnostics::Event::new("discovery.read");
        event.operation = Some(request.command.operation_name());
        event.request = Some(request.request_id);
        event.fetch_id = Some(scan.id);
        match &key {
            Key::Probe {
                provider,
                models,
                version,
                ..
            } => {
                event.provider = Some(provider.id());
                event.operation = Some(match (models, version) {
                    (true, true) => "probe_models_and_version",
                    (true, false) => "probe_models",
                    (false, true) => "probe_version",
                    _ => "probe_cached",
                });
            }
            Key::Commands(_, provider, _, _) => event.provider = Some(provider.id()),
            Key::Files(_, cap) => event.cap = Some(*cap),
            Key::Branches(_) => event.recursive = Some(false),
            Key::Repositories(_) => event.recursive = Some(true),
        }
        let started = Instant::now();
        let mut leader = false;
        let result = scan.result.get_or_init(|| {
            leader = true;
            execute(request).map_err(|error| error.to_string())
        });
        if leader {
            let mut scans = self.scans.lock();
            if scans
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, &scan))
            {
                scans.remove(&key);
            }
        }
        let elapsed = started.elapsed();
        if !leader || Arc::strong_count(&scan) > 1 || elapsed.as_millis() >= 250 {
            // The requested budget does not tell us how many entries the
            // index contains. Retain it separately even when a scan fails.
            event.count = file_count(result);
            event.elapsed_ms = Some(elapsed.as_millis() as u64);
            event.source = Some(if leader { "direct" } else { "joined" });
            if let Err(message) = result {
                event.classify_only(message);
                event.error();
            } else if elapsed.as_millis() >= 2_000 {
                event.warn();
            } else {
                event.emit();
            }
        }
        let result = match Arc::try_unwrap(scan) {
            Ok(scan) => scan.result.into_inner().expect("scan completed"),
            Err(scan) => scan.result.get().expect("scan completed").clone(),
        };
        result.map_err(|message| anyhow!(message))
    }
}

fn file_count(result: &Result<ResponsePayload, String>) -> Option<usize> {
    match result {
        Ok(ResponsePayload::Workspace {
            result: WorkspaceResult::ProjectFiles { entries },
        }) => Some(entries.len()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(cap: usize) -> Request {
        Request {
            request_id: Uuid::new_v4(),
            session_id: Uuid::nil(),
            runtime_id: Uuid::nil(),
            command: Command::Workspace {
                operation: WorkspaceOperation::ListProjectFiles {
                    root: "/repo".into(),
                    cap,
                },
            },
        }
    }

    #[test]
    #[cfg(unix)]
    fn probe_uses_the_executable_resolved_from_path_for_the_catalog_stamp() {
        let command = Command::ProbeProvider {
            provider: ProviderKind::Cursor,
            binary_override: Some("sh".into()),
            discover_models: true,
            probe_version: false,
        };
        let Some(Key::Probe { catalog, .. }) = Key::for_command(&command) else {
            panic!("provider probes are discovery requests");
        };
        assert!(is_discovery(&command));
        let binary = crate::command_env::find_executable("sh").unwrap();
        assert_eq!(
            catalog,
            crate::provider_instance::Instance::resolve(ProviderKind::Cursor, &binary).catalog
        );
        assert!(is_discovery(&files(1).command));
        assert!(!is_discovery(&Command::GetSettings));
    }

    #[test]
    fn branch_picker_and_recursive_overview_are_distinct_scans() {
        let key = |cwd: &str, recursive| {
            Key::for_command(&Command::Workspace {
                operation: WorkspaceOperation::InspectBranches {
                    cwd: cwd.into(),
                    recursive,
                },
            })
            .unwrap()
        };
        let picker = key("/repo", None);
        assert_eq!(picker, key("/repo", Some(false)));
        assert_ne!(picker, key("/repo", Some(true)));
        assert_ne!(picker, key("/other", None));
    }

    #[test]
    fn file_counts_distinguish_empty_results_from_failed_scans() {
        let mut entries = Vec::new();
        let count = |entries| {
            file_count(&Ok(ResponsePayload::Workspace {
                result: WorkspaceResult::ProjectFiles { entries },
            }))
        };
        assert_eq!(count(entries.clone()), Some(0));
        entries.push(launcher_protocol::composer::FileEntry {
            path: "README.md".into(),
            is_dir: false,
        });
        assert_eq!(count(entries), Some(1));
        assert_eq!(file_count(&Err("failed".into())), None);
        assert_eq!(file_count(&Ok(ResponsePayload::Ack)), None);
    }

    #[test]
    fn only_overlapping_equivalent_scans_share_results() {
        let discovery = Discovery::default();
        let key = Key::for_command(&files(10).command).unwrap();
        let (ready, started) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let leader = scope.spawn(|| {
                discovery.run(files(10), |_| {
                    ready.send(()).unwrap();
                    let deadline = Instant::now() + std::time::Duration::from_secs(5);
                    while Arc::strong_count(&discovery.scans.lock()[&key]) < 6 {
                        assert!(Instant::now() < deadline);
                        std::thread::yield_now();
                    }
                    Ok(ResponsePayload::Ack)
                })
            });
            started
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            discovery
                .run(files(20), |_| Ok(ResponsePayload::Ack))
                .unwrap();
            for _ in 0..4 {
                scope.spawn(|| {
                    assert!(matches!(
                        discovery.run(files(10), |_| panic!("duplicate")),
                        Ok(ResponsePayload::Ack)
                    ));
                });
            }
            leader.join().unwrap().unwrap();
        });
        assert!(discovery.scans.lock().is_empty());
        assert!(discovery.run(files(10), |_| bail!("fresh scan")).is_err());
    }
}
