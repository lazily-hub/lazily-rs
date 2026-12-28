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

/// The value of a computed, or -1 when it panics.
fn caught(cx: &Compute, value: &Computed<i32>) -> i32 {
    catch_unwind(AssertUnwindSafe(|| cx.get(value))).unwrap_or(-1)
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
        both_engines(|ctx| {
            let s = ctx.source(1);
            let value = checked(ctx, s);
            let next = ctx.computed(move |cx| cx.get(&value));
            let from = if direct { value } else { next };
            let read = move |cx: &Compute| caught(cx, &from);
            ctx.get(&from);
            ctx.set(&s, -1);
            let caught = ctx.computed(read);
            let log = log_effect(ctx, read);
            assert_eq!(ctx.get(&caught), -1);
            ctx.set(&s, 1);
            assert_eq!(ctx.get(&caught), 1);
            assert_eq!(*log.borrow(), [-1, 1]);
        });
    }
}

/// The same for an effect that saw that value itself before the panic.
#[test]
fn back_to_the_value_from_before_the_panic() {
    both_engines(|ctx| {
        let s = ctx.source(1);
        let value = checked(ctx, s);
        let log = log_effect(ctx, move |cx| caught(cx, &value));
        for input in [-1, -2, 1] {
            let _ = panic_of(|| ctx.set(&s, input));
        }
        assert_eq!(*log.borrow(), [1, -1, 1]);
    });
}

/// The computed has no value before its first panic, or an old one.
#[test]
fn a_computed_that_recovers() {
    for (first, through_a_computed) in [(-1, false), (3, false), (-1, true), (3, true)] {
        both_engines(|ctx| {
            let s = ctx.source(first);
            let trigger = ctx.source(0);
            let checked = checked(ctx, s);
            let value = ctx.computed(move |cx| cx.get(&checked).min(4));
            let read = move |cx: &Compute| {
                cx.get(&trigger);
                caught(cx, &value)
            };
            let log = if through_a_computed {
                let caught = ctx.computed(read);
                log_effect(ctx, move |cx| cx.get(&caught))
            } else {
                log_effect(ctx, read)
            };
            // An effect on a computed checks what that one reads before it runs.
            let _ = panic_of(|| {
                ctx.batch(|ctx| {
                    ctx.set(&trigger, 1);
                    ctx.set(&s, -2);
                })
            });
            let runs = log.borrow().len();
            // The last write changes nothing, and is no longer a recovery.
            for input in [3, 4, 5] {
                ctx.set(&s, input);
            }
            assert_eq!(log.borrow()[runs..], [3, 4], "{first}");
        });
    }
}

/// Once a computed that caught a panic has run again, only a change of what it
/// reads recomputes it.
#[test]
fn recomputes_after_a_caught_panic() {
    both_engines(|ctx| {
        let s = ctx.source(-1);
        let value = checked(ctx, s);
        let half = ctx.computed(move |cx| cx.get(&value) / 2);
        let computes = Rc::new(Cell::new(0));
        let count = Rc::clone(&computes);
        let catches = ctx.computed(move |cx| {
            count.set(count.get() + 1);
            caught(cx, &half)
        });
        for (input, want) in [(-1, -1), (2, 1), (3, 1), (4, 2)] {
            ctx.set(&s, input);
            assert_eq!(ctx.get(&catches), want);
        }
        assert_eq!(computes.get(), 3);
    });
}

/// An effect that waited while another one was stopped did not see the panic.
/// For that one nothing changed when the old value is back.
#[test]
fn a_waiting_effect_that_missed_the_panic() {
    let ctx = Context::new();
    let s = ctx.source(1);
    let value = checked(&ctx, s);
    let logs = [(); 2].map(|()| log_effect(&ctx, move |cx| caught(cx, &value)));
    assert_eq!(panic_of(|| ctx.set(&s, -1)), "computed");
    ctx.set(&s, 1);
    let runs: usize = logs.iter().map(|log| log.borrow().len()).sum();
    assert_eq!(runs, 3, "only the one that was stopped runs again");
}

/// Another effect brings up to date what the computed that panicked depends on
/// too. That is no second change for the effect that caught the panic.
#[test]
fn one_run_for_a_caught_panic() {
    both_engines(|ctx| {
        let s = ctx.source(1);
        let value = checked(ctx, s);
        let doubled = ctx.computed(move |cx| cx.get(&s) * 2);
        let sum = ctx.computed(move |cx| cx.get(&value) + cx.get(&doubled));
        let before = log_effect(ctx, move |cx| cx.get(&doubled));
        let log = log_effect(ctx, move |cx| caught(cx, &sum));
        let after = log_effect(ctx, move |cx| cx.get(&doubled));
        assert_eq!(panic_of(|| ctx.set(&s, -1)), "computed");
        for input in [-2, -3, -4, 2] {
            assert_eq!(panic_of(|| ctx.set(&s, input)), "");
        }
        assert_eq!(*log.borrow(), [3, -1, -1, -1, 6]);
        assert_eq!(before.borrow().last(), Some(&4));
        assert_eq!(after.borrow().last(), Some(&4));
    });
}

/// A computed that was cleared has no value while it panics.
#[test]
fn a_cleared_computed_that_panics() {
    for catches in [false, true] {
        both_engines(|ctx| {
            let input = Rc::new(Cell::new(0));
            let outside = Rc::clone(&input);
            let reader = ctx.computed(move |_| outside.get());
            let value = ctx.computed(move |cx| match cx.get(&reader) {
                1 | 2 => raise("computed"),
                value => value,
            });
            let log = log_effect(ctx, move |cx| {
                if catches {
                    caught(cx, &value)
                } else {
                    cx.get(&value)
                }
            });
            for bad in [1, 2] {
                input.set(bad);
                let want = if catches { "" } else { "computed" };
                assert_eq!(panic_of(|| reader.clear(ctx)), want);
            }
            input.set(3);
            reader.clear(ctx);
            let want: &[i32] = if catches { &[0, -1, -1, 3] } else { &[0, 3] };
            assert_eq!(*log.borrow(), want);
        });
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

/// How many random graphs to check.
fn seeds() -> u64 {
    std::env::var("EFFECT_PANIC_SEEDS")
        .map(|seeds| seeds.parse().expect("a number"))
        .unwrap_or(200)
}

/// Random numbers below a bound.
fn random(seed: u64) -> impl Fn(usize) -> usize {
    let state = Cell::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    move |bound| {
        let mut x = state.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        state.set(x);
        (x >> 32) as usize % bound
    }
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

    let mut panics = 0;
    for seed in 0..seeds() {
        let random = random(seed);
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

/// The same with computeds and effects that catch panics, and with clears. A
/// caught panic counts as a value of its own: after a write that does not panic,
/// an effect ran once if something it read changed, and never more than once.
#[test]
fn random_graphs_with_caught_panics() {
    const SOURCES: usize = 3;
    type Outcome = Option<i32>;
    /// What an effect saw in each of its runs.
    type Runs = Rc<RefCell<Vec<Vec<Outcome>>>>;

    /// A computed: what it reads, and whether it catches a panic of that.
    type Reads = (Vec<usize>, bool);

    fn compute((from, catches): &Reads, get: &dyn Fn(usize) -> i32) -> i32 {
        let mut sum = 0;
        for &read in from {
            sum += if *catches {
                catch_unwind(AssertUnwindSafe(|| get(read))).unwrap_or(5)
            } else {
                get(read)
            };
        }
        if sum % 5 == 3 {
            raise("computed");
        }
        sum % 7 / 2
    }

    /// The outcome of a node, `None` for a panic. `inner_catch` is set when a
    /// computed caught a panic on the way: on a refresh it may not get to, and
    /// then its reader sees the panic.
    fn plain(graph: &[Reads], inputs: &[i32], node: usize, inner_catch: &Cell<bool>) -> Outcome {
        if node < SOURCES {
            return Some(inputs[node]);
        }
        let get = |read| match plain(graph, inputs, read, inner_catch) {
            Some(value) => value,
            None => {
                inner_catch.set(inner_catch.get() || graph[node].1);
                raise("computed")
            }
        };
        catch_unwind(AssertUnwindSafe(|| compute(&graph[node], &get))).ok()
    }

    fn reaches(graph: &[Reads], source: usize, node: usize) -> bool {
        node == source
            || graph[node]
                .0
                .iter()
                .any(|&read| reaches(graph, source, read))
    }

    let (mut recoveries, mut exact) = (0, 0);
    for seed in 0..seeds() {
        let random = random(seed);
        let pick =
            |below: usize| -> Vec<usize> { (0..1 + random(3)).map(|_| random(below)).collect() };
        let mut graph: Vec<Reads> = vec![(Vec::new(), false); SOURCES];
        for node in SOURCES..SOURCES + 2 + random(5) {
            graph.push((pick(node), random(3) == 0));
        }

        let push = seed % 2 == 0;
        let ctx = if push {
            Context::new()
        } else {
            Context::with_revision_engine()
        };
        let mut inputs: Vec<i32> = (0..SOURCES).map(|_| random(9) as i32).collect();
        let sources: Vec<Source<i32>> = inputs.iter().map(|&value| ctx.source(value)).collect();
        let mut nodes: Vec<Computed<i32>> = sources.iter().map(|&s| mirror(&ctx, s)).collect();
        for reads in &graph[SOURCES..] {
            let (reads, before) = (reads.clone(), nodes.clone());
            nodes.push(ctx.computed(move |cx| compute(&reads, &|read| cx.get(&before[read]))));
        }
        let effects: Vec<(Vec<usize>, Runs)> = (0..1 + random(3))
            .map(|_| {
                let watched = pick(nodes.len());
                let log = Runs::default();
                let entries = Rc::clone(&log);
                let read: Vec<Computed<i32>> = watched.iter().map(|&node| nodes[node]).collect();
                ctx.effect(move |cx| {
                    let outcome = |value| catch_unwind(AssertUnwindSafe(|| cx.get(value))).ok();
                    let outcomes = read.iter().map(outcome).collect();
                    entries.borrow_mut().push(outcomes);
                });
                (watched, log)
            })
            .collect();

        // Which effects are up to date. A panic that left a write stopped one of
        // them, and until a write reaches that one, it has not seen the panic.
        let mut settled = vec![true; effects.len()];
        for step in 0..30 {
            let runs: Vec<usize> = effects.iter().map(|(_, log)| log.borrow().len()).collect();
            let mut changed = vec![random(SOURCES)];
            let mut cleared = false;
            let left = match random(8) {
                0 => {
                    cleared = true;
                    let node = nodes[random(nodes.len())];
                    panic_of(|| node.clear(&ctx))
                }
                1 => {
                    let node = nodes[random(nodes.len())];
                    let _ = panic_of(|| ctx.get(&node));
                    continue;
                }
                kind => {
                    if kind == 2 {
                        changed.push(random(SOURCES));
                    }
                    for &source in &changed {
                        inputs[source] = (inputs[source] + 1 + random(8) as i32) % 9;
                    }
                    panic_of(|| {
                        ctx.batch(|ctx| {
                            for &source in &changed {
                                ctx.set(&sources[source], inputs[source]);
                            }
                        })
                    })
                }
            };
            if !left.is_empty() {
                settled.fill(false);
                continue;
            }
            for (((watched, log), before), settled) in effects.iter().zip(runs).zip(&mut settled) {
                let log = log.borrow();
                let ran = log.len() - before;
                let place = format!("seed {seed}, step {step}, effect on {watched:?}: {log:?}");
                assert!(ran <= 1, "{place}");
                let inner_catch = Cell::new(false);
                let want: Vec<Outcome> = watched
                    .iter()
                    .map(|&node| plain(&graph, &inputs, node, &inner_catch))
                    .collect();
                let was_settled = *settled;
                *settled |= ran > 0 || !(inner_catch.get() || want.contains(&None));
                if *settled && !inner_catch.get() {
                    assert_eq!(log.last(), Some(&want), "{place}");
                }
                if !was_settled || cleared {
                    continue;
                }
                let last = &log[before - 1];
                let reached = watched
                    .iter()
                    .any(|&node| changed.iter().any(|&s| reaches(&graph, s, node)));
                if !reached {
                    assert_eq!(ran, 0, "{place}");
                } else if !inner_catch.get() {
                    if last.contains(&None) {
                        recoveries += usize::from(!want.contains(&None));
                    } else {
                        // What it saw were values, so only another one runs it.
                        assert_eq!(ran, usize::from(*last != want), "{place}");
                        exact += 1;
                    }
                }
            }
        }
    }
    assert!(recoveries > 50 && exact > 500, "{recoveries}, {exact}");
}
