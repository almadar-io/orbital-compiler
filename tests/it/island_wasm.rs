//! A compiled island answers what the step engine answers, to the bit and the int-or-float tag, on std-force-sim's
//! settle loop with ints and floats mixed in its inputs; where the engine fails, the island traps.

use super::island_harness::{input_value, run, same, same_in_order, Seed, Wasmi};
use super::step_typing::{force_sim_schema, settle_loop};
use orbital_compiler::island::{compile_island_of, islands_of, Island};
use orbital_core_base::ir::step::island::encode;
use orbital_core_base::value::Value;
use orbital_core_eval::evaluator::context::BindingContextBuilder;
use orbital_core_eval::evaluator::step_engine::Prepared;
use std::collections::BTreeMap;


fn record(fields: Vec<(&str, Value)>) -> Value {
    let mut map = orbital_core_base::value::value_map_with_capacity(fields.len());
    for (name, value) in fields {
        map.insert(name.into(), value);
    }
    Value::object(map)
}

fn motion(x: Value, y: Value) -> Value {
    record(vec![
        ("x", x),
        ("y", y),
        ("vx", Value::Number(0.0)),
        ("vy", Value::Number(0.0)),
    ])
}

/// The settle loop's free values for `n` bodies.
fn inputs(seed: u64, n: usize, iterations: i64) -> BTreeMap<String, Value> {
    let mut s = Seed(seed);
    let index = |s: &mut Seed, n: usize| Value::Int(s.below(n as u64) as i64);
    let mut rigs = Vec::new();
    for i in 0..n {
        let adj = (0..s.below(3)).map(|_| {
            record(vec![
                ("i", Value::Int(i as i64)),
                ("o", index(&mut s, n)),
                ("d", s.number(80.0)),
                ("s", s.number(1.0)),
            ])
        });
        let adj: Vec<Value> = adj.collect();
        let peers: Vec<Value> = (0..n)
            .filter(|j| *j != i)
            .map(|j| {
                if j % 2 == 0 {
                    Value::Int(j as i64)
                } else {
                    Value::Number(j as f64)
                }
            })
            .collect();
        let pulls: Vec<Value> = (0..s.below(2))
            .map(|_| {
                record(vec![
                    ("x", s.number(50.0)),
                    ("y", s.number(50.0)),
                    ("k", s.number(0.2)),
                    (
                        "anchor",
                        if s.below(2) == 0 {
                            Value::Int(-1)
                        } else {
                            index(&mut s, n)
                        },
                    ),
                ])
            })
            .collect();
        let boxes: Vec<Value> = (0..s.below(2))
            .map(|_| {
                record(vec![
                    ("x", s.number(10.0)),
                    ("y", s.number(10.0)),
                    ("w", Value::Int(400)),
                    ("h", Value::Number(300.0)),
                    ("anchor", Value::Int(-1)),
                ])
            })
            .collect();
        rigs.push(record(vec![
            ("fixed", Value::Bool(i == 0 && seed.is_multiple_of(2))),
            ("r", s.number(12.0)),
            ("adj", Value::array(adj)),
            ("peers", Value::array(peers)),
            ("pulls", Value::array(pulls)),
            ("boxes", Value::array(boxes)),
        ]));
    }
    let starts: Vec<Value> = (0..n)
        .map(|_| {
            motion(
                Value::Number(s.below(400) as f64 + 0.25),
                Value::Number(s.below(300) as f64 - 0.5),
            )
        })
        .collect();
    let mut out = BTreeMap::new();
    out.insert("rigs".to_string(), Value::array(rigs));
    out.insert("starts".to_string(), Value::array(starts));
    out.insert("n".to_string(), Value::Int(n as i64));
    out.insert("alpha0".to_string(), Value::Number(1.0));
    out.insert("decay".to_string(), Value::Number(0.0228));
    out.insert("strength".to_string(), Value::Int(-30));
    out.insert("collide".to_string(), Value::Bool(true));
    out.insert("damp".to_string(), Value::Number(0.6));
    out.insert(
        "zr".to_string(),
        record(vec![
            ("fixed", Value::Bool(false)),
            ("r", Value::Number(0.0)),
            ("adj", Value::array(vec![])),
            ("peers", Value::array(vec![])),
            ("pulls", Value::array(vec![])),
            ("boxes", Value::array(vec![])),
        ]),
    );
    out.insert(
        "zm".to_string(),
        motion(Value::Number(0.0), Value::Number(0.0)),
    );
    out.insert(
        "z0".to_string(),
        record(vec![("x", Value::Number(0.0)), ("y", Value::Number(0.0))]),
    );
    out.insert("iterations".to_string(), Value::Int(iterations));
    out
}


fn engine(free: &BTreeMap<String, Value>) -> Result<Value, String> {
    let module = settle_loop();
    let prepared = Prepared::from_module(&module).expect("the engine runs the loop");
    let mut ctx = BindingContextBuilder::new()
        .payload(record(vec![("iterations", free["iterations"].clone())]));
    for (name, value) in free {
        ctx = ctx.local(name, value.clone());
    }
    prepared
        .run(&ctx.build())
        .map_err(|error| error.to_string())
}

fn island() -> Island {
    compile_island_of(&force_sim_schema(), &settle_loop()).expect("the settle loop compiles")
}


#[test]
fn the_settle_loop_compiles_and_answers_what_the_engine_answers_to_the_bit() {
    let island = island();
    for seed in 1..=6 {
        let free = inputs(seed, 9 + seed as usize, 12);
        let expected = engine(&free).expect("the engine settles");
        let got = run(&island, &free).expect("the island settles");
        assert!(
            same(&expected, &got),
            "seed {seed}:\nengine {expected}\nisland {got}"
        );
    }
}

#[test]
fn control_zero_iterations_answer_the_starts_unchanged() {
    let island = island();
    let free = inputs(7, 5, 0);
    let got = run(&island, &free).expect("the island answers");
    assert!(same(&free["starts"], &got), "{got}");
    assert!(same(&engine(&free).expect("the engine answers"), &got));
}

#[test]
fn where_the_engine_fails_the_island_traps() {
    let island = island();
    let mut free = inputs(3, 6, 4);
    free.insert("n".to_string(), Value::Number(f64::INFINITY));
    free.insert("iterations".to_string(), Value::Int(1));
    let mut rigs = free["rigs"].as_boxed_list().expect("rigs").to_vec();
    rigs[1] = record(vec![
        ("fixed", Value::Bool(false)),
        ("r", Value::Number(1.0)),
        (
            "adj",
            Value::array(vec![record(vec![
                ("i", Value::Int(1)),
                ("o", Value::Number(0.5)),
                ("d", Value::Number(1.0)),
                ("s", Value::Number(1.0)),
            ])]),
        ),
        ("peers", Value::array(vec![])),
        ("pulls", Value::array(vec![])),
        ("boxes", Value::array(vec![])),
    ]);
    free.insert("rigs".to_string(), Value::array(rigs));
    free.insert("n".to_string(), Value::Int(6));
    assert!(
        engine(&free).is_err(),
        "a fractional index fails in the engine"
    );
    assert!(run(&island, &free).is_err(), "and traps in the island");
}

#[test]
fn an_input_of_another_shape_is_refused_before_the_island_runs() {
    let island = island();
    let mut free = inputs(2, 4, 2);
    free.insert(
        "starts".to_string(),
        Value::array(vec![record(vec![
            ("x", Value::Number(0.0)),
            ("y", Value::Number(0.0)),
            ("vx", Value::Number(0.0)),
        ])]),
    );
    assert_eq!(
        run(&island, &free).err().as_deref(),
        Some("an input does not fit its shape")
    );
}

/// Writes the 83 x 300 settle loop's island, its input bytes and the engine's answer to `ISLAND_BENCH_DIR`, for timing
/// in a browser's wasm engine.
#[test]
#[ignore = "tool: writes the settle-loop bench on demand"]
fn write_the_settle_loop_bench() {
    let dir =
        std::path::PathBuf::from(std::env::var("ISLAND_BENCH_DIR").expect("ISLAND_BENCH_DIR"));
    let island = island();
    let free = inputs(11, 83, 300);
    let started = std::time::Instant::now();
    let expected = engine(&free).expect("the engine settles");
    let engine_ms = started.elapsed().as_secs_f64() * 1000.0;
    let values: Vec<Value> = island
        .inputs
        .iter()
        .map(|input| input_value(&free, &input.root, &input.steps))
        .collect();
    let pairs: Vec<(&Value, &_)> = values
        .iter()
        .zip(island.inputs.iter().map(|input| &input.machine))
        .collect();
    std::fs::write(dir.join("island.wasm"), &island.wasm).expect("writes");
    std::fs::write(dir.join("inputs.bin"), encode(&pairs).expect("fits")).expect("writes");
    let mut bits = Vec::new();
    let fields = settle_fields();
    for motion in expected.as_list().expect("motions").iter() {
        for key in fields.iter().map(String::as_str) {
            let field = motion.get(key).expect("field").clone();
            let (tag, payload) = match field {
                Value::Int(i) => (1u64, i as u64),
                Value::Number(n) => (0u64, n.to_bits()),
                other => panic!("{other}"),
            };
            bits.extend_from_slice(&tag.to_le_bytes());
            bits.extend_from_slice(&payload.to_le_bytes());
        }
    }
    std::fs::write(dir.join("expected.bin"), bits).expect("writes");
    let started = std::time::Instant::now();
    let got = run(&island, &free).expect("the island settles");
    println!(
        "engine {engine_ms:.1} ms, wasmi {:.1} ms, same {}",
        started.elapsed().as_secs_f64() * 1000.0,
        same(&expected, &got)
    );
}

#[test]
fn the_program_carries_the_settle_loop_island_keyed_by_its_source_beside_the_other_compiled_calls() {
    let schema = force_sim_schema();
    let specs = islands_of(&schema);
    let island = island();
    let trait_json = serde_json::to_string(&schema).expect("writes");
    let settled = find_bound(
        &serde_json::from_str::<serde_json::Value>(&trait_json).expect("reads"),
        "settled",
    )
    .expect("settled");
    let source: orbital_core_base::schema::SExpression =
        serde_json::from_value(settled).expect("an expression");
    let key = orbital_core_base::schema::expression_fingerprint(&source).expect("hashes");
    let found = specs.iter().find(|spec| spec.key == key).expect("the settle loop is an island");
    assert_eq!(found.wasm, island.wasm);
    assert_eq!(found.inputs, island.inputs);
}

#[test]
fn islands_cover_every_compiled_call_not_only_the_loops() {
    let specs = islands_of(&force_sim_schema());
    let key = orbital_core_base::schema::expression_fingerprint(&settled_source()).expect("hashes");
    assert!(specs.iter().any(|spec| spec.key == key), "the settle loop is an island");
    assert!(specs.iter().any(|spec| spec.key != key), "a call that is no loop is an island too");
}

#[test]
fn control_a_bound_value_that_does_not_iterate_is_not_the_settle_loop_island() {
    let mut schema = force_sim_schema();
    let text = serde_json::to_string(&schema).expect("writes");
    let mut json: serde_json::Value = serde_json::from_str(&text).expect("reads");
    replace_bound(&mut json, "settled", serde_json::json!(["+", 1, 2]));
    schema = serde_json::from_value(json).expect("a schema");
    let key = orbital_core_base::schema::expression_fingerprint(&settled_source()).expect("hashes");
    assert!(islands_of(&schema).iter().all(|spec| spec.key != key));
}

fn find_bound(json: &serde_json::Value, name: &str) -> Option<serde_json::Value> {
    match json {
        serde_json::Value::Array(items) => {
            if items.first().and_then(|head| head.as_str()) == Some("let") {
                for pair in items.get(1)?.as_array()? {
                    if pair.get(0).and_then(|n| n.as_str()) == Some(name) {
                        return pair.get(1).cloned();
                    }
                }
            }
            items.iter().find_map(|item| find_bound(item, name))
        }
        serde_json::Value::Object(fields) => {
            fields.values().find_map(|value| find_bound(value, name))
        }
        _ => None,
    }
}

fn replace_bound(json: &mut serde_json::Value, name: &str, with: serde_json::Value) {
    match json {
        serde_json::Value::Array(items) => {
            if items.first().and_then(|head| head.as_str()) == Some("let") {
                if let Some(pairs) = items.get_mut(1).and_then(|pairs| pairs.as_array_mut()) {
                    for pair in pairs.iter_mut() {
                        if pair.get(0).and_then(|n| n.as_str()) == Some(name) {
                            pair[1] = with.clone();
                        }
                    }
                }
            }
            items
                .iter_mut()
                .for_each(|item| replace_bound(item, name, with.clone()));
        }
        serde_json::Value::Object(fields) => fields
            .values_mut()
            .for_each(|value| replace_bound(value, name, with.clone())),
        _ => {}
    }
}


fn settle_key() -> String {
    orbital_core_base::schema::expression_fingerprint(&settled_source()).expect("hashes")
}

fn settled_source() -> orbital_core_base::schema::SExpression {
    let json: serde_json::Value = serde_json::to_value(force_sim_schema()).expect("writes");
    serde_json::from_value(find_bound(&json, "settled").expect("settled")).expect("an expression")
}

fn kernel_ctx(
    free: &BTreeMap<String, Value>,
) -> orbital_core_eval::evaluator::context::BindingContext {
    let mut ctx = BindingContextBuilder::new()
        .payload(record(vec![("iterations", free["iterations"].clone())]));
    for (name, value) in free {
        ctx = ctx.local(name, value.clone());
    }
    ctx.build()
}

fn installed() -> std::rc::Rc<std::cell::Cell<usize>> {
    orbital_core_eval::evaluator::islands::uninstall();
    let specs = islands_of(&force_sim_schema());
    let runs = std::rc::Rc::new(std::cell::Cell::new(0));
    let runner = Wasmi {
        modules: specs
            .iter()
            .map(|spec| (spec.key.clone(), (spec.wasm.clone(), spec.calls.clone())))
            .collect(),
        runs: runs.clone(),
        watched: Some(settle_key()),
    };
    orbital_core_eval::evaluator::islands::install(&specs, Box::new(runner)).expect("installs");
    runs
}

#[test]
fn the_kernel_answers_the_settle_loop_from_its_island_as_evaluation_would() {
    orbital_core_eval::evaluator::islands::tier_every_list_at_once();
    let source = settled_source();
    orbital_core_eval::evaluator::islands::uninstall();
    let walked: Vec<Value> = [21, 22, 23]
        .iter()
        .map(|seed| orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&source, &kernel_ctx(&inputs(*seed, 10, 8)))).expect("evaluates"))
        .collect();
    let runs = installed();
    for (seed, expected) in [21, 22, 23].into_iter().zip(walked) {
        let ctx = kernel_ctx(&inputs(seed, 10, 8));
        let got = orbital_core_eval::evaluator::Evaluator::new()
            .evaluate(&source, &ctx)
            .expect("answers");
        assert!(same(&expected, &got), "seed {seed}");
    }
    orbital_core_eval::evaluator::islands::uninstall();
    assert_eq!(runs.get(), 3);
}

#[test]
fn natively_wasmtime_answers_the_settle_loop_as_evaluation_would() {
    orbital_core_eval::evaluator::islands::uninstall();
    let specs = islands_of(&force_sim_schema());
    let runner = orbital_core_tier::WasmtimeRunner::new(&specs).expect("wasmtime compiles every island");
    orbital_core_eval::evaluator::islands::install(&specs, Box::new(runner)).expect("installs");
    let source = settled_source();
    for seed in [31, 32, 33] {
        let ctx = kernel_ctx(&inputs(seed, 10, 8));
        let got = orbital_core_eval::evaluator::Evaluator::new().evaluate(&source, &ctx).expect("answers");
        let expected = orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&source, &ctx)).expect("evaluates");
        assert!(same(&expected, &got), "seed {seed}");
    }
    orbital_core_eval::evaluator::islands::uninstall();
}

fn entered(ctx: &orbital_core_eval::evaluator::BindingContext, budget: u64) -> (orbital_core_eval::evaluator::BindingContext, orbital_core_eval::evaluator::steps::UnitSteps) {
    let meter = orbital_core_eval::evaluator::steps::StepMeter::new();
    let mut ctx = ctx.child();
    ctx.set_step_meter(std::sync::Arc::clone(&meter));
    let unit = meter.enter(budget, "Island", "TEST");
    (ctx, unit)
}

#[test]
fn a_compiled_run_charges_the_walkers_steps_and_runs_out_where_the_walker_does() {
    orbital_core_eval::evaluator::islands::tier_every_list_at_once();
    let source = settled_source();
    let ctx = kernel_ctx(&inputs(41, 10, 8));
    let walked = {
        let (ctx, unit) = entered(&ctx, 1_000_000_000);
        orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&source, &ctx)).expect("evaluates");
        unit.used()
    };
    let runs = installed();
    let compiled = {
        let (ctx, unit) = entered(&ctx, 1_000_000_000);
        orbital_core_eval::evaluator::Evaluator::new().evaluate(&source, &ctx).expect("answers");
        unit.used()
    };
    assert_eq!(runs.get(), 1, "the island ran");
    assert_eq!(compiled, walked, "the island charges the walker's steps");
    for budget in [walked - 1, walked / 2] {
        let walker_error = {
            orbital_core_eval::evaluator::islands::uninstall();
            let (ctx, unit) = entered(&ctx, budget);
            let error = orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&source, &ctx)).expect_err("runs out").to_string();
            (error, unit.used())
        };
        let runs = installed();
        let compiled_error = {
            let (ctx, unit) = entered(&ctx, budget);
            let error = orbital_core_eval::evaluator::Evaluator::new().evaluate(&source, &ctx).expect_err("runs out").to_string();
            (error, unit.used())
        };
        assert_eq!(runs.get(), 1, "the island ran and trapped");
        // Steps used at a failure are not fixed: parallel workers race to the limit (the walker alone varies).
        assert_eq!(compiled_error.0, walker_error.0, "budget {budget}");
        assert!(compiled_error.1 <= budget && walker_error.1 <= budget, "budget {budget}");
    }
    orbital_core_eval::evaluator::islands::uninstall();
}

#[test]
fn a_reused_native_instance_answers_after_a_trap_as_evaluation_would() {
    orbital_core_eval::evaluator::islands::uninstall();
    let specs = islands_of(&force_sim_schema());
    let runner = orbital_core_tier::WasmtimeRunner::new(&specs).expect("wasmtime compiles every island");
    orbital_core_eval::evaluator::islands::install(&specs, Box::new(runner)).expect("installs");
    let source = settled_source();
    let ctx = kernel_ctx(&inputs(51, 10, 8));
    let expected = orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&source, &ctx)).expect("evaluates");
    for _ in 0..2 {
        let (metered, unit) = entered(&ctx, 100);
        assert!(orbital_core_eval::evaluator::Evaluator::new().evaluate(&source, &metered).is_err(), "runs out");
        drop(unit);
        let got = orbital_core_eval::evaluator::Evaluator::new().evaluate(&source, &ctx).expect("answers");
        assert!(same(&expected, &got));
    }
    orbital_core_eval::evaluator::islands::uninstall();
}

#[test]
fn a_published_program_answers_on_a_thread_that_never_installed_islands() {
    orbital_core_eval::evaluator::islands::tier_every_list_at_once();
    let published = orbital_core_tier::publish_program(&force_sim_schema()).expect("publishes");
    assert!(published > 0, "the settle loop compiles");
    let source = settled_source();
    let ctx = kernel_ctx(&inputs(61, 10, 8));
    let expected = orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&source, &ctx)).expect("evaluates");
    let answered = orbital_core_eval::evaluator::islands::stage(5);
    let got = std::thread::spawn(move || orbital_core_eval::evaluator::Evaluator::new().evaluate(&source, &ctx).expect("answers"))
        .join()
        .expect("the thread finishes");
    assert!(same(&expected, &got));
    assert!(orbital_core_eval::evaluator::islands::stage(5) > answered, "the fresh thread answered from the published island");
}

#[test]
fn control_without_islands_installed_the_kernel_only_evaluates() {
    let runs = installed();
    orbital_core_eval::evaluator::islands::uninstall();
    let ctx = kernel_ctx(&inputs(24, 6, 3));
    let source = settled_source();
    let got = orbital_core_eval::evaluator::Evaluator::new()
        .evaluate(&source, &ctx)
        .expect("answers");
    assert!(same(
        &orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&source, &ctx)).expect("evaluates"),
        &got
    ));
    assert_eq!(runs.get(), 0);
}

#[test]
fn where_the_island_traps_the_kernel_answers_evaluations_error() {
    orbital_core_eval::evaluator::islands::tier_every_list_at_once();
    let runs = installed();
    let mut free = inputs(3, 6, 1);
    let mut rigs = free["rigs"].as_boxed_list().expect("rigs").to_vec();
    rigs[1] = record(vec![
        ("fixed", Value::Bool(false)),
        ("r", Value::Number(1.0)),
        (
            "adj",
            Value::array(vec![record(vec![
                ("i", Value::Int(1)),
                ("o", Value::Number(0.5)),
                ("d", Value::Number(1.0)),
                ("s", Value::Number(1.0)),
            ])]),
        ),
        ("peers", Value::array(vec![])),
        ("pulls", Value::array(vec![])),
        ("boxes", Value::array(vec![])),
    ]);
    free.insert("rigs".to_string(), Value::array(rigs));
    let ctx = kernel_ctx(&free);
    let source = settled_source();
    let got = orbital_core_eval::evaluator::Evaluator::new()
        .evaluate(&source, &ctx)
        .map_err(|e| e.to_string());
    let expected =
        orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&source, &ctx)).map_err(|e| e.to_string());
    orbital_core_eval::evaluator::islands::uninstall();
    assert!(expected.is_err());
    assert_eq!(got.err(), expected.err());
    assert_eq!(runs.get(), 1);
}

#[test]
fn control_an_expression_of_the_same_operator_and_length_is_not_the_island() {
    let runs = installed();
    let mut json = serde_json::to_value(settled_source()).expect("writes");
    json[1] = serde_json::json!(["array/range", 0, 2]);
    let other: orbital_core_base::schema::SExpression =
        serde_json::from_value(json).expect("an expression");
    let ctx = kernel_ctx(&inputs(25, 5, 2));
    let _ = orbital_core_eval::evaluator::Evaluator::new().evaluate(&other, &ctx);
    orbital_core_eval::evaluator::islands::uninstall();
    assert_eq!(runs.get(), 0);
}

#[test]
fn a_second_install_adds_to_the_islands_and_keeps_those_installed() {
    orbital_core_eval::evaluator::islands::tier_every_list_at_once();
    let runs = installed();
    let none: Vec<orbital_core_base::ir::step::island::IslandSpec> = Vec::new();
    let again = Wasmi {
        modules: islands_of(&force_sim_schema())
            .into_iter()
            .map(|spec| (spec.key, (spec.wasm, spec.calls)))
            .collect(),
        runs: runs.clone(),
        watched: Some(settle_key()),
    };
    orbital_core_eval::evaluator::islands::install(&none, Box::new(again)).expect("installs");
    let ctx = kernel_ctx(&inputs(26, 6, 2));
    let source = settled_source();
    let got = orbital_core_eval::evaluator::Evaluator::new()
        .evaluate(&source, &ctx)
        .expect("answers");
    orbital_core_eval::evaluator::islands::uninstall();
    assert!(same(
        &orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&source, &ctx)).expect("evaluates"),
        &got
    ));
    assert_eq!(runs.get(), 1);
}

/// Writes the browser host's island fixture to `ISLAND_FIXTURE_DIR`: the program's islands asset, one input it
/// settles with the engine's answer as tagged numbers, and one input it traps on.
/// The settle island's motion fields in the order its output record lays them out.
fn settle_fields() -> Vec<String> {
    let spec = islands_of(&force_sim_schema()).into_iter().find(|spec| spec.key == settle_key()).expect("the settle island");
    match spec.output {
        orbital_core_base::ir::step::island::Machine::List { of } => match *of {
            orbital_core_base::ir::step::island::Machine::Record { fields } => fields.into_iter().map(|(name, _)| name).collect(),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

/// The bare-crossing island `["+", "@a", 1]` over one number input, and its input bytes (41).
fn plus_island() -> (orbital_core_base::ir::step::island::IslandSpec, Vec<u8>) {
    use orbital_core_base::ir::expr::{OirBindingRoot, OirExpr};
    use orbital_core_base::ir::step::lower::{table_mode, RootLayouts, StepTypes};
    use orbital_core_base::ir::step::lower_step_typed;
    use orbital_core_base::ir::OirType;

    struct Number;
    impl StepTypes for Number {
        fn of(&self, node: &OirExpr) -> Option<OirType> {
            match node {
                OirExpr::Binding { binding }
                    if binding.path.is_empty() && matches!(&binding.root, OirBindingRoot::Local(_)) =>
                {
                    Some(OirType::Number)
                }
                _ => None,
            }
        }
        fn params(&self, _: &OirExpr) -> Option<Vec<Option<OirType>>> {
            None
        }
    }

    let source: orbital_core_base::schema::SExpression =
        serde_json::from_value(serde_json::json!(["+", "@a", 1])).expect("an expression");
    let lowered = orbital_compiler::phases::resolve::resolve_sexpr_standalone(&source).expect("lowers");
    let module = lower_step_typed(
        &lowered,
        &RootLayouts::default(),
        &table_mode,
        &orbital_core_eval::evaluator::operators::operand_read,
        &Number,
    )
    .expect("lowers to steps");
    let island = orbital_compiler::island::compile_island(&module, &|_| None).expect("the plus compiles");
    let free = BTreeMap::from([("a".to_string(), Value::Number(41.0))]);
    let values: Vec<Value> = island
        .inputs
        .iter()
        .map(|input| input_value(&free, &input.root, &input.steps))
        .collect();
    let pairs: Vec<(&Value, &_)> = values.iter().zip(island.inputs.iter().map(|input| &input.machine)).collect();
    let bytes = encode(&pairs).expect("fits");
    let spec = orbital_core_base::ir::step::island::IslandSpec {
        key: orbital_core_base::schema::expression_fingerprint(&source).expect("hashes"),
        head: "+".to_string(),
        arity: 3,
        inputs: island.inputs,
        output: island.output,
        wasm: island.wasm,
        calls: island.calls,
        table: orbital_core_base::language::registry::operator_table_identity()
            .expect("an operator table")
            .to_string(),
    };
    (spec, bytes)
}

#[test]
#[ignore = "tool: writes the browser host fixture on demand"]
fn write_the_browser_host_fixture() {
    let dir =
        std::path::PathBuf::from(std::env::var("ISLAND_FIXTURE_DIR").expect("ISLAND_FIXTURE_DIR"));
    let specs: Vec<_> = islands_of(&force_sim_schema()).into_iter().filter(|spec| spec.key == settle_key()).collect();
    assert_eq!(specs.len(), 1, "the settle loop's island");
    let island = island();
    let bytes = |free: &BTreeMap<String, Value>| {
        let values: Vec<Value> = island
            .inputs
            .iter()
            .map(|input| input_value(free, &input.root, &input.steps))
            .collect();
        let pairs: Vec<(&Value, &_)> = values
            .iter()
            .zip(island.inputs.iter().map(|input| &input.machine))
            .collect();
        encode(&pairs).expect("fits")
    };
    let free = inputs(31, 6, 4);
    let expected = engine(&free).expect("the engine settles");
    let mut bits = Vec::new();
    let fields = settle_fields();
    for motion in expected.as_list().expect("motions").iter() {
        for key in fields.iter().map(String::as_str) {
            let (tag, payload) = match motion.get(key).expect("field").clone() {
                Value::Int(i) => (1u64, i as u64),
                Value::Number(n) => (0u64, n.to_bits()),
                other => panic!("{other}"),
            };
            bits.extend_from_slice(&tag.to_le_bytes());
            bits.extend_from_slice(&payload.to_le_bytes());
        }
    }
    let mut trapping = inputs(3, 6, 1);
    let mut rigs = trapping["rigs"].as_boxed_list().expect("rigs").to_vec();
    rigs[1] = record(vec![
        ("fixed", Value::Bool(false)),
        ("r", Value::Number(1.0)),
        (
            "adj",
            Value::array(vec![record(vec![
                ("i", Value::Int(1)),
                ("o", Value::Number(0.5)),
                ("d", Value::Number(1.0)),
                ("s", Value::Number(1.0)),
            ])]),
        ),
        ("peers", Value::array(vec![])),
        ("pulls", Value::array(vec![])),
        ("boxes", Value::array(vec![])),
    ]);
    trapping.insert("rigs".to_string(), Value::array(rigs));
    let plus = plus_island();
    let mut specs = specs;
    specs.push(plus.0);
    std::fs::write(dir.join("island-plus.bin"), plus.1).expect("writes");
    std::fs::write(
        dir.join("islands.json"),
        serde_json::to_string(&specs).expect("writes"),
    )
    .expect("writes");
    std::fs::write(dir.join("island-settles.bin"), bytes(&free)).expect("writes");
    std::fs::write(dir.join("island-settled.bin"), bits).expect("writes");
    std::fs::write(dir.join("island-traps.bin"), bytes(&trapping)).expect("writes");
}

/// Prints the fingerprint, operator and length of each effect `let` value named `settled` in the client program at
/// `ISLAND_PROGRAM`, read as the kernel reads it, beside the keys the compiler gives that program.
#[test]
#[ignore = "tool: prints the settled fingerprints of a client program"]
fn print_the_settled_fingerprints_of_a_client_program() {
    let path = std::env::var("ISLAND_PROGRAM").expect("ISLAND_PROGRAM");
    let bytes = std::fs::read(&path).expect("reads");
    let program = orbital_core_base::json_value::program_from_json(&bytes).expect("a program");
    let json = serde_json::to_value(&program).expect("writes");
    let mut found = Vec::new();
    collect_bound(&json, "settled", &mut found);
    for value in found {
        let source: orbital_core_base::schema::SExpression =
            serde_json::from_value(value).expect("an expression");
        let head = match &source {
            orbital_core_base::schema::SExpression::Array(items) => {
                format!("{:?}/{}", items.first(), items.len())
            }
            other => format!("{other:?}"),
        };
        println!(
            "kernel-held {} {head}",
            orbital_core_base::schema::expression_fingerprint(&source).expect("hashes")
        );
    }
    for spec in islands_of(&program) {
        println!(
            "compiled-from-client-program {} {}/{}",
            spec.key, spec.head, spec.arity
        );
    }
}

fn collect_bound(json: &serde_json::Value, name: &str, out: &mut Vec<serde_json::Value>) {
    match json {
        serde_json::Value::Array(items) => {
            if items.first().and_then(|head| head.as_str()) == Some("let") {
                if let Some(pairs) = items.get(1).and_then(|pairs| pairs.as_array()) {
                    for pair in pairs {
                        if pair.get(0).and_then(|n| n.as_str()) == Some(name) {
                            out.extend(pair.get(1).cloned());
                        }
                    }
                }
            }
            items.iter().for_each(|item| collect_bound(item, name, out));
        }
        serde_json::Value::Object(fields) => fields
            .values()
            .for_each(|value| collect_bound(value, name, out)),
        _ => {}
    }
}

/// Reads the resolved program at `ISLAND_SOURCE` (a compile's `resolved.orb`) and prints, for each effect `let` value named
/// `settled`, its fingerprint and whether it compiles to an island or why not.
#[test]
#[ignore = "tool: prints why each settle loop compiles or not"]
fn print_why_each_settle_loop_of_a_program_compiles_or_not() {
    let path = std::path::PathBuf::from(std::env::var("ISLAND_SOURCE").expect("ISLAND_SOURCE"));
    let mut schema =
        orbital_core_base::json_value::program_from_json(&std::fs::read(&path).expect("reads"))
            .expect("a resolved program");
    orbital_core_eval::link::normalize_fn_shapes(&mut schema);
    for (at, source, lowered, trace) in
        orbital_compiler::phases::validation::effect::step_units(&schema)
    {
        let json = serde_json::to_value(&source).expect("writes");
        let mut found = Vec::new();
        collect_bound(&json, "settled", &mut found);
        if found.is_empty() {
            continue;
        }
        let settled: orbital_core_base::schema::SExpression =
            serde_json::from_value(found[0].clone()).expect("an expression");
        let key = orbital_core_base::schema::expression_fingerprint(&settled).expect("hashes");
        let lowered_value = super::step_typing::bound_value(&lowered, "settled").expect("lowered");
        let outcome = orbital_core_base::ir::step::lower_step_typed(
            lowered_value,
            &orbital_core_base::ir::step::lower::RootLayouts::default(),
            &orbital_core_base::ir::step::lower::table_mode,
            &orbital_core_eval::evaluator::operators::operand_read,
            &trace,
        )
        .map_err(|refusal| format!("{refusal:?}"))
        .and_then(|module| compile_island_of(&schema, &module).map(|_| "compiles".to_string()));
        let numbers: Vec<usize> = at
            .split(|c: char| !c.is_ascii_digit())
            .filter(|n| !n.is_empty())
            .map(|n| n.parse().expect("an index"))
            .collect();
        let owner = match &schema.orbitals[numbers[0]].traits[numbers[1]] {
            orbital_core_base::schema::TraitReference::Inline(definition) => {
                definition.name.clone()
            }
            _ => "?".to_string(),
        };
        let lets: Vec<String> = settled_names(&json);
        println!(
            "{} {owner} {at} lets={lets:?}: {}",
            &key[..12],
            outcome.unwrap_or_else(|e| format!("refused: {}", &e[..e.len().min(160)]))
        );
    }
}

fn settled_names(json: &serde_json::Value) -> Vec<String> {
    match json {
        serde_json::Value::Array(items)
            if items.first().and_then(|head| head.as_str()) == Some("let") =>
        {
            items
                .get(1)
                .and_then(|pairs| pairs.as_array())
                .map(|pairs| {
                    pairs
                        .iter()
                        .filter_map(|pair| pair.get(0).and_then(|n| n.as_str()).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

/// The kernel's walk to the settle loop: each enclosing `let`'s bindings evaluated in order into the context, as
/// `exec_effect_expr` does, from the request's payload.
fn walked_to_settled(
    program: &orbital_core_base::schema::OrbitalSchema,
    payload: Value,
) -> (
    orbital_core_base::schema::SExpression,
    orbital_core_eval::evaluator::context::BindingContext,
) {
    use orbital_core_base::schema::SExpression;
    let json: serde_json::Value = serde_json::to_value(program).expect("writes");
    let mut found = Vec::new();
    find_let_binding(&json, "ids", &mut found);
    let mut node: SExpression = serde_json::from_value(found.remove(0)).expect("an expression");
    let mut ctx = BindingContextBuilder::new().payload(payload).build();
    loop {
        let SExpression::Array(items) = node.clone() else {
            panic!("a let")
        };
        let Some(SExpression::Array(bindings)) = items.get(1) else {
            panic!("bindings")
        };
        for binding in bindings.iter() {
            let SExpression::Array(pair) = binding else {
                panic!("a pair")
            };
            let (Some(SExpression::String(name)), Some(value)) = (pair.first(), pair.get(1)) else {
                panic!("name, value")
            };
            if name.as_str() == "settled" {
                return (value.clone(), ctx);
            }
            let evaluated =
                orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(value, &ctx)).expect("evaluates");
            let mut child = ctx.child();
            child.set_local(name, evaluated);
            ctx = child;
        }
        node = items[2..].iter().find(|item| matches!(item, SExpression::Array(inner) if matches!(inner.first(), Some(SExpression::String(head)) if head.as_str() == "let"))).cloned().expect("a nested let");
    }
}

fn find_let_binding(json: &serde_json::Value, name: &str, out: &mut Vec<serde_json::Value>) {
    if let serde_json::Value::Array(items) = json {
        if items.first().and_then(|head| head.as_str()) == Some("let")
            && items
                .get(1)
                .and_then(|pairs| pairs.as_array())
                .is_some_and(|pairs| {
                    pairs
                        .iter()
                        .any(|pair| pair.get(0).and_then(|n| n.as_str()) == Some(name))
                })
        {
            out.push(json.clone());
        }
        items
            .iter()
            .for_each(|item| find_let_binding(item, name, out));
    } else if let serde_json::Value::Object(fields) = json {
        fields
            .values()
            .for_each(|value| find_let_binding(value, name, out));
    }
}

#[test]
fn a_layout_request_of_a_grouped_graph_settles_on_its_island_as_evaluation_would() {
    orbital_core_eval::evaluator::islands::tier_every_list_at_once();
    let runs = installed();
    let payload: Value = orbital_core_base::json_value::from_json_str(include_str!(
        "../fixtures/island-graph-force-request.json"
    ))
    .expect("a payload");
    let (source, ctx) = walked_to_settled(&force_sim_schema(), payload);
    let got = orbital_core_eval::evaluator::Evaluator::new()
        .evaluate(&source, &ctx)
        .expect("answers");
    let expected = orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&source, &ctx)).expect("evaluates");
    orbital_core_eval::evaluator::islands::uninstall();
    assert!(same(&expected, &got));
    assert_eq!(runs.get(), 1);
}

#[test]
fn a_host_holding_the_program_as_shipped_with_its_keys_sorted_still_settles_on_the_island() {
    orbital_core_eval::evaluator::islands::tier_every_list_at_once();
    let runs = installed();
    let shipped = orbital_core_base::value_serialize::to_canonical_value(&force_sim_schema())
        .expect("writes");
    let text = orbital_core_base::json_value::value_json_string_with_defs(&shipped);
    let held = orbital_core_base::json_value::program_from_json(text.as_bytes()).expect("reads");
    let payload: Value = orbital_core_base::json_value::from_json_str(include_str!(
        "../fixtures/island-graph-force-request.json"
    ))
    .expect("a payload");
    let (source, ctx) = walked_to_settled(&held, payload);
    let got = orbital_core_eval::evaluator::Evaluator::new()
        .evaluate(&source, &ctx)
        .expect("answers");
    let expected = orbital_core_eval::evaluator::islands::walking(|| orbital_core_eval::evaluator::eval_expr(&source, &ctx)).expect("evaluates");
    orbital_core_eval::evaluator::islands::uninstall();
    assert!(
        same_in_order(&expected, &got),
        "evaluation {expected}\nisland {got}"
    );
    assert_eq!(runs.get(), 1);
}

