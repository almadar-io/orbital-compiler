//! The browser's compiled tier (P-039 phase 2, G-CROSS-1212): a typed step module whose values are numbers, booleans,
//! records and lists of those, compiled to a WebAssembly module of the island contract
//! (`orbital_core_base::ir::step::island`). A shape pass gives every value its machine shape, tracking the run-time
//! int or float tag of each number; the code pass then writes each step function as a wasm function. The island
//! answers what the step engine answers or traps, and the kernel then evaluates the expression itself; what this
//! pass cannot prove exact is refused, never approximated.

pub use orbital_core_codegen::policy::{compile_island_of, islands_of};
pub use orbital_core_codegen::{compile_island, Island, Refused};
