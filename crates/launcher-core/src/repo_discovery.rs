//! Discover Git working trees on the daemon host. The caller reads status
//! once per candidate; the directory walk itself never spawns a process.

use std::collections::VecDeque;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// A project can be a whole home directory or live on a network share.
// Return what we found rather than tying up the workspace worker indefinitely.
const WALK_BUDGET: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) struct Discovery {
    pub(super) roots: Vec<PathBuf>,
    pub(super) incomplete: bool,
}

impl Discovery {
    fn add_root(&mut self, root: &Path) {
        // Paths go over JSON. One unrepresentable repository must
        // not prevent the daemon from returning the other rows.
        if root.to_str().is_some() {
            self.roots.push(root.to_path_buf());
        } else {
            self.incomplete = true;
        }
    }
}

pub(super) fn discover_repositories(directory: &Path) -> Discovery {
    discover_until(directory, Instant::now() + WALK_BUDGET)
}

pub(super) fn enclosing_checkout(directory: &Path) -> Option<&Path> {
    directory.ancestors().find(|path| has_git_marker(path))
}

fn discover_until(directory: &Path, deadline: Instant) -> Discovery {
    let mut result = Discovery::default();
    if directory
        .components()
        .any(|part| part.as_os_str() == ".git")
    {
        return result;
    }
    if !directory.is_dir() {
        result.incomplete = true;
        return result;
    }

    // Opening a subdirectory still selects its enclosing checkout. Never
    // expand that scope to include the project's siblings.
    if let Some(root) = enclosing_checkout(directory) {
        result.add_root(root);
    }

    // Breadth first so even a partial result favors nearby projects. Keep
    // looking inside repositories, hidden directories and Git-ignored paths:
    // these often contain separate worktrees, submodules and local checkouts.
    let mut pending = VecDeque::from([directory.to_path_buf()]);
    'walk: while let Some(dir) = pending.pop_front() {
        if Instant::now() >= deadline {
            result.incomplete = true;
            break;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            result.incomplete = true;
            continue;
        };
        for (index, entry) in entries.enumerate() {
            if index % 128 == 127 && Instant::now() >= deadline {
                result.incomplete = true;
                break 'walk;
            }
            let Ok(entry) = entry else {
                result.incomplete = true;
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                result.incomplete = true;
                continue;
            };
            // DirEntry::file_type doesn't follow directory symlinks.
            if !kind.is_dir() || entry.file_name() == ".git" {
                continue;
            }
            let path = entry.path();
            if has_git_marker(&path) {
                result.add_root(&path);
            } else if generated_tree(&path) {
                continue;
            }
            pending.push_back(path);
        }
    }
    // Path ordering groups subtrees and puts every parent before its children.
    result.roots.sort_unstable();
    result
}

fn has_git_marker(directory: &Path) -> bool {
    let marker = directory.join(".git");
    let Ok(metadata) = fs::symlink_metadata(&marker) else {
        return false;
    };
    if metadata.is_dir() {
        return marker.join("HEAD").is_file()
            && marker.join("objects").is_dir()
            && marker.join("refs").is_dir();
    }
    // A linked worktree or submodule uses a gitfile. Let Git resolve its
    // target when reading status instead of following it during discovery.
    let mut header = [0; 8];
    metadata.is_file()
        && metadata.len() > header.len() as u64
        && fs::File::open(marker)
            .and_then(|mut file| file.read_exact(&mut header))
            .is_ok()
        && header == *b"gitdir: "
}

fn generated_tree(directory: &Path) -> bool {
    match directory.file_name().and_then(|name| name.to_str()) {
        Some("node_modules" | "__pycache__" | ".venv" | ".pnpm-store") => true,
        // A source directory called "target" is not necessarily Cargo output.
        Some("target") => directory.join("CACHEDIR.TAG").is_file(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        let root = std::env::temp_dir().join(format!("launcher-repos-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn checkout(path: &Path) {
        let git = path.join(".git");
        fs::create_dir_all(git.join("refs/heads")).unwrap();
        fs::create_dir_all(git.join("objects")).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    }

    #[test]
    fn lists_nested_repositories_and_gitfiles_in_tree_order() {
        let root = temp_dir();
        let first = root.join("apps/client");
        let second = root.join("packages/client");
        let linked = first.join(".worktrees/topic");
        let module = second.join("vendor/module");
        checkout(&second);
        checkout(&first);
        fs::write(first.join(".gitignore"), ".worktrees/\n").unwrap();
        for path in [&linked, &module] {
            fs::create_dir_all(path).unwrap();
            fs::write(path.join(".git"), "gitdir: ../../.git/modules/example\n").unwrap();
        }
        let result = discover_repositories(&root);
        assert!(!result.incomplete);
        assert_eq!(result.roots, [first, linked, second, module]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn includes_only_the_nearest_enclosing_checkout_and_never_its_siblings() {
        let root = temp_dir();
        let project = root.join("project");
        let selected = project.join("src");
        let nested = selected.join("child");
        checkout(&root);
        checkout(&project);
        checkout(&project.join("sibling"));
        checkout(&nested);
        assert_eq!(discover_repositories(&selected).roots, [project, nested]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn skips_git_storage_caches_symlinks_and_false_markers() {
        let root = temp_dir();
        checkout(&root);
        checkout(&root.join(".git/modules/hidden"));
        checkout(&root.join("node_modules/package"));
        checkout(&root.join("target/debug/temp"));
        fs::write(root.join("target/CACHEDIR.TAG"), "").unwrap();
        fs::create_dir_all(root.join("invalid/.git")).unwrap();
        fs::write(root.join("invalid/.git/HEAD"), "").unwrap();
        fs::create_dir_all(root.join("bogus")).unwrap();
        fs::write(root.join("bogus/.git"), "not a Git file").unwrap();
        assert!(discover_repositories(&root.join(".git")).roots.is_empty());
        let real = root.join("packages/node_modules");
        checkout(&real);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&root, root.join("cycle")).unwrap();

        let result = discover_repositories(&root);
        assert!(!result.incomplete);
        assert_eq!(result.roots, [root.clone(), real]);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn skips_paths_that_cannot_be_serialized_over_json() {
        use std::os::unix::ffi::OsStrExt as _;

        let mut result = Discovery::default();
        let valid = Path::new("ok");
        result.add_root(valid);
        result.add_root(Path::new(std::ffi::OsStr::from_bytes(b"bad-\xff")));
        assert!(result.incomplete);
        assert_eq!(result.roots, [valid]);
    }

    #[test]
    fn reports_incomplete_walks_without_losing_the_current_checkout() {
        let root = temp_dir();
        checkout(&root);
        checkout(&root.join("nested"));
        let result = discover_until(&root, Instant::now());
        assert!(result.incomplete);
        assert_eq!(result.roots, [root.clone()]);
        assert!(discover_repositories(&root.join("missing")).incomplete);
        fs::remove_dir_all(root).unwrap();
    }
}
