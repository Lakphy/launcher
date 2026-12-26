//! The hosts share an actual filesystem for this test. A file version is
//! therefore identical on both, but the recoverable edits must be private.
use super::*;
use crate::app::right_panel::{read_right_panel_file, write_right_panel_file};
use launcher_client::WorkspaceClient;

const FILE: &str = "launcher-editor-test.txt";

fn editors(a: &ServerContext, b: &ServerContext) -> (WorkspaceClient, WorkspaceClient) {
    let first = a.applied_connection();
    let second = b.applied_connection();
    assert!(a.accepts(&first) && b.accepts(&second));
    assert!(!a.accepts(&second) && !b.accepts(&first));
    (
        WorkspaceClient::new(first.client),
        WorkspaceClient::new(second.client),
    )
}

pub(super) fn exercise(a: &mut ServerContext, b: &mut ServerContext, workspace: &Path) {
    let (first, second) = editors(a, b);
    let file = Path::new(FILE);
    fs::write(workspace.join(file), "disk").unwrap();
    let baseline = read_right_panel_file(&first, workspace, FILE);
    assert_eq!(baseline, read_right_panel_file(&second, workspace, FILE));
    assert_eq!(baseline.0, "disk");
    let version = baseline.1.unwrap();
    let draft_a = first
        .put_editor_draft(workspace, file, None, version.clone(), Some("A".into()))
        .unwrap()
        .unwrap();
    assert_eq!(second.read_editor_draft(workspace, file).unwrap(), None);
    let draft_b = second
        .put_editor_draft(workspace, file, None, version, Some("B".into()))
        .unwrap()
        .unwrap();
    assert_ne!(draft_a.revision, draft_b.revision);
    assert_eq!(
        first.read_editor_draft(workspace, file).unwrap(),
        Some(draft_a)
    );
    assert_eq!(
        second.read_editor_draft(workspace, file).unwrap(),
        Some(draft_b)
    );
    assert_eq!(fs::read_to_string(workspace.join(file)).unwrap(), "disk");
}

pub(super) fn after_reconnect(a: &mut ServerContext, b: &mut ServerContext, workspace: &Path) {
    let (first, second) = editors(a, b);
    let file = Path::new(FILE);
    let draft_a = first.read_editor_draft(workspace, file).unwrap().unwrap();
    let draft_b = second.read_editor_draft(workspace, file).unwrap().unwrap();
    assert_eq!(draft_a.content, "A");
    assert_eq!(draft_b.content, "B");
    assert_eq!(draft_a.base_version, draft_b.base_version);

    // An acknowledgement for A cannot clear B's draft even with the same base.
    assert!(
        second
            .put_editor_draft(
                workspace,
                file,
                Some(draft_a.revision),
                draft_b.base_version.clone(),
                None
            )
            .is_err()
    );
    let saved = write_right_panel_file(
        &first,
        workspace.to_owned(),
        file.into(),
        draft_a.base_version.clone(),
        draft_a.content,
    )
    .unwrap();
    assert_eq!(
        first
            .put_editor_draft(
                workspace,
                file,
                Some(draft_a.revision),
                draft_a.base_version,
                None
            )
            .unwrap(),
        None
    );
    assert!(
        write_right_panel_file(
            &second,
            workspace.to_owned(),
            file.into(),
            draft_b.base_version.clone(),
            draft_b.content.clone()
        )
        .is_err()
    );
    assert_eq!(
        read_right_panel_file(&second, workspace, FILE),
        ("A".into(), Some(saved))
    );
    assert_eq!(
        second.read_editor_draft(workspace, file).unwrap(),
        Some(draft_b)
    );
    fs::remove_file(workspace.join(file)).unwrap();
}
