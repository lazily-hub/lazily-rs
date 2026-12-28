//! The execution model abstraction for the reactive-graph conformance corpus
//! (`#lzspecedgeindex`).
//!
//! The corpus describes graph behaviour, not a particular context type, so the
//! runner is parameterised over the execution model rather than written against
//! `Context`. `lazily` ships three execution models and the disposal/teardown
//! contract must hold in all of them — leaks in the thread-safe and async paths
//! are the ones hardest to notice and hardest to reproduce, so those are
//! precisely the ones that need a contract to conform to.
//!
//! Implementations live next to the runner in `reactive_graph_conformance.rs`.
//!
//! ## Why the model builds the closures
//!
//! Trait methods take *data* (`reads`, `offset`, a name) rather than a closure.
//! Each execution model has different bounds on what a compute may capture —
//! `Context` requires only `'static`, `ThreadSafeContext` additionally requires
//! `Send + Sync`, and `AsyncContext` wants an async block — so building the
//! closure inside each impl keeps those bounds where they belong instead of
//! forcing the union of all three onto the runner.
//!
//! ## Why `read` is synchronous
//!
//! The async model blocks on its own runtime internally. Making the trait async
//! would drag an executor into the default-feature `Context` test, which has no
//! tokio dependency; pushing the blocking into the one model that needs it
//! keeps the engine executor-free.

use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Arc, Mutex};

use lazily::{GraphNode, ReactiveGraph};

/// Shared effect run / cleanup log. `Arc<Mutex<_>>` rather than `Rc<RefCell<_>>`
/// because thread-safe compute closures must be `Send + Sync`.
pub type Log = Arc<Mutex<Vec<String>>>;

pub fn log_push(log: &Log, name: &str) {
    log.lock().unwrap().push(name.to_owned());
}

pub fn log_snapshot(log: &Log) -> Vec<String> {
    log.lock().unwrap().clone()
}

/// Set when a read performed *inside* a compute or effect callback hit a
/// disposed node.
///
/// The callback must not unwind: `Context` pushes and pops its tracking frame
/// without an RAII guard, so unwinding out of a compute would strand a frame on
/// the thread-local stack and corrupt every later read. Catching inside the
/// callback and recording here keeps the stack balanced while still letting the
/// top-level read surface `read_after_dispose`.
pub type Poison = Arc<AtomicBool>;

/// Cumulative compute-invocation counter for one derived node, backing the
/// corpus's `computes_of` assertion (`#lzsignaleager`).
///
/// The engine owns one of these per node id and hands it to the model, which
/// increments it *inside* the compute closure it synthesizes. That placement is
/// the whole point: the counter can only move when the runtime actually invokes
/// compute, so a binding that defers materialization cannot make the count move
/// by merely creating the node, and one that recomputes on every read cannot
/// hide the extra work. Counting anywhere on the outside — at the call site, at
/// creation, per `set_cell` — would measure the runner's intent rather than the
/// runtime's behaviour, which is exactly the difference an eager signal and the
/// lazy memo it is built on are distinguished by.
///
/// `Arc<_>` rather than `Rc<Cell<usize>>` because thread-safe and async compute
/// closures must be `Send + Sync`.
///
/// It also carries the `fail_next` arming, so the "count this run" and "is this
/// run armed to fail" decisions happen at one place in one order: the count
/// moves FIRST, so an armed run is counted exactly like a successful one. That
/// ordering is what lets `failed_compute_is_never_cached.json` assert the retry
/// on `computes_of` rather than on the error — a binding that caches a failure
/// raises the same error on every read while running the body once.
#[derive(Debug, Default)]
pub struct ComputeCounter {
    count: AtomicUsize,
    armed: AtomicUsize,
}

pub type Computes = Arc<ComputeCounter>;

/// The panic payload a `fail_next`-armed compute body raises. A runner-owned
/// sentinel, not a library error: the contract under test is that the library
/// does not CACHE it.
pub const COMPUTE_FAILED: &str = "reactive-graph: compute_failed (fail_next)";

/// Count this invocation and report whether it is armed to fail.
pub fn count_computes(computes: &Computes) -> bool {
    use std::sync::atomic::Ordering::SeqCst;
    computes.count.fetch_add(1, SeqCst);
    loop {
        let n = computes.armed.load(SeqCst);
        if n == 0 {
            return false;
        }
        if computes
            .armed
            .compare_exchange(n, n - 1, SeqCst, SeqCst)
            .is_ok()
        {
            return true;
        }
    }
}

/// Arm the next `n` computes of this node to fail.
pub fn arm_failure(computes: &Computes, n: usize) {
    computes
        .armed
        .fetch_add(n.max(1), std::sync::atomic::Ordering::SeqCst);
}

pub fn computes_seen(computes: &Computes) -> usize {
    computes.count.load(std::sync::atomic::Ordering::SeqCst)
}

/// Cumulative merge-fold counter for one merge cell, backing the corpus's
/// `merges_of` assertion (`#lzmergefeed`).
///
/// Like [`Computes`], this is the runner's own instrument: the library folds a
/// value but does not count folds, so the runner increments this once per
/// *observable fold* — at the explicit `merge()` call site, and inside the feed
/// effect body each time it runs. That placement is the point: a binding that
/// deferred the fold, or unified the exact and flush-granular paths, moves the
/// count away from the fixture's expectation while every value assertion under
/// an idempotent policy still passes. `merges_of` is what separates "folded
/// three times" from "folded once", which value alone cannot under `KeepLatest`.
pub type Merges = Arc<AtomicUsize>;

pub fn count_merge(merges: &Merges) {
    merges.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

pub fn merges_seen(merges: &Merges) -> usize {
    merges.load(std::sync::atomic::Ordering::SeqCst)
}

/// What an effect body returns from each run (`#lzeffectvoid`), selected by the
/// `effect` op's optional `cleanup` field.
///
/// The library spells "no cleanup" as a body that returns `()` (sync models) or
/// `None` (async); a no-op cleanup closure would be observationally identical to
/// a real one and test nothing, so `None` here never means "an empty closure".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupShape {
    /// Every run returns a cleanup closure. The default when `cleanup` is absent.
    EveryRun,
    /// Every run returns the binding's idiomatic no-cleanup form.
    None,
    /// Odd-numbered runs (the run at creation is run 1) return a cleanup;
    /// even-numbered runs return none.
    Alternate,
}

impl CleanupShape {
    /// Parse the op's `cleanup` field. Anything but an absent field or one of
    /// the three named strings is a hard runner failure, never a silent default.
    pub fn parse(fixture: &str, raw: Option<&serde_json::Value>) -> Self {
        match raw {
            None => Self::EveryRun,
            Some(serde_json::Value::String(s)) => match s.as_str() {
                "every_run" => Self::EveryRun,
                "none" => Self::None,
                "alternate" => Self::Alternate,
                other => panic!("{fixture}: unknown effect cleanup shape {other:?}"),
            },
            Some(other) => panic!("{fixture}: effect cleanup must be a string, got {other}"),
        }
    }

    /// Whether 1-based run `run` of an `Alternate` effect returns a cleanup.
    pub fn alternate_returns_cleanup(run: usize) -> bool {
        run % 2 == 1
    }
}

/// A handle to a node in whichever graph is under test.
///
/// Parameterised by the *library* trait, not by the test model, so the generic
/// helpers below are ordinary `ReactiveGraph` code rather than test-only code.
pub enum Ref<G: ReactiveGraph> {
    Cell(G::Source<i64>),
    Slot(G::Computed<i64>),
    Effect(G::Effect),
}

// Derived impls would demand `G: Clone + Copy`, which is not what is wanted:
// the *handles* are Copy, the graph is not.
impl<G: ReactiveGraph> Clone for Ref<G> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<G: ReactiveGraph> Copy for Ref<G> {}

/// Tear down whatever node a `Ref` names.
///
/// Written once, against `ReactiveGraph`, and used for all three execution
/// models. This is the point of the bound-free base trait: teardown code needs
/// nothing about the value type.
pub fn dispose<G: ReactiveGraph>(graph: &G, node: Ref<G>) {
    match node {
        Ref::Cell(h) => graph.dispose_cell(&h),
        Ref::Slot(h) => graph.dispose_slot(&h),
        Ref::Effect(h) => graph.dispose_effect(&h),
    }
}

/// Size of a node's reverse edge set, for any handle kind.
pub fn dependents_of<G: ReactiveGraph>(graph: &G, node: Ref<G>) -> usize {
    match node {
        Ref::Cell(h) => graph.dependent_count(&h),
        Ref::Slot(h) => graph.dependent_count(&h),
        Ref::Effect(h) => graph.dependent_count(&h),
    }
}

/// Size of a node's forward edge set, for any handle kind.
pub fn dependencies_of<G: ReactiveGraph>(graph: &G, node: Ref<G>) -> usize {
    match node {
        Ref::Cell(h) => graph.dependency_count(&h),
        Ref::Slot(h) => graph.dependency_count(&h),
        Ref::Effect(h) => graph.dependency_count(&h),
    }
}

/// The allocator slot named by a handle, independent of its node kind.
///
/// The stale-handle fixture uses this to prove that it actually exercised an
/// ABA reuse rather than disposing an unrelated node and observing no effect.
pub fn same_raw_node_id<G: ReactiveGraph>(left: Ref<G>, right: Ref<G>) -> bool {
    let left = match left {
        Ref::Cell(h) => h.node_id(),
        Ref::Slot(h) => h.node_id(),
        Ref::Effect(h) => h.node_id(),
    };
    let right = match right {
        Ref::Cell(h) => h.node_id(),
        Ref::Slot(h) => h.node_id(),
        Ref::Effect(h) => h.node_id(),
    };
    // An id names one node, so `==` tells the two apart. `Debug` shows the slot.
    format!("{left:?}") == format!("{right:?}")
}

/// Canonical fixture spelling for a handle's node kind.
pub fn node_kind<G: ReactiveGraph>(node: Ref<G>) -> &'static str {
    match node {
        Ref::Cell(_) => "cell",
        Ref::Slot(_) => "computed",
        Ref::Effect(_) => "effect",
    }
}

/// Whether the handle exposes a write operation in the Cell kernel.
pub fn is_writable<G: ReactiveGraph>(node: Ref<G>) -> bool {
    matches!(node, Ref::Cell(_))
}

/// Nodes owned by a teardown scope, created through it rather than through the
/// context directly.
pub trait ScopeModel<M: GraphModel> {
    fn source(&self, value: i64) -> <M::Graph as ReactiveGraph>::Source<i64>;
    fn computed(
        &self,
        reads: &[Ref<M::Graph>],
        offset: i64,
        computes: &Computes,
    ) -> <M::Graph as ReactiveGraph>::Computed<i64>;
    fn effect(
        &self,
        name: &str,
        reads: &[Ref<M::Graph>],
        cleanup: CleanupShape,
    ) -> <M::Graph as ReactiveGraph>::Effect;
    /// How many nodes the scope currently owns.
    ///
    /// There is deliberately no scoped `signal` here: `TeardownScope` and its
    /// thread-safe/async counterparts expose no signal constructor, and the
    /// `#lzsignaleager` fixtures create every signal through the context. A
    /// trait method no impl could honour would have to be synthesized out of a
    /// scoped memo plus a scoped effect, which would test the runner's
    /// reconstruction of a signal rather than the library's.
    fn owned(&self) -> usize;
    /// Cancel the scope's teardown; ending it afterwards disposes nothing.
    fn disarm(self);
}

/// One of `lazily`'s execution models, as the conformance corpus needs to drive
/// it.
/// The test-side adapter over one execution model.
///
/// Everything *structural* — disposal, degree counts, scope teardown — is
/// delegated to the library's [`ReactiveGraph`] via `graph()` and the free
/// functions above, which is the acceptance test for that trait: the engine's
/// teardown and introspection paths are ordinary generic library code.
///
/// What stays here is the read discipline, which the library deliberately
/// splits across `SyncReactiveGraph` / `AsyncReactiveGraph`. A single engine
/// cannot be generic over both — one returns values and the other futures — so
/// this adapter bridges them by blocking inside the async model, and that
/// bridge is a test concern rather than a library one.
pub trait GraphModel: Sized {
    /// The library graph this model drives.
    type Graph: ReactiveGraph;
    type Scope<'a>: ScopeModel<Self>
    where
        Self: 'a;
    /// This model's signal handle.
    ///
    /// An associated type rather than a variant of [`Ref`] because a signal is
    /// not a graph node: it is a memoized slot *plus* a puller effect, and the
    /// pair is what `dispose_signal` needs. `Ref` is parameterised by
    /// `ReactiveGraph`, which has no signal associated type precisely because
    /// `Signal` is a derived construct rather than a primitive. Keeping signals
    /// out of `Ref` also keeps the structural operations (`dispose`,
    /// `dependents_of`) honest — they operate on nodes, and a signal is two.
    type Signal;

    /// Name used in assertion messages and the per-model divergence ledger.
    const NAME: &'static str;

    fn create() -> Self;

    /// The underlying graph, for the trait-generic structural operations.
    fn graph(&self) -> &Self::Graph;

    fn source(&self, value: i64) -> <Self::Graph as ReactiveGraph>::Source<i64>;
    fn computed(
        &self,
        reads: &[Ref<Self::Graph>],
        offset: i64,
        computes: &Computes,
    ) -> <Self::Graph as ReactiveGraph>::Computed<i64>;
    /// A plain sink effect over `reads` whose body returns what `cleanup`
    /// selects (`#lzeffectvoid`). The run counter `Alternate` needs lives inside
    /// the body closure the library invokes, never at the call site.
    fn effect(
        &self,
        name: &str,
        reads: &[Ref<Self::Graph>],
        cleanup: CleanupShape,
    ) -> <Self::Graph as ReactiveGraph>::Effect;

    /// Create an eager signal over `reads`, computing `sum(reads) + offset` —
    /// the same compute convention as [`computed`](Self::computed), so the two
    /// are directly comparable and the only difference the corpus can observe
    /// is *when* compute ran.
    fn signal(&self, reads: &[Ref<Self::Graph>], offset: i64, computes: &Computes) -> Self::Signal;

    /// Read a signal's materialized value.
    fn read_signal(&self, signal: &Self::Signal) -> Result<i64, ()>;

    /// Dispose a signal's eager puller ONLY. The backing slot survives and
    /// reverts to lazy recompute-on-read (`#lzsignaleager` clause 4).
    fn dispose_signal(&self, signal: &Self::Signal);

    /// Create a merge cell (`#lzmergefeed`): a `Source` whose write folds
    /// under a `MergePolicy` rather than replaces. A merge cell is an ordinary
    /// cell node — the policy lives in how it is written, not in the node — so
    /// this returns the same `Source<i64>` handle a plain `cell` does, and
    /// [`merge`](Self::merge) / [`feed_effect`](Self::feed_effect) fold into it
    /// under `Sum`. The corpus only ever uses the `Sum` policy here.
    fn merge_cell(&self, value: i64) -> <Self::Graph as ReactiveGraph>::Source<i64> {
        self.source(value)
    }

    /// Fold `op` into a merge cell under `Sum` (an explicit `merge()` call), then
    /// settle. Exact: one fold per call, the caller counting the ops.
    fn merge(&self, cell: <Self::Graph as ReactiveGraph>::Source<i64>, op: i64);

    /// An effect that reads `reads` and folds their sum into `target` under
    /// `Sum` — the feed construction (§9.2.3). The edge belongs to the effect
    /// (it reads `reads`); the merge cell acquires none. `merges` is incremented
    /// once per run, inside the effect body, so the count moves only when the
    /// runtime actually folds.
    fn feed_effect(
        &self,
        name: &str,
        reads: &[Ref<Self::Graph>],
        target: <Self::Graph as ReactiveGraph>::Source<i64>,
        merges: &Merges,
    ) -> <Self::Graph as ReactiveGraph>::Effect;

    /// An effect that reads `own` and writes `own + 1` back into it — a
    /// scheduler-closed feedback loop that diverges under `KeepLatest`
    /// (`#lzfeedbackdrain`). The loop closes through the scheduler, not the
    /// graph, so a bounded drain is the only structural exit; a model without
    /// one builds a non-writing stand-in and reports `drain_exhausted = false`.
    fn diverge_effect(
        &self,
        name: &str,
        own: <Self::Graph as ReactiveGraph>::Source<i64>,
    ) -> <Self::Graph as ReactiveGraph>::Effect;

    /// Whether the most recent settle exhausted its effect-drain budget
    /// (`#lzfeedbackdrain`). `false` for a model with no drain bound.
    fn drain_exhausted(&self) -> bool {
        false
    }

    /// Reset the drain-exhaustion observable so the next op is measured alone.
    fn clear_drain(&self) {}

    /// Apply every write and merge inside ONE batch.
    ///
    /// The corpus's `batch` op carries its whole write and merge lists, so no
    /// nesting state is needed and the outermost-exit flush is the only flush.
    /// Writes and merges both fold synchronously inside the batch; only the
    /// downstream cascade (and any feed effect's rerun) defers to batch exit.
    fn batch(
        &self,
        writes: &[(<Self::Graph as ReactiveGraph>::Source<i64>, i64)],
        merges: &[(<Self::Graph as ReactiveGraph>::Source<i64>, i64)],
    );

    /// Read a node's value. `Err` is the corpus's `read_after_dispose`.
    fn read(&self, node: Ref<Self::Graph>) -> Result<i64, ()>;
    fn set_cell(&self, cell: <Self::Graph as ReactiveGraph>::Source<i64>, value: i64);

    fn is_effect_active(&self, effect: <Self::Graph as ReactiveGraph>::Effect) -> bool;

    fn scope(&self) -> Self::Scope<'_>;

    /// Effects that have run, in order.
    fn run_log(&self) -> &Log;
    /// Effect cleanups that have run, in order.
    fn cleanup_log(&self) -> &Log;
    /// Whether a nested read hit a disposed node since the flag was last reset.
    fn poison(&self) -> &Poison;

    /// Drive the model to quiescence before assertions are evaluated.
    ///
    /// Synchronous models are already quiescent when an op returns, so this
    /// defaults to a no-op. Async effects are *spawned*, so the async model must
    /// let the runtime run them before `observed_by`, `observed_count`, or any
    /// degree assertion can mean anything.
    ///
    /// This changes *when* the corpus's assertions are evaluated, never *what*
    /// they assert: an effect that never runs still fails.
    fn settle(&self) {}
}
