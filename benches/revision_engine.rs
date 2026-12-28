//! `#lzspecrevisionengine` crossover benchmark: push vs revision on
//! high-fan-out write-heavy workloads.
//!
//! The revision engine trades O(dirty-cone) writes for O(1) writes at the cost
//! of O(changed-subpath) reads. This benchmark measures the crossover:
//! - **High-fan-out write**: cell → N dependent slots. Push walks all N (O(N));
//!   revision bumps a counter (O(1)).
//! - **Subsequent read**: the memo guard suppresses downstream cascade in both
//!   engines when values are equal.

#![allow(dead_code)]

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use lazily::Context;

const FAN_OUTS: [usize; 4] = [1, 16, 128, 1024];
const WRITES_PER_MEASUREMENT: usize = 10;

fn make_fanout_graph(
    ctx: &Context,
    fanout: usize,
) -> (lazily::Source<i32>, Vec<lazily::Computed<i32>>) {
    let source = ctx.source(0);
    let slots: Vec<_> = (0..fanout)
        .map(|_| ctx.computed(move |ctx| ctx.get(&source) + 1))
        .collect();
    // Prime: compute all slots once.
    for s in &slots {
        let _ = ctx.get(s);
    }
    (source, slots)
}

fn bench_write_cost(c: &mut Criterion) {
    let mut group = c.benchmark_group("revision_write_cost");

    for &fanout in &FAN_OUTS {
        group.bench_with_input(BenchmarkId::new("push", fanout), &fanout, |b, &fanout| {
            b.iter(|| {
                let ctx = Context::new();
                let (source, _) = make_fanout_graph(&ctx, fanout);
                for i in 0..WRITES_PER_MEASUREMENT as i32 {
                    ctx.set(&source, i);
                }
                black_box(&ctx);
            });
        });

        group.bench_with_input(
            BenchmarkId::new("revision", fanout),
            &fanout,
            |b, &fanout| {
                b.iter(|| {
                    let ctx = Context::with_revision_engine();
                    let (source, _) = make_fanout_graph(&ctx, fanout);
                    for i in 0..WRITES_PER_MEASUREMENT as i32 {
                        ctx.set(&source, i);
                    }
                    black_box(&ctx);
                });
            },
        );
    }
    group.finish();
}

fn bench_write_then_read(c: &mut Criterion) {
    let mut group = c.benchmark_group("revision_write_then_read");

    for &fanout in &FAN_OUTS {
        group.bench_with_input(BenchmarkId::new("push", fanout), &fanout, |b, &fanout| {
            b.iter(|| {
                let ctx = Context::new();
                let (source, slots) = make_fanout_graph(&ctx, fanout);
                ctx.set(&source, 42);
                for s in &slots {
                    black_box(ctx.get(s));
                }
            });
        });

        group.bench_with_input(
            BenchmarkId::new("revision", fanout),
            &fanout,
            |b, &fanout| {
                b.iter(|| {
                    let ctx = Context::with_revision_engine();
                    let (source, slots) = make_fanout_graph(&ctx, fanout);
                    ctx.set(&source, 42);
                    for s in &slots {
                        black_box(ctx.get(s));
                    }
                });
            },
        );
    }
    group.finish();
}

/// One write with N effects, each on its own computed. `changed`: all computeds
/// read the written source. `unrelated`: none does. `source`: the effects read
/// the written source themselves.
fn bench_effects(c: &mut Criterion) {
    let mut group = c.benchmark_group("revision_effects");
    for (engine, new) in [
        ("push", Context::new as fn() -> Context),
        ("revision", Context::with_revision_engine),
    ] {
        for effects in [4usize, 64] {
            for case in ["changed", "unrelated", "source"] {
                let ctx = new();
                let source = ctx.source(0);
                let other = ctx.source(0);
                for _ in 0..effects {
                    let value = ctx.computed(move |cx| cx.get(&source) + 1);
                    if case == "source" {
                        ctx.effect(move |cx| {
                            black_box(cx.get(&source));
                        });
                    } else {
                        ctx.effect(move |cx| {
                            black_box(cx.get(&value));
                        });
                    }
                }
                let written = if case == "unrelated" { other } else { source };
                let mut next = 0;
                group.bench_function(BenchmarkId::new(format!("{case}/{engine}"), effects), |b| {
                    b.iter(|| {
                        next += 1;
                        ctx.set(&written, next);
                    });
                });
            }
        }
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_write_cost,
    bench_write_then_read,
    bench_effects
);
criterion_main!(benches);
