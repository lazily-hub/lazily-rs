//! A teardown scope that ends disposes every member, also when a cleanup
//! panics. The first panic leaves the scope when all members are gone, unless
//! the scope ends because its block panics: then that panic is the one that
//! leaves.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

use lazily::{Computed, Context, Effect, ReactiveGraph, Source, TeardownScope};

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

type Cleanup = Arc<dyn Fn() + Send + Sync>;

/// What the tests need of a context beyond `ReactiveGraph`.
trait Graph: ReactiveGraph {
    fn source(&self) -> Self::Source<i32>;
    fn set(&self, source: &Self::Source<i32>, value: i32);
    fn is_active(&self, effect: &Self::Effect) -> bool;
    /// Wait until every effect that is due has run.
    fn settle(&self) {}

    fn own_source(scope: &Self::Scope<'_>) -> Self::Source<i32>;
    /// A computed that has read `sources`.
    fn own_computed(scope: &Self::Scope<'_>, sources: [Self::Source<i32>; 2]);
    /// An effect that reads `source` and counts its runs.
    fn own_effect(
        scope: &Self::Scope<'_>,
        source: Self::Source<i32>,
        runs: Arc<AtomicUsize>,
        cleanup: Cleanup,
    ) -> Self::Effect;
}

impl Graph for Context {
    fn source(&self) -> Source<i32> {
        Context::source(self, 0)
    }
    fn set(&self, source: &Source<i32>, value: i32) {
        Context::set(self, source, value);
    }
    fn is_active(&self, effect: &Effect) -> bool {
        self.is_effect_active(effect)
    }
    fn own_source(scope: &TeardownScope<'_>) -> Source<i32> {
        scope.source(0)
    }
    fn own_computed(scope: &TeardownScope<'_>, [a, b]: [Source<i32>; 2]) {
        let computed: Computed<i32> = scope.computed(move |cx| cx.get(&a) + cx.get(&b));
        scope.context().get(&computed);
    }
    fn own_effect(
        scope: &TeardownScope<'_>,
        source: Source<i32>,
        runs: Arc<AtomicUsize>,
        cleanup: Cleanup,
    ) -> Effect {
        scope.effect(move |cx| {
            cx.get(&source);
            runs.fetch_add(1, SeqCst);
            let cleanup = Arc::clone(&cleanup);
            move || cleanup()
        })
    }
}

#[cfg(feature = "thread-safe")]
mod thread_safe {
    use super::*;
    use lazily::{ThreadSafeContext, ThreadSafeTeardownScope};

    impl Graph for ThreadSafeContext {
        fn source(&self) -> Source<i32> {
            ThreadSafeContext::source(self, 0)
        }
        fn set(&self, source: &Source<i32>, value: i32) {
            ThreadSafeContext::set(self, source, value);
        }
        fn is_active(&self, effect: &Effect) -> bool {
            self.is_effect_active(effect)
        }
        fn own_source(scope: &ThreadSafeTeardownScope) -> Source<i32> {
            scope.source(0)
        }
        fn own_computed(scope: &ThreadSafeTeardownScope, [a, b]: [Source<i32>; 2]) {
            let computed = scope.computed(move |cx| cx.get(&a) + cx.get(&b));
            scope.context().get(&computed);
        }
        fn own_effect(
            scope: &ThreadSafeTeardownScope,
            source: Source<i32>,
            runs: Arc<AtomicUsize>,
            cleanup: Cleanup,
        ) -> Effect {
            scope.effect(move |cx| {
                cx.get(&source);
                runs.fetch_add(1, SeqCst);
                let cleanup = Arc::clone(&cleanup);
                move || cleanup()
            })
        }
    }
}

#[cfg(feature = "async")]
mod asynchronous {
    use super::*;
    use lazily::{AsyncContext, AsyncEffectHandle, AsyncSource, AsyncTeardownScope};
    use tokio::{runtime::Handle, task};

    /// Runs `test` where effects can be spawned and waited for.
    pub fn with_runtime(test: impl FnOnce(&AsyncContext)) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .expect("a runtime");
        let _entered = runtime.enter();
        test(&AsyncContext::new());
    }

    impl Graph for AsyncContext {
        fn source(&self) -> AsyncSource<i32> {
            AsyncContext::source(self, 0)
        }
        fn set(&self, source: &AsyncSource<i32>, value: i32) {
            AsyncContext::set(self, source, value);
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
        fn own_source(scope: &AsyncTeardownScope) -> AsyncSource<i32> {
            scope.source(0)
        }
        fn own_computed(scope: &AsyncTeardownScope, [a, b]: [AsyncSource<i32>; 2]) {
            let computed = scope.computed_async(move |cx| {
                let sum = cx.get(&a) + cx.get(&b);
                async move { sum }
            });
            Handle::current().block_on(scope.context().get_async(&computed));
        }
        fn own_effect(
            scope: &AsyncTeardownScope,
            source: AsyncSource<i32>,
            runs: Arc<AtomicUsize>,
            cleanup: Cleanup,
        ) -> AsyncEffectHandle {
            scope.effect_async(move |cx| {
                cx.get(&source);
                runs.fetch_add(1, SeqCst);
                let cleanup = Arc::clone(&cleanup);
                async move { Some(move || cleanup()) }
            })
        }
    }
}

struct Members<'a, G: Graph> {
    graph: &'a G,
    /// Not in the scope.
    source: G::Source<i32>,
    own_source: G::Source<i32>,
    effects: Vec<G::Effect>,
    runs: Arc<AtomicUsize>,
    cleaned: Arc<Mutex<Vec<usize>>>,
}

impl<'a, G: Graph> Members<'a, G> {
    /// Adds a source, a computed and one effect for each entry of `panics` to
    /// `scope`. The cleanup of an effect panics with its entry, unless that is
    /// empty.
    fn new(graph: &'a G, scope: &G::Scope<'_>, panics: &[&'static str]) -> Self {
        let source = graph.source();
        let own_source = G::own_source(scope);
        G::own_computed(scope, [source, own_source]);
        let runs = Arc::new(AtomicUsize::new(0));
        let cleaned = Arc::<Mutex<Vec<usize>>>::default();
        let effects = panics.iter().enumerate().map(|(index, &message)| {
            let cleaned = Arc::clone(&cleaned);
            let cleanup = Arc::new(move || {
                cleaned.lock().unwrap().push(index);
                if !message.is_empty() {
                    raise(message);
                }
            });
            G::own_effect(scope, source, Arc::clone(&runs), cleanup)
        });
        let effects: Vec<_> = effects.collect();
        graph.settle();
        assert_eq!(runs.load(SeqCst), panics.len());
        assert_eq!(graph.dependent_count(&source), panics.len() + 1);
        assert_eq!(graph.dependent_count(&own_source), 1);
        Members {
            graph,
            source,
            own_source,
            effects,
            runs,
            cleaned,
        }
    }

    fn assert_gone(&self) {
        let count = self.effects.len();
        let reversed: Vec<_> = (0..count).rev().collect();
        assert_eq!(*self.cleaned.lock().unwrap(), reversed);
        assert!(!self.effects.iter().any(|e| self.graph.is_active(e)));
        assert_eq!(self.graph.dependent_count(&self.source), 0);
        assert_eq!(self.graph.dependent_count(&self.own_source), 0);
        self.graph.set(&self.source, 1);
        self.graph.settle();
        assert_eq!(self.runs.load(SeqCst), count, "no effect runs again");
    }
}

fn one_cleanup_panics(graph: &impl Graph) {
    let scope = graph.scope();
    let members = Members::new(graph, &scope, &["", "cleanup", ""]);
    assert_eq!(panic_of(|| drop(scope)), "cleanup");
    members.assert_gone();
}

fn several_cleanups_panic(graph: &impl Graph) {
    let scope = graph.scope();
    // The last effect is disposed first.
    let members = Members::new(graph, &scope, &["third", "second", "first"]);
    assert_eq!(panic_of(|| drop(scope)), "first");
    members.assert_gone();
}

fn the_block_and_a_cleanup_panic(graph: &impl Graph) {
    let mut members = None;
    let message = panic_of(|| {
        let scope = graph.scope();
        members = Some(Members::new(graph, &scope, &["", "cleanup", ""]));
        raise("block");
    });
    assert_eq!(message, "block");
    members.expect("members").assert_gone();
}

macro_rules! scope_tests {
    ($($test:ident),*) => {
        mod default_engine {
            $(#[test] fn $test() { super::$test(&lazily::Context::new()); })*
        }
        mod revision_engine {
            $(#[test] fn $test() { super::$test(&lazily::Context::with_revision_engine()); })*
        }
        #[cfg(feature = "thread-safe")]
        mod thread_safe_context {
            $(#[test] fn $test() { super::$test(&lazily::ThreadSafeContext::new()); })*
        }
        #[cfg(feature = "async")]
        mod async_context {
            $(#[test] fn $test() { super::asynchronous::with_runtime(|ctx| super::$test(ctx)); })*
        }
    };
}

scope_tests!(
    one_cleanup_panics,
    several_cleanups_panic,
    the_block_and_a_cleanup_panic
);
