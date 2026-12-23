//! One recoverable edit per canonical file in this daemon's data directory.
//! An acknowledged draft and the working tree have independent revisions.
use super::*;
use crate::fs_ext;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
struct Draft {
    revision: Uuid,
    base_version: String,
    content: String,
}

pub(crate) fn execute(
    dir: &Path,
    operation: WorkspaceOperation,
) -> anyhow::Result<WorkspaceResult> {
    let (root, relative, update) = match operation {
        WorkspaceOperation::ReadEditorDraft {
            root,
            relative_path,
        } => (root, relative_path, None),
        WorkspaceOperation::PutEditorDraft {
            root,
            relative_path,
            expected_revision,
            base_version,
            content,
        } => (
            root,
            relative_path,
            Some((expected_revision, base_version, content)),
        ),
        _ => bail!("Expected an editor draft operation"),
    };
    ensure!(root.is_absolute(), "Choose an absolute workspace root");
    let target = host::checked_path(&root, &resolve_workspace_path(&root, &relative)?)?;
    ensure!(target.is_file(), "Select a regular file");
    let hash = Sha256::digest(target.as_os_str().as_encoded_bytes());
    let store = dir.join("editor-drafts");
    let path = store.join(format!("{hash:x}.json"));
    static LOCKS: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];
    let _guard = LOCKS[hash[0] as usize % LOCKS.len()].lock();
    let mut current: Option<Draft> = match fs_ext::read_file_bounded(&path, MAX_EDITOR_BYTES as u64)
    {
        Ok(json) => Some(serde_json::from_str(&json)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if let Some((expected, base_version, content)) = update {
        let identical = match (&current, &content) {
            (Some(prev), Some(next)) => prev.base_version == base_version && prev.content == *next,
            (None, None) => true,
            _ => false,
        };
        if !identical {
            ensure!(
                expected == current.as_ref().map(|d| d.revision),
                "Draft changed on another client. Reopen to compare before replacing it."
            );
            if let Some(content) = content {
                ensure!(
                    !base_version.is_empty() && base_version.len() <= 256,
                    "Missing file version"
                );
                let draft = Draft {
                    revision: Uuid::new_v4(),
                    base_version,
                    content,
                };
                let bytes = serde_json::to_vec(&draft)?;
                ensure!(bytes.len() <= MAX_EDITOR_BYTES, "Editor draft is too large");
                fs_ext::create_private_dir_all(&store)?;
                fs_ext::atomic_write_file(&path, &bytes, true)?;
                current = Some(draft);
            } else {
                fs::remove_file(&path)?;
                current = None;
            }
        }
    }
    Ok(match current {
        Some(Draft {
            revision,
            base_version,
            content,
        }) => WorkspaceResult::EditorDraft {
            revision: Some(revision),
            base_version: Some(base_version),
            content: Some(content),
        },
        None => WorkspaceResult::EditorDraft {
            revision: None,
            base_version: None,
            content: None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_ack_retry_recovers_draft_and_stale_clear_cannot_erase_a_new_edit() {
        let dir = std::env::temp_dir().join(format!("launcher-draft-{}", Uuid::new_v4()));
        let root = dir.join("work");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("file"), "disk").unwrap();
        let put = |expected_revision, body: Option<&str>| {
            execute(
                &dir,
                WorkspaceOperation::PutEditorDraft {
                    root: root.clone(),
                    relative_path: "file".into(),
                    expected_revision,
                    base_version: "version".into(),
                    content: body.map(str::to_owned),
                },
            )
        };
        let revision = |result| match result {
            WorkspaceResult::EditorDraft { revision, .. } => revision.unwrap(),
            _ => unreachable!(),
        };
        let first = revision(put(None, Some("编辑")).unwrap());
        assert_eq!(first, revision(put(None, Some("编辑")).unwrap()));
        assert!(put(None, Some("stale")).is_err());
        let second = revision(put(Some(first), Some("newer")).unwrap());
        assert!(put(Some(first), None).is_err());
        fs::write(root.join("file"), "external").unwrap();
        let read = |name: &str| {
            execute(
                &dir,
                WorkspaceOperation::ReadEditorDraft {
                    root: root.clone(),
                    relative_path: name.into(),
                },
            )
        };
        assert!(
            matches!(read("file").unwrap(), WorkspaceResult::EditorDraft {content: Some(text), ..} if text=="newer")
        );
        assert!(read("../file").is_err());
        put(Some(second), None).unwrap();
        assert!(matches!(
            read("file").unwrap(),
            WorkspaceResult::EditorDraft { content: None, .. }
        ));
        assert_eq!(fs::read_to_string(root.join("file")).unwrap(), "external");
        fs::remove_dir_all(dir).unwrap();
    }
}
