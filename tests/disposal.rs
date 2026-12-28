//! Disposal in all three contexts and both engines:
//!
//! - An id outlives its node in scopes, queues and handles. It never reaches the
//!   node that has the slot of the old one now.
//! - No user code runs while a lock of the context is held. What a node captured
//!   may use the context when it is dropped.
//! - An effect gets its cleanup, also when dropping what it captured panics.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use lazily::{GraphNode, ReactiveGraph};

/// Something to do with the context.
type Action<G> = Arc<dyn Fn(&'static G) + Send + Sync>;

/// Panic without the message of the panic hook.
fn raise(message: &'static str) -> ! {
    resume_unwind(Box::new(message))
}

/// The message of the panic that leaves `run`, or `""` when none does.
fn panic_of<R>(run: impl FnOnce() -> R) -> &'static str {
    match catch_unwind(AssertUnwindSafe(run)) {
        Ok(_) => "",
        Err(payload) => payload.downcast_ref::<&'static str>().expect("a message"),
    }
}

/// What happened, in order.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<&'static str>>>);

impl Log {
    fn add(&self, entry: &'static str) {
        self.0.lock().unwrap().push(entry);
    }
    /// An action that logs `entry`.
    fn adds<G>(&self, entry: &'static str) -> Action<G> {
        let log = self.clone();
        Arc::new(move |_| log.add(entry))
    }
    fn take(&self) -> Vec<&'static str> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

/// Runs `on_drop` with the context when it is dropped.
struct Held<G: 'static> {
    graph: &'static G,
    on_drop: Action<G>,
}

impl<G> Drop for Held<G> {
    fn drop(&mut self) {
        (self.on_drop)(self.graph);
    }
}

/// A value that holds something. Only the number is compared.
struct Value<G: 'static> {
    number: i32,
    _held: Option<Arc<Held<G>>>,
}

impl<G> Clone for Value<G> {
    fn clone(&self) -> Self {
        Value {
            number: self.number,
            _held: self._held.clone(),
        }
    }
}

impl<G> PartialEq for Value<G> {
    fn eq(&self, other: &Self) -> bool {
        self.number == other.number
    }
}

fn plain<G>(number: i32) -> Value<G> {
    Value {
        number,
        _held: None,
    }
}

fn holding<G>(number: i32, held: Held<G>) -> Value<G> {
    Value {
        number,
        _held: Some(Arc::new(held)),
    }
}

/// What the tests need of a context beyond `ReactiveGraph`.
trait Graph: ReactiveGraph + Sized + 'static {
    /// Whether one queue holds the effects that are due.
    const RUNS_IN_TURN: bool = true;

    fn source(&self, value: i32) -> Self::Source<i32>;
    fn get(&self, source: &Self::Source<i32>) -> i32;
    fn set(&self, source: &Self::Source<i32>, value: i32);
    fn clear(&self, computed: &Self::Computed<Value<Self>>);
    fn is_active(&self, effect: &Self::Effect) -> bool;
    /// Wait until every effect that is due has run.
    fn settle(&self) {}

    fn value_source(&self, value: Value<Self>) -> Self::Source<Value<Self>>;
    fn number_in(&self, source: &Self::Source<Value<Self>>) -> i32;
    fn set_value(&self, source: &Self::Source<Value<Self>>, value: Value<Self>);
    /// A computed that reads `source` and then calls `compute`.
    fn computed(
        &'static self,
        source: Self::Source<i32>,
        compute: impl Fn(&'static Self, i32) -> Value<Self> + Clone + Send + Sync + 'static,
        held: Option<Held<Self>>,
    ) -> Self::Computed<Value<Self>>;
    fn number(&self, computed: &Self::Computed<Value<Self>>) -> i32;
    /// An effect that calls `run`, then reads `sources`, and has a cleanup.
    fn effect(
        &'static self,
        sources: Vec<Self::Source<i32>>,
        run: Action<Self>,
        cleanup: Action<Self>,
        held: Option<Held<Self>>,
    ) -> Self::Effect;

    fn own_source(scope: &Self::Scope<'_>) -> Self::Source<i32>;
    fn own_computed(scope: &Self::Scope<'_>) -> Self::Computed<i32>;
    fn own_effect(scope: &Self::Scope<'_>) -> Self::Effect;
}

fn held<G>(graph: &'static G, on_drop: impl Fn(&'static G) + Send + Sync + 'static) -> Held<G> {
    Held {
        graph,
        on_drop: Arc::new(on_drop),
    }
}

/// Something that a callback takes once.
struct Later<T>(Arc<Mutex<Option<T>>>);

// SAFETY: a test of `Context` uses one thread, and what the tests of the other
// contexts put in here is `Send`.
unsafe impl<T> Send for Later<T> {}
unsafe impl<T> Sync for Later<T> {}

impl<T> Clone for Later<T> {
    fn clone(&self) -> Self {
        Later(Arc::clone(&self.0))
    }
}

impl<T> Later<T> {
    fn new() -> Self {
        Later(Arc::default())
    }
    fn put(&self, handle: T) {
        *self.0.lock().unwrap() = Some(handle);
    }
    fn take(&self) -> Option<T> {
        self.0.lock().unwrap().take()
    }
}

/// Uses every lock of the context.
fn use_context<G: Graph>(graph: &'static G) {
    let source = graph.source(1);
    graph.set(&source, 2);
    assert_eq!(graph.get(&source), 2);
    drop(graph.scope());
    graph.dispose_cell(&source);
}

fn slot_of(node: &impl GraphNode) -> String {
    format!("{:?}", node.node_id())
}

macro_rules! sync_graph {
    ($context:ty, $scope:ty) => {
        impl Graph for $context {
            fn source(&self, value: i32) -> Source<i32> {
                <$context>::source(self, value)
            }
            fn get(&self, source: &Source<i32>) -> i32 {
                <$context>::get(self, source)
            }
            fn set(&self, source: &Source<i32>, value: i32) {
                <$context>::set(self, source, value);
            }
            fn clear(&self, computed: &Computed<Value<Self>>) {
                clear(self, computed);
            }
            fn is_active(&self, effect: &Effect) -> bool {
                self.is_effect_active(effect)
            }
            fn value_source(&self, value: Value<Self>) -> Source<Value<Self>> {
                <$context>::source(self, value)
            }
            fn number_in(&self, source: &Source<Value<Self>>) -> i32 {
                <$context>::get(self, source).number
            }
            fn set_value(&self, source: &Source<Value<Self>>, value: Value<Self>) {
                <$context>::set(self, source, value);
            }
            fn computed(
                &'static self,
                source: Source<i32>,
                compute: impl Fn(&'static Self, i32) -> Value<Self> + Clone + Send + Sync + 'static,
                held: Option<Held<Self>>,
            ) -> Computed<Value<Self>> {
                <$context>::computed(self, move |cx| {
                    let _ = &held;
                    compute(self, cx.get(&source))
                })
            }
            fn number(&self, computed: &Computed<Value<Self>>) -> i32 {
                <$context>::get(self, computed).number
            }
            fn effect(
                &'static self,
                sources: Vec<Source<i32>>,
                run: Action<Self>,
                cleanup: Action<Self>,
                held: Option<Held<Self>>,
            ) -> Effect {
                <$context>::effect(self, move |cx| {
                    let _ = &held;
                    run(self);
                    for source in &sources {
                        cx.get(source);
                    }
                    let cleanup = Arc::clone(&cleanup);
                    move || cleanup(self)
                })
            }
            fn own_source(scope: &$scope) -> Source<i32> {
                scope.source(0)
            }
            fn own_computed(scope: &$scope) -> Computed<i32> {
                scope.computed(|_| 0)
            }
            fn own_effect(scope: &$scope) -> Effect {
                scope.effect(|_| {})
            }
        }
    };
}

mod single_threaded {
    use super::*;
    use lazily::{Computed, Context, Effect, Source, TeardownScope};

    fn clear<T>(ctx: &Context, computed: &Computed<T>) {
        computed.clear(ctx);
    }
    sync_graph!(Context, TeardownScope<'_>);
}

#[cfg(feature = "thread-safe")]
mod thread_safe {
    use super::*;
    use lazily::{Computed, Effect, Source, ThreadSafeContext, ThreadSafeTeardownScope};

    fn clear<T>(ctx: &ThreadSafeContext, computed: &Computed<T>) {
        ctx.clear(computed);
    }
    sync_graph!(ThreadSafeContext, ThreadSafeTeardownScope);
}

#[cfg(feature = "async")]
mod asynchronous {
    use super::*;
    use lazily::{AsyncComputed, AsyncContext, AsyncEffectHandle, AsyncSource, AsyncTeardownScope};
    use tokio::{runtime::Handle, task};

    /// Runs `test` where effects can be spawned and waited for.
    pub fn with_runtime(test: impl FnOnce(&'static AsyncContext)) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .expect("a runtime");
        let _entered = runtime.enter();
        test(Box::leak(Box::new(AsyncContext::new())));
    }

    impl Graph for AsyncContext {
        const RUNS_IN_TURN: bool = false;

        fn source(&self, value: i32) -> AsyncSource<i32> {
            AsyncContext::source(self, value)
        }
        fn get(&self, source: &AsyncSource<i32>) -> i32 {
            AsyncContext::get(self, source)
        }
        fn set(&self, source: &AsyncSource<i32>, value: i32) {
            AsyncContext::set(self, source, value);
        }
        fn clear(&self, computed: &AsyncComputed<Value<Self>>) {
            AsyncContext::clear(self, computed);
        }
        fn is_active(&self, effect: &AsyncEffectHandle) -> bool {
            self.is_async_effect_active(effect)
        }
        /// The one worker polls the effects, which never wait, in turn. So it is
        /// done with them when it gets to a task spawned after them.
        fn settle(&self) {
            Handle::current().block_on(async {
                for _ in 0..100 {
                    task::spawn(task::yield_now()).await.expect("a task");
                }
            });
        }
        fn value_source(&self, value: Value<Self>) -> AsyncSource<Value<Self>> {
            AsyncContext::source(self, value)
        }
        fn number_in(&self, source: &AsyncSource<Value<Self>>) -> i32 {
            AsyncContext::get(self, source).number
        }
        fn set_value(&self, source: &AsyncSource<Value<Self>>, value: Value<Self>) {
            AsyncContext::set(self, source, value);
        }
        fn computed(
            &'static self,
            source: AsyncSource<i32>,
            compute: impl Fn(&'static Self, i32) -> Value<Self> + Clone + Send + Sync + 'static,
            held: Option<Held<Self>>,
        ) -> AsyncComputed<Value<Self>> {
            self.computed_async(move |cx| {
                let _ = &held;
                let value = cx.get(&source);
                let compute = compute.clone();
                async move { compute(self, value) }
            })
        }
        fn number(&self, computed: &AsyncComputed<Value<Self>>) -> i32 {
            let value = Handle::current().block_on(self.get_async(computed));
            // The task still has the closure when it hands over its result.
            self.settle();
            value.number
        }
        fn effect(
            &'static self,
            sources: Vec<AsyncSource<i32>>,
            run: Action<Self>,
            cleanup: Action<Self>,
            held: Option<Held<Self>>,
        ) -> AsyncEffectHandle {
            self.effect_async(move |cx| {
                let _ = &held;
                run(self);
                for source in &sources {
                    cx.get(source);
                }
                let cleanup = Arc::clone(&cleanup);
                async move { Some(move || cleanup(self)) }
            })
        }
        fn own_source(scope: &AsyncTeardownScope) -> AsyncSource<i32> {
            scope.source(0)
        }
        fn own_computed(scope: &AsyncTeardownScope) -> AsyncComputed<i32> {
            scope.computed_async(|_| async { 0 })
        }
        fn own_effect(scope: &AsyncTeardownScope) -> AsyncEffectHandle {
            scope.effect_async(|_| async { None::<fn()> })
        }
    }

    /// `computed` runs its closure in the read, not in a task.
    #[test]
    fn a_synchronous_result_does_not_land_in_the_next_computed() {
        with_runtime(|graph| {
            let (own, next) = (Later::new(), Later::new());
            let computed = AsyncContext::computed(graph, {
                let (own, next) = (own.clone(), next.clone());
                move |_| {
                    if let Some(own) = own.take() {
                        graph.dispose_slot::<i32>(&own);
                        next.put(AsyncContext::computed(graph, |_| "next".to_owned()));
                    }
                    1
                }
            });
            own.put(computed);
            assert_eq!(AsyncContext::get(graph, &computed), None, "it is disposed");
            let next = next.take().expect("the next computed");
            assert_eq!(slot_of(&next), slot_of(&computed));
            assert_eq!(AsyncContext::get(graph, &next).as_deref(), Some("next"));
        });
    }
}

// -- An id whose slot was used again ----------------------------------------

/// A member that was disposed by hand has left the scope, whatever has its slot.
fn a_scope_spares_the_next_node<G: Graph>(graph: &'static G) {
    let log = Log::default();
    let dispose_members: [fn(&G, &G::Scope<'_>) -> String; 3] = [
        |graph, scope| {
            let member = G::own_source(scope);
            graph.dispose_cell(&member);
            slot_of(&member)
        },
        |graph, scope| {
            let member = G::own_computed(scope);
            graph.dispose_slot(&member);
            slot_of(&member)
        },
        |graph, scope| {
            let member = G::own_effect(scope);
            graph.settle();
            graph.dispose_effect(&member);
            slot_of(&member)
        },
    ];
    for dispose_member in dispose_members {
        let source = graph.source(0);

        let scope = graph.scope();
        let slot = dispose_member(graph, &scope);
        let next = graph.source(7);
        assert_eq!(slot_of(&next), slot);
        drop(scope);
        assert_eq!(graph.get(&next), 7);

        let scope = graph.scope();
        let slot = dispose_member(graph, &scope);
        let next = graph.computed(source, |_, value| plain(value + 1), None);
        assert_eq!(slot_of(&next), slot);
        drop(scope);
        assert_eq!(graph.number(&next), 1);

        let scope = graph.scope();
        let slot = dispose_member(graph, &scope);
        let next = graph.effect(vec![source], log.adds("run"), log.adds("cleanup"), None);
        assert_eq!(slot_of(&next), slot);
        graph.settle();
        drop(scope);
        assert!(graph.is_active(&next));
        assert_eq!(log.take(), ["run"]);
        graph.dispose_effect(&next);
        assert_eq!(log.take(), ["cleanup"]);
    }
}

fn a_handle_does_not_reach_the_next_node<G: Graph>(graph: &'static G) {
    let old = graph.source(1);
    graph.dispose_cell(&old);
    let next = graph.source(2);
    assert_eq!(slot_of(&next), slot_of(&old));
    assert!(catch_unwind(AssertUnwindSafe(|| graph.get(&old))).is_err());
    assert!(catch_unwind(AssertUnwindSafe(|| graph.set(&old, 3))).is_err());
    assert_eq!(graph.get(&next), 2);

    let source = graph.source(0);
    let old = graph.computed(source, |_, _| plain(1), None);
    graph.dispose_slot(&old);
    let log = Log::default();
    let next = {
        let log = log.clone();
        let compute = move |_: &G, value| {
            log.add("compute");
            plain(value)
        };
        graph.computed(source, compute, None)
    };
    assert_eq!(slot_of(&next), slot_of(&old));
    graph.number(&next);
    assert_eq!(graph.dependency_count(&next), 1);
    assert_eq!(graph.dependency_count(&old), 0);
    graph.clear(&old);
    graph.number(&next);
    assert_eq!(log.take(), ["compute"]);
}

/// A batch tells the readers of a source at its end. By then the source may be
/// gone.
fn a_batch_does_not_tell_the_readers_of_the_next_source<G: Graph>(graph: &'static G) {
    let log = Log::default();
    let old = graph.source(0);
    graph.batch(|_| {
        graph.set(&old, 1);
        graph.dispose_cell(&old);
        let next = graph.source(0);
        assert_eq!(slot_of(&next), slot_of(&old));
        graph.effect(vec![next], log.adds("run"), log.adds("cleanup"), None);
        graph.settle();
    });
    graph.settle();
    assert_eq!(log.take(), ["run"]);
}

/// An effect that disposes itself still reads and returns a cleanup. None of
/// that belongs to the effect that has its slot now.
fn a_run_does_not_touch_the_next_effect<G: Graph>(graph: &'static G) {
    let log = Log::default();
    let (trigger, late) = (graph.source(0), graph.source(0));
    let (own, next) = (Later::new(), Later::new());
    let run = {
        let (log, own, next) = (log.clone(), own.clone(), next.clone());
        move |graph: &'static G| {
            log.add("old");
            if let Some(own) = own.take() {
                graph.dispose_effect(&own);
                let (run, cleanup) = (log.adds("next"), log.adds("next cleanup"));
                next.put(graph.effect(vec![], run, cleanup, None));
            }
        }
    };
    let sources = vec![trigger, late];
    let effect = graph.effect(sources, Arc::new(run), log.adds("old cleanup"), None);
    graph.settle();
    own.put(effect);
    graph.set(&trigger, 1);
    graph.settle();
    let mut happened = log.take();
    happened.sort_unstable();
    assert_eq!(
        happened,
        ["next", "old", "old", "old cleanup", "old cleanup"]
    );

    let next = next.take().expect("the next effect");
    assert_eq!(slot_of(&next), slot_of(&effect));
    assert_eq!(graph.dependent_count(&late), 0);
    graph.set(&late, 1);
    graph.settle();
    assert_eq!(log.take(), [""; 0]);
    graph.dispose_effect(&next);
    assert_eq!(log.take(), ["next cleanup"]);
}

fn a_result_does_not_land_in_the_next_computed<G: Graph>(graph: &'static G) {
    let source = graph.source(0);
    let (own, next) = (Later::new(), Later::new());
    let compute = {
        let (own, next, source) = (own.clone(), next.clone(), Later::new());
        source.put(graph.source(0));
        move |graph: &'static G, _| {
            if let Some(own) = own.take() {
                graph.dispose_slot(&own);
                let source = source.take().expect("the source");
                next.put(graph.computed(source, |_, _| plain(2), None));
            }
            plain(1)
        }
    };
    let computed = graph.computed(source, compute, None);
    own.put(computed);
    let read = catch_unwind(AssertUnwindSafe(|| graph.number(&computed)));
    assert!(read.is_err(), "it is disposed");
    let next = next.take().expect("the next computed");
    assert_eq!(slot_of(&next), slot_of(&computed));
    assert_eq!(graph.dependency_count(&next), 0);
    assert_eq!(graph.number(&next), 2);
}

/// The old id still waits in the queue when the next effect is scheduled. That
/// one runs once, in its own turn.
fn a_queued_id_does_not_run_the_next_effect<G: Graph>(graph: &'static G) {
    let log = Log::default();
    let trigger = graph.source(0);
    let doomed = Later::new();
    let run: Action<G> = {
        let (log, doomed) = (log.clone(), doomed.clone());
        Arc::new(move |graph: &'static G| {
            log.add("other");
            if let Some(doomed) = doomed.take() {
                graph.dispose_effect(&doomed);
                let next = graph.effect(vec![], log.adds("next"), log.adds(""), None);
                assert_eq!(slot_of(&next), slot_of(&doomed));
            }
        })
    };
    // The engines do not agree which of the others is the first, but the doomed
    // one is in the middle.
    let quiet = || -> Action<G> { Arc::new(|_| {}) };
    graph.effect(vec![trigger], Arc::clone(&run), quiet(), None);
    let effect = graph.effect(vec![trigger], log.adds("doomed"), quiet(), None);
    graph.effect(vec![trigger], run, quiet(), None);
    graph.settle();
    assert_eq!(log.take(), ["other", "doomed", "other"]);
    doomed.put(effect);
    graph.set(&trigger, 1);
    graph.settle();
    let mut runs = log.take();
    if !G::RUNS_IN_TURN {
        runs.sort_unstable_by(|a, b| b.cmp(a));
        // It may have started before its disposal.
        runs.retain(|run| *run != "doomed");
    }
    assert_eq!(runs, ["other", "other", "next"]);
}

// -- User code and the locks of the context ----------------------------------

fn dropping_what_a_node_captured_may_use_the_context<G: Graph>(graph: &'static G) {
    let log = Log::default();
    let held = |entry| {
        let log = log.clone();
        held(graph, move |graph| {
            use_context(graph);
            log.add(entry);
        })
    };
    let source = graph.source(0);

    let computed = graph.computed(source, |_, _| plain(0), Some(held("computed")));
    graph.number(&computed);
    graph.dispose_slot(&computed);
    assert_eq!(log.take(), ["computed"]);

    let own = graph.value_source(holding(0, held("source")));
    graph.dispose_cell(&own);
    assert_eq!(log.take(), ["source"]);

    let (run, cleanup) = (log.adds("run"), log.adds("cleanup"));
    let effect = graph.effect(vec![source], run, cleanup, Some(held("effect")));
    graph.settle();
    graph.dispose_effect(&effect);
    assert_eq!(log.take(), ["run", "effect", "cleanup"]);
    assert_eq!(graph.dependent_count(&source), 0);
}

/// What the fault was found with: an effect that owns a scope.
fn an_effect_may_own_a_scope<G: Graph>(graph: &'static G) {
    let log = Log::default();
    let source = graph.source(0);
    let inner = graph.effect(vec![source], log.adds("run"), log.adds("cleanup"), None);
    let ends_scope = held(graph, move |graph: &'static G| {
        let scope = graph.scope();
        G::own_source(&scope);
        G::own_computed(&scope);
        G::own_effect(&scope);
        drop(scope);
    });
    let outer = graph.effect(vec![], log.adds("run"), log.adds("outer"), Some(ends_scope));
    graph.settle();
    graph.dispose_effect(&outer);
    graph.dispose_effect(&inner);
    assert_eq!(log.take(), ["run", "run", "outer", "cleanup"]);
}

fn dropping_a_replaced_value_may_use_the_context<G: Graph>(graph: &'static G) {
    let log = Log::default();
    let own = Later::new();
    let held = |entry| {
        let (log, own) = (log.clone(), own.clone());
        held(graph, move |graph: &'static G| {
            use_context(graph);
            if let Some(own) = own.take() {
                log.add(if graph.number_in(&own) == 1 {
                    "new"
                } else {
                    "old"
                });
            }
            log.add(entry);
        })
    };
    let source = graph.value_source(holding(0, held("written over")));
    own.put(source);
    graph.set_value(&source, plain(1));
    assert_eq!(log.take(), ["new", "written over"]);

    let input = graph.source(0);
    let values = [Later::new(), Later::new()];
    values[0].put(holding(0, held("recomputed")));
    values[1].put(holding(1, held("recomputed again")));
    let compute = move |_: &'static G, number: i32| {
        let special = values.get(number as usize).and_then(Later::take);
        special.unwrap_or(plain(number))
    };
    let computed = graph.computed(input, compute, None);
    assert_eq!(graph.number(&computed), 0);
    graph.set(&input, 1);
    assert_eq!(graph.number(&computed), 1);
    assert_eq!(log.take(), ["recomputed"]);
    graph.set(&input, 2);
    assert_eq!(graph.number(&computed), 2);
    assert_eq!(log.take(), ["recomputed again"]);
}

fn dropping_a_cleared_value_may_use_the_context<G: Graph>(graph: &'static G) {
    let log = Log::default();
    let logs = log.clone();
    let on_drop = held(graph, move |graph| {
        use_context(graph);
        logs.add("dropped");
    });
    let value = Later::new();
    value.put(holding(0, on_drop));
    let compute = move |_: &'static G, _| value.take().unwrap_or(plain(5));
    let computed = graph.computed(graph.source(0), compute, None);
    assert_eq!(graph.number(&computed), 0);
    graph.clear(&computed);
    assert_eq!(graph.number(&computed), 5);
    assert_eq!(log.take(), ["dropped"]);
}

// -- Cleanup of an effect whose captures panic -------------------------------

fn an_effect_keeps_its_cleanup_when_a_drop_panics<G: Graph>(graph: &'static G) {
    let log = Log::default();
    let source = graph.source(0);
    let effect = |cleanup: Action<G>| {
        let held = held(graph, |_| raise("drop"));
        let effect = graph.effect(vec![source], log.adds("run"), cleanup, Some(held));
        graph.settle();
        assert_eq!(graph.dependent_count(&source), 1);
        assert_eq!(log.take(), ["run"]);
        effect
    };
    let assert_gone = |effect: &G::Effect| {
        assert_eq!(log.take(), ["cleanup"]);
        assert!(!graph.is_active(effect));
        assert_eq!(graph.dependent_count(&source), 0);
        graph.set(&source, graph.get(&source) + 1);
        graph.settle();
        assert_eq!(log.take(), [""; 0], "it does not run again");
    };

    let one = effect(log.adds("cleanup"));
    assert_eq!(panic_of(|| graph.dispose_effect(&one)), "drop");
    assert_gone(&one);

    let panics = || -> Action<G> {
        let log = log.clone();
        Arc::new(move |_| {
            log.add("cleanup");
            raise("cleanup");
        })
    };
    let both = effect(panics());
    assert_eq!(panic_of(|| graph.dispose_effect(&both)), "drop");
    assert_gone(&both);

    // While the thread unwinds, a second panic would abort the process.
    let unwinding = effect(panics());
    let message = panic_of(|| {
        let handle = Later::new();
        handle.put(unwinding);
        let _dispose = held(graph, move |graph: &'static G| {
            graph.dispose_effect(&handle.take().expect("the handle"));
        });
        raise("block");
    });
    assert_eq!(message, "block");
    assert_gone(&unwinding);
}

/// Runs `test` on a thread of its own, because a fault may hang it.
fn in_time(test: impl FnOnce() + Send + 'static) {
    let (done, is_done) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        test();
        let _ = done.send(());
    });
    match is_done.recv_timeout(Duration::from_secs(20)) {
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("the test hangs"),
        _ => thread.join().unwrap_or_else(|panic| resume_unwind(panic)),
    }
}

macro_rules! graph_tests {
    ($($test:ident),* $(,)?) => {
        mod default_engine {
            $(#[test] fn $test() {
                super::in_time(|| super::$test(super::leak(lazily::Context::new())));
            })*
        }
        mod revision_engine {
            $(#[test] fn $test() {
                super::in_time(|| super::$test(super::leak(lazily::Context::with_revision_engine())));
            })*
        }
        #[cfg(feature = "thread-safe")]
        mod thread_safe_context {
            $(#[test] fn $test() {
                super::in_time(|| super::$test(super::leak(lazily::ThreadSafeContext::new())));
            })*
        }
        #[cfg(feature = "async")]
        mod async_context {
            $(#[test] fn $test() {
                super::in_time(|| super::asynchronous::with_runtime(super::$test));
            })*
        }
    };
}

/// What a node captures lives as long as the context, so the tests need a
/// context that is never dropped.
fn leak<G>(graph: G) -> &'static G {
    Box::leak(Box::new(graph))
}

graph_tests!(
    a_scope_spares_the_next_node,
    a_handle_does_not_reach_the_next_node,
    a_batch_does_not_tell_the_readers_of_the_next_source,
    a_run_does_not_touch_the_next_effect,
    a_result_does_not_land_in_the_next_computed,
    a_queued_id_does_not_run_the_next_effect,
    dropping_what_a_node_captured_may_use_the_context,
    an_effect_may_own_a_scope,
    dropping_a_replaced_value_may_use_the_context,
    dropping_a_cleared_value_may_use_the_context,
    an_effect_keeps_its_cleanup_when_a_drop_panics,
);
