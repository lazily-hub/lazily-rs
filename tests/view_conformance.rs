//! View-document conformance. Replays `lazily-spec/conformance/view`.
//!
//! Enumerates and replays every fixture from the pinned spec corpus.

#![cfg(feature = "view")]

mod common;

use std::fs;

use common::Expect;
use lazily::{Context, View};
use serde_json::{Value, json};

const SPEC_DIR: common::SpecDir = common::SpecDir("view");

const FIXTURES: &[&str] = &[
    "batch_send.json",
    "counter.json",
    "field_change.json",
    "malformed_rejected.json",
];

fn load_fixture(name: &str) -> Value {
    let path = format!("{SPEC_DIR}/{name}");
    let raw = crate::common::spec_read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read fixture {path}: {e}"));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("failed to parse fixture {path}: {e}"))
}

fn observe(view: &View, ctx: &Context, block: &Expect) {
    block.assert_key("signals", view.signals_json(ctx));
    block.assert_key("expressions", view.expressions_json(ctx));
    block.assert_key("layout", view.layout_json());
    block.assert_key("trace", Value::Array(Vec::new()));
    block.assert_key("chart", view.chart_json(ctx));
}

fn run_fixture(name: &str) {
    let fixture = load_fixture(name);
    let ctx = Context::new();
    let view = View::install(&ctx, fixture.get("view").expect("view"))
        .unwrap_or_else(|e| panic!("{name}: install: {e}"));
    let _subscription = view.subscription();

    let fx = Expect::new(format!("{SPEC_DIR}/{name}"), "<fixture>", &fixture);
    fx.excuse_key("kind", "corpus routing tag");
    fx.excuse_key("view", "the view document under test; an input");
    fx.excuse_key("steps", "the event sequence replayed below");
    observe(&view, &ctx, &fx);

    let steps = fx.raw()["steps"].as_array().expect("steps");
    for (i, step) in steps.iter().enumerate() {
        let step = fx.nested(format!("steps[{i}]"), step);
        step.excuse_key("node", "the node the event is dispatched to; an input");
        step.excuse_key("event", "the semantic event; an input");
        step.excuse_key("value", "the event payload; an input");
        let node = step.raw()["node"].as_str().expect("node");
        let event = step.raw()["event"].as_str().expect("event");
        let trace = view
            .dispatch_json(&ctx, node, event, &step.raw()["value"])
            .unwrap_or_else(|e| panic!("{name} step {i}: {e}"));
        step.assert_key("signals", view.signals_json(&ctx));
        step.assert_key("expressions", view.expressions_json(&ctx));
        step.assert_key("trace", trace);
        step.assert_key("chart", view.chart_json(&ctx));
    }
}

fn run_malformed() {
    let fixture = load_fixture("malformed_rejected.json");
    let fx = Expect::new(
        format!("{SPEC_DIR}/malformed_rejected.json"),
        "<fixture>",
        &fixture,
    );
    fx.excuse_key("kind", "corpus routing tag");
    fx.excuse_key(
        "cases",
        "each case is an input document install must reject",
    );
    let cases = fx.raw()["cases"].as_array().expect("cases");
    assert!(!cases.is_empty(), "malformed corpus must contain cases");
    for case in cases {
        let name = case["name"].as_str().expect("case name");
        let ctx = Context::new();
        let err = View::install(&ctx, &case["view"]);
        assert!(err.is_err(), "{name} must be rejected");
    }
}

#[test]
fn view_conformance() {
    assert!(SPEC_DIR.is_dir(), "missing canonical {SPEC_DIR} fixtures");
    let mut found: Vec<String> = fs::read_dir(SPEC_DIR.path())
        .unwrap_or_else(|e| panic!("read {}: {e}", SPEC_DIR.path().display()))
        .map(|entry| {
            entry
                .unwrap_or_else(|e| panic!("read entry: {e}"))
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.ends_with(".json"))
        .collect();
    found.sort();
    assert_eq!(found, FIXTURES, "view fixture set changed");
    run_fixture("counter.json");
    run_fixture("field_change.json");
    run_fixture("batch_send.json");
    run_malformed();
}

// ---------------------------------------------------------------------------
// Depth. A document decides how deep its nodes, expressions, and effects nest.
// ---------------------------------------------------------------------------

/// `inner` inside `depth` one-argument operations.
///
/// `serde_json` drops a [`Value`] recursively, so the caller must never let go
/// of the result.
fn nested(depth: usize, op: &str, inner: Value) -> Value {
    (0..depth).fold(inner, |value, _| {
        let mut object = serde_json::Map::new();
        object.insert("op".into(), op.into());
        object.insert("args".into(), Value::Array(vec![value]));
        Value::Object(object)
    })
}

#[test]
fn nodes_may_nest_deeper_than_the_stack() {
    const N: usize = 50_000;
    let nodes: serde_json::Map<String, Value> = (0..N)
        .map(|i| {
            let children: Vec<String> = (i + 1 < N)
                .then(|| format!("n{}", i + 1))
                .into_iter()
                .collect();
            (
                format!("n{i}"),
                json!({"role": "region", "children": children}),
            )
        })
        .collect();
    let doc = json!({"id": "v", "root": "n0", "signals": {}, "nodes": nodes});
    let view = View::install(&Context::new(), &doc).unwrap();
    let layout = view.layout_json();
    let ids = layout
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["id"].as_str().unwrap());
    assert!(ids.eq((0..N).map(|i| format!("n{i}"))));
}

#[test]
fn expressions_and_effects_may_nest_deeper_than_the_stack() {
    const N: usize = 50_000;
    let mut doc = std::mem::ManuallyDrop::new(json!({
        "id": "v",
        "root": "n",
        "signals": {"s": {"initial": 1}},
        "nodes": {"n": {"role": "button", "effects": {}}},
    }));
    let node = &mut doc["nodes"]["n"];
    node["text"] = nested(N, "concat", json!({"op": "ref", "args": ["s"]}));
    // Assigned, not written inside `json!`: that would copy the nested value,
    // recursively.
    let mut set = json!({"op": "set", "args": ["s", null]});
    set["args"][1] = nested(N, "trim", json!({"op": "call", "args": ["event"]}));
    let mut batch = nested(N, "batch", Value::Null);
    let mut innermost = &mut batch;
    while !innermost.is_null() {
        innermost = &mut innermost["args"][0];
    }
    *innermost = set;
    node["effects"]["activate"] = batch;

    let ctx = Context::new();
    let view = View::install(&ctx, &doc).unwrap();
    assert_eq!(view.expressions_json(&ctx), json!({"n.text": "1"}));
    let trace = view
        .dispatch_json(&ctx, "n", "activate", &json!(" 7 "))
        .unwrap();
    assert_eq!(trace, json!([{"op": "set", "signal": "s", "value": "7"}]));
    assert_eq!(view.expressions_json(&ctx), json!({"n.text": "7"}));
}

/// The value of an expression, computed the way the document reads.
fn eval_recursive(expr: &Value, signals: &Value) -> Result<Value, String> {
    let text = |value: Value| match value {
        Value::Null => String::new(),
        Value::String(text) => text,
        other => other.to_string(),
    };
    if !expr.is_object() {
        return Ok(expr.clone());
    }
    let args = expr["args"].as_array().unwrap();
    let eval = |i: usize| eval_recursive(&args[i], signals);
    Ok(match expr["op"].as_str().unwrap() {
        "lit" => args[0].clone(),
        "ref" => signals[args[0].as_str().unwrap()].clone(),
        "if" => match eval(0)? {
            Value::Bool(true) => eval(1)?,
            Value::Bool(false) => eval(2)?,
            _ => return Err("if condition must be a boolean".into()),
        },
        "eq" => {
            let left = eval(0)?;
            json!(left == eval(1)?)
        }
        "trim" => json!(text(eval(0)?).trim()),
        "concat" => {
            let mut all = String::new();
            for i in 0..args.len() {
                all += &text(eval(i)?);
            }
            json!(all)
        }
        "call" => match args[0].as_str().unwrap() {
            "not" => match eval(1)? {
                Value::Bool(flag) => json!(!flag),
                _ => return Err("not expects a boolean".into()),
            },
            "len" => match eval(1)? {
                Value::String(text) => json!(text.chars().count()),
                _ => return Err("len expects a string".into()),
            },
            _ => {
                let mut sum = 0i64;
                for i in 1..args.len() {
                    let n = eval(i)?.as_i64().ok_or("add expects integers")?;
                    sum = sum.checked_add(n).ok_or("add overflow")?;
                }
                json!(sum)
            }
        },
        other => unreachable!("{other}"),
    })
}

#[test]
fn expressions_evaluate_as_the_document_reads() {
    fn random(next: &mut impl FnMut(u64) -> u64, depth: u32) -> Value {
        if depth == 0 || next(5) == 0 {
            return match next(8) {
                0 => json!(null),
                1 => json!(true),
                2 => json!(false),
                3 => json!(i64::MAX),
                4 => json!(" x "),
                5 => json!({"op": "ref", "args": ["b"]}),
                6 => json!({"op": "lit", "args": ["é"]}),
                _ => json!({"op": "ref", "args": ["n"]}),
            };
        }
        let (op, name, count) = [
            ("if", None, 3),
            ("eq", None, 2),
            ("trim", None, 1),
            ("concat", None, next(4)),
            ("call", Some("not"), 1),
            ("call", Some("len"), 1),
            ("call", Some("add"), 2 + next(2)),
        ][next(7) as usize];
        let mut args: Vec<Value> = name.into_iter().map(Value::from).collect();
        args.extend((0..count).map(|_| random(next, depth - 1)));
        json!({"op": op, "args": args})
    }

    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = move |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    let (mut values, mut errors) = (0, 0);
    while values < 1000 || errors < 1000 {
        let expr = random(&mut next, 4);
        if !expr.is_object() {
            continue;
        }
        let doc = json!({
            "id": "v",
            "root": "n",
            "signals": {"b": {"initial": true}, "n": {"initial": 3}},
            "nodes": {"n": {"role": "text", "text": expr}},
        });
        let ctx = Context::new();
        let actual =
            View::install(&ctx, &doc).map(|view| view.expressions_json(&ctx)["n.text"].clone());
        let expected =
            eval_recursive(&expr, &json!({"b": true, "n": 3})).map_err(|e| format!("n.text: {e}"));
        assert_eq!(actual, expected, "{expr}");
        if actual.is_ok() {
            values += 1
        } else {
            errors += 1
        }
    }
}
