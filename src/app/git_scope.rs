//! Git data belongs to the server that reported it. Paths, query generations
//! and session ids are only unique inside one context. Window controls (the
//! picker, refresh timer and commit dialog) stay on Launcher.
use super::*;
use launcher_client::WorkspaceClient;

pub(super) struct GitScope {
    pub(super) repositories: repository_card::RepositoryCache,
    pub(super) branch_snapshots: QueryCache<PathBuf, Result<Option<BranchSnapshot>, String>>,
    pub(super) branch_requests: DiscoveryRequests<PathBuf>,
    /// Stale-while-revalidate value for the selected checkout.
    pub(super) visible_branch_snapshot: Option<(PathBuf, BranchSnapshot)>,
    /// Stale-while-revalidate value for a nested repository's open branch picker.
    pub(super) visible_repository_branch_snapshot: Option<(PathBuf, BranchSnapshot)>,
    pub(super) sidebar_branch_labels: RefCell<HashMap<PathBuf, SharedString>>,
    pub(super) sidebar_branch_scan: sidebar::SidebarBranchScan,
    /// A commit already issued outlives its modal.
    pub(super) commit_operation: Option<commit_dialog::CommitOperationState>,
    operations: HashMap<PathBuf, (Uuid, Operation)>,
}

impl Default for GitScope {
    fn default() -> Self {
        Self {
            repositories: Default::default(),
            branch_snapshots: QueryCache::new(MAX_CACHED_WORKSPACES),
            branch_requests: DiscoveryRequests::new(),
            visible_branch_snapshot: None,
            visible_repository_branch_snapshot: None,
            sidebar_branch_labels: RefCell::default(),
            sidebar_branch_scan: Default::default(),
            commit_operation: None,
            operations: HashMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RemoteAction {
    Fetch,
    Pull,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Operation {
    Remote(RemoteAction),
    Index { path: String, staged: bool },
    DiscardFile { path: String },
    DiscardAll,
    Checkout,
}

impl GitScope {
    pub(super) fn busy(&self) -> bool {
        self.commit_operation.is_some() || !self.operations.is_empty()
    }

    pub(super) fn repository_busy(&self, root: &Path) -> bool {
        self.operations.contains_key(root)
            || self
                .commit_operation
                .as_ref()
                .is_some_and(|op| op.lock_root == root)
    }

    pub(super) fn pending(&self, root: &Path) -> Option<&Operation> {
        self.operations.get(root).map(|(_, operation)| operation)
    }

    fn reserve(&mut self, root: &Path, operation: Operation) -> Option<Uuid> {
        if self.repository_busy(root) {
            return None;
        }
        let id = Uuid::new_v4();
        self.operations.insert(root.to_owned(), (id, operation));
        Some(id)
    }

    fn release(&mut self, root: &Path, id: Uuid) -> bool {
        if self
            .operations
            .get(root)
            .is_none_or(|(current, _)| *current != id)
        {
            return false;
        }
        self.operations.remove(root);
        true
    }
}

pub(super) struct Mutation {
    id: Uuid,
    source: server::Connection,
}

impl server::ServerContext {
    pub(super) fn begin_git_mutation(
        &mut self,
        root: &Path,
        operation: Operation,
    ) -> Option<(Mutation, WorkspaceClient)> {
        let (source, client) = self.workspace_client()?;
        let id = self.git.reserve(root, operation)?;
        self.note_write();
        Some((Mutation { id, source }, client))
    }

    /// A stale receipt cannot unlock a newer operation, even on the same
    /// checkout. Only the original live connection may update visible state.
    pub(super) fn finish_git_mutation(&mut self, root: &Path, mutation: Mutation) -> bool {
        self.key() == mutation.source.key()
            && self.git.release(root, mutation.id)
            && self.accepts(&mutation.source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_paths_have_independent_operations_and_snapshots() {
        let root = PathBuf::from("workspace");
        let mut a = GitScope::default();
        let mut b = GitScope::default();
        let first = a.reserve(&root, Operation::Checkout).unwrap();
        assert!(a.busy() && !b.busy());
        assert!(a.reserve(&root, Operation::DiscardAll).is_none());
        let second = b.reserve(&root, Operation::DiscardAll).unwrap();
        assert!(!b.release(&root, first));
        assert_eq!(b.pending(&root), Some(&Operation::DiscardAll));
        assert!(a.release(&root, first));
        let newer = a.reserve(&root, Operation::Checkout).unwrap();
        assert!(!a.release(&root, first));
        assert!(a.release(&root, newer));
        assert!(!a.busy() && b.busy());
        assert!(b.release(&root, second));
        assert!(!b.busy());

        let Query::Missing(token) = a.branch_requests.read(&mut a.branch_snapshots, &root) else {
            panic!("first branch request");
        };
        assert!(matches!(
            b.branch_requests.read(&mut b.branch_snapshots, &root),
            Query::Missing(_)
        ));
        a.branch_requests.finish(&token);
        assert!(a.branch_snapshots.fulfill(token, Ok(None)));
        assert!(b.branch_snapshots.is_loading(&root));
    }
}
