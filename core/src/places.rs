use crate::protocol::NodeId;
use std::collections::BTreeSet;

/// Index from folder and name to nodes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Places(BTreeSet<(NodeId, String, NodeId)>);

/// For ranges: before and after all others.
pub const FIRST: NodeId = NodeId { device: 0, number: 0 };
pub const LAST: NodeId = NodeId { device: u32::MAX, number: u32::MAX };

impl Places {
    pub fn add(&mut self, parent: NodeId, name: &str, id: NodeId) {
        self.0.insert((parent, name.to_owned(), id));
    }

    pub fn remove(&mut self, parent: NodeId, name: &str, id: NodeId) {
        self.0.remove(&(parent, name.to_owned(), id));
    }

    pub fn named(&self, parent: NodeId, name: &str) -> impl Iterator<Item = NodeId> + '_ {
        self.0.range((parent, name.to_owned(), FIRST)..=(parent, name.to_owned(), LAST)).map(|(_, _, id)| *id)
    }

    pub fn inside(&self, parent: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        self.0.range((parent, String::new(), FIRST)..).take_while(move |(p, _, _)| *p == parent).map(|(_, _, id)| *id)
    }
}

/// Only for trying the checks of pull requests.
pub fn trial(size: u64, limit: u64) -> bool {
    size > limit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_itself_is_allowed() {
        assert!(trial(3, 2));
        assert!(!trial(2, 2));
        assert!(!trial(1, 2));
    }
}
