//! Declared shapes recorded in the resolved program: a `json/parse` / `as` shape naming a program alias gets that
//! alias's type, and a `let` binding's declared type (a local annotation, or a knob's literal bound by
//! `inline::rewrite::declared_list_types`) gets the program types it names. No operator argument is wrapped any more:
//! declared types are static and the kernel checks no argument.

use super::set::ExprReturnCtx;
use super::{GuaranteedPayloads, TraitScopes};
use orbital_core_eval::type_scope::declared_types::DeclaredTypes;
use orbital_core_base::ir::types::{DeclaredShape, OirType, ShapeError};
use orbital_core_base::schema::types::PayloadField;
use orbital_core_base::schema::{
    EntityDefinition, OrbitalSchema, RewriteVisit, SExpression, TraitDefinition,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

#[cfg(test)]
thread_local! {
    static COMPUTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What recording rewrote in one trait: the transitions' and ticks' guards and effects.
#[derive(Clone)]
struct TraitShapes {
    orbital: usize,
    trait_at: usize,
    transitions: Vec<(usize, Option<SExpression>, Option<Vec<SExpression>>)>,
    ticks: Vec<(usize, Option<SExpression>, Vec<SExpression>)>,
}

fn unchanged_list(old: &[SExpression], new: &[SExpression]) -> bool {
    old.len() == new.len() && old.iter().zip(new).all(|(a, b)| a.same_node(b))
}

/// Record the declared list types of `schema`'s operator arguments in place. A trait none of whose expressions
/// changes stays the shared definition.
pub fn record_declared_shapes(schema: &mut OrbitalSchema) -> Result<(), ShapeError> {
    let recorded = {
        let view: &OrbitalSchema = schema;
        let mut entities: HashMap<String, &EntityDefinition> = HashMap::new();
        for orbital in &view.orbitals {
            if let Some(entity) = orbital.entity.as_inline() {
                entities.insert(entity.name.clone(), entity);
            }
            for aux in orbital.auxiliary_entities.iter().flatten() {
                if let Some(entity) = aux.as_inline() {
                    entities.insert(entity.name.clone(), entity);
                }
            }
        }
        let mut recorded: Vec<TraitShapes> = Vec::new();
        let guaranteed = GuaranteedPayloads::new();
        let declared = DeclaredTypes::new(view);
        // The shapes of a trait body depend only on the trait (its Arc), the program-wide inputs held above
        // (entities, guaranteed payloads, declared types, the program) and the orbital's alias table.
        let mut computed: HashMap<usize, Vec<(Arc<TraitDefinition>, Aliases, TraitShapes)>> = HashMap::new();
        for (i, orbital) in view.orbitals.iter().enumerate() {
            let mut aliases = view.types.clone().unwrap_or_default();
            aliases.extend(orbital.types.clone().unwrap_or_default());
            for (j, trait_ref) in orbital.traits.iter().enumerate() {
                let linked_trait = trait_ref.linked();
                let Some(trait_def) = &linked_trait else {
                    continue;
                };
                let key = Arc::as_ptr(trait_def) as usize;
                let hit = computed
                    .get(&key)
                    .and_then(|held| held.iter().find(|(t, a, _)| Arc::ptr_eq(t, trait_def) && *a == aliases))
                    .map(|(_, _, shapes)| TraitShapes { orbital: i, trait_at: j, ..shapes.clone() });
                if let Some(out) = hit {
                    if !out.transitions.is_empty() || !out.ticks.is_empty() {
                        recorded.push(out);
                    }
                    continue;
                }
                #[cfg(test)]
                COMPUTED.with(|c| c.set(c.get() + 1));
                let scopes = TraitScopes::with_declared(view, trait_def, &entities, &guaranteed, &declared);
                let mut out = TraitShapes {
                    orbital: i,
                    trait_at: j,
                    transitions: Vec::new(),
                    ticks: Vec::new(),
                };
                for (k, transition) in trait_def.state_machine.transitions.iter().enumerate() {
                    let payload = scopes.payload_for(&transition.event);
                    let types = scopes.types_for(view, trait_def, &transition.event);
                    let ctx = ExprReturnCtx {
                        entity: &scopes.entity_field_types,
                        payload: &payload,
                        types: Some(&types),
                        schema: Some(view),
                    };
                    let guard = transition
                        .guard
                        .as_ref()
                        .map(|guard| declare(guard, &ctx, &aliases))
                        .transpose()?;
                    let effects = transition
                        .effects
                        .as_ref()
                        .map(|effects| {
                            effects
                                .iter()
                                .map(|e| declare(e, &ctx, &aliases))
                                .collect::<Result<Vec<_>, _>>()
                        })
                        .transpose()?;
                    let guard_kept = match (&transition.guard, &guard) {
                        (Some(old), Some(new)) => old.same_node(new),
                        _ => true,
                    };
                    let effects_kept = match (&transition.effects, &effects) {
                        (Some(old), Some(new)) => unchanged_list(old, new),
                        _ => true,
                    };
                    if !(guard_kept && effects_kept) {
                        out.transitions.push((k, guard, effects));
                    }
                }
                if let Some(ticks) = &trait_def.ticks {
                    let ctx = ExprReturnCtx {
                        entity: &scopes.entity_field_types,
                        payload: &scopes.payload_field_types,
                        types: Some(&scopes.tick_types),
                        schema: Some(view),
                    };
                    for (k, tick) in ticks.iter().enumerate() {
                        let guard = tick
                            .guard
                            .as_ref()
                            .map(|guard| declare(guard, &ctx, &aliases))
                            .transpose()?;
                        let effects: Vec<SExpression> = tick
                            .effects
                            .iter()
                            .map(|e| declare(e, &ctx, &aliases))
                            .collect::<Result<_, _>>()?;
                        let guard_kept = match (&tick.guard, &guard) {
                            (Some(old), Some(new)) => old.same_node(new),
                            _ => true,
                        };
                        if !(guard_kept && unchanged_list(&tick.effects, &effects)) {
                            out.ticks.push((k, guard, effects));
                        }
                    }
                }
                computed
                    .entry(key)
                    .or_default()
                    .push((Arc::clone(trait_def), aliases.clone(), out.clone()));
                if !out.transitions.is_empty() || !out.ticks.is_empty() {
                    recorded.push(out);
                }
            }
        }
        recorded
    };
    for shapes in recorded {
        orbital_core_base::schema::instantiate::edit_linked(&mut schema.orbitals[shapes.orbital].traits[shapes.trait_at], |target| {
            let target = Arc::make_mut(target);
            for (k, guard, effects) in shapes.transitions {
                let out = &mut target.state_machine.transitions[k];
                if guard.is_some() {
                    out.guard = guard;
                }
                if effects.is_some() {
                    out.effects = effects;
                }
            }
            for (k, guard, effects) in shapes.ticks {
                let Some(out_ticks) = target.ticks.as_mut() else {
                    continue;
                };
                if guard.is_some() {
                    out_ticks[k].guard = guard;
                }
                out_ticks[k].effects = effects;
            }
        })
        .expect("a trait whose shapes were recorded instantiates");
    }
    Ok(())
}

/// `expr` with each `json/parse` / `yaml/parse` / `as` shape naming a program alias recorded as that alias's type (G-ORB-420).
fn declare(
    expr: &SExpression,
    ctx: &ExprReturnCtx<'_>,
    aliases: &Aliases,
) -> Result<SExpression, ShapeError> {
    let version = ctx.schema.and_then(|schema| schema.type_contract_version);
    record_parse_shapes(expr, aliases, version)
}

type Aliases = BTreeMap<String, Vec<PayloadField>>;

/// A declared type as the kernel's run-time check reads it: the type, with the program types it names, transitively.
fn recorded_type(
    name: Option<String>,
    ty: OirType,
    aliases: &Aliases,
    version: Option<u32>,
) -> Result<String, ShapeError> {
    let mut shape = DeclaredShape::with_named(name, ty, aliases)?;
    shape.version = version;
    if shape.version.is_none() && shape.named.is_empty() && shape.name.is_none() {
        return Ok(serde_json::to_string(&shape.ty).unwrap_or_default());
    }
    Ok(serde_json::to_string(&shape).unwrap_or_default())
}

/// `expr` with every `json/parse` whose shape names a program alias given that alias's recorded type, and every
/// `let` binding's declared type given the program types it names.
fn record_parse_shapes(
    expr: &SExpression,
    aliases: &Aliases,
    version: Option<u32>,
) -> Result<SExpression, ShapeError> {
    expr.try_rewrite(
        |node| {
            Ok(if matches!(node.operator(), Some("quote" | "quasiquote")) {
                RewriteVisit::Keep
            } else {
                RewriteVisit::Descend
            })
        },
        |node| {
            let mut out = match node {
                SExpression::Array(out) => out,
                other => return Ok(other),
            };
            if out.first().and_then(SExpression::as_str) == Some("let") {
                if let Some(SExpression::Array(bindings)) = out.get_mut(1) {
                    for binding in bindings {
                        // A knob's declaration records its type before the orbital's aliases are in reach; the
                        // types it names are added here.
                        if let SExpression::Array(parts) = binding {
                            if let [_, _, SExpression::String(shape)] = parts.as_mut_slice() {
                                if let Some(mut declared) = DeclaredShape::parse(shape) {
                                    declared.version = version.or(declared.version);
                                    *shape = if declared.named.is_empty() {
                                        recorded_type(
                                            declared.name,
                                            declared.ty,
                                            aliases,
                                            declared.version,
                                        )?
                                        .into()
                                    } else {
                                        serde_json::to_string(&declared).unwrap_or_default().into()
                                    };
                                }
                            }
                        }
                    }
                }
            }
            if let [SExpression::String(head), _, SExpression::String(shape)] = out.as_slice() {
                if head == "json/parse" || head == "yaml/parse" || head == "as" {
                    if let Some(declared) = DeclaredShape::of_alias(shape, aliases)? {
                        out[2] = SExpression::string(recorded_type(
                            declared.name,
                            declared.ty,
                            aliases,
                            version.or(declared.version),
                        )?);
                    }
                }
            }
            Ok(SExpression::Array(out))
        },
    )
}

/// Whether a declared type is a list whose items may differ in kind: a list of a union, of `SExpr` or of `trait` nodes.
pub(crate) fn needs_declaration(ty: &OirType) -> bool {
    let peel = |t: &OirType| match t {
        OirType::Optional { inner } => (**inner).clone(),
        other => other.clone(),
    };
    match peel(ty) {
        OirType::Array { inner } => matches!(peel(&inner), OirType::Union { .. } | OirType::SExpr | OirType::Trait),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use orbital_core_base::json_value::{from_json_str, from_json_value};
    use super::*;
    use orbital_core_base::schema::TraitReference;
    use serde_json::json;

    fn program(via: serde_json::Value, effect: serde_json::Value) -> OrbitalSchema {
        from_json_value(&json!({
            "name": "probe",
            "orbitals": [{
                "name": "ProbeOrbital",
                "entity": { "name": "Probe", "persistence": "runtime", "fields": [
                    { "name": "id", "type": "string", "required": true },
                    { "name": "count", "type": "number" }
                ] },
                "traits": [{
                    "name": "Prober",
                    "linkedEntity": "Probe",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "SCAN", "name": "Scan", "payloadSchema": [via] }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "SCAN", "effects": [effect] }]
                    }
                }],
                "pages": []
            }]
        }))
        .expect("probe program")
    }

    fn union_via() -> serde_json::Value {
        json!({ "name": "via", "type": "array", "items": { "name": "item", "type": "union", "properties": [
            { "name": "Adv", "type": "object", "properties": [{ "name": "id", "type": "number" }] },
            { "name": "string", "type": "string" }
        ] } })
    }

    fn effect_of(schema: &OrbitalSchema) -> serde_json::Value {
        let TraitReference::Inline(t) = &schema.orbitals[0].traits[0] else {
            panic!("inline trait")
        };
        serde_json::to_value(
            &t.state_machine.transitions[0]
                .effects
                .as_ref()
                .expect("effects")[0],
        )
        .unwrap()
    }

    fn scan_effect() -> serde_json::Value {
        json!(["set", "@entity.count", 1])
    }

    #[test]
    fn declared_shapes_are_computed_once_per_trait_body() {
        let mut schema = program(union_via(), scan_effect());
        for n in 1..3 {
            let mut copy = schema.orbitals[0].clone();
            copy.name = format!("Copy{n}");
            schema.orbitals.push(copy);
        }
        COMPUTED.with(|c| c.set(0));
        record_declared_shapes(&mut schema).expect("shapes");
        assert_eq!(COMPUTED.with(std::cell::Cell::get), 1);
    }

    #[test]
    fn two_bodies_with_different_payloads_are_each_computed() {
        let mut schema = program(union_via(), scan_effect());
        let mut other = program(
            json!({ "name": "via", "type": "string" }),
            scan_effect(),
        )
        .orbitals
        .remove(0);
        other.name = "Other".to_string();
        schema.orbitals.push(other);
        COMPUTED.with(|c| c.set(0));
        record_declared_shapes(&mut schema).expect("shapes");
        assert_eq!(COMPUTED.with(std::cell::Cell::get), 2);
    }

    #[test]
    fn checked_local_initializers_keep_nested_declared_union_arguments_at_runtime() {
        use orbital_core_base::ir::OirField;
        use orbital_core_eval::evaluator::{context::BindingContextBuilder, Evaluator};
        let ty = OirType::array(OirType::Union {
            variants: vec![
                OirField::new(
                    "Adv",
                    OirType::Struct {
                        additional: None,
                        fields: vec![OirField::new("id", OirType::Number)].into(),
                    },
                ),
                OirField::new("string", OirType::String),
            ]
            .into(),
        });
        let mut via = union_via();
        via["items"]["properties"][0]["properties"][0]["required"] = json!(true);
        let mut schema = program(
            via,
            json!([
                "set",
                "@entity.count",
                [
                    "let",
                    [[
                        "values",
                        ["array/filter", "@payload.via", ["fn", "x", true]],
                        serde_json::to_string(&ty).unwrap()
                    ]],
                    ["array/len", "@values"]
                ]
            ]),
        );
        record_declared_shapes(&mut schema).expect("shapes");
        let effect = effect_of(&schema);
        let expression = from_json_value(&effect[2]).unwrap();
        let payload = from_json_value(&json!({"via": [{"id": 1}, "text"]})).unwrap();
        let context = BindingContextBuilder::new().payload(payload).build();
        let actual = Evaluator::new()
            .evaluate(&expression, &context)
            .unwrap_or_else(|error| panic!("declared union argument inside a checked initializer: {error}; effect={effect}"));
        assert_eq!(actual, orbital_core_base::value::Value::Number(2.0));
    }

    #[test]
    fn control_a_union_without_a_list_member_is_left_as_written() {
        let via = json!({ "name": "via", "type": "union", "properties": [
            { "name": "string", "type": "string" },
            { "name": "number", "type": "number" }
        ] });
        let effect = json!(["set", "@entity.count", ["array/len", "@payload.via"]]);
        let mut schema = program(via, effect.clone());
        record_declared_shapes(&mut schema).expect("shapes");
        assert_eq!(effect_of(&schema), effect);
    }

    #[test]
    fn recording_nothing_keeps_the_shared_trait_definition() {
        let mut schema = program(
            json!({ "name": "via", "type": "string" }),
            json!(["set", "@entity.count", 1]),
        );
        let TraitReference::Inline(before) = &schema.orbitals[0].traits[0] else {
            panic!("inline trait")
        };
        let before = Arc::clone(before);
        record_declared_shapes(&mut schema).expect("shapes");
        let TraitReference::Inline(after) = &schema.orbitals[0].traits[0] else {
            panic!("inline trait")
        };
        assert!(
            Arc::ptr_eq(&before, after),
            "a trait with no shape to record is not copied"
        );
    }

    #[test]
    fn control_recording_a_declared_shape_gives_the_trait_its_own_copy() {
        let effect = json!([
            "set",
            "@entity.count",
            ["json/parse", "@payload.via", "Point"]
        ]);
        let mut schema =
            with_row_types(program(json!({ "name": "via", "type": "string" }), effect));
        let TraitReference::Inline(before) = &schema.orbitals[0].traits[0] else {
            panic!("inline trait")
        };
        let before = Arc::clone(before);
        record_declared_shapes(&mut schema).expect("shapes");
        let TraitReference::Inline(after) = &schema.orbitals[0].traits[0] else {
            panic!("inline trait")
        };
        assert_ne!(
            effect_of(&schema)[2][2],
            json!("Point"),
            "the alias's type is recorded"
        );
        assert!(
            !Arc::ptr_eq(&before, after),
            "the changed trait is its own copy; the shared one is untouched"
        );
    }

    fn with_row_types(mut schema: OrbitalSchema) -> OrbitalSchema {
        schema.orbitals[0].types = Some(
            from_json_value(&json!({
                "RowFile": [
                    { "name": "rows", "type": "[Row]", "required": true },
                    { "name": "changes", "type": "[string]", "required": true }
                ],
                "Row": [{ "name": "", "type": "Map<string,RowCell>" }],
                "RowCell": [{ "name": "", "type": "union", "properties": [
                    { "name": "string", "type": "string" },
                    { "name": "array", "type": "[RowCell]" }
                ] }],
                "Point": [{ "name": "x", "type": "number", "required": true }]
            }))
            .expect("aliases"),
        );
        schema
    }

    fn parse_shape_of(shape: &str) -> serde_json::Value {
        let via = json!({ "name": "via", "type": "string" });
        let effect = json!([
            "set",
            "@entity.count",
            ["json/parse", "@payload.via", shape]
        ]);
        let mut schema = with_row_types(program(via, effect));
        record_declared_shapes(&mut schema).expect("shapes");
        effect_of(&schema)[2][2].clone()
    }

    #[test]
    fn native_contract_root_version_and_aliases_reach_json_parse_descriptors() {
        let effect = json!([
            "set",
            "@entity.count",
            ["json/parse", "@payload.via", "Point"]
        ]);
        let mut schema = with_row_types(program(json!({"name":"via","type":"string"}), effect));
        schema.types = schema.orbitals[0].types.take();
        schema.type_contract_version = Some(1);
        record_declared_shapes(&mut schema).expect("shapes");
        let value = effect_of(&schema);
        let recorded = DeclaredShape::parse(value[2][2].as_str().expect("recorded descriptor"))
            .expect("root alias must resolve through the canonical schema owner");
        assert_eq!(recorded.version, Some(1));
        assert_eq!(recorded.name.as_deref(), Some("Point"));
        assert!(
            matches!(recorded.ty, OirType::Struct { ref fields, .. } if fields.iter().any(|field| field.name == "x"))
        );
    }

    #[test]
    fn native_contract_legacy_root_does_not_infer_version_from_field_metadata() {
        let effect = json!([
            "set",
            "@entity.count",
            ["json/parse", "@payload.via", "Point"]
        ]);
        let mut schema = with_row_types(program(json!({"name":"via","type":"string"}), effect));
        schema.orbitals[0]
            .types
            .as_mut()
            .unwrap()
            .get_mut("Point")
            .unwrap()[0]
            .nullable = Some(false);
        assert_eq!(schema.type_contract_version, None);
        record_declared_shapes(&mut schema).expect("shapes");
        let value = effect_of(&schema);
        let recorded =
            DeclaredShape::parse(value[2][2].as_str().expect("recorded descriptor")).unwrap();
        assert_eq!(
            recorded.version, None,
            "field facts cannot invent root provenance"
        );
    }

    #[test]
    fn a_yaml_parse_naming_a_program_alias_records_its_type_like_json_parse() {
        let via = json!({ "name": "via", "type": "string" });
        let effect = json!([
            "set",
            "@entity.count",
            ["yaml/parse", "@payload.via", "RowFile"]
        ]);
        let mut schema = with_row_types(program(via, effect));
        record_declared_shapes(&mut schema).expect("shapes");
        let recorded: DeclaredShape =
            from_json_str(effect_of(&schema)[2][2].as_str().expect("shape text"))
                .expect("a recorded shape");
        assert_eq!(recorded.name.as_deref(), Some("RowFile"));
        assert_eq!(
            recorded.named.keys().collect::<Vec<_>>(),
            ["Row", "RowCell"]
        );
    }

    #[test]
    fn a_json_parse_naming_a_program_alias_records_its_type_with_every_type_it_names() {
        let recorded: DeclaredShape =
            from_json_str(parse_shape_of("RowFile").as_str().expect("shape text"))
                .expect("a recorded shape");
        assert_eq!(recorded.name.as_deref(), Some("RowFile"));
        assert!(
            matches!(recorded.ty, OirType::Struct { .. }),
            "{:?}",
            recorded.ty
        );
        assert_eq!(
            recorded.named.keys().collect::<Vec<_>>(),
            ["Row", "RowCell"],
            "transitively, the recursive one once"
        );
    }

    #[test]
    fn a_cast_naming_a_program_alias_records_its_type_and_a_nominal_cast_is_left_as_written() {
        let cast = |shape: &str| {
            let effect = json!(["set", "@entity.count", ["as", "@payload.via", shape]]);
            let mut schema =
                with_row_types(program(json!({ "name": "via", "type": "string" }), effect));
            record_declared_shapes(&mut schema).expect("shapes");
            effect_of(&schema)[2][2].clone()
        };
        let recorded = DeclaredShape::parse(cast("Point").as_str().expect("recorded descriptor"))
            .expect("an alias records its type");
        assert_eq!(recorded.name.as_deref(), Some("Point"));
        assert_eq!(
            cast("CallKey"),
            json!("CallKey"),
            "control: a nominal type is not an alias"
        );
    }

    #[test]
    fn a_json_parse_naming_a_non_recursive_alias_records_its_type() {
        let recorded: DeclaredShape =
            from_json_str(parse_shape_of("Point").as_str().expect("shape text"))
                .expect("a recorded shape");
        assert!(matches!(recorded.ty, OirType::Struct { ref fields, .. } if fields.len() == 1));
        assert!(recorded.named.is_empty());
    }

    #[test]
    fn control_a_json_parse_naming_no_program_alias_is_left_as_written() {
        assert_eq!(parse_shape_of("number"), json!("number"));
        assert_eq!(parse_shape_of("Elsewhere"), json!("Elsewhere"));
    }

    #[test]
    fn control_a_list_of_one_kind_is_left_as_written() {
        let names = json!({ "name": "via", "type": "[string]" });
        let effect = json!(["set", "@entity.count", ["array/len", "@payload.via"]]);
        let mut schema = program(names, effect.clone());
        record_declared_shapes(&mut schema).expect("shapes");
        assert_eq!(effect_of(&schema), effect);
    }
}
