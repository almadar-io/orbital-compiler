//! Effect Validation
//!
//! Validates effects: call_service, set, fetch, emit, persist, etc.
//! Ported from `builder/packages/shared/src/orbitals/validation/effect-validator.ts`.

use super::{PageInitPayload, ValidationContext, ValidationResult};
use crate::embedded::ServiceRegistryData;
use orbital_core_base::schema::{EntityDefinition, OrbitalSchema, TraitDefinition};
use std::collections::{HashMap, HashSet};

mod browser_calls;
mod emit_declaration;
mod expected_types;
pub use expected_types::{expected_models, expected_types};
pub use orbital_core_eval::type_scope::expr_types::{expression_narrowings, expression_types, step_traces, step_units, step_units_where};
mod cast;
mod fetch;
mod keyed_call;
mod operator_args;
mod option_since;
mod set;
mod typed_args;
mod utils;

pub(crate) use browser_calls::{validate_browser_calls, validate_dispatch_residence};
#[cfg(test)]
pub(crate) use emit_declaration::validate_effect;
pub(crate) use emit_declaration::{collect_declared_emits, nested_effects, scope_let_locals};
pub(crate) use fetch::{parse_fetch_include_literals, resolve_fetch_include_field};
pub(crate) use operator_args::{validate_operator_arg_types, validate_operator_arg_types_under};
pub(crate) use set::{
    expr_return_incompatible_given, expr_return_incompatible_in_ctx,
    validate_set_required_field_from_optional_knob, validate_set_return_type,
    validate_set_value_type, BindingTypes, EntityFieldMeta, ExprReturnCtx,
};
pub(crate) use typed_args::needs_declaration;
pub use typed_args::record_declared_shapes;
pub use utils::effect_operators;
pub(crate) use utils::persist_entity_index;

pub(crate) use orbital_core_eval::type_scope::trait_scopes::{GuaranteedPayloads, TraitScopes};
#[cfg(test)]
pub(crate) use orbital_core_eval::type_scope::trait_scopes::{
    binding_types, collect_per_event_payload_field_types, collect_per_event_payload_shapes,
};

/// Validate all effects in a schema
pub fn validate_all_effects(schema: &OrbitalSchema, ctx: &mut ValidationContext) {
    // Validate effects in orbital inline traits
    // Note: Traits are now only defined inline within orbitals, not at schema level.
    let guaranteed = GuaranteedPayloads::new();
    let declared = orbital_core_eval::type_scope::declared_types::DeclaredTypes::new(schema);
    for (trait_def, path) in super::inline_traits(schema) {
        let result = validate_trait_effects(
            schema,
            trait_def,
            &path,
            &ctx.entity_names,
            &ctx.entity_definitions,
            &ctx.service_names,
            &ctx.page_init_payloads,
            &ctx.service_registry,
            &guaranteed,
            &declared,
        );
        ctx.merge(result);
    }
    ctx.merge(validate_browser_calls(schema));
    ctx.merge(validate_dispatch_residence(schema, &ctx.entity_definitions));
}

/// Validate all effects in a trait definition
pub fn validate_trait_effects(
    schema: &OrbitalSchema,
    trait_def: &TraitDefinition,
    path: &str,
    known_entities: &HashSet<String>,
    entity_definitions: &HashMap<String, EntityDefinition>,
    known_services: &HashSet<String>,
    page_init_payloads: &HashMap<String, PageInitPayload>,
    service_registry: &ServiceRegistryData,
    guaranteed: &GuaranteedPayloads,
    declared: &orbital_core_eval::type_scope::declared_types::DeclaredTypes<'_>,
) -> ValidationResult {
    let mut result = ValidationResult::new();

    // Collect declared emits for this trait
    let declared_emits = collect_declared_emits(trait_def);

    // SET-EMITS-PAYLOAD backstop inputs: the linked entity's field types and
    // the trait's declared payload field types. Both are `{ name -> type }`
    // maps over the lowercase primitive vocabulary. Payload types come from
    // the typed `emits[].payload_schema`; listens carry payload field NAMES
    // (via `payload_mapping`) but no declared types, so they cannot seed a
    // type-comparison entry — the check fires only where a declared type
    // exists on both sides.
    let scopes = TraitScopes::with_declared(schema, trait_def, entity_definitions, guaranteed, declared);
    let entity_field_types = &scopes.entity_field_types;
    let payload_field_types = &scopes.payload_field_types;
    let tick_types = &scopes.tick_types;

    // Validate effects in transitions — scope payload types to the trigger event
    // so `?result` resolves against the correct event's payload schema.
    for (i, transition) in trait_def.state_machine.transitions.iter().enumerate() {
        let scoped_payload = scopes.payload_for(&transition.event);
        let scoped_shapes = scopes.types_for(schema, trait_def, &transition.event);
        if let Some(guard) = &transition.guard {
            result.merge(set::validate_comparison_operands(
                guard,
                &format!("{}.stateMachine.transitions[{}].guard", path, i),
                &entity_field_types,
                &scoped_payload,
            ));
            result.merge(validate_operator_arg_types(
                guard,
                &format!("{}.stateMachine.transitions[{}].guard", path, i),
                &entity_field_types,
                &scoped_payload,
                &scoped_shapes,
                Some(schema),
            ));
        }
        if let Some(effects) = &transition.effects {
            for (j, effect) in effects.iter().enumerate() {
                let effect_path =
                    format!("{}.stateMachine.transitions[{}].effects[{}]", path, i, j);
                let effect_result = emit_declaration::validate_effect_in(
                    effect,
                    &effect_path,
                    known_entities,
                    entity_definitions,
                    known_services,
                    page_init_payloads,
                    service_registry,
                    Some(&declared_emits),
                    &entity_field_types,
                    &scoped_payload,
                    &scoped_shapes.payload,
                    Some(schema),
                    Some(&scoped_shapes),
                    transition.guard.as_ref(),
                );
                result.merge(effect_result);

                result.merge(set::validate_comparison_operands(
                    effect,
                    &effect_path,
                    &entity_field_types,
                    &scoped_payload,
                ));
                result.merge(validate_operator_arg_types_under(
                    effect,
                    transition.guard.as_ref(),
                    &effect_path,
                    &entity_field_types,
                    &scoped_payload,
                    &scoped_shapes,
                    Some(schema),
                ));

                result.merge(validate_set_required_field_from_optional_knob(
                    effect,
                    &effect_path,
                    &trait_def.name,
                    &entity_field_types,
                ));
            }
        }
    }

    // Validate effects in ticks
    if let Some(ticks) = &trait_def.ticks {
        for (i, tick) in ticks.iter().enumerate() {
            if let Some(guard) = &tick.guard {
                result.merge(validate_operator_arg_types(
                    guard,
                    &format!("{}.ticks[{}].guard", path, i),
                    &entity_field_types,
                    &payload_field_types,
                    &tick_types,
                    Some(schema),
                ));
            }
            for (j, effect) in tick.effects.iter().enumerate() {
                let effect_path = format!("{}.ticks[{}].effects[{}]", path, i, j);
                let effect_result = emit_declaration::validate_effect_in(
                    effect,
                    &effect_path,
                    known_entities,
                    entity_definitions,
                    known_services,
                    page_init_payloads,
                    service_registry,
                    Some(&declared_emits),
                    &entity_field_types,
                    &payload_field_types,
                    &tick_types.payload,
                    Some(schema),
                    Some(&tick_types),
                    tick.guard.as_ref(),
                );
                result.merge(effect_result);

                result.merge(set::validate_comparison_operands(
                    effect,
                    &effect_path,
                    &entity_field_types,
                    &payload_field_types,
                ));
                result.merge(validate_operator_arg_types_under(
                    effect,
                    tick.guard.as_ref(),
                    &effect_path,
                    &entity_field_types,
                    &payload_field_types,
                    &tick_types,
                    Some(schema),
                ));

                result.merge(validate_set_required_field_from_optional_knob(
                    effect,
                    &effect_path,
                    &trait_def.name,
                    &entity_field_types,
                ));
            }
        }
    }

    result
}

/// Information about a declared emit
#[derive(Clone)]
pub(crate) struct DeclaredEmit {
    #[allow(dead_code)] // collected + constructed by tests; not read by validators yet
    pub(crate) payload_fields: Vec<String>,
}

#[cfg(test)]
mod per_event_payload_tests {
    use orbital_core_base::json_value::{from_json_value};
    use super::*;

    fn listening_trait() -> orbital_core_base::schema::TraitDefinition {
        from_json_value(&serde_json::json!({
            "name": "Listener",
            "stateMachine": {
                "initial": "idle",
                "states": [{ "name": "idle" }],
                "events": [
                    { "key": "A", "payloadSchema": [{ "name": "id", "type": "string" }, { "name": "kind", "type": "string" }] },
                    { "key": "B", "payloadSchema": [{ "name": "id", "type": "string" }, { "name": "kind", "type": "number" }, { "name": "n", "type": "number" }] }
                ],
                "transitions": [
                    { "from": "idle", "event": "A", "to": "idle" },
                    { "from": "idle", "event": "B", "to": "idle" }
                ]
            },
            "emits": []
        }))
        .expect("fixture deserializes")
    }

    #[test]
    fn an_orbital_knob_with_no_default_reads_optional_and_a_defaulted_one_its_declared_type() {
        use orbital_core_base::ir::OirType;
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "App",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "config": {
                    "host": { "type": "string", "nullable": false },
                    "port": { "type": "number", "nullable": false, "default": 80 }
                },
                "traits": [{
                    "name": "T",
                    "config": { "own": { "type": "boolean", "nullable": false, "default": true } },
                    "stateMachine": { "initial": "idle", "states": [{ "name": "idle" }], "transitions": [] },
                    "emits": []
                }]
            }]
        }))
        .expect("fixture deserializes");
        let (trait_def, _) = crate::phases::validation::inline_traits(&schema)
            .next()
            .expect("one inline trait");
        let types = binding_types(trait_def, &schema, HashMap::new(), &HashMap::new());
        assert_eq!(
            types.config.get("host"),
            Some(&OirType::optional(OirType::String)),
            "no default and no `!`: may be unset at a call site, so it reads optional (G-STD-498)"
        );
        assert_eq!(
            types.config.get("port"),
            Some(&OirType::Number),
            "control: a default types the same"
        );
        assert_eq!(
            types.config.get("own"),
            Some(&OirType::Boolean),
            "control: the trait's own knob"
        );
        assert_eq!(
            types.config.get("missing"),
            None,
            "control: an undeclared knob stays untyped"
        );
    }

    #[test]
    fn an_earlier_delivery_is_the_merge_of_the_listened_payloads() {
        use orbital_core_base::ir::OirType;
        let schema: OrbitalSchema =
            from_json_value(&serde_json::json!({ "name": "App", "orbitals": [] })).unwrap();
        let trait_def = listening_trait();
        let per_event = collect_per_event_payload_shapes(&trait_def, &schema);
        let types = binding_types(&trait_def, &schema, HashMap::new(), &per_event);
        let Some(OirType::Struct { fields, .. }) = types.prev_payload else {
            panic!("a trait that listens has a prior delivery payload");
        };
        let by_name = |name: &str| {
            fields
                .iter()
                .find(|f| f.name == name)
                .map(|f| f.field_type.clone())
        };
        assert_eq!(
            by_name("id"),
            Some(OirType::String),
            "declared by both with one type"
        );
        assert_eq!(
            by_name("n"),
            Some(OirType::optional(OirType::Number)),
            "declared by one of two"
        );
        assert_eq!(
            by_name("kind"),
            None,
            "control: declared with two types, so it has none"
        );
        let silent = binding_types(&listening_trait(), &schema, HashMap::new(), &HashMap::new());
        assert!(
            silent.prev_payload.is_none(),
            "control: events with no declared payload give none"
        );
    }

    /// An inbound event declared via `listens { EVENT { field : type } }`
    /// lowers onto `stateMachine.events[].payloadSchema`. Its type must win
    /// for that event, even when an UNRELATED emit declares a same-named
    /// field with a different type — resolving `?value` against the emit was
    /// a false ORB_X_SET_VALUE_TYPE_MISMATCH on every writeback in the trait.
    #[test]
    fn inbound_event_payload_wins_over_same_named_emit_field() {
        let trait_def: orbital_core_base::schema::TraitDefinition = from_json_value(&serde_json::json!({
                "name": "SvcTrait",
                "stateMachine": {
                    "initial": "idle",
                    "states": [{ "name": "idle" }],
                    "events": [
                        { "key": "SET_KEY", "payloadSchema": [{ "name": "value", "type": "string" }] }
                    ],
                    "transitions": []
                },
                "emits": [
                    { "event": "GetDone", "payloadSchema": [{ "name": "value", "type": "Map<string,string>" }] }
                ]
            }))
        .expect("fixture deserializes");

        let per_event = collect_per_event_payload_field_types(&trait_def);
        assert_eq!(
            per_event
                .get("SET_KEY")
                .and_then(|f| f.get("value"))
                .map(String::as_str),
            Some("string"),
            "SET_KEY's own declared payload must type its `?value`"
        );
        assert_eq!(
            per_event
                .get("GetDone")
                .and_then(|f| f.get("value"))
                .map(String::as_str),
            Some("Map<string,string>"),
            "the emit keeps its own payload type"
        );
    }
}
