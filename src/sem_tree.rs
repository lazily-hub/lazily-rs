//! Memoized semantic tree over a [`SourceTree`] (#lzsemtree).
//!
//! The syntactic document tree ([`SourceTree`]) holds *input* cells; the **semantic**
//! tree (e.g. "unresolved prompts", "drainable heads", "section summaries") is a
//! layer of **memoized `computed` nodes** derived from it. [`SemTree`] builds one
//! memoized slot per node that folds `(node value, child derived values) -> D`.
//!
//! Because each node has its own guarded [`computed`](crate::Context::computed) slot and a parent
//! reads its *children's* derived slots (not their raw cells), the derivation is
//! **incremental and glitch-free**: editing one node recomputes only that node's
//! **ancestor chain** — a sibling subtree's derived value stays cached. And the
//! memo guard means a node edit that doesn't change the folded result stops the
//! recompute from propagating to the parent at all. This is the lazy-pull win on
//! a real agent-doc-shaped query (don't materialize semantics eagerly — derive
//! them, and pay only for what actually changed).
//!
//! Incrementality covers **value edits, removals, and reorders** of children. A
//! child **insertion** adds a node the captured fold doesn't know about yet, so
//! after structural growth call [`SemTree::build`] again (a rebuild is cheap —
//! it only allocates slots; unchanged subtrees still won't recompute on later
//! edits).
//!
//! ```
//! use lazily::{SourceTree, SemTree, Context};
//!
//! let ctx = Context::new();
//! let root: SourceTree<&'static str, i32> = SourceTree::leaf(&ctx, "root", 0);
//! let a = root.insert_child(&ctx, "a", 1);
//! a.insert_child(&ctx, "a1", 10);
//! root.insert_child(&ctx, "b", 2);
//!
//! // Derived: sum of every node's value in the subtree.
//! let sums = SemTree::build(&ctx, &root, |v: &i32, kids: &[i32]| v + kids.iter().sum::<i32>());
//! assert_eq!(sums.value(&ctx), 13); // 0 + (1 + 10) + 2
//! ```

use std::cell::OnceCell;
use std::collections::HashMap;
use std::hash::Hash;
use std::rc::Rc;

use crate::Context;
use crate::cell::Computed;
use crate::source_tree::SourceTree;

/// A shared fold `(node value, children derived) -> derived`.
type FoldFn<V, D> = Rc<dyn Fn(&V, &[D]) -> D>;

/// A memoized semantic derivation over a [`SourceTree`]: one `memo` slot per node,
/// each folding `(node value, child derived values) -> D`.
pub struct SemTree<Id, D> {
    root: Computed<D>,
    nodes: HashMap<Id, Computed<D>>,
}

impl<Id, D> SemTree<Id, D>
where
    Id: Eq + Hash + Clone + 'static,
    D: PartialEq + Clone + 'static,
{
    /// Build the semantic tree from `root`, folding each node with `fold`
    /// (`fold(node_value, children_derived) -> derived`). Children are folded in
    /// the tree's current order.
    pub fn build<V>(
        ctx: &Context,
        root: &SourceTree<Id, V>,
        fold: impl Fn(&V, &[D]) -> D + 'static,
    ) -> Self
    where
        V: PartialEq + Clone + 'static,
    {
        let fold: FoldFn<V, D> = Rc::new(fold);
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

    /// Read the derived value at the root (reactive).
    pub fn value(&self, ctx: &Context) -> D {
        ctx.get(&self.root)
    }

    /// The derived slot for a node id, if it was present at build time.
    pub fn node(&self, id: &Id) -> Option<Computed<D>> {
        self.nodes.get(id).copied()
    }

    /// Read the derived value at a node id, if present (reactive).
    pub fn node_value(&self, ctx: &Context, id: &Id) -> Option<D> {
        self.nodes.get(id).map(|s| ctx.get(s))
    }
}

/// One node of the tree a [`SemTree`] was built over. The nodes sit in one flat
/// list and name each other by position, so neither walking nor dropping them
/// depends on how deep the tree is.
struct Derived<Id, V, D> {
    source: SourceTree<Id, V>,
    children: HashMap<Id, usize>,
    slot: Computed<D>,
}

type DerivedNodes<Id, V, D> = Rc<OnceCell<Vec<Derived<Id, V, D>>>>;

/// Create one slot per node, children before their parent.
fn derive<Id, V, D>(
    ctx: &Context,
    root: &SourceTree<Id, V>,
    fold: &FoldFn<V, D>,
    nodes: &mut HashMap<Id, Computed<D>>,
) -> Computed<D>
where
    Id: Eq + Hash + Clone + 'static,
    V: PartialEq + Clone + 'static,
    D: PartialEq + Clone + 'static,
{
    struct Frame<Id, V> {
        source: SourceTree<Id, V>,
        rest: std::vec::IntoIter<SourceTree<Id, V>>,
        children: HashMap<Id, usize>,
    }
    // No tracking frame is active here, so reading children does not create a
    // spurious subscription.
    let open = |source: SourceTree<Id, V>| Frame {
        rest: source.children(ctx).into_iter(),
        source,
        children: HashMap::new(),
    };

    let shared: DerivedNodes<Id, V, D> = Rc::new(OnceCell::new());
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
    ctx: &Context,
    node: SourceTree<Id, V>,
    fold: &FoldFn<V, D>,
    shared: &DerivedNodes<Id, V, D>,
    at: usize,
) -> Computed<D>
where
    Id: Eq + Hash + Clone + 'static,
    V: PartialEq + Clone + 'static,
    D: PartialEq + Clone + 'static,
{
    let fold = Rc::clone(fold);
    let shared = Rc::clone(shared);
    ctx.computed(move |ctx| {
        let value = node.get(ctx); // subscribe to this node's value cell
        // Subscribe to child order/membership and fold children in current order.
        let ids = node.child_ids(ctx);
        let derived = shared.get().expect("set before any slot can be read");
        refresh_below(ctx.untracked(), derived, at, &ids);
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
fn refresh_below<Id, V, D>(ctx: &Context, derived: &[Derived<Id, V, D>], at: usize, ids: &[Id])
where
    Id: Eq + Hash + Clone + 'static,
    V: PartialEq + Clone + 'static,
    D: PartialEq + Clone + 'static,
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
        push_stale(&mut pending, at, &node.source.child_ids(ctx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a small tree: root -> {a -> {a1, a2}, b -> {b1}}.
    fn tree(ctx: &Context) -> SourceTree<&'static str, i32> {
        let root = SourceTree::leaf(ctx, "root", 0);
        let a = root.insert_child(ctx, "a", 1);
        a.insert_child(ctx, "a1", 10);
        a.insert_child(ctx, "a2", 20);
        let b = root.insert_child(ctx, "b", 2);
        b.insert_child(ctx, "b1", 100);
        root
    }

    fn sum_tree(ctx: &Context, root: &SourceTree<&'static str, i32>) -> SemTree<&'static str, i32> {
        SemTree::build(ctx, root, |v: &i32, kids: &[i32]| {
            v + kids.iter().sum::<i32>()
        })
    }

    #[test]
    fn folds_whole_subtree() {
        let ctx = Context::new();
        let root = tree(&ctx);
        let sums = sum_tree(&ctx, &root);
        assert_eq!(sums.value(&ctx), 133); // 0 + (1+10+20) + (2+100)
        assert_eq!(sums.node_value(&ctx, &"a"), Some(31));
        assert_eq!(sums.node_value(&ctx, &"b"), Some(102));
    }

    #[test]
    fn edit_recomputes_only_ancestor_chain_not_siblings() {
        let ctx = Context::new();
        let root = tree(&ctx);
        let sums = sum_tree(&ctx, &root);
        // Prime all derived slots.
        assert_eq!(sums.value(&ctx), 133);
        let a_slot = sums.node(&"a").unwrap();
        let b_slot = sums.node(&"b").unwrap();
        assert!(ctx.is_set(&a_slot) && ctx.is_set(&b_slot));

        // Edit a node inside subtree B.
        root.child(&"b")
            .unwrap()
            .child(&"b1")
            .unwrap()
            .set(&ctx, 200);

        // Subtree A's derived value stays cached (sibling isolation, the lazy win).
        assert!(ctx.is_set(&a_slot), "sibling subtree must NOT recompute");
        // B's chain and the root update on demand.
        assert_eq!(sums.node_value(&ctx, &"b"), Some(202));
        assert_eq!(sums.value(&ctx), 233);
        assert_eq!(sums.node_value(&ctx, &"a"), Some(31));
    }

    #[test]
    fn memo_guard_stops_propagation_when_result_unchanged() {
        use std::cell::Cell as StdCell;
        use std::rc::Rc;

        let ctx = Context::new();
        // Derived: COUNT of nodes whose value is negative ("unresolved").
        let root = SourceTree::leaf(&ctx, "root", 0);
        let a = root.insert_child(&ctx, "a", -1); // unresolved
        a.insert_child(&ctx, "a1", 5);
        root.insert_child(&ctx, "b", 7);
        let count = SemTree::build(&ctx, &root, |v: &i32, kids: &[i32]| {
            (if *v < 0 { 1 } else { 0 }) + kids.iter().sum::<i32>()
        });

        // A downstream consumer of the derived root; count how often it re-runs.
        let calls = Rc::new(StdCell::new(0usize));
        let observer = ctx.computed({
            let calls = Rc::clone(&calls);
            let root_slot = count.root();
            move |ctx| {
                calls.set(calls.get() + 1);
                ctx.get(&root_slot)
            }
        });
        assert_eq!(ctx.get(&observer), 1);
        assert_eq!(calls.get(), 1);

        // Change a positive node to another positive value: the derived count is
        // unchanged, so the memo guard keeps the downstream consumer from
        // re-running its closure.
        root.child(&"b").unwrap().set(&ctx, 9);
        assert_eq!(ctx.get(&observer), 1);
        assert_eq!(
            calls.get(),
            1,
            "memo guard: unchanged derived count must not re-run the downstream consumer"
        );

        // Flipping a node to negative DOES change the count -> consumer re-runs.
        root.child(&"b").unwrap().set(&ctx, -3);
        assert_eq!(ctx.get(&observer), 2);
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn removal_and_reorder_update_derivation() {
        let ctx = Context::new();
        let root = tree(&ctx);
        let sums = sum_tree(&ctx, &root);
        assert_eq!(sums.value(&ctx), 133);

        // Remove subtree b -> its 102 drops out.
        root.remove_child(&ctx, &"b");
        assert_eq!(sums.value(&ctx), 31); // 0 + (1+10+20)

        // Reorder a's children (no value change) -> sum stays the same.
        root.child(&"a").unwrap().move_child(&ctx, &"a2", 0);
        assert_eq!(sums.node_value(&ctx, &"a"), Some(31));
    }

    #[test]
    fn agent_doc_shaped_unresolved_prompt_count() {
        // A document-shaped tree where a node value of `true` = an unresolved
        // prompt; derive the per-subtree unresolved count (a real semantic query).
        let ctx = Context::new();
        let doc = SourceTree::leaf(&ctx, "doc", false);
        let ex = doc.insert_child(&ctx, "exchange", false);
        ex.insert_child(&ctx, "q1", true); // unresolved
        ex.insert_child(&ctx, "q2", false);
        let q = doc.insert_child(&ctx, "queue", false);
        q.insert_child(&ctx, "h1", true); // unresolved

        let unresolved = SemTree::build(&ctx, &doc, |v: &bool, kids: &[usize]| {
            (*v as usize) + kids.iter().sum::<usize>()
        });
        assert_eq!(unresolved.value(&ctx), 2);
        assert_eq!(unresolved.node_value(&ctx, &"exchange"), Some(1));

        // Resolve q1 -> exchange's count drops, queue's stays cached.
        let queue_slot = unresolved.node(&"queue").unwrap();
        ex.child(&"q1").unwrap().set(&ctx, false);
        assert!(ctx.is_set(&queue_slot), "unrelated subtree stays cached");
        assert_eq!(unresolved.value(&ctx), 1);
        assert_eq!(unresolved.node_value(&ctx, &"exchange"), Some(0));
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
        let ctx = Context::new();
        let root = SourceTree::leaf(&ctx, 0usize, 1i64);
        let mut leaf = root.clone();
        for id in 1..N {
            leaf = leaf.insert_child(&ctx, id, 1);
        }
        let sums = SemTree::build(&ctx, &root, |v: &i64, kids: &[i64]| {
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
    fn fold_recursive(ctx: &Context, node: &SourceTree<usize, i64>, trace: &mut Vec<i64>) -> i64 {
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
            let ctx = Context::new();
            let mut nodes = vec![SourceTree::leaf(&ctx, 0usize, 0i64)];
            for id in 1..2 + rng.below(30) {
                let parent = nodes[rng.below(nodes.len())].clone();
                nodes.push(parent.insert_child(&ctx, id, id as i64));
            }
            let trace: Rc<std::cell::RefCell<Vec<i64>>> =
                Rc::new(std::cell::RefCell::new(Vec::new()));
            let sums = SemTree::build(&ctx, &nodes[0], {
                let trace = Rc::clone(&trace);
                move |v: &i64, kids: &[i64]| {
                    trace.borrow_mut().push(*v);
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
            assert_eq!(std::mem::take(&mut *trace.borrow_mut()), expected);

            // An edit folds the edited node and its ancestors again, nothing else.
            let edited = rng.below(nodes.len());
            nodes[edited].set(&ctx, 1000);
            assert_eq!(sums.value(&ctx), sum + 1000 - edited as i64);
            let again = std::mem::take(&mut *trace.borrow_mut());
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

    fn contains(ctx: &Context, node: &SourceTree<usize, i64>, id: usize) -> bool {
        node.id() == &id
            || node
                .children(ctx)
                .iter()
                .any(|child| contains(ctx, child, id))
    }
}
