//! `effect_runs.rs` for `ThreadSafeContext`: an effect runs once for a write
//! that changes something it reads, and not at all for any other write. A write
//! of another thread may run it more often, but is never lost.
#![cfg(feature = "thread-safe")]

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::thread;

use lazily::{Computed, Effect, ReadStrategy, Source, ThreadSafeContext};

type Log = Arc<Mutex<Vec<i32>>>;

fn both_strategies(test: impl Fn(&ThreadSafeContext)) {
    for strategy in [ReadStrategy::LowConcurrency, ReadStrategy::HighConcurrency] {
        test(&ThreadSafeContext::with_read_strategy(strategy));
    }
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

fn times(ctx: &ThreadSafeContext, s: Source<i32>, factor: i32) -> Computed<i32> {
    ctx.computed(move |ctx| ctx.get(&s) * factor)
}

fn set_on_another_thread(ctx: &ThreadSafeContext, s: Source<i32>, value: i32) {
    let ctx = ctx.clone();
    thread::spawn(move || ctx.set(&s, value)).join().unwrap();
}

#[test]
fn two_computeds_of_one_source() {
    fn check(
        read: impl Fn(&ThreadSafeContext, &Computed<i32>) -> i32 + Copy + Send + Sync + 'static,
    ) {
        both_strategies(|ctx| {
            let s = ctx.source(1);
            let (double, triple) = (times(ctx, s, 2), times(ctx, s, 3));
            let log = log_effect(ctx, move |ctx| read(ctx, &double) + read(ctx, &triple));
            ctx.set(&s, 2);
            ctx.batch(|ctx| {
                ctx.set(&s, 3);
                ctx.set(&s, 4);
            });
            assert_eq!(*log.lock().unwrap(), [5, 10, 20]);
        });
    }
    check(|ctx, computed| ctx.get(computed));
    check(|ctx, computed| *ctx.get_arc(computed));
}

#[test]
fn a_source_and_a_computed_of_it() {
    both_strategies(|ctx| {
        let s = ctx.source(1);
        let double = times(ctx, s, 2);
        let next = ctx.computed(move |ctx| ctx.get(&double) + 1);
        let log = log_effect(ctx, move |ctx| ctx.get(&s) + ctx.get(&next));
        ctx.set(&s, 2);
        assert_eq!(*log.lock().unwrap(), [4, 7]);
    });
}

/// The first run of an effect can be what brings a computed up to date.
#[test]
fn a_new_effect_on_a_computed_that_is_out_of_date() {
    both_strategies(|ctx| {
        let s = ctx.source(1);
        let double = times(ctx, s, 2);
        ctx.get(&double);
        ctx.set(&s, 2);
        let log = log_effect(ctx, move |ctx| ctx.get(&double));
        assert_eq!(*log.lock().unwrap(), [4]);
        ctx.set(&s, 3);
        assert_eq!(*log.lock().unwrap(), [4, 6]);
    });
}

#[test]
fn a_new_signal_reads_a_computed_that_is_out_of_date() {
    let ctx = ThreadSafeContext::new();
    let s = ctx.source(1);
    let double = times(&ctx, s, 2);
    ctx.get(&double);
    ctx.set(&s, 2);
    let computes = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&computes);
    let signal = ctx.signal(move |ctx| {
        count.fetch_add(1, SeqCst);
        ctx.get(&double)
    });
    ctx.set(&s, 3);
    assert_eq!(ctx.get_signal(&signal), 6);
}

#[test]
fn the_cleanup_runs_once_too() {
    both_strategies(|ctx| {
        let s = ctx.source(1);
        let (double, triple) = (times(ctx, s, 2), times(ctx, s, 3));
        let cleanups = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&cleanups);
        ctx.effect(move |ctx| {
            ctx.get(&double);
            ctx.get(&triple);
            let count = Arc::clone(&count);
            move || {
                count.fetch_add(1, SeqCst);
            }
        });
        ctx.set(&s, 2);
        assert_eq!(cleanups.load(SeqCst), 1);
    });
}

/// What the cleanup of the previous run brings up to date or writes, the run
/// that follows it reads.
#[test]
fn a_cleanup_that_reads_and_writes() {
    both_strategies(|ctx| {
        let s = ctx.source(1);
        let cleaned = ctx.source(0);
        let (double, triple) = (times(ctx, s, 2), times(ctx, s, 3));
        let log = Log::default();
        let entries = Arc::clone(&log);
        ctx.effect(move |ctx| {
            let value = ctx.get(&double) + ctx.get(&triple) + ctx.get(&cleaned);
            entries.lock().unwrap().push(value);
            let ctx = ctx.clone();
            move || {
                let value = ctx.get(&triple);
                ctx.set(&cleaned, value * 100);
            }
        });
        ctx.set(&s, 2);
        ctx.set(&s, 3);
        assert_eq!(*log.lock().unwrap(), [5, 610, 915]);
    });
}

/// An effect that writes what it has read still runs again.
#[test]
fn an_effect_that_writes_what_it_reads() {
    both_strategies(|ctx| {
        let s = ctx.source(0);
        let next = ctx.computed(move |ctx| ctx.get(&s) + 1);
        let log = Log::default();
        let entries = Arc::clone(&log);
        ctx.effect(move |ctx| {
            let value = ctx.get(&next);
            entries.lock().unwrap().push(value);
            if value % 3 != 0 {
                ctx.set(&s, value);
            }
        });
        assert_eq!(*log.lock().unwrap(), [1, 2, 3]);
        ctx.set(&s, 3);
        assert_eq!(*log.lock().unwrap(), [1, 2, 3, 4, 5, 6]);
    });
}

/// The same when the effect itself brings the computed up to date after the
/// write, directly or through another computed.
#[test]
fn an_effect_that_reads_again_after_its_write() {
    type Again = fn(&ThreadSafeContext, Computed<i32>, Computed<i32>);
    let again: [Again; 3] = [
        |ctx, next, _| assert!(ctx.get(&next) > 1),
        |ctx, next, _| assert!(*ctx.get_arc(&next) > 1),
        |ctx, _, above| assert!(ctx.get(&above) > 10),
    ];
    for again in again {
        both_strategies(|ctx| {
            let s = ctx.source(0);
            let next = ctx.computed(move |ctx| ctx.get(&s) + 1);
            let above = ctx.computed(move |ctx| ctx.get(&next) * 10);
            let log = Log::default();
            let entries = Arc::clone(&log);
            ctx.effect(move |ctx| {
                let value = ctx.get(&next);
                entries.lock().unwrap().push(value);
                if value % 3 != 0 {
                    ctx.set(&s, value);
                    again(ctx, next, above);
                }
            });
            ctx.set(&s, 3);
            assert_eq!(*log.lock().unwrap(), [1, 2, 3, 4, 5, 6]);
        });
    }
}

/// An effect that reads only after its write has seen the new value.
#[test]
fn an_effect_that_writes_before_it_reads() {
    both_strategies(|ctx| {
        let trigger = ctx.source(1);
        let (s, t) = (ctx.source(0), ctx.source(0));
        let double = times(ctx, s, 2);
        let log = log_effect(ctx, move |ctx| {
            let value = ctx.get(&trigger);
            ctx.set(&s, value);
            ctx.batch(|ctx| ctx.set(&t, value));
            ctx.get(&s) + ctx.get(&t) + ctx.get(&double)
        });
        ctx.set(&trigger, 2);
        ctx.set(&trigger, 3);
        assert_eq!(*log.lock().unwrap(), [4, 8, 12]);
    });
}

/// The same with a clear instead of a write.
#[test]
fn an_effect_that_clears_before_it_reads() {
    type Clear = fn(&ThreadSafeContext, Source<i32>, Computed<i32>);
    let clears: [Clear; 4] = [
        |ctx, _, double| ctx.clear(&double),
        |ctx, _, double| ctx.batch(|ctx| ctx.clear(&double)),
        |ctx, s, _| ctx.clear_cell_dependents(&s),
        |ctx, s, _| ctx.batch(|ctx| ctx.clear_cell_dependents(&s)),
    ];
    for clear in clears {
        both_strategies(|ctx| {
            ctx.set_drain_budget(100);
            let trigger = ctx.source(1);
            let s = ctx.source(1);
            let double = times(ctx, s, 2);
            let next = ctx.computed(move |ctx| ctx.get(&double) + 1);
            let log = log_effect(ctx, move |ctx| {
                let value = ctx.get(&trigger);
                clear(ctx, s, double);
                value + ctx.get(&next) + ctx.get(&double) + ctx.get(&s)
            });
            ctx.set(&trigger, 2);
            ctx.set(&trigger, 3);
            assert_eq!(*log.lock().unwrap(), [7, 8, 9]);
        });
    }
}

/// An effect that clears what it has read runs again.
#[test]
fn an_effect_that_reads_before_it_clears() {
    let ctx = ThreadSafeContext::new();
    let double = {
        let s = ctx.source(1);
        times(&ctx, s, 2)
    };
    let runs = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&runs);
    ctx.effect(move |ctx| {
        ctx.get(&double);
        if count.fetch_add(1, SeqCst) < 2 {
            ctx.clear(&double);
        }
    });
    assert_eq!(runs.load(SeqCst), 3);
}

/// The reader of a computed that panics is subscribed to it all the same.
#[test]
fn a_computed_that_panics_keeps_its_reader() {
    let ctx = ThreadSafeContext::new();
    let s = ctx.source(-1);
    let checked = ctx.computed(move |ctx| match ctx.get(&s) {
        value if value < 0 => resume_unwind(Box::new("negative")),
        value => value,
    });
    let log = log_effect(&ctx, move |ctx| {
        catch_unwind(AssertUnwindSafe(|| ctx.get(&checked))).unwrap_or(-1)
    });
    assert_eq!(ctx.dependent_count(&checked), 1);
    ctx.set(&s, 5);
    ctx.set(&s, 6);
    assert_eq!(log.lock().unwrap().last(), Some(&6));
}

/// An effect may dispose itself, and its id may go to a computed. That one is
/// told about every change.
#[test]
fn an_effect_replaced_while_it_runs() {
    both_strategies(|ctx| {
        let s = ctx.source(0);
        let unread = ctx.source(1);
        let handle: Arc<Mutex<Option<Effect>>> = Arc::default();
        let successor: Arc<Mutex<Option<Computed<i32>>>> = Arc::default();
        let (own, new) = (Arc::clone(&handle), Arc::clone(&successor));
        let effect = ctx.effect(move |ctx| {
            if ctx.get(&s) == 1 {
                ctx.dispose_effect(&own.lock().unwrap().expect("a handle"));
                let double = times(ctx, unread, 2);
                assert_eq!(ctx.get(&double), 2);
                ctx.set(&unread, 2);
                *new.lock().unwrap() = Some(double);
            }
        });
        *handle.lock().unwrap() = Some(effect);
        ctx.set(&s, 1);
        let successor = successor.lock().unwrap().expect("a successor");
        assert_eq!(ctx.get(&successor), 4);
    });
}

/// Two contexts give the same ids. The two effects here have the same one.
#[test]
fn an_effect_that_writes_to_another_context() {
    let [ctx, other] = [(); 2].map(|_| ThreadSafeContext::new());
    let [s, _] = [(); 2].map(|_| ctx.source(0));
    let [_, t] = [(); 2].map(|_| other.source(0));
    let log = log_effect(&other, move |ctx| ctx.get(&t));
    ctx.effect(move |ctx| other.set(&t, ctx.get(&s)));
    ctx.set(&s, 1);
    ctx.set(&s, 2);
    assert_eq!(*log.lock().unwrap(), [0, 1, 2]);
}

/// Another thread writes the source while the effect runs: before it reads the
/// computed, while the computed is computed, or after.
#[test]
fn a_write_of_another_thread_while_the_effect_runs() {
    for place in 0..3 {
        both_strategies(|ctx| {
            let first = ctx.source(0);
            let s = ctx.source(0);
            let armed = Arc::new(AtomicUsize::new(0));
            let write = move |ctx: &ThreadSafeContext, at: usize, armed: &AtomicUsize| {
                if at == place && armed.swap(0, SeqCst) == 1 {
                    set_on_another_thread(ctx, s, 5);
                }
            };
            let inside = Arc::clone(&armed);
            let double = ctx.computed(move |ctx| {
                let value = ctx.get(&s) * 2;
                write(ctx, 1, &inside);
                value
            });
            let next = ctx.computed(move |ctx| ctx.get(&double) + 1);
            let around = Arc::clone(&armed);
            let log = log_effect(ctx, move |ctx| {
                ctx.get(&first);
                write(ctx, 0, &around);
                let value = ctx.get(&next);
                write(ctx, 2, &around);
                value
            });
            armed.store(1, SeqCst);
            ctx.batch(|ctx| {
                ctx.set(&first, 1);
                ctx.set(&s, 1);
            });
            assert_eq!(armed.load(SeqCst), 0);
            assert_eq!(log.lock().unwrap().last(), Some(&11), "place {place}");
            ctx.set(&s, 6);
            assert_eq!(log.lock().unwrap().last(), Some(&13), "place {place}");
        });
    }
}

const SOURCES: usize = 3;

/// Reads `from` in order and skips a node after an odd value. The values read,
/// in order.
fn read(from: &[usize], get: &dyn Fn(usize) -> i32) -> Vec<i32> {
    let mut values = Vec::new();
    let mut skip = false;
    for &node in from {
        if std::mem::take(&mut skip) {
            continue;
        }
        let value = get(node);
        skip = value % 2 == 1;
        values.push(value);
    }
    values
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

struct Watcher {
    watched: Vec<usize>,
    /// The values each run read.
    runs: Arc<Mutex<Vec<Vec<i32>>>>,
}

/// Computeds that read what comes before them, some of it only for some values,
/// and effects that read several of them.
struct Graph {
    ctx: ThreadSafeContext,
    sources: Vec<Source<i32>>,
    nodes: Vec<Computed<i32>>,
    reads: Vec<Vec<usize>>,
    watchers: Vec<Watcher>,
}

impl Graph {
    fn new(random: &Random) -> Self {
        let mut reads = vec![Vec::new(); SOURCES];
        for node in SOURCES..SOURCES + 3 + random.below(6) {
            let count = 1 + random.below(4);
            reads.push((0..count).map(|_| random.below(node)).collect());
        }
        let strategy = match random.below(2) {
            0 => ReadStrategy::LowConcurrency,
            _ => ReadStrategy::HighConcurrency,
        };
        let ctx = ThreadSafeContext::with_read_strategy(strategy);
        let sources: Vec<Source<i32>> = (0..SOURCES).map(|_| ctx.source(0)).collect();
        let mut nodes: Vec<Computed<i32>> = Vec::new();
        let reader = |nodes: &[Computed<i32>], from: &[usize]| {
            let (sources, nodes, from) = (sources.clone(), nodes.to_vec(), from.to_vec());
            move |ctx: &ThreadSafeContext| {
                read(&from, &|node| match node.checked_sub(SOURCES) {
                    None => ctx.get(&sources[node]),
                    Some(node) if node % 2 == 0 => *ctx.get_arc(&nodes[node]),
                    Some(node) => ctx.get(&nodes[node]),
                })
            }
        };
        for from in &reads[SOURCES..] {
            let values = reader(&nodes, from);
            nodes.push(ctx.computed(move |ctx| values(ctx).iter().sum::<i32>() % 4));
        }
        let watchers = (0..1 + random.below(3))
            .map(|_| {
                let count = 1 + random.below(4);
                let watched: Vec<usize> = (0..count).map(|_| random.below(reads.len())).collect();
                let runs: Arc<Mutex<Vec<Vec<i32>>>> = Arc::default();
                let (entries, values) = (Arc::clone(&runs), reader(&nodes, &watched));
                ctx.effect(move |ctx| {
                    let values = values(ctx);
                    entries.lock().unwrap().push(values);
                });
                Watcher { watched, runs }
            })
            .collect();
        Self {
            ctx,
            sources,
            nodes,
            reads,
            watchers,
        }
    }

    fn plain(&self, inputs: &[i32], node: usize) -> i32 {
        if node < SOURCES {
            inputs[node]
        } else {
            let values = self.plain_values(inputs, &self.reads[node]);
            values.iter().sum::<i32>() % 4
        }
    }

    fn plain_values(&self, inputs: &[i32], from: &[usize]) -> Vec<i32> {
        read(from, &|node| self.plain(inputs, node))
    }
}

fn seeds(default: u64) -> u64 {
    std::env::var("EFFECT_RUNS_SEEDS")
        .map(|seeds| seeds.parse().expect("a number"))
        .unwrap_or(default)
}

#[test]
fn random_graphs() {
    let (mut ran, mut skipped) = (0, 0);
    for seed in 0..seeds(500) {
        let random = Random::new(seed);
        let graph = Graph::new(&random);
        let ctx = &graph.ctx;
        let mut inputs = [0; SOURCES];
        for step in 0..20 {
            let before: Vec<Vec<i32>> = graph
                .watchers
                .iter()
                .map(|watcher| watcher.runs.lock().unwrap().drain(..).next_back())
                .map(|run| run.expect("a run"))
                .collect();
            if random.below(4) == 0 {
                // Each source once: a batch that writes a value and takes it
                // back counts as a write.
                ctx.batch(|ctx| {
                    for (input, source) in inputs.iter_mut().zip(&graph.sources) {
                        *input = random.below(4) as i32;
                        ctx.set(source, *input);
                    }
                });
            } else {
                let source = random.below(SOURCES);
                inputs[source] = random.below(4) as i32;
                ctx.set(&graph.sources[source], inputs[source]);
            }
            for (Watcher { watched, runs }, before) in graph.watchers.iter().zip(before) {
                let want = graph.plain_values(&inputs, watched);
                let mut runs = runs.lock().unwrap();
                let at = format!("seed {seed}, step {step}, effect on {watched:?}");
                if want != before {
                    assert_eq!(*runs, [want], "{at}");
                    ran += 1;
                } else {
                    assert!(runs.is_empty(), "{at}: {runs:?}");
                    runs.push(before);
                    skipped += 1;
                }
            }
            if random.below(3) == 0 {
                let node = random.below(graph.nodes.len());
                let want = graph.plain(&inputs, SOURCES + node);
                let got = ctx.get(&graph.nodes[node]);
                assert_eq!(got, want, "seed {seed}, step {step}");
            }
        }
    }
    assert!(ran > 1000 && skipped > 1000, "ran {ran}, skipped {skipped}");
}

/// Two threads write sources of their own, and read. When both are done, every
/// effect has seen the last values.
#[test]
fn random_graphs_with_two_threads() {
    for seed in 0..seeds(300) {
        let graph = &Graph::new(&Random::new(seed));
        let mut inputs = [0; SOURCES];
        for round in 0..10 {
            thread::scope(|scope| {
                let (left, right) = inputs.split_at_mut(1);
                for (first, inputs) in [(0, left), (1, right)] {
                    scope.spawn(move || {
                        let random = Random::new((seed * 10 + round) * 2 + first as u64 + 1);
                        for _ in 0..5 {
                            let source = random.below(inputs.len());
                            inputs[source] = random.below(4) as i32;
                            graph
                                .ctx
                                .set(&graph.sources[first + source], inputs[source]);
                            if random.below(3) == 0 {
                                let node = random.below(graph.nodes.len());
                                graph.ctx.get(&graph.nodes[node]);
                            }
                        }
                    });
                }
            });
            for Watcher { watched, runs } in &graph.watchers {
                let want = graph.plain_values(&inputs, watched);
                let runs = runs.lock().unwrap();
                let at = format!("seed {seed}, round {round}, effect on {watched:?}");
                assert_eq!(runs.last(), Some(&want), "{at}");
            }
        }
    }
}
