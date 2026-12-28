//! Every read of a computed gives what a plain recomputation from the current
//! sources gives, in every context, whatever was read in between.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering::SeqCst};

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

/// `(sum of the inputs, in the order they are read) % modulus`. The last input
/// is only read if the first one is odd, so dependencies come and go.
struct Formula {
    inputs: Vec<usize>,
    offset: i64,
    modulus: i64,
}

/// Nodes below `sources.len()` are sources, the others computeds.
struct Graph {
    sources: Vec<AtomicI64>,
    formulas: Vec<Formula>,
    /// Computeds that ran on inputs that do not belong to the current sources.
    inconsistent_runs: AtomicUsize,
}

impl Graph {
    fn random(rng: &mut Rng) -> Arc<Self> {
        let sources = 1 + rng.below(3);
        let formulas = (0..3 + rng.below(6))
            .map(|i| Formula {
                inputs: (0..1 + rng.below(3))
                    .map(|_| rng.below(sources + i))
                    .collect(),
                offset: rng.below(2) as i64,
                modulus: 2 + rng.below(2) as i64,
            })
            .collect();
        Self::new(sources, formulas)
    }

    fn new(sources: usize, formulas: Vec<Formula>) -> Arc<Self> {
        Arc::new(Self {
            sources: (0..sources).map(|_| AtomicI64::new(0)).collect(),
            formulas,
            inconsistent_runs: AtomicUsize::new(0),
        })
    }

    fn plain(&self, node: usize) -> i64 {
        match self.sources.get(node) {
            Some(source) => source.load(SeqCst),
            None => {
                let formula = &self.formulas[node - self.sources.len()];
                let mut run = Run::new(formula);
                while let Some(input) = run.next() {
                    run.take(self.plain(input));
                }
                run.result()
            }
        }
    }

    fn note_input(&self, node: usize, value: i64) {
        if self.plain(node) != value {
            self.inconsistent_runs.fetch_add(1, SeqCst);
        }
    }
}

struct Run<'a> {
    formula: &'a Formula,
    read: usize,
    first: i64,
    sum: i64,
}

impl<'a> Run<'a> {
    fn new(formula: &'a Formula) -> Self {
        Self {
            formula,
            read: 0,
            first: 0,
            sum: formula.offset,
        }
    }

    fn next(&self) -> Option<usize> {
        let count = self.formula.inputs.len();
        let skip_last = count > 1 && self.read == count - 1 && self.first % 2 == 0;
        (!skip_last)
            .then(|| self.formula.inputs.get(self.read).copied())
            .flatten()
    }

    fn take(&mut self, value: i64) {
        if self.read == 0 {
            self.first = value;
        }
        self.read += 1;
        self.sum += value;
    }

    fn result(&self) -> i64 {
        self.sum % self.formula.modulus
    }
}

macro_rules! sync_context_tests {
    ($module:ident, $context:expr) => {
        mod $module {
            use super::*;
            use lazily::{Computed, Source};
            use std::sync::Mutex;

            #[test]
            fn a_changed_input_reaches_a_reader_of_two_computeds() {
                for with_effect in [false, true] {
                    let ctx = $context;
                    let s = ctx.source(0i64);
                    let parity = ctx.computed(move |c| c.get(&s) % 2);
                    let sum = ctx.computed(move |c| (c.get(&parity) + c.get(&s)) % 2);
                    let both = ctx.computed(move |c| {
                        let sum = c.get(&sum);
                        format!("{sum},{}", c.get(&parity))
                    });
                    let seen = Arc::new(Mutex::new(String::new()));
                    if with_effect {
                        let seen = Arc::clone(&seen);
                        ctx.effect(move |c| *seen.lock().unwrap() = c.get(&both));
                    }
                    assert_eq!(ctx.get(&both), "0,0");
                    ctx.set(&s, 3);
                    if with_effect {
                        assert_eq!(*seen.lock().unwrap(), "0,1");
                    }
                    assert_eq!(ctx.get(&both), "0,1");
                }
            }

            #[test]
            fn random_graphs_agree_with_a_plain_recomputation() {
                let mut rng = Rng(0x1234_5678_9abc_def1);
                let mut inconsistent = 0;
                for case in 0..2000 {
                    let graph = Graph::random(&mut rng);
                    let ctx = $context;
                    let sources: Arc<Vec<Source<i64>>> =
                        Arc::new(graph.sources.iter().map(|_| ctx.source(0i64)).collect());
                    let mut computeds: Vec<Computed<i64>> = Vec::new();
                    for i in 0..graph.formulas.len() {
                        let (graph, sources) = (Arc::clone(&graph), Arc::clone(&sources));
                        let earlier = computeds.clone();
                        computeds.push(ctx.computed(move |c| {
                            let mut run = Run::new(&graph.formulas[i]);
                            while let Some(input) = run.next() {
                                let value = match sources.get(input) {
                                    Some(source) => c.get(source),
                                    None => c.get(&earlier[input - sources.len()]),
                                };
                                graph.note_input(input, value);
                                run.take(value);
                            }
                            run.result()
                        }));
                    }
                    let n = sources.len();
                    let watched = (case % 2 == 0).then(|| rng.below(computeds.len()));
                    let seen = Arc::new(AtomicI64::new(-1));
                    if let Some(i) = watched {
                        let (seen, node) = (Arc::clone(&seen), computeds[i]);
                        ctx.effect(move |c| seen.store(c.get(&node), SeqCst));
                    }
                    for step in 0..12 {
                        for _ in 0..rng.below(4) {
                            let i = rng.below(computeds.len());
                            assert_eq!(
                                ctx.get(&computeds[i]),
                                graph.plain(n + i),
                                "graph {case}, step {step}, computed {i}"
                            );
                        }
                        let (source, value) = (rng.below(n), rng.below(4) as i64);
                        graph.sources[source].store(value, SeqCst);
                        ctx.set(&sources[source], value);
                        if let Some(i) = watched {
                            assert_eq!(
                                seen.load(SeqCst),
                                graph.plain(n + i),
                                "graph {case}, step {step}, effect on computed {i}"
                            );
                        }
                    }
                    for (i, computed) in computeds.iter().enumerate() {
                        assert_eq!(ctx.get(computed), graph.plain(n + i), "graph {case}");
                    }
                    inconsistent += graph.inconsistent_runs.load(SeqCst);
                }
                assert_eq!(inconsistent, 0, "a computed ran on inconsistent inputs");
            }
        }
    };
}

sync_context_tests!(context, lazily::Context::new());
sync_context_tests!(revision_engine, lazily::Context::with_revision_engine());
#[cfg(feature = "thread-safe")]
sync_context_tests!(thread_safe, lazily::ThreadSafeContext::new());

/// `ThreadSafeContext` has no untracked read to test here.
#[test]
fn a_first_read_that_is_untracked_still_tracks_what_it_reads() {
    for ctx in [
        lazily::Context::new(),
        lazily::Context::with_revision_engine(),
    ] {
        let s = ctx.source(1i64);
        let inner = ctx.computed(move |c| c.get(&s) * 10);
        let outer = ctx.computed(move |c| c.untracked().get(&inner));
        assert_eq!(ctx.get(&outer), 10);
        ctx.set(&s, 2);
        assert_eq!(ctx.get(&inner), 20);
    }
}

#[cfg(feature = "async")]
mod async_context {
    use super::*;
    use lazily::{AsyncComputed, AsyncContext, AsyncSource};
    use std::sync::Mutex;

    fn block_on(test: impl Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(test);
    }

    /// Effects run as tasks: let them, until `done` or for long enough.
    async fn eventually(done: impl Fn() -> bool) -> bool {
        for _ in 0..1000 {
            if done() {
                return true;
            }
            tokio::task::yield_now().await;
        }
        false
    }

    #[test]
    fn a_changed_input_reaches_a_reader_of_two_computeds() {
        block_on(async {
            for with_effect in [false, true] {
                let ctx = AsyncContext::new();
                let s = ctx.source(0i64);
                let parity = ctx.computed_async(move |c| async move { c.get(&s) % 2 });
                let sum = ctx.computed_async(move |c| async move {
                    (c.get_async(&parity).await + c.get(&s)) % 2
                });
                let both = ctx.computed_async(move |c| async move {
                    let sum = c.get_async(&sum).await;
                    format!("{sum},{}", c.get_async(&parity).await)
                });
                let seen = Arc::new(Mutex::new(String::new()));
                if with_effect {
                    let seen = Arc::clone(&seen);
                    ctx.effect_async(move |c| {
                        let seen = Arc::clone(&seen);
                        async move {
                            let value = c.get_async(&both).await;
                            *seen.lock().unwrap() = value;
                            None::<fn()>
                        }
                    });
                }
                assert_eq!(ctx.get_async(&both).await, "0,0");
                ctx.set(&s, 3);
                if with_effect {
                    assert!(eventually(|| *seen.lock().unwrap() == "0,1").await);
                }
                assert_eq!(ctx.get_async(&both).await, "0,1");
            }
        });
    }

    #[test]
    fn random_graphs_agree_with_a_plain_recomputation() {
        block_on(async {
            let mut rng = Rng(0x1234_5678_9abc_def1);
            let mut inconsistent = 0;
            for case in 0..2000 {
                let graph = Graph::random(&mut rng);
                let ctx = AsyncContext::new();
                let sources: Arc<Vec<AsyncSource<i64>>> =
                    Arc::new(graph.sources.iter().map(|_| ctx.source(0i64)).collect());
                let mut computeds: Vec<AsyncComputed<i64>> = Vec::new();
                for i in 0..graph.formulas.len() {
                    let (graph, sources) = (Arc::clone(&graph), Arc::clone(&sources));
                    let earlier = computeds.clone();
                    computeds.push(ctx.computed_async(move |c| {
                        let (graph, sources) = (Arc::clone(&graph), Arc::clone(&sources));
                        let earlier = earlier.clone();
                        async move {
                            let mut run = Run::new(&graph.formulas[i]);
                            while let Some(input) = run.next() {
                                let value = match sources.get(input) {
                                    Some(source) => c.get(source),
                                    None => c.get_async(&earlier[input - sources.len()]).await,
                                };
                                graph.note_input(input, value);
                                run.take(value);
                            }
                            run.result()
                        }
                    }));
                }
                let n = sources.len();
                let watched = (case % 2 == 0).then(|| rng.below(computeds.len()));
                let seen = Arc::new(AtomicI64::new(-1));
                if let Some(i) = watched {
                    let (seen, node) = (Arc::clone(&seen), computeds[i]);
                    ctx.effect_async(move |c| {
                        let seen = Arc::clone(&seen);
                        async move {
                            seen.store(c.get_async(&node).await, SeqCst);
                            None::<fn()>
                        }
                    });
                }
                for step in 0..12 {
                    for _ in 0..rng.below(4) {
                        let i = rng.below(computeds.len());
                        assert_eq!(
                            ctx.get_async(&computeds[i]).await,
                            graph.plain(n + i),
                            "graph {case}, step {step}, computed {i}"
                        );
                    }
                    let (source, value) = (rng.below(n), rng.below(4) as i64);
                    graph.sources[source].store(value, SeqCst);
                    ctx.set(&sources[source], value);
                    if let Some(i) = watched {
                        assert!(
                            eventually(|| seen.load(SeqCst) == graph.plain(n + i)).await,
                            "graph {case}, step {step}, effect on computed {i}"
                        );
                    }
                }
                inconsistent += graph.inconsistent_runs.load(SeqCst);
            }
            assert_eq!(inconsistent, 0, "a computed ran on inconsistent inputs");
        });
    }

    #[test]
    fn a_first_read_that_is_untracked_still_tracks_what_it_reads() {
        block_on(async {
            let ctx = Arc::new(AsyncContext::new());
            let s = ctx.source(1i64);
            let inner = ctx.computed_async(move |c| async move { c.get(&s) * 10 });
            let untracked = Arc::clone(&ctx);
            let outer = ctx.computed_async(move |_| {
                let ctx = Arc::clone(&untracked);
                async move { ctx.get_async(&inner).await }
            });
            assert_eq!(ctx.get_async(&outer).await, 10);
            ctx.set(&s, 2);
            assert_eq!(ctx.get_async(&inner).await, 20);
        });
    }
}
