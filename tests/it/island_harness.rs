//! The shared pieces of the island tests: the seeded generator, the bit-exact comparison, and the wasmi host that
//! runs an island with the kernel's own imports.

use orbital_core_base::ir::expr::OirBindingRoot;
use orbital_core_base::ir::layout::PathStep;
use orbital_core_base::ir::step::island::{decode, encode, IslandCall, ANSWER};
use orbital_core_base::value::Value;
use orbital_compiler::island::Island;
use std::collections::BTreeMap;

pub(crate) struct Seed(pub(crate) u64);

impl Seed {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    pub(crate) fn number(&mut self, scale: f64) -> Value {
        if self.below(3) == 0 {
            Value::Int(self.below(scale as u64) as i64)
        } else {
            Value::Number((self.below(10_000) as f64 / 10_000.0) * scale)
        }
    }
}

pub(crate) fn input_value(free: &BTreeMap<String, Value>, root: &OirBindingRoot, steps: &[PathStep]) -> Value {
    let (name, rest) = match (root, steps) {
        (OirBindingRoot::Local(name), rest) => (name.clone(), rest),
        (OirBindingRoot::Payload, [PathStep::Key { key }, rest @ ..]) => (key.clone(), rest),
        other => panic!("an input the test does not give: {other:?}"),
    };
    let mut value = free.get(&name).unwrap_or_else(|| panic!("no value for {name}")).clone();
    for step in rest {
        let PathStep::Key { key } = step else { panic!("an input path the test does not give: {step:?}") };
        value = value.as_object().and_then(|fields| fields.get(key.as_str()).cloned()).unwrap_or(Value::Null);
    }
    value
}

/// The kernel imports an island links: `pow`, and `call`, which applies an operator through the walker's own
/// `apply_values` and writes its answer where the island's `alloc` puts it (EXEC-EVAL-14).
pub(crate) fn kernel_linker(engine: &wasmi::Engine, calls: Vec<IslandCall>, meter: Option<std::sync::Arc<orbital_core_eval::evaluator::steps::StepMeter>>) -> Result<wasmi::Linker<()>, wasmi::Error> {
    let mut linker = wasmi::Linker::<()>::new(engine);
    linker.func_wrap("kernel", "pow", |a: f64, b: f64| -> f64 { orbital_core_eval::evaluator::islands::pow(a, b) })?;
    linker.func_wrap("kernel", "call", move |mut caller: wasmi::Caller<'_, ()>, index: i32, args: i32| -> i32 {
        let answered = (|| {
            let call = calls.get(usize::try_from(index).ok()?)?;
            let memory = caller.get_export("memory")?.into_memory()?;
            let alloc = caller.get_export("alloc")?.into_func()?.typed::<i32, i32>(&caller).ok()?;
            let value = orbital_core_eval::evaluator::islands::call_value(memory.data(&caller), call, args as u32, meter.as_ref())?.ok()?;
            let (origin, bytes) = orbital_core_eval::evaluator::islands::answer_bytes(&value, call, &mut |size| {
                alloc.call(&mut caller, size as i32).ok().map(|at| at as u32)
            })?;
            memory.write(&mut caller, origin as usize, &bytes).ok()?;
            Some(origin as i32)
        })();
        answered.unwrap_or(0)
    })?;
    Ok(linker)
}

/// `source` evaluated on the walker alone: no island answers in `ctx` (the reference a compiled run is held to).
pub(crate) fn walked(source: &orbital_core_base::schema::sexpr::SExpression, ctx: &orbital_core_eval::evaluator::context::BindingContext) -> orbital_core_eval::evaluator::EvalResult {
    let mut ctx = ctx.child();
    ctx.set_walk_only(true);
    orbital_core_eval::evaluator::eval_expr(source, &ctx)
}

/// How many times the watched island ran, shared by the runner and the test that reads it.
#[derive(Clone, Default)]
pub(crate) struct Runs(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl Runs {
    pub(crate) fn get(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn bump(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

const STEPS: u64 = i64::MAX as u64;

pub(crate) fn run(island: &Island, free: &BTreeMap<String, Value>) -> Result<Value, String> {
    run_counted(island, free).map(|(value, _)| value)
}

/// The steps the walker takes to evaluate `source` with `free` as locals.
pub(crate) fn walker_steps(source: &orbital_core_base::schema::sexpr::SExpression, free: &BTreeMap<String, Value>) -> u64 {
    let mut builder = orbital_core_eval::evaluator::context::BindingContextBuilder::new();
    for (name, value) in free {
        builder = builder.local(name, value.clone());
    }
    let mut ctx = builder.build();
    let meter = orbital_core_eval::evaluator::steps::StepMeter::new();
    ctx.set_step_meter(std::sync::Arc::clone(&meter));
    let unit = meter.enter(1_000_000_000, "Island", "TEST");
    walked(source, &ctx).expect("evaluates");
    unit.used()
}

pub(crate) fn run_counted(island: &Island, free: &BTreeMap<String, Value>) -> Result<(Value, u64), String> {
    let values: Vec<Value> = island
        .inputs
        .iter()
        .map(|input| input_value(free, &input.root, &input.steps))
        .collect();
    let pairs: Vec<(&Value, &_)> = values
        .iter()
        .zip(island.inputs.iter().map(|input| &input.machine))
        .collect();
    let bytes = encode(&pairs).ok_or("an input does not fit its shape")?;
    let meter = orbital_core_eval::evaluator::steps::StepMeter::new();
    let unit = meter.enter(1_000_000_000, "Island", "TEST");
    let engine = wasmi::Engine::default();
    let module = wasmi::Module::new(&engine, &island.wasm[..]).map_err(|e| e.to_string())?;
    let mut store = wasmi::Store::new(&engine, ());
    let linker = kernel_linker(&engine, island.calls.clone(), Some(std::sync::Arc::clone(&meter))).map_err(|e| e.to_string())?;
    let instance = linker
        .instantiate(&mut store, &module)
        .and_then(|pre| pre.start(&mut store))
        .map_err(|e| e.to_string())?;
    let memory = instance.get_memory(&store, "memory").ok_or("no memory")?;
    let pages = (bytes.len() as u64).div_ceil(65536);
    let have = memory.size(&store) as u64;
    if pages > have {
        memory
            .grow(&mut store, (pages - have) as u32)
            .map_err(|e| e.to_string())?;
    }
    memory
        .write(&mut store, 0, &bytes)
        .map_err(|e| e.to_string())?;
    let run = instance
        .get_typed_func::<i32, i32>(&store, "run")
        .map_err(|e| e.to_string())?;
    let steps = instance.get_global(&store, "steps_left").ok_or("no steps_left")?;
    steps.set(&mut store, wasmi::Val::I64(STEPS as i64)).map_err(|e| e.to_string())?;
    run.call(&mut store, bytes.len().next_multiple_of(8) as i32)
        .map_err(|e| format!("trap: {e}"))?;
    let used = match steps.get(&store) {
        wasmi::Val::I64(after) => STEPS - after as u64,
        _ => return Err("steps_left is not an i64".to_string()),
    };
    let data = memory.data(&store);
    let at = u32::from_le_bytes(
        data[ANSWER as usize..ANSWER as usize + 4]
            .try_into()
            .expect("a word"),
    );
    let value = decode(data, at, &island.output).ok_or_else(|| "the answer does not decode".to_string())?;
    Ok((value, used + unit.used()))
}

/// The island run natively by wasmtime (the runner native hosts install), compiled once per island.
pub(crate) struct Native(orbital_core_tier::WasmtimeRunner);

impl Native {
    pub(crate) fn of(island: &Island) -> Result<Self, String> {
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
        orbital_core_tier::WasmtimeRunner::new(&[spec]).map(Native)
    }

    pub(crate) fn run(&self, island: &Island, free: &BTreeMap<String, Value>) -> Result<Value, String> {
        self.run_counted(island, free).map(|(value, _)| value)
    }

    /// The steps the island uses when it is given `left`, or `None` when it traps.
    pub(crate) fn run_within(&self, island: &Island, free: &BTreeMap<String, Value>, left: u64) -> Option<u64> {
        use orbital_core_eval::evaluator::islands::IslandRunner;
        let values: Vec<Value> = island.inputs.iter().map(|input| input_value(free, &input.root, &input.steps)).collect();
        let pairs: Vec<(&Value, &_)> = values.iter().zip(island.inputs.iter().map(|input| &input.machine)).collect();
        let bytes = encode(&pairs)?;
        self.0.run("island", &bytes, left, None).map(|(_, used)| used)
    }

    pub(crate) fn run_counted(&self, island: &Island, free: &BTreeMap<String, Value>) -> Result<(Value, u64), String> {
        use orbital_core_eval::evaluator::islands::IslandRunner;
        let values: Vec<Value> = island.inputs.iter().map(|input| input_value(free, &input.root, &input.steps)).collect();
        let pairs: Vec<(&Value, &_)> = values.iter().zip(island.inputs.iter().map(|input| &input.machine)).collect();
        let bytes = encode(&pairs).ok_or("an input does not fit its shape")?;
        let meter = orbital_core_eval::evaluator::steps::StepMeter::new();
        let unit = meter.enter(1_000_000_000, "Island", "TEST");
        let (memory, used) = self.0.run("island", &bytes, STEPS, Some(&meter)).ok_or("trap")?;
        let at = u32::from_le_bytes(memory[ANSWER as usize..ANSWER as usize + 4].try_into().expect("a word"));
        let value = decode(&memory, at, &island.output).ok_or_else(|| "the answer does not decode".to_string())?;
        Ok((value, used + unit.used()))
    }
}

pub(crate) fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan())
        }
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.view().iter().zip(y.view().iter()).all(|(p, q)| same(&p, &q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, p)| y.get(k.as_str()).is_some_and(|q| same(p, q)))
        }
        _ => a == b,
    }
}

/// `same`, and every record's fields in the same order.
pub(crate) fn same_in_order(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.view().iter().zip(y.view().iter()).all(|(p, q)| same_in_order(&p, &q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|((k, p), (l, q))| k == l && same_in_order(p, q))
        }
        _ => same(a, b),
    }
}

pub(crate) struct Wasmi {
    pub(crate) modules: BTreeMap<String, (Vec<u8>, Vec<IslandCall>)>,
    pub(crate) runs: Runs,
    pub(crate) watched: Option<String>,
}

impl orbital_core_eval::evaluator::islands::IslandRunner for Wasmi {
    fn run(&self, key: &str, input: &[u8], steps_left: u64, meter: Option<&std::sync::Arc<orbital_core_eval::evaluator::steps::StepMeter>>) -> Option<(Vec<u8>, u64)> {
        if self.watched.as_deref() == Some(key) {
            self.runs.bump();
        }
        let engine = wasmi::Engine::default();
        let (wasm, calls) = self.modules.get(key)?;
        let module = wasmi::Module::new(&engine, &wasm[..]).ok()?;
        let mut store = wasmi::Store::new(&engine, ());
        let linker = kernel_linker(&engine, calls.clone(), meter.cloned()).ok()?;
        let instance = linker
            .instantiate(&mut store, &module)
            .ok()?
            .start(&mut store)
            .ok()?;
        let memory = instance.get_memory(&store, "memory")?;
        let pages = (input.len() as u64).div_ceil(65536);
        let have = memory.size(&store) as u64;
        if pages > have {
            memory.grow(&mut store, (pages - have) as u32).ok()?;
        }
        memory.write(&mut store, 0, input).ok()?;
        let run = instance.get_typed_func::<i32, i32>(&store, "run").ok()?;
        let steps = instance.get_global(&store, "steps_left")?;
        steps.set(&mut store, wasmi::Val::I64(steps_left as i64)).ok()?;
        run.call(&mut store, input.len().next_multiple_of(8) as i32)
            .ok()?;
        let top = match instance.get_global(&store, "heap")?.get(&store) {
            wasmi::Val::I32(top) => top as usize,
            _ => return None,
        };
        let after = match steps.get(&store) {
            wasmi::Val::I64(after) => after as u64,
            _ => return None,
        };
        Some((memory.data(&store)[..top].to_vec(), steps_left.checked_sub(after)?))
    }
}
