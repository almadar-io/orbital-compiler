//! Each operator the island emitter lowers answers what the walker answers, to the bit and the int-or-float tag, over
//! seeded inputs mixing Int and Number; where the walker fails, the island traps.

use super::island_harness::{run, same, Seed};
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
}

/// The local reads of an expression typed by name: a number, or a list of numbers.
struct Locals(BTreeMap<String, OirType>);

impl StepTypes for Locals {
    fn of(&self, node: &OirExpr) -> Option<OirType> {
        match node {
            OirExpr::Binding { binding } => match &binding.root {
                OirBindingRoot::Local(name) if binding.path.is_empty() => self.0.get(name.as_str()).cloned(),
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
        };
        types.insert(name, ty);
        operands.push(operand);
    }
    let mut call = vec![serde_json::json!(operator)];
    call.extend(operands);
    let source: SExpression = serde_json::from_value(serde_json::Value::Array(call)).expect("an expression");
    let lowered = orbital_compiler::phases::resolve::resolve_sexpr_standalone(&source).expect("lowers");
    let module = lower_step_typed(&lowered, &RootLayouts::default(), &table_mode, &Locals(types)).expect("lowers to steps");
    let island = compile_island(&module, &|_| None);
    Case { source, island, module }
}

fn value_for(seed: &mut Seed, arg: Arg) -> Value {
    match arg {
        Arg::Num | Arg::Float => match seed.below(6) {
            0 => Value::Int(seed.below(40) as i64 - 20),
            1 => Value::Number(0.0),
            2 => Value::Number(-(seed.below(1000) as f64) / 8.0),
            _ => seed.number(100.0),
        },
        Arg::List => Value::array((0..seed.below(6)).map(|_| seed.number(50.0)).collect::<Vec<_>>()),
        Arg::Str => {
            let words = ["", "a", "Héllo", "mixed Case", "مرحبا", "  pad  "];
            Value::String(words[seed.below(words.len() as u64) as usize].into())
        }
    }
}

/// Walker against island over 20 seeded inputs: both answer the same bits, or both fail.
fn compare_rounds(operator: &str, args: &[Arg], source: &SExpression, island: &Island) -> Result<(), String> {
    let mut seed = Seed(operator.bytes().fold(7u64, |h, b| h.wrapping_mul(31).wrapping_add(b as u64)));
    for round in 0..20 {
        let free: BTreeMap<String, Value> = args
            .iter()
            .enumerate()
            .map(|(i, arg)| (format!("a{i}"), value_for(&mut seed, *arg)))
            .collect();
        let mut ctx = BindingContextBuilder::new();
        for (name, value) in &free {
            ctx = ctx.local(name, value.clone());
        }
        let walked = orbital_core_eval::evaluator::eval_expr(source, &ctx.build()).map_err(|e| e.to_string());
        let ran = run(island, &free);
        match (&walked, &ran) {
            (Ok(w), Ok(r)) if same(w, r) => {}
            (Ok(w), Ok(r)) => return Err(format!("{operator} round {round} {free:?}: walker {w} island {r}")),
            (Err(_), Err(_)) => {}
            _ => return Err(format!("{operator} round {round} {free:?}: walker {walked:?} island {ran:?}")),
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

fn arg_kind(ty: &OperatorTypeRef) -> Result<Arg, String> {
    match ty {
        OperatorTypeRef::Primitive(name) => match name.as_str() {
            "number" | "int" | "integer" => Ok(Arg::Num),
            "string" => Ok(Arg::Str),
            other => Err(format!("param type {other}")),
        },
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Array { of }) => match of.as_ref() {
            OperatorTypeRef::Primitive(name) if matches!(name.as_str(), "number" | "int" | "integer") => Ok(Arg::List),
            OperatorTypeRef::Tagged(OperatorTypeRefKind::Var { .. }) => Ok(Arg::List),
            _ => Err("array of a non-number".to_string()),
        },
        other => Err(format!("param type {}", other.kind_name())),
    }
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
        let required = op.min_arity as usize;
        let kinds: Result<Vec<Arg>, String> = if op.params.len() < required {
            Err("fewer declared params than required arity".to_string())
        } else {
            op.params[..required].iter().map(|p| arg_kind(&p.ty)).collect()
        };
        let args = match kinds {
            Ok(args) => args,
            Err(why) => {
                println!("skipped {name}: {why}");
                skipped += 1;
                continue;
            }
        };
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case(name, &args)));
        let case = match built {
            Ok(case) => case,
            Err(_) => {
                println!("refused {name}: does not lower");
                refused += 1;
                continue;
            }
        };
        match &case.island {
            Err(why) => {
                println!("refused {name}: {why}");
                refused += 1;
            }
            Ok(island) => {
                let compared = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    compare_rounds(name, &args, &case.source, island)
                }));
                match compared {
                    Ok(Ok(())) => matched += 1,
                    Ok(Err(why)) => mismatches.push(why),
                    Err(_) => mismatches.push(format!("{name}: panicked while comparing")),
                }
            }
        }
    }
    println!("compiled+matched {matched}, refused {refused}, skipped {skipped}");
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    assert!(matched >= 20, "only {matched} operators compiled and matched");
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
