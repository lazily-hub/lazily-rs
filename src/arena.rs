//! The node storage of all three contexts, and the one place that decides
//! whether an id still names its node.

use std::fmt;

/// Unique identifier for a reactive node (slot or cell).
///
/// The place of a node is used again after its disposal. The id is not: it also
/// holds how many nodes had the place before. So whatever keeps an id for later
/// (a handle, a teardown scope, an effect queue, an edge) finds nothing with it
/// once the node is gone, and never the next node.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SlotId(u64);

impl SlotId {
    /// A sentinel id that never resolves to a live node. A
    /// [`Compute`](crate::Compute) bound to it registers no edges —
    /// `register_dependency` no-ops on a missing node — so it is the id used for
    /// a one-shot *detached* eval outside any recompute
    /// (`Context::eval_detached`), where the unified `Fn(&Compute)` closure type
    /// must be honoured without forming spurious dependencies.
    pub(crate) const DETACHED: SlotId = SlotId(u64::MAX);

    /// The index is in the high half, so ids sort by place.
    fn new(index: u32, generation: u32) -> Self {
        SlotId(u64::from(index) << 32 | u64::from(generation))
    }

    /// The place of the node, which other nodes had before and will have after.
    #[inline]
    pub(crate) fn index(self) -> usize {
        (self.0 >> 32) as usize
    }

    /// How many nodes had the place before.
    #[inline]
    pub(crate) fn generation(self) -> u32 {
        self.0 as u32
    }
}

/// Shows the place only. The handles show the generation beside it.
impl fmt::Debug for SlotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SlotId").field(&self.index()).finish()
    }
}

/// The id is first, to be in one cache line with the kind of the node.
#[repr(C)]
struct Entry<N> {
    /// Of the node, or of the next one when there is none. The whole id, so that
    /// a lookup has one comparison.
    id: SlotId,
    node: Option<N>,
}

/// Nodes by [`SlotId`].
pub(crate) struct Arena<N> {
    entries: Vec<Entry<N>>,
    /// The places without a node. The last one is used first.
    free: Vec<u32>,
}

impl<N> Default for Arena<N> {
    fn default() -> Self {
        Arena {
            entries: Vec::new(),
            free: Vec::new(),
        }
    }
}

impl<N> Arena<N> {
    pub(crate) fn insert(&mut self, node: N) -> SlotId {
        if let Some(index) = self.free.pop() {
            let entry = &mut self.entries[index as usize];
            entry.node = Some(node);
            return entry.id;
        }
        // `DETACHED` has the last index.
        let index = u32::try_from(self.entries.len()).ok();
        let index = index.filter(|&index| index < u32::MAX);
        let index = index.expect("lazily: too many nodes in one context");
        let id = SlotId::new(index, 0);
        self.entries.push(Entry {
            id,
            node: Some(node),
        });
        id
    }

    /// Take a node out, if it is what the caller expects. The caller drops it,
    /// which runs user code, once no lock of the context is held.
    #[must_use]
    pub(crate) fn remove_if(&mut self, id: SlotId, expected: fn(&N) -> bool) -> Option<N> {
        let entry = self.entries.get_mut(id.index())?;
        if entry.id != id {
            return None;
        }
        let node = entry.node.take_if(|node| expected(node))?;
        // After the last generation the place stays empty: the first one would
        // come again.
        if let Some(next) = id.generation().checked_add(1) {
            let index = id.index() as u32;
            entry.id = SlotId::new(index, next);
            self.free.push(index);
        }
        Some(node)
    }

    #[inline]
    pub(crate) fn get(&self, id: SlotId) -> Option<&N> {
        let entry = self.entries.get(id.index())?;
        if entry.id == id {
            entry.node.as_ref()
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn get_mut(&mut self, id: SlotId) -> Option<&mut N> {
        let entry = self.entries.get_mut(id.index())?;
        if entry.id == id {
            entry.node.as_mut()
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn contains(&self, id: SlotId) -> bool {
        self.get(id).is_some()
    }

    /// The live nodes.
    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = &N> {
        self.entries.iter().filter_map(|entry| entry.node.as_ref())
    }

    /// How many places there are, with or without a node.
    #[cfg(test)]
    pub(crate) fn places(&self) -> usize {
        self.entries.len()
    }

    /// Whether the next nodes can have the place of `id`.
    #[cfg(test)]
    pub(crate) fn is_free(&self, id: SlotId) -> bool {
        self.free.contains(&(id.index() as u32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_does_not_find_the_next_node() {
        let mut arena = Arena::default();
        let old = arena.insert("old");
        assert_eq!(arena.remove_if(old, |node| node.is_empty()), None);
        assert_eq!(arena.remove_if(old, |_| true), Some("old"));
        let new = arena.insert("new");
        assert_eq!(new.index(), old.index());
        assert_ne!(new, old);
        assert_eq!(arena.get(old), None);
        assert_eq!(arena.get_mut(old), None);
        assert_eq!(arena.remove_if(old, |_| true), None);
        assert_eq!(arena.get(new), Some(&"new"));
        assert!(!arena.contains(SlotId::DETACHED));
    }

    #[test]
    fn a_place_is_not_used_again_after_its_last_generation() {
        let mut arena = Arena::default();
        let first = arena.insert("first");
        let last = SlotId::new(0, u32::MAX);
        arena.entries[0].id = last;
        assert_eq!(arena.remove_if(last, |_| true), Some("first"));
        assert!(!arena.contains(last));
        assert!(!arena.is_free(last));
        let next = arena.insert("next");
        assert_eq!(next.index(), 1);
        assert!(!arena.contains(first));
    }
}
