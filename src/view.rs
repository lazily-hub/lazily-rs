//! Host-neutral view compute document.
//!
//! A view is installed onto one [`Context`]: each signal becomes a [`Source`],
//! each `text` / `hidden` / `disabled` expression becomes a guarded [`Computed`],
//! and the optional chart becomes one [`StateChart`] cell. Semantic events run
//! their effect trees on dispatch. The conformance trace records `set` and
//! `send` only.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use serde_json::{Map, Value, json};

use crate::context::ComputeOps;
use crate::{ChartDef, Computed, Context, Effect, Source, StateChart};

const ROLES: &[&str] = &["text", "button", "field", "list", "region"];
const FLOWS: &[&str] = &["row", "column", "stack"];
const ALIGNS: &[&str] = &["start", "center", "end", "stretch"];
const EVENTS: &[&str] = &["activate", "change", "submit"];
const EXPR_OPS: &[&str] = &["lit", "ref", "call", "if", "eq", "concat", "trim"];
const EFFECT_OPS: &[&str] = &["set", "batch", "send"];
const CALLS: &[&str] = &["event", "not", "add", "len"];

#[derive(Clone, Debug, PartialEq)]
enum ViewValue {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
}

type Signals = BTreeMap<String, Source<ViewValue>>;

/// One step of an expression. The steps run in order over a stack of values.
enum Step {
    Push(ViewValue),
    Ref(String),
    Event,
    Not,
    Len,
    Trim,
    Eq,
    /// Append the top value to the text below it.
    Append,
    /// Add the top value to the integer below it.
    Add,
    /// Take the condition off the stack; go on at this step if it is false.
    Unless(usize),
    Goto(usize),
}

/// A validated expression, flat: running, copying, and dropping it do not depend
/// on how deep the document nested it.
type Program = Vec<Step>;

/// What an effect does, `batch` already spelled out in order.
enum Action {
    Set {
        signal: String,
        value: Program,
    },
    Send {
        event: String,
        payload: Option<Program>,
    },
}

struct NodeRec {
    role: String,
    children: Vec<String>,
    flow: Option<String>,
}

/// An installed view document.
pub struct View {
    signals: Rc<Signals>,
    exprs: BTreeMap<String, Computed<ViewValue>>,
    nodes: BTreeMap<String, NodeRec>,
    root: String,
    effects: BTreeMap<String, BTreeMap<String, Vec<Action>>>,
    chart: Option<StateChart>,
    /// Subscription effect. Dropping the handle does not dispose the node.
    host: Effect,
}

impl View {
    /// Install `doc` onto `ctx`. `doc` is a `schemas/view.json` document.
    pub fn install(ctx: &Context, doc: &Value) -> Result<Self, String> {
        let obj = doc
            .as_object()
            .ok_or_else(|| "view must be a JSON object".to_string())?;
        allow(obj, &["id", "root", "signals", "nodes", "chart"], "view")?;
        let id = req_str(obj, "id", "view")?;
        if id.is_empty() {
            return Err("view id must be a non-empty string".into());
        }
        let root = req_str(obj, "root", "view")?;
        if root.is_empty() {
            return Err("view root must be a non-empty string".into());
        }

        let signals_obj = req_obj(obj, "signals", "view")?;
        let mut signal_ids = BTreeSet::new();
        let mut initials = BTreeMap::new();
        for (sid, raw) in signals_obj {
            if sid.is_empty() {
                return Err("signal id must be a non-empty string".into());
            }
            let sig = raw
                .as_object()
                .ok_or_else(|| format!("signal `{sid}` must be an object"))?;
            allow(sig, &["initial"], &format!("signal `{sid}`"))?;
            let initial = json_literal(req(sig, "initial", &format!("signal `{sid}`"))?)?;
            signal_ids.insert(sid.clone());
            initials.insert(sid.clone(), initial);
        }

        let has_chart = match obj.get("chart") {
            None => false,
            Some(v) if v.is_object() => true,
            Some(_) => return Err("chart must be a statechart document".into()),
        };
        let chart_def = if has_chart {
            Some(ChartDef::from_json(&obj["chart"])?)
        } else {
            None
        };

        let nodes_obj = req_obj(obj, "nodes", "view")?;
        if nodes_obj.is_empty() {
            return Err("view nodes must contain at least one node".into());
        }
        let mut nodes = BTreeMap::new();
        let mut effects = BTreeMap::new();
        let mut expr_docs: Vec<(String, Program)> = Vec::new();
        for (nid, raw) in nodes_obj {
            if nid.is_empty() {
                return Err("node id must be a non-empty string".into());
            }
            let node = raw
                .as_object()
                .ok_or_else(|| format!("node `{nid}` must be an object"))?;
            allow(
                node,
                &[
                    "role", "children", "layout", "text", "bind", "hidden", "disabled", "effects",
                ],
                &format!("node `{nid}`"),
            )?;
            let role = req_str(node, "role", &format!("node `{nid}`"))?;
            if !ROLES.contains(&role) {
                return Err(format!("unknown role `{role}`"));
            }
            let children = match node.get("children") {
                None => Vec::new(),
                Some(v) => parse_children(nid, v)?,
            };
            let flow = match node.get("layout") {
                None => None,
                Some(v) => parse_layout(nid, v)?,
            };
            if let Some(bind) = node.get("bind") {
                let bind = bind
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("node `{nid}` bind must be a non-empty string"))?;
                if !signal_ids.contains(bind) {
                    return Err(format!("bind names unknown signal `{bind}`"));
                }
            }
            if let Some(text) = node.get("text") {
                let expr = standing_expr(text, &signal_ids)?;
                expr_docs.push((format!("{nid}.text"), expr));
            }
            if let Some(hidden) = node.get("hidden") {
                let expr = standing_bool_or_expr("hidden", hidden, &signal_ids)?;
                expr_docs.push((format!("{nid}.hidden"), expr));
            }
            if let Some(disabled) = node.get("disabled") {
                let expr = standing_bool_or_expr("disabled", disabled, &signal_ids)?;
                expr_docs.push((format!("{nid}.disabled"), expr));
            }
            if let Some(raw_effects) = node.get("effects") {
                let map = raw_effects
                    .as_object()
                    .ok_or_else(|| format!("node `{nid}` effects must be an object"))?;
                allow(map, EVENTS, &format!("node `{nid}` effects"))?;
                let mut stored = BTreeMap::new();
                for (event, effect) in map {
                    stored.insert(
                        event.clone(),
                        compile_effect(effect, &signal_ids, has_chart)?,
                    );
                }
                if !stored.is_empty() {
                    effects.insert(nid.clone(), stored);
                }
            }
            nodes.insert(
                nid.clone(),
                NodeRec {
                    role: role.to_string(),
                    children,
                    flow,
                },
            );
        }
        if !nodes.contains_key(root) {
            return Err(format!("root `{root}` is not a node"));
        }
        check_tree(root, &nodes)?;

        let mut signals = BTreeMap::new();
        for (sid, initial) in initials {
            signals.insert(sid, ctx.source(initial));
        }
        let signals = Rc::new(signals);
        for (key, expr) in &expr_docs {
            run(expr, &signals, None, ctx).map_err(|e| format!("{key}: {e}"))?;
        }
        let mut exprs = BTreeMap::new();
        for (key, expr) in expr_docs {
            let captured = Rc::clone(&signals);
            let label = key.clone();
            let handle = ctx.computed(move |compute| {
                run(&expr, &captured, None, compute).unwrap_or_else(|e| panic!("{label}: {e}"))
            });
            exprs.insert(key, handle);
        }
        let chart = chart_def.map(|def| StateChart::new(ctx, def));
        let host = subscribe(ctx, &signals, &exprs);

        Ok(Self {
            signals,
            exprs,
            nodes,
            root: root.to_string(),
            effects,
            chart,
            host,
        })
    }

    /// The host subscription effect. The handle does not dispose on drop.
    pub fn subscription(&self) -> Effect {
        self.host
    }

    /// Current signal values, keyed by signal id.
    pub fn signals_json(&self, ctx: &Context) -> Value {
        let mut map = Map::new();
        for (id, source) in self.signals.iter() {
            map.insert(id.clone(), to_json(&source.get(ctx)));
        }
        Value::Object(map)
    }

    /// Installed `text` / `hidden` / `disabled` values, keyed `nodeId.field`.
    pub fn expressions_json(&self, ctx: &Context) -> Value {
        let mut map = Map::new();
        for (id, computed) in &self.exprs {
            map.insert(id.clone(), to_json(&computed.get(ctx)));
        }
        Value::Object(map)
    }

    /// Abstract layout in preorder from the root.
    pub fn layout_json(&self) -> Value {
        let mut out = Vec::new();
        // Nodes still to list, next one last.
        let mut pending = vec![&self.root];
        while let Some(id) = pending.pop() {
            let node = &self.nodes[id];
            out.push(json!({
                "id": id,
                "role": node.role,
                "children": node.children,
                "flow": node.flow,
            }));
            pending.extend(node.children.iter().rev());
        }
        Value::Array(out)
    }

    /// Active chart leaves, sorted, or null when the document has no chart.
    pub fn chart_json(&self, ctx: &Context) -> Value {
        match &self.chart {
            None => Value::Null,
            Some(chart) => {
                let mut leaves = chart.active_leaves(ctx);
                leaves.sort();
                Value::Array(leaves.into_iter().map(Value::String).collect())
            }
        }
    }

    /// Dispatch one semantic event. Unknown nodes and unknown event names are
    /// errors. A known event the node does not handle yields an empty trace.
    pub fn dispatch_json(
        &self,
        ctx: &Context,
        node: &str,
        event: &str,
        value: &Value,
    ) -> Result<Value, String> {
        if !EVENTS.contains(&event) {
            return Err(format!("unknown event `{event}`"));
        }
        if !self.nodes.contains_key(node) {
            return Err(format!("unknown node `{node}`"));
        }
        let Some(effect) = self.effects.get(node).and_then(|map| map.get(event)) else {
            return Ok(Value::Array(Vec::new()));
        };
        let payload = json_literal(value)?;
        let mut trace = Vec::new();
        for action in effect {
            trace.push(self.perform(ctx, action, &payload)?);
        }
        Ok(Value::Array(trace))
    }

    /// Carry out one action and return its trace record.
    fn perform(
        &self,
        ctx: &Context,
        action: &Action,
        payload: &ViewValue,
    ) -> Result<Value, String> {
        match action {
            Action::Set { signal, value } => {
                let value = run(value, &self.signals, Some(payload), ctx)?;
                let record = json!({"op": "set", "signal": signal, "value": to_json(&value)});
                source(&self.signals, signal)?.set(ctx, value);
                Ok(record)
            }
            Action::Send {
                event,
                payload: sent,
            } => {
                let chart = self
                    .chart
                    .as_ref()
                    .ok_or_else(|| "send requires a chart".to_string())?;
                let mut record = json!({"op": "send", "event": event});
                if let Some(sent) = sent {
                    record["payload"] = to_json(&run(sent, &self.signals, Some(payload), ctx)?);
                }
                let _accepted = chart.send(ctx, event, &HashMap::new());
                Ok(record)
            }
        }
    }
}

fn subscribe(
    ctx: &Context,
    signals: &Signals,
    exprs: &BTreeMap<String, Computed<ViewValue>>,
) -> Effect {
    if !exprs.is_empty() {
        let handles: Vec<Computed<ViewValue>> = exprs.values().copied().collect();
        ctx.effect(move |compute| {
            for handle in &handles {
                let _value = handle.get(compute);
            }
        })
    } else if !signals.is_empty() {
        let handles: Vec<Source<ViewValue>> = signals.values().copied().collect();
        ctx.effect(move |compute| {
            for handle in &handles {
                let _value = handle.get(compute);
            }
        })
    } else {
        ctx.effect(|_compute| {})
    }
}

fn check_tree(root: &str, nodes: &BTreeMap<String, NodeRec>) -> Result<(), String> {
    // The path from the root to the node being checked, each with the children
    // it still has to check.
    let mut path = vec![(root, nodes[root].children.iter())];
    let mut open = HashSet::from([root]);
    let mut done = HashSet::new();
    while let Some((id, rest)) = path.last_mut() {
        let Some(child) = rest.next() else {
            open.remove(id);
            done.insert(*id);
            path.pop();
            continue;
        };
        let Some(node) = nodes.get(child) else {
            return Err(format!("children name unknown node `{child}`"));
        };
        if done.contains(child.as_str()) {
            return Err(format!("node `{child}` has more than one parent"));
        }
        if !open.insert(child) {
            return Err(format!("children cycle at `{child}`"));
        }
        path.push((child, node.children.iter()));
    }
    if done.len() != nodes.len() {
        return Err("a node is not reachable from root".into());
    }
    Ok(())
}

fn parse_children(nid: &str, value: &Value) -> Result<Vec<String>, String> {
    let arr = value
        .as_array()
        .ok_or_else(|| format!("node `{nid}` children must be an array"))?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for child in arr {
        let child = child
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("node `{nid}` children must be non-empty strings"))?;
        if !seen.insert(child.to_string()) {
            return Err(format!("node `{nid}` repeats child `{child}`"));
        }
        out.push(child.to_string());
    }
    Ok(out)
}

fn parse_layout(nid: &str, value: &Value) -> Result<Option<String>, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| format!("node `{nid}` layout must be an object"))?;
    allow(
        obj,
        &["flow", "align", "grow"],
        &format!("node `{nid}` layout"),
    )?;
    let flow = match obj.get("flow") {
        None => None,
        Some(v) => {
            let flow = v
                .as_str()
                .ok_or_else(|| format!("node `{nid}` layout.flow must be a string"))?;
            if !FLOWS.contains(&flow) {
                return Err(format!("unknown flow `{flow}`"));
            }
            Some(flow.to_string())
        }
    };
    if let Some(align) = obj.get("align") {
        let align = align
            .as_str()
            .ok_or_else(|| format!("node `{nid}` layout.align must be a string"))?;
        if !ALIGNS.contains(&align) {
            return Err(format!("unknown align `{align}`"));
        }
    }
    if let Some(grow) = obj.get("grow") {
        let grow = grow
            .as_i64()
            .ok_or_else(|| format!("node `{nid}` layout.grow must be an integer"))?;
        if grow < 0 {
            return Err("layout.grow must be >= 0".into());
        }
    }
    Ok(flow)
}

fn standing_expr(value: &Value, signals: &BTreeSet<String>) -> Result<Program, String> {
    if let Some(text) = value.as_str() {
        return Ok(vec![Step::Push(ViewValue::Str(text.to_string()))]);
    }
    if value.is_object() {
        return compile_arg(value, signals, false);
    }
    Err("text must be a string or an expression".into())
}

fn standing_bool_or_expr(
    field: &str,
    value: &Value,
    signals: &BTreeSet<String>,
) -> Result<Program, String> {
    if let Value::Bool(flag) = value {
        return Ok(vec![Step::Push(ViewValue::Bool(*flag))]);
    }
    if value.is_object() {
        return compile_arg(value, signals, false);
    }
    Err(format!("{field} must be a boolean or an expression"))
}

/// Validate an argument, an expression object or a literal, and flatten it.
fn compile_arg(
    value: &Value,
    signals: &BTreeSet<String>,
    in_effect: bool,
) -> Result<Program, String> {
    enum Task<'a> {
        Arg(&'a Value),
        Emit(Step),
        /// The condition of an `if` is done, and then its first branch.
        Then,
        Else,
        EndIf,
    }
    /// Every argument, followed by the step that folds it into the result.
    fn fold<'a>(tasks: &mut Vec<Task<'a>>, args: &'a [Value], step: fn() -> Step) {
        for arg in args.iter().rev() {
            tasks.push(Task::Emit(step()));
            tasks.push(Task::Arg(arg));
        }
    }
    let mut program = Program::new();
    // Steps waiting for the position to continue at.
    let mut open: Vec<usize> = Vec::new();
    // What is left to do, next one last.
    let mut tasks = vec![Task::Arg(value)];
    while let Some(task) = tasks.pop() {
        let value = match task {
            Task::Arg(value) => value,
            Task::Emit(step) => {
                program.push(step);
                continue;
            }
            Task::Then => {
                open.push(program.len());
                program.push(Step::Unless(0));
                continue;
            }
            Task::Else => {
                let unless = open.pop().expect("opened by Then");
                open.push(program.len());
                program.push(Step::Goto(0));
                program[unless] = Step::Unless(program.len());
                continue;
            }
            Task::EndIf => {
                let goto = open.pop().expect("opened by Else");
                program[goto] = Step::Goto(program.len());
                continue;
            }
        };
        let Some(obj) = value.as_object() else {
            program.push(Step::Push(json_literal(value)?));
            continue;
        };
        allow(obj, &["op", "args"], "expression")?;
        let op = req_str(obj, "op", "expression")?;
        if !EXPR_OPS.contains(&op) {
            return Err(format!("unknown expression op `{op}`"));
        }
        let args = req(obj, "args", "expression")?
            .as_array()
            .ok_or_else(|| "expression args must be an array".to_string())?;
        match op {
            "lit" => {
                if args.len() != 1 {
                    return Err("lit takes one literal".into());
                }
                program.push(Step::Push(json_literal(&args[0])?));
            }
            "ref" => {
                if args.len() != 1 {
                    return Err("ref takes one signal id".into());
                }
                let id = args[0]
                    .as_str()
                    .ok_or_else(|| "ref argument must be a string".to_string())?;
                if !signals.contains(id) {
                    return Err(format!("unknown signal `{id}`"));
                }
                program.push(Step::Ref(id.to_string()));
            }
            "call" => {
                let Some((name, rest)) = args.split_first() else {
                    return Err("call takes a name".into());
                };
                let name = name
                    .as_str()
                    .ok_or_else(|| "call name must be a string".to_string())?;
                if !CALLS.contains(&name) {
                    return Err(format!("unknown call `{name}`"));
                }
                match name {
                    "event" => {
                        if !rest.is_empty() {
                            return Err("event takes no arguments".into());
                        }
                        if !in_effect {
                            return Err("event is illegal outside an effect".into());
                        }
                        program.push(Step::Event);
                    }
                    "not" => {
                        if rest.len() != 1 {
                            return Err("not takes one boolean".into());
                        }
                        fold(&mut tasks, rest, || Step::Not);
                    }
                    "add" => {
                        if rest.len() < 2 {
                            return Err("add takes two or more integers".into());
                        }
                        program.push(Step::Push(ViewValue::Int(0)));
                        fold(&mut tasks, rest, || Step::Add);
                    }
                    "len" => {
                        if rest.len() != 1 {
                            return Err("len takes one string".into());
                        }
                        fold(&mut tasks, rest, || Step::Len);
                    }
                    _ => unreachable!(),
                }
            }
            "if" => {
                let [condition, yes, no] = args.as_slice() else {
                    return Err("if takes three arguments".into());
                };
                tasks.extend([
                    Task::EndIf,
                    Task::Arg(no),
                    Task::Else,
                    Task::Arg(yes),
                    Task::Then,
                    Task::Arg(condition),
                ]);
            }
            "eq" => {
                let [left, right] = args.as_slice() else {
                    return Err("eq takes two arguments".into());
                };
                tasks.extend([Task::Emit(Step::Eq), Task::Arg(right), Task::Arg(left)]);
            }
            "concat" => {
                program.push(Step::Push(ViewValue::Str(String::new())));
                fold(&mut tasks, args, || Step::Append);
            }
            "trim" => {
                if args.len() != 1 {
                    return Err("trim takes one value".into());
                }
                fold(&mut tasks, args, || Step::Trim);
            }
            _ => unreachable!(),
        }
    }
    Ok(program)
}

/// Validate an effect and spell out what it does, in order.
fn compile_effect(
    effect: &Value,
    signals: &BTreeSet<String>,
    has_chart: bool,
) -> Result<Vec<Action>, String> {
    let mut actions = Vec::new();
    // Effects still to look at, next one last.
    let mut pending = vec![effect];
    while let Some(effect) = pending.pop() {
        let obj = effect
            .as_object()
            .ok_or_else(|| "effect must be an object".to_string())?;
        allow(obj, &["op", "args"], "effect")?;
        let op = req_str(obj, "op", "effect")?;
        if !EFFECT_OPS.contains(&op) {
            return Err(format!("unknown effect op `{op}`"));
        }
        let args = req(obj, "args", "effect")?
            .as_array()
            .ok_or_else(|| "effect args must be an array".to_string())?;
        match op {
            "set" => {
                if args.len() != 2 {
                    return Err("set takes a signal id and a value".into());
                }
                let id = args[0]
                    .as_str()
                    .ok_or_else(|| "set signal id must be a string".to_string())?;
                if !signals.contains(id) {
                    return Err(format!("unknown signal `{id}`"));
                }
                actions.push(Action::Set {
                    signal: id.to_string(),
                    value: compile_arg(&args[1], signals, true)?,
                });
            }
            "send" => {
                if !has_chart {
                    return Err("send requires a chart".into());
                }
                if args.len() != 1 && args.len() != 2 {
                    return Err("send takes an event name and an optional payload".into());
                }
                let event = args[0]
                    .as_str()
                    .ok_or_else(|| "send event must be a string".to_string())?;
                let payload = match args.get(1) {
                    Some(value) => Some(compile_arg(value, signals, true)?),
                    None => None,
                };
                actions.push(Action::Send {
                    event: event.to_string(),
                    payload,
                });
            }
            "batch" => {
                if args.is_empty() {
                    return Err("batch takes one or more effects".into());
                }
                pending.extend(args.iter().rev());
            }
            _ => unreachable!(),
        }
    }
    Ok(actions)
}

fn source<'a>(signals: &'a Signals, id: &str) -> Result<&'a Source<ViewValue>, String> {
    signals
        .get(id)
        .ok_or_else(|| format!("unknown signal `{id}`"))
}

/// Run a compiled expression against the current signal values.
fn run<C: ComputeOps>(
    program: &[Step],
    signals: &Signals,
    payload: Option<&ViewValue>,
    ctx: &C,
) -> Result<ViewValue, String> {
    fn pop(values: &mut Vec<ViewValue>) -> ViewValue {
        values.pop().expect("a step only takes what was pushed")
    }
    let mut values = Vec::new();
    let mut at = 0;
    while let Some(step) = program.get(at) {
        at += 1;
        let value = match step {
            Step::Push(value) => value.clone(),
            Step::Ref(id) => source(signals, id)?.get(ctx),
            Step::Event => payload
                .cloned()
                .ok_or_else(|| "event is illegal outside an effect".to_string())?,
            Step::Not => match pop(&mut values) {
                ViewValue::Bool(flag) => ViewValue::Bool(!flag),
                _ => return Err("not expects a boolean".into()),
            },
            Step::Len => match pop(&mut values) {
                ViewValue::Str(text) => ViewValue::Int(text.chars().count() as i64),
                _ => return Err("len expects a string".into()),
            },
            Step::Trim => ViewValue::Str(stringify(pop(&mut values)).trim().to_string()),
            Step::Eq => {
                let right = pop(&mut values);
                ViewValue::Bool(pop(&mut values) == right)
            }
            Step::Append => {
                let more = pop(&mut values);
                match (pop(&mut values), more) {
                    // Take over the text instead of copying it, or a deep
                    // concat would copy it once per level.
                    (ViewValue::Str(text), more) if text.is_empty() => {
                        ViewValue::Str(stringify(more))
                    }
                    (ViewValue::Str(mut text), more) => {
                        text.push_str(&stringify(more));
                        ViewValue::Str(text)
                    }
                    _ => unreachable!("concat starts from a text"),
                }
            }
            Step::Add => match (pop(&mut values), pop(&mut values)) {
                (ViewValue::Int(n), ViewValue::Int(sum)) => ViewValue::Int(
                    sum.checked_add(n)
                        .ok_or_else(|| "add overflow".to_string())?,
                ),
                _ => return Err("add expects integers".into()),
            },
            Step::Unless(otherwise) => {
                match pop(&mut values) {
                    ViewValue::Bool(true) => {}
                    ViewValue::Bool(false) => at = *otherwise,
                    _ => return Err("if condition must be a boolean".into()),
                }
                continue;
            }
            Step::Goto(next) => {
                at = *next;
                continue;
            }
        };
        values.push(value);
    }
    Ok(pop(&mut values))
}

fn json_literal(value: &Value) -> Result<ViewValue, String> {
    match value {
        Value::Null => Ok(ViewValue::Null),
        Value::Bool(flag) => Ok(ViewValue::Bool(*flag)),
        Value::Number(number) => {
            let int = number
                .as_i64()
                .ok_or_else(|| format!("non-integer number {number}"))?;
            Ok(ViewValue::Int(int))
        }
        Value::String(text) => Ok(ViewValue::Str(text.clone())),
        _ => Err("value must be null, boolean, integer, or string".into()),
    }
}

fn to_json(value: &ViewValue) -> Value {
    match value {
        ViewValue::Null => Value::Null,
        ViewValue::Bool(flag) => Value::Bool(*flag),
        ViewValue::Int(int) => Value::Number((*int).into()),
        ViewValue::Str(text) => Value::String(text.clone()),
    }
}

fn stringify(value: ViewValue) -> String {
    match value {
        ViewValue::Null => String::new(),
        ViewValue::Bool(true) => "true".into(),
        ViewValue::Bool(false) => "false".into(),
        ViewValue::Int(int) => int.to_string(),
        ViewValue::Str(text) => text,
    }
}

fn allow(obj: &Map<String, Value>, keys: &[&str], what: &str) -> Result<(), String> {
    for key in obj.keys() {
        if !keys.contains(&key.as_str()) {
            return Err(format!("{what} has unknown field `{key}`"));
        }
    }
    Ok(())
}

fn req<'a>(obj: &'a Map<String, Value>, key: &str, what: &str) -> Result<&'a Value, String> {
    obj.get(key)
        .ok_or_else(|| format!("{what} missing `{key}`"))
}

fn req_str<'a>(obj: &'a Map<String, Value>, key: &str, what: &str) -> Result<&'a str, String> {
    req(obj, key, what)?
        .as_str()
        .ok_or_else(|| format!("{what} `{key}` must be a string"))
}

fn req_obj<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
    what: &str,
) -> Result<&'a Map<String, Value>, String> {
    req(obj, key, what)?
        .as_object()
        .ok_or_else(|| format!("{what} `{key}` must be an object"))
}
