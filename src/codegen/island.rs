//! The browser's compiled tier (P-039 phase 2, G-CROSS-1212): a typed step module whose values are numbers, booleans,
//! records and lists of those, compiled to a WebAssembly module of the island contract
//! (`orbital_core_base::ir::step::island`). A shape pass gives every value its machine shape, tracking the run-time
//! int or float tag of each number; the code pass then writes each step function as a wasm function. The island
//! answers what the step engine answers or traps, and the kernel then evaluates the expression itself; what this
//! pass cannot prove exact is refused, never approximated.

use orbital_core_base::ir::expr::OirExpr;
use orbital_core_base::ir::step::island::IslandSpec;
use orbital_core_base::ir::step::lower::{table_mode, RootLayouts};
use orbital_core_base::ir::step::lower_step_typed;
use orbital_core_base::ir::step::StepModule;
use orbital_core_base::schema::{expression_fingerprint, OrbitalSchema, SExpression};
pub use orbital_core_codegen::{compile_island, Island, Refused};

/// The islands of `schema`: each value an effect's `let` binds that iterates and compiles, keyed by its source.
pub fn islands_of(schema: &OrbitalSchema) -> Vec<IslandSpec> {
    let mut out: Vec<IslandSpec> = Vec::new();
    for (_, source, lowered, trace) in crate::phases::validation::effect::step_units(schema) {
        for (_, compiled) in loops_of(schema, &source, &lowered, &trace) {
            if let Ok(spec) = compiled {
                if out.iter().all(|kept| kept.key != spec.key) {
                    out.push(spec);
                }
            }
        }
    }
    out
}

/// One loop under a `[hot]` tick or transition: the guard or effect it is in (`effects[0]`, `guard`), its operator,
/// and why it does not compile to an island (empty when it does).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct HotLoop {
    pub at: String,
    pub operator: String,
    pub compiled: bool,
    pub reason: String,
}

/// Every `[hot]` tick and transition of `schema` by its path (`orbitals[i].traits[j].ticks[k]`,
/// `….stateMachine.transitions[k]`), with each loop under it; a hot line with no loop has an empty list.
pub fn hot_loops_of(schema: &OrbitalSchema) -> std::collections::BTreeMap<String, Vec<HotLoop>> {
    let mut out: std::collections::BTreeMap<String, Vec<HotLoop>> = hot_units(schema)
        .into_iter()
        .map(|unit| (unit, Vec::new()))
        .collect();
    if out.is_empty() {
        return out;
    }
    let units =
        crate::phases::validation::effect::step_units_where(schema, &|unit| out.contains_key(unit));
    for (at, source, lowered, trace) in units {
        let Some((unit, piece)) = at.rsplit_once('.') else {
            continue;
        };
        let Some(loops) = out.get_mut(unit) else {
            continue;
        };
        for (operator, compiled) in loops_of(schema, &source, &lowered, &trace) {
            let reason = compiled
                .err()
                .map(|why| plain(&why).to_string())
                .unwrap_or_default();
            loops.push(HotLoop {
                at: piece.to_string(),
                operator,
                compiled: reason.is_empty(),
                reason,
            });
        }
        let mut loose = Vec::new();
        loose_loops(&source, piece == "guard", &mut loose);
        for operator in loose {
            loops.push(HotLoop {
                at: piece.to_string(),
                operator,
                compiled: false,
                reason: "only a value a `let` binds compiles; bind this loop with `let` and use the name".to_string(),
            });
        }
    }
    out
}

/// Write [`hot_loops_of`] into a serialized resolved program: each `[hot]` transition and tick object gains
/// `hotLoops`, read by the lint input. Resolve output only; the stored program never carries it.
pub fn attach_hot_loops<T: crate::phases::await_render::AwaitRenderTree>(
    schema: &OrbitalSchema,
    tree: &mut T,
) {
    for (unit, loops) in hot_loops_of(schema) {
        let Some(node) = node_at(tree, &unit) else {
            continue;
        };
        node.insert_hot_loops(&loops);
    }
}

/// The object at a unit path of [`hot_loops_of`] in `tree`.
fn node_at<'t, T: crate::phases::await_render::AwaitRenderTree>(
    tree: &'t mut T,
    unit: &str,
) -> Option<&'t mut T> {
    let mut node = tree;
    for step in unit.split('.') {
        node = match step.split_once('[') {
            Some((key, index)) => {
                let index: usize = index.strip_suffix(']')?.parse().ok()?;
                node.child_mut(key)?.elements_mut()?.get_mut(index)?
            }
            None => node.child_mut(step)?,
        };
    }
    Some(node)
}

/// A refusal without the step locations the compiler prefixes it with (`fn0 %3: fn8 block 2 param 0: …`).
fn plain(reason: &str) -> &str {
    let mut rest = reason;
    while let Some((place, tail)) = rest.split_once(": ") {
        if !place.starts_with("fn") || !place[2..].starts_with(|c: char| c.is_ascii_digit()) {
            break;
        }
        rest = tail;
    }
    rest
}

fn hot_units(schema: &OrbitalSchema) -> Vec<String> {
    let mut out = Vec::new();
    for (oi, orbital) in schema.orbitals.iter().enumerate() {
        for (ti, reference) in orbital.traits.iter().enumerate() {
            let orbital_core_base::schema::TraitReference::Inline(def) = reference else {
                continue;
            };
            let base = format!("orbitals[{oi}].traits[{ti}]");
            for (k, transition) in def.state_machine.transitions.iter().enumerate() {
                if transition.hot {
                    out.push(format!("{base}.stateMachine.transitions[{k}]"));
                }
            }
            for (k, tick) in def.ticks.iter().flatten().enumerate() {
                if tick.hot {
                    out.push(format!("{base}.ticks[{k}]"));
                }
            }
        }
    }
    out
}

/// Each value of `source` a `let` binds that iterates, by its operator, compiled to an island or refused with why.
fn loops_of(
    schema: &OrbitalSchema,
    source: &SExpression,
    lowered: &OirExpr,
    trace: &crate::type_infer::StepTrace,
) -> Vec<(String, Result<IslandSpec, Refused>)> {
    let mut values = Vec::new();
    bound_values(source, lowered, &mut values);
    values
        .into_iter()
        .filter(|(_, lowered)| iterates(lowered))
        .map(|(source, lowered)| {
            (
                operator_of(lowered),
                spec_of(schema, source, lowered, trace),
            )
        })
        .collect()
}

fn spec_of(
    schema: &OrbitalSchema,
    source: &SExpression,
    lowered: &OirExpr,
    trace: &crate::type_infer::StepTrace,
) -> Result<IslandSpec, Refused> {
    let module = lower_step_typed(lowered, &RootLayouts::default(), &table_mode, &orbital_core_eval::evaluator::operators::operand_read, trace)
        .map_err(|refusal| orbital_core_eval::evaluator::step_engine::refusal_name(&refusal))?;
    let island = compile_island_of(schema, &module)?;
    let key = expression_fingerprint(source).map_err(|error| format!("no source key: {error}"))?;
    let SExpression::Array(items) = source else {
        return Err("not a call".to_string());
    };
    let Some(SExpression::String(head)) = items.first() else {
        return Err("not a call".to_string());
    };
    Ok(IslandSpec {
        key,
        head: head.to_string(),
        arity: items.len(),
        inputs: island.inputs,
        output: island.output,
        wasm: island.wasm,
        calls: island.calls,
    })
}

fn operator_of(expr: &OirExpr) -> String {
    match expr {
        OirExpr::Call { function, .. } => function.to_string(),
        _ => "loop".to_string(),
    }
}

/// The operators of the loops in `source` that no `let` binds: an effect's own argument, a condition, or the whole
/// of a guard; the kernel answers only a bound value from an island.
fn loose_loops(source: &SExpression, whole: bool, out: &mut Vec<String>) {
    if whole {
        out.extend(loop_operator(source));
        return;
    }
    let SExpression::Array(items) = source else {
        return;
    };
    let head = match items.first() {
        Some(SExpression::String(head)) => head.as_str(),
        _ => "",
    };
    match head {
        "let" => items
            .iter()
            .skip(2)
            .for_each(|body| loose_loops(body, false, out)),
        "do" => items
            .iter()
            .skip(1)
            .for_each(|child| loose_loops(child, false, out)),
        "if" | "when" => {
            if let Some(condition) = items.get(1) {
                loose_loops(condition, true, out);
            }
            items
                .iter()
                .skip(2)
                .for_each(|branch| loose_loops(branch, false, out));
        }
        _ => out.extend(loop_operator(source)),
    }
}

/// The operator of the outermost call in `source` handed a `fn`, if any.
fn loop_operator(source: &SExpression) -> Option<String> {
    match source {
        SExpression::Array(items) => {
            let takes_fn = items.iter().skip(1).any(
                |item| matches!(item, SExpression::Array(inner) if matches!(inner.first(), Some(SExpression::String(h)) if h.as_str() == "fn")),
            );
            match (takes_fn, items.first()) {
                (true, Some(SExpression::String(head))) => Some(head.to_string()),
                _ => items.iter().find_map(loop_operator),
            }
        }
        SExpression::Object(fields) => fields.values().find_map(loop_operator),
        _ => None,
    }
}

fn iterates(expr: &OirExpr) -> bool {
    match expr {
        OirExpr::Lambda { .. } => true,
        OirExpr::Call { args, .. } => args.iter().any(iterates),
        OirExpr::Array { items } => items.iter().any(iterates),
        OirExpr::Object { fields } => fields.values().any(iterates),
        _ => false,
    }
}

/// The values bound by the effect-level `let` forms of `source`, beside their lowered forms; effect-level is what the
/// kernel evaluates one by one (`let`, `do`, `if`, `when`).
fn bound_values<'s, 'l>(
    source: &'s SExpression,
    lowered: &'l OirExpr,
    out: &mut Vec<(&'s SExpression, &'l OirExpr)>,
) {
    let (SExpression::Array(items), OirExpr::Call { function, args }) = (source, lowered) else {
        return;
    };
    if !matches!(items.first(), Some(SExpression::String(head)) if head.as_str() == function.as_str())
        || items.len() != args.len() + 1
    {
        return;
    }
    match function.as_str() {
        "let" => {
            if let (
                Some(SExpression::Array(pairs)),
                Some(OirExpr::Array {
                    items: lowered_pairs,
                }),
            ) = (items.get(1), args.first())
            {
                for (pair, lowered_pair) in pairs.iter().zip(lowered_pairs.iter()) {
                    if let (
                        SExpression::Array(pair),
                        OirExpr::Array {
                            items: lowered_pair,
                        },
                    ) = (pair, lowered_pair)
                    {
                        if let (Some(value), Some(lowered_value)) =
                            (pair.get(1), lowered_pair.get(1))
                        {
                            out.push((value, lowered_value));
                        }
                    }
                }
            }
            for (body, lowered_body) in items[2..].iter().zip(args[1..].iter()) {
                bound_values(body, lowered_body, out);
            }
        }
        "do" | "if" | "when" => {
            for (child, lowered_child) in items[1..].iter().zip(args.iter()) {
                bound_values(child, lowered_child, out);
            }
        }
        _ => {}
    }
}

/// The island of `module` (an expression of `schema`, its values carrying the check's types).
pub fn compile_island_of(schema: &OrbitalSchema, module: &StepModule) -> Result<Island, Refused> {
    compile_island(module, &|name| {
        crate::phases::resolve::declared_struct_type(schema, name)
            .ok()
            .flatten()
    })
}
