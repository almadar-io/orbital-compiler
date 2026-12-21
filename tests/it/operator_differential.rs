//! Each operator the island emitter lowers answers what the walker answers, to the bit and the int-or-float tag, over
//! seeded inputs mixing Int and Number; where the walker fails, the island traps.

use super::island_harness::{run_counted, same, walker_steps, Native, Seed};
use orbital_compiler::island::{compile_island, Island};
use orbital_core_base::ir::step::lower::{table_mode, RootLayouts, StepTypes};
use orbital_core_base::ir::step::lower_step_typed;
use orbital_core_base::ir::expr::OirBindingRoot;
use orbital_core_base::ir::{OirExpr, OirType};
use orbital_core_base::language::registry::{operators, OperatorTypeRef, OperatorTypeRefKind};
use orbital_core_base::schema::SExpression;
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::BindingContextBuilder;
use std::collections::BTreeMap;

/// The kind of value an operator argument takes.
#[derive(Clone)]
enum Arg {
    /// An Int or a Number, tag known only at run time.
    Num,
    /// A Number the island sees as a float: the input plus a float literal.
    Float,
    /// A list of numbers.
    List,
    /// A string.
    Str,
    /// A boolean.
    Bool,
    /// A list of strings.
    StrList,
    /// A list of anything else.
    Items(Box<Arg>),
    /// A value that is null half the time.
    Opt(Box<Arg>),
    /// A closed record, its fields in the order the registry declares them.
    Record(Vec<(String, Arg)>),
}

/// The local reads of an expression typed by name: a number, or a list of numbers.
struct Locals(BTreeMap<String, OirType>);

impl StepTypes for Locals {
    fn of(&self, node: &OirExpr) -> Option<OirType> {
        match node {
            OirExpr::Binding { binding } => match &binding.root {
                OirBindingRoot::Local(name) if binding.path.is_empty() => self.0.get(name.as_str()).cloned(),
                OirBindingRoot::Local(name) => {
                    let mut ty = self.0.get(name.as_str()).cloned()?;
                    for step in binding.path.iter() {
                        let key = format!("{step:?}");
                        let OirType::Struct { fields, .. } = ty else { return None };
                        ty = fields.iter().find(|f| key.contains(&format!("\"{}\"", f.name)))?.field_type.clone();
                    }
                    Some(ty)
                }
                _ => None,
            },
            _ => None,
        }
    }
    fn params(&self, _: &OirExpr) -> Option<Vec<Option<OirType>>> {
        None
    }
}

/// One operator over locals `a0, a1, ...`: its source, the module its island compiles from, and the island.
struct Case {
    source: SExpression,
    island: Result<Island, String>,
    module: orbital_core_base::ir::step::StepModule,
}

/// The IR type of an argument kind, as the JSON the type reads from.
fn type_json(arg: &Arg) -> serde_json::Value {
    match arg {
        Arg::Num | Arg::Float => serde_json::json!({"kind": "number"}),
        Arg::List => serde_json::json!({"kind": "array", "inner": {"kind": "number"}}),
        Arg::Str => serde_json::json!({"kind": "string"}),
        Arg::Bool => serde_json::json!({"kind": "boolean"}),
        Arg::StrList => serde_json::json!({"kind": "array", "inner": {"kind": "string"}}),
        Arg::Items(of) => serde_json::json!({"kind": "array", "inner": type_json(of)}),
        Arg::Opt(inner) => serde_json::json!({"kind": "optional", "inner": type_json(inner)}),
        Arg::Record(fields) => serde_json::json!({
            "kind": "struct",
            "fields": fields.iter().map(|(name, kind)| serde_json::json!({"name": name, "fieldType": type_json(kind)})).collect::<Vec<_>>(),
        }),
    }
}

fn case(operator: &str, args: &[Arg]) -> Case {
    let operands: Vec<serde_json::Value> = args
        .iter()
        .enumerate()
        .map(|(i, arg)| match arg {
            Arg::Float => serde_json::json!(["+", format!("@a{i}"), 0.5]),
            _ => serde_json::json!(format!("@a{i}")),
        })
        .collect();
    let mut call = vec![serde_json::json!(operator)];
    call.extend(operands);
    let source: SExpression = serde_json::from_value(serde_json::Value::Array(call)).expect("an expression");
    case_of(source, args)
}

/// An expression over locals `a0, a1, ...` of the given kinds.
fn case_of(source: SExpression, args: &[Arg]) -> Case {
    let types: BTreeMap<String, OirType> = args
        .iter()
        .enumerate()
        .map(|(i, arg)| (format!("a{i}"), serde_json::from_value(type_json(arg)).expect("a type")))
        .collect();
    let lowered = orbital_compiler::phases::resolve::resolve_sexpr_standalone(&source).expect("lowers");
    let module = lower_step_typed(&lowered, &RootLayouts::default(), &table_mode, &orbital_core_eval::evaluator::operators::operand_read, &Locals(types)).expect("lowers to steps");
    let island = compile_island(&module, &|_| None);
    Case { source, island, module }
}

const WORDS: [&str; 6] = ["", "a", "Héllo", "mixed Case", "مرحبا", "  pad  "];

fn value_for(seed: &mut Seed, arg: &Arg) -> Value {
    match arg {
        Arg::Num | Arg::Float => match seed.below(6) {
            0 => Value::Int(seed.below(40) as i64 - 20),
            1 => Value::Number(0.0),
            2 => Value::Number(-(seed.below(1000) as f64) / 8.0),
            _ => seed.number(100.0),
        },
        Arg::List => Value::array((0..seed.below(6)).map(|_| seed.number(50.0)).collect::<Vec<_>>()),
        Arg::Str => Value::String(WORDS[seed.below(WORDS.len() as u64) as usize].into()),
        Arg::Bool => Value::Bool(seed.below(2) == 1),
        Arg::StrList => Value::array(
            (0..seed.below(6))
                .map(|_| Value::String(WORDS[seed.below(WORDS.len() as u64) as usize].into()))
                .collect::<Vec<_>>(),
        ),
        Arg::Items(of) => Value::array((0..seed.below(4)).map(|_| value_for(seed, of)).collect::<Vec<_>>()),
        Arg::Opt(inner) => match seed.below(2) {
            0 => Value::Null,
            _ => value_for(seed, inner),
        },
        Arg::Record(fields) => {
            let mut map = orbital_core_base::value::value_map_with_capacity(fields.len());
            for (name, kind) in fields {
                map.insert(name.as_str().into(), value_for(seed, kind));
            }
            Value::object(map)
        }
    }
}

/// Walker against island over 20 seeded inputs: both answer the same bits, or both fail.
fn compare_rounds(operator: &str, args: &[Arg], source: &SExpression, island: &Island) -> Result<(), String> {
    let native = Native::of(island).map_err(|why| format!("{operator}: wasmtime refuses the island: {why}"))?;
    let mut seed = Seed(operator.bytes().fold(7u64, |h, b| h.wrapping_mul(31).wrapping_add(b as u64)));
    for round in 0..20 {
        let free: BTreeMap<String, Value> = args
            .iter()
            .enumerate()
            .map(|(i, arg)| (format!("a{i}"), value_for(&mut seed, arg)))
            .collect();
        let mut charged = None;
        let mut ctx = BindingContextBuilder::new();
        for (name, value) in &free {
            ctx = ctx.local(name, value.clone());
        }
        let walked = orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(source, &ctx.build())).map_err(|e| e.to_string());
        let ran = run_counted(island, &free).map(|(value, steps)| {
            charged = Some(steps);
            value
        });
        match (&walked, &ran) {
            (Ok(w), Ok(r)) if same(w, r) => {
                let walked_steps = walker_steps(source, &free);
                if charged != Some(walked_steps) {
                    return Err(format!("{operator} round {round}: walker charges {walked_steps} steps, island {charged:?}"));
                }
            }
            (Ok(w), Ok(r)) => return Err(format!("{operator} round {round} {free:?}: walker {w} island {r}")),
            (Err(_), Err(_)) => {}
            _ => return Err(format!("{operator} round {round} {free:?}: walker {walked:?} island {ran:?}")),
        }
        let natively = native.run(island, &free);
        match (&walked, &natively) {
            (Ok(w), Ok(r)) if same(w, r) => {}
            (Err(_), Err(_)) => {}
            _ => return Err(format!("{operator} round {round} {free:?}: walker {walked:?} wasmtime {natively:?}")),
        }
    }
    Ok(())
}

fn differential(operator: &str, args: &[Arg]) {
    let case = case(operator, args);
    let island = case.island.unwrap_or_else(|why| panic!("{operator} does not compile: {why}"));
    if let Err(why) = compare_rounds(operator, args, &case.source, &island) {
        panic!("{why}");
    }
}

/// The generator kind of a declared type; a type variable takes `var`, and `has_var` records that one was met.
fn arg_kind(ty: &OperatorTypeRef, var: &Arg, has_var: &mut bool) -> Result<Arg, String> {
    match ty {
        OperatorTypeRef::Primitive(name) => match name.as_str() {
            "number" | "int" | "integer" => Ok(Arg::Num),
            "string" => Ok(Arg::Str),
            "boolean" => Ok(Arg::Bool),
            other => Err(format!("param type {other}")),
        },
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Var { .. }) => {
            *has_var = true;
            Ok(var.clone())
        }
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Array { of }) => match arg_kind(of, var, has_var)? {
            Arg::Num => Ok(Arg::List),
            Arg::Str => Ok(Arg::StrList),
            other => Ok(Arg::Items(Box::new(other))),
        },
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Union { of }) => {
            let present: Vec<&OperatorTypeRef> = of
                .iter()
                .filter(|t| !matches!(t, OperatorTypeRef::Primitive(n) if n == "null"))
                .collect();
            let nullable = present.len() < of.len();
            match present.as_slice() {
                [only] if nullable => Ok(Arg::Opt(Box::new(arg_kind(only, var, has_var)?))),
                [only] => arg_kind(only, var, has_var),
                _ => Err(format!("union of {} types: the ABI has no tagged union form", present.len())),
            }
        }
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, open, optional }) => {
            if *open == Some(true) || !optional.is_empty() || fields.is_empty() {
                return Err("an open record, or one with optional fields".to_string());
            }
            let fields = fields
                .iter()
                .map(|(name, ty)| Ok((name.clone(), arg_kind(ty, var, has_var)?)))
                .collect::<Result<Vec<_>, String>>()?;
            Ok(Arg::Record(fields))
        }
        other => Err(format!("param type {}", other.kind_name())),
    }
}

fn params_of(op: &orbital_core_base::language::registry::EmbeddedOperator) -> String {
    op.params
        .iter()
        .map(|p| match &p.ty {
            OperatorTypeRef::Primitive(name) => format!("{}: {name}", p.name),
            other => format!("{}: {}", p.name, other.kind_name()),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The argument kinds for `min_arity` operands; operands past the declared params repeat a trailing rest parameter.
fn arg_kinds(op: &orbital_core_base::language::registry::EmbeddedOperator, var: &Arg) -> Result<(Vec<Arg>, bool), String> {
    let required = op.min_arity as usize;
    let mut has_var = false;
    let mut kinds = Vec::new();
    for i in 0..required {
        let param = match op.params.get(i) {
            Some(p) => p,
            None => match op.params.last() {
                Some(rest) if matches!(&rest.ty, OperatorTypeRef::Tagged(OperatorTypeRefKind::Var { each: true, .. })) => rest,
                _ => return Err("fewer declared params than required arity".to_string()),
            },
        };
        kinds.push(arg_kind(&param.ty, var, &mut has_var)?);
    }
    Ok((kinds, has_var))
}

#[test]
fn every_operator_that_compiles_answers_what_the_walker_answers() {
    let mut names: Vec<&String> = operators().keys().collect();
    names.sort();
    let (mut matched, mut refused, mut skipped) = (0usize, 0usize, 0usize);
    let mut mismatches: Vec<String> = Vec::new();
    for name in names {
        let op = &operators()[name];
        if !op.pure || op.has_side_effects || op.reads_locale || op.draws_entropy {
            skipped += 1;
            continue;
        }
        let (first, has_var) = match arg_kinds(op, &Arg::Num) {
            Ok(found) => found,
            Err(why) => {
                println!("skipped {name}({}): {why}", params_of(op));
                skipped += 1;
                continue;
            }
        };
        let mut runs = vec![first];
        if has_var {
            match arg_kinds(op, &Arg::Str) {
                Ok((second, _)) => runs.push(second),
                Err(why) => {
                    println!("skipped {name}({}): {why}", params_of(op));
                    skipped += 1;
                    continue;
                }
            }
        }
        let (mut all_matched, mut any_refused) = (true, false);
        for args in &runs {
            let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case(name, args)));
            let case = match built {
                Ok(case) => case,
                Err(_) => {
                    println!("refused {name}({}): does not lower", params_of(op));
                    any_refused = true;
                    continue;
                }
            };
            match &case.island {
                Err(why) => {
                    println!("refused {name}({}): {why}", params_of(op));
                    any_refused = true;
                }
                Ok(island) => {
                    let compared = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        compare_rounds(name, args, &case.source, island)
                    }));
                    match compared {
                        Ok(Ok(())) => {}
                        Ok(Err(why)) => {
                            all_matched = false;
                            mismatches.push(why);
                        }
                        Err(_) => {
                            all_matched = false;
                            mismatches.push(format!("{name}: panicked while comparing"));
                        }
                    }
                }
            }
        }
        if any_refused {
            refused += 1;
        } else if all_matched {
            matched += 1;
        }
    }
    println!("compiled+matched {matched}, refused {refused}, skipped {skipped}");
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    assert!(matched >= 97, "only {matched} operators compiled and matched");
}

#[test]
fn arithmetic_answers_what_the_walker_answers() {
    for operator in ["+", "*", "-"] {
        differential(operator, &[Arg::Num, Arg::Num]);
        differential(operator, &[Arg::Num, Arg::Float]);
    }
    for operator in ["+", "*"] {
        differential(operator, &[Arg::Num, Arg::Float, Arg::Num]);
    }
    differential("/", &[Arg::Num, Arg::Num]);
}

#[test]
fn tagged_arithmetic_chains_inline_and_answer_what_the_walker_answers() {
    let max = i64::MAX;
    let min = i64::MIN;
    let cases: Vec<(serde_json::Value, Vec<Arg>)> = vec![
        (serde_json::json!(["+", "@a0", "@a1", "@a2", "@a3"]), vec![Arg::Num, Arg::Num, Arg::Num, Arg::Num]),
        (serde_json::json!(["*", "@a0", "@a1", "@a2"]), vec![Arg::Num, Arg::Num, Arg::Num]),
        (serde_json::json!(["-", ["-", "@a0", "@a1"], "@a2"]), vec![Arg::Num, Arg::Num, Arg::Num]),
        (serde_json::json!(["+", ["+", "@a0", 0.5], "@a1", ["+", "@a2", 0.5]]), vec![Arg::Num, Arg::Num, Arg::Num]),
        (serde_json::json!(["*", "@a0", ["+", "@a1", 0.5], "@a2"]), vec![Arg::Num, Arg::Num, Arg::Num]),
        (serde_json::json!(["-", ["-", ["+", "@a0", 0.5], ["+", "@a1", 0.5]], "@a2"]), vec![Arg::Num, Arg::Num, Arg::Num]),
        (serde_json::json!(["+", max, "@a0"]), vec![Arg::Num]),
        (serde_json::json!(["+", "@a0", max, 1]), vec![Arg::Num]),
        (serde_json::json!(["+", min, "@a0", "@a0"]), vec![Arg::Num]),
        (serde_json::json!(["-", min, "@a0"]), vec![Arg::Num]),
        (serde_json::json!(["-", ["-", max, "@a0"], "@a0"]), vec![Arg::Num]),
        (serde_json::json!(["*", max, "@a0"]), vec![Arg::Num]),
        (serde_json::json!(["*", min, "@a0"]), vec![Arg::Num]),
        (serde_json::json!(["*", "@a0", "@a0", 4611686018427387904i64]), vec![Arg::Num]),
        (serde_json::json!(["array/map", "@a0", ["fn", ["x", "i"], ["*", ["+", "@x", "@i"], ["default", ["array/nth", "@a0", "@i"], 1]]]]), vec![Arg::List]),
        (serde_json::json!(["array/map", "@a0", ["fn", ["x", "i"], ["default", ["array/nth", "@a0", "@i"], 0]]]), vec![Arg::List]),
        (serde_json::json!(["array/nth", "@a0", "@a1"]), vec![Arg::List, Arg::Num]),
    ];
    let mut wrong = Vec::new();
    for (k, (source, args)) in cases.into_iter().enumerate() {
        let source: SExpression = serde_json::from_value(source).expect("an expression");
        let case = case_of(source, &args);
        let island = case.island.unwrap_or_else(|why| panic!("case {k} does not compile: {why}"));
        if let Err(why) = compare_rounds(&format!("chain {k}"), &args, &case.source, &island) {
            wrong.push(why);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_range_charges_the_walkers_steps_including_over_budget() {
    let source: SExpression = serde_json::from_value(serde_json::json!(["array/range", ["+", "@a0", 0.5], ["+", "@a1", 0.5]])).expect("an expression");
    let args = [Arg::Num, Arg::Num];
    let case = case_of(source.clone(), &args);
    let island = case.island.expect("compiles");
    compare_rounds("range", &args, &source, &island).expect("answers what the walker answers");
    let native = Native::of(&island).expect("wasmtime takes the island");
    for (from, to) in [(0.0, 10.0), (-3.5, 4.0), (5.0, 2.0), (0.0, 0.0)] {
        let free: BTreeMap<String, Value> = [("a0".to_string(), Value::Number(from)), ("a1".to_string(), Value::Number(to))].into();
        let needs = walker_steps(&source, &free);
        for left in [0, needs.saturating_sub(1), needs, needs + 5] {
            let mut ctx = BindingContextBuilder::new();
            for (name, value) in &free {
                ctx = ctx.local(name, value.clone());
            }
            let mut ctx = ctx.build();
            let meter = orbital_core_eval::evaluator::steps::StepMeter::new();
            ctx.set_step_meter(std::sync::Arc::clone(&meter));
            let unit = meter.enter(left, "Island", "TEST");
            let walked = orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&source, &ctx));
            let walker_used = unit.used();
            let exceeded = unit.exceeded();
            drop(unit);
            let ran = native.run_within(&island, &free, left);
            match (walked.is_ok(), ran) {
                (true, Some(used)) => assert_eq!(used, walker_used, "range {from}..{to} with {left} steps"),
                (false, None) => assert!(exceeded, "range {from}..{to} with {left} steps fails on its budget"),
                (w, r) => panic!("range {from}..{to} with {left} steps: walker ok {w}, island {r:?}"),
            }
        }
    }
}

#[test]
fn comparisons_answer_what_the_walker_answers() {
    for operator in [">=", ">", "<=", "<"] {
        differential(operator, &[Arg::Num, Arg::Num]);
    }
}

#[test]
fn math_answers_what_the_walker_answers() {
    differential("math/max", &[Arg::Float, Arg::Float]);
    differential("math/min", &[Arg::Float, Arg::Float, Arg::Float]);
    differential("math/sqrt", &[Arg::Num]);
    differential("math/pow", &[Arg::Num, Arg::Num]);
    differential("math/clamp", &[Arg::Num, Arg::Num, Arg::Num]);
}

#[test]
fn lists_answer_what_the_walker_answers() {
    differential("array/nth", &[Arg::List, Arg::Num]);
    differential("array/range", &[Arg::Num, Arg::Float]);
}

#[test]
fn operators_called_through_the_kernel_answer_what_the_walker_answers() {
    for operator in ["math/abs", "math/floor", "math/ceil", "math/round", "math/sign", "math/sin", "math/cos"] {
        differential(operator, &[Arg::Num]);
    }
    for operator in ["math/mod", "math/atan2", "math/hypot"] {
        differential(operator, &[Arg::Num, Arg::Num]);
    }
}

#[test]
fn generic_list_operators_called_through_the_kernel_answer_what_the_walker_answers() {
    for operator in ["array/len", "array/first", "array/last", "array/reverse"] {
        differential(operator, &[Arg::List]);
    }
}

/// One input of a lowered operator, run through the walker, wasmi and wasmtime; `may_trap` admits an island that
/// traps where the walker answers (a signed-zero tie the walker leaves to the platform), which falls back to it.
fn compare_input(
    operator: &str,
    source: &SExpression,
    island: &Island,
    native: &Native,
    free: &BTreeMap<String, Value>,
    may_trap: bool,
) -> Result<(), String> {
    let mut ctx = BindingContextBuilder::new();
    for (name, value) in free {
        ctx = ctx.local(name, value.clone());
    }
    let walked = orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(source, &ctx.build())).map_err(|e| e.to_string());
    let ran = run_counted(island, free);
    let natively = native.run(island, free);
    match (&walked, &ran) {
        (Ok(w), Ok((r, steps))) if same(w, r) => {
            let walked_steps = walker_steps(source, free);
            if *steps != walked_steps {
                return Err(format!("{operator} {free:?}: walker charges {walked_steps} steps, island {steps}"));
            }
        }
        (Err(_), Err(_)) => {}
        (Ok(_), Err(_)) if may_trap => return Ok(()),
        _ => return Err(format!("{operator} {free:?}: walker {walked:?} island {ran:?}")),
    }
    match (&walked, &natively) {
        (Ok(w), Ok(r)) if same(w, r) => Ok(()),
        (Err(_), Err(_)) => Ok(()),
        _ => Err(format!("{operator} {free:?}: walker {walked:?} wasmtime {natively:?}")),
    }
}

#[test]
fn numeric_list_folds_lower_in_place_and_answer_what_the_walker_answers() {
    let num = Value::Number;
    let int = Value::Int;
    let inputs: Vec<(&str, Vec<Value>, bool)> = vec![
        ("floats", vec![num(1.5), num(-2.25), num(3.0)], false),
        ("ints", vec![int(3), int(-7), int(12)], false),
        ("mixed", vec![int(3), num(2.5), int(-1)], false),
        ("empty", vec![], false),
        ("one int", vec![int(9)], false),
        ("nan in the middle", vec![num(1.0), num(f64::NAN), num(3.0)], false),
        ("only nan", vec![num(f64::NAN)], false),
        ("nan with an int", vec![int(2), num(f64::NAN)], false),
        ("float ties", vec![num(2.0), num(2.0), num(1.0)], false),
        ("int ties", vec![int(4), int(4), int(1)], false),
        ("int and equal float", vec![int(2), num(2.0)], false),
        ("negative zero alone", vec![num(-0.0)], false),
        ("negative zero then zero", vec![num(-0.0), num(0.0)], true),
        ("zero then negative zero", vec![num(0.0), num(-0.0)], true),
        ("int zero and negative zero", vec![int(0), num(-0.0)], true),
        ("int sum overflow", vec![int(i64::MAX), int(1)], false),
        ("int sum underflow", vec![int(i64::MIN), int(-1)], false),
        ("int extremes", vec![int(i64::MAX), int(i64::MIN)], false),
        ("big int with a float", vec![int(i64::MAX), num(1.0)], false),
    ];
    for operator in ["array/min", "array/max", "array/sum", "array/avg"] {
        let case = case(operator, &[Arg::List]);
        let island = case.island.unwrap_or_else(|why| panic!("{operator} does not compile: {why}"));
        assert!(island.calls.is_empty(), "{operator} still calls the kernel: {:?}", island.calls);
        let native = Native::of(&island).unwrap_or_else(|why| panic!("{operator}: wasmtime refuses the island: {why}"));
        for (label, items, may_trap) in &inputs {
            let free = BTreeMap::from([("a0".to_string(), Value::array(items.clone()))]);
            if let Err(why) = compare_input(operator, &case.source, &island, &native, &free, *may_trap) {
                panic!("{label}: {why}");
            }
        }
        if let Err(why) = compare_rounds(operator, &[Arg::List], &case.source, &island) {
            panic!("{why}");
        }
    }
}

#[test]
fn string_operators_called_through_the_kernel_answer_what_the_walker_answers() {
    for operator in ["str/len", "str/upper", "str/lower", "str/trim"] {
        differential(operator, &[Arg::Str]);
    }
}

enum Compound {
    Refused(String),
    Differs(String),
}

fn compound(source: serde_json::Value, types: &[(&str, OirType)]) -> Result<(), Compound> {
    let source: SExpression = serde_json::from_value(source).expect("an expression");
    let lowered = orbital_compiler::phases::resolve::resolve_sexpr_standalone(&source).expect("lowers");
    let types: BTreeMap<String, OirType> = types.iter().map(|(n, t)| (n.to_string(), t.clone())).collect();
    let module = lower_step_typed(&lowered, &RootLayouts::default(), &table_mode, &orbital_core_eval::evaluator::operators::operand_read, &Locals(types)).map_err(|e| Compound::Refused(format!("{e:?}")))?;
    let island = compile_island(&module, &|_| None).map_err(|e| Compound::Refused(format!("{e:?}")))?;
    let mut free = BTreeMap::new();
    free.insert("xs".to_string(), Value::array(vec![Value::Number(1.5), Value::Number(2.0), Value::Number(3.25), Value::Number(4.0)]));
    free.insert("n".to_string(), Value::Number(3.0));
    free.insert("b".to_string(), Value::Bool(true));
    let mut fields = orbital_core_base::value::value_map_with_capacity(3);
    fields.insert("x".into(), Value::Number(1.5));
    fields.insert("y".into(), Value::Number(2.0));
    fields.insert("on".into(), Value::Bool(false));
    let point = Value::object(fields);
    free.insert("p".to_string(), point.clone());
    free.insert("ps".to_string(), Value::array(vec![point]));
    let walked = walker_steps(&source, &free);
    let (_, charged) = run_counted(&island, &free).map_err(Compound::Differs)?;
    if walked == charged { Ok(()) } else { Err(Compound::Differs(format!("walker {walked} island {charged}"))) }
}

#[test]
fn compound_forms_charge_the_walkers_steps() {
    let list = OirType::Array { inner: Box::new(OirType::Number) };
    let cases = [
        ("let", serde_json::json!(["let", [["a", ["+", "@n", 1]]], ["*", "@a", 2]])),
        ("if", serde_json::json!(["if", [">", "@n", 1], ["+", "@n", 1], 0])),
        ("and", serde_json::json!(["and", [">", "@n", 1], ["<", "@n", 9]])),
        ("map", serde_json::json!(["array/map", "@xs", ["fn", ["x"], ["*", "@x", 2]]])),
        ("map-index", serde_json::json!(["array/map", "@xs", ["fn", ["x", "i"], ["+", "@x", "@i"]]])),
        ("filter", serde_json::json!(["array/filter", "@xs", ["fn", ["x"], [">", "@x", 2]]])),
        ("reduce", serde_json::json!(["array/reduce", "@xs", ["fn", ["acc", "x"], ["+", "@acc", "@x"]], 0])),
        ("nth", serde_json::json!(["array/nth", "@xs", 1])),
        ("len", serde_json::json!(["array/len", "@xs"])),
        ("range-map", serde_json::json!(["array/map", ["array/range", 0, "@n"], ["fn", ["k"], ["*", "@k", "@k"]]])),
        ("let-in-fn", serde_json::json!(["array/map", "@xs", ["fn", ["x"], ["let", [["y", ["*", "@x", 2]]], ["+", "@y", 1]]]])),
        ("list-literal", serde_json::json!(["array/sum", ["@n", 2, 3]])),
        ("math", serde_json::json!(["math/sqrt", ["+", ["*", "@n", "@n"], 1]])),
        ("default", serde_json::json!(["default", ["/", "@n", 0], 7])),
        ("default-nth", serde_json::json!(["default", ["array/nth", "@xs", 9], 7])),
        ("object", serde_json::json!(["object/get", {"x": "@n", "y": 2}, "x"])),
        ("object-get-call", serde_json::json!(["object/get", ["default", ["array/nth", "@xs", 0], 1], "x"])),
        ("fn-bare-param", serde_json::json!(["array/map", "@xs", ["fn", "x", ["*", "@x", 2]]])),
        ("pmap", serde_json::json!(["array/pmap", "@xs", ["fn", "x", ["*", "@x", 2]]])),
        ("preduce", serde_json::json!(["array/preduce", "@xs", 0, ["fn", ["a", "b"], ["+", "@a", "@b"]]])),
        ("max", serde_json::json!(["math/max", ["*", "@n", 2], 1e-06])),
        ("let-two", serde_json::json!(["let", [["a", ["+", "@n", 1]], ["b", 2]], ["*", "@a", "@b"]])),
        ("default-hit-binding", serde_json::json!(["default", ["array/nth", "@xs", 1], "@n"])),
        ("default-miss-binding", serde_json::json!(["default", ["array/nth", "@xs", 9], "@n"])),
        ("if-binding-branches", serde_json::json!(["if", [">", "@n", 1], "@n", "@xs"])),
        ("if-binding-cond", serde_json::json!(["if", "@b", 1, 2])),
        ("and-binding", serde_json::json!(["and", "@b", [">", "@n", 1]])),
        ("and-false", serde_json::json!(["and", [">", "@n", 9], [">", "@n", 1]])),
        ("let-binding-value", serde_json::json!(["let", [["a", "@n"]], ["+", "@a", 1]])),
        ("let-body-binding", serde_json::json!(["let", [["a", ["+", "@n", 1]]], "@a"])),
        ("fn-body-binding", serde_json::json!(["array/map", "@xs", ["fn", "x", "@x"]])),
        ("preduce-mapped", serde_json::json!(["array/preduce", ["array/map", "@xs", ["fn", "x", ["*", "@x", 2]]], 0, ["fn", ["a", "b"], ["+", "@a", "@b"]]])),
        ("preduce-empty", serde_json::json!(["array/preduce", ["array/take", "@xs", 0], 0, ["fn", ["a", "b"], ["+", "@a", "@b"]]])),
        ("path-num", serde_json::json!(["+", "@p.x", 1])),
        ("path-bool-cond", serde_json::json!(["if", "@p.on", 1, 2])),
        ("path-in-object", serde_json::json!(["object/get", {"x": "@p.x", "y": "@p.y"}, "y"])),
        ("record-binding-op", serde_json::json!(["vec/length", "@p"])),
        ("record-sub", serde_json::json!(["vec/sub", "@p", "@p"])),
        ("nth-record", serde_json::json!(["default", ["array/nth", "@ps", 0], "@p"])),
        ("nth-record-field", serde_json::json!(["let", [["q", ["default", ["array/nth", "@ps", 0], "@p"]]], ["+", "@q.x", "@q.y"]])),
        ("object-get-binding", serde_json::json!(["object/get", "@p", "x"])),
        ("if-path-object", serde_json::json!(["if", "@p.on", {"x": "@p.x", "y": "@p.y", "vx": 0, "vy": 0}, "@p"])),
        ("pmap-range", serde_json::json!(["array/pmap", ["array/range", 0, "@n"], ["fn", "i", ["*", "@i", 2]]])),
        ("reduce-range-pmap", serde_json::json!(["array/reduce", ["array/range", 0, "@n"], ["fn", ["acc", "t"], ["+", "@acc", ["array/sum", ["array/pmap", ["array/range", 0, "@n"], ["fn", "i", ["*", "@i", "@t"]]]]]], 0])),
        ("reduce-range-init-binding", serde_json::json!(["array/reduce", ["array/range", 0, "@n"], "@xs", ["fn", ["S", "t"], ["array/map", "@S", ["fn", "x", ["+", "@x", "@t"]]]]])),
        ("pmap-let-nth", serde_json::json!(["array/pmap", ["array/range", 0, "@n"], ["fn", "i", ["let", [["r", ["default", ["array/nth", "@ps", "@i"], "@p"]], ["s", ["default", ["array/nth", "@xs", "@i"], 0]]], ["+", "@r.x", "@s"]]]])),
        ("as", serde_json::json!(["object/get", ["as", {"x": "@n", "y": 1}, "P2"], "x"])),
        ("as-default", serde_json::json!(["object/get", ["default", ["as", {"x": "@n", "y": 1}, "P2"], "@p"], "x"])),
        ("typed-let", serde_json::json!(["let", [["a", ["+", "@n", 1], "{\"version\":1,\"type\":{\"kind\":\"number\"}}"]], ["*", "@a", 2]])),
        ("if-object", serde_json::json!(["if", [">", "@n", 1], {"x": "@n", "y": 0}, {"x": 0, "y": "@n"}])),
    ];
    let mut wrong = Vec::new();
    let mut refused = Vec::new();
    for (name, source) in cases {
        let point: OirType = serde_json::from_value(serde_json::json!({"kind": "struct", "fields": [
            {"name": "x", "fieldType": {"kind": "number"}},
            {"name": "y", "fieldType": {"kind": "number"}},
            {"name": "on", "fieldType": {"kind": "boolean"}}
        ]})).expect("a record type");
        let points = OirType::Array { inner: Box::new(point.clone()) };
        let types = [("xs", list.clone()), ("n", OirType::Number), ("b", OirType::Boolean), ("p", point), ("ps", points)];
        match compound(source, &types) {
            Ok(()) => {}
            Err(Compound::Refused(why)) => refused.push(format!("{name}: {why}")),
            Err(Compound::Differs(why)) => wrong.push(format!("{name}: {why}")),
        }
    }
    println!("not compiled: {refused:#?}");
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_let_bound_map_whose_callback_branches_compiles_to_a_valid_module_and_answers_what_the_walker_answers() {
    let branching = serde_json::json!(["fn", "c", ["let", [["s", ["default", ["/", "@c", 255], 0]]],
        ["if", ["<=", "@s", 0.04045], ["default", ["/", "@s", 12.92], 0], ["math/pow", ["default", ["/", ["+", "@s", 0.055], 1.055], 0], 2.4]]]]);
    let cases = [
        ("plain-callback", serde_json::json!(["let", [["q", ["array/map", ["array/range", 0, 4], ["fn", "c", ["*", "@c", 2]]]]], ["default", ["array/nth", "@q", 3], 0]])),
        ("small-branching-callback", serde_json::json!(["let", [["q", ["array/map", ["array/range", 0, 4], ["fn", "c", ["let", [["s", "@c"]], ["if", ["<=", "@s", 1], "@s", 2]]]]]], ["default", ["array/nth", "@q", 3], 0]])),
        ("optional-branch-callback", serde_json::json!(["let", [["q", ["array/map", ["array/range", 0, 4], ["fn", "c", ["if", ["<=", "@c", 1], "@c", ["math/pow", "@c", 2]]]]]], ["default", ["array/nth", "@q", 3], 0]])),
        ("lab-linearization", serde_json::json!(["let", [["lin", ["array/map", ["array/range", 0, 256], branching]]], ["default", ["array/nth", "@lin", 3], 0]])),
    ];
    let mut wrong = Vec::new();
    for (name, expr) in cases {
        let source: SExpression = serde_json::from_value(expr).expect("an expression");
        let lowered = orbital_compiler::phases::resolve::resolve_sexpr_standalone(&source).expect("lowers");
        let module = lower_step_typed(&lowered, &RootLayouts::default(), &table_mode, &orbital_core_eval::evaluator::operators::operand_read, &Locals(BTreeMap::new())).expect("lowers to steps");
        let island = compile_island(&module, &|_| None).expect("compiles");
        if let Err(why) = compare_rounds(name, &[], &source, &island) {
            wrong.push(why);
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

fn bench_series(n: usize, mul: usize, modulus: usize, div: f64) -> Vec<f64> {
    (0..n).map(|i| ((i * mul) % modulus) as f64 / div).collect()
}

fn bench_channel(n: usize, mul: usize) -> Vec<i64> {
    (0..n).map(|i| ((i * mul) % 256) as i64).collect()
}

fn bench_palette_assign(np: usize, m: usize) -> (serde_json::Value, Vec<(&'static str, serde_json::Value)>) {
    use serde_json::json;
    let inputs = vec![
        ("pl", json!(bench_series(np, 37, 101, 3.0))),
        ("pa", json!(bench_series(np, 53, 97, 3.0))),
        ("pb", json!(bench_series(np, 71, 89, 3.0))),
        ("cl", json!(bench_series(m, 13, 29, 2.0))),
        ("ca", json!(bench_series(m, 17, 31, 2.0))),
        ("cc", json!(bench_series(m, 19, 37, 2.0))),
        ("np", json!(np)),
        ("m", json!(m)),
    ];
    let diff = |a: &str, b: &str, v: &str| json!([v, ["-", ["default", ["array/nth", a, "@p"], 0], ["default", ["array/nth", b, "@c"], 0]]]);
    let (dl, da, db) = (diff("@pl", "@cl", "dl"), diff("@pa", "@ca", "da"), diff("@pb", "@cc", "db"));
    let square = |v: &str| json!(["*", v, v]);
    let dist = json!(["let", [dl, da, db], ["+", square("@dl"), square("@da"), square("@db")]]);
    let inner = json!(["default", ["array/min", ["array/map", ["array/range", 0, "@m"], ["fn", "c", dist]]], 0]);
    (json!(["array/pmap", ["array/range", 0, "@np"], ["fn", "p", inner]]), inputs)
}

fn bench_lab_pixels(n: usize) -> (serde_json::Value, Vec<(&'static str, serde_json::Value)>) {
    use serde_json::json;
    let inputs = vec![
        ("cr", json!(bench_channel(n, 7))),
        ("cg", json!(bench_channel(n, 11))),
        ("cb", json!(bench_channel(n, 13))),
        ("pts", json!((0..n).collect::<Vec<_>>())),
    ];
    let lin_fn = json!(["fn", "c", ["let", [["s", ["default", ["/", "@c", 255], 0]]],
        ["if", ["<=", "@s", 0.04045], ["default", ["/", "@s", 12.92], 0], ["math/pow", ["default", ["/", ["+", "@s", 0.055], 1.055], 0], 2.4]]]]);
    let lin = json!(["array/map", ["array/range", 0, 256], lin_fn]);
    let chan = |name: &str, var: &str| json!([var, ["default", ["array/nth", "@lin", ["default", ["array/nth", name, "@i"], 0]], 0]]);
    let (r, g, b) = (chan("@cr", "R"), chan("@cg", "G"), chan("@cb", "B"));
    let y = json!(["y", ["+", ["*", "@R", 0.2126], ["*", "@G", 0.7152], ["*", "@B", 0.0722]]]);
    let l = json!(["-", ["*", 116, ["if", [">", "@y", 0.008856], ["math/pow", "@y", 0.3333333333333333], ["+", ["*", 7.787, "@y"], ["default", ["/", 16, 116], 0]]]], 16]);
    let body = json!(["let", [r, g, b], ["let", [y], l]]);
    (json!(["let", [["lin", lin]], ["array/pmap", "@pts", ["fn", "i", body]]]), inputs)
}

fn bench_checksum(value: &Value) -> f64 {
    let Value::Array(items) = value else { return f64::NAN };
    items
        .view()
        .iter()
        .map(|v| match v.as_ref() {
            Value::Number(x) => *x,
            Value::Int(i) => *i as f64,
            _ => f64::NAN,
        })
        .sum()
}

fn bench_compiled(name: &str, expr: serde_json::Value, inputs: Vec<(&'static str, serde_json::Value)>) {
    use orbital_core_base::json_value::from_json_value;
    let free: BTreeMap<String, Value> = inputs.iter().map(|(k, v)| (k.to_string(), from_json_value(v).expect("a value"))).collect();
    let types: BTreeMap<String, OirType> = inputs
        .iter()
        .map(|(k, v)| {
            let ty = match v {
                serde_json::Value::Array(_) => OirType::Array { inner: Box::new(OirType::Number) },
                _ => OirType::Number,
            };
            (k.to_string(), ty)
        })
        .collect();
    let source: SExpression = from_json_value(&expr).expect("an expression");
    let built = (|| -> Result<(Island, Native), String> {
        let lowered = orbital_compiler::phases::resolve::resolve_sexpr_standalone(&source).map_err(|e| format!("{e:?}"))?;
        let module = lower_step_typed(&lowered, &RootLayouts::default(), &table_mode, &orbital_core_eval::evaluator::operators::operand_read, &Locals(types)).map_err(|e| format!("{e:?}"))?;
        let island = compile_island(&module, &|_| None)?;
        let native = Native::of(&island)?;
        Ok((island, native))
    })();
    let mut ctx = BindingContextBuilder::new();
    for (k, v) in &free {
        ctx = ctx.local(k, v.clone());
    }
    let ctx = ctx.build();
    let start = std::time::Instant::now();
    let walked = orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&source, &ctx)).expect("walks");
    eprintln!("WALKER {name} {} ms checksum={}", start.elapsed().as_millis(), bench_checksum(&walked));
    let (island, native) = match built {
        Ok(pair) => pair,
        Err(why) => {
            eprintln!("REFUSED {name}: {why}");
            return;
        }
    };
    let calls: Vec<String> = island.calls.iter().map(|c| format!("{}({:?})", orbital_core_base::language::registry::operators().iter().find(|(_, o)| o.op_id == c.op_id).map(|(n, _)| n.as_str()).unwrap_or("?"), c.args)).collect();
    eprintln!("CALLS {name}: {}", calls.join(", "));
    if let Err(why) = native.run(&island, &free) {
        eprintln!("REFUSED {name}: warm-up run: {why}");
        return;
    }
    let mut times = Vec::new();
    let mut sum = 0.0;
    for _ in 0..5 {
        let start = std::time::Instant::now();
        let answer = native.run(&island, &free).expect("runs");
        sum = bench_checksum(&answer);
        times.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(|a, b| a.total_cmp(b));
    eprintln!("COMPILED {name} {:.2} ms checksum={sum}", times[2]);
}

#[test]
#[ignore = "tool: times the palette loops compiled (P-086 E6)"]
fn e6_bench_palette_loops_compiled() {
    let (expr, inputs) = bench_palette_assign(20000, 8);
    bench_compiled("palette_assign", expr, inputs);
    let (expr, inputs) = bench_lab_pixels(20000);
    bench_compiled("lab_pixels", expr, inputs);
}


struct BenchBuilt {
    source: SExpression,
    free: BTreeMap<String, Value>,
    island: Island,
    spec: orbital_core_base::ir::step::island::IslandSpec,
}

fn bench_build(expr: &serde_json::Value, inputs: &[(&'static str, serde_json::Value)]) -> BenchBuilt {
    use orbital_core_base::json_value::from_json_value;
    let free: BTreeMap<String, Value> = inputs.iter().map(|(k, v)| (k.to_string(), from_json_value(v).expect("a value"))).collect();
    let types: BTreeMap<String, OirType> = inputs
        .iter()
        .map(|(k, v)| {
            let ty = match v {
                serde_json::Value::Array(_) => OirType::Array { inner: Box::new(OirType::Number) },
                _ => OirType::Number,
            };
            (k.to_string(), ty)
        })
        .collect();
    let source: SExpression = from_json_value(expr).expect("an expression");
    let lowered = orbital_compiler::phases::resolve::resolve_sexpr_standalone(&source).expect("resolves");
    let module = lower_step_typed(&lowered, &RootLayouts::default(), &table_mode, &orbital_core_eval::evaluator::operators::operand_read, &Locals(types)).expect("lowers");
    let island = compile_island(&module, &|_| None).expect("compiles");
    let spec = orbital_core_base::ir::step::island::IslandSpec {
        table: orbital_core_base::language::registry::operator_table_identity().unwrap_or_default().to_string(),
        key: "island".to_string(),
        head: String::new(),
        arity: 0,
        inputs: island.inputs.clone(),
        output: island.output.clone(),
        wasm: island.wasm.clone(),
        calls: island.calls.clone(),
    };
    BenchBuilt { source, free, island, spec }
}

fn bench_scalar(value: &Value) -> f64 {
    match value {
        Value::Number(x) => *x,
        Value::Int(i) => *i as f64,
        Value::Bool(b) => f64::from(u8::from(*b)),
        _ => f64::NAN,
    }
}

/// The walker's nanoseconds per step over a small palette loop, the unit the crossing overhead is divided by.
fn bench_walker_ns_per_step() -> f64 {
    let (expr, inputs) = bench_palette_assign(200, 8);
    let built = bench_build(&expr, &inputs);
    let steps = super::island_harness::walker_steps(&built.source, &built.free);
    let mut ctx = BindingContextBuilder::new();
    for (k, v) in &built.free {
        ctx = ctx.local(k, v.clone());
    }
    let ctx = ctx.build();
    let start = std::time::Instant::now();
    for _ in 0..5 {
        orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&built.source, &ctx)).expect("walks");
    }
    start.elapsed().as_nanos() as f64 / (5.0 * steps as f64)
}

#[test]
#[ignore = "tool: times a trivial island per call, walked vs compiled, for TIER_BREAK_EVEN (P-086 E6 release measure)"]
fn e6_bench_small_island_per_call() {
    use orbital_core_eval::evaluator::islands::IslandRunner;
    use serde_json::json;
    const CALLS: u32 = 100_000;
    let shapes = [
        ("plus", json!(["+", "@a", 1])),
        ("guard", json!(["and", [">", "@a", 0], ["<", "@a", 100]])),
        ("arith5", json!(["+", ["*", "@a", 2], ["-", "@a", 3], ["/", "@a", 4], ["*", 1.5, "@a"]])),
    ];
    let ns_per_step = bench_walker_ns_per_step();
    eprintln!("WALKER ns/step (palette loop) = {ns_per_step:.2}");
    let mut worst_overhead = 0.0f64;
    for (name, expr) in shapes {
        let inputs = vec![("a", json!(50.5))];
        let built = bench_build(&expr, &inputs);
        let steps = super::island_harness::walker_steps(&built.source, &built.free);
        let mut ctx = BindingContextBuilder::new();
        for (k, v) in &built.free {
            ctx = ctx.local(k, v.clone());
        }
        let ctx = ctx.build();
        let start = std::time::Instant::now();
        let mut walked_sum = 0.0;
        let mut walked = Value::Null;
        for _ in 0..CALLS {
            walked = orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&built.source, &ctx)).expect("walks");
            walked_sum += bench_scalar(&walked);
        }
        let walker_ns = start.elapsed().as_nanos() as f64 / f64::from(CALLS);

        let runner = orbital_core_tier::WasmtimeRunner::new(&[built.spec.clone()]).expect("wasmtime runner");
        let values: Vec<Value> = built.island.inputs.iter().map(|i| super::island_harness::input_value(&built.free, &i.root, &i.steps)).collect();
        let pairs: Vec<(&Value, &_)> = values.iter().zip(built.island.inputs.iter().map(|i| &i.machine)).collect();
        let bytes = orbital_core_base::ir::step::island::encode(&pairs).expect("encodes");
        let answer_of = || {
            let (memory, _) = runner.run("island", &bytes, i64::MAX as u64, None).expect("runs");
            let at = u32::from_le_bytes(memory[orbital_core_base::ir::step::island::ANSWER as usize..orbital_core_base::ir::step::island::ANSWER as usize + 4].try_into().expect("a word"));
            orbital_core_base::ir::step::island::decode(&memory, at, &built.island.output).expect("decodes")
        };
        let mut compiled = answer_of();
        let start = std::time::Instant::now();
        let mut compiled_sum = 0.0;
        for _ in 0..CALLS {
            compiled = answer_of();
            compiled_sum += bench_scalar(&compiled);
        }
        let compiled_ns = start.elapsed().as_nanos() as f64 / f64::from(CALLS);
        assert!(super::island_harness::same(&walked, &compiled), "{name}: walker {walked:?} != compiled {compiled:?}");
        assert_eq!(walked_sum.to_bits(), compiled_sum.to_bits(), "{name}: checksum");
        let overhead = compiled_ns - walker_ns;
        worst_overhead = worst_overhead.max(compiled_ns);
        eprintln!("SMALL {name}: steps/run={steps} walker={walker_ns:.0} ns/call compiled={compiled_ns:.0} ns/call diff(compiled-walker)={overhead:.0} ns checksum={walked_sum}");
    }
    eprintln!("BREAK-EVEN steps/run = crossing ns / walker ns-per-step = {:.1} (largest compiled ns/call {worst_overhead:.0} / {ns_per_step:.2}); this is TIER_BREAK_EVEN", worst_overhead / ns_per_step);
}

#[test]
#[ignore = "tool: splits the lab_pixels island into encode, run, decode (P-086 E6 release measure)"]
fn e6_bench_lab_pixels_split() {
    use orbital_core_eval::evaluator::islands::IslandRunner;
    let (expr, inputs) = bench_lab_pixels(20000);
    let built = bench_build(&expr, &inputs);
    let mut ctx = BindingContextBuilder::new();
    for (k, v) in &built.free {
        ctx = ctx.local(k, v.clone());
    }
    let ctx = ctx.build();
    let walked = orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&built.source, &ctx)).expect("walks");
    let runner = orbital_core_tier::WasmtimeRunner::new(&[built.spec.clone()]).expect("wasmtime runner");
    let answer_at = orbital_core_base::ir::step::island::ANSWER as usize;
    let one = || {
        let t0 = std::time::Instant::now();
        let values: Vec<Value> = built.island.inputs.iter().map(|i| super::island_harness::input_value(&built.free, &i.root, &i.steps)).collect();
        let pairs: Vec<(&Value, &_)> = values.iter().zip(built.island.inputs.iter().map(|i| &i.machine)).collect();
        let bytes = orbital_core_base::ir::step::island::encode(&pairs).expect("encodes");
        let t1 = std::time::Instant::now();
        let (memory, _) = runner.run("island", &bytes, i64::MAX as u64, None).expect("runs");
        let t2 = std::time::Instant::now();
        let at = u32::from_le_bytes(memory[answer_at..answer_at + 4].try_into().expect("a word"));
        let value = orbital_core_base::ir::step::island::decode(&memory, at, &built.island.output).expect("decodes");
        let t3 = std::time::Instant::now();
        let ms = |a: std::time::Instant, b: std::time::Instant| b.duration_since(a).as_secs_f64() * 1000.0;
        (value, ms(t0, t1), ms(t1, t2), ms(t2, t3))
    };
    let _ = one();
    let mut rows: Vec<(f64, f64, f64)> = Vec::new();
    let mut sum = 0.0;
    for _ in 0..5 {
        let (value, enc, run, dec) = one();
        assert!(super::island_harness::same(&walked, &value), "lab_pixels: walker and compiled answers differ");
        sum = bench_checksum(&value);
        rows.push((enc, run, dec));
    }
    let median = |pick: fn(&(f64, f64, f64)) -> f64| {
        let mut xs: Vec<f64> = rows.iter().map(pick).collect();
        xs.sort_by(|a, b| a.total_cmp(b));
        xs[2]
    };
    assert_eq!(bench_checksum(&walked).to_bits(), sum.to_bits(), "lab_pixels checksum");
    eprintln!("LAB_PIXELS split: encode(3 lists of 20000)={:.2} ms run={:.2} ms decode={:.2} ms checksum={sum}", median(|r| r.0), median(|r| r.1), median(|r| r.2));
}

#[test]
fn string_comparisons_compile_and_answer_what_the_walker_answers() {
    for operator in ["=", "!=", "<", ">", "<=", ">="] {
        differential(operator, &[Arg::Str, Arg::Str]);
        let literal_right = serde_json::json!([operator, "@a0", "Héllo"]);
        let literal_left = serde_json::json!([operator, "mixed Case", "@a0"]);
        let both_literal = serde_json::json!([operator, "a", "mixed Case"]);
        for source in [literal_right, literal_left, both_literal] {
            let source: SExpression = serde_json::from_value(source).expect("an expression");
            let case = case_of(source, &[Arg::Str]);
            let island = case.island.unwrap_or_else(|why| panic!("{operator} of a string literal does not compile: {why}"));
            assert!(!island.calls.is_empty(), "{operator} of strings is not called through the kernel");
            if let Err(why) = compare_rounds(operator, &[Arg::Str], &case.source, &island) {
                panic!("{why}");
            }
        }
    }
}

#[test]
fn a_string_literal_is_one_data_segment_entry_however_often_it_is_used() {
    let source: SExpression = serde_json::from_value(serde_json::json!(["and", ["=", "@a0", "mixed Case"], ["!=", "@a0", "mixed Case"], ["<", "@a0", "mixed Case"]])).expect("an expression");
    let island = case_of(source, &[Arg::Str]).island.expect("compiles");
    let wasm = &island.wasm;
    let found = wasm.windows(10).filter(|w| *w == b"mixed Case").count();
    assert_eq!(found, 1, "the literal's bytes appear {found} times in the module");
}

#[test]
fn callback_array_operators_compile_and_answer_what_the_walker_answers() {
    let number_callbacks = [
        serde_json::json!(["fn", "x", [">", "@x", 0]]),
        serde_json::json!(["fn", ["x", "i"], ["<", "@i", 2]]),
        serde_json::json!(["fn", ["x", "i"], ["and", [">", "@x", -10], ["<", "@i", 4]]]),
        serde_json::json!(["fn", "x", false]),
        serde_json::json!(["fn", "x", true]),
    ];
    let string_callbacks = [
        serde_json::json!(["fn", "s", ["==", "@s", "a"]]),
        serde_json::json!(["fn", ["s", "i"], [">", "@i", 1]]),
        serde_json::json!(["fn", "s", false]),
        serde_json::json!(["fn", "s", true]),
    ];
    let mut wrong = Vec::new();
    for operator in ["array/filter", "array/count", "array/some", "array/every", "array/find", "array/findIndex", "array/reject"] {
        for (kind, callbacks) in [(Arg::List, &number_callbacks[..]), (Arg::StrList, &string_callbacks[..])] {
            for callback in callbacks {
                let source: SExpression = serde_json::from_value(serde_json::json!([operator, "@a0", callback])).expect("an expression");
                let case = case_of(source, std::slice::from_ref(&kind));
                let island = match case.island {
                    Ok(island) => island,
                    Err(why) => {
                        wrong.push(format!("{operator} {callback}: does not compile: {why}"));
                        continue;
                    }
                };
                if let Err(why) = compare_rounds(operator, std::slice::from_ref(&kind), &case.source, &island) {
                    wrong.push(format!("{callback}: {why}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn an_empty_string_literal_compiles_to_a_valid_module_and_answers_what_the_walker_answers() {
    for source in [serde_json::json!(["=", "@a0", ""]), serde_json::json!(["and", ["!=", "@a0", ""], ["=", "@a0", "x"]])] {
        let source: SExpression = serde_json::from_value(source).expect("an expression");
        let case = case_of(source, &[Arg::Str]);
        let island = case.island.unwrap_or_else(|why| panic!("an empty literal does not compile: {why}"));
        if let Err(why) = compare_rounds("empty-literal", &[Arg::Str], &case.source, &island) {
            panic!("{why}");
        }
    }
}
