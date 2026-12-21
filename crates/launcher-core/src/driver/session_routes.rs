//! Ancestry of native child sessions on a shared provider connection.
//! Keep the root lookup constant-time for text deltas. A session opened
//! independently must stop sharing even its nested agents with the old root.

use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(crate) struct ChildRoutes {
    // Child ID -> (direct parent, subscribed root)
    links: HashMap<String, (String, String)>,
}

impl ChildRoutes {
    pub(crate) fn root(&self, child: &str) -> Option<&str> {
        self.links.get(child).map(|(_, root)| root.as_str())
    }

    pub(crate) fn attach<T>(
        &mut self,
        subscribers: &HashMap<String, T>,
        parent: &str,
        child: &str,
    ) {
        if child.is_empty() || parent == child || subscribers.contains_key(child) {
            return;
        }
        if let Some((previous, _)) = self.links.get(child) {
            if previous == parent {
                return;
            }
            self.detach(child);
        }
        let root = self.root(parent).unwrap_or(parent);
        if subscribers.contains_key(root) {
            let link = (parent.to_owned(), root.to_owned());
            self.links.insert(child.to_owned(), link);
        }
    }

    pub(crate) fn detach(&mut self, session: &str) {
        if self.links.remove(session).is_none() {
            // A subscribed root has no parent of its own.
            self.links.retain(|_, (_, root)| root.as_str() != session);
            return;
        }
        let mut removed = HashSet::from([session.to_owned()]);
        loop {
            let before = removed.len();
            self.links.retain(|id, (parent, _)| {
                if removed.contains(parent.as_str()) {
                    removed.insert(id.clone());
                    return false;
                }
                true
            });
            if removed.len() == before {
                break;
            }
        }
    }
}
