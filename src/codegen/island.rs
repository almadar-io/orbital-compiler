//! The browser's compiled tier (P-039 phase 2, G-CROSS-1212): a typed step module whose values are numbers, booleans,
//! records and lists of those, compiled to a WebAssembly module of the island contract
//! (`orbital_core_base::ir::step::island`). A shape pass gives every value its machine shape, tracking the run-time
//! int or float tag of each number; the code pass then writes each step function as a wasm function. The island
//! answers what the step engine answers or traps, and the kernel then evaluates the expression itself; what this
//! pass cannot prove exact is refused, never approximated.

use orbital_core_base::schema::OrbitalSchema;
pub use orbital_core_codegen::policy::{compile_island_of, hot_loops_of, islands_of, HotLoop};
pub use orbital_core_codegen::{compile_island, Island, Refused};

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
