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
#[derive(Clone, Copy)]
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

fn case(operator: &str, args: &[Arg]) -> Case {
    let mut types = BTreeMap::new();
    let mut operands = Vec::new();
    for (i, arg) in args.iter().enumerate() {
        let name = format!("a{i}");
        let (ty, operand) = match arg {
            Arg::Num => (OirType::Number, serde_json::json!(format!("@{name}"))),
            Arg::Float => (OirType::Number, serde_json::json!(["+", format!("@{name}"), 0.5])),
            Arg::List => (
                OirType::Array { inner: Box::new(OirType::Number) },
                serde_json::json!(format!("@{name}")),
            ),
            Arg::Str => (OirType::String, serde_json::json!(format!("@{name}"))),
            Arg::Bool => (OirType::Boolean, serde_json::json!(format!("@{name}"))),
            Arg::StrList => (
                OirType::Array { inner: Box::new(OirType::String) },
                serde_json::json!(format!("@{name}")),
            ),
        };
        types.insert(name, ty);
        operands.push(operand);
    }
    let mut call = vec![serde_json::json!(operator)];
    call.extend(operands);
    let source: SExpression = serde_json::from_value(serde_json::Value::Array(call)).expect("an expression");
    let lowered = orbital_compiler::phases::resolve::resolve_sexpr_standalone(&source).expect("lowers");
    let module = lower_step_typed(&lowered, &RootLayouts::default(), &table_mode, &orbital_core_eval::evaluator::operators::operand_read, &Locals(types)).expect("lowers to steps");
    let island = compile_island(&module, &|_| None);
    Case { source, island, module }
}

const WORDS: [&str; 6] = ["", "a", "Héllo", "mixed Case", "مرحبا", "  pad  "];

fn value_for(seed: &mut Seed, arg: Arg) -> Value {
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
            .map(|(i, arg)| (format!("a{i}"), value_for(&mut seed, *arg)))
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
fn arg_kind(ty: &OperatorTypeRef, var: Arg, has_var: &mut bool) -> Result<Arg, String> {
    match ty {
        OperatorTypeRef::Primitive(name) => match name.as_str() {
            "number" | "int" | "integer" => Ok(Arg::Num),
            "string" => Ok(Arg::Str),
            "boolean" => Ok(Arg::Bool),
            other => Err(format!("param type {other}")),
        },
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Var { .. }) => {
            *has_var = true;
            Ok(var)
        }
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Array { of }) => match arg_kind(of, var, has_var)? {
            Arg::Num => Ok(Arg::List),
            Arg::Str => Ok(Arg::StrList),
            _ => Err("array of a non-number, non-string".to_string()),
        },
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Union { of }) => {
            let present: Vec<&OperatorTypeRef> = of
                .iter()
                .filter(|t| !matches!(t, OperatorTypeRef::Primitive(n) if n == "null"))
                .collect();
            match present.as_slice() {
                [only] => arg_kind(only, var, has_var),
                _ => Err("param type union".to_string()),
            }
        }
        other => Err(format!("param type {}", other.kind_name())),
    }
}

/// The argument kinds for `min_arity` operands; operands past the declared params repeat a trailing rest parameter.
fn arg_kinds(op: &orbital_core_base::language::registry::EmbeddedOperator, var: Arg) -> Result<(Vec<Arg>, bool), String> {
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
        let (first, has_var) = match arg_kinds(op, Arg::Num) {
            Ok(found) => found,
            Err(why) => {
                println!("skipped {name}: {why}");
                skipped += 1;
                continue;
            }
        };
        let mut runs = vec![first];
        if has_var {
            match arg_kinds(op, Arg::Str) {
                Ok((second, _)) => runs.push(second),
                Err(why) => {
                    println!("skipped {name}: {why}");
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
                    println!("refused {name}: does not lower");
                    any_refused = true;
                    continue;
                }
            };
            match &case.island {
                Err(why) => {
                    println!("refused {name}: {why}");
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
    assert!(matched >= 91, "only {matched} operators compiled and matched");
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
    for operator in ["array/sum", "array/len", "array/first", "array/last", "array/reverse"] {
        differential(operator, &[Arg::List]);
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
