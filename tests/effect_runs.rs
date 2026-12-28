//! An effect runs once for a write that changes something it reads, and in the
//! default engine not at all for any other write.

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::rc::Rc;

use lazily::{Compute, Computed, Context, Effect, Source};

type Log = Rc<RefCell<Vec<i32>>>;

fn both_engines(test: impl Fn(&Context)) {
    test(&Context::new());
    test(&Context::with_revision_engine());
}

/// An effect that logs what `read` returns.
fn log_effect(ctx: &Context, read: impl Fn(&Compute) -> i32 + 'static) -> Log {
    let log = Log::default();
    let entries = Rc::clone(&log);
    ctx.effect(move |cx| {
        let value = read(cx);
        entries.borrow_mut().push(value);
    });
    log
}

fn times(ctx: &Context, s: Source<i32>, factor: i32) -> Computed<i32> {
    ctx.computed(move |cx| cx.get(&s) * factor)
}

#[test]
fn two_computeds_of_one_source() {
    fn check(read: impl Fn(&Compute, &Computed<i32>) -> i32 + Copy + 'static) {
        both_engines(|ctx| {
            let s = ctx.source(1);
            let (double, triple) = (times(ctx, s, 2), times(ctx, s, 3));
            let log = log_effect(ctx, move |cx| read(cx, &double) + read(cx, &triple));
            ctx.set(&s, 2);
            ctx.batch(|ctx| {
                ctx.set(&s, 3);
                ctx.set(&s, 4);
            });
            assert_eq!(*log.borrow(), [5, 10, 20]);
        });
    }
    check(|cx, computed| cx.get(computed));
    check(|cx, computed| *cx.get_rc(computed));
    check(|cx, computed| computed.get(cx));
}

#[test]
fn a_source_and_a_computed_of_it() {
    both_engines(|ctx| {
        let s = ctx.source(1);
        let double = times(ctx, s, 2);
        let next = ctx.computed(move |cx| cx.get(&double) + 1);
        let log = log_effect(ctx, move |cx| cx.get(&s) + cx.get(&next));
        ctx.set(&s, 2);
        assert_eq!(*log.borrow(), [4, 7]);
    });
}

/// The first run of an effect can be what brings a computed up to date.
#[test]
fn a_new_effect_on_a_computed_that_is_out_of_date() {
    both_engines(|ctx| {
        let s = ctx.source(1);
        let double = times(ctx, s, 2);
        ctx.get(&double);
        ctx.set(&s, 2);
        let log = log_effect(ctx, move |cx| cx.get(&double));
        assert_eq!(*log.borrow(), [4]);
        ctx.set(&s, 3);
        assert_eq!(*log.borrow(), [4, 6]);
    });
}

#[test]
fn the_cleanup_runs_once_too() {
    both_engines(|ctx| {
        let s = ctx.source(1);
        let (double, triple) = (times(ctx, s, 2), times(ctx, s, 3));
        let cleanups = Rc::new(Cell::new(0));
        let count = Rc::clone(&cleanups);
        ctx.effect(move |cx| {
            cx.get(&double);
            cx.get(&triple);
            let count = Rc::clone(&count);
            move || count.set(count.get() + 1)
        });
        ctx.set(&s, 2);
        assert_eq!(cleanups.get(), 1);
    });
}

/// An effect that writes what it has read still runs again.
#[test]
fn an_effect_that_writes_what_it_reads() {
    both_engines(|ctx| {
        let s = ctx.source(0);
        let next = ctx.computed(move |cx| cx.get(&s) + 1);
        let log = Log::default();
        let entries = Rc::clone(&log);
        ctx.effect(move |cx| {
            let value = cx.get(&next);
            entries.borrow_mut().push(value);
            if value % 3 != 0 {
                cx.set(&s, value);
            }
        });
        assert_eq!(*log.borrow(), [1, 2, 3]);
        ctx.set(&s, 3);
        assert_eq!(*log.borrow(), [1, 2, 3, 4, 5, 6]);
    });
}

/// The reader of a computed that panics is subscribed to it all the same.
#[test]
fn a_computed_that_panics_keeps_its_reader() {
    let ctx = Context::new();
    let s = ctx.source(-1);
    let checked = ctx.computed(move |cx| match cx.get(&s) {
        value if value < 0 => resume_unwind(Box::new("negative")),
        value => value,
    });
    let log = log_effect(&ctx, move |cx| {
        catch_unwind(AssertUnwindSafe(|| cx.get(&checked))).unwrap_or(-1)
    });
    assert_eq!(ctx.dependent_count(&checked), 1);
    ctx.set(&s, 5);
    ctx.set(&s, 6);
    assert_eq!(log.borrow().last(), Some(&6));
}

/// A computed may dispose the effect that is reading it, and give its id to
/// another node. That one did not read the computed.
#[test]
fn a_reader_replaced_while_it_reads() {
    both_engines(|ctx| {
        let s = ctx.source(0);
        let handle: Rc<Cell<Option<Effect>>> = Rc::default();
        let successor: Rc<Cell<Option<Computed<i32>>>> = Rc::default();
        let (own, new) = (Rc::clone(&handle), Rc::clone(&successor));
        let value = ctx.computed(move |cx| {
            let value = cx.get(&s);
            if value == 1 {
                let ctx = cx.untracked();
                ctx.dispose_effect(&own.get().expect("a handle"));
                let computed = ctx.computed(|_| 0);
                ctx.get(&computed);
                new.set(Some(computed));
            }
            value
        });
        let trigger = times(ctx, s, 1);
        handle.set(Some(ctx.effect(move |cx| {
            cx.get(&trigger);
            cx.get(&value);
        })));
        ctx.set(&s, 1);
        let successor = successor.get().expect("a successor");
        assert_eq!(ctx.dependency_count(&successor), 0);
        assert_eq!(ctx.dependent_count(&value), 0);
    });
}

/// Computeds that read what comes before them, some of it only for some values,
/// and effects that read several of them.
#[test]
fn random_graphs() {
    const SOURCES: usize = 3;

    /// Reads `from` in order and skips a node after an odd value. The values
    /// read, in order.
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

    fn plain(reads: &[Vec<usize>], inputs: &[i32], node: usize) -> i32 {
        if node < SOURCES {
            inputs[node]
        } else {
            let values = read(&reads[node], &|node| plain(reads, inputs, node));
            values.iter().sum::<i32>() % 4
        }
    }

    let seeds = std::env::var("EFFECT_RUNS_SEEDS")
        .map(|seeds| seeds.parse().expect("a number"))
        .unwrap_or(500u64);
    let (mut ran, mut skipped) = (0, 0);
    for seed in 0..seeds {
        let state = Cell::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let random = |bound: usize| {
            let mut x = state.get();
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            state.set(x);
            (x >> 32) as usize % bound
        };
        let revision = seed % 2 == 1;
        let ctx = if revision {
            Context::with_revision_engine()
        } else {
            Context::new()
        };

        let mut reads = vec![Vec::new(); SOURCES];
        for node in SOURCES..SOURCES + 3 + random(6) {
            reads.push((0..1 + random(4)).map(|_| random(node)).collect::<Vec<_>>());
        }
        let sources: Vec<Source<i32>> = (0..SOURCES).map(|_| ctx.source(0)).collect();
        let mut nodes: Vec<Computed<i32>> = Vec::new();
        let get = |cx: &Compute, sources: &[Source<i32>], nodes: &[Computed<i32>], node: usize| {
            match node.checked_sub(SOURCES) {
                None => cx.get(&sources[node]),
                Some(node) => cx.get(&nodes[node]),
            }
        };
        for from in &reads[SOURCES..] {
            let (from, sources, before) = (from.clone(), sources.clone(), nodes.clone());
            nodes.push(ctx.computed(move |cx| {
                let values = read(&from, &|node| get(cx, &sources, &before, node));
                values.iter().sum::<i32>() % 4
            }));
        }

        // The revision engine reruns no effect for a source it reads itself.
        let lowest = if revision { SOURCES } else { 0 };
        type Seen = Rc<RefCell<Vec<Vec<i32>>>>;
        let watchers: Vec<(Vec<usize>, Seen)> = (0..1 + random(3))
            .map(|_| {
                let watched: Vec<usize> = (0..1 + random(4))
                    .map(|_| lowest + random(reads.len() - lowest))
                    .collect();
                let seen = Seen::default();
                let (from, runs) = (watched.clone(), Rc::clone(&seen));
                let (sources, nodes) = (sources.clone(), nodes.clone());
                ctx.effect(move |cx| {
                    let values = read(&from, &|node| get(cx, &sources, &nodes, node));
                    runs.borrow_mut().push(values);
                });
                (watched, seen)
            })
            .collect();

        let mut inputs = [0; SOURCES];
        for step in 0..20 {
            let before: Vec<Vec<i32>> = watchers
                .iter()
                .map(|(_, seen)| seen.borrow_mut().drain(..).next_back().expect("a run"))
                .collect();
            let writes: Vec<(usize, i32)> = if random(4) == 0 {
                // Each source once: a batch that writes a value and takes it
                // back counts as a write.
                (0..SOURCES).map(|s| (s, random(4) as i32)).collect()
            } else {
                vec![(random(SOURCES), random(4) as i32)]
            };
            ctx.batch(|ctx| {
                for &(source, value) in &writes {
                    inputs[source] = value;
                    ctx.set(&sources[source], value);
                }
            });
            for ((watched, seen), before) in watchers.iter().zip(before) {
                let want = read(watched, &|node| plain(&reads, &inputs, node));
                let mut seen = seen.borrow_mut();
                let at = format!("seed {seed}, step {step}, effect on {watched:?}");
                if want != before {
                    assert_eq!(*seen, [want], "{at}");
                    ran += 1;
                } else if revision {
                    // It reruns effects for every write, but only once.
                    assert!(seen.len() <= 1, "{at}: {seen:?}");
                    if seen.is_empty() {
                        seen.push(before);
                    }
                } else {
                    assert!(seen.is_empty(), "{at}: {seen:?}");
                    seen.push(before);
                    skipped += 1;
                }
            }
            if random(3) == 0 {
                let node = random(nodes.len());
                let want = plain(&reads, &inputs, SOURCES + node);
                assert_eq!(ctx.get(&nodes[node]), want, "seed {seed}, step {step}");
            }
        }
    }
    assert!(ran > 1000 && skipped > 1000, "ran {ran}, skipped {skipped}");
}
