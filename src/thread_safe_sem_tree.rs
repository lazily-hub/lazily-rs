//! Thread-safe memoized semantic tree over a [`ThreadSafeSourceTree`].

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, OnceLock};

use crate::{Computed, ThreadSafeContext, ThreadSafeSourceTree};

type FoldFn<V, D> = Arc<dyn Fn(&V, &[D]) -> D + Send + Sync>;

/// A `Send + Sync` semantic derivation with one computed slot per source node.
pub struct ThreadSafeSemTree<Id, D> {
    root: Computed<D>,
    nodes: HashMap<Id, Computed<D>>,
}

impl<Id, D> ThreadSafeSemTree<Id, D>
where
    Id: Eq + Hash + Clone + Send + Sync + 'static,
    D: PartialEq + Clone + Send + Sync + 'static,
{
    /// Build a semantic tree whose nodes fold `(value, child values)`.
    ///
    /// As with [`crate::SemTree`], structural insertion requires rebuilding so
    /// the new node receives its own computed slot.
    pub fn build<V>(
        ctx: &ThreadSafeContext,
        root: &ThreadSafeSourceTree<Id, V>,
        fold: impl Fn(&V, &[D]) -> D + Send + Sync + 'static,
    ) -> Self
    where
        V: PartialEq + Clone + Send + Sync + 'static,
    {
        let fold: FoldFn<V, D> = Arc::new(fold);
        let mut nodes = HashMap::new();
        let root_slot = derive(ctx, root, &fold, &mut nodes);
        Self {
            root: root_slot,
            nodes,
        }
    }

    /// The root derived slot.
    pub fn root(&self) -> Computed<D> {
        self.root
    }

    /// Read the derived root value.
    pub fn value(&self, ctx: &ThreadSafeContext) -> D {
        ctx.get(&self.root)
    }

    /// Find the derived slot for a node that existed at build time.
    pub fn node(&self, id: &Id) -> Option<Computed<D>> {
        self.nodes.get(id).copied()
    }

    /// Read the derived value at `id`.
    pub fn node_value(&self, ctx: &ThreadSafeContext, id: &Id) -> Option<D> {
        self.nodes.get(id).map(|slot| ctx.get(slot))
    }
}

/// One node of the tree a [`ThreadSafeSemTree`] was built over. The nodes sit in one flat
/// list and name each other by position, so neither walking nor dropping them
/// depends on how deep the tree is.
struct Derived<Id, V, D> {
    source: ThreadSafeSourceTree<Id, V>,
    children: HashMap<Id, usize>,
    slot: Computed<D>,
}

type DerivedNodes<Id, V, D> = Arc<OnceLock<Vec<Derived<Id, V, D>>>>;

/// Create one slot per node, children before their parent.
fn derive<Id, V, D>(
    ctx: &ThreadSafeContext,
    root: &ThreadSafeSourceTree<Id, V>,
    fold: &FoldFn<V, D>,
    nodes: &mut HashMap<Id, Computed<D>>,
) -> Computed<D>
where
    Id: Eq + Hash + Clone + Send + Sync + 'static,
    V: PartialEq + Clone + Send + Sync + 'static,
    D: PartialEq + Clone + Send + Sync + 'static,
{
    struct Frame<Id, V> {
        source: ThreadSafeSourceTree<Id, V>,
        rest: std::vec::IntoIter<ThreadSafeSourceTree<Id, V>>,
        children: HashMap<Id, usize>,
    }
    // No tracking frame is active here, so reading children does not create a
    // spurious subscription.
    let open = |source: ThreadSafeSourceTree<Id, V>| Frame {
        rest: source.children(ctx).into_iter(),
        source,
        children: HashMap::new(),
    };

    let shared: DerivedNodes<Id, V, D> = Arc::new(OnceLock::new());
    let mut derived = Vec::new();
    let mut current = open(root.clone());
    let mut parents = Vec::new();
    loop {
        if let Some(child) = current.rest.next() {
            parents.push(std::mem::replace(&mut current, open(child)));
            continue;
        }
        let at = derived.len();
        let slot = derive_node(ctx, current.source.clone(), fold, &shared, at);
        let id = current.source.id().clone();
        nodes.insert(id.clone(), slot);
        derived.push(Derived {
            source: current.source,
            children: current.children,
            slot,
        });
        let Some(parent) = parents.pop() else {
            let _ = shared.set(derived);
            return slot;
        };
        current = parent;
        current.children.insert(id, at);
    }
}

fn derive_node<Id, V, D>(
    ctx: &ThreadSafeContext,
    node: ThreadSafeSourceTree<Id, V>,
    fold: &FoldFn<V, D>,
    shared: &DerivedNodes<Id, V, D>,
    at: usize,
) -> Computed<D>
where
    Id: Eq + Hash + Clone + Send + Sync + 'static,
    V: PartialEq + Clone + Send + Sync + 'static,
    D: PartialEq + Clone + Send + Sync + 'static,
{
    let fold = Arc::clone(fold);
    let shared = Arc::clone(shared);
    ctx.computed(move |ctx| {
        let value = node.get(ctx); // subscribe to this node's value cell
        // Subscribe to child order/membership and fold children in current order.
        let ids = node.child_ids(ctx);
        let derived = shared.get().expect("set before any slot can be read");
        refresh_below(ctx, derived, at, &ids);
        let children: Vec<D> = ids
            .iter()
            .filter_map(|id| derived[at].children.get(id))
            .map(|child| ctx.get(&derived[*child].slot))
            .collect();
        fold(&value, &children)
    })
}

/// Bring the slots below `at` up to date from the leaves up, children in their
/// current order `ids`.
///
/// Reading a child would do the same, but from inside this node's computation:
/// one nested computation per level of the tree.
fn refresh_below<Id, V, D>(
    ctx: &ThreadSafeContext,
    derived: &[Derived<Id, V, D>],
    at: usize,
    ids: &[Id],
) where
    Id: Eq + Hash + Clone + Send + Sync + 'static,
    V: PartialEq + Clone + Send + Sync + 'static,
    D: PartialEq + Clone + Send + Sync + 'static,
{
    // Nodes still to refresh, next one last, and whether the nodes below that
    // one were pushed already.
    let mut pending: Vec<(usize, bool)> = Vec::new();
    let push_stale = |pending: &mut Vec<(usize, bool)>, at: usize, ids: &[Id]| {
        let children = &derived[at].children;
        let stale = |child: &usize| !ctx.slot_is_fresh(derived[*child].slot.id);
        pending.extend(
            ids.iter()
                .rev()
                .filter_map(|id| children.get(id).copied())
                .filter(stale)
                .map(|child| (child, false)),
        );
    };
    push_stale(&mut pending, at, ids);
    while let Some((at, below_done)) = pending.pop() {
        let node = &derived[at];
        if below_done || node.children.is_empty() {
            ctx.refresh_untracked(node.slot.id);
            continue;
        }
        pending.push((at, true));
        push_stale(
            &mut pending,
            at,
            &ctx.untracked(|| node.source.child_ids(ctx)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn sem_tree_is_send_sync() {
        assert_send_sync::<ThreadSafeSemTree<String, usize>>();
    }

    #[test]
    fn edit_recomputes_only_the_ancestor_chain() {
        let ctx = ThreadSafeContext::new();
        let root = ThreadSafeSourceTree::leaf(&ctx, "root", 0);
        let a = root.insert_child(&ctx, "a", 1);
        a.insert_child(&ctx, "a1", 10);
        let b = root.insert_child(&ctx, "b", 2);
        b.insert_child(&ctx, "b1", 100);

        let a_runs = Arc::new(AtomicUsize::new(0));
        let b_runs = Arc::new(AtomicUsize::new(0));
        let sums = ThreadSafeSemTree::build(&ctx, &root, {
            let a_runs = Arc::clone(&a_runs);
            let b_runs = Arc::clone(&b_runs);
            move |value: &i32, children: &[i32]| {
                if *value == 1 {
                    a_runs.fetch_add(1, Ordering::SeqCst);
                } else if *value == 2 {
                    b_runs.fetch_add(1, Ordering::SeqCst);
                }
                value + children.iter().sum::<i32>()
            }
        });

        assert_eq!(sums.value(&ctx), 113);
        assert_eq!(a_runs.load(Ordering::SeqCst), 1);
        assert_eq!(b_runs.load(Ordering::SeqCst), 1);

        b.child(&"b1").unwrap().set(&ctx, 200);
        assert_eq!(sums.value(&ctx), 213);
        assert_eq!(a_runs.load(Ordering::SeqCst), 1);
        assert_eq!(b_runs.load(Ordering::SeqCst), 2);
    }

    /// A small deterministic generator (xorshift), so a failure repeats.
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    #[test]
    fn a_tree_may_be_deeper_than_the_stack() {
        const N: usize = 50_000;
        let ctx = ThreadSafeContext::new();
        let root = ThreadSafeSourceTree::leaf(&ctx, 0usize, 1i64);
        let mut leaf = root.clone();
        for id in 1..N {
            leaf = leaf.insert_child(&ctx, id, 1);
        }
        let sums = ThreadSafeSemTree::build(&ctx, &root, |v: &i64, kids: &[i64]| {
            v + kids.iter().sum::<i64>()
        });
        assert_eq!(sums.value(&ctx), N as i64);
        leaf.set(&ctx, 5);
        assert_eq!(sums.value(&ctx), N as i64 + 4);
        assert_eq!(sums.node_value(&ctx, &(N - 1)), Some(5));
        // Dropping the source and the slots is a walk over the whole depth too.
        drop(leaf);
        drop(root);
        drop(sums);
        drop(ctx);
    }

    /// The folds a recursive reader runs: children first, in their current order.
    fn fold_recursive(
        ctx: &ThreadSafeContext,
        node: &ThreadSafeSourceTree<usize, i64>,
        trace: &mut Vec<i64>,
    ) -> i64 {
        let kids: Vec<i64> = node
            .children(ctx)
            .iter()
            .map(|child| fold_recursive(ctx, child, trace))
            .collect();
        let value = node.get(ctx);
        trace.push(value);
        value + kids.iter().sum::<i64>()
    }

    #[test]
    fn folds_run_in_the_order_a_recursive_reader_runs_them() {
        let mut rng = Rng(0x0dd0_beef_cafe_f00d);
        for _ in 0..100 {
            let ctx = ThreadSafeContext::new();
            let mut nodes = vec![ThreadSafeSourceTree::leaf(&ctx, 0usize, 0i64)];
            for id in 1..2 + rng.below(30) {
                let parent = nodes[rng.below(nodes.len())].clone();
                nodes.push(parent.insert_child(&ctx, id, id as i64));
            }
            let trace: Arc<std::sync::Mutex<Vec<i64>>> =
                Arc::new(std::sync::Mutex::new(Vec::new()));
            let sums = ThreadSafeSemTree::build(&ctx, &nodes[0], {
                let trace = Arc::clone(&trace);
                move |v: &i64, kids: &[i64]| {
                    trace.lock().unwrap().push(*v);
                    v + kids.iter().sum::<i64>()
                }
            });
            // The order that counts is the one at the time of the read.
            for _ in 0..3 {
                let parent = &nodes[rng.below(nodes.len())];
                let ids = parent.child_ids(&ctx);
                if !ids.is_empty() {
                    parent.move_child(&ctx, &ids[rng.below(ids.len())], 0);
                }
            }
            let mut expected = Vec::new();
            let sum = fold_recursive(&ctx, &nodes[0], &mut expected);
            assert_eq!(sums.value(&ctx), sum);
            assert_eq!(std::mem::take(&mut *trace.lock().unwrap()), expected);

            // An edit folds the edited node and its ancestors again, nothing else.
            let edited = rng.below(nodes.len());
            nodes[edited].set(&ctx, 1000);
            assert_eq!(sums.value(&ctx), sum + 1000 - edited as i64);
            let again = std::mem::take(&mut *trace.lock().unwrap());
            let mut path = nodes[0].clone();
            let mut expected = vec![path.get(&ctx)];
            while path.id() != &edited {
                path = path
                    .children(&ctx)
                    .into_iter()
                    .find(|child| contains(&ctx, child, edited))
                    .unwrap();
                expected.insert(0, path.get(&ctx));
            }
            assert_eq!(again, expected);
        }
    }

    fn contains(
        ctx: &ThreadSafeContext,
        node: &ThreadSafeSourceTree<usize, i64>,
        id: usize,
    ) -> bool {
        node.id() == &id
            || node
                .children(ctx)
                .iter()
                .any(|child| contains(ctx, child, id))
    }
}
