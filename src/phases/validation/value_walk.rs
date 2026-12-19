//! The registry-backed value-source walk. Owned by `orbital_core_eval::type_scope::value_walk`.

pub(crate) use orbital_core_eval::type_scope::value_walk::all_sources;
#[cfg(test)]
pub(crate) use orbital_core_eval::type_scope::value_walk::live_sources;
