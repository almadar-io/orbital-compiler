//! The operator side of the payload invariant. Owned by `orbital_core_eval::type_scope::produced_shape`.

pub(crate) use orbital_core_eval::type_scope::produced_shape::{
    produced_failure_payload, produced_message_payload, produced_oir, produced_payload,
};
#[cfg(test)]
pub(crate) use orbital_core_eval::type_scope::produced_shape::scalar_field;
