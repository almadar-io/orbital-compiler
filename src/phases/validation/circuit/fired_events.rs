//! Schema-wide reachability of an event. Owned by `orbital_core_eval::type_scope::fired_events`.

pub(crate) use orbital_core_eval::type_scope::fired_events::{
    collect_schema_fired_events, trait_has_dynamic_event_prop_binding,
};
#[cfg(test)]
pub(crate) use orbital_core_eval::type_scope::fired_events::FiredEvents;
