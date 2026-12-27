//! SExpression / payload identifier rewriting and config-binding substitution.

use super::InlineError;
use orbital_core_eval::link::overrides::{
    bind_unset_optional_knobs, coerce_trait_knob_conditions, declared_list_types, mark_config_literal_lists,
    record_config_provenance, rewrite_trait_config_bindings, without_callsite_captures, OverrideOutcome, SECRET_KNOB_TYPE,
};
#[cfg(test)]
use orbital_core_eval::link::overrides::{mark_literal_list_in_place, rewrite_config_bindings};
#[cfg(test)]
use orbital_core_eval::lower::strip_literal_list_marker;
use std::sync::Arc;
use orbital_core_base::schema::instantiate::{
    any_trait_expression, declares_a_shape, entity_text, rewrite_recorded_shapes, rewrite_trait_expressions,
    RecordedShapeMemo,
};
use orbital_core_eval::link::edit_linked;
#[cfg(test)]
use orbital_core_base::schema::instantiate::{rewrite_entity_field_paths, rewrite_identifiers, rewrite_payload_entity_refs};
#[cfg(test)]
use orbital_core_base::schema::SExpression;
use orbital_core_base::schema::{
    compose_nullability, ConfigField, EntityDefinition, EntityRef,
    FieldDefinition, FieldType, Orbital, PayloadField, TraitDefinition,
    TraitReference,
};
use std::collections::{BTreeMap, HashMap, HashSet};

pub(crate) fn apply_inline_config_defaults(
    trait_def: &mut TraitDefinition,
) -> OverrideOutcome {
    let Some(declared) = trait_def.config.as_ref() else {
        return OverrideOutcome::default();
    };
    let mut effective_config: orbital_core_base::schema::SObject =
        orbital_core_base::schema::SObject::new();
    let mut trait_knobs: HashSet<String> = HashSet::new();
    for (k, field) in declared.iter() {
        if field.field_type == "trait" {
            trait_knobs.insert(k.clone());
        }
        if field.field_type == SECRET_KNOB_TYPE {
            continue;
        }
        if let Some(default) = field.default.as_ref() {
            let mut v = default.clone();
            mark_config_literal_lists(&mut v, field);
            effective_config.insert(k.as_str().into(), v);
        }
    }
    bind_unset_optional_knobs(declared, &mut effective_config);
    if effective_config.is_empty() {
        return OverrideOutcome::default();
    }
    // A `trait`-typed knob's raw value (a `@trait.<Name>` embed token, or
    // `Null` for the unbound `none` sentinel) has no meaning as a runtime
    // boolean, so resolve the CONDITION slot of every `(if|when
    // @config.<knob> ...)` to whether the knob is bound BEFORE the general
    // substitution below bakes the raw value into every other position
    // (correctly — e.g. a render-ui children entry). See
    // `coerce_trait_knob_conditions`'s doc comment for the full rationale.
    coerce_trait_knob_conditions(trait_def, &trait_knobs, &effective_config);
    let declared_types = declared_list_types(trait_def.config.as_ref(), &effective_config);
    let cfg = &effective_config;
    let mut outcome = OverrideOutcome { provenance: record_config_provenance(trait_def, cfg), ..Default::default() };
    if any_trait_expression(trait_def, |e| e.any_string(|t| t.contains("@config."))) {
        outcome.gated_os_uses = rewrite_trait_config_bindings(trait_def, &without_callsite_captures(cfg, |_| true), &declared_types);
    }
    // Standalone atom (no call site): `@config.<knob>` emit-name refs
    // resolve to the declared defaults collected above (Option B).
    orbital_core_eval::link::override_fold::resolve_config_ref_emit_names(trait_def, cfg);
    outcome
}

/// Increment 3-I (`docs/Almadar_LOLO.md` ~line 315/1387): monomorphize the
/// `(E : Entity)` type parameter on an event alias — `type X (E : Entity) =
/// Event { row : E }` — to the using trait's bound entity.
///
/// `orbital-lolo` lowers an unbound param reference in a payload position to
/// the sentinel string `"$E"` (`PayloadField.field_type`, `properties:
/// None`) so the registry `.orb` stays generic (one atom, any entity). Once a
/// trait's FINAL `linked_entity` is known (post rebind, post sibling-pull),
/// every sentinel field in `emits[].payload_schema` and
/// `state_machine.events[].payload_schema` — recursing into nested
/// `properties` — is replaced with `field_type: "object"`, `properties:
/// Some(<entity's fields as PayloadFields>)`.
///
/// `entity_def` is the trait's resolved `linked_entity` looked up in the
/// composed schema; `None` when the trait has no linked entity to
/// substitute — in that case the sentinel is left in place for the
/// defensive sweep (`ORB_T_UNRESOLVED_TYPE_PARAM`) to catch, UNLESS Increment
/// 3-II data resolves it instead (see below). Returns `true` if any sentinel
/// field was rewritten (unused by callers today; kept for future
/// diagnostics/tests to assert on).
///
/// Increment 3-II extension: when this trait's cloned body carries its own
/// declared `type_params` (a `(V : Type, ...)` header on the SOURCE atom) —
/// distinct from a 3-I alias's own single param, which never appears in
/// `type_params` — each declared param resolves independently:
///   - an explicit call-site arg (`trait_def.type_args["V"]`, stashed by
///     `phases::inline::trait::inline_traits` when the reference was
///     resolved) — a PRIMITIVE arg name substitutes a scalar `field_type`;
///     an ENTITY arg name (found in `entities_by_name`) substitutes
///     `field_type: "object"` + flattened `properties`, same shape an
///     Entity-kind default produces;
///   - no arg, `kind == "Entity"` — falls back to `entity_def` (the 3-I
///     default, unchanged);
///   - no arg, `kind == "Type"` (or any other kind) — no substitution; the
///     sentinel survives for the sweep, and is NOT defaulted to `entity_def`
///     even though `entity_def` may be `Some` (the 3-I unconditional default
///     applies only to sentinels with NO declared param — see below).
/// A sentinel whose name is NOT in `type_params` at all is the pre-existing
/// 3-I alias case: unconditionally defaults to `entity_def` exactly as
/// before, byte-for-byte.
/// `trait_def.type_args` is consumed (taken) and cleared here — it is a
/// transient carrier and never appears in a final emitted `.orb`.
///
/// Gap C: when a call-site arg is absent, the chain falls through — for
/// Entity-kind params, first to `entity_def` (the 3-I linked-entity default,
/// unchanged), then — for ANY kind, Entity included — to the param's own
/// declared `(name : Kind = <default>)` value, resolved through the SAME
/// `resolve_type_arg_value` vocabulary a call-site arg uses. Only then does
/// the sentinel survive unresolved for the sweep. This is what lets a
/// Type-kind param validate on the declaring atom's own (parameter-less)
/// self-test page.
#[cfg(test)]
pub(crate) fn resolve_type_param_sentinels(
    trait_def: &mut TraitDefinition,
    entity_def: Option<&EntityDefinition>,
    entities_by_name: &HashMap<String, EntityDefinition>,
    types_by_name: &BTreeMap<String, Vec<PayloadField>>,
) -> bool {
    try_resolve_type_param_sentinels(trait_def, entity_def, entities_by_name, types_by_name)
        .expect("every recorded shape closes")
}

/// [`resolve_type_param_sentinels`], refusing the program when a recorded shape reaches an entity or type whose
/// declared shape cannot be closed: the typed record over it would be checked against nothing.
pub(crate) fn try_resolve_type_param_sentinels(
    trait_def: &mut TraitDefinition,
    entity_def: Option<&EntityDefinition>,
    entities_by_name: &HashMap<String, EntityDefinition>,
    types_by_name: &BTreeMap<String, Vec<PayloadField>>,
) -> Result<bool, InlineError> {
    let trait_name = trait_def.name.clone();
    let mut unclosed: Option<InlineError> = None;
    let type_args = trait_def.type_args.take();
    let mut changed = type_args.is_some();
    let declared: Vec<orbital_core_base::schema::TraitTypeParamDef> =
        trait_def.type_params.clone().unwrap_or_default();
    let mut subs: HashMap<String, ParamSub> = HashMap::new();
    let mut declared_names: HashSet<String> = HashSet::new();
    for p in &declared {
        declared_names.insert(p.name.to_string());
        let arg_value = type_args.as_ref().and_then(|m| m.get(p.name.as_str()));
        let sub = match arg_value {
            Some(v) => resolve_type_arg_value(v, entities_by_name, types_by_name),
            None => p
                .default
                .as_deref()
                .and_then(|d| resolve_type_arg_value(d, entities_by_name, types_by_name))
                .or_else(|| (p.kind == "Entity").then(|| entity_def.map(|e| ParamSub::Entity(Box::new(e.clone())))).flatten()),
        };
        if let Some(sub) = sub {
            subs.insert(p.name.to_string(), sub);
        }
    }
    let bindings: orbital_core_base::collections::IndexMap<String, FieldDefinition> = subs
        .iter()
        .filter_map(|(name, sub)| param_sub_field(sub).map(|f| (name.clone(), f)))
        .collect();
    let declared_bindings: BTreeMap<String, orbital_core_base::ir::OirType> = subs
        .iter()
        .filter_map(|(name, sub)| {
            // A type argument with no shape is refused where its alias or entity is declared.
            let ty = match sub {
                ParamSub::Scalar(_) => orbital_core_base::ir::field_shape(bindings.get(name)?).ok()?,
                ParamSub::Struct(fields, _) => {
                    orbital_core_base::ir::types::declared_alias_shape(fields).ok()?
                }
                ParamSub::Entity(entity) => orbital_core_base::ir::OirType::Reference {
                    entity: entity.name.clone(),
                },
            };
            Some((name.clone(), ty))
        })
        .collect();
    let mut memo = RecordedShapeMemo::new();
    rewrite_trait_expressions(trait_def, declares_a_shape, &mut |expr| {
        changed |= rewrite_recorded_shapes(expr, &mut memo, &mut |shape| {
            let old = shape.clone();
            let root_variable = matches!(&shape.ty, orbital_core_base::ir::OirType::Var { name } if declared_bindings.contains_key(name.as_str()));
            shape.ty.substitute_type_vars(&declared_bindings);
            for ty in shape.named.values_mut() {
                ty.substitute_type_vars(&declared_bindings);
            }
            if root_variable {
                shape.name = match &shape.ty {
                    orbital_core_base::ir::OirType::Reference { entity } => Some(entity.clone()),
                    _ => None,
                };
            }
            let recorded = &shape.named;
            let failed_on = std::cell::RefCell::new(String::new());
            let closed = orbital_core_base::ir::types::DeclaredShape::with_resolver(
                shape.name.clone(),
                shape.ty.clone(),
                |name| {
                    let closed = if let Some(entity) = entities_by_name.get(name) {
                        orbital_core_base::ir::types::declared_alias_shape(&entity_fields_to_payload_fields(entity))
                            .map(Some)
                    } else if let Some(recorded) = recorded.get(name) {
                        Ok(Some(recorded.clone()))
                    } else {
                        types_by_name
                            .get(name)
                            .map(|fields| orbital_core_base::ir::types::declared_alias_shape(fields))
                            .transpose()
                    };
                    if closed.is_err() {
                        *failed_on.borrow_mut() = name.to_string();
                    }
                    closed
                },
            );
            let closed = match closed {
                Ok(closed) => closed,
                Err(error) => {
                    unclosed.get_or_insert_with(|| InlineError::EntityShapeUnclosed {
                        trait_name: trait_name.clone(),
                        shape: failed_on.take(),
                        reason: error.to_string(),
                        path: format!("traits[name={trait_name}]"),
                    });
                    return false;
                }
            };
            *shape = closed;
            *shape != old
        });
    });
    // `field r T`: the record a type variable stands for is the entity the call site binds it to.
    if let Some(config) = trait_def.config.as_mut() {
        let bind_record = |record: &mut Option<String>| {
            let bound = record
                .as_deref()
                .and_then(|text| text.strip_prefix('$'))
                .and_then(|name| match subs.get(name) {
                    Some(ParamSub::Entity(entity)) => Some(entity.name.clone()),
                    _ => None,
                });
            if let Some(name) = bound {
                *record = Some(name);
                true
            } else {
                false
            }
        };
        for knob in config.values_mut() {
            changed |= bind_record(&mut knob.record);
            if let Some(items) = knob.items.as_deref_mut() {
                changed |= bind_record(&mut items.record);
            }
        }
    }
    if let Some(config) = trait_def.config.as_mut() {
        for knob in config.values_mut() {
            changed |= resolve_config_sentinel(knob, &subs, &bindings);
        }
    }
    if let (false, Some(config)) = (bindings.is_empty(), trait_def.config.as_mut()) {
        let before = serde_json::to_value(&*config).ok();
        for knob in config.values_mut() {
            if let Some(items) = knob.items.as_deref_mut() {
                items.substitute_type_vars(&bindings);
            }
            for member in knob.properties.iter_mut().flat_map(|p| p.values_mut()) {
                member.substitute_type_vars(&bindings);
            }
        }
        changed |= before.is_none() || before != serde_json::to_value(&*config).ok();
    }
    if let Some(emits) = trait_def.emits.as_mut() {
        emits.edit(|emits| {
            for emit in emits.iter_mut() {
                changed |= resolve_payload_spread(&mut emit.payload_spread, &mut emit.payload_schema, &subs);
                if resolve_payload_entity_schema(
                    &mut emit.payload_entity,
                    &mut emit.payload_schema,
                    entities_by_name,
                    entity_def,
                    &subs,
                    &declared_names,
                    type_args.as_ref(),
                ) {
                    changed = true;
                    continue;
                }
                if let Some(schema) = emit.payload_schema.as_mut() {
                    changed |= resolve_sentinel_fields(
                        schema,
                        entity_def,
                        &subs,
                        &declared_names,
                        entities_by_name,
                    );
                }
            }
        });
    }
    trait_def.state_machine.edit(|machine| {
        if let Some(events) = machine.events.as_mut() {
            for ev in events.iter_mut() {
                changed |= resolve_payload_spread(&mut ev.payload_spread, &mut ev.payload_schema, &subs);
                if resolve_payload_entity_schema(
                    &mut ev.payload_entity,
                    &mut ev.payload_schema,
                    entities_by_name,
                    entity_def,
                    &subs,
                    &declared_names,
                    type_args.as_ref(),
                ) {
                    changed = true;
                    continue;
                }
                if let Some(schema) = ev.payload_schema.as_mut() {
                    changed |= resolve_sentinel_fields(
                        schema,
                        entity_def,
                        &subs,
                        &declared_names,
                        entities_by_name,
                    );
                }
            }
        }
    });
    match unclosed {
        Some(error) => Err(error),
        None => Ok(changed),
    }
}

/// G4 (`Almadar_Compiler_Gaps.md` §82): re-derive an entity-shaped payload
/// (`EmitDefinition`/`EventDefinition.payload_entity: Some(name)` — the
/// bare `type X = Event <EntityName>` alias form, `orbital-lolo`'s
/// `bare_entity_alias_name`) from that entity's CURRENT field set —
/// `entities_by_name` is this trait's own orbital, already post
/// `fields{}`-rename / `extend{}` by the time this runs (called after
/// `inline_orbital` fully resolves the orbital, see
/// `resolve_orbital_type_param_sentinels`). Without this, an orbital
/// import's or trait-reference's `fields{}`/`extend{}` override renamed or
/// grew the entity but the payload flattened at the ATOM's OWN compile time
/// kept describing the entity's ORIGINAL shape — `persist`'s actually-
/// emitted fields then disagree with the declared `payloadSchema`
/// (`ORB_EMIT_PAYLOAD_NOT_PRODUCED`).
///
/// Whole-payload provenance resolves concrete, implicit and explicit generic bindings here.
/// `payloadSpread` (P-040): the fields of the record the type parameter is bound to come first, then the payload's
/// own. A parameter with no binding, a binding that is not a record, or a record field the payload already names leaves
/// the marker in place for the type-parameter sweep to report.
fn resolve_payload_spread(
    spread: &mut Option<String>,
    payload_schema: &mut Option<orbital_core_base::value::Shared<Vec<PayloadField>>>,
    subs: &HashMap<String, ParamSub>,
) -> bool {
    let Some(param) = spread.as_deref().and_then(|s| s.strip_prefix('$')) else {
        return false;
    };
    let spread_fields: Vec<PayloadField> = match subs.get(param) {
        Some(ParamSub::Struct(fields, _)) => fields.clone(),
        Some(ParamSub::Entity(entity)) => entity_fields_to_payload_fields(entity),
        Some(ParamSub::Scalar(_)) | None => return false,
    };
    let own: Vec<PayloadField> = payload_schema.as_ref().map(|p| p.to_vec()).unwrap_or_default();
    if spread_fields.iter().any(|f| f.name.is_empty() || own.iter().any(|o| o.name == f.name)) {
        return false;
    }
    *payload_schema = Some(spread_fields.into_iter().chain(own).collect::<Vec<_>>().into());
    *spread = None;
    true
}

fn resolve_payload_entity_schema(
    payload_entity: &mut Option<String>,
    payload_schema: &mut Option<orbital_core_base::value::Shared<Vec<PayloadField>>>,
    entities_by_name: &HashMap<String, EntityDefinition>,
    entity_def: Option<&EntityDefinition>,
    subs: &HashMap<String, ParamSub>,
    declared_names: &HashSet<String>,
    explicit_args: Option<&orbital_core_base::collections::IndexMap<String, String>>,
) -> bool {
    let Some(origin) = payload_entity.clone() else {
        return false;
    };
    let entity = if origin == "@entity" {
        entity_def
    } else if let Some(param) = origin.strip_prefix('$') {
        match subs.get(param) {
            Some(ParamSub::Entity(entity)) => {
                if explicit_args.is_some_and(|args| args.contains_key(param)) {
                    *payload_entity = Some(entity.name.clone());
                }
                Some(&**entity)
            }
            Some(ParamSub::Scalar(_) | ParamSub::Struct(..)) => {
                *payload_entity = None;
                None
            }
            None if !declared_names.contains(param) => entity_def,
            None => None,
        }
    } else {
        entities_by_name.get(&origin)
    };
    let Some(entity) = entity else {
        return false;
    };
    // A row payload is row-BEARING, not a complete row: the re-derived list
    // takes its names and types from the entity as it stands now, but a
    // field is required only if the contract already required it (the
    // emitting atom's own entity — a host's merged `name!` is not something a
    // `persist create` on this trait ever supplies). `@intrinsic` fields
    // never reach a stored row, so they never appear on one.
    let previous_required: HashMap<String, Option<bool>> = payload_schema
        .as_ref()
        .map(|schema| {
            schema
                .iter()
                .map(|f| (f.name.clone(), f.required))
                .collect()
        })
        .unwrap_or_default();
    let fields: Vec<PayloadField> = entity
        .fields
        .iter()
        .filter(|f| f.intrinsic != Some(true))
        .map(|f| {
            let mut field = super::sigil_types::payload_field_of(f);
            field.required = previous_required.get(&field.name).copied().flatten();
            field
        })
        .collect();
    *payload_schema = Some(fields.into());
    true
}

/// A resolved Increment 3-II substitution for one declared type param.
enum ParamSub {
    /// A primitive-typed call-site arg (`:: V string`) — the sentinel field
    /// becomes a scalar of this type, no `properties`.
    Scalar(String),
    /// An entity-typed call-site arg (`:: E Booking`) or the Entity-kind
    /// no-arg default (the trait's own `linked_entity`) — the sentinel field
    /// becomes `field_type: "object"` + the entity's flattened fields.
    Entity(Box<EntityDefinition>),
    /// A struct-alias-typed call-site arg (`:: p PoApprovalPayload`) —
    /// resolved against the consuming orbital's `types` map (Gap A). The
    /// sentinel field becomes `field_type: "object"` + this flattened shape,
    /// same treatment an Entity substitution gets. The name is the alias's, which the substituted field is
    /// projected from so codegen names it.
    Struct(Vec<PayloadField>, String),
}

/// A config knob typed by a trait parameter (`config { result : V }` lowers to
/// `"$V"`, `[V]` to `"[$V]"`) takes the parameter's binding, spelled as the payload
/// sentinel's is: the primitive, or `object` with the bound shape. Unbound stays for the sweep.
fn resolve_config_sentinel(
    knob: &mut ConfigField,
    subs: &HashMap<String, ParamSub>,
    bindings: &orbital_core_base::collections::IndexMap<String, FieldDefinition>,
) -> bool {
    let (param, is_array) = match knob
        .field_type
        .strip_prefix("[$")
        .and_then(|s| s.strip_suffix(']'))
    {
        Some(p) => (p.to_string(), true),
        None => match knob.field_type.strip_prefix('$') {
            Some(p) => (p.to_string(), false),
            None => return false,
        },
    };
    let Some(sub) = subs.get(&param) else {
        return false;
    };
    let mut tag = match sub {
        ParamSub::Scalar(prim) => prim.clone(),
        ParamSub::Entity(_) | ParamSub::Struct(..) => "object".to_string(),
    };
    let shape = bindings.get(&param).cloned();
    if let Some(shape) = shape.as_ref() {
        tag = super::sigil_types::payload_field_of(shape).field_type;
    }
    if is_array {
        knob.field_type = format!("[{tag}]");
        knob.items = shape.map(orbital_core_base::value::Shared::new);
        knob.properties = None;
        knob.additional_properties = None;
    } else {
        knob.field_type = tag;
        if let Some(shape) = shape {
            knob.nullable = compose_nullability(knob.nullable, shape.nullable);
            knob.properties = shape.properties;
            knob.items = shape.items;
            knob.additional_properties = shape.additional_properties;
            knob.values = shape.values;
        }
    }
    true
}

/// A struct binding that is one nameless field is that shape itself, not a record of members.
fn whole_shape(fields: &[PayloadField]) -> Option<&PayloadField> {
    match fields {
        [shape] if shape.name.is_empty() => Some(shape),
        _ => None,
    }
}

/// A parameter's binding as the field shape that replaces its type variable:
/// a primitive's tag, or an entity row / struct alias as an object of its fields.
fn param_sub_field(sub: &ParamSub) -> Option<FieldDefinition> {
    if let ParamSub::Struct(fields, _) = sub {
        if let Some(shape) = whole_shape(fields) {
            let mut shape = super::sigil_types::field_of(shape);
            shape.name = None;
            return Some(shape);
        }
    }
    let (field_type, properties) = match sub {
        ParamSub::Scalar(prim) => (FieldType::from_primitive_name(prim)?, None),
        ParamSub::Entity(entity) => (
            FieldType::Object,
            Some(
                entity
                    .fields
                    .iter()
                    .filter_map(|f| f.name.clone().map(|n| (n, f.clone())))
                    .collect(),
            ),
        ),
        ParamSub::Struct(fields, _) => (
            FieldType::Object,
            Some(
                fields
                    .iter()
                    .map(|f| (f.name.clone(), super::sigil_types::field_of(f)))
                    .collect(),
            ),
        ),
    };
    Some(FieldDefinition {
        nullable: None,
        additional_properties: None,
        mock: None,
        merged_from: None,
        name: None,
        field_type,
        required: None,
        primary_key: None,
        unique: None,
        default: None,
        values: None,
        relation: None,
        items: None,
        properties,
        intrinsic: None,
        description: None,
        synonyms: None,
        projected_from: None,
        record: None,
        derived: None,
        update: None,
    })
}

/// The primitive type-name vocabulary a call-site type-parameter arg may
/// name (mirrors `orbital-lolo`'s `primitive_field_type` name set — the two
/// crates don't share code, `orbital-compiler` doesn't depend on
/// `orbital-lolo`, so this is a deliberate parallel list, not a duplicate of
/// a reachable one).
const PRIMITIVE_TYPE_ARG_NAMES: &[&str] = &[
    "string",
    "money",
    "any",
    "icon",
    "component",
    "email",
    "url",
    "phone",
    "uuid",
    "image",
    "node",
    "json",
    "render-ui",
    "relation",
    "int",
    "float",
    "i8",
    "i16",
    "i32",
    "i64",
    "u8",
    "u16",
    "u32",
    "u64",
    "f32",
    "f64",
    "number",
    "duration",
    "bool",
    "boolean",
    "date",
    "datetime",
    "timestamp",
    "instant",
    "object",
    "sexpr",
];

/// Resolve a call-site type-parameter argument's VALUE (the string the
/// author wrote after the param name, e.g. `"string"` in `:: V string`, or
/// `"Booking"` in `:: E Booking`) to a substitution. A primitive name is a
/// scalar; an entity name found in `entities_by_name` is an entity
/// substitution; a struct-alias name found in `types_by_name` (Gap A) is a
/// struct substitution; anything else is unresolvable (the sentinel survives
/// for the sweep — the value named neither a primitive, a known entity, nor
/// a known struct alias).
fn resolve_type_arg_value(
    value: &str,
    entities_by_name: &HashMap<String, EntityDefinition>,
    types_by_name: &BTreeMap<String, Vec<PayloadField>>,
) -> Option<ParamSub> {
    if PRIMITIVE_TYPE_ARG_NAMES.contains(&value) {
        return Some(ParamSub::Scalar(value.to_string()));
    }
    if let Some(e) = entities_by_name.get(value) {
        return Some(ParamSub::Entity(Box::new(e.clone())));
    }
    types_by_name
        .get(value)
        .map(|shape| ParamSub::Struct(shape.clone(), value.to_string()))
}

/// Recursive worker for `resolve_type_param_sentinels`. A field whose
/// `field_type` is `"$<param>"` or `"[$<param>]"` is the sentinel; every
/// other field's `properties` (if any) is walked for a nested sentinel.
fn holds_param_sentinel(fields: &[PayloadField]) -> bool {
    fields.iter().any(|f| {
        f.field_type.starts_with('$')
            || f.field_type.starts_with("[$")
            || f.field_type == "@entity"
            || f.field_type == "[@entity]"
            || f.properties.as_deref().is_some_and(|nested| holds_param_sentinel(nested))
            || f.items.as_deref().is_some_and(|item| holds_param_sentinel(std::slice::from_ref(item)))
    })
}

fn resolve_sentinel_fields(
    fields: &mut [PayloadField],
    entity_def: Option<&EntityDefinition>,
    subs: &HashMap<String, ParamSub>,
    declared_names: &HashSet<String>,
    entities_by_name: &HashMap<String, EntityDefinition>,
) -> bool {
    let mut changed = false;
    for field in fields.iter_mut() {
        if matches!(field.field_type.as_str(), "object" | "[object]")
            && resolve_field_entity_schema(
                &mut field.entity,
                &mut field.properties,
                entities_by_name,
                entity_def,
                subs,
                declared_names,
                None,
            )
        {
            changed = true;
            continue;
        }
        if field.properties.as_deref().is_some_and(|nested| holds_param_sentinel(nested)) {
            if let Some(nested) = field.properties.as_mut() {
                changed |= resolve_sentinel_fields(nested, entity_def, subs, declared_names, entities_by_name);
            }
        }
        if field.items.as_deref().is_some_and(|item| holds_param_sentinel(std::slice::from_ref(item))) {
            if let Some(item) = field.items.as_mut() {
                changed |= resolve_sentinel_fields(std::slice::from_mut(&mut **item), entity_def, subs, declared_names, entities_by_name);
            }
        }
        // `@entity` — the bound-entity row SELF-reference. Semantically the
        // Entity-kind default without a parameter: substitute the trait's
        // linked entity, or leave for the sweep when there is none.
        let is_self_ref = field.field_type == "@entity" || field.field_type == "[@entity]";
        if is_self_ref {
            if let Some(entity) = entity_def {
                let is_array = field.field_type.starts_with('[');
                field.field_type = if is_array {
                    "[object]".to_string()
                } else {
                    "object".to_string()
                };
                field.properties = Some(entity_fields_to_payload_fields(entity).into());
                // B4-V4: `PayloadField.entity` (B4-C's "the declared entity
                // this field's value IS an instance of") must be stamped
                // here too, exactly like the lowering-time literal `row :
                // Note` annotation stamps it — `field_type` alone flattens
                // to `object`/`[object]` and carries no entity name once
                // resolved, so `entity` is the only surviving identity a
                // consumer (`wholeRow: f.entity === entityName`,
                // `rewrite_payload_entity_refs`'s own rename walk) can read.
                // Stamping it here, at the trait's FINAL entity_def (post
                // rebind/sibling-pull — see this fn's caller doc), means
                // any LATER rename (orbital-import materialization, an
                // outer `-> Entity` rebind) picks it up for free through
                // the SAME `rewrite_payload_entity_refs` walk that already
                // renames the literal-annotation marker.
                field.entity = entity_text(&entity.name);
                field.items = None;
                changed = true;
            }
            continue;
        }
        let is_array_sentinel =
            field.field_type.starts_with("[$") && field.field_type.ends_with(']');
        let is_bare_sentinel = !is_array_sentinel && field.field_type.starts_with('$');
        if is_bare_sentinel || is_array_sentinel {
            let param_name = if is_array_sentinel {
                field
                    .field_type
                    .trim_start_matches("[$")
                    .trim_end_matches(']')
            } else {
                field.field_type.trim_start_matches('$')
            };
            if let Some(sub) = subs.get(param_name) {
                match sub {
                    ParamSub::Scalar(prim) => {
                        field.field_type = if is_array_sentinel {
                            format!("[{prim}]")
                        } else {
                            prim.clone()
                        };
                        field.properties = None;
                        field.items = None;
                    }
                    ParamSub::Entity(entity) => {
                        field.field_type = if is_array_sentinel {
                            "[object]".to_string()
                        } else {
                            "object".to_string()
                        };
                        field.properties = Some(entity_fields_to_payload_fields(entity).into());
                        // Same class as the `@entity` self-ref stamp above —
                        // an Entity-kind type-param substitution flattens to
                        // `object`/`[object]` too and needs the SAME marker.
                        field.entity = entity_text(&entity.name);
                        field.items = None;
                    }
                    ParamSub::Struct(fields, alias) => {
                        // The declared fields as they stand, as `resolve_payload_spread` takes them.
                        let mut bound = match whole_shape(fields) {
                            Some(shape) => shape.clone(),
                            None => PayloadField {
                                nullable: None,
                                additional_properties: None,
                                values: None,
                                name: String::new(),
                                field_type: "object".to_string(),
                                required: None,
                                description: None,
                                properties: (!fields.is_empty()).then(|| fields.clone().into()),
                                type_when: None,
                                entity: None,
                                projected_from: None,
                                items: None,
                                relation: None,
                            },
                        };
                        bound.projected_from = Some(Box::new(orbital_core_base::schema::FieldProjection {
                            type_name: alias.clone(),
                            field: None,
                        }));
                        if is_array_sentinel {
                            field.field_type = format!("[{}]", bound.field_type);
                            field.properties = None;
                            field.additional_properties = None;
                            bound.name.clear();
                            field.items = Some(orbital_core_base::value::Shared::new(bound));
                        } else {
                            field.field_type = bound.field_type;
                            field.nullable = compose_nullability(field.nullable, bound.nullable);
                            field.properties = bound.properties;
                            field.items = bound.items;
                            field.additional_properties = bound.additional_properties;
                            field.values = bound.values;
                            field.projected_from = bound.projected_from;
                        }
                    }
                }
                changed = true;
                continue;
            }
            if declared_names.contains(param_name) {
                // A declared 3-II param with no resolvable substitution
                // (Type-kind with no arg, or an Entity-kind default that
                // itself had no entity_def) — leave the sentinel for the
                // sweep. Does NOT fall through to the unconditional 3-I
                // entity default below; that default is reserved for
                // sentinels with no matching declared param at all.
                continue;
            }
            // Pre-existing Increment 3-I alias sentinel (no declared trait
            // param of this name) — unconditional default to entity_def.
            // Stamps `field.entity` too (asymmetry fix, Stage C): arms 1
            // (`@entity` self-ref) and 2 (`ParamSub::Entity`) above already
            // stamp it — this arm resolves to the SAME `object`/`[object]`
            // + flattened-properties shape and needs the same marker so a
            // consumer (`wholeRow`, `rewrite_payload_entity_refs`'s rename
            // walk) can read it.
            if let Some(entity) = entity_def {
                field.field_type = if is_array_sentinel {
                    "[object]".to_string()
                } else {
                    "object".to_string()
                };
                field.properties = Some(entity_fields_to_payload_fields(entity).into());
                field.entity = entity_text(&entity.name);
                field.items = None;
                changed = true;
            }
            // No entity to substitute — leave the sentinel for the
            // end-of-inline defensive sweep to report as
            // ORB_T_UNRESOLVED_TYPE_PARAM.
            continue;
        }
        if let Some(props) = field.properties.as_mut() {
            changed |=
                resolve_sentinel_fields(props, entity_def, subs, declared_names, entities_by_name);
        }
    }
    changed
}

/// Flatten an entity's field list into the `PayloadField` shape a
/// substituted sentinel carries. Mirrors the flat (non-relation) conversion
/// `orbital-lolo`'s `resolve_payload_type` performs at lower time — one
/// field per entity field, no recursion into relations.
/// `Map K V` on an entity field lowers to the `Object` tag with the VALUE shape
/// in `items` and no `properties` — a map has no properties by construction.
/// `PayloadField` carries no `items`, so serializing the enum alone DROPS the
/// value type and a fully-typed map arrives in payload position as a bare
/// `object` — which `generic_types` then reports as shapeless. Spell the map
/// into the type string instead, exactly as config fields already carry it
/// (`Map<string,string>`), so the one representation survives the crossing.
/// The bound-entity row as payload fields.
///
/// Delegates to the ONE converter (`sigil_types::payload_field_of`). This used
/// to be a second, independently-written copy that dropped every field's
/// `properties`, so an entity honestly declaring `heroSpawn : Position`
/// published `heroSpawn : object` on `VIEW.row` and the generic-type gate
/// reported the snapshot as untyped while the entity it snapshots was fully
/// typed. Two spellings of one rule is how they drift.
fn entity_fields_to_payload_fields(entity: &EntityDefinition) -> Vec<PayloadField> {
    entity
        .fields
        .iter()
        .map(super::sigil_types::payload_field_of)
        .collect()
}

/// Run [`resolve_type_param_sentinels`] for every inlined trait in one
/// orbital, looking up each trait's FINAL `linked_entity` against the
/// orbital's own (post-inline) entity set — the primary `entity` plus
/// `auxiliary_entities` (imported atom entities surfaced by the inline
/// phase). Called once per orbital, after `inline_orbital` fully resolves
/// it — see `inline_schema_with_orbital_diagnostics`.
pub(crate) fn resolve_orbital_type_param_sentinels(orbital: &mut Orbital) -> Result<(), InlineError> {
    let mut entities: HashMap<String, EntityDefinition> = HashMap::new();
    if let EntityRef::Inline(def) = &orbital.entity {
        entities.insert(def.name.clone(), def.clone());
    }
    if let Some(aux) = &orbital.auxiliary_entities {
        for e in aux {
            if let EntityRef::Inline(def) = e {
                entities.insert(def.name.clone(), def.clone());
            }
        }
    }
    for (name, shape) in super::orbital::expected_entity_shapes(orbital) {
        if entities.contains_key(name) {
            continue;
        }
        let borrowed = orbital_core_base::json_value::from_json_value::<EntityDefinition>(
            &serde_json::json!({ "name": name, "fields": shape }),
        );
        if let Ok(def) = borrowed {
            entities.insert(name.to_string(), def);
        }
    }
    // Gap A: cloned ahead of the mutable trait-iteration below (both would
    // otherwise borrow `orbital`) — this orbital's own `types` map is the
    // ONLY scope a `::`/default struct-alias arg resolves against; a sibling
    // orbital's aliases are not visible here (matches how `entities` above is
    // scoped to this orbital's own + auxiliary entities, not the schema).
    let types_by_name: BTreeMap<String, Vec<PayloadField>> =
        orbital.types.clone().unwrap_or_default();
    for tr in orbital.traits.iter_mut() {
        match tr {
            TraitReference::Inline(_) | TraitReference::Bound { .. } => {
                let mut outcome = Ok(());
                edit_linked(tr, |trait_def| {
                    let mut copy = (**trait_def).clone();
                    let entity_def = copy
                        .linked_entity
                        .as_deref()
                        .and_then(|name| entities.get(name));
                    outcome = try_resolve_type_param_sentinels(&mut copy, entity_def, &entities, &types_by_name).map(|changed| {
                        if changed {
                            *Arc::make_mut(trait_def) = copy;
                        }
                    });
                })?;
                outcome?;
            }
            TraitReference::Reference { .. } => {}
        }
    }
    Ok(())
}

/// The schema-wide follow-up to [`resolve_orbital_type_param_sentinels`]: a trait bound to an entity its own
/// orbital does not carry (another orbital's primary, or a copy only another orbital pulled) found no entity in
/// the per-orbital pass, so its `@entity` payloads were left as the atom wrote them. Once every orbital has
/// inlined, those traits resolve against every orbital's entities (G-CROSS-575).
pub(crate) fn resolve_schema_type_param_sentinels(orbitals: &mut [Orbital]) -> Result<(), InlineError> {
    let mut all: HashMap<String, EntityDefinition> = HashMap::new();
    for orbital in orbitals.iter() {
        for e in orbital.entity_refs() {
            if let EntityRef::Inline(def) = e {
                all.entry(def.name.clone()).or_insert_with(|| def.clone());
            }
        }
    }
    for orbital in orbitals.iter_mut() {
        let own: HashSet<String> = orbital.entity_refs()
            .filter_map(|e| match e {
                EntityRef::Inline(def) => Some(def.name.clone()),
                _ => None,
            })
            .collect();
        let types_by_name: BTreeMap<String, Vec<PayloadField>> = orbital.types.clone().unwrap_or_default();
        for tr in orbital.traits.iter_mut() {
            match tr {
                TraitReference::Inline(_) | TraitReference::Bound { .. } => {
                    let mut outcome = Ok(());
                    edit_linked(tr, |trait_def| {
                        let Some(name) = trait_def.linked_entity.clone() else { return };
                        if own.contains(&name) {
                            return;
                        }
                        let Some(entity_def) = all.get(&name) else { return };
                        let mut copy = (**trait_def).clone();
                        outcome = try_resolve_type_param_sentinels(&mut copy, Some(entity_def), &all, &types_by_name).map(|changed| {
                            if changed {
                                *trait_def = Arc::new(copy);
                            }
                        });
                    })?;
                    outcome?;
                }
                TraitReference::Reference { .. } => {}
            }
        }
    }
    Ok(())
}

/// Name of a trait reference regardless of kind (inline name or ref target).
pub(crate) fn trait_ref_name(tr: &TraitReference) -> Option<&str> {
    tr.trait_name()
}

#[cfg(test)]
mod literal_list_tests {
    use orbital_core_base::json_value::{from_json_str, from_json_value};
    use super::*;

    fn arr(items: Vec<SExpression>) -> SExpression {
        SExpression::Array(items.into())
    }

    /// The strip twin must undo exactly what the wrap adds — a literal reader
    /// fed `["list","tag"]` sees `["tag"]`; unwrapped arrays pass through.
    #[test]
    fn strip_marker_is_the_wrap_inverse() {
        let wrapped = vec![
            SExpression::String(("list".to_string()).into()),
            SExpression::String(("tag".to_string()).into()),
        ];
        let stripped = strip_literal_list_marker(&wrapped);
        assert_eq!(stripped, &wrapped[1..]);
        let bare = vec![SExpression::String(("tag".to_string()).into())];
        assert_eq!(strip_literal_list_marker(&bare), &bare[..]);
    }

    #[test]
    fn wraps_pure_literal_string_headed_list() {
        let mut v = arr(vec![
            SExpression::String(("path".to_string()).into()),
            SExpression::String(("method".to_string()).into()),
        ]);
        mark_literal_list_in_place(&mut v, "[string]");
        match &v {
            SExpression::Array(items) => {
                assert_eq!(items[0], SExpression::String(("list".to_string()).into()));
            }
            _ => panic!("expected array"),
        }
    }

    /// §72: a string-headed array NESTED in a struct-typed config value is as
    /// ambiguous as a top-level one — `["count", "slug"]` must reach the effect
    /// body as data, not as a `(count slug)` call.
    #[test]
    fn nested_struct_array_members_are_marked_as_literal_lists() {
        let field: ConfigField = from_json_value(&serde_json::json!({
            "type": "[RecordSection]",
            "items": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "fields": { "type": "array", "items": { "type": "string" } }
                }
            }
        }))
        .expect("config field");
        let mut v: SExpression = from_json_value(&serde_json::json!([
            { "title": "Meta", "fields": ["count", "slug"] }
        ]))
        .expect("value");
        mark_config_literal_lists(&mut v, &field);
        let SExpression::Array(sections) = &v else {
            panic!("expected array")
        };
        let SExpression::Object(section) = &sections[0] else {
            panic!("expected object")
        };
        let Some(SExpression::Array(fields)) = section.get("fields") else {
            panic!("expected fields array")
        };
        assert_eq!(fields[0], SExpression::String(("list".to_string()).into()));
        assert_eq!(fields[1], SExpression::String(("count".to_string()).into()));
    }

    /// A string-headed value can never be a literal of a struct-element array
    /// (`[NavLink]` elements are objects), so it is a call — e.g. an
    /// `(if (== "kflow" "rawi") [...] [...])` whose `@config` read was folded to
    /// a literal — and must reach the runtime unwrapped.
    #[test]
    fn struct_element_slot_keeps_a_call_value_unwrapped() {
        let field: ConfigField = from_json_value(&serde_json::json!({
            "type": "[NavLink]",
            "items": { "type": "object", "properties": { "label": { "type": "string" }, "href": { "type": "string" } } }
        }))
        .expect("config field");
        let call = serde_json::json!(["if", ["==", "kflow", "rawi"], [{ "href": "#a", "label": "A" }], [{ "href": "#b", "label": "B" }]]);
        let mut v: SExpression = from_json_value(&call).expect("value");
        mark_config_literal_lists(&mut v, &field);
        let expected: SExpression = from_json_value(&call).expect("value");
        assert_eq!(v, expected);
    }

    #[test]
    fn control_string_element_slot_still_wraps_a_string_headed_list() {
        let field: ConfigField = from_json_value(&serde_json::json!({
            "type": "[string]",
            "items": { "type": "string" }
        }))
        .expect("config field");
        let mut v: SExpression =
            from_json_value(&serde_json::json!(["if", "else"])).expect("value");
        mark_config_literal_lists(&mut v, &field);
        let SExpression::Array(items) = &v else {
            panic!("expected array")
        };
        assert_eq!(items[0], SExpression::String(("list".to_string()).into()));
    }

    #[test]
    fn control_number_element_slot_keeps_a_call_value_unwrapped() {
        let field: ConfigField = from_json_value(&serde_json::json!({
            "type": "[number]",
            "items": { "type": "number" }
        }))
        .expect("config field");
        let call = serde_json::json!(["if", true, [1, 2], [3]]);
        let mut v: SExpression = from_json_value(&call).expect("value");
        mark_config_literal_lists(&mut v, &field);
        let expected: SExpression = from_json_value(&call).expect("value");
        assert_eq!(v, expected);
    }

    #[test]
    fn skips_wrap_when_tree_contains_binding() {
        // A reactive drawables S-expr composed into a `[json]` slot: the head
        // is string-headed but the tree carries `@entity` bindings — it must
        // reach the runtime as a call, not as inert data.
        let mut food = orbital_core_base::schema::SObject::new();
        food.insert(
            "x".into(),
            arr(vec![
                SExpression::String(("object/get".to_string()).into()),
                SExpression::String(("@entity.food".to_string()).into()),
                SExpression::String(("x".to_string()).into()),
            ]),
        );
        let mut cell = orbital_core_base::schema::SObject::new();
        cell.insert(
            "type".into(),
            SExpression::String(("draw-shape".to_string()).into()),
        );
        cell.insert("position".into(), SExpression::object(food));
        let mut v = arr(vec![
            SExpression::String(("array/concat".to_string()).into()),
            arr(vec![SExpression::object(cell)]),
            arr(vec![]),
        ]);
        mark_literal_list_in_place(&mut v, "[json]");
        match &v {
            SExpression::Array(items) => {
                assert_eq!(
                    items[0],
                    SExpression::String(("array/concat".to_string()).into())
                );
            }
            _ => panic!("expected array"),
        }
    }

    #[test]
    fn ignores_non_array_slots() {
        let mut scalar = arr(vec![SExpression::String(("path".to_string()).into())]);
        mark_literal_list_in_place(&mut scalar, "string");
        assert_eq!(
            scalar,
            arr(vec![SExpression::String(("path".to_string()).into())])
        );
    }

    #[test]
    fn a_list_knob_whose_first_item_is_an_object_is_marked_as_a_list() {
        let mut object_headed = arr(vec![
            SExpression::object(orbital_core_base::schema::SObject::new()),
            SExpression::String(("tool".to_string()).into()),
        ]);
        mark_literal_list_in_place(&mut object_headed, "[json]");
        match &object_headed {
            SExpression::Array(items) => {
                assert_eq!(items.len(), 3, "{object_headed:?}");
                assert_eq!(items[0], SExpression::String(("list".to_string()).into()));
            }
            _ => panic!("expected array"),
        }
        let mut empty = arr(vec![]);
        mark_literal_list_in_place(&mut empty, "[json]");
        assert_eq!(
            empty,
            arr(vec![]),
            "control: the empty list stays as written"
        );
    }

    fn mixed_commands_trait(effect: serde_json::Value) -> TraitDefinition {
        from_json_value(&serde_json::json!({
            "name": "Runner",
            "config": { "commands": {
                "type": "[CliCommand]",
                "default": [{ "anchor": { "env": "TOOL_PATH" } }, { "anchor": "exe-dir", "path": "tool" }, "tool"],
                "items": { "type": "union", "values": ["string", "AnchoredEnv", "AnchoredPath"], "properties": {
                    "string": { "name": "string", "type": "string" },
                    "AnchoredEnv": { "name": "AnchoredEnv", "type": "object", "properties": {
                        "anchor": { "name": "anchor", "type": "object", "required": true, "properties": {
                            "env": { "name": "env", "type": "string", "required": true } } } } },
                    "AnchoredPath": { "name": "AnchoredPath", "type": "object", "properties": {
                        "anchor": { "name": "anchor", "type": "string", "required": true },
                        "path": { "name": "path", "type": "string", "required": true } } }
                } }
            } },
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "RUN", "effects": [effect] }]
            }
        }))
        .expect("trait")
    }

    fn first_effect(t: &TraitDefinition) -> SExpression {
        t.state_machine.transitions[0]
            .effects
            .as_ref()
            .expect("effects")[0]
            .clone()
    }

    #[test]
    fn a_mixed_list_knob_read_by_an_operator_keeps_its_declared_type() {
        let mut t = mixed_commands_trait(serde_json::json!([
            "set",
            "@entity.n",
            ["array/len", "@config.commands"]
        ]));
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        let arg = &effect[2][1];
        assert_eq!(arg[0], "let", "{effect}");
        let binding = &arg[1][0];
        assert!(
            binding[2].is_string(),
            "the binding declares its type: {effect}"
        );
        assert_eq!(
            arg[2], "@knob_commands",
            "the read is the declared local: {effect}"
        );
        assert_eq!(
            binding[1][0], "list",
            "the value is the marked literal: {effect}"
        );
        let declared: orbital_core_base::ir::OirType =
            from_json_str(binding[2].as_str().expect("type text")).expect("an IR type");
        assert!(
            matches!(&declared, orbital_core_base::ir::OirType::Array { inner } if matches!(**inner, orbital_core_base::ir::OirType::Union { .. })),
            "{declared:?}"
        );
    }

    fn slides_trait(item_type: &str) -> TraitDefinition {
        from_json_value(&serde_json::json!({
            "name": "Deck",
            "config": { "slides": {
                "type": format!("[{item_type}]"),
                "items": { "type": item_type },
                "default": [
                    { "type": "stack", "children": [{ "type": "progress-bar", "value": 78 }] },
                    { "type": "stack", "children": [{ "type": "typography", "content": "x" }, { "type": "progress-bar", "value": 7.8 }] }
                ]
            } },
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "RUN", "effects": [["set", "@entity.n", ["array/len", "@config.slides"]]] }]
            }
        }))
        .expect("trait")
    }

    #[test]
    fn a_trait_list_knob_read_by_an_operator_keeps_its_declared_type() {
        let mut t = slides_trait("trait");
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        let arg = &effect[2][1];
        assert_eq!(arg[0], "let", "{effect}");
        assert!(arg[1][0][2].is_string(), "the binding declares its type: {effect}");
    }

    fn spring_trait(nullable: bool) -> TraitDefinition {
        from_json_value(&serde_json::json!({
            "name": "Material",
            "config": { "spring": {
                "type": "object",
                "nullable": nullable,
                "default": { "stiffness": 90, "damping": 20 },
                "properties": {
                    "stiffness": { "name": "stiffness", "type": "number", "required": true },
                    "damping": { "name": "damping", "type": "number", "required": true }
                }
            } },
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "RUN", "effects": [["set", "@entity.n", ["if", ["!=", "@config.spring", null], 1, 0]]] }]
            }
        }))
        .expect("trait")
    }

    #[test]
    fn an_optional_record_knob_tested_against_null_keeps_its_declared_type() {
        let mut t = spring_trait(true);
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_string(&first_effect(&t)).unwrap();
        assert!(effect.contains("knob_spring"), "{effect}");
    }

    #[test]
    fn control_a_required_record_knob_tested_against_null_stays_the_literal() {
        let mut t = spring_trait(false);
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_string(&first_effect(&t)).unwrap();
        assert!(!effect.contains("knob_spring"), "{effect}");
    }

    #[test]
    fn control_a_plain_list_knob_read_by_an_operator_is_the_literal() {
        let mut t = slides_trait("string");
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        assert_ne!(effect[2][1][0], "let", "{effect}");
    }

    fn rules_trait(impact: serde_json::Value) -> TraitDefinition {
        from_json_value(&serde_json::json!({
            "name": "Probe",
            "config": { "rules": {
                "type": "[Rule]",
                "items": {
                    "type": "object",
                    "properties": {
                        "id": { "name": "id", "type": "string", "required": true },
                        "impact": impact
                    }
                },
                "default": [{ "id": "a", "impact": "critical" }]
            } },
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "RUN", "effects": [["set", "@entity.n", ["array/find", "@config.rules", ["fn", ["r"], ["=", "@r.id", "a"]]]]] }]
            }
        }))
        .expect("trait")
    }

    #[test]
    fn a_record_list_knob_with_an_enum_field_read_by_find_keeps_its_declared_type() {
        let mut t = rules_trait(serde_json::json!({
            "name": "impact", "type": "string", "required": true,
            "values": ["critical", "serious", "minor"]
        }));
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        assert_eq!(effect[2][1][0], "let", "{effect}");
    }

    fn trait_list_knob(effect: serde_json::Value) -> TraitDefinition {
        from_json_value(&serde_json::json!({
            "name": "Home",
            "config": { "kpis": {
                "type": "[trait]",
                "items": { "type": "trait" },
                "default": ["@trait.HomeFigures", "@trait.HomeList1Card"]
            } },
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "RUN", "effects": [effect] }]
            }
        }))
        .expect("trait")
    }

    #[test]
    fn a_trait_list_knob_read_by_an_operator_carries_a_list_of_traits_as_its_declared_type() {
        let mut t = trait_list_knob(serde_json::json!(["set", "@entity.n", ["array/len", "@config.kpis"]]));
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        assert_eq!(effect[2][1][0], "let", "{effect}");
        let binding = &effect[2][1][1][0];
        assert_eq!(binding[0], "knob_kpis", "{effect}");
        let declared: orbital_core_base::ir::OirType =
            from_json_str(binding[2].as_str().expect("type text")).expect("an IR type");
        assert_eq!(declared, orbital_core_base::ir::OirType::array(orbital_core_base::ir::OirType::Trait), "{effect}");
    }

    #[test]
    fn a_record_list_knob_whose_enum_field_sits_in_a_nested_list_keeps_its_declared_type() {
        let mut t = rules_trait(serde_json::json!({
            "name": "impact", "type": "array", "required": true,
            "items": { "type": "object", "properties": {
                "kind": { "name": "kind", "type": "string", "required": true, "values": ["cell", "organ"] }
            } }
        }));
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        assert_eq!(effect[2][1][0], "let", "{effect}");
    }

    #[test]
    fn control_a_record_list_knob_with_only_plain_string_fields_read_by_find_is_the_literal() {
        let mut t = rules_trait(serde_json::json!({ "name": "impact", "type": "string", "required": true }));
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        assert_ne!(effect[2][1][0], "let", "{effect}");
    }

    #[test]
    fn a_let_binding_of_a_mixed_list_knob_carries_the_declared_type_as_its_third_item() {
        let mut t = mixed_commands_trait(serde_json::json!([
            "set",
            "@entity.n",
            [
                "let",
                [["cmds", "@config.commands"]],
                ["array/len", "@cmds"]
            ]
        ]));
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        let binding = &effect[2][1][0];
        assert_eq!(binding.as_array().map(Vec::len), Some(3), "{effect}");
        assert_eq!(binding[1][0], "list", "{effect}");
        let declared: orbital_core_base::ir::OirType =
            from_json_str(binding[2].as_str().expect("type text")).expect("an IR type");
        assert!(
            matches!(declared, orbital_core_base::ir::OirType::Array { .. }),
            "{declared:?}"
        );
        let mut plain = mixed_commands_trait(serde_json::json!([
            "set",
            "@entity.n",
            ["let", [["cmds", ["list", "a"]]], ["array/len", "@cmds"]]
        ]));
        apply_inline_config_defaults(&mut plain);
        let effect = serde_json::to_value(first_effect(&plain)).unwrap();
        assert_eq!(
            effect[2][1][0].as_array().map(Vec::len),
            Some(2),
            "control: a binding of another value stays a pair: {effect}"
        );
    }

    #[test]
    fn a_declared_knob_under_an_operator_that_passes_operands_on_stays_the_plain_literal() {
        let mut t = mixed_commands_trait(serde_json::json!([
            "render-ui", "main", { "type": "data-list", "itemActions": ["if", true, "@config.commands", []] }
        ]));
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        assert_eq!(effect[2]["itemActions"][2][0], "list", "{effect}");
        let mut counted = mixed_commands_trait(serde_json::json!([
            "set",
            "@entity.n",
            ["array/len", "@config.commands"]
        ]));
        apply_inline_config_defaults(&mut counted);
        let effect = serde_json::to_value(first_effect(&counted)).unwrap();
        assert_eq!(
            effect[2][1][0], "let",
            "control: an operand the result is not drawn from keeps the declaration: {effect}"
        );
    }

    fn cue_list_trait(effect: serde_json::Value, optional: bool) -> TraitDefinition {
        from_json_value(&serde_json::json!({
            "name": "Cues",
            "config": { "cues": {
                "type": "[Cue]",
                "default": [{ "a": 1 }, { "b": "x" }],
                "items": { "type": "object", "properties": {
                    "a": { "name": "a", "type": "number", "required": !optional },
                    "b": { "name": "b", "type": "string", "required": !optional }
                } }
            } },
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "RUN", "effects": [effect] }]
            }
        }))
        .expect("trait")
    }

    fn declared_lets(value: &serde_json::Value) -> usize {
        match value {
            serde_json::Value::Array(items) => {
                usize::from(items.first().is_some_and(|h| h == "let") && items.get(1).is_some_and(|b| b[0][0].as_str().is_some_and(|n| n.starts_with("knob_"))))
                    + items.iter().map(declared_lets).sum::<usize>()
            }
            _ => 0,
        }
    }

    #[test]
    fn a_record_list_knob_read_through_a_result_operand_into_another_operator_keeps_its_declared_type() {
        let through = serde_json::json!([
            "set", "@entity.n",
            ["object/get", ["array/first", ["array/filter", "@config.cues", ["fn", "c", true]]], "a"]
        ]);
        let mut t = cue_list_trait(through, true);
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        assert_eq!(declared_lets(&effect), 1, "{effect}");

        let bound = serde_json::json!([
            "set", "@entity.n",
            ["let", [["hit", ["array/first", "@config.cues"]]], ["object/get", "@hit", "a"]]
        ]);
        let mut t = cue_list_trait(bound, true);
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        assert_eq!(declared_lets(&effect), 1, "{effect}");
    }

    fn prop_lets(effect: &serde_json::Value) -> usize {
        effect.to_string().matches("\"knob_cues\"").count()
    }

    #[test]
    fn a_record_list_knob_a_lambda_iterates_keeps_its_declared_type_even_when_the_result_goes_to_a_prop() {
        let filtered = serde_json::json!([
            "render-ui", "main",
            { "type": "data-list", "entities": ["array/filter", "@config.cues", ["fn", "c", ["=", ["object/get", "@c", "a", 0], 1]]] }
        ]);
        let mut t = cue_list_trait(filtered, true);
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        assert_eq!(prop_lets(&effect), 1, "the lambda reads the elements as the declared type: {effect}");

        let mut exact = cue_list_trait(
            serde_json::json!(["render-ui", "main", { "type": "data-list", "entities": ["array/filter", "@config.cues", ["fn", "c", true]] }]),
            false,
        );
        apply_inline_config_defaults(&mut exact);
        let effect = serde_json::to_value(first_effect(&exact)).unwrap();
        assert_eq!(prop_lets(&effect), 0, "control: records with no optional field read as written: {effect}");

        let mut handed = cue_list_trait(
            serde_json::json!(["render-ui", "main", { "type": "data-list", "entities": ["array/concat", "@config.cues", []] }]),
            true,
        );
        apply_inline_config_defaults(&mut handed);
        let effect = serde_json::to_value(first_effect(&handed)).unwrap();
        assert_eq!(prop_lets(&effect), 0, "control: no lambda, a result handed to a prop stays the literal: {effect}");
    }

    #[test]
    fn a_record_list_knob_concatenated_into_a_written_field_keeps_its_declared_type() {
        let written = serde_json::json!([
            "set", "@entity.rows",
            ["array/concat", "@config.cues", ["array/concat", "@entity.extra", "@config.cues"]]
        ]);
        let mut t = cue_list_trait(written, true);
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        assert_eq!(declared_lets(&effect), 2, "a written field is a typed sink: {effect}");

        let prop = serde_json::json!(["render-ui", "main", { "type": "data-list", "entities": ["array/concat", "@config.cues", []] }]);
        let mut t = cue_list_trait(prop, true);
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        assert_eq!(declared_lets(&effect), 0, "control: a result handed to a prop is the literal: {effect}");
    }

    #[test]
    fn a_record_list_knob_handed_on_to_a_prop_or_a_homogeneous_list_stays_the_plain_literal() {
        let mut prop = cue_list_trait(
            serde_json::json!(["render-ui", "main", { "type": "data-list", "entities": ["array/first", "@config.cues"] }]),
            true,
        );
        apply_inline_config_defaults(&mut prop);
        let effect = serde_json::to_value(first_effect(&prop)).unwrap();
        assert_eq!(declared_lets(&effect), 0, "control: a result handed to a prop is the literal: {effect}");

        let mut exact = cue_list_trait(
            serde_json::json!(["set", "@entity.n", ["object/get", ["array/first", "@config.cues"], "a"]]),
            false,
        );
        apply_inline_config_defaults(&mut exact);
        let effect = serde_json::to_value(first_effect(&exact)).unwrap();
        assert_eq!(declared_lets(&effect), 0, "control: records with no optional field read as written: {effect}");
    }

    fn knob_trait(knob: serde_json::Value, effect: serde_json::Value) -> TraitDefinition {
        from_json_value(&serde_json::json!({
            "name": "Runner",
            "config": { "knob": knob },
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "RUN", "effects": [effect] }]
            }
        }))
        .expect("trait")
    }

    fn edge_items(color_required: bool) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {
            "from": { "name": "from", "type": "string", "required": true },
            "color": { "name": "color", "type": "string", "required": color_required }
        } })
    }

    #[test]
    fn a_literal_default_that_may_omit_a_declared_optional_field_keeps_the_declared_type() {
        let read = serde_json::json!(["set", "@entity.n", ["array/len", "@config.knob"]]);
        let mut optional = knob_trait(
            serde_json::json!({ "type": "[Edge]", "default": [{ "from": "a" }], "items": edge_items(false) }),
            read.clone(),
        );
        apply_inline_config_defaults(&mut optional);
        let effect = serde_json::to_value(first_effect(&optional)).unwrap();
        assert_eq!(effect[2][1][0], "let", "{effect}");
        let mut required = knob_trait(
            serde_json::json!({ "type": "[Edge]", "default": [{ "from": "a", "color": "red" }], "items": edge_items(true) }),
            read,
        );
        apply_inline_config_defaults(&mut required);
        let effect = serde_json::to_value(first_effect(&required)).unwrap();
        assert_ne!(
            effect[2][1][0], "let",
            "control: a literal that fills every field reads as itself: {effect}"
        );
    }

    fn tagged_items(tags_required: bool) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {
            "from": { "name": "from", "type": "string", "required": true },
            "tags": { "name": "tags", "type": "array", "required": tags_required, "items": { "type": "string" } }
        } })
    }

    fn lambda_read_in_prop() -> serde_json::Value {
        serde_json::json!(["render-ui", "main", { "type": "data-list", "itemActions": [
            "array/filter", "@config.knob",
            ["fn", "item", ["=", ["array/len", ["object/get", "@item", "tags", []]], 0]]
        ] }])
    }

    #[test]
    fn a_knob_a_lambda_reads_keeps_its_declared_type_even_when_the_result_is_handed_to_a_prop() {
        let knob = |required: bool| serde_json::json!({
            "type": "[Edge]", "default": [{ "from": "a" }], "items": tagged_items(required)
        });
        let mut optional = knob_trait(knob(false), lambda_read_in_prop());
        apply_inline_config_defaults(&mut optional);
        let effect = serde_json::to_value(first_effect(&optional)).unwrap();
        assert!(effect.to_string().contains("knob_knob"), "{effect}");
        let mut required = knob_trait(knob(true), lambda_read_in_prop());
        apply_inline_config_defaults(&mut required);
        let effect = serde_json::to_value(first_effect(&required)).unwrap();
        assert!(!effect.to_string().contains("knob_knob"), "control: a literal that fills every field reads as itself: {effect}");
        let mut plain = knob_trait(
            knob(false),
            serde_json::json!(["render-ui", "main", { "type": "data-list", "itemActions": ["if", true, "@config.knob", []] }]),
        );
        apply_inline_config_defaults(&mut plain);
        let effect = serde_json::to_value(first_effect(&plain)).unwrap();
        assert!(!effect.to_string().contains("knob_knob"), "control: no lambda reads it, the prop gets the literal: {effect}");
    }

    #[test]
    fn a_literal_holding_a_binding_is_still_read_as_its_declared_type_where_a_lambda_reads_it() {
        // rawi-chrome's navItems: `href: (str/concat @config.navPrefix "/companion")` inside the literal.
        let knob = |required: bool| serde_json::json!({
            "type": "[Edge]", "default": [{ "from": ["str/concat", "@config.prefix", "/x"] }], "items": tagged_items(required)
        });
        let mut optional = knob_trait(knob(false), lambda_read_in_prop());
        apply_inline_config_defaults(&mut optional);
        let effect = serde_json::to_value(first_effect(&optional)).unwrap();
        assert!(effect.to_string().contains("knob_knob"), "{effect}");
        let mut required = knob_trait(knob(true), lambda_read_in_prop());
        apply_inline_config_defaults(&mut required);
        let effect = serde_json::to_value(first_effect(&required)).unwrap();
        assert!(!effect.to_string().contains("knob_knob"), "control: a literal that fills every field reads as itself: {effect}");
    }

    #[test]
    fn a_knob_defaulting_to_pages_is_read_as_its_declared_type_where_a_lambda_reads_it() {
        // std-app-layout's navItems (NavItem carries children : [NavItem]) and its INIT render effect.
        let knob: serde_json::Value = from_json_str(r#"{"nullable": false, "type": "[NavItem]", "default": "@pages", "items": {"nullable": false, "type": "object", "properties": {"label": {"nullable": false, "name": "label", "type": "string", "required": true}, "href": {"nullable": false, "name": "href", "type": "string", "required": true}, "icon": {"nullable": false, "name": "icon", "type": "string", "required": false}, "badge": {"nullable": false, "name": "badge", "type": "string", "required": false}, "children": {"nullable": false, "name": "children", "type": "array", "required": false, "items": {"nullable": false, "type": "union", "values": ["NavItem"], "projectedFrom": {"type": "NavItem"}}}, "roles": {"nullable": false, "name": "roles", "type": "array", "required": false, "items": {"nullable": false, "type": "string"}}}, "projectedFrom": {"type": "NavItem"}}}"#).unwrap();
        let read: serde_json::Value = from_json_str(r#"["render-ui", "main", {"data-theme": "@config.theme", "className": "min-h-screen w-full", "fullHeight": true, "type": "box", "children": [{"appName": "@config.appName", "logo": ["if", ["==", "@config.logoSrc", ""], null, {"type": "image", "src": "@config.logoSrc", "alt": "", "fit": "contain", "className": "h-8 w-8"}], "children": [{"children": ["@config.contentTrait"], "className": "@config.contentClassName", "direction": "vertical", "gap": "lg", "type": "stack"}], "currentPath": "@config.currentPath", "layoutMode": "@config.layoutMode", "fullBleed": "@config.fullBleed", "navItems": ["array/map", ["array/filter", "@config.knob", ["fn", "item", ["or", ["=", ["array/len", ["object/get", "@item", "roles", []]], 0], ["array/includes", ["object/get", "@item", "roles", []], "@config.viewerRole"]]]], ["fn", "item", ["if", ["object/has", "@item", "children"], ["object/merge", "@item", {"children": ["array/filter", ["object/get", "@item", "children", []], ["fn", "child", ["or", ["=", ["array/len", ["object/get", "@child", "roles", []]], 0], ["array/includes", ["object/get", "@child", "roles", []], "@config.viewerRole"]]]]}], "@item"]]], "notificationClickEvent": "@config.notificationClickEvent", "notifications": ["if", "@config.showNotifications", "@config.notifications", null], "searchEvent": ["if", "@config.showSearch", "@config.searchEvent", null], "showThemeToggle": "@config.showThemeToggle", "sidebarContent": "@config.sidebarTrait", "topBarActions": ["array/filter", "@config.topBarActions", ["fn", "action", ["or", ["=", ["array/len", ["object/get", "@action", "roles", []]], 0], ["array/includes", ["object/get", "@action", "roles", []], "@config.viewerRole"]]]], "userMenuItems": ["array/filter", "@config.userMenuItems", ["fn", "action", ["or", ["=", ["array/len", ["object/get", "@action", "roles", []]], 0], ["array/includes", ["object/get", "@action", "roles", []], "@config.viewerRole"]]]], "type": "@config.layoutPattern", "user": ["if", ["validate/required", "@config.viewerName"], {"avatar": "@config.viewerAvatar", "email": "@config.viewerEmail", "name": "@config.viewerName"}, null]}]}]"#).unwrap();
        let mut t = knob_trait(knob.clone(), read);
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        assert!(effect.to_string().contains("knob_knob") && effect.to_string().contains("@pages"), "{effect}");
        let mut plain = knob_trait(
            knob,
            serde_json::json!(["render-ui", "main", { "type": "data-list", "itemActions": ["if", true, "@config.knob", []] }]),
        );
        apply_inline_config_defaults(&mut plain);
        let effect = serde_json::to_value(first_effect(&plain)).unwrap();
        assert!(!effect.to_string().contains("knob_knob"), "control: no lambda reads it, the prop gets the binding: {effect}");
        let role = serde_json::json!({ "type": "string", "default": "@user.role" });
        let mut scalar = knob_trait(role, serde_json::json!(["render-ui", "main", { "type": "data-list", "itemActions": [
            "array/filter", ["str/split", "@config.knob", ","], ["fn", "r", ["!=", "@r", ""]]
        ] }]));
        apply_inline_config_defaults(&mut scalar);
        let effect = serde_json::to_value(first_effect(&scalar)).unwrap();
        assert!(!effect.to_string().contains("knob_knob") && effect.to_string().contains("@user.role"), "control: a scalar knob reads its binding as it is (std-studio viewerRole = @user.role): {effect}");
    }

    fn null_probe_value(knob: serde_json::Value) -> serde_json::Value {
        let mut t = knob_trait(
            knob,
            serde_json::json!(["set", "@entity.n", ["if", ["=", "@config.knob", null], 1, 2]]),
        );
        apply_inline_config_defaults(&mut t);
        serde_json::to_value(first_effect(&t)).unwrap()
    }

    #[test]
    fn an_unset_optional_knob_with_no_default_folds_as_null_like_an_explicit_null() {
        let unset = null_probe_value(serde_json::json!({ "type": "string", "nullable": true }));
        let explicit =
            null_probe_value(serde_json::json!({ "type": "string", "nullable": true, "default": null }));
        assert_eq!(unset, explicit, "unset {unset} vs explicit null {explicit}");
        assert!(!unset.to_string().contains("@config.knob"), "{unset}");
    }

    #[test]
    fn a_set_optional_knob_keeps_its_value_and_a_required_unset_knob_stays_unbound() {
        let set = null_probe_value(
            serde_json::json!({ "type": "string", "nullable": true, "default": "x" }),
        );
        let unset = null_probe_value(serde_json::json!({ "type": "string", "nullable": true }));
        assert_ne!(set, unset, "control: a set value picks the other arm: {set}");
        for knob in [
            serde_json::json!({ "type": "string", "nullable": false }),
            serde_json::json!({ "type": "string", "nullable": true, "required": true }),
        ] {
            let effect = null_probe_value(knob);
            assert!(
                effect.to_string().contains("@config.knob"),
                "a required knob is not folded: {effect}"
            );
        }
    }

    #[test]
    fn a_map_knob_with_a_literal_default_keeps_its_declared_map_type() {
        let mut t = knob_trait(
            serde_json::json!({ "type": "Map<string,Edge>", "default": {}, "items": edge_items(true) }),
            serde_json::json!(["set", "@entity.n", ["object/keys", "@config.knob"]]),
        );
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        assert_eq!(effect[2][1][0], "let", "{effect}");
        let declared: orbital_core_base::ir::OirType =
            from_json_str(effect[2][1][1][0][2].as_str().expect("type text"))
                .expect("an IR type");
        assert!(
            matches!(declared, orbital_core_base::ir::OirType::Map { .. }),
            "{declared:?}"
        );
    }

    #[test]
    fn control_a_mixed_list_knob_outside_an_operand_is_the_plain_value() {
        let mut t = mixed_commands_trait(
            serde_json::json!(["render-ui", "main", { "type": "list", "items": "@config.commands" }]),
        );
        apply_inline_config_defaults(&mut t);
        let effect = serde_json::to_value(first_effect(&t)).unwrap();
        assert_eq!(effect[2]["items"][0], "list", "{effect}");
    }

    /// `array/len` of a `[Cell]` knob (`type Cell = string | [Cell]`, the orbital's own recursive union) after
    /// inline and resolve, evaluated by the kernel.
    fn recursive_union_knob_len(
        default: serde_json::Value,
    ) -> Result<orbital_core_base::value::Value, String> {
        let mut schema: orbital_core_base::schema::OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "probe",
            "orbitals": [{
                "name": "ProbeOrbital",
                "types": { "Cell": [{ "name": "", "type": "union", "properties": [
                    { "name": "string", "type": "string" },
                    { "name": "array", "type": "[Cell]" }
                ] }] },
                "entity": { "name": "Probe", "persistence": "runtime", "fields": [
                    { "name": "id", "type": "string", "required": true },
                    { "name": "n", "type": "number" }
                ] },
                "traits": [{
                    "name": "Prober",
                    "linkedEntity": "Probe",
                    "config": { "items": {
                        "type": "[Cell]",
                        "default": default,
                        "items": { "type": "union", "values": ["string", "array"], "properties": {
                            "string": { "name": "string", "type": "string" },
                            "array": { "name": "array", "type": "array", "items": { "type": "union", "values": ["Cell"] } }
                        } }
                    } },
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "RUN",
                            "effects": [["set", "@entity.n", ["array/len", "@config.items"]]] }]
                    }
                }],
                "pages": []
            }]
        }))
        .expect("probe program");
        let TraitReference::Inline(t) = &mut schema.orbitals[0].traits[0] else {
            panic!("inline trait")
        };
        let t = Arc::make_mut(t);
        apply_inline_config_defaults(t);
        crate::phases::validation::effect::record_declared_shapes(&mut schema).expect("the probe types have shapes");
        let TraitReference::Inline(t) = &schema.orbitals[0].traits[0] else {
            panic!("inline trait")
        };
        let effect = first_effect(t);
        let SExpression::Array(parts) = &effect else {
            panic!("set effect: {effect:?}")
        };
        orbital_core_eval::evaluator::Evaluator::new()
            .evaluate(
                &parts[2],
                &orbital_core_eval::evaluator::context::BindingContext::new(),
            )
            .map_err(|e| e.to_string())
    }

    #[test]
    fn a_recursive_union_knob_list_is_checked_element_by_element() {
        assert_eq!(
            recursive_union_knob_len(serde_json::json!(["a", ["b", ["c"]], "d"])),
            Ok(orbital_core_base::value::Value::Number(3.0))
        );
    }

    #[test]
    fn control_the_kernel_does_not_check_a_knob_list_against_its_declared_union() {
        // The declared type is static: refusing an element outside the union is the validator's knob check.
        assert_eq!(
            recursive_union_knob_len(serde_json::json!(["a", ["b", 1]])),
            Ok(orbital_core_base::value::Value::Number(2.0))
        );
    }
}

/// `rewrite_payload_entity_refs` — the ONE owner for both `PayloadField`
/// entity markers (`field_type` type-strings AND the `entity` marker itself,
/// B4-C's "the declared entity this field's value IS an instance of").
/// Called from all three entity-rename sites (`apply_overrides_to_trait`'s
/// linked-entity rebind — which also covers the same-alias pulled-sibling
/// path, since it calls the same function — `identity_normalize`, and the
/// orbital-import splice), so a white-box test of the function itself covers
/// every call site's actual substitution shape (a straight rebind map, a
/// prefix-rename map, an out-of-orbital retarget map — all just
/// `orbital_core_base::collections::IndexMap<String, String>` to this function).
#[cfg(test)]
mod payload_entity_marker_tests {
    use orbital_core_base::json_value::{from_json_value};
    use super::*;
    use serde_json::json;

    fn trait_with_payload_fields(fields: serde_json::Value) -> TraitDefinition {
        from_json_value(&json!({
            "name": "T",
            "linkedEntity": "ConfirmAction",
            "stateMachine": {
                "states": [ { "name": "idle", "isInitial": true } ],
                "events": [ { "key": "DELETE", "payloadSchema": fields } ],
                "transitions": []
            }
        }))
        .expect("trait fixture deserializes")
    }

    fn payload_fields(td: &TraitDefinition) -> &[PayloadField] {
        td.state_machine.events.as_ref().expect("events carried")[0]
            .payload_schema
            .as_ref()
            .expect("payloadSchema carried")
    }

    /// Scalar entity-typed field (`row: ConfirmAction`, flattened to
    /// `field_type: "object"` + `entity: "ConfirmAction"`) follows a rebind —
    /// the exact std-notes `NoteDelete` shape (`ConfirmAction -> Note`).
    #[test]
    fn scalar_entity_marker_follows_rebind() {
        let mut td = trait_with_payload_fields(json!([
            { "name": "id", "type": "string" },
            { "name": "row", "type": "object", "entity": "ConfirmAction" }
        ]));
        let mut subs = orbital_core_base::collections::IndexMap::default();
        subs.insert("ConfirmAction".to_string(), "Note".to_string());
        rewrite_payload_entity_refs(&mut td, &subs);
        let fields = payload_fields(&td);
        assert_eq!(fields[0].entity, None, "non-entity field untouched");
        assert_eq!(
            fields[1].entity.as_deref(),
            Some("Note"),
            "scalar entity marker must follow the rebind"
        );
    }

    /// Array-form entity-typed field (`rows: [ConfirmAction]`, flattened to
    /// `field_type: "[object]"` — `entity` still names the ELEMENT type, not
    /// an array spelling) follows the same rebind.
    #[test]
    fn array_form_entity_marker_follows_rebind() {
        let mut td = trait_with_payload_fields(json!([
            { "name": "rows", "type": "[object]", "entity": "ConfirmAction" }
        ]));
        let mut subs = orbital_core_base::collections::IndexMap::default();
        subs.insert("ConfirmAction".to_string(), "Note".to_string());
        rewrite_payload_entity_refs(&mut td, &subs);
        assert_eq!(payload_fields(&td)[0].entity.as_deref(), Some("Note"));
    }

    /// A `T.f` payload field (`tagId : Tag.id`) names `T` in `projectedFrom`;
    /// it follows the rebind like the entity marker does. Control: a
    /// projection of an entity the rebind does not touch stays put.
    #[test]
    fn projected_from_follows_rebind() {
        let mut td = trait_with_payload_fields(json!([
            { "name": "tagId", "type": "string", "projectedFrom": { "type": "ConfirmAction", "field": "id" } },
            { "name": "other", "type": "string", "projectedFrom": { "type": "Elsewhere", "field": "id" } },
            { "name": "named", "type": "object", "projectedFrom": { "type": "ConfirmAction" } }
        ]));
        let mut subs = orbital_core_base::collections::IndexMap::default();
        subs.insert("ConfirmAction".to_string(), "Note".to_string());
        rewrite_payload_entity_refs(&mut td, &subs);
        let fields = payload_fields(&td);
        assert_eq!(
            fields[0]
                .projected_from
                .as_ref()
                .map(|p| p.type_name.as_str()),
            Some("Note")
        );
        assert_eq!(
            fields[0]
                .projected_from
                .as_ref()
                .and_then(|p| p.field.as_deref()),
            Some("id")
        );
        assert_eq!(
            fields[1]
                .projected_from
                .as_ref()
                .map(|p| p.type_name.as_str()),
            Some("Elsewhere")
        );
        assert_eq!(
            fields[2]
                .projected_from
                .as_ref()
                .map(|projection| projection.type_name.as_str()),
            Some("Note")
        );
        assert!(fields[2].projected_from.as_ref().unwrap().field.is_none());
    }

    /// A nested `properties` entity marker (an entity-typed field several
    /// levels inside an anonymous struct payload) is reached by recursion.
    #[test]
    fn nested_properties_entity_marker_follows_rebind() {
        let mut td = trait_with_payload_fields(json!([
            {
                "name": "wrapper",
                "type": "object",
                "properties": [
                    { "name": "inner", "type": "object", "entity": "ConfirmAction" }
                ]
            }
        ]));
        let mut subs = orbital_core_base::collections::IndexMap::default();
        subs.insert("ConfirmAction".to_string(), "Note".to_string());
        rewrite_payload_entity_refs(&mut td, &subs);
        let outer = &payload_fields(&td)[0];
        let inner = &outer.properties.as_ref().expect("properties carried")[0];
        assert_eq!(inner.entity.as_deref(), Some("Note"));
    }

    /// The orbital-import splice's prefix-rename shape (`Widget ->
    /// LocalWidget`) — same function, different substitution map, same
    /// contract.
    #[test]
    fn entity_marker_follows_a_splice_prefix_rename() {
        let mut td = trait_with_payload_fields(json!([
            { "name": "row", "type": "object", "entity": "Widget" }
        ]));
        let mut subs = orbital_core_base::collections::IndexMap::default();
        subs.insert("Widget".to_string(), "LocalWidget".to_string());
        rewrite_payload_entity_refs(&mut td, &subs);
        assert_eq!(
            payload_fields(&td)[0].entity.as_deref(),
            Some("LocalWidget")
        );
    }

    /// The Stage B `entities {}` out-of-orbital retarget shape (`Other ->
    /// ConsumerOther`) — same function, same contract.
    #[test]
    fn entity_marker_follows_an_entities_block_retarget() {
        let mut td = trait_with_payload_fields(json!([
            { "name": "row", "type": "object", "entity": "Other" }
        ]));
        let mut subs = orbital_core_base::collections::IndexMap::default();
        subs.insert("Other".to_string(), "ConsumerOther".to_string());
        rewrite_payload_entity_refs(&mut td, &subs);
        assert_eq!(
            payload_fields(&td)[0].entity.as_deref(),
            Some("ConsumerOther")
        );
    }

    /// A field naming an entity NOT in the substitution map is left alone —
    /// only declared renames apply, never a heuristic match.
    #[test]
    fn entity_marker_naming_an_unrelated_entity_is_untouched() {
        let mut td = trait_with_payload_fields(json!([
            { "name": "row", "type": "object", "entity": "SomeoneElse" }
        ]));
        let mut subs = orbital_core_base::collections::IndexMap::default();
        subs.insert("ConfirmAction".to_string(), "Note".to_string());
        rewrite_payload_entity_refs(&mut td, &subs);
        assert_eq!(
            payload_fields(&td)[0].entity.as_deref(),
            Some("SomeoneElse")
        );
    }

    fn entity_fixture(name: &str) -> orbital_core_base::schema::EntityDefinition {
        from_json_value(&json!({
            "name": name,
            "persistence": "persistent",
            "fields": [ { "name": "id", "type": "string", "required": true } ]
        }))
        .expect("entity fixture deserializes")
    }

    /// An entity field the shape builder rejects (a bare `array`) must refuse the program when a typed `let` reaches
    /// the entity, not leave the `let` unchecked (G-ORBITAL-CORE-355).
    #[test]
    fn a_typed_record_over_an_entity_whose_shape_cannot_close_is_refused() {
        let trait_with_typed_let = |entity: &str| -> TraitDefinition {
            let shape = json!({ "kind": "reference", "entity": entity }).to_string();
            from_json_value(&json!({
                "name": "T",
                "stateMachine": {
                    "states": [ { "name": "idle", "isInitial": true } ],
                    "transitions": [ {
                        "from": "idle", "to": "idle", "event": "GO",
                        "effects": [["let", [["wr", {}, shape]], 1]]
                    } ]
                }
            }))
            .expect("trait fixture deserializes")
        };
        let entity = |fields: serde_json::Value| -> orbital_core_base::schema::EntityDefinition {
            from_json_value(&json!({ "name": "Pref", "persistence": "runtime", "fields": fields }))
                .expect("entity fixture deserializes")
        };
        let broken = entity(json!([{ "name": "id", "type": "string" }, { "name": "rows", "type": "array" }]));
        let entities = HashMap::from([("Pref".to_string(), broken)]);
        let mut td = trait_with_typed_let("Pref");
        let refused = try_resolve_type_param_sentinels(&mut td, None, &entities, &BTreeMap::new())
            .expect_err("the closure cannot close Pref");
        match &refused {
            InlineError::EntityShapeUnclosed { shape, reason, .. } => {
                assert_eq!(shape, "Pref");
                assert!(reason.contains("rows"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        let sound = entity(json!([{ "name": "id", "type": "string" }, { "name": "rows", "type": "array", "items": { "type": "string" } }]));
        let entities = HashMap::from([("Pref".to_string(), sound)]);
        let mut td = trait_with_typed_let("Pref");
        try_resolve_type_param_sentinels(&mut td, None, &entities, &BTreeMap::new()).expect("control: a closing entity resolves");
    }

    #[test]
    fn recorded_shape_rewrite_is_memoised_per_declaration_text() {
        let declaration = r#"{"version":1,"name":"Item","type":{"kind":"reference","entity":"Item"}}"#;
        let expr = || orbital_core_base::json_value::from_json_value::<SExpression>(&json!(["do", ["let", [["x", "any", declaration]], "x"], ["let", [["y", "any", declaration]], "y"]])).unwrap();
        let rename = |shape: &mut orbital_core_base::ir::types::DeclaredShape| {
            shape.name = Some("Renamed".to_string());
            true
        };
        let mut calls = 0;
        let (mut memo, mut memoised) = (RecordedShapeMemo::new(), expr());
        assert!(rewrite_recorded_shapes(&mut memoised, &mut memo, &mut |shape| {
            calls += 1;
            rename(shape)
        }));
        assert_eq!(calls, 1);
        let mut fresh = expr();
        let mut unshared = 0;
        for _ in 0..2 {
            let mut single = RecordedShapeMemo::new();
            let mut one = expr();
            rewrite_recorded_shapes(&mut one, &mut single, &mut |shape| {
                unshared += 1;
                rename(shape)
            });
        }
        assert_eq!(unshared, 2);
        rewrite_recorded_shapes(&mut fresh, &mut RecordedShapeMemo::new(), &mut |shape| rename(shape));
        assert_eq!(memoised, fresh);
    }

    /// B4-V4: `resolve_type_param_sentinels`' `@entity` self-ref arm
    /// (`resolve_sentinel_fields`) must stamp `PayloadField.entity`, not
    /// just `field_type`/`properties` — the same marker the LITERAL `row :
    /// Note` lowering-time annotation carries (B4-C). Before the fix,
    /// std-notes' `NotePersistor.DO_UPDATE.data` (declared `data :
    /// @entity!`) had `properties` but no `entity` key even though its
    /// source was the self-ref sentinel. Uses the `state_machine.events[]`
    /// shape a `listens { EVENT { data: @entity! } }` declaration lowers
    /// to.
    #[test]
    fn entity_sentinel_stamps_the_entity_marker() {
        let mut td = trait_with_payload_fields(json!([
            { "name": "id", "type": "string" },
            { "name": "data", "type": "@entity" }
        ]));
        let note = entity_fixture("Note");
        let changed = resolve_type_param_sentinels(
            &mut td,
            Some(&note),
            &HashMap::new(),
            &BTreeMap::new(),
        );
        assert!(changed);
        let fields = payload_fields(&td);
        assert_eq!(fields[1].field_type, "object");
        assert!(fields[1].properties.is_some(), "entity fields spliced in");
        assert_eq!(
            fields[1].entity.as_deref(),
            Some("Note"),
            "the @entity self-ref sentinel must stamp the SAME entity marker the literal annotation does"
        );
    }

    /// The array form (`data : [@entity!]`) gets the same marker.
    #[test]
    fn array_entity_sentinel_stamps_the_entity_marker() {
        let mut td = trait_with_payload_fields(json!([
            { "name": "rows", "type": "[@entity]" }
        ]));
        let note = entity_fixture("Note");
        resolve_type_param_sentinels(
            &mut td,
            Some(&note),
            &HashMap::new(),
            &BTreeMap::new(),
        );
        let fields = payload_fields(&td);
        assert_eq!(fields[0].field_type, "[object]");
        assert_eq!(fields[0].entity.as_deref(), Some("Note"));
    }

    /// Stage C: the "legacy alias sentinel" arm — a bare `$Name` sentinel
    /// with NO declared trait type param of that name (so it never reaches
    /// `subs`) — is the one `resolve_sentinel_fields` arm that never
    /// stamped `PayloadField.entity` while arms 1 (`@entity` self-ref) and
    /// 2 (`ParamSub::Entity`) above already do (asymmetry found during the
    /// orbital-import Stage C span/extend program). Fixed to stamp the
    /// same marker.
    #[test]
    fn legacy_alias_sentinel_stamps_the_entity_marker() {
        let mut td = trait_with_payload_fields(json!([
            { "name": "row", "type": "$SomeUndeclaredAlias" }
        ]));
        let note = entity_fixture("Note");
        let changed = resolve_type_param_sentinels(
            &mut td,
            Some(&note),
            &HashMap::new(),
            &BTreeMap::new(),
        );
        assert!(changed);
        let fields = payload_fields(&td);
        assert_eq!(fields[0].field_type, "object");
        assert!(fields[0].properties.is_some(), "entity fields spliced in");
        assert_eq!(
            fields[0].entity.as_deref(),
            Some("Note"),
            "the legacy alias sentinel (arm 4) must stamp the SAME entity marker arms 1-2 do"
        );
    }

    /// End-to-end: the marker `resolve_type_param_sentinels` just stamped
    /// on a trait bound to `Note` must ITSELF follow a LATER entity rename
    /// (an outer `-> Entity` rebind, or the orbital-import splice) through
    /// the SAME `rewrite_payload_entity_refs` owner every other entity
    /// marker already flows through — proving "it must follow rename/
    /// rebind like the literal marker does" end-to-end, not just that the
    /// initial stamp lands.
    #[test]
    fn entity_sentinel_marker_then_follows_a_later_rebind() {
        let mut td = trait_with_payload_fields(json!([
            { "name": "data", "type": "@entity" }
        ]));
        let note = entity_fixture("Note");
        resolve_type_param_sentinels(
            &mut td,
            Some(&note),
            &HashMap::new(),
            &BTreeMap::new(),
        );
        assert_eq!(payload_fields(&td)[0].entity.as_deref(), Some("Note"));

        // A later rename (e.g. this trait rides an orbital-import splice
        // that prefixes every closure entity) must retarget the marker
        // through the SAME general walker, not a parallel one.
        let mut subs = orbital_core_base::collections::IndexMap::default();
        subs.insert("Note".to_string(), "LocalNote".to_string());
        rewrite_payload_entity_refs(&mut td, &subs);
        assert_eq!(payload_fields(&td)[0].entity.as_deref(), Some("LocalNote"));
    }

    /// A trait `(e : Type = string)` whose listened `accepted : [e]` and emitted `entries : [e]` and `entry : e` all
    /// name the parameter; `type_args` is the call site's binding, if any.
    fn generic_trait(type_args: serde_json::Value) -> TraitDefinition {
        let list = json!({
            "name": "accepted", "type": "[$e]",
            "items": { "name": "", "type": "$e", "projectedFrom": { "type": "e" } }
        });
        let mut td: TraitDefinition = from_json_value(&json!({
            "name": "LookupRun",
            "typeParams": [ { "name": "e", "kind": "Type", "default": "string" } ],
            "typeArgs": type_args,
            "emits": [ { "event": "OUT", "payloadSchema": [
                { "name": "entries", "type": "[$e]", "items": { "name": "", "type": "$e" } },
                { "name": "entry", "type": "$e" }
            ] } ],
            "stateMachine": {
                "states": [ { "name": "idle", "isInitial": true } ],
                "events": [ { "key": "LOOKUP", "payloadSchema": [ list ] } ],
                "transitions": []
            }
        }))
        .expect("generic trait fixture deserializes");
        if td.type_args.as_ref().is_some_and(|args| args.is_empty()) {
            td.type_args = None;
        }
        td
    }

    fn shape_of(
        td: &TraitDefinition,
        listened: bool,
        name: &str,
    ) -> orbital_core_base::ir::OirType {
        let fields = if listened {
            payload_fields(td)
        } else {
            td.emits.as_ref().expect("emits carried")[0]
                .payload_schema
                .as_ref()
                .expect("payloadSchema carried")
        };
        let field = fields
            .iter()
            .find(|f| f.name == name)
            .expect("field carried");
        orbital_core_base::ir::types::payload_field_shape(field).unwrap()
    }

    /// A type parameter that falls back to its declared default is substituted in a listened list's element too, so the
    /// listen side and the emit side read the same type (the stale `items` kept `$e` and the emit side read `string`).
    #[test]
    fn a_defaulted_type_parameter_resolves_a_listened_list_element_like_the_emitted_field() {
        use orbital_core_base::ir::OirType;
        let mut td = generic_trait(json!({}));
        assert!(resolve_type_param_sentinels(
            &mut td,
            None,
            &HashMap::new(),
            &BTreeMap::new()
        ));
        assert_eq!(
            shape_of(&td, true, "accepted"),
            OirType::array(OirType::String)
        );
        assert_eq!(
            shape_of(&td, false, "entries"),
            OirType::array(OirType::String)
        );
        assert_eq!(shape_of(&td, false, "entry"), OirType::String);
        assert!(
            payload_fields(&td)[0].items.is_none(),
            "the sentinel element is gone with the sentinel"
        );
    }

    /// G-ORBITAL-COMPILER-022: a type parameter nested inside an answer record (`value : { found, value : a }`) is
    /// substituted like a top-level one, and a nested field naming no parameter is left as it was.
    #[test]
    fn a_type_parameter_nested_in_a_record_field_resolves_to_the_binding() {
        use orbital_core_base::ir::OirType;
        let mut td: TraitDefinition = from_json_value(&json!({
            "name": "AnswerCache",
            "typeParams": [ { "name": "e", "kind": "Type", "default": "string" } ],
            "typeArgs": { "e": "number" },
            "stateMachine": {
                "states": [ { "name": "idle", "isInitial": true } ],
                "events": [ { "key": "CACHE_READ", "payloadSchema": [
                    { "name": "value", "type": "object", "properties": [
                        { "name": "found", "type": "boolean" },
                        { "name": "value", "type": "$e" },
                        { "name": "values", "type": "[$e]", "items": { "name": "", "type": "$e" } }
                    ] }
                ] } ],
                "transitions": []
            }
        }))
        .expect("nested fixture deserializes");
        assert!(resolve_type_param_sentinels(&mut td, None, &HashMap::new(), &BTreeMap::new()));
        let outer = &payload_fields(&td)[0];
        let nested = outer.properties.as_deref().expect("nested record kept");
        let shape = |name: &str| {
            orbital_core_base::ir::types::payload_field_shape(nested.iter().find(|f| f.name == name).expect("nested field")).unwrap()
        };
        assert_eq!(shape("value"), OirType::Number);
        assert_eq!(shape("values"), OirType::array(OirType::Number));
        assert_eq!(shape("found"), OirType::Boolean);
    }

    /// EDGE: a call-site binding that differs from the parameter's default wins on both sides.
    #[test]
    fn a_bound_type_parameter_differing_from_its_default_resolves_both_sides_to_the_binding() {
        use orbital_core_base::ir::OirType;
        let mut td = generic_trait(json!({ "e": "number" }));
        resolve_type_param_sentinels(
            &mut td,
            None,
            &HashMap::new(),
            &BTreeMap::new(),
        );
        assert_eq!(
            shape_of(&td, true, "accepted"),
            OirType::array(OirType::Number)
        );
        assert_eq!(
            shape_of(&td, false, "entries"),
            OirType::array(OirType::Number)
        );
        assert_eq!(shape_of(&td, false, "entry"), OirType::Number);
    }

    /// CONTROL: an unresolvable parameter (no binding, no default) keeps its sentinel on both sides, element included.
    #[test]
    fn an_unbound_type_parameter_without_a_default_stays_the_same_variable_on_both_sides() {
        use orbital_core_base::ir::OirType;
        let mut td = generic_trait(json!({}));
        td.type_params = Some(vec![orbital_core_base::schema::TraitTypeParamDef {
            name: orbital_core_base::schema::NonEmptyText::lit("e"),
            kind: orbital_core_base::schema::NonEmptyText::lit("Type"),
            default: None,
        }]);
        resolve_type_param_sentinels(
            &mut td,
            None,
            &HashMap::new(),
            &BTreeMap::new(),
        );
        let var = OirType::Var {
            name: "e".into(),
        };
        assert_eq!(shape_of(&td, true, "accepted"), OirType::array(var.clone()));
        assert_eq!(shape_of(&td, false, "entries"), OirType::array(var.clone()));
        assert_eq!(shape_of(&td, false, "entry"), var);
    }

    /// An Entity-kind parameter bound to an entity replaces a listened list's element with the row, dropping the
    /// stale sentinel element.
    #[test]
    fn an_entity_bound_type_parameter_drops_the_stale_list_element() {
        let mut td = trait_with_payload_fields(json!([
            { "name": "rows", "type": "[$r]", "items": { "name": "", "type": "$r" } }
        ]));
        td.type_params = Some(vec![orbital_core_base::schema::TraitTypeParamDef {
            name: orbital_core_base::schema::NonEmptyText::lit("r"),
            kind: orbital_core_base::schema::NonEmptyText::lit("Entity"),
            default: None,
        }]);
        let note = entity_fixture("Note");
        resolve_type_param_sentinels(
            &mut td,
            Some(&note),
            &HashMap::new(),
            &BTreeMap::new(),
        );
        let field = &payload_fields(&td)[0];
        assert_eq!(field.field_type, "[object]");
        assert_eq!(field.entity.as_deref(), Some("Note"));
        assert!(field.items.is_none());
    }

    /// An Entity-kind parameter with a declared default resolves to that default, not to the trait's linked entity;
    /// only a parameter with neither a binding nor a default falls back to the linked entity.
    #[test]
    fn an_entity_kind_type_parameter_with_a_declared_default_resolves_to_the_default_not_the_linked_entity() {
        let make = |default: Option<&str>| {
            let mut td = trait_with_payload_fields(json!([{ "name": "request", "type": "$r" }]));
            td.type_params = Some(vec![orbital_core_base::schema::TraitTypeParamDef {
                name: orbital_core_base::schema::NonEmptyText::lit("r"),
                kind: orbital_core_base::schema::NonEmptyText::lit("Entity"),
                default: default.map(|d| orbital_core_base::schema::NonEmptyText::new(d.to_string()).expect("default")),
            }]);
            td
        };
        let note = entity_fixture("Note");
        let key: PayloadField =
            from_json_value(&json!({ "name": "key", "type": "string", "required": true })).unwrap();
        let types = BTreeMap::from([("Req".to_string(), vec![key])]);

        let mut td = make(Some("Req"));
        resolve_type_param_sentinels(&mut td, Some(&note), &HashMap::new(), &types);
        assert_eq!(payload_fields(&td)[0].entity, None, "the declared default is not the linked entity");
        assert_eq!(
            payload_fields(&td)[0].projected_from.as_ref().map(|p| p.type_name.as_str()),
            Some("Req"),
            "the substituted field is projected from its alias, so codegen names it"
        );
        match shape_of(&td, true, "request") {
            orbital_core_base::ir::OirType::Struct { fields, .. } => {
                assert_eq!(fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["key"]);
            }
            other => panic!("expected the Req struct, got {other:?}"),
        }

        let mut td = make(None);
        resolve_type_param_sentinels(&mut td, Some(&note), &HashMap::new(), &types);
        assert_eq!(payload_fields(&td)[0].entity.as_deref(), Some("Note"), "control: no default falls back to the linked entity");
    }

    /// A record bound to a type variable keeps each member's declared type: a map stays a map, as the same
    /// member declared plainly does.
    #[test]
    fn a_map_member_of_a_bound_record_keeps_its_map_type() {
        let map = json!({
            "name": "relationsData", "type": "Map<string,[string]>",
            "items": { "name": "", "type": "[string]", "items": { "name": "", "type": "string" } }
        });
        let mut td = trait_with_payload_fields(json!([{ "name": "value", "type": "$a" }, map.clone()]));
        td.type_params = Some(vec![orbital_core_base::schema::TraitTypeParamDef {
            name: orbital_core_base::schema::NonEmptyText::lit("a"),
            kind: orbital_core_base::schema::NonEmptyText::lit("Type"),
            default: Some(orbital_core_base::schema::NonEmptyText::lit("Answer")),
        }]);
        let member: PayloadField = from_json_value(&map).unwrap();
        let types = BTreeMap::from([("Answer".to_string(), vec![member])]);
        resolve_type_param_sentinels(&mut td, None, &HashMap::new(), &types);
        let fields = payload_fields(&td);
        let bound = fields[0].properties.as_deref().expect("the bound record");
        assert_eq!(bound[0].field_type, "Map<string,[string]>", "{bound:?}");
        assert_eq!(fields[1].field_type, "Map<string,[string]>", "control: declared plainly");
    }

    fn trait_with_emit(
        event: &str,
        payload_entity: Option<&str>,
        schema: serde_json::Value,
    ) -> TraitDefinition {
        from_json_value(&json!({
            "name": "T",
            "linkedEntity": "Item",
            "emits": [ { "event": event, "payloadEntity": payload_entity, "payloadSchema": schema } ],
            "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "transitions": [] }
        }))
        .expect("trait-with-emit fixture deserializes")
    }

    fn entity_with_fields(
        name: &str,
        fields: &[(&str, &str)],
    ) -> orbital_core_base::schema::EntityDefinition {
        from_json_value(&json!({
            "name": name,
            "persistence": "persistent",
            "fields": fields.iter().map(|(n, t)| json!({ "name": n, "type": t })).collect::<Vec<_>>()
        }))
        .expect("entity_with_fields fixture deserializes")
    }

    /// G4 (`Almadar_Compiler_Gaps.md` §82): the core of the fix. An emit
    /// stamped `payloadEntity: "Item"` (the bare `type X = Event Item`
    /// alias form) carries a STALE flattened `payloadSchema` — frozen at
    /// the atom's own compile time, before a downstream orbital-import's
    /// `fields{}` rename (`hourlyRate` -> `billRate`) and `extend{}`
    /// addition (`workspaceId`) touched the entity. `resolve_type_param_
    /// sentinels` must re-derive the schema from `entities_by_name["Item"]`
    /// — the entity as it stands AFTER those overrides — not leave the
    /// frozen list in place.
    /// §97: a persist-success row payload re-derived on a rebound host keeps
    /// the ATOM's required set — the host's merged `name!` is not required
    /// (the atom's create never supplies it) — and drops `@intrinsic` fields.
    #[test]
    fn payload_entity_marker_keeps_atom_required_flags_and_drops_intrinsic_fields() {
        let mut td = trait_with_emit(
            "PostCreated",
            Some("Message"),
            json!([
                { "name": "id", "type": "string", "required": true },
                { "name": "content", "type": "string", "required": true }
            ]),
        );
        let message: orbital_core_base::schema::EntityDefinition = from_json_value(&json!({
            "name": "Message",
            "persistence": "persistent",
            "fields": [
                { "name": "id", "type": "string", "required": true },
                { "name": "content", "type": "string", "required": true },
                { "name": "name", "type": "string", "required": true },
                { "name": "draft", "type": "string", "intrinsic": true }
            ]
        }))
        .expect("entity fixture deserializes");
        let mut entities = HashMap::new();
        entities.insert("Message".to_string(), message.clone());
        resolve_type_param_sentinels(&mut td, None, &entities, &BTreeMap::new());
        let fields: orbital_core_base::value::Shared<Vec<PayloadField>> = td.emits.as_ref().expect("emits carried")[0]
            .payload_schema
            .clone()
            .expect("payloadSchema carried");
        let by_name: orbital_core_base::collections::IndexMap<&str, &PayloadField> =
            fields.iter().map(|f| (f.name.as_str(), f)).collect();
        assert_eq!(by_name["id"].required, Some(true));
        assert_eq!(by_name["content"].required, Some(true));
        assert_eq!(
            by_name["name"].required, None,
            "host-merged required must not leak into the row payload"
        );
        assert!(
            !by_name.contains_key("draft"),
            "@intrinsic fields never appear on a row payload"
        );
    }

    #[test]
    fn a_trait_parameter_binds_the_type_variables_of_its_config_shapes() {
        let trait_with = |args: serde_json::Value| -> TraitDefinition {
            from_json_value(&json!({
                "name": "T",
                "linkedEntity": "Item",
                "typeParams": [ { "name": "v", "kind": "Type" }, { "name": "e", "kind": "Entity" }, { "name": "w", "kind": "Type" } ],
                "typeArgs": args,
                "config": {
                    "rows": { "type": "[Row]", "items": { "type": "object", "properties": {
                        "value": { "name": "value", "type": "$v", "required": true },
                        "owner": { "name": "owner", "type": "$e" },
                        "other": { "name": "other", "type": "$w" }
                    } } }
                },
                "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "transitions": [] }
            }))
            .expect("fixture deserializes")
        };
        let item = entity_with_fields("Item", &[("id", "string"), ("title", "string")]);
        let entities = HashMap::from([("Item".to_string(), item.clone())]);
        let mut td = trait_with(json!({ "v": "number" }));
        resolve_type_param_sentinels(&mut td, Some(&item), &entities, &BTreeMap::new());
        let members = td.config.as_ref().expect("config")["rows"]
            .items
            .as_ref()
            .and_then(|i| i.properties.clone())
            .expect("row members");
        assert_eq!(members["value"].field_type, FieldType::Number);
        assert_eq!(
            members["value"].required,
            Some(true),
            "the occurrence keeps its own flags"
        );
        assert_eq!(
            members["owner"].field_type,
            FieldType::Object,
            "Entity kind defaults to the bound row"
        );
        assert!(members["owner"]
            .properties
            .as_ref()
            .expect("row")
            .contains_key("title"));
        assert_eq!(
            members["other"].field_type,
            FieldType::type_var("w"),
            "control: no argument, no binding"
        );
    }

    #[test]
    fn a_config_knob_typed_by_a_trait_parameter_takes_its_binding() {
        let mut td: TraitDefinition = from_json_value(&json!({
            "name": "T",
            "linkedEntity": "Item",
            "typeParams": [ { "name": "v", "kind": "Type" }, { "name": "e", "kind": "Entity" }, { "name": "w", "kind": "Type" } ],
            "typeArgs": { "v": "number" },
            "config": {
                "result": { "type": "$v" },
                "results": { "type": "[$v]" },
                "owner": { "type": "$e" },
                "owners": { "type": "[$e]" },
                "other": { "type": "$w" },
                "plain": { "type": "string" }
            },
            "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "transitions": [] }
        }))
        .expect("fixture deserializes");
        let item = entity_with_fields("Item", &[("id", "string"), ("title", "string")]);
        let entities = HashMap::from([("Item".to_string(), item.clone())]);
        resolve_type_param_sentinels(&mut td, Some(&item), &entities, &BTreeMap::new());
        let config = td.config.as_ref().expect("config");
        assert_eq!(config["result"].field_type, "number");
        assert_eq!(config["results"].field_type, "[number]");
        assert_eq!(config["owner"].field_type, "object");
        assert!(config["owner"]
            .properties
            .as_ref()
            .expect("row")
            .contains_key("title"));
        assert_eq!(config["owners"].field_type, "[object]");
        let row = config["owners"]
            .items
            .as_ref()
            .and_then(|i| i.properties.as_ref())
            .expect("row items");
        assert!(row.contains_key("title"));
        assert_eq!(
            config["other"].field_type, "$w",
            "control: no argument, no binding"
        );
        assert_eq!(
            config["plain"].field_type, "string",
            "control: a concrete knob is untouched"
        );
    }

    #[test]
    fn payload_entity_marker_recomputes_schema_from_the_entitys_current_fields() {
        let mut td = trait_with_emit(
            "ItemUpdated",
            Some("Item"),
            json!([ { "name": "hourlyRate", "type": "number" } ]),
        );
        let item = entity_with_fields(
            "Item",
            &[
                ("id", "string"),
                ("billRate", "number"),
                ("workspaceId", "string"),
            ],
        );
        let mut entities_by_name = HashMap::new();
        entities_by_name.insert("Item".to_string(), item);
        let changed =
            resolve_type_param_sentinels(&mut td, None, &entities_by_name, &BTreeMap::new());
        assert!(changed);
        let emit = &td.emits.as_ref().expect("emits carried")[0];
        let names: Vec<&str> = emit
            .payload_schema
            .as_ref()
            .expect("payloadSchema carried")
            .iter()
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["id", "billRate", "workspaceId"],
            "the stale 'hourlyRate' field must be gone, replaced by the entity's CURRENT field set"
        );
    }

    /// End-to-end with a rename in between: the `payload_entity` marker
    /// itself must follow an entity rename (`rewrite_payload_entity_refs`,
    /// the same owner every other entity marker flows through — orbital-
    /// import's unconditional prefix, or an outer `-> Entity` rebind)
    /// BEFORE the recompute above looks it up, or the lookup misses by
    /// name and the schema is silently left stale.
    #[test]
    fn payload_entity_marker_follows_a_rename_then_recomputes() {
        let mut td = trait_with_emit(
            "ItemUpdated",
            Some("Item"),
            json!([ { "name": "hourlyRate", "type": "number" } ]),
        );
        let mut subs = orbital_core_base::collections::IndexMap::default();
        subs.insert("Item".to_string(), "LocalItem".to_string());
        rewrite_payload_entity_refs(&mut td, &subs);
        assert_eq!(
            td.emits.as_ref().unwrap()[0].payload_entity.as_deref(),
            Some("LocalItem")
        );

        let local_item =
            entity_with_fields("LocalItem", &[("id", "string"), ("billRate", "number")]);
        let mut entities_by_name = HashMap::new();
        entities_by_name.insert("LocalItem".to_string(), local_item);
        resolve_type_param_sentinels(&mut td, None, &entities_by_name, &BTreeMap::new());
        let names: Vec<&str> = td.emits.as_ref().unwrap()[0]
            .payload_schema
            .as_ref()
            .unwrap()
            .iter()
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(names, vec!["id", "billRate"]);
    }

    /// Defensive fallback: a `payload_entity` naming an entity NOT in this
    /// orbital's set (should not happen in practice — every stamp names the
    /// trait's own closure) leaves the payload untouched rather than
    /// panicking or clearing it.
    #[test]
    fn payload_entity_marker_naming_an_unknown_entity_is_left_untouched() {
        let mut td = trait_with_emit(
            "ItemUpdated",
            Some("Ghost"),
            json!([ { "name": "hourlyRate", "type": "number" } ]),
        );
        let changed = resolve_type_param_sentinels(
            &mut td,
            None,
            &HashMap::new(),
            &BTreeMap::new(),
        );
        assert!(!changed);
        let names: Vec<&str> = td.emits.as_ref().unwrap()[0]
            .payload_schema
            .as_ref()
            .unwrap()
            .iter()
            .map(|f| f.name.as_str())
            .collect();
        assert_eq!(names, vec!["hourlyRate"]);
    }
}

#[cfg(test)]
mod native_record_generic_metadata_tests {
    use orbital_core_base::json_value::{from_json_value};
    use super::*;
    use serde_json::json;

    fn alias() -> PayloadField {
        from_json_value(&json!({
            "name": "", "type": "object", "nullable": true,
            "properties": [{ "name": "rows", "type": "[string]", "nullable": false,
                "items": { "name": "", "type": "string", "nullable": true } }],
            "additionalProperties": { "name": "", "type": "[number]", "nullable": false,
                "items": { "name": "", "type": "number", "nullable": true } }
        }))
        .unwrap()
    }

    #[test]
    fn native_record_generic_alias_retains_its_nullable_shape() {
        let shape = param_sub_field(&ParamSub::Struct(vec![alias()], "A".to_string())).unwrap();
        assert_eq!(shape.field_type, FieldType::Object);
        assert_eq!(shape.nullable, Some(true));
        let properties = shape.properties.unwrap();
        assert!(properties.contains_key("rows"));
        assert!(!properties.contains_key(""));
        assert_eq!(
            properties["rows"].items.as_ref().unwrap().nullable,
            Some(true)
        );
        let extra = shape.additional_properties.unwrap();
        assert_eq!(extra.field_type, FieldType::Array);
        assert_eq!(extra.items.as_ref().unwrap().nullable, Some(true));
    }

    #[test]
    fn native_record_generic_carrier_conversion_keeps_list_depth_and_scalar_kind() {
        use orbital_core_base::ir::types::{field_shape, payload_field_shape, OirType};
        for tag in ["string", "[string]", "[[string]]"] {
            let payload: PayloadField = from_json_value(&json!({
                "name": "result", "type": tag, "required": true, "nullable": false
            }))
            .unwrap();
            let field = super::super::sigil_types::field_of(&payload);
            assert_eq!(field_shape(&field), payload_field_shape(&payload));
            let returned = super::super::sigil_types::payload_field_of(&field);
            assert_eq!(returned.name, "result");
            assert_eq!(returned.required, Some(true));
            assert_eq!(returned.nullable, Some(false));
            assert_eq!(
                payload_field_shape(&returned).unwrap(),
                payload_field_shape(&payload).unwrap()
            );
            if tag == "string" {
                assert!(matches!(field_shape(&field).unwrap(), OirType::String));
                assert!(field.items.is_none());
            }
        }
    }

    #[test]
    fn native_record_generic_config_preserves_occurrence_and_bound_contracts() {
        let sub = ParamSub::Struct(vec![alias()], "A".to_string());
        let subs = HashMap::from([("V".into(), sub)]);
        let bound: FieldDefinition = from_json_value(&json!({
            "type": "object", "nullable": true,
            "properties": { "rows": { "type": "array", "nullable": false,
                "items": { "type": "string", "nullable": true } } },
            "additionalProperties": { "type": "array", "nullable": false,
                "items": { "type": "number", "nullable": true } }
        }))
        .unwrap();
        let bindings =
            <orbital_core_base::collections::IndexMap<_, _>>::from_iter([("V".into(), bound.clone())]);
        for (tag, array) in [("$V", false), ("[$V]", true)] {
            let mut knob: ConfigField = from_json_value(&json!({
                "type": tag, "required": true, "nullable": false
            }))
            .unwrap();
            assert!(resolve_config_sentinel(&mut knob, &subs, &bindings));
            assert_eq!(knob.required, Some(true));
            assert_eq!(knob.nullable, Some(!array));
            if array {
                assert_eq!(serde_json::to_value(&knob.items).unwrap(), json!(bound));
                assert!(knob.properties.is_none());
                assert!(knob.additional_properties.is_none());
            } else {
                assert_eq!(
                    serde_json::to_value(&knob.properties).unwrap(),
                    json!(bound.properties)
                );
                assert_eq!(
                    serde_json::to_value(&knob.additional_properties).unwrap(),
                    json!(bound.additional_properties)
                );
            }
        }
    }

    #[test]
    fn native_record_generic_payload_preserves_occurrence_and_bound_contracts() {
        let bound = alias();
        let subs = HashMap::from([("V".into(), ParamSub::Struct(vec![bound.clone()], "V".to_string()))]);
        for (tag, array) in [("$V", false), ("[$V]", true)] {
            let mut fields: Vec<PayloadField> = from_json_value(&json!([{
                "name": "result", "type": tag, "required": true, "nullable": false
            }]))
            .unwrap();
            assert!(resolve_sentinel_fields(
                &mut fields,
                None,
                &subs,
                &HashSet::new(),
                &HashMap::new()
            ));
            let result = &fields[0];
            assert_eq!(result.name, "result");
            assert_eq!(result.required, Some(true));
            assert_eq!(result.nullable, Some(!array));
            if array {
                let mut named = bound.clone();
                named.projected_from = Some(orbital_core_base::schema::FieldProjection { type_name: "V".to_string(), field: None }).map(Box::new);
                assert_eq!(result.items.as_deref(), Some(&named), "the item is the bound shape, projected from its alias");
                assert!(result.properties.is_none());
                assert!(result.additional_properties.is_none());
            } else {
                assert_eq!(result.properties, bound.properties);
                assert_eq!(result.additional_properties, bound.additional_properties);
                assert_eq!(result.projected_from.as_ref().map(|p| p.type_name.as_str()), Some("V"));
            }
        }
    }
}

#[cfg(test)]
mod unchanged_rewrite_tests {
    use orbital_core_base::json_value::{from_json_str, from_json_value};
    use super::*;
    use serde_json::json;

    fn expr(value: serde_json::Value) -> SExpression {
        from_json_value(&value).expect("expression")
    }

    fn map(pairs: &[(&str, &str)]) -> orbital_core_base::collections::IndexMap<String, String> {
        pairs.iter().map(|(from, to)| (from.to_string(), to.to_string())).collect()
    }

    #[test]
    fn identifiers_that_name_no_substitution_stay_the_shared_tree() {
        let original = expr(json!(["do", ["fetch", "Other"], ["set", "@Other.name", "x"], {"entity": "Other"}]));
        let mut rewritten = original.clone();
        rewrite_identifiers(&mut rewritten, &map(&[("Old", "New")]), &map(&[("GO", "GONE")]));
        assert!(rewritten.same_node(&original), "nothing renamed means nothing copied");
    }

    #[test]
    fn control_identifiers_that_name_a_substitution_are_rewritten() {
        let mut rewritten = expr(json!(["do", ["fetch", "Old"], ["set", "@Old.name", "x"], ["emit", "GO"], {"entity": "Old"}]));
        rewrite_identifiers(&mut rewritten, &map(&[("Old", "New")]), &map(&[("GO", "GONE")]));
        assert_eq!(
            rewritten,
            expr(json!(["do", ["fetch", "New"], ["set", "@New.name", "x"], ["emit", "GONE"], {"entity": "New"}]))
        );
    }

    #[test]
    fn identifiers_edge_a_name_that_only_prefixes_a_substitution_is_left_alone() {
        let original = expr(json!(["set", "@OldSuffix.name", "x"]));
        let mut rewritten = original.clone();
        rewrite_identifiers(&mut rewritten, &map(&[("Old", "New")]), &map(&[]));
        assert!(rewritten.same_node(&original));
    }

    #[test]
    fn field_paths_of_other_fields_stay_the_shared_tree() {
        let original = expr(json!(["do", ["set", "@entity.title", "@entity.other"], ["object/get", "@entity", "name"]]));
        let mut rewritten = original.clone();
        rewrite_entity_field_paths(&mut rewritten, &map(&[("heading", "title2")]));
        assert!(rewritten.same_node(&original));
    }

    #[test]
    fn control_field_paths_of_a_renamed_field_are_rewritten() {
        let mut rewritten = expr(json!(["do", ["set", "@entity.heading.x", 1], ["object/get", "@entity", "heading"], {"field": "heading"}]));
        rewrite_entity_field_paths(&mut rewritten, &map(&[("heading", "title")]));
        assert_eq!(
            rewritten,
            expr(json!(["do", ["set", "@entity.title.x", 1], ["object/get", "@entity", "title"], {"field": "title"}]))
        );
    }

    #[test]
    fn config_bindings_of_unset_knobs_stay_the_shared_tree() {
        let original = expr(json!(["render-ui", "main", {"type": "typography", "content": "@config.missing"}]));
        let mut rewritten = original.clone();
        let mut subs = orbital_core_base::schema::SObject::new();
        subs.insert("title".into(), SExpression::string("Hello"));
        rewrite_config_bindings(&mut rewritten, &subs, &orbital_core_base::schema::SObject::new());
        assert!(rewritten.same_node(&original));
    }

    #[test]
    fn control_config_bindings_of_set_knobs_are_substituted() {
        let mut rewritten = expr(json!(["render-ui", "main", {"type": "typography", "content": "@config.title"}]));
        let mut subs = orbital_core_base::schema::SObject::new();
        subs.insert("title".into(), SExpression::string("Hello"));
        rewrite_config_bindings(&mut rewritten, &subs, &orbital_core_base::schema::SObject::new());
        assert_eq!(rewritten, expr(json!(["render-ui", "main", {"type": "typography", "content": "Hello"}])));
    }

    fn shared_trait() -> TraitDefinition {
        from_json_value(&json!({
            "name": "T",
            "linkedEntity": "Task",
            "emits": [ { "event": "DONE", "payloadSchema": [ { "name": "row", "type": "Task" } ] } ],
            "listens": [ { "event": "GO", "triggers": "GO" } ],
            "stateMachine": {
                "states": [ { "name": "idle", "isInitial": true } ],
                "events": [ { "key": "GO", "payloadSchema": [ { "name": "row", "type": "Task" } ] } ],
                "transitions": [ {
                    "from": "idle", "to": "idle", "event": "GO",
                    "effects": [ ["render-ui", "main", {"type": "typography", "content": "@config.title"}] ]
                } ]
            }
        }))
        .expect("trait fixture deserializes")
    }

    fn shares_all(a: &TraitDefinition, b: &TraitDefinition) -> bool {
        orbital_core_base::value::Shared::ptr_eq(&a.state_machine, &b.state_machine)
            && orbital_core_base::value::Shared::ptr_eq(a.emits.as_ref().expect("emits"), b.emits.as_ref().expect("emits"))
            && orbital_core_base::value::Shared::ptr_eq(
                a.listens.as_ref().expect("listens"),
                b.listens.as_ref().expect("listens"),
            )
    }

    #[test]
    fn a_scalar_knob_read_in_an_os_target_position_becomes_the_declared_knob_read() {
        let mut trait_def: TraitDefinition = from_json_value(&json!({
            "name": "T",
            "linkedEntity": "Task",
            "config": {
                "host": { "type": "string", "default": "api.example.test" },
                "port": { "type": "number", "default": 80 }
            },
            "stateMachine": {
                "states": [ { "name": "idle", "isInitial": true } ],
                "events": [ { "key": "GO" } ],
                "transitions": [ {
                    "from": "idle", "to": "idle", "event": "GO",
                    "effects": [
                        ["os/tcp-connect", "@config.host", "@config.port", { "key": "c" }],
                        ["os/tcp-connect", "literal.test", 80, { "key": "d" }],
                        ["set", "@entity.h", "@config.host"]
                    ]
                } ]
            }
        }))
        .expect("trait fixture deserializes");
        let mut subs = orbital_core_base::schema::SObject::new();
        subs.insert("host".into(), SExpression::string("api.example.test"));
        subs.insert("port".into(), SExpression::Number(80.0));
        rewrite_trait_config_bindings(&mut trait_def, &subs, &orbital_core_base::schema::SObject::new());
        let machine = serde_json::to_value(&trait_def.state_machine).expect("machine");
        let effects = &machine["transitions"][0]["effects"];
        assert_eq!(
            effects[0][1],
            json!(["let", [["knob_host", "api.example.test", "{\"kind\":\"string\"}"]], "@knob_host"]),
            "{effects}"
        );
        assert_eq!(
            effects[0][2],
            json!(["let", [["knob_port", 80, "{\"kind\":\"number\"}"]], "@knob_port"]),
            "{effects}"
        );
        assert_eq!(effects[1], json!(["os/tcp-connect", "literal.test", 80, { "key": "d" }]), "control: a literal host stays plain");
        assert_eq!(effects[2], json!(["set", "@entity.h", "api.example.test"]), "control: another position reads the plain literal");
    }

    #[test]
    fn a_union_knob_read_in_an_os_target_position_is_read_as_its_declared_union() {
        let members = json!({
            "string": { "name": "string", "type": "string" },
            "Env": { "name": "Env", "type": "object", "properties": {
                "anchor": { "name": "anchor", "type": "string", "required": true } } }
        });
        let mut trait_def: TraitDefinition = from_json_value(&json!({
            "name": "T",
            "linkedEntity": "Task",
            "config": {
                "inline": { "type": "string", "default": "a.test", "union": true, "values": ["string", "Env"], "properties": members },
                "named": { "type": "HostPart", "default": "b.test", "properties": members },
                "plain": { "type": "string", "default": "c.test" }
            },
            "stateMachine": {
                "states": [ { "name": "idle", "isInitial": true } ],
                "events": [ { "key": "GO" } ],
                "transitions": [ {
                    "from": "idle", "to": "idle", "event": "GO",
                    "effects": [
                        ["os/tcp-connect", "@config.inline", 80, { "key": "a" }],
                        ["os/tcp-connect", "@config.named", 80, { "key": "b" }],
                        ["os/tcp-connect", ["str/concat", "@config.plain", ".x"], 80, { "key": "c" }],
                        ["os/tcp-connect", "literal.test", 80, { "key": "d" }]
                    ]
                } ]
            }
        }))
        .expect("trait fixture deserializes");
        let mut subs = orbital_core_base::schema::SObject::new();
        subs.insert("inline".into(), SExpression::string("a.test"));
        subs.insert("named".into(), SExpression::string("b.test"));
        subs.insert("plain".into(), SExpression::string("c.test"));
        rewrite_trait_config_bindings(&mut trait_def, &subs, &orbital_core_base::schema::SObject::new());
        let machine = serde_json::to_value(&trait_def.state_machine).expect("machine");
        let effects = &machine["transitions"][0]["effects"];
        let slot = |at: usize| -> serde_json::Value {
            let text = effects[at][1][1][0][2].as_str().unwrap_or_else(|| panic!("no declared type in {effects}"));
            from_json_str(text).expect("declared type is JSON")
        };
        assert_eq!(slot(0)["kind"], "union", "{effects}");
        assert_eq!(slot(0)["variants"].as_array().map(Vec::len), Some(2), "{effects}");
        assert_eq!(slot(1), json!({ "kind": "typeref", "name": "HostPart" }), "{effects}");
        assert_eq!(effects[2][1], json!(["str/concat", "c.test", ".x"]), "control: a call that builds the target is not the knob read: {effects}");
        assert_eq!(effects[3], json!(["os/tcp-connect", "literal.test", 80, { "key": "d" }]), "control: a literal host stays plain");
    }

    #[test]
    fn a_trait_whose_rewrites_find_nothing_keeps_sharing_its_machine_emits_and_listens() {
        let source = shared_trait();
        let mut copy = source.clone();
        assert!(shares_all(&source, &copy), "a clone shares before any rewrite");
        rewrite_payload_entity_refs(&mut copy, &map(&[("Other", "Renamed")]));
        let mut subs = orbital_core_base::schema::SObject::new();
        subs.insert("unrelated".into(), SExpression::string("x"));
        rewrite_trait_config_bindings(&mut copy, &subs, &orbital_core_base::schema::SObject::new());
        assert!(shares_all(&source, &copy), "rewrites that match nothing must not copy the trait body");
    }

    #[test]
    fn control_a_rewrite_that_matches_copies_only_the_part_it_changed() {
        let source = shared_trait();
        let mut copy = source.clone();
        let mut subs = orbital_core_base::schema::SObject::new();
        subs.insert("title".into(), SExpression::string("Hello"));
        rewrite_trait_config_bindings(&mut copy, &subs, &orbital_core_base::schema::SObject::new());
        assert!(!orbital_core_base::value::Shared::ptr_eq(&source.state_machine, &copy.state_machine));
        assert!(orbital_core_base::value::Shared::ptr_eq(
            source.emits.as_ref().expect("emits"),
            copy.emits.as_ref().expect("emits")
        ));
        assert_eq!(
            serde_json::to_string(&source.state_machine).expect("source").contains("@config.title"),
            true,
            "the source keeps its own body"
        );
        assert!(serde_json::to_string(&copy.state_machine).expect("copy").contains("Hello"));
    }

    #[test]
    fn payload_entity_renames_copy_the_emits_and_events_they_touch_and_leave_the_source() {
        let source = shared_trait();
        let mut copy = source.clone();
        rewrite_payload_entity_refs(&mut copy, &map(&[("Task", "Job")]));
        let payload_types = |td: &TraitDefinition| {
            let emit = td.emits.as_ref().expect("emits")[0].payload_schema.as_ref().expect("schema")[0].field_type.clone();
            let event = td.state_machine.events.as_ref().expect("events")[0].payload_schema.as_ref().expect("schema")[0]
                .field_type
                .clone();
            (emit, event)
        };
        assert_eq!(payload_types(&source), ("Task".to_string(), "Task".to_string()));
        assert_eq!(payload_types(&copy), ("Job".to_string(), "Job".to_string()));
    }

    #[test]
    fn edge_an_empty_substitution_map_and_a_trait_without_emits_or_listens_share_without_panicking() {
        let mut source = shared_trait();
        source.emits = None;
        source.listens = None;
        let mut copy = source.clone();
        rewrite_payload_entity_refs(&mut copy, &map(&[]));
        rewrite_payload_entity_refs(&mut copy, &map(&[("Task", "Job")]));
        assert!(copy.emits.is_none() && copy.listens.is_none());
        assert!(!orbital_core_base::value::Shared::ptr_eq(&source.state_machine, &copy.state_machine));
    }
}

fn resolve_field_entity_schema(
    field_entity: &mut Option<orbital_core_base::schema::NonEmptyText>,
    payload_schema: &mut Option<orbital_core_base::value::Shared<Vec<PayloadField>>>,
    entities_by_name: &HashMap<String, EntityDefinition>,
    entity_def: Option<&EntityDefinition>,
    subs: &HashMap<String, ParamSub>,
    declared_names: &HashSet<String>,
    explicit_args: Option<&orbital_core_base::collections::IndexMap<String, String>>,
) -> bool {
    let mut slot = field_entity.as_ref().map(ToString::to_string);
    let resolved = resolve_payload_entity_schema(&mut slot, payload_schema, entities_by_name, entity_def, subs, declared_names, explicit_args);
    *field_entity = slot.and_then(|name| entity_text(&name));
    resolved
}

#[cfg(test)]
mod config_default_skip_tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    fn trait_with(content: &str) -> TraitDefinition {
        from_json_value(&json!({
            "name": "T",
            "linkedEntity": "Task",
            "config": { "title": { "type": "string", "default": "Hello" } },
            "stateMachine": {
                "states": [ { "name": "idle", "isInitial": true } ],
                "events": [ { "key": "GO" } ],
                "transitions": [ {
                    "from": "idle", "to": "idle", "event": "GO",
                    "effects": [ ["render-ui", "main", {"type": "typography", "content": content}] ]
                } ]
            }
        }))
        .expect("trait fixture deserializes")
    }

    fn run(content: &str) -> (usize, usize, TraitDefinition) {
        let mut t = trait_with(content);
        orbital_core_base::schema::instantiate::reset_trait_rewrites();
        let outcome = apply_inline_config_defaults(&mut t);
        (orbital_core_base::schema::instantiate::trait_rewrites(), outcome.provenance.len(), t)
    }

    #[test]
    fn a_trait_with_no_config_reference_runs_no_rewrite() {
        let (rewrites, _, t) = run("static");
        assert_eq!(rewrites, 0);
        assert_eq!(serde_json::to_value(&t).unwrap(), serde_json::to_value(trait_with("static")).unwrap());
    }

    #[test]
    fn a_trait_with_a_config_reference_runs_one_rewrite_and_substitutes() {
        let (rewrites, _, t) = run("@config.title");
        assert_eq!(rewrites, 1);
        assert_eq!(serde_json::to_value(&t).unwrap(), serde_json::to_value(trait_with("Hello")).unwrap());
    }

    #[test]
    fn provenance_follows_the_reads_and_the_skip_leaves_it_alone() {
        assert_eq!(run("static").1, 0, "no read, no provenance (as before the skip)");
        assert_eq!(run("@config.title").1, 1);
        assert_eq!(run("Hi @config.title").0, 1, "an embedded token still takes the rewrite path");
    }
}

#[cfg(test)]
mod untouched_trait_sharing_tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;

    fn trait_json(name: &str, payload_type: &str) -> serde_json::Value {
        json!({
            "name": name, "linkedEntity": "Row",
            "stateMachine": {
                "states": [{"name": "idle", "isInitial": true}],
                "events": [{"key": "GO", "payloadSchema": [{"name": "v", "type": payload_type}]}],
                "transitions": [{"from": "idle", "to": "idle", "event": "GO"}]
            }
        })
    }

    #[test]
    fn a_trait_with_no_sentinel_keeps_its_arc_and_a_sentinel_trait_is_rewritten() {
        let plain: Arc<TraitDefinition> = Arc::new(from_json_value(&trait_json("Plain", "string")).expect("trait"));
        let sentinel: Arc<TraitDefinition> = Arc::new(from_json_value(&trait_json("Sentinel", "$e")).expect("trait"));
        let held = (plain.clone(), sentinel.clone());
        let mut orbital: Orbital = from_json_value(&json!({
            "name": "O",
            "entity": {"name": "Row", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}]},
            "traits": []
        }))
        .expect("orbital");
        orbital.traits = vec![TraitReference::Inline(plain), TraitReference::Inline(sentinel)];
        resolve_orbital_type_param_sentinels(&mut orbital).expect("resolves");
        let TraitReference::Inline(after_plain) = &orbital.traits[0] else { panic!("inline") };
        let TraitReference::Inline(after_sentinel) = &orbital.traits[1] else { panic!("inline") };
        assert!(Arc::ptr_eq(after_plain, &held.0));
        assert!(!Arc::ptr_eq(after_sentinel, &held.1));
    }
}
