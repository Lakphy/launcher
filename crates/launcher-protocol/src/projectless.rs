//! Compatibility for daemon snapshots predating explicit project kinds.
//! Never resolve a path on the client or infer home from a data directory.
use crate::model::Project;
use std::path::Path;

pub fn classify_legacy(projects: &mut [Project], root: Option<&Path>) {
    let Some(root) = root else { return };
    let root = root.to_string_lossy();
    let separator = if root.contains('\\') && !root.starts_with('/') {
        '\\'
    } else {
        '/'
    };
    let prefix = format!("{}{separator}", root.trim_end_matches(separator));
    for project in projects {
        project.projectless.get_or_insert_with(|| {
            project.path.to_string_lossy().starts_with(&prefix)
                || project.path.as_os_str() == root.as_ref()
        });
    }
}
