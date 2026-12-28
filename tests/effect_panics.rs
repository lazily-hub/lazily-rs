//! A panic that leaves an effect also leaves the write that ran it. When the
//! caller catches it, the context works as before: the effect that panicked,
//! the effects that were waiting behind it and all others run for later writes.

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::rc::Rc;

use lazily::{Compute, Computed, Context, Effect, QueueCell, Source};

type Log = Rc<RefCell<Vec<i32>>>;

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

fn both_engines(test: impl Fn(&Context)) {
    test(&Context::new());
    test(&Context::with_revision_engine());
}

/// The source as a computed.
fn mirror(ctx: &Context, s: Source<i32>) -> Computed<i32> {
    ctx.computed(move |cx| cx.get(&s))
}

/// The source, or a panic when it is negative.
fn checked(ctx: &Context, s: Source<i32>) -> Computed<i32> {
    ctx.computed(move |cx| match cx.get(&s) {
        value if value < 0 => raise("computed"),
        value => value,
    })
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

/// The values an effect logged, without repeats: how often an effect runs for
/// one write is not the subject here.
fn seen(log: &Log) -> Vec<i32> {
    let mut values = log.borrow().clone();
    values.dedup();
    values
}

#[test]
fn one_effect() {
    both_engines(|ctx| {
        let s = ctx.source(0);
        let unread = ctx.source(0);
        let runs = Rc::new(Cell::new(0));
        let count = Rc::clone(&runs);
        ctx.effect(move |cx| {
            count.set(count.get() + 1);
            assert!(cx.get(&s) != 1, "effect");
        });
        assert_eq!(panic_of(|| ctx.set(&s, 1)), "effect");
        ctx.set(&unread, 1);
        assert_eq!(runs.get(), 2);
        ctx.set(&s, 2);
        ctx.set(&s, 3);
        assert_eq!(runs.get(), 4);
    });
}

/// A write that has nothing to do with the computed that panicked does not
/// bring the panic back, and does not run its effect.
#[test]
fn an_unrelated_write_after_a_computed_panicked() {
    fn check(catches: bool) {
        both_engines(|ctx| {
            let s = ctx.source(0);
            let unread = ctx.source(0);
            let value = checked(ctx, s);
            let next = ctx.computed(move |cx| cx.get(&value) + 1);
            let log = log_effect(ctx, move |cx| {
                if catches {
                    catch_unwind(AssertUnwindSafe(|| cx.get(&next))).unwrap_or(-1)
                } else {
                    cx.get(&next)
                }
            });
            for value in [4, 5] {
                let _ = panic_of(|| ctx.set(&s, -1));
                let _ = panic_of(|| ctx.set(&s, -2));
                let runs = log.borrow().len();
                ctx.set(&unread, ctx.get(&unread) + 1);
                ctx.batch(|ctx| ctx.set(&unread, ctx.get(&unread) + 1));
                assert_eq!(log.borrow().len(), runs);
                ctx.set(&s, value);
                assert_eq!(log.borrow().last(), Some(&(value + 1)));
            }
        });
    }
    check(false);
    check(true);
}

#[test]
fn several_effects() {
    both_engines(|ctx| {
        let s = ctx.source(0);
        let other = ctx.source(0);
        let value = mirror(ctx, s);
        let unrelated_value = mirror(ctx, other);
        let doubled = ctx.computed(move |cx| cx.get(&s) * 2);
        let before = log_effect(ctx, move |cx| cx.get(&doubled));
        ctx.effect(move |cx| {
            if cx.get(&value) == 1 {
                raise("effect");
            }
        });
        let after = log_effect(ctx, move |cx| cx.get(&doubled));
        let unrelated = log_effect(ctx, move |cx| cx.get(&unrelated_value));

        assert_eq!(panic_of(|| ctx.set(&s, 1)), "effect");
        ctx.set(&other, 1);
        assert_eq!(unrelated.borrow().last(), Some(&1));
        // Which of them ran before the one that panicked is not specified.
        assert_eq!(before.borrow().last(), Some(&2));
        assert_eq!(after.borrow().last(), Some(&2));
        ctx.set(&s, 2);
        assert_eq!(before.borrow().last(), Some(&4));
        assert_eq!(after.borrow().last(), Some(&4));
    });
}

/// The effect that waits reads a computed that is out of date already, so the
/// next write has nothing new to tell it.
fn a_waiting_effect_runs_with<W: Fn(&Context)>(prepare: impl Fn(&Context) -> W) {
    both_engines(|ctx| {
        let next_write = prepare(ctx);
        let s = ctx.source(0);
        let doubled = ctx.computed(move |cx| cx.get(&s) * 2);
        let armed = Rc::new(Cell::new(true));
        let logs: Vec<Log> = (0..2)
            .map(|_| {
                let armed = Rc::clone(&armed);
                log_effect(ctx, move |cx| {
                    // Panics before it reads anything.
                    if cx.untracked().get(&s) == 1 && armed.replace(false) {
                        raise("effect");
                    }
                    cx.get(&doubled)
                })
            })
            .collect();
        assert_eq!(panic_of(|| ctx.set(&s, 1)), "effect");
        next_write(ctx);
        let ran = logs.iter().filter(|log| log.borrow().last() == Some(&2));
        assert_eq!(ran.count(), 1);
    });
}

#[test]
fn a_waiting_effect_runs_with_a_write_nobody_reads() {
    a_waiting_effect_runs_with(|ctx| {
        let unread = ctx.source(0);
        move |ctx: &Context| ctx.set(&unread, 1)
    });
}

#[test]
fn a_waiting_effect_runs_with_a_push_nobody_reads() {
    a_waiting_effect_runs_with(|ctx| {
        let unread: QueueCell<i32> = QueueCell::new(ctx);
        move |ctx: &Context| unread.try_push(ctx, 1).expect("room")
    });
}

#[test]
fn at_the_end_of_a_batch() {
    both_engines(|ctx| {
        let s = ctx.source(0);
        let t = ctx.source(0);
        let sum = ctx.computed(move |cx| cx.get(&s) + cx.get(&t));
        let log = Log::default();
        let entries = Rc::clone(&log);
        ctx.effect(move |cx| {
            let value = cx.get(&sum);
            entries.borrow_mut().push(value);
            if value == 2 {
                raise("effect");
            }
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
        assert_eq!(seen(&log), [0, 2, 4, 5]);
    });
}

/// The writes of a batch whose body panics count, and its panic is the one that
/// leaves. An effect that panics as well must not end the process.
#[test]
fn in_a_batch_whose_body_panics() {
    both_engines(|ctx| {
        let s = ctx.source(0);
        let value = mirror(ctx, s);
        let log = Log::default();
        let entries = Rc::clone(&log);
        ctx.effect(move |cx| {
            let value = cx.get(&value);
            entries.borrow_mut().push(value);
            if value == 1 {
                raise("effect");
            }
        });
        let body = || {
            ctx.batch(|ctx| {
                ctx.set(&s, 1);
                raise("body");
            })
        };
        assert_eq!(panic_of(body), "body");
        ctx.set(&s, 2);
        assert_eq!(seen(&log), [0, 1, 2]);
    });
}

#[test]
fn a_batch_caught_inside_a_batch() {
    both_engines(|ctx| {
        let s = ctx.source(0);
        let value = mirror(ctx, s);
        let log = log_effect(ctx, move |cx| cx.get(&value));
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
    });
}

#[test]
fn a_computed_that_panics() {
    both_engines(|ctx| {
        let s = ctx.source(0);
        let value = checked(ctx, s);
        let next = ctx.computed(move |cx| cx.get(&value) + 1);
        let log = log_effect(ctx, move |cx| cx.get(&next));
        assert_eq!(panic_of(|| ctx.set(&s, -1)), "computed");
        assert_eq!(panic_of(|| ctx.set(&s, -2)), "computed");
        ctx.set(&s, 5);
        ctx.set(&s, 6);
        assert_eq!(seen(&log), [1, 6, 7]);
    });
}

/// A write that changes nothing the effect reads does not run it again.
#[test]
fn an_unrelated_write_after_a_computed_that_panics() {
    let ctx = Context::new();
    let s = ctx.source(0);
    let unread = ctx.source(0);
    let changes = mirror(&ctx, s);
    let panics = checked(&ctx, s);
    let both = ctx.computed(move |cx| cx.get(&changes) + cx.get(&panics));
    let log = log_effect(&ctx, move |cx| cx.get(&both));
    assert_eq!(panic_of(|| ctx.set(&s, -1)), "computed");
    assert!(!ctx.is_set(&panics) && !ctx.is_set(&both));
    assert_eq!(panic_of(|| ctx.set(&unread, 1)), "");
    ctx.set(&s, 2);
    assert_eq!(seen(&log), [0, 4]);
}

/// An effect that reads a written source runs, and catches what it can catch,
/// although a computed it read first panics now.
#[test]
fn an_effect_that_catches_and_reads_the_source_too() {
    both_engines(|ctx| {
        let s = ctx.source(0);
        let value = checked(ctx, s);
        let log = log_effect(ctx, move |cx| {
            let value = catch_unwind(AssertUnwindSafe(|| cx.get(&value))).unwrap_or(-10);
            value + cx.get(&s)
        });
        ctx.set(&s, -1);
        ctx.set(&s, 2);
        assert_eq!(*log.borrow(), [0, -11, 4]);
    });
}

/// Who caught the panic of a computed learns that it has a value again, also
/// when that is the value from before the panic.
#[test]
fn the_value_from_before_the_panic() {
    for direct in [true, false] {
        let ctx = Context::with_revision_engine();
        let s = ctx.source(1);
        let value = checked(&ctx, s);
        let next = ctx.computed(move |cx| cx.get(&value));
        let from = if direct { value } else { next };
        let read =
            move |cx: &Compute| catch_unwind(AssertUnwindSafe(|| cx.get(&from))).unwrap_or(-1);
        ctx.get(&from);
        ctx.set(&s, -1);
        let caught = ctx.computed(read);
        let log = log_effect(&ctx, read);
        assert_eq!(ctx.get(&caught), -1);
        ctx.set(&s, 1);
        assert_eq!(ctx.get(&caught), 1);
        assert_eq!(*log.borrow(), [-1, 1]);
    }
}

/// Once the effect has run again, only a changed value runs it.
#[test]
fn an_equal_value_after_the_panic_is_over() {
    both_engines(|ctx| {
        let s = ctx.source(0);
        let value = checked(ctx, s);
        let half = ctx.computed(move |cx| cx.get(&value) / 2);
        let log = log_effect(ctx, move |cx| cx.get(&half));
        assert_eq!(panic_of(|| ctx.set(&s, -1)), "computed");
        ctx.set(&s, 2);
        ctx.set(&s, 3);
        ctx.set(&s, 4);
        assert_eq!(*log.borrow(), [0, 1, 2]);
    });
}

/// The second dependency was not looked at, because the first one panicked.
#[test]
fn the_dependency_after_the_one_that_panics() {
    both_engines(|ctx| {
        let s = ctx.source(0);
        let t = ctx.source(0);
        let value = checked(ctx, s);
        let twice = ctx.computed(move |cx| cx.get(&t) * 2);
        let more = ctx.computed(move |cx| cx.get(&twice) + 1);
        let runs = Rc::new(Cell::new(0));
        let count = Rc::clone(&runs);
        ctx.effect(move |cx| {
            count.set(count.get() + 1);
            let _ = panic_of(|| cx.get(&value));
            cx.get(&more);
        });
        let write = || {
            ctx.batch(|ctx| {
                ctx.set(&s, -1);
                ctx.set(&t, 1);
            })
        };
        let _ = panic_of(write);
        runs.set(0);
        let _ = panic_of(|| ctx.set(&t, 2));
        assert!(runs.get() > 0);
    });
}

#[test]
fn a_first_run_that_panics() {
    both_engines(|ctx| {
        let s = ctx.source(-1);
        let value = checked(ctx, s);
        assert_eq!(
            panic_of(|| ctx.effect(move |cx| {
                cx.get(&value);
            })),
            "computed"
        );
        // Whether that effect stays is not specified. Others work either way.
        let other = ctx.source(0);
        let other_value = mirror(ctx, other);
        let log = log_effect(ctx, move |cx| cx.get(&other_value));
        ctx.set(&s, 5);
        ctx.set(&other, 1);
        assert_eq!(seen(&log), [0, 1]);
    });
}

#[test]
fn a_cleanup_that_panics() {
    both_engines(|ctx| {
        let s = ctx.source(0);
        let value = mirror(ctx, s);
        let log = Log::default();
        let cleanups = Rc::new(Cell::new(0));
        let (entries, count) = (Rc::clone(&log), Rc::clone(&cleanups));
        ctx.effect(move |cx| {
            let value = cx.get(&value);
            entries.borrow_mut().push(value);
            let count = Rc::clone(&count);
            move || {
                count.set(count.get() + 1);
                if value == 0 {
                    raise("cleanup");
                }
            }
        });
        assert_eq!(panic_of(|| ctx.set(&s, 1)), "cleanup");
        ctx.set(&s, 2);
        ctx.set(&s, 3);
        assert_eq!(seen(&log), [0, 2, 3]);
        assert_eq!(cleanups.get() + 1, log.borrow().len());
    });
}

/// An effect that disposes itself and panics leaves nothing behind, also when
/// another node got its id already.
#[test]
fn an_effect_disposed_while_it_panics() {
    both_engines(|ctx| {
        let s = ctx.source(0);
        let value = mirror(ctx, s);
        let handle: Rc<Cell<Option<Effect>>> = Rc::default();
        let runs = Rc::new(Cell::new(0));
        let successor_runs = Rc::new(Cell::new(0));
        let (own, count) = (Rc::clone(&handle), Rc::clone(&runs));
        let successor_count = Rc::clone(&successor_runs);
        handle.set(Some(ctx.effect(move |cx| {
            count.set(count.get() + 1);
            if cx.get(&value) == 0 {
                return;
            }
            let ctx = cx.untracked();
            ctx.dispose_effect(&own.get().expect("a handle"));
            let count = Rc::clone(&successor_count);
            ctx.effect(move |_| count.set(count.get() + 1));
            raise("effect");
        })));
        assert_eq!(panic_of(|| ctx.set(&s, 1)), "effect");
        ctx.set(&s, 2);
        ctx.set(&s, 3);
        assert_eq!((runs.get(), successor_runs.get()), (2, 1));
    });
}

/// The same in a computed that the effect reads, before the effect runs.
#[test]
fn an_effect_replaced_by_a_computed_that_panics() {
    let ctx = Context::new();
    let s = ctx.source(0);
    let unread = ctx.source(0);
    let handle: Rc<Cell<Option<Effect>>> = Rc::default();
    let successor_runs = Rc::new(Cell::new(0));
    let (own, successor_count) = (Rc::clone(&handle), Rc::clone(&successor_runs));
    let value = ctx.computed(move |cx| {
        if cx.get(&s) == 1 {
            let ctx = cx.untracked();
            ctx.dispose_effect(&own.get().expect("a handle"));
            let count = Rc::clone(&successor_count);
            ctx.effect(move |_| count.set(count.get() + 1));
            raise("computed");
        }
    });
    handle.set(Some(ctx.effect(move |cx| cx.get(&value))));
    assert_eq!(panic_of(|| ctx.set(&s, 1)), "computed");
    ctx.set(&unread, 1);
    assert_eq!(successor_runs.get(), 1);
}

#[test]
fn an_eager_computed() {
    both_engines(|ctx| {
        let s = ctx.source(-1);
        let computes = Rc::new(Cell::new(0));
        let count = Rc::clone(&computes);
        let value = ctx.computed(move |cx| {
            count.set(count.get() + 1);
            match cx.get(&s) {
                value if value < 0 => raise("computed"),
                value => value,
            }
        });
        assert_eq!(panic_of(|| value.eager(ctx)), "computed");
        assert!(value.is_eager(ctx));
        for good in [1, 2] {
            ctx.set(&s, good);
            let before = computes.get();
            assert_eq!((ctx.get(&value), computes.get()), (good, before));
            assert_eq!(panic_of(|| ctx.set(&s, -good)), "computed");
        }
        value.lazy(ctx);
        let before = computes.get();
        ctx.set(&s, 3);
        assert_eq!(computes.get(), before);
    });
}

/// Computeds over two sources that read what comes before them and panic for
/// some values. After a write that does not panic, every effect has seen what a
/// plain computation gives, unless that panics.
#[test]
fn random_graphs() {
    const SOURCES: usize = 2;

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

    let seeds = std::env::var("EFFECT_PANIC_SEEDS")
        .map(|seeds| seeds.parse().expect("a number"))
        .unwrap_or(200u64);
    let mut panics = 0;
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
        let mut reads = vec![Vec::new(); SOURCES];
        for node in SOURCES..SOURCES + 3 + random(5) {
            reads.push((0..1 + random(3)).map(|_| random(node)).collect::<Vec<_>>());
        }

        let ctx = if seed % 2 == 0 {
            Context::new()
        } else {
            Context::with_revision_engine()
        };
        let sources: Vec<Source<i32>> = (0..SOURCES).map(|_| ctx.source(0)).collect();
        let mut nodes: Vec<Computed<i32>> = sources.iter().map(|&s| mirror(&ctx, s)).collect();
        for from in &reads[SOURCES..] {
            let (from, before) = (from.clone(), nodes.clone());
            nodes.push(ctx.computed(move |cx| compute(&from, &|read| cx.get(&before[read]))));
        }
        let logs: Vec<(usize, Log)> = (SOURCES..nodes.len())
            .filter(|_| random(2) == 0)
            .map(|node| {
                let value = nodes[node];
                (node, log_effect(&ctx, move |cx| cx.get(&value)))
            })
            .collect();

        let mut inputs = [0; SOURCES];
        for step in 0..20 {
            let source = random(SOURCES);
            inputs[source] = (inputs[source] + 1 + random(8) as i32) % 9;
            if !panic_of(|| ctx.set(&sources[source], inputs[source])).is_empty() {
                panics += 1;
                continue;
            }
            for (node, log) in &logs {
                let mut want = 0;
                if panic_of(|| want = plain(&reads, &inputs, *node)).is_empty() {
                    let seen = log.borrow().last().copied();
                    assert_eq!(seen, Some(want), "seed {seed}, step {step}, node {node}");
                }
            }
        }
    }
    assert!(panics > 100, "the random graphs panic");
}
