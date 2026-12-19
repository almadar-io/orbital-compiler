//! The check's types reach the step form: std-force-sim's settle loop, the expression the browser compiles, is typed
//! in every value it computes from its declared records.

use orbital_compiler::phases::parse::parse_file;
use orbital_compiler::phases::validation::effect::step_traces;
use orbital_compiler::phases::{resolve_schema_with_path, CompilerOptions};
use orbital_core_base::ir::step::lower::{table_mode, RootLayouts};
use orbital_core_base::ir::step::{lower_step_typed, StepModule};
use orbital_core_base::ir::{OirExpr, OirType};
use std::path::Path;

pub(crate) fn force_sim_schema() -> orbital_core_base::schema::OrbitalSchema {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/std-force-sim.orb");
    resolve_schema_with_path(parse_file(&path).expect("parses"), &CompilerOptions::default(), Some(&path)).expect("resolves")
}

fn force_sim() -> Vec<(String, OirExpr, orbital_compiler::type_infer::StepTrace)> {
    step_traces(&force_sim_schema())
}

pub(crate) fn bound_value<'a>(expr: &'a OirExpr, name: &str) -> Option<&'a OirExpr> {
    bound(expr, name)
}

fn bound<'a>(expr: &'a OirExpr, name: &str) -> Option<&'a OirExpr> {
    match expr {
        OirExpr::Call { function, args } if function == "let" => {
            if let Some(OirExpr::Array { items }) = args.first() {
                for pair in items.iter() {
                    if let OirExpr::Array { items: pair } = pair {
                        if matches!(pair.first(), Some(OirExpr::String { value }) if value == name) {
                            return pair.get(1);
                        }
                    }
                }
            }
            args.iter().find_map(|arg| bound(arg, name))
        }
        OirExpr::Call { args, .. } => args.iter().find_map(|arg| bound(arg, name)),
        OirExpr::Array { items } => items.iter().find_map(|item| bound(item, name)),
        OirExpr::Lambda { body, .. } => bound(body, name),
        _ => None,
    }
}

pub(crate) fn settle_loop() -> StepModule {
    let traces = force_sim();
    let (_, effect, trace) = traces
        .iter()
        .find(|(_, effect, _)| bound(effect, "settled").is_some())
        .expect("the request transition binds settled");
    let settled = bound(effect, "settled").expect("settled");
    lower_step_typed(settled, &RootLayouts::default(), &table_mode, &orbital_core_eval::evaluator::operators::operand_read, trace).expect("the settle loop lowers")
}

#[test]
fn every_parameter_of_the_settle_loop_functions_has_a_type() {
    let module = settle_loop();
    for (index, function) in module.functions.iter().enumerate().skip(1) {
        for (name, value) in &function.params {
            assert!(function.types.contains_key(&value.0), "fn{index} param {name} has no type");
        }
    }
}

#[test]
fn the_settle_loop_answers_a_list_of_motions() {
    let module = settle_loop();
    let entry = &module.functions[0];
    let answer = entry.blocks.iter().find_map(|block| match &block.terminator {
        orbital_core_base::ir::step::Terminator::Return { value } => Some(value.value),
        _ => None,
    });
    let ty = answer.and_then(|value| entry.types.get(&value.0));
    assert!(matches!(ty, Some(OirType::Array { .. })), "{ty:?}");
}

#[test]
fn control_an_untyped_lowering_of_the_same_loop_types_only_what_it_constructs() {
    let traces = force_sim();
    let (_, effect, _) = traces.iter().find(|(_, effect, _)| bound(effect, "settled").is_some()).expect("settled");
    let settled = bound(effect, "settled").expect("settled");
    let module = lower_step_typed(settled, &RootLayouts::default(), &table_mode, &orbital_core_eval::evaluator::operators::operand_read, &()).expect("lowers");
    let constructed = |ty: &OirType| matches!(ty, OirType::Boolean | OirType::Number | OirType::String);
    assert!(module.functions.iter().all(|function| function.types.values().all(constructed)));
}

#[test]
fn every_value_the_settle_loop_computes_has_a_type() {
    let module = settle_loop();
    let mut untyped = Vec::new();
    for (index, function) in module.functions.iter().enumerate() {
        for block in &function.blocks {
            for (value, _) in &block.params {
                if !function.types.contains_key(&value.0) {
                    untyped.push(format!("fn{index} %{} block param", value.0));
                }
            }
            for inst in &block.insts {
                if !function.types.contains_key(&inst.result.0) {
                    untyped.push(format!("fn{index} %{} = {:?}", inst.result.0, inst.op));
                }
            }
        }
    }
    assert!(untyped.is_empty(), "{} untyped:\n{}", untyped.len(), untyped.join("\n"));
}

#[test]
#[ignore = "tool: prints the settle loop on demand"]
fn print_the_settle_loop() {
    let module = settle_loop();
    for (index, function) in module.functions.iter().enumerate() {
        println!("== fn{index} params {:?}", function.params.iter().map(|(n, v)| format!("{n}:{:?}", function.types.get(&v.0))).collect::<Vec<_>>());
        for block in &function.blocks {
            for inst in &block.insts {
                println!("  %{} : {:?} = {:?}", inst.result.0, function.types.get(&inst.result.0).map(orbital_core_base::signature::describe_type), inst.op);
            }
            println!("  {:?}", block.terminator);
        }
    }
}
