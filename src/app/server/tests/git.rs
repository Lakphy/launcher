//! Both daemons see one physical temporary directory. Change its unborn
//! branch between reads so the two cached answers must remain distinguishable.
use super::*;
use git_scope::{Mutation, Operation};
use launcher_client::WorkspaceClient;

fn git(workspace: &Path, args: &[&str]) {
    let mut command = Process::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    let output = command
        .current_dir(workspace)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .args(["-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn inspect(server: &mut ServerContext, client: &WorkspaceClient, path: &Path, expected: &str) {
    assert!(
        client
            .connection()
            .same_connection(&server.applied_connection().client)
    );
    let root = path.to_owned();
    let git = &mut server.git;
    let Query::Missing(token) = git.branch_requests.read(&mut git.branch_snapshots, &root) else {
        panic!("one initial branch read per connection");
    };
    let snapshot = branches::inspect_checkout(client, root.clone())
        .unwrap()
        .expect("daemon should recognize the checkout");
    assert_eq!(snapshot.repository, root);
    assert_eq!(snapshot.current.as_deref(), Some(expected));
    git.branch_requests.finish(&token);
    assert!(git.branch_snapshots.fulfill(token, Ok(Some(snapshot))));
    let overview = repository_card::Snapshot::load(client.clone(), root);
    git.repositories.show(path, Arc::new(overview));
    assert_eq!(git.repositories.checkout_branch(path, path), Some(expected));
}

fn assert_cached(server: &ServerContext, path: &Path, expected: &str) {
    let result = server.git.branch_snapshots.peek(&path.to_owned()).unwrap();
    let Ok(Some(branch)) = result.as_ref() else {
        panic!("cached checkout snapshot");
    };
    assert_eq!(branch.current.as_deref(), Some(expected));
    assert_eq!(
        server.git.repositories.checkout_branch(path, path),
        Some(expected)
    );
}

pub(super) fn exercise(a: &mut ServerContext, b: &mut ServerContext, workspace: &Path) -> Mutation {
    git(workspace, &["init", "-q", "-b", "launcher-a"]);
    git(workspace, &["config", "--local", "core.autocrlf", "false"]);
    git(workspace, &["config", "--local", "commit.gpgsign", "false"]);

    // Reserve both checkouts exactly as the UI does, but issue only real
    // read-only RPCs. Client-side reservations never lock another process.
    let (old, a_client) = a
        .begin_git_mutation(workspace, Operation::Checkout)
        .unwrap();
    assert!(!b.git.busy());
    let (other, b_client) = b
        .begin_git_mutation(workspace, Operation::Checkout)
        .unwrap();
    assert!(!a_client.connection().same_connection(b_client.connection()));
    inspect(a, &a_client, workspace, "launcher-a");
    assert!(b.git.branch_snapshots.peek(&workspace.to_owned()).is_none());
    assert!(!b.git.repositories.has_snapshot(workspace));
    git(
        workspace,
        &["symbolic-ref", "HEAD", "refs/heads/launcher-b"],
    );
    inspect(b, &b_client, workspace, "launcher-b");
    assert_cached(a, workspace, "launcher-a");
    assert_cached(b, workspace, "launcher-b");

    assert!(b.finish_git_mutation(workspace, other));
    assert!(a.git.busy() && !b.git.busy());
    old
}

pub(super) fn after_reconnect(
    a: &mut ServerContext,
    b: &mut ServerContext,
    workspace: &Path,
    old: Mutation,
) {
    assert!(!a.git.busy());
    assert!(a.git.branch_snapshots.peek(&workspace.to_owned()).is_none());
    assert!(!a.git.repositories.has_snapshot(workspace));
    assert_cached(b, workspace, "launcher-b");
    let (new, client) = a
        .begin_git_mutation(workspace, Operation::Checkout)
        .unwrap();
    let (other, _) = b
        .begin_git_mutation(workspace, Operation::Checkout)
        .unwrap();
    assert!(!a.finish_git_mutation(workspace, old));
    assert!(a.git.repository_busy(workspace) && b.git.repository_busy(workspace));
    inspect(a, &client, workspace, "launcher-b");
    assert!(a.finish_git_mutation(workspace, new));
    assert!(!a.git.busy() && b.git.busy());
    assert!(b.finish_git_mutation(workspace, other));
    assert!(!b.git.busy());
}
