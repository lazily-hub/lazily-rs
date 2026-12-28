//! `effect_panics.rs` for `ThreadSafeContext`: when the caller catches a panic
//! that left an effect, the context works as before. A write of another thread
//! that arrives while an effect panics is not lost either.
#![cfg(feature = "thread-safe")]

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread;

use lazily::{Computed, Effect, ReadStrategy, Source, ThreadSafeContext};

type Log = Arc<Mutex<Vec<i32>>>;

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

/// The source, or a panic when it is negative.
fn checked(ctx: &ThreadSafeContext, s: Source<i32>) -> Computed<i32> {
    ctx.computed(move |ctx| match ctx.get(&s) {
        value if value < 0 => raise("computed"),
        value => value,
    })
}

/// An effect that logs what `read` returns.
fn log_effect(
    ctx: &ThreadSafeContext,
    read: impl Fn(&ThreadSafeContext) -> i32 + Send + Sync + 'static,
) -> Log {
    let log = Log::default();
    let entries = Arc::clone(&log);
    ctx.effect(move |ctx| {
        let value = read(ctx);
        entries.lock().unwrap().push(value);
    });
    log
}

fn last(log: &Log) -> Option<i32> {
    log.lock().unwrap().last().copied()
}

/// The values an effect logged, without repeats: how often an effect runs for
/// one write is not the subject here.
fn seen(log: &Log) -> Vec<i32> {
    let mut values = log.lock().unwrap().clone();
    values.dedup();
    values
}

#[test]
fn several_effects() {
    let ctx = ThreadSafeContext::new();
    let s = ctx.source(0);
    let other = ctx.source(0);
    let doubled = ctx.computed(move |ctx| ctx.get(&s) * 2);
    let before = log_effect(&ctx, move |ctx| ctx.get(&doubled));
    let runs = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&runs);
    ctx.effect(move |ctx| {
        count.fetch_add(1, SeqCst);
        if ctx.get(&s) == 1 {
            raise("effect");
        }
    });
    let after = log_effect(&ctx, move |ctx| ctx.get(&doubled));

    assert_eq!(panic_of(|| ctx.set(&s, 1)), "effect");
    // Those that were waiting run, and the one that panicked does not.
    ctx.set(&other, 1);
    assert_eq!(runs.load(SeqCst), 2);
    assert_eq!((last(&before), last(&after)), (Some(2), Some(2)));
    ctx.set(&s, 2);
    assert_eq!(runs.load(SeqCst), 3);
    assert_eq!((last(&before), last(&after)), (Some(4), Some(4)));
}

#[test]
fn at_the_end_of_a_batch() {
    let ctx = ThreadSafeContext::new();
    let s = ctx.source(0);
    let t = ctx.source(0);
    let sum = ctx.computed(move |ctx| ctx.get(&s) + ctx.get(&t));
    let log = log_effect(&ctx, move |ctx| match ctx.get(&sum) {
        2 => raise("effect"),
        value => value,
    });
    let both = |value: i32| {
        ctx.batch(|ctx| {
            ctx.set(&s, value);
            ctx.set(&t, value);
            value
        })
    };
    assert_eq!(panic_of(|| both(1)), "effect");
    assert_eq!(both(2), 2);
    ctx.set(&s, 3);
    assert_eq!(seen(&log), [0, 4, 5]);
}

/// The writes of a batch whose body panics count, and its panic is the one that
/// leaves. An effect that panics as well must not end the process.
#[test]
fn in_a_batch_whose_body_panics() {
    let ctx = ThreadSafeContext::new();
    let s = ctx.source(0);
    let runs = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&runs);
    let log = log_effect(&ctx, move |ctx| {
        count.fetch_add(1, SeqCst);
        match ctx.get(&s) {
            1 => raise("effect"),
            value => value,
        }
    });
    let body = || {
        ctx.batch(|ctx| {
            ctx.set(&s, 1);
            raise("body");
        })
    };
    assert_eq!(panic_of(body), "body");
    assert_eq!(runs.load(SeqCst), 2);
    ctx.set(&s, 2);
    assert_eq!(seen(&log), [0, 2]);
}

#[test]
fn a_batch_caught_inside_a_batch() {
    let ctx = ThreadSafeContext::new();
    let s = ctx.source(0);
    let log = log_effect(&ctx, move |ctx| ctx.get(&s));
    ctx.batch(|ctx| {
        let inner = || {
            ctx.batch(|ctx| {
                ctx.set(&s, 1);
                raise("body");
            })
        };
        assert_eq!(panic_of(inner), "body");
        assert_eq!(seen(&log), [0]);
    });
    assert_eq!(seen(&log), [0, 1]);
}

#[test]
fn a_computed_that_panics() {
    for strategy in [ReadStrategy::LowConcurrency, ReadStrategy::HighConcurrency] {
        let ctx = ThreadSafeContext::with_read_strategy(strategy);
        let s = ctx.source(0);
        let value = checked(&ctx, s);
        let next = ctx.computed(move |ctx| ctx.get(&value) + 1);
        let direct = log_effect(&ctx, move |ctx| ctx.get(&value));
        let log = log_effect(&ctx, move |ctx| ctx.get(&next));
        for bad in [-1, -2] {
            assert_eq!(panic_of(|| ctx.set(&s, bad)), "computed");
            assert!(!ctx.is_set(&value) && !ctx.is_set(&next));
        }
        // The other effect may still wait, and panics then.
        let _ = panic_of(|| ctx.set(&s, 5));
        ctx.set(&s, 6);
        assert_eq!((last(&direct), last(&log)), (Some(6), Some(7)));
        ctx.set(&s, 7);
        assert_eq!((last(&direct), last(&log)), (Some(7), Some(8)));
    }
}

/// A write that changes nothing the effect reads does not run it again.
#[test]
fn an_unrelated_write_after_a_computed_that_panics() {
    let ctx = ThreadSafeContext::new();
    let s = ctx.source(0);
    let unread = ctx.source(0);
    let changes = ctx.computed(move |ctx| ctx.get(&s));
    let panics = checked(&ctx, s);
    let both = ctx.computed(move |ctx| ctx.get(&changes) + ctx.get(&panics));
    let log = log_effect(&ctx, move |ctx| ctx.get(&both));
    assert_eq!(panic_of(|| ctx.set(&s, -1)), "computed");
    assert_eq!(panic_of(|| ctx.set(&unread, 1)), "");
    ctx.set(&s, 2);
    assert_eq!(seen(&log), [0, 4]);
}

/// The second dependency was not looked at, because the first one panicked.
#[test]
fn the_dependency_after_the_one_that_panics() {
    for direct in [false, true] {
        let ctx = ThreadSafeContext::new();
        let s = ctx.source(0);
        let t = ctx.source(0);
        let value = checked(&ctx, s);
        let twice = ctx.computed(move |ctx| ctx.get(&t) * 2);
        let more = ctx.computed(move |ctx| ctx.get(&twice) + 1);
        let both = ctx.computed(move |ctx| (ctx.get(&value), ctx.get(&more)));
        let runs = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&runs);
        ctx.effect(move |ctx| {
            count.fetch_add(1, SeqCst);
            if direct {
                (ctx.get(&value), ctx.get(&more))
            } else {
                ctx.get(&both)
            };
        });
        let write = || {
            ctx.batch(|ctx| {
                ctx.set(&s, -1);
                ctx.set(&t, 1);
            })
        };
        assert_eq!(panic_of(write), "computed");
        let before = runs.load(SeqCst);
        assert_eq!(panic_of(|| ctx.set(&t, 2)), "computed");
        assert!(runs.load(SeqCst) > before);
    }
}

/// An effect that catches the panic of a computed itself.
#[test]
fn a_panic_caught_inside_an_effect() {
    let ctx = ThreadSafeContext::new();
    let s = ctx.source(0);
    let value = checked(&ctx, s);
    let next = ctx.computed(move |ctx| ctx.get(&value) + 1);
    let read = move |ctx: &ThreadSafeContext| {
        let mut read = -1;
        panic_of(|| read = ctx.get(&next));
        read
    };
    let log = log_effect(&ctx, read);
    for value in [-1, -2, 1, -3, 2] {
        // The effect checks its dependencies before it runs.
        let _ = panic_of(|| ctx.set(&s, value));
    }
    assert_eq!(last(&log), Some(3));

    let arc = log_effect(&ctx, move |ctx| {
        let mut read = -1;
        panic_of(|| read = *ctx.get_arc(&next));
        read
    });
    for value in [-1, -2, 4] {
        let _ = panic_of(|| ctx.set(&s, value));
    }
    ctx.set(&s, 5);
    assert_eq!((last(&log), last(&arc)), (Some(6), Some(6)));
}

/// A reader that caught the panic of a computed hears when that one has a value
/// again, also when it is its first or the one from before the panic.
#[test]
fn a_computed_that_recovers() {
    for (first, through_a_computed) in [(-1, false), (3, false), (-1, true), (3, true)] {
        let ctx = ThreadSafeContext::new();
        let s = ctx.source(first);
        let trigger = ctx.source(0);
        let checked = checked(&ctx, s);
        let value = ctx.computed(move |ctx| ctx.get(&checked).min(4));
        let read = move |ctx: &ThreadSafeContext| {
            ctx.get(&trigger);
            let mut read = -1;
            panic_of(|| read = ctx.get(&value));
            read
        };
        let log = if through_a_computed {
            let caught = ctx.computed(read);
            log_effect(&ctx, move |ctx| ctx.get(&caught))
        } else {
            log_effect(&ctx, read)
        };
        // An effect on a computed checks what that one reads before it runs.
        let _ = panic_of(|| {
            ctx.batch(|ctx| {
                ctx.set(&trigger, 1);
                ctx.set(&s, -2);
            })
        });
        let runs = log.lock().unwrap().len();
        ctx.set(&s, 3);
        assert_eq!(last(&log), Some(3), "{first}, {through_a_computed}");
        ctx.set(&s, 4);
        // No change, and no longer a recovery either.
        ctx.set(&s, 5);
        assert_eq!(log.lock().unwrap()[runs..], [3, 4]);
    }
}

/// A computed that was cleared has no value while it panics.
#[test]
fn a_cleared_computed_that_panics() {
    let ctx = ThreadSafeContext::new();
    let input = Arc::new(AtomicUsize::new(0));
    let outside = Arc::clone(&input);
    let reader = ctx.computed(move |_| outside.load(SeqCst) as i32);
    let value = ctx.computed(move |ctx| match ctx.get(&reader) {
        1 | 2 => raise("computed"),
        value => value,
    });
    let log = log_effect(&ctx, move |ctx| ctx.get(&value));
    for bad in [1, 2] {
        input.store(bad, SeqCst);
        assert_eq!(panic_of(|| ctx.clear(&reader)), "computed");
    }
    input.store(3, SeqCst);
    ctx.clear(&reader);
    assert_eq!(seen(&log), [0, 3]);
}

#[test]
fn a_signal() {
    let ctx = ThreadSafeContext::new();
    let s = ctx.source(0);
    let computes = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&computes);
    let signal = ctx.signal(move |ctx| {
        count.fetch_add(1, SeqCst);
        match ctx.get(&s) {
            value if value < 0 => raise("computed"),
            value => value,
        }
    });
    for good in [1, 2] {
        assert_eq!(panic_of(|| ctx.set(&s, -good)), "computed");
        ctx.set(&s, good);
        let before = computes.load(SeqCst);
        assert_eq!(ctx.get_signal(&signal), good);
        assert_eq!(computes.load(SeqCst), before);
    }
}

#[test]
fn a_cleanup_that_panics() {
    let ctx = ThreadSafeContext::new();
    let s = ctx.source(0);
    let unread = ctx.source(0);
    let value = ctx.computed(move |ctx| ctx.get(&s));
    let log = Log::default();
    let cleanups = Arc::new(AtomicUsize::new(0));
    let (entries, count) = (Arc::clone(&log), Arc::clone(&cleanups));
    ctx.effect(move |ctx| {
        let value = ctx.get(&value);
        entries.lock().unwrap().push(value);
        let count = Arc::clone(&count);
        move || {
            count.fetch_add(1, SeqCst);
            if value == 0 {
                raise("cleanup");
            }
        }
    });
    assert_eq!(panic_of(|| ctx.set(&s, 1)), "cleanup");
    // It did not run for that write, so it still waits.
    ctx.set(&unread, 1);
    ctx.set(&s, 2);
    assert_eq!(seen(&log), [0, 1, 2]);
    assert_eq!(cleanups.load(SeqCst) + 1, log.lock().unwrap().len());
}

/// An effect that disposes itself and panics leaves nothing behind, also when
/// another node got its id already.
#[test]
fn an_effect_disposed_while_it_panics() {
    let ctx = ThreadSafeContext::new();
    let s = ctx.source(0);
    let handle: Arc<Mutex<Option<Effect>>> = Arc::default();
    let runs = Arc::new(AtomicUsize::new(0));
    let successor_runs = Arc::new(AtomicUsize::new(0));
    let (own, count) = (Arc::clone(&handle), Arc::clone(&runs));
    let successor_count = Arc::clone(&successor_runs);
    let effect = ctx.effect(move |ctx| {
        count.fetch_add(1, SeqCst);
        if ctx.get(&s) == 0 {
            return;
        }
        ctx.dispose_effect(&own.lock().unwrap().expect("a handle"));
        let count = Arc::clone(&successor_count);
        ctx.effect(move |_| {
            count.fetch_add(1, SeqCst);
        });
        raise("effect");
    });
    *handle.lock().unwrap() = Some(effect);
    assert_eq!(panic_of(|| ctx.set(&s, 1)), "effect");
    ctx.set(&s, 2);
    ctx.set(&s, 3);
    assert_eq!((runs.load(SeqCst), successor_runs.load(SeqCst)), (2, 1));
}

/// The same in a computed that the effect reads, before the effect runs.
#[test]
fn an_effect_replaced_by_a_computed_that_panics() {
    let ctx = ThreadSafeContext::new();
    let s = ctx.source(0);
    let unread = ctx.source(0);
    let handle: Arc<Mutex<Option<Effect>>> = Arc::default();
    let successor_runs = Arc::new(AtomicUsize::new(0));
    let (own, successor_count) = (Arc::clone(&handle), Arc::clone(&successor_runs));
    let value = ctx.computed(move |ctx| {
        if ctx.get(&s) == 1 {
            ctx.dispose_effect(&own.lock().unwrap().expect("a handle"));
            let count = Arc::clone(&successor_count);
            ctx.effect(move |_| {
                count.fetch_add(1, SeqCst);
            });
            raise("computed");
        }
    });
    let effect = ctx.effect(move |ctx| ctx.get(&value));
    *handle.lock().unwrap() = Some(effect);
    assert_eq!(panic_of(|| ctx.set(&s, 1)), "computed");
    ctx.set(&unread, 1);
    assert_eq!(successor_runs.load(SeqCst), 1);
}

/// Another thread writes the source while a computed is about to panic for its
/// old value. The effect of `add` logs what that computed gives. It may also
/// read the first source, which changes together with the other one.
fn a_write_of_another_thread(add: impl Fn(&ThreadSafeContext, Source<i32>, Computed<i32>) -> Log) {
    let ctx = ThreadSafeContext::new();
    let first = ctx.source(0);
    let s = ctx.source(0);
    let unread = ctx.source(0);
    let value = ctx.computed(move |ctx| match ctx.get(&s) {
        -1 => {
            let other = ctx.clone();
            thread::spawn(move || other.set(&s, 5)).join().unwrap();
            raise("computed")
        }
        value => value,
    });
    let next = ctx.computed(move |ctx| ctx.get(&value) + 1);
    let log = add(&ctx, first, next);
    let _ = panic_of(|| {
        ctx.batch(|ctx| {
            ctx.set(&first, 1);
            ctx.set(&s, -1);
        })
    });
    ctx.set(&unread, 1);
    assert_eq!(last(&log), Some(6));
    ctx.set(&s, 6);
    assert_eq!(last(&log), Some(7));
}

#[test]
fn a_write_of_another_thread_while_an_effect_is_checked() {
    a_write_of_another_thread(|ctx, _, value| log_effect(ctx, move |ctx| ctx.get(&value)));
}

#[test]
fn a_write_of_another_thread_while_an_effect_runs() {
    a_write_of_another_thread(|ctx, first, value| {
        log_effect(ctx, move |ctx| {
            ctx.get(&first);
            ctx.get(&value)
        })
    });
}

#[test]
fn a_write_of_another_thread_while_an_effect_catches() {
    a_write_of_another_thread(|ctx, first, value| {
        log_effect(ctx, move |ctx| {
            ctx.get(&first);
            let mut read = -1;
            panic_of(|| read = ctx.get(&value));
            read
        })
    });
}

/// An unrelated write of another thread does not make an effect run again that
/// panicked without a computed.
#[test]
fn an_unrelated_write_of_another_thread() {
    let ctx = ThreadSafeContext::new();
    let s = ctx.source(0);
    let unread = ctx.source(0);
    ctx.effect(move |ctx| {
        if ctx.get(&s) == 1 {
            let other = ctx.clone();
            thread::spawn(move || other.set(&unread, 1)).join().unwrap();
            raise("effect");
        }
    });
    assert_eq!(panic_of(|| ctx.set(&s, 1)), "effect");
    assert_eq!(panic_of(|| ctx.set(&unread, 2)), "");
}

const SOURCES: usize = 2;

/// A computed over what comes before it, that panics for some values.
fn compute(from: &[usize], get: &dyn Fn(usize) -> i32) -> i32 {
    let mut sum = 0;
    for &read in from {
        sum += get(read);
        if sum % 7 == 4 {
            raise("computed");
        }
    }
    sum % 11
}

fn plain(reads: &[Vec<usize>], inputs: &[i32], node: usize) -> i32 {
    if node < SOURCES {
        inputs[node]
    } else {
        compute(&reads[node], &|read| plain(reads, inputs, read))
    }
}

struct Random(Cell<u64>);

impl Random {
    fn new(seed: u64) -> Self {
        Self(Cell::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1))
    }

    fn below(&self, bound: usize) -> usize {
        let mut x = self.0.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0.set(x);
        (x >> 32) as usize % bound
    }
}

struct Graph {
    ctx: ThreadSafeContext,
    sources: Vec<Source<i32>>,
    reads: Vec<Vec<usize>>,
    logs: Vec<(usize, Log)>,
}

impl Graph {
    fn new(random: &Random) -> Self {
        let mut reads = vec![Vec::new(); SOURCES];
        for node in SOURCES..SOURCES + 3 + random.below(5) {
            let count = 1 + random.below(3);
            reads.push((0..count).map(|_| random.below(node)).collect());
        }
        let ctx = ThreadSafeContext::new();
        let sources: Vec<Source<i32>> = (0..SOURCES).map(|_| ctx.source(0)).collect();
        let mut nodes: Vec<Computed<i32>> = sources
            .iter()
            .map(|&s| ctx.computed(move |ctx| ctx.get(&s)))
            .collect();
        for from in &reads[SOURCES..] {
            let (from, before) = (from.clone(), nodes.clone());
            nodes.push(ctx.computed(move |ctx| compute(&from, &|read| ctx.get(&before[read]))));
        }
        let logs = (SOURCES..nodes.len())
            .filter(|_| random.below(2) == 0)
            .map(|node| {
                let value = nodes[node];
                (node, log_effect(&ctx, move |ctx| ctx.get(&value)))
            })
            .collect();
        Self {
            ctx,
            sources,
            reads,
            logs,
        }
    }

    /// Every effect has seen what a plain computation gives, unless that panics.
    fn check(&self, inputs: &[i32], place: &str) {
        for (node, log) in &self.logs {
            let mut want = 0;
            if panic_of(|| want = plain(&self.reads, inputs, *node)).is_empty() {
                assert_eq!(last(log), Some(want), "{place}, node {node}");
            }
        }
    }
}

fn seeds(default: u64) -> u64 {
    std::env::var("EFFECT_PANIC_SEEDS")
        .map(|seeds| seeds.parse().expect("a number"))
        .unwrap_or(default)
}

#[test]
fn random_graphs() {
    let mut panics = 0;
    for seed in 0..seeds(200) {
        let random = Random::new(seed);
        let graph = Graph::new(&random);
        let mut inputs = [0; SOURCES];
        for step in 0..20 {
            let source = random.below(SOURCES);
            inputs[source] = (inputs[source] + 1 + random.below(8) as i32) % 9;
            let write = || graph.ctx.set(&graph.sources[source], inputs[source]);
            if !panic_of(write).is_empty() {
                panics += 1;
                continue;
            }
            graph.check(&inputs, &format!("seed {seed}, step {step}"));
        }
    }
    assert!(panics > 100, "the random graphs panic");
}

/// Each thread writes a source of its own.
#[test]
fn random_graphs_with_two_threads() {
    for seed in 0..seeds(200) {
        let graph = Graph::new(&Random::new(seed));
        let unread = graph.ctx.source(0);
        let inputs: Vec<i32> = thread::scope(|scope| {
            let threads: Vec<_> = (0..SOURCES)
                .map(|source| {
                    let graph = &graph;
                    scope.spawn(move || {
                        let random = Random::new(seed * 2 + source as u64 + 1);
                        let mut input = 0;
                        for _ in 0..50 {
                            input = (input + 1 + random.below(8) as i32) % 9;
                            let _ = panic_of(|| graph.ctx.set(&graph.sources[source], input));
                        }
                        input
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        // Effects that still wait run with a write, one panic at a time.
        for write in 1..=graph.logs.len() as i32 + 1 {
            let _ = panic_of(|| graph.ctx.set(&unread, write));
        }
        graph.check(&inputs, &format!("seed {seed}"));
    }
}
