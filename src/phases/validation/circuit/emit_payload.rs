//! Emit-literal payload shape validation (V2 Phase 0, P0.7).
//!
//! Walks every `(emit EVT {...})` effect in a schema and verifies the literal
//! payload object against the event's declared `PayloadField[]` on the
//! emitting trait. Complements `effect::validate_emit_against_declaration`
//! which already checks external-emit required-field presence. This pass
//! extends the coverage to:
//!
//!   1. Missing required fields (internal and external scope alike).
//!   2. Extra fields not declared on the event's payload schema.
//!   3. Primitive type mismatches between literal values and declared
//!      `field_type` (string / number / boolean / object / array / entity).
//!
//! All three classes are hard errors.

use std::collections::HashMap;

use orbital_core_base::schema::{
    EntityDefinition, EventScope, ListenSource, Orbital, OrbitalSchema, PayloadField, SExpression,
    TraitDefinition,
};

use super::effect::{
    expr_return_incompatible_given, nested_effects,
    scope_let_locals, BindingTypes, EntityFieldMeta, ExprReturnCtx, GuaranteedPayloads,
    TraitScopes,
};
use super::error::{ErrorCode, ValidationError};
use super::fired_events::trait_has_dynamic_event_prop_binding;
use super::produced_shape;
use super::{ValidationContext, ValidationResult};
use crate::embedded::ServiceRegistryData;

/// Run emit-payload validation across every trait in every orbital.
///
/// Called from `validation/mod.rs:validate_comprehensive_full` after effect
/// validation (phase 5) and before closed-circuit (phase 12). Accumulates
/// warnings into the shared `ValidationContext`.
pub fn validate_all_emit_payloads(schema: &OrbitalSchema, ctx: &mut ValidationContext) {
    // L2.7 prep: every event name some configuration can fire (dead means never reachable under any knob value).
    // Same walker as `collect_schema_fired_events`, without reading knob defaults.
    let all_fired_events = orbital_core_eval::type_scope::fired_events::collect_schema_offered_events(schema);
    let guaranteed = GuaranteedPayloads::new();
    let declared = orbital_core_eval::type_scope::declared_types::DeclaredTypes::new(schema);

    for (oi, orbital) in schema.orbitals.iter().enumerate() {
        for (ti, trait_ref) in orbital.traits.iter().enumerate() {
            let linked_trait = orbital_core_eval::link::linked(trait_ref);
            let Some(trait_def) = &linked_trait else {
                continue;
            };
            // Build a lookup of event -> declared payload fields for this trait.
            // Events declared without a payload (bare `emits { EVT }`) map to an
            // empty slice; used by the P0.8 operator-return check to detect
            // "operator produces X but event declares no payload" warnings.
            let emit_schemas: HashMap<&str, &[PayloadField]> = trait_def
                .emits
                .as_deref()
                .map(Vec::as_slice)
                .unwrap_or(&[])
                .iter()
                .map(|e| (e.event.as_str(), e.payload_schema.as_deref().map(Vec::as_slice).unwrap_or(&[])))
                .collect();
            // A completion route's delivery is judged by the kernel against the payload the trait's own event
            // declares (`event_payload_schema`), so the operator's answer is checked against that same declaration.
            let route_schemas: HashMap<&str, &[PayloadField]> = trait_def
                .state_machine
                .events
                .iter()
                .flatten()
                .filter_map(|e| e.payload_schema.as_deref().map(|p| (e.key.as_str(), p.as_slice())))
                .collect();
            let trait_path = super::trait_path(oi, &orbital.name, ti, trait_ref);

            // Backstop inputs for the operator-call return-type inference below —
            // the SAME two maps the `(set …)` return-type check builds, so an
            // `(emit EVT { f: (op …) })` value is type-checked identically to
            // `(set @entity.f (op …))`. Both resolve `@entity`/`@payload` bindings
            // inside the expression; absent entries degrade to `Json` (permissive).
            let scopes = TraitScopes::with_declared(schema, &orbital.name, trait_def, &ctx.entity_definitions, &guaranteed, &declared);

            for (i, transition) in trait_def.state_machine.transitions.iter().enumerate() {
                let payload = scopes.payload_for(&transition.event);
                let types = scopes.types_for(schema, trait_def, &transition.event);
                if let Some(effects) = &transition.effects {
                    let site = EmitSite {
                        emit_schemas: &emit_schemas,
                        route_schemas: &route_schemas,
                        entity: &scopes.entity_field_types,
                        payload: &payload,
                        schema,
                        guard: transition.guard.as_ref(),
                        entity_definitions: &ctx.entity_definitions,
                        registry: &ctx.service_registry,
                        config: trait_def.config.as_ref(),
                    };
                    let mut found = ValidationResult::new();
                    for (j, effect) in effects.iter().enumerate() {
                        let path = format!(
                            "{}.stateMachine.transitions[{}].effects[{}]",
                            trait_path, i, j
                        );
                        check_effect_tree(
                            effect,
                            &path,
                            &site,
                            Some(&types),
                            site.guard,
                            &mut found,
                        );
                    }
                    ctx.merge(found);
                }
            }

            if let Some(ticks) = &trait_def.ticks {
                for (i, tick) in ticks.iter().enumerate() {
                    let site = EmitSite {
                        emit_schemas: &emit_schemas,
                        route_schemas: &route_schemas,
                        entity: &scopes.entity_field_types,
                        payload: &scopes.payload_field_types,
                        schema,
                        guard: tick.guard.as_ref(),
                        entity_definitions: &ctx.entity_definitions,
                        registry: &ctx.service_registry,
                        config: trait_def.config.as_ref(),
                    };
                    let mut found = ValidationResult::new();
                    for (j, effect) in tick.effects.iter().enumerate() {
                        let path = format!("{}.ticks[{}].effects[{}]", trait_path, i, j);
                        check_effect_tree(
                            effect,
                            &path,
                            &site,
                            Some(&scopes.tick_types),
                            site.guard,
                            &mut found,
                        );
                    }
                    ctx.merge(found);
                }
            }

            // L2.7: declared-but-unfired emit detection (gap #2 defense).
            // Schema-wide scope: reports only when an event declared in
            // emits[] is never fired by ANY trait/tick across the schema.
            // Per-trait orphans (declared on trait A, fired on sibling
            // B in the same orbital) are a legitimate "namespace owner"
            // pattern (e.g. std-cms's ArticleBrowse declares all
            // Article* events for documentation; ArticleCreate /
            // ArticleEdit / ArticleDelete actually fire them) — those
            // skip the finding.
            //
            // Atom-level dynamic-event pattern: if the trait has any
            // render-ui prop with kind in {event, event-ref, event-listen,
            // callback} bound to a binding (e.g. `pageChangeEvent:
            // "@config.event"`), the actual event name fired at runtime
            // is the resolved config value, which we cannot prove
            // statically. Treat the trait's emit declarations as
            // "potentially fired" — pagination/search/filter atoms
            // expose this pattern. The component reads `@config.event`
            // and emits the consumer-supplied event name on the bus; the
            // emits[] block is the documented payload contract.
            let has_dynamic_event_binding = trait_has_dynamic_event_prop_binding(trait_def);
            // External-scope emits are intentionally undirected: the trait
            // declares the bus contract for events fired by *other* schemas
            // (a different orbital, a future external producer, an agent
            // outside the std registry, etc.). The trait's listens block
            // typically self-references them so transitions can react. The
            // declared-but-unfired check would always trip on these — that's
            // a false positive on a deliberate documentation pattern.
            let external_emits: std::collections::HashSet<&str> = trait_def
                .emits
                .as_deref()
                .map(Vec::as_slice)
                .unwrap_or(&[])
                .iter()
                .filter(|e| matches!(e.scope, Some(EventScope::External)))
                .map(|e| e.event.as_str())
                .collect();
            if !emit_schemas.is_empty() && !has_dynamic_event_binding {
                let mut unfired: Vec<&str> = emit_schemas
                    .keys()
                    .filter(|k| {
                        !all_fired_events.contains_any_trait(k) && !external_emits.contains(*k)
                    })
                    .copied()
                    .collect();
                unfired.sort();
                for unfired_event in unfired {
                    ctx.add_error(
                        ValidationError::error(
                            ErrorCode::EmitDeclaredButUnfired,
                            &trait_path,
                            format!(
                                "Event '{}' is declared in `emits` but no trait in the schema fires it via `(emit {})` or operator emit-config",
                                unfired_event, unfired_event
                            ),
                        )
                        .with_suggestion(
                            "Either remove the unused declaration from `emits` or add an effect that fires the event somewhere in the schema",
                        ),
                    );
                }
            }
        }
    }
}

/// G-ORB-310: the payload an `emits` entry declares must fit the payload the listening trait declares for the
/// event the route triggers, field by field, under the kernel's one type relation.
#[cfg_attr(not(test), expect(dead_code, reason = "G-ORB-310 held off the validate pipeline until its corpus fallout is triaged (G-CROSS-501)"))]
fn validate_listen_payload_types(schema: &OrbitalSchema, ctx: &mut ValidationContext) {
    let resolve = |name: &str| {
        crate::phases::resolve::declared_struct_type(schema, name)
            .ok()
            .flatten()
    };
    for (li, listener_orbital) in schema.orbitals.iter().enumerate() {
        for (lti, listener_ref) in listener_orbital.traits.iter().enumerate() {
            let linked_listener = orbital_core_eval::link::linked(listener_ref);
            let Some(listener) = &linked_listener else {
                continue;
            };
            let listener_path = super::trait_path(li, &listener_orbital.name, lti, listener_ref);
            for (ri, route) in listener.listens.iter().flatten().enumerate() {
                if route.payload_mapping.is_some() {
                    continue;
                }
                let trigger = route.triggers.as_deref().unwrap_or(&route.event);
                let Some(expected) = listener
                    .state_machine
                    .events
                    .iter()
                    .flatten()
                    .find(|e| e.key == trigger)
                    .and_then(|e| e.payload_schema.as_deref())
                else {
                    continue;
                };
                for (ei, emitter_orbital) in schema.orbitals.iter().enumerate() {
                    for emitter_ref in &emitter_orbital.traits {
                        let linked_emitter = orbital_core_eval::link::linked(emitter_ref);
                        let Some(emitter) = &linked_emitter else {
                            continue;
                        };
                        if !route_names_emitter(route, li == ei, emitter_orbital, emitter) {
                            continue;
                        }
                        for emit in emitter.emits.iter().flatten().filter(|e| e.event == route.event) {
                            let Some(declared) = emit.payload_schema.as_deref() else {
                                continue;
                            };
                            for field in declared {
                                let Some(slot) = expected.iter().find(|f| f.name == field.name) else {
                                    continue;
                                };
                                let (Some(sent), Some(taken)) =
                                    (declared_oir(field, schema), declared_oir(slot, schema))
                                else {
                                    continue;
                                };
                                if !type_is_decidable(&sent, &resolve, &ctx.entity_definitions)
                                    || !type_is_decidable(&taken, &resolve, &ctx.entity_definitions)
                                {
                                    continue;
                                }
                                if program_value_meets_structure(&sent, &taken, &resolve, &mut Vec::new()) {
                                    continue;
                                }
                                if orbital_core_base::type_compat::sub_with_named(&sent, &taken, &resolve)
                                    .is_some()
                                {
                                    continue;
                                }
                                ctx.add_error(
                                    ValidationError::error(
                                        ErrorCode::ListenPayloadTypeMismatch,
                                        format!("{listener_path}.listens[{ri}]"),
                                        format!(
                                            "Trait '{}' emits '{}' with '{}' as '{}', but '{}' listens to it as '{}' and declares '{}' as '{}'",
                                            emitter.name,
                                            route.event,
                                            field.name,
                                            describe_declared_type(field),
                                            listener.name,
                                            trigger,
                                            field.name,
                                            describe_declared_type(slot)
                                        ),
                                    )
                                    .with_suggestion(format!(
                                        "Emit '{}.{}' as a type '{}' accepts, or change the payload '{}' declares for '{}'",
                                        route.event, field.name, listener.name, listener.name, trigger
                                    )),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Whether `route` takes the events `emitter` declares: a trait source pins the emitter inside the listener's own
/// orbital, an orbital source pins orbital and trait, an absent or `*` source takes any emitter.
fn route_names_emitter(
    route: &orbital_core_base::schema::ListenDefinition,
    same_orbital: bool,
    emitter_orbital: &Orbital,
    emitter: &TraitDefinition,
) -> bool {
    match &route.source {
        None | Some(ListenSource::Any) => true,
        Some(ListenSource::Trait { trait_name, .. }) => same_orbital && emitter.name == *trait_name,
        Some(ListenSource::Orbital {
            orbital, trait_name, ..
        }) => emitter_orbital.name == *orbital && emitter.name == *trait_name,
    }
}

/// A type the relation can judge: no open type variable, and every name it reaches (transitively) is a declared
/// type, a sealed type or an entity. Anything else is another check's to report.
fn type_is_decidable(
    ty: &orbital_core_base::ir::OirType,
    resolve: &dyn Fn(&str) -> Option<orbital_core_base::ir::OirType>,
    entities: &HashMap<String, EntityDefinition>,
) -> bool {
    let open = std::cell::Cell::new(false);
    ty.clone().rewrite(&|node| {
        if matches!(node, orbital_core_base::ir::OirType::Var { .. }) {
            open.set(true);
        }
        None
    });
    if open.get() {
        return false;
    }
    let mut pending = Vec::new();
    orbital_core_base::ir::types::names_in(ty, &mut pending);
    let mut seen = std::collections::HashSet::new();
    while let Some(name) = pending.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        match resolve(&name) {
            Some(body) => orbital_core_base::ir::types::names_in(&body, &mut pending),
            None if orbital_core_base::sealed::is_sealed_type(&name)
                || entities.contains_key(&name) => {}
            None => return false,
        }
    }
    true
}

/// Whether the two sides meet, at some position, as an undeclared program value (`orbital`, `trait`, `behavior`,
/// an s-expression) against a declared structure. The language gives a program value no shape, so the relation
/// cannot judge a structural view of one; that pair is undecidable, never a contradiction.
fn program_value_meets_structure(
    a: &orbital_core_base::ir::OirType,
    b: &orbital_core_base::ir::OirType,
    resolve: &dyn Fn(&str) -> Option<orbital_core_base::ir::OirType>,
    seen: &mut Vec<(String, String)>,
) -> bool {
    use orbital_core_base::ir::OirType as T;
    let program = |t: &T| matches!(t, T::Orbital | T::Trait | T::Behavior | T::SExpr);
    match (a, b) {
        (T::Optional { inner: x }, T::Optional { inner: y }) => program_value_meets_structure(x, y, resolve, seen),
        (T::Optional { inner: x }, y) | (y, T::Optional { inner: x }) => program_value_meets_structure(x, y, resolve, seen),
        (T::Array { inner: x }, T::Array { inner: y }) => program_value_meets_structure(x, y, resolve, seen),
        (T::Map { value: x, .. }, T::Map { value: y, .. }) => program_value_meets_structure(x, y, resolve, seen),
        (x, y) if program(x) || program(y) => {
            let other = if program(x) { y } else { x };
            match other {
                T::Struct { .. } => true,
                T::TypeRef { name } => resolve(name).is_some_and(|r| matches!(r, T::Struct { .. })),
                _ => false,
            }
        }
        (T::TypeRef { name: x }, T::TypeRef { name: y }) => {
            let key = (x.clone(), y.clone());
            if seen.contains(&key) {
                return false;
            }
            seen.push(key);
            match (resolve(x), resolve(y)) {
                (Some(rx), Some(ry)) => program_value_meets_structure(&rx, &ry, resolve, seen),
                _ => false,
            }
        }
        (T::TypeRef { name }, other) | (other, T::TypeRef { name }) => {
            let key = (name.clone(), String::new());
            if seen.contains(&key) {
                return false;
            }
            seen.push(key);
            resolve(name).is_some_and(|r| program_value_meets_structure(&r, other, resolve, seen))
        }
        (T::Struct { fields: fx, .. }, T::Struct { fields: fy, .. }) => fx.iter().any(|f| {
            fy.iter()
                .find(|g| g.name == f.name)
                .is_some_and(|g| program_value_meets_structure(&f.field_type, &g.field_type, resolve, seen))
        }),
        _ => false,
    }
}

fn describe_declared_type(field: &PayloadField) -> String {
    let spelled = field
        .projected_from
        .as_ref()
        .filter(|p| p.field.is_none())
        .map_or(field.field_type.as_str(), |p| p.type_name.as_str());
    orbital_core_base::type_compat::rename_type_names(spelled, &|name| {
        Some(orbital_core_base::type_compat::describe_type_name(name))
    })
}

/// What one trait's emit checks read, shared by every effect of a transition or tick.
struct EmitSite<'a> {
    emit_schemas: &'a HashMap<&'a str, &'a [PayloadField]>,
    route_schemas: &'a HashMap<&'a str, &'a [PayloadField]>,
    entity: &'a HashMap<String, EntityFieldMeta>,
    payload: &'a HashMap<String, String>,
    schema: &'a OrbitalSchema,
    guard: Option<&'a SExpression>,
    entity_definitions: &'a HashMap<String, EntityDefinition>,
    registry: &'a ServiceRegistryData,
    config: Option<&'a orbital_core_base::collections::IndexMap<String, orbital_core_base::schema::ConfigField>>,
}

/// Check an effect and every effect nested in its `do` / `if` / `when` / `let` forms (`nested_effects` owns where
/// effects nest). A `let` body is checked against `types` extended with the locals it binds; a local whose type is
/// undecidable stays permissive, as at top level.
fn check_effect_tree(
    effect: &SExpression,
    path: &str,
    site: &EmitSite<'_>,
    types: Option<&BindingTypes>,
    condition: Option<&SExpression>,
    found: &mut ValidationResult,
) {
    let type_ctx = ExprReturnCtx {
        entity: site.entity,
        payload: site.payload,
        types,
        schema: Some(site.schema),
    };
    if !site.emit_schemas.is_empty() {
        found.merge(validate_emit_literal(
            effect,
            path,
            site.emit_schemas,
            &type_ctx,
            site.schema,
            condition,
            site.config,
        ));
    }
    // V2 Phase 0 P0.8: tie operator `effect.produces` to `emit: { success: "X" }` on the same call.
    found.merge(validate_emit_success_return(
        effect,
        path,
        site.route_schemas,
        site.entity_definitions,
        site.registry,
        site.schema,
    ));
    let scoped = match effect {
        SExpression::Array(arr) if matches!(arr.first().and_then(|e| e.as_str()), Some("let")) => {
            scope_let_locals(
                arr,
                types,
                site.entity,
                site.payload,
                Some(site.schema),
                condition,
                &mut |_| {},
            )
        }
        _ => None,
    };
    for (member, member_path, under) in nested_effects(effect, path, condition) {
        check_effect_tree(
            member,
            &member_path,
            site,
            scoped.as_ref().or(types),
            under.as_ref(),
            found,
        );
    }
}

/// Validate a single `(emit EVT literal)` call against the declared payload
/// schema for EVT on this trait's `emits` block. Non-emit effects and emits
/// without a literal payload pass silently.
///
fn validate_emit_literal(
    effect: &SExpression,
    path: &str,
    emit_schemas: &HashMap<&str, &[PayloadField]>,
    type_ctx: &ExprReturnCtx<'_>,
    schema_types: &OrbitalSchema,
    guard: Option<&SExpression>,
    config: Option<&orbital_core_base::collections::IndexMap<String, orbital_core_base::schema::ConfigField>>,
) -> ValidationResult {
    let mut result = ValidationResult::new();

    let SExpression::Array(arr) = effect else {
        return result;
    };
    let Some(SExpression::String(op)) = arr.first() else {
        return result;
    };
    if op != "emit" || arr.len() < 2 {
        return result;
    }
    let Some(SExpression::String(event_name)) = arr.get(1) else {
        return result;
    };
    let knob_event = event_name
        .strip_prefix("@config.")
        .and_then(|knob| config?.get(knob)?.default.as_ref())
        .and_then(|default| match default {
            SExpression::String(name) => Some(name.as_str()),
            _ => None,
        });
    let Some(schema) = emit_schemas
        .get(event_name.as_str())
        .or_else(|| knob_event.and_then(|name| emit_schemas.get(name)))
    else {
        return result; // Unknown event handled by effect::validate_emit_against_declaration.
    };

    // A computed payload (`(object/merge …)`, a binding) is checked whole: its inferred type must be one the declared
    // payload record admits, and is reported once when it does not. The literal walk below is for literal payloads only.
    if let Some(computed) = arr.get(2).filter(|p| !matches!(p, SExpression::Object(_))) {
        let (Ok(expr), Ok(declared)) = (
            orbital_core_eval::lower::lower_sexpr(computed),
            orbital_core_base::ir::types::declared_alias_shape(schema),
        ) else {
            return result;
        };
        let condition = guard.and_then(|guard| orbital_core_eval::lower::lower_sexpr(guard).ok());
        if crate::type_infer::admits(&expr, &declared, condition.as_ref(), type_ctx) {
            return result;
        }
        let inferred = match &condition {
            Some(condition) => crate::type_infer::infer_under_condition(condition, &expr, type_ctx),
            None => crate::type_infer::infer_oir_expr_type(&expr, type_ctx),
        };
        let wanted = orbital_core_base::signature::describe_type(&declared);
        let (message, suggestion) = match inferred {
            Some(inferred) if inferred.is_optional() => (
                format!(
                    "Emit '{event_name}' payload may be absent ('{}'), but its declared payload '{wanted}' requires a value",
                    orbital_core_base::signature::describe_type(&inferred)
                ),
                "Default it (`(default … value)`), or branch on its presence before the emit",
            ),
            Some(inferred) => {
                let shown = orbital_core_base::signature::describe_type(&inferred);
                let detail = if shown == wanted {
                    let resolve = |name: &str| check_resolve(schema_types, name);
                    if orbital_core_base::type_compat::checked_sub_with_named(&inferred, &declared, &resolve).is_none() {
                        format!(" (the two print alike but differ: inferred {inferred:?}, declared {declared:?})")
                    } else {
                        let found: Vec<String> = crate::type_infer::check_oir_expr_under(&expr, condition.as_ref(), type_ctx)
                            .iter()
                            .map(|d| format!("`{}` at argument {}: {:?}", d.expression, d.index, d.mismatch))
                            .collect();
                        format!(" (the type fits; the expression is refused where it is written: {})", found.join("; "))
                    }
                } else {
                    String::new()
                };
                (
                    format!("Emit '{event_name}' payload evaluates to '{shown}', declared as '{wanted}'{detail}"),
                    "Emit a value of the declared payload type",
                )
            }
            None => (
                format!("Emit '{event_name}' payload is not a value its declared payload '{wanted}' admits"),
                "Emit a value of the declared payload type",
            ),
        };
        result.add_error(
            ValidationError::error(ErrorCode::EmitPayloadFieldTypeMismatch, path, message)
                .with_suggestion(suggestion),
        );
        return result;
    }

    // The literal payload object is at index 2; absent when an emit has no payload.
    let payload_obj = match arr.get(2) {
        Some(SExpression::Object(o)) => Some(&**o),
        _ => None,
    };

    // Missing-required-field check — blocking (the legacy `warning()` alias
    // and its `strict` toggle were removed; there was only ever one severity).
    let make_missing = ValidationError::error;
    for field in schema.iter().filter(|f| f.required.unwrap_or(false)) {
        let present = payload_obj
            .map(|obj| obj.contains_key(&field.name))
            .unwrap_or(false);
        if !present {
            result.add_error(
                make_missing(
                    ErrorCode::EmitPayloadMissingRequired,
                    path,
                    format!(
                        "Emit '{}' is missing required payload field '{}' (declared as {})",
                        event_name, field.name, field.field_type
                    ),
                )
                .with_suggestion(format!(
                    "Add {{ \"{}\": ... }} to the emit payload literal",
                    field.name
                )),
            );
        }
    }

    // Extra-field + primitive-type-mismatch checks are only meaningful when
    // the emit actually carries a literal payload object.
    if let Some(obj) = payload_obj {
        let declared: HashMap<&str, &PayloadField> =
            schema.iter().map(|f| (f.name.as_str(), f)).collect();
        let field_condition = guard.and_then(|g| orbital_core_eval::lower::lower_sexpr(g).ok());
        for (key, value) in obj.iter() {
            match declared.get(key.as_str()) {
                None => {
                    result.add_error(
                        ValidationError::error(
                            ErrorCode::EmitPayloadExtraField,
                            path,
                            format!(
                                "Emit '{}' payload field '{}' is not declared on the event's payload schema",
                                event_name, key
                            ),
                        )
                        .with_suggestion(format!(
                            "Either declare '{}' on the event's payload array or remove it from the emit",
                            key
                        )),
                    );
                }
                Some(field) => {
                    if let Some(source) = missing_into_non_null_field(field, value, type_ctx, guard)
                    {
                        result.add_error(
                            ValidationError::error(
                                ErrorCode::OperatorNullOperand,
                                path,
                                format!(
                                    "Emit '{event_name}' field '{key}' is never null, but its value is missing when `{source}` fails on its value (it answers null then)"
                                ),
                            )
                            .with_suggestion(format!(
                                "Say what a missing value means: default it (`(or … default)`), branch on its presence and emit a failure event, or declare the field `{}?`",
                                field.field_type
                            )),
                        );
                    }
                    // A value the declared member admits read top-down (a literal judged against its slot) fits.
                    let admitted = declared_oir(field, schema_types)
                        .zip(orbital_core_eval::lower::lower_sexpr(value).ok())
                        .is_some_and(|(declared, expr)| crate::type_infer::admits(&expr, &declared, field_condition.as_ref(), type_ctx));
                    if admitted {
                        continue;
                    }
                    let expected = field.field_type.as_str();
                    if let Some(set) = declared_oir(field, schema_types)
                        .and_then(|declared| closed_set_misses(value, &declared))
                    {
                        result.add_error(
                            ValidationError::error(
                                ErrorCode::EmitPayloadFieldTypeMismatch,
                                path,
                                format!(
                                    "Emit '{}' field '{}' is not one of the declared values ({})",
                                    event_name, key, set
                                ),
                            )
                            .with_suggestion("Emit one of the declared values"),
                        );
                    }
                    if let Some(slot) =
                        null_into_non_null_slot(field, value, type_ctx, schema_types, guard)
                    {
                        result.add_error(
                            ValidationError::error(
                                ErrorCode::EmitPayloadFieldTypeMismatch,
                                path,
                                format!(
                                    "Emit '{}' field '{}' builds a null where '{}' is declared",
                                    event_name,
                                    key,
                                    orbital_core_base::signature::describe_type(&slot)
                                ),
                            )
                            .with_suggestion("Give the member a value of its declared type, or declare it optional (`T?`)"),
                        );
                    }
                    // An empty list has no element type of its own; it takes the slot's.
                    let empty_list_in_list_slot = matches!(value, SExpression::Array(items) if items.is_empty())
                        && (expected.starts_with('[') || expected == "array");
                    let list_items = match value {
                        SExpression::Array(items)
                            if orbital_core_eval::literal_type::literal_value_type(value)
                                == Some("array") =>
                        {
                            list_element_type(expected).map(|element| (element, items))
                        }
                        _ => None,
                    };
                    if empty_list_in_list_slot {
                    } else if let Some((element, items)) = list_items {
                        if let Some(actual) =
                            list_item_mismatch(element, items, type_ctx, schema_types, guard)
                        {
                            result.add_error(
                                ValidationError::error(
                                    ErrorCode::EmitPayloadFieldTypeMismatch,
                                    path,
                                    format!(
                                        "Emit '{}' field '{}' has a list item of type '{}', declared as '{}'",
                                        event_name, key, actual, expected
                                    ),
                                )
                                .with_suggestion(format!(
                                    "Make every list item a '{}' (the list's element type is inferred from its items)",
                                    element
                                )),
                            );
                        } else if let Some((declared, inferred)) = declared_oir(field, schema_types)
                            .and_then(|declared| {
                                record_item_incompatible(value, &declared, type_ctx, guard)
                                    .map(|item| (declared, item))
                            })
                        {
                            result.add_error(
                                ValidationError::error(
                                    ErrorCode::EmitPayloadFieldTypeMismatch,
                                    path,
                                    format!(
                                        "Emit '{}' field '{}' has a list item of type '{}', declared as '{}'",
                                        event_name,
                                        key,
                                        orbital_core_base::signature::describe_type(&inferred),
                                        orbital_core_base::signature::describe_type(&declared)
                                    ),
                                )
                                .with_suggestion("Make every list item a record with the declared members"),
                            );
                        }
                    } else if let Some(actual) =
                        orbital_core_eval::literal_type::literal_value_type(value)
                            .filter(|_| !matches!(value, SExpression::Object(_)))
                    {
                        let members: Vec<&str> = (field.field_type == "union")
                            .then_some(field.properties.as_deref())
                            .flatten()
                            .map(|variants| {
                                variants.iter().map(|v| v.field_type.as_str()).collect()
                            })
                            .unwrap_or_default();
                        let fits = if members.is_empty() {
                            literal_fits(expected, actual, value)
                        } else {
                            members
                                .iter()
                                .any(|member| primitive_types_compatible(member, actual))
                        };
                        if !fits {
                            result.add_error(
                                ValidationError::error(
                                    ErrorCode::EmitPayloadFieldTypeMismatch,
                                    path,
                                    format!(
                                        "Emit '{}' field '{}' has value of type '{}', declared as '{}'",
                                        event_name, key, actual, expected
                                    ),
                                )
                                .with_suggestion(format!(
                                    "Align the emit literal value with the declared field_type '{}'",
                                    expected
                                )),
                            );
                        }
                    } else if let Some((declared, inferred)) = declared_oir(field, schema_types)
                        .and_then(|declared| {
                            record_literal_incompatible(value, &declared, type_ctx, guard)
                                .or_else(|| {
                                    if matches!(value, SExpression::Object(_)) {
                                        return None;
                                    }
                                    expr_return_incompatible_given(
                                        value, &declared, type_ctx, guard,
                                    )
                                })
                                .map(|inferred| (declared, inferred))
                        })
                    {
                        // Operator-call payload value (e.g. `(object/get (array/find …) id)`):
                        // `literal_value_type` returned `None`, so infer its result type through
                        // the expression, mirroring the `(set …)` backstop. Only a CONCRETE
                        // incompatible inferred type reaches here — an unresolvable shape or an
                        // unknowable `Json` inferred type never rejects.
                        result.add_error(
                            ValidationError::error(
                                ErrorCode::EmitPayloadFieldTypeMismatch,
                                path,
                                format!(
                                    "Emit '{}' field '{}' evaluates to '{}', declared as '{}'",
                                    event_name,
                                    key,
                                    orbital_core_base::signature::describe_type(&inferred),
                                    orbital_core_base::signature::describe_type(&declared)
                                ),
                            )
                            .with_suggestion(format!(
                                "Align the emit value with the declared field_type '{}' (wrap/convert the expression)",
                                expected
                            )),
                        );
                    }
                }
            }
        }
    }

    result
}

/// The declared type of the never-null slot a literal `null` written inside `value` (a record, or an expression that
/// builds records such as an `array/map` lambda) flows into, read top-down from the field's declared type.
fn null_into_non_null_slot(
    field: &PayloadField,
    value: &SExpression,
    type_ctx: &ExprReturnCtx<'_>,
    schema_types: &OrbitalSchema,
    guard: Option<&SExpression>,
) -> Option<orbital_core_base::ir::OirType> {
    if !matches!(
        value,
        SExpression::Array(_) | SExpression::Object(_) | SExpression::Null
    ) {
        return None;
    }
    let lowered = orbital_core_eval::lower::lower_sexpr(value).ok()?;
    let condition = guard.and_then(|guard| orbital_core_eval::lower::lower_sexpr(guard).ok());
    crate::type_infer::null_at_declared_slot(
        &lowered,
        &declared_oir(field, schema_types)?,
        condition.as_ref(),
        type_ctx,
    )
}

/// The failable operator whose maybe-missing result `value` is, when the payload field it fills may not be null.
fn missing_into_non_null_field(
    field: &PayloadField,
    value: &SExpression,
    type_ctx: &ExprReturnCtx<'_>,
    guard: Option<&SExpression>,
) -> Option<String> {
    if field.nullable == Some(true) || field.field_type.ends_with('?') {
        return None;
    }
    let oir = orbital_core_eval::lower::lower_sexpr(value).ok()?;
    let condition = guard.and_then(|guard| orbital_core_eval::lower::lower_sexpr(guard).ok());
    crate::type_infer::missing_failable_result(&oir, condition.as_ref(), type_ctx)
}

// The shallow literal-type classifier is `orbital_core::literal_value_type` —
// the single upstream source both this L2 backstop and the lolo L1 check call,
// so they never drift. It defers operator applications to `expr_return_incompatible`
// above (which infers their result type) instead of mis-typing them as `"array"`
// (CG-EMIT-PAYLOAD-SEXPR).

/// Enforce the payload invariant at every operator `emit` config.
///
/// **The invariant:** an event's declared payload type IS its access path.
/// Declare `Survey` → the payload is the row, read as `?name`. Declare
/// `{ row : Survey }` → read as `?row.name`. Any wrapping not in the type is a
/// lie; any field in the type that is not in the payload reads `undefined`.
///
/// **The rule:** every field an event DECLARES must exist in what the effect
/// PRODUCES. Declaring *fewer* fields than are emitted is legal and common —
/// declaring `{ data }` when the bus carries `{ data, totalCount }` just means
/// you only read `data` — so this is width subtyping (`declared ⊆ produced`),
/// not equality. Equality would reject the ~1,400 fetch sites that legitimately
/// omit `totalCount`.
///
/// This single rule replaces two hand-rolled predecessors, and covers the cases
/// each of them missed:
///   - `EmitSuccessPayloadWrapped` — persist-create/update-only, and only for a
///     wrapper naming that exact entity.
///   - `EmitSuccessPayloadReturnMismatch` — fired only when the declared payload
///     was entirely EMPTY, and keyed on `expects_entity_shape`, which matched
///     precisely the two `produces` declarations that were factually wrong
///     (`fetch`/`ref` claimed a bare entity while every executor emits
///     `{data, totalCount}`).
///
/// Because the rule is stated over any operator's real produced shape, it also
/// catches the mirror-image defect the old checks were blind to: an event
/// declaring a field that the operator never emits at all.
///
/// Hard error via `ValidationError::error`.
fn validate_emit_success_return(
    effect: &SExpression,
    path: &str,
    route_schemas: &HashMap<&str, &[PayloadField]>,
    entity_definitions: &HashMap<String, EntityDefinition>,
    registry: &ServiceRegistryData,
    schema: &OrbitalSchema,
) -> ValidationResult {
    let mut result = ValidationResult::new();

    let SExpression::Array(arr) = effect else {
        return result;
    };
    let Some(SExpression::String(op_name)) = arr.first() else {
        return result;
    };

    // Each slot a call can fire: the bus key it fires on and the payload the
    // operator puts there. `None` = undecidable at this call site (no effect
    // metadata, an opaque `any`, an unresolvable union): never guess.
    let produced_slots = (|| {
        Ok::<_, orbital_core_base::language_data::LanguageDataError>([
            (
                &["success"] as &[&str],
                produced_shape::produced_payload(
                    op_name.as_str(),
                    arr.as_slice(),
                    entity_definitions,
                    registry,
                    &|name| {
                        crate::phases::resolve::declared_struct_type(schema, name)
                            .ok()
                            .flatten()
                    },
                )?,
            ),
            (
                &["failure"] as &[&str],
                produced_shape::produced_failure_payload(op_name.as_str(), arr.as_slice())?,
            ),
            (
                &["onMessage"] as &[&str],
                produced_shape::produced_message_payload(op_name.as_str(), arr.as_slice())?,
            ),
        ])
    })();
    let slots: [(&[&str], Option<Vec<PayloadField>>); 3] = match produced_slots {
        Ok(slots) => slots,
        Err(fault) => {
            result.add_error(ValidationError::error(
                ErrorCode::LanguageDataFault,
                path,
                format!("{}: {fault}", fault.code()),
            ));
            return result;
        }
    };
    for (emit_keys, produced) in slots {
        let Some(produced) = produced else { continue };
        let Some((emit_key, success_event)) = emit_keys
            .iter()
            .find_map(|key| emit_event_for_key(arr.as_slice(), key).map(|event| (*key, event)))
        else {
            continue;
        };
        // Unknown events are reported by `effect::validate_emit_against_declaration`.
        let Some(declared_payload) = route_schemas.get(success_event.as_str()) else {
            continue;
        };
        check_declared_against_produced(
            &ProducedCheck {
                op_name,
                emit_key,
                success_event: &success_event,
                path,
                schema,
                entities: entity_definitions,
            },
            declared_payload,
            &produced,
            &mut result,
        );
    }

    result
}

/// One operator call's produced payload judged against an event's declared payload.
struct ProducedCheck<'a> {
    op_name: &'a str,
    emit_key: &'a str,
    success_event: &'a str,
    path: &'a str,
    schema: &'a OrbitalSchema,
    entities: &'a HashMap<String, EntityDefinition>,
}

/// The produced and the declared types of one payload field, as the checker's types, when both can be judged: a
/// produced side that says too little (an opaque, open or relation-valued part) or a declared side that names a type no
/// program, entity or sealed declaration spells is not decidable, never a contradiction.
fn comparable_types(
    check: &ProducedCheck<'_>,
    produced: &PayloadField,
    declared: &PayloadField,
) -> Option<(orbital_core_base::ir::OirType, orbital_core_base::ir::OirType)> {
    let produced_type = produced_shape::produced_oir(produced)?;
    let declared_type = crate::phases::resolve::payload_field_oir_type(declared, check.schema).ok()?;
    type_is_decidable(&declared_type, &|name| check_resolve(check.schema, name), check.entities)
        .then_some((produced_type, declared_type))
}

/// A produced list whose element type is not known is still a list: declared as a scalar it is a contradiction.
fn list_into_scalar(
    check: &ProducedCheck<'_>,
    produced: &PayloadField,
    declared: &PayloadField,
) -> Option<(String, orbital_core_base::ir::OirType)> {
    use orbital_core_base::ir::OirType;
    let tag = produced.field_type.trim();
    let is_list = matches!(tag, "array" | "list") || orbital_core_base::ir::types::payload_array_item_type(tag).is_some();
    if !is_list {
        return None;
    }
    let declared_type = crate::phases::resolve::payload_field_oir_type(declared, check.schema).ok()?;
    matches!(
        declared_type,
        OirType::String
            | OirType::Number
            | OirType::Integer
            | OirType::Sized { .. }
            | OirType::Boolean
            | OirType::Date
            | OirType::DateTime
            | OirType::Instant
            | OirType::Money
            | OirType::Bytes
    )
    .then(|| (tag.to_string(), declared_type))
}

fn check_resolve(schema: &OrbitalSchema, name: &str) -> Option<orbital_core_base::ir::OirType> {
    crate::phases::resolve::declared_struct_type(schema, name)
        .ok()
        .flatten()
}

/// The code of a declared field the operator does not emit: `browser/page-facts` names the unrequested fact.
fn not_produced_code(op_name: &str) -> ErrorCode {
    if op_name == "browser/page-facts" {
        ErrorCode::PageFactsUnrequestedRead
    } else {
        ErrorCode::EmitPayloadNotProduced
    }
}

fn check_declared_against_produced(
    check: &ProducedCheck<'_>,
    declared_payload: &[PayloadField],
    produced: &[PayloadField],
    result: &mut ValidationResult,
) {
    check_fields_against_produced(check, declared_payload, produced, false, "", result);
}

fn check_fields_against_produced(
    check: &ProducedCheck<'_>,
    declared_payload: &[PayloadField],
    produced: &[PayloadField],
    open: bool,
    prefix: &str,
    result: &mut ValidationResult,
) {
    let ProducedCheck {
        op_name,
        emit_key,
        success_event,
        path,
        ..
    } = *check;
    for declared in declared_payload.iter() {
        let declared_path = format!("{prefix}{}", declared.name);
        match produced.iter().find(|p| p.name == declared.name) {
            None if open => {}
            None => {
                result.add_error(
                    ValidationError::error(
                        not_produced_code(op_name),
                        path,
                        format!(
                            "Event '{}' declares payload field '{}', but '{}' emits {} on '{}' — '{}' is not one of them, so '?{}' reads undefined at runtime",
                            success_event,
                            declared_path,
                            op_name,
                            describe_fields(produced),
                            emit_key,
                            declared_path,
                            declared_path
                        ),
                    )
                    .with_suggestion(format!(
                        "Declare '{}' with the shape '{}' actually emits ({}), or drop the field",
                        success_event,
                        op_name,
                        describe_fields(produced)
                    )),
                );
            }
            Some(produced_field) => {
                // The kernel refuses a delivery that lacks a member declared `!` (EXEC-EVAL-9a, EXEC-EVAL-10).
                if declared.required == Some(true) && produced_field.required == Some(false) {
                    result.add_error(
                        ValidationError::error(
                            ErrorCode::EmitPayloadNotProduced,
                            path,
                            format!(
                                "Event '{}' declares payload field '{}' required, but '{}' may leave it out on '{}', so the kernel refuses that delivery",
                                success_event, declared_path, op_name, emit_key
                            ),
                        )
                        .with_suggestion(format!(
                            "Declare '{}.{}' without '!' and guard its read (`(!= ?{} null)`)",
                            success_event, declared_path, declared_path
                        )),
                    );
                    continue;
                }
                // Two records are compared member by member below, each member through this same comparison.
                let records = declared.properties.as_deref().is_some_and(|members| !members.is_empty())
                    && produced_field.properties.is_some();
                // Only a CONCRETE disagreement is reported: a part the produced side leaves opaque is not decidable.
                if !records {
                    let refused = match comparable_types(check, produced_field, declared) {
                        Some((produced_type, declared_type)) => {
                            let resolve = |name: &str| check_resolve(check.schema, name);
                            orbital_core_base::type_compat::checked_sub_with_named(&produced_type, &declared_type, &resolve)
                                .is_none()
                                .then(|| (orbital_core_base::signature::describe_type(&produced_type), declared_type))
                        }
                        None => list_into_scalar(check, produced_field, declared),
                    };
                    {
                        if let Some((produced_text, declared_type)) = refused {
                            result.add_error(
                                ValidationError::error(
                                    ErrorCode::EmitPayloadNotProduced,
                                    path,
                                    format!(
                                        "Event '{}' declares payload field '{}' as '{}', but '{}' emits it as '{}'",
                                        success_event,
                                        declared_path,
                                        orbital_core_base::signature::describe_type(&declared_type),
                                        op_name,
                                        produced_text
                                    ),
                                )
                                .with_suggestion(format!(
                                    "Align '{}.{}' with the emitted type '{}'",
                                    success_event, declared_path, produced_text
                                )),
                            );
                            continue;
                        }
                    }
                }
                if let (Some(declared_members), Some(produced_members)) = (
                    declared.properties.as_deref(),
                    produced_field.properties.as_deref(),
                ) {
                    let item = if declared.field_type.starts_with('[') {
                        "[]"
                    } else {
                        ""
                    };
                    check_fields_against_produced(
                        check,
                        declared_members,
                        produced_members,
                        produced_field.additional_properties.is_some(),
                        &format!("{declared_path}{item}."),
                        result,
                    );
                }
            }
        }
    }
}

/// Render a produced shape as a readable field list for diagnostics.
fn describe_fields(fields: &[PayloadField]) -> String {
    if fields.is_empty() {
        return "no payload".to_string();
    }
    let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    format!("{{ {} }}", names.join(", "))
}

/// Read `emit.<key>`'s event name off whichever trailing argument carries the
/// options object.
///
/// Scans from the back for the first object with an `emit` block rather than
/// indexing a per-operator slot. The previous slot table was wrong in two
/// ways at once: it read `set` at `args[3]` (`set` has `maxArity: 2`, so the
/// slot never exists) and matched `"call_service"` (not an operator name — the
/// real one is `call-service`). Scanning is also robust to persist's 3- vs 4-element forms.
fn emit_event_for_key(args: &[SExpression], key: &str) -> Option<String> {
    args.iter()
        .rev()
        .find_map(|value| {
            let SExpression::Object(obj) = value else {
                return None;
            };
            let SExpression::Object(emit_obj) = obj.get("emit")? else {
                return None;
            };
            match emit_obj.get(key)? {
                SExpression::String(s) => Some(s.clone()),
                _ => None,
            }
        })
        .map(|v| v.into_inner())
}

/// Lenient primitive compatibility — delegated to orbital-core's canonical
/// `set_value_type_compatible` (the `sub`/`Coercion` relation), which is a
/// strict superset of this check's historical arms (equal kinds, raw
/// `Map<...>` tags vs object literals, `any`, the date family vs
/// string/number, entity/relation vs object/string). The fork was deduped in
/// Phase 4.1; the differential harness pins zero baseline movement.
/// The type a payload field declares, as the kernel checks a delivery against it (`payload_view`: a member without
/// `!` admits null); `None` for one with no shape, which `validate_type_shapes` reports.
fn declared_oir(
    field: &PayloadField,
    schema: &OrbitalSchema,
) -> Option<orbital_core_base::ir::OirType> {
    crate::phases::resolve::payload_field_oir_type(field, schema)
        .ok()
        .map(orbital_core_base::ir::types::payload_view)
}

/// The element type of a `[T]` slot (`[string]` -> `string`); `None` for a bare `array`, a tuple (`[a, b]`) or
/// anything that is not a one-element list type.
fn list_element_type(declared: &str) -> Option<&str> {
    let inner = declared.strip_prefix('[')?.strip_suffix(']')?.trim();
    (!inner.is_empty() && !inner.contains(',')).then_some(inner)
}

/// The kind of the first item of a list literal that does not fit `element`: a literal by its kind, a nested list
/// literal against a nested list slot, anything else (a binding, an operator call) by its inferred type.
fn list_item_mismatch(
    element: &str,
    items: &[SExpression],
    type_ctx: &ExprReturnCtx<'_>,
    schema_types: &OrbitalSchema,
    guard: Option<&SExpression>,
) -> Option<String> {
    for item in items {
        match orbital_core_eval::literal_type::literal_value_type(item) {
            Some("array") => {
                if let (SExpression::Array(inner), Some(inner_element)) =
                    (item, list_element_type(element))
                {
                    if let Some(bad) =
                        list_item_mismatch(inner_element, inner, type_ctx, schema_types, guard)
                    {
                        return Some(bad);
                    }
                } else if !primitive_types_compatible(element, "array") {
                    return Some("array".to_string());
                }
            }
            Some(actual) => {
                if !primitive_types_compatible(element, actual) {
                    return Some(actual.to_string());
                }
            }
            None => {
                let element_field = PayloadField {
                    nullable: None,
                    additional_properties: None,
                    name: String::new(),
                    field_type: element.to_string(),
                    values: None,
                    required: None,
                    description: None,
                    properties: None,
                    type_when: None,
                    entity: None,
                    projected_from: None,
                    items: None,
                    relation: None,
                };
                if let Some(inferred) = declared_oir(&element_field, schema_types)
                    .and_then(|declared| expr_return_incompatible_given(item, &declared, type_ctx, guard))
                {
                    return Some(orbital_core_base::type_compat::oir_type_kind(&inferred));
                }
            }
        }
    }
    None
}

/// The record an object literal writes, each member typed by its own value (an uninferable member is unknown).
fn literal_record_type<C: crate::type_infer::TypeCtx>(
    value: &SExpression,
    ctx: &C,
    guard: Option<&orbital_core_base::ir::OirExpr>,
) -> orbital_core_base::ir::OirType {
    use orbital_core_base::ir::{OirField, OirType};
    match value {
        SExpression::Object(members) => {
            let mut fields: Vec<OirField> = members
                .iter()
                .map(|(name, member)| {
                    OirField::new(name.clone(), literal_record_type(member, ctx, guard))
                })
                .collect();
            fields.sort_by(|a, b| a.name.cmp(&b.name));
            OirType::Struct {
                additional: None,
                fields: fields.into(),
            }
        }
        _ => crate::phases::resolve::resolve_sexpr_standalone(value)
            .ok()
            .and_then(|resolved| match guard {
                Some(condition) => {
                    crate::type_infer::infer_under_condition(condition, &resolved, ctx)
                }
                None => crate::type_infer::infer_oir_expr_type(&resolved, ctx),
            })
            .unwrap_or_else(OirType::erased),
    }
}

/// An object literal against its declared slot, compared as the record it writes through the one assignability
/// relation (aliases and program types resolved). `Some(record)` when it does not fit; `None` for any other value.
fn record_literal_incompatible<C: crate::type_infer::TypeCtx>(
    value: &SExpression,
    declared: &orbital_core_base::ir::OirType,
    ctx: &C,
    guard: Option<&SExpression>,
) -> Option<orbital_core_base::ir::OirType> {
    if !matches!(value, SExpression::Object(_)) {
        return None;
    }
    let condition = guard.and_then(|g| crate::phases::resolve::resolve_sexpr_standalone(g).ok());
    let literal = with_message_keys(value, literal_record_type(value, ctx, condition.as_ref()), declared, &|name| {
        ctx.named_type(name)
    });
    let fits = orbital_core_base::type_compat::sub_with_named(&literal, declared, &|name| {
        ctx.named_type(name)
    })
    .is_some_and(|c| !c.requires_cast());
    (!fits).then_some(literal)
}

/// `literal` with each member typed `MessageKey` where `value` writes a key the lowering qualified and `declared`
/// declares a `MessageKey`: a knob's key reaches the check as the literal it holds, so its type is read off the slot.
fn with_message_keys(
    value: &SExpression,
    literal: orbital_core_base::ir::OirType,
    declared: &orbital_core_base::ir::OirType,
    named: &dyn Fn(&str) -> Option<orbital_core_base::ir::OirType>,
) -> orbital_core_base::ir::OirType {
    use orbital_core_base::ir::{OirField, OirType};
    let declared = match declared {
        OirType::Optional { inner } => return with_message_keys(value, literal, inner, named),
        OirType::TypeRef { name } => match named(name) {
            Some(resolved) => return with_message_keys(value, literal, &resolved, named),
            None => return literal,
        },
        other => other,
    };
    match (value, literal, declared) {
        (value, _, OirType::MessageKey) if writes_a_key(value) => OirType::MessageKey,
        (SExpression::Object(members), OirType::Struct { fields, additional }, OirType::Struct { fields: slots, .. }) => {
            let fields: Vec<OirField> = fields
                .iter()
                .map(|field| {
                    let slot = slots.iter().find(|slot| slot.name == field.name);
                    let member = members.iter().find(|(name, _)| name.as_str() == field.name);
                    match (slot, member) {
                        (Some(slot), Some((_, member))) => {
                            let mut typed = field.clone();
                            typed.field_type = with_message_keys(member, field.field_type.clone(), &slot.field_type, named);
                            typed
                        }
                        _ => field.clone(),
                    }
                })
                .collect();
            OirType::Struct { fields: fields.into(), additional }
        }
        (_, literal, _) => literal,
    }
}

/// Whether `value` is a key the lowering qualified, or an `if` whose branches each are.
fn writes_a_key(value: &SExpression) -> bool {
    match value {
        SExpression::String(text) => orbital_core_base::messages::is_qualified_key(text),
        SExpression::Array(items) => match items.as_slice() {
            [SExpression::String(head), _, then_branch, else_branch] if head == "if" => {
                writes_a_key(then_branch) && writes_a_key(else_branch)
            }
            _ => false,
        },
        _ => false,
    }
}

/// Whether a literal of primitive kind `actual` fits a field declared `expected`; a key the lowering qualified fits a
/// `MessageKey` field.
fn literal_fits(expected: &str, actual: &str, value: &SExpression) -> bool {
    primitive_types_compatible(expected, actual)
        || (expected == "MessageKey"
            && matches!(value, SExpression::String(text) if orbital_core_base::messages::is_qualified_key(text)))
}

/// The closed set (`"a" | "b"`) a string literal written inside `value` falls outside, read top-down through the
/// declared type's records, lists and optionals; `None` when every string literal is a member or the slot is open.
fn closed_set_misses(
    value: &SExpression,
    declared: &orbital_core_base::ir::OirType,
) -> Option<String> {
    use orbital_core_base::ir::OirType;
    match (value, declared) {
        (_, OirType::Optional { inner }) => closed_set_misses(value, inner),
        (SExpression::String(literal), OirType::Enum { name }) => {
            let members = orbital_core_base::type_compat::literal_union_members(name)?;
            (!literal.contains('@') && !members.contains(literal)).then(|| members.join(", "))
        }
        (SExpression::Array(items), OirType::Array { inner })
            if orbital_core_eval::literal_type::literal_value_type(value) == Some("array") =>
        {
            items.iter().find_map(|item| closed_set_misses(item, inner))
        }
        (SExpression::Object(members), OirType::Struct { fields, .. }) => {
            members.iter().find_map(|(name, member)| {
                let field = fields.iter().find(|field| &field.name == name)?;
                closed_set_misses(member, &field.field_type)
            })
        }
        _ => None,
    }
}

/// The record type of the first record literal in a list literal that does not fit the declared list's element type.
fn record_item_incompatible<C: crate::type_infer::TypeCtx>(
    value: &SExpression,
    declared: &orbital_core_base::ir::OirType,
    ctx: &C,
    guard: Option<&SExpression>,
) -> Option<orbital_core_base::ir::OirType> {
    let (SExpression::Array(items), orbital_core_base::ir::OirType::Array { inner }) =
        (value, declared)
    else {
        return None;
    };
    if orbital_core_eval::literal_type::literal_value_type(value) != Some("array") {
        return None;
    }
    items
        .iter()
        .find_map(|item| record_literal_incompatible(item, inner, ctx, guard))
}

fn primitive_types_compatible(declared: &str, actual: &str) -> bool {
    orbital_core_base::type_compat::set_value_type_compatible(declared, actual)
}

#[cfg(test)]
mod tests {
    use orbital_core_base::json_value::{from_json_str, from_json_value};
    use super::*;

    #[test]
    fn a_qualified_key_literal_fits_a_message_key_slot() {
        use orbital_core_base::ir::{OirField, OirType};
        let lit = |v: serde_json::Value| -> SExpression { from_json_value(&v).unwrap() };
        assert!(literal_fits("MessageKey", "string", &lit(serde_json::json!("panel:begin"))));
        assert!(!literal_fits("MessageKey", "string", &lit(serde_json::json!("begin"))), "control: a plain string");
        assert!(!literal_fits("string", "number", &lit(serde_json::json!(3))), "control: other kinds unchanged");
        let slot = OirType::Struct { fields: vec![OirField::new("key", OirType::MessageKey), OirField::new("x", OirType::Number)].into(), additional: None };
        let string_record = |x: OirType| OirType::Struct { fields: vec![OirField::new("key", OirType::String), OirField::new("x", x)].into(), additional: None };
        let named = |name: &str| (name == "T").then(|| slot.clone());
        let typed = with_message_keys(&lit(serde_json::json!({ "key": "panel:begin", "x": 1 })), string_record(OirType::Number), &OirType::TypeRef { name: "T".into() }, &named);
        let OirType::Struct { fields, .. } = typed else { panic!("a record") };
        assert_eq!(fields[0].field_type, OirType::MessageKey);
        assert_eq!(fields[1].field_type, OirType::Number, "control: a number member is untouched");
        let plain = with_message_keys(&lit(serde_json::json!({ "key": "begin", "x": 1 })), string_record(OirType::Number), &slot, &named);
        let OirType::Struct { fields, .. } = plain else { panic!("a record") };
        assert_eq!(fields[0].field_type, OirType::String, "edge: an unqualified literal stays a string");
    }

    #[test]
    fn an_if_of_qualified_keys_in_a_record_member_is_a_message_key() {
        use orbital_core_base::ir::{OirField, OirType};
        let lit = |v: serde_json::Value| -> SExpression { from_json_value(&v).unwrap() };
        let slot = OirType::Struct { fields: vec![OirField::new("key", OirType::MessageKey)].into(), additional: None };
        let string_record = OirType::Struct { fields: vec![OirField::new("key", OirType::String)].into(), additional: None };
        let named = |_: &str| None;
        let typed = with_message_keys(&lit(serde_json::json!({ "key": ["if", "@e.f", "panel:a", "panel:b"] })), string_record.clone(), &slot, &named);
        let OirType::Struct { fields, .. } = typed else { panic!("a record") };
        assert_eq!(fields[0].field_type, OirType::MessageKey);
        let plain = with_message_keys(&lit(serde_json::json!({ "key": ["if", "@e.f", "panel:a", "b"] })), string_record, &slot, &named);
        let OirType::Struct { fields, .. } = plain else { panic!("a record") };
        assert_eq!(fields[0].field_type, OirType::String, "control: a plain branch stays a string");
    }

    fn empty_program() -> OrbitalSchema {
        from_json_str(r#"{ "name": "empty", "orbitals": [] }"#).expect("schema parses")
    }

    /// The findings the operator-to-event comparison reports for one produced field against one declared field.
    fn produced_findings(produced: PayloadField, declared: PayloadField) -> Vec<String> {
        let schema = empty_program();
        let entities = HashMap::new();
        let mut found = ValidationResult::new();
        check_declared_against_produced(
            &ProducedCheck {
                op_name: "op",
                emit_key: "success",
                success_event: "Ev",
                path: "p",
                schema: &schema,
                entities: &entities,
            },
            &[declared],
            &[produced],
            &mut found,
        );
        found.errors.iter().map(|e| e.message.clone()).collect()
    }

    fn scalar_pair(produced: &str, declared: &str) -> Vec<String> {
        produced_findings(
            produced_shape::scalar_field("x", produced),
            produced_shape::scalar_field("x", declared),
        )
    }

    fn record(name: &str, members: Vec<PayloadField>) -> PayloadField {
        let mut record = produced_shape::scalar_field(name, "object");
        record.properties = Some(members.into());
        record
    }

    #[test]
    fn a_produced_point_in_time_is_only_ever_iso_text_of_its_own_shape() {
        for produced in ["datetime", "instant", "timestamp"] {
            assert!(scalar_pair(produced, produced).is_empty(), "{produced} fits itself");
            assert_eq!(scalar_pair(produced, "number").len(), 1, "{produced} is not a number");
            assert_eq!(scalar_pair(produced, "date").len(), 1, "{produced} is not a date");
        }
        assert!(scalar_pair("date", "date").is_empty());
        assert_eq!(scalar_pair("date", "number").len(), 1, "a date is not a number");
        assert_eq!(scalar_pair("date", "datetime").len(), 1, "date and datetime never mix");
        assert_eq!(scalar_pair("date", "instant").len(), 1, "date and instant never mix");
        assert!(scalar_pair("money", "number").is_empty(), "control: money is numeric at rest");
        assert_eq!(scalar_pair("money", "date").len(), 1, "control");
    }

    #[test]
    fn a_produced_number_declared_as_a_string_is_refused_and_equal_shapes_pass() {
        let found = scalar_pair("number", "string");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("'x'") && found[0].contains("number") && found[0].contains("string"), "{found:?}");
        assert!(scalar_pair("string", "string").is_empty(), "control: equal scalars");
    }

    #[test]
    fn a_produced_record_whose_member_has_another_type_than_the_declared_record_is_refused() {
        let produced = |title: &str| record("row", vec![produced_shape::scalar_field("title", title)]);
        let declared = record("row", vec![produced_shape::scalar_field("title", "string")]);
        let found = produced_findings(produced("number"), declared.clone());
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("'row.title'"), "{found:?}");
        assert!(produced_findings(produced("string"), declared).is_empty(), "control: equal record shapes");
    }

    #[test]
    fn a_produced_record_declared_as_a_scalar_is_refused() {
        let produced = record("row", vec![produced_shape::scalar_field("title", "string")]);
        assert_eq!(produced_findings(produced, produced_shape::scalar_field("row", "string")).len(), 1);
    }

    #[test]
    fn an_opaque_produced_element_type_yields_no_finding() {
        let list = |tag: &str| produced_shape::scalar_field("rows", tag);
        let declared = produced_shape::scalar_field("rows", "[string]");
        assert!(produced_findings(list("[object]"), declared.clone()).is_empty(), "an element with no shape");
        assert!(produced_findings(list("[any]"), declared.clone()).is_empty(), "an unspelled element");
        assert!(produced_findings(list("object"), produced_shape::scalar_field("rows", "string")).is_empty(), "a bare object");
        assert_eq!(produced_findings(list("[number]"), declared).len(), 1, "control: a known element of another type");
    }

    /// True when the payload-invariant check flagged `event`. Scans both
    /// buckets even though the check is a hard error (lands in `errors`)
    /// so the helper stays correct regardless of severity.
    fn has_wrapped(ctx: &ValidationContext, event: &str) -> bool {
        ctx.result
            .errors
            .iter()
            .chain(ctx.result.warnings.iter())
            .any(|e| e.code == ErrorCode::EmitPayloadNotProduced && e.message.contains(event))
    }

    /// The fixture every payload-invariant test uses. The entity is INLINE (not
    /// a string reference) because the check resolves the produced shape from
    /// `ctx.entity_definitions` — without a real entity it has no shape to
    /// compare against and, by design, declines to check rather than guess.
    fn persist_trait_json(emits: &str, effect: &str) -> String {
        // The kernel judges a completion against the trait's own event declaration, so each declared emit is also an event.
        let events = emits.replace(r#""event":"#, r#""key":"#);
        format!(
            r#"{{
                "name": "wrap-app",
                "orbitals": [{{
                    "name": "ThreadOrbital",
                    "entity": {{
                        "name": "ThreadPost",
                        "fields": [
                            {{ "name": "id", "type": "string" }},
                            {{ "name": "content", "type": "string" }}
                        ]
                    }},
                    "traits": [{{
                        "name": "ThreadPostCreate",
                        "emits": [{emits}],
                        "stateMachine": {{
                            "states": [{{ "name": "browsing", "isInitial": true }}],
                            "events": [{events}],
                            "transitions": [{{
                                "from": "browsing", "to": "browsing", "event": "SUBMIT",
                                "effects": [{effect}]
                            }}]
                        }}
                    }}]
                }}]
            }}"#
        )
    }

    /// Unit tests call `validate_all_emit_payloads` directly, bypassing
    /// `validate_comprehensive_full` and therefore Phase 1 (`collect_names`),
    /// which is what normally populates `entity_definitions`. Seed it the same
    /// way so the produced shape is resolvable.
    fn ctx_with_seeded_entities(schema: &OrbitalSchema) -> ValidationContext {
        let mut ctx = ValidationContext::new();
        for orbital in &schema.orbitals {
            if let Some(entity) = orbital.entity.as_inline() {
                ctx.entity_definitions
                    .insert(entity.name.clone(), entity.clone());
            }
        }
        ctx
    }

    fn check(emits: &str, effect: &str) -> ValidationContext {
        let json = persist_trait_json(emits, effect);
        let schema: OrbitalSchema = from_json_str(&json).expect("schema parses");
        let mut ctx = ctx_with_seeded_entities(&schema);
        validate_all_emit_payloads(&schema, &mut ctx);
        ctx
    }

    const CREATE: &str = r#"["persist", "create", "ThreadPost", { "content": "@entity.content" }, { "emit": { "success": "ThreadPostCreated" } }]"#;

    /// POSITIVE CONTROL — the exact std-thread `ThreadPostCreated` defect
    /// (round 5, found live): `persist create` emits the row FLAT, so an event
    /// declaring `{ row : ThreadPost }` has a field `row` that is never emitted.
    /// Every `?row.<field>` read is undefined at runtime.
    ///
    /// This is the alias-only lowering: one field, `properties: None`,
    /// `field_type` == the entity's own name.
    #[test]
    fn persist_create_wrapped_row_warns() {
        let ctx = check(
            r#"{ "event": "ThreadPostCreated", "payloadSchema": [{ "name": "row", "type": "ThreadPost" }] }"#,
            CREATE,
        );
        assert!(
            has_wrapped(&ctx, "ThreadPostCreated"),
            "a persist create whose event declares a `row` wrapper must warn — persist emits the row flat"
        );
    }

    /// Same defect via `persist update`.
    #[test]
    fn persist_update_wrapped_row_warns() {
        let ctx = check(
            r#"{ "event": "ThreadPostUpdated", "payloadSchema": [{ "name": "row", "type": "ThreadPost" }] }"#,
            r#"["persist", "update", "ThreadPost", { "content": "@entity.content" }, { "emit": { "success": "ThreadPostUpdated" } }]"#,
        );
        assert!(
            has_wrapped(&ctx, "ThreadPostUpdated"),
            "a persist update whose event declares a `row` wrapper must warn"
        );
    }

    /// POSITIVE CONTROL — the same wrap arriving through the OTHER lowering
    /// path. When the event also carries an inline `emits {}` restatement (the
    /// corpus-mandated form whenever a matching alias exists), `lower_emit`
    /// EXPANDS the entity to `field_type: "object"` + `properties`, rather than
    /// leaving a bare entity name. The first cut of this check only recognised
    /// the alias-only shape and was therefore silently inert on essentially
    /// every real corpus file. The general rule sees both, because it compares
    /// field NAMES against what is produced rather than pattern-matching a shape.
    #[test]
    fn persist_create_inline_restatement_wrapped_row_warns() {
        let ctx = check(
            r#"{ "event": "ThreadPostCreated", "payloadSchema": [{ "name": "row", "type": "object", "properties": [{ "name": "id", "type": "string" }, { "name": "content", "type": "string" }] }] }"#,
            CREATE,
        );
        assert!(
            has_wrapped(&ctx, "ThreadPostCreated"),
            "an inline-restated row wrapper must warn just like the alias-only form"
        );
    }

    fn null_into_field(field_type: &str, nullable: bool, value: &str) -> usize {
        let nullable = if nullable {
            r#", "nullable": true"#
        } else {
            ""
        };
        let ctx = check(
            &format!(
                r#"{{ "event": "Parsed", "payloadSchema": [{{ "name": "n", "type": "{field_type}"{nullable} }}] }}"#
            ),
            &format!(r#"["emit", "Parsed", {{ "n": {value} }}]"#),
        );
        ctx.result
            .errors
            .iter()
            .filter(|e| {
                e.code == ErrorCode::OperatorNullOperand && e.message.contains("never null")
            })
            .count()
    }

    #[test]
    fn a_failable_result_emitted_into_a_never_null_field_is_refused() {
        let parsed = r#"["str/to-number", "@entity.content"]"#;
        assert_eq!(
            null_into_field("number", false, parsed),
            1,
            "the parse can answer null"
        );
        assert_eq!(
            null_into_field("number", true, parsed),
            0,
            "control: a nullable field takes it"
        );
        assert_eq!(
            null_into_field(
                "number",
                false,
                r#"["or", ["str/to-number", "@entity.content"], 0]"#
            ),
            0,
            "control: a default answers it"
        );
    }

    fn knob_emit_findings(config: &str, value: &str) -> usize {
        let json = persist_trait_json(
            r#"{ "event": "BOARD_PRESSED", "payloadSchema": [{ "name": "x", "type": "number" }] }"#,
            &format!(r#"["emit", "@config.pressed", {{ "x": {value} }}]"#),
        )
        .replace(
            r#""name": "ThreadPostCreate","#,
            &format!(r#""name": "ThreadPostCreate", "config": {{ "pressed": {config} }},"#),
        );
        let schema: OrbitalSchema = from_json_str(&json).expect("schema parses");
        let mut ctx = ctx_with_seeded_entities(&schema);
        validate_all_emit_payloads(&schema, &mut ctx);
        ctx.result
            .errors
            .iter()
            .filter(|e| e.code == ErrorCode::EmitPayloadFieldTypeMismatch)
            .count()
    }

    const PRESSED_KNOB: &str = r#"{ "type": "event", "default": "BOARD_PRESSED" }"#;
    const MAYBE_NUMBER: &str = r#"["str/to-number", "@entity.content"]"#;

    #[test]
    fn a_config_named_emit_is_checked_against_the_payload_its_knob_default_declares() {
        assert_eq!(knob_emit_findings(PRESSED_KNOB, MAYBE_NUMBER), 1);
    }

    #[test]
    fn a_config_named_emit_whose_value_is_defaulted_stays_clean() {
        assert_eq!(
            knob_emit_findings(PRESSED_KNOB, r#"["default", ["str/to-number", "@entity.content"], 0]"#),
            0
        );
    }

    #[test]
    fn a_config_named_emit_whose_knob_has_no_decidable_value_is_not_checked() {
        assert_eq!(knob_emit_findings(r#"{ "type": "event" }"#, MAYBE_NUMBER), 0);
    }

    fn null_member(nullable: bool, value: &str) -> usize {
        let nullable = if nullable {
            r#", "nullable": true"#
        } else {
            ""
        };
        let ctx = check(
            &format!(
                r#"{{ "event": "Parsed", "payloadSchema": [{{ "name": "units", "type": "[object]", "properties": [{{ "name": "content", "type": "string", "required": true{nullable} }}] }}] }}"#
            ),
            &format!(
                r#"["emit", "Parsed", {{ "units": ["array/map", ["list", 1], ["fn", "r", {{ "content": {value} }}]] }}]"#
            ),
        );
        ctx.result
            .errors
            .iter()
            .filter(|e| {
                e.code == ErrorCode::EmitPayloadFieldTypeMismatch
                    && e.message.contains("builds a null")
            })
            .count()
    }

    #[test]
    fn a_null_built_in_a_lambda_record_into_a_never_null_member_is_refused() {
        assert_eq!(null_member(false, "null"), 1);
        assert_eq!(
            null_member(false, r#"["if", true, "a", null]"#),
            1,
            "an if arm that is null"
        );
        assert_eq!(
            null_member(true, "null"),
            0,
            "control: an optional member takes it"
        );
        assert_eq!(
            null_member(false, r#""text""#),
            0,
            "control: a present string passes"
        );
    }

    fn narrowed_emit_findings(body: &str) -> usize {
        let ctx = check(
            r#"{ "event": "Parsed", "payloadSchema": [{ "name": "n", "type": "number" }] }"#,
            &format!(r#"["let", [["x", ["str/to-number", "@entity.content"]]], {body}]"#),
        );
        ctx.result
            .errors
            .iter()
            .filter(|e| {
                matches!(
                    e.code,
                    ErrorCode::EmitPayloadFieldTypeMismatch | ErrorCode::OperatorNullOperand
                )
            })
            .count()
    }

    #[test]
    fn a_null_test_on_a_let_local_narrows_it_in_an_emit_payload() {
        let emit = r#"["emit", "Parsed", { "n": "@x" }]"#;
        let fail = r#"["log", "info", "none"]"#;
        assert_eq!(
            narrowed_emit_findings(emit),
            1,
            "control: untested, the local may be null"
        );
        assert_eq!(
            narrowed_emit_findings(&format!(r#"["if", ["=", "@x", null], {fail}, {emit}]"#)),
            0,
            "else of an equality test"
        );
        assert_eq!(
            narrowed_emit_findings(&format!(r#"["if", ["!=", "@x", null], {emit}, {fail}]"#)),
            0,
            "then of an inequality test"
        );
        assert_eq!(
            narrowed_emit_findings(&format!(
                r#"["if", ["and", true, ["!=", "@x", null]], {emit}, {fail}]"#
            )),
            0,
            "inside an and chain"
        );
        assert_eq!(
            narrowed_emit_findings(&format!(r#"["when", ["!=", "@x", null], {emit}]"#)),
            0,
            "when body"
        );
        assert_eq!(
            narrowed_emit_findings(&format!(r#"["if", ["=", "@x", null], {emit}, {fail}]"#)),
            1,
            "control: the null branch is not narrowed"
        );
        assert_eq!(
            narrowed_emit_findings(&format!(
                r#"["if", ["or", ["!=", "@x", null], true], {emit}, {fail}]"#
            )),
            1,
            "control: an or does not show it present"
        );
    }

    #[test]
    fn a_let_local_bound_inside_a_null_test_branch_takes_the_narrowed_type() {
        let rebound = r#"["let", [["y", "@x"]], ["emit", "Parsed", { "n": "@y" }]]"#;
        let fail = r#"["log", "info", "none"]"#;
        assert_eq!(
            narrowed_emit_findings(&format!(r#"["if", ["!=", "@x", null], {rebound}, {fail}]"#)),
            0,
            "the then branch of an inequality test types the new local present"
        );
        assert_eq!(
            narrowed_emit_findings(&format!(r#"["if", ["=", "@x", null], {rebound}, {fail}]"#)),
            1,
            "control: the null branch leaves the new local possibly null"
        );
    }

    fn record_declaration(member: orbital_core_base::ir::OirType) -> String {
        use orbital_core_base::ir::OirField;
        serde_json::to_string(&orbital_core_base::ir::types::DeclaredShape {
            version: Some(1),
            name: None,
            ty: orbital_core_base::ir::OirType::Struct {
                additional: None,
                fields: vec![OirField::new("n".to_string(), member)].into(),
            },
            named: Default::default(),
        })
        .unwrap()
    }

    fn whole_payload_findings(effect: &str) -> usize {
        let ctx = check(
            r#"{ "event": "Parsed", "payloadSchema": [{ "name": "n", "type": "number", "required": true }] }"#,
            effect,
        );
        ctx.result
            .errors
            .iter()
            .filter(|e| e.code == ErrorCode::EmitPayloadFieldTypeMismatch)
            .count()
    }

    #[test]
    fn an_annotated_let_local_of_the_declared_payload_type_is_emitted_whole() {
        use orbital_core_base::ir::OirType;
        let record = serde_json::to_string(&record_declaration(OirType::Number)).unwrap();
        let other = serde_json::to_string(&record_declaration(OirType::String)).unwrap();
        assert_eq!(
            whole_payload_findings(&format!(
                r#"["let", [["out", {{ "n": 1 }}, {record}]], ["emit", "Parsed", "@out"]]"#
            )),
            0,
            "an annotated local of the declared type is admitted"
        );
        assert_eq!(
            whole_payload_findings(&format!(
                r#"["let", [["out", {{ "n": "a" }}, {other}]], ["emit", "Parsed", "@out"]]"#
            )),
            1,
            "control: an annotated local of another record type is refused"
        );
    }

    #[test]
    fn a_nested_let_local_built_from_an_outer_annotated_local_is_emitted_whole() {
        use orbital_core_base::ir::OirType;
        let list = serde_json::to_string(
            &serde_json::to_string(&orbital_core_base::ir::types::DeclaredShape {
                version: Some(1),
                name: None,
                ty: OirType::array(OirType::Number),
                named: Default::default(),
            })
            .unwrap(),
        )
        .unwrap();
        let record = serde_json::to_string(&record_declaration(OirType::Number)).unwrap();
        assert_eq!(
            whole_payload_findings(&format!(
                r#"["let", [["xs", ["list", 1, 2], {list}]],
                    ["let", [["out", {{ "n": ["array/sum", ["array/filter", "@xs", ["fn", "x", [">", "@x", 0]]]] }}, {record}]],
                        ["emit", "Parsed", "@out"]]]"#
            )),
            0
        );
    }

    fn type_var_emit_findings(body: &str) -> Vec<String> {
        let json = format!(
            r#"{{
                "name": "gate-app",
                "orbitals": [{{
                    "name": "GateOrbital",
                    "entity": {{ "name": "GateRequest", "fields": [{{ "name": "id", "type": "string" }}, {{ "name": "content", "type": "string" }}] }},
                    "traits": [{{
                        "name": "GateReview",
                        "linkedEntity": "GateRequest",
                        "typeParams": [{{ "name": "p", "kind": "Entity" }}],
                        "emits": [{{ "event": "Granted", "payloadSchema": [{{ "name": "payload", "type": "$p", "projectedFrom": {{ "type": "p" }} }}] }}],
                        "stateMachine": {{
                            "states": [{{ "name": "idle", "isInitial": true }}],
                            "transitions": [{{
                                "from": "idle", "to": "idle", "event": "APPROVE",
                                "effects": [["let", [["held", ["json/parse", "@entity.content", "p"]]], {body}]]
                            }}]
                        }}
                    }}]
                }}]
            }}"#
        );
        let mut schema: OrbitalSchema = from_json_str(&json).expect("schema parses");
        for orbital in &mut schema.orbitals {
            crate::phases::inline::rewrite::resolve_orbital_type_param_sentinels(orbital).expect("shapes close");
        }
        let mut ctx = ctx_with_seeded_entities(&schema);
        validate_all_emit_payloads(&schema, &mut ctx);
        ctx.result
            .errors
            .iter()
            .filter(|e| {
                matches!(
                    e.code,
                    ErrorCode::EmitPayloadFieldTypeMismatch | ErrorCode::OperatorNullOperand
                )
            })
            .map(|e| e.message.clone())
            .collect()
    }

    #[test]
    fn a_null_test_narrows_a_type_variable_value_into_a_field_of_the_same_variable() {
        let emit = r#"["emit", "Granted", { "payload": "@held" }]"#;
        let fail = r#"["log", "info", "none"]"#;
        assert_eq!(
            type_var_emit_findings(emit).len(),
            1,
            "control: untested, the value may be null"
        );
        assert_eq!(
            type_var_emit_findings(&format!(r#"["if", ["=", "@held", null], {fail}, {emit}]"#)),
            Vec::<String>::new(),
            "else of an equality test"
        );
        assert_eq!(
            type_var_emit_findings(&format!(r#"["if", ["!=", "@held", null], {emit}, {fail}]"#)),
            Vec::<String>::new(),
            "then of an inequality test"
        );
        assert_eq!(
            type_var_emit_findings(&format!(
                r#"["if", ["validate/required", "@held"], {emit}, {fail}]"#
            )),
            Vec::<String>::new(),
            "validate/required"
        );
        assert_eq!(
            type_var_emit_findings(&format!(
                r#"["if", true, ["if", ["!=", "@held", null], {emit}, {fail}], {fail}]"#
            )),
            Vec::<String>::new(),
            "nested if"
        );
        assert_eq!(
            type_var_emit_findings(&format!(r#"["if", ["=", "@held", null], {emit}, {fail}]"#))
                .len(),
            1,
            "control: the null branch is not narrowed"
        );
        assert_eq!(
            type_var_emit_findings(&format!(r#"["if", ["!=", "@held", null], {fail}, {emit}]"#))
                .len(),
            1,
            "control: else of an inequality test"
        );
    }

    fn parsed_time_emit_findings(field: &str, value: &str) -> usize {
        let ctx = check(
            &format!(r#"{{ "event": "Parsed", "payloadSchema": [{{ "name": "n", {field} }}] }}"#),
            &format!(
                r#"["let", [["x", ["time/parse", "@entity.content"]]], ["if", ["=", "@x", null], ["log", "info", "none"], ["emit", "Parsed", {{ "n": {value} }}]]]"#
            ),
        );
        ctx.result
            .errors
            .iter()
            .filter(|e| {
                matches!(
                    e.code,
                    ErrorCode::EmitPayloadFieldTypeMismatch | ErrorCode::OperatorNullOperand
                )
            })
            .count()
    }

    const DATE_OR_DATETIME: &str = r#""type": "union", "values": ["date", "datetime"], "properties": [{ "name": "date", "type": "date" }, { "name": "datetime", "type": "datetime" }]"#;

    #[test]
    fn a_union_field_accepts_a_value_whose_members_are_all_its_members() {
        assert_eq!(
            parsed_time_emit_findings(DATE_OR_DATETIME, r#""@x""#),
            0,
            "date | datetime into date | datetime"
        );
        assert_eq!(
            parsed_time_emit_findings(
                &format!(r#"{DATE_OR_DATETIME}, "nullable": true"#),
                r#""@x""#
            ),
            0,
            "into the optional union"
        );
        assert_eq!(
            parsed_time_emit_findings(r#""type": "number""#, r#""@x""#),
            1,
            "control: a number refuses it"
        );
        assert_eq!(
            parsed_time_emit_findings(r#""type": "datetime""#, r#""@x""#),
            1,
            "control: no implicit date | datetime into datetime"
        );
        assert_eq!(
            parsed_time_emit_findings(r#""type": "instant""#, r#""@x""#),
            1,
            "control: no implicit date | datetime into instant"
        );
    }

    #[test]
    fn as_narrows_a_parsed_time_to_datetime_or_instant() {
        assert_eq!(
            parsed_time_emit_findings(
                r#""type": "datetime", "nullable": true"#,
                r#"["as", "@x", "datetime"]"#
            ),
            0
        );
        assert_eq!(
            parsed_time_emit_findings(
                r#""type": "instant", "nullable": true"#,
                r#"["as", "@x", "instant"]"#
            ),
            0
        );
        assert_eq!(
            parsed_time_emit_findings(
                r#""type": "date", "nullable": true"#,
                r#"["as", "@x", "date"]"#
            ),
            0
        );
        assert!(
            parsed_time_emit_findings(r#""type": "datetime""#, r#"["as", "@x", "datetime"]"#) > 0,
            "control: the narrowing can answer null, so a never-null field refuses it"
        );
        assert!(
            parsed_time_emit_findings(
                r#""type": "number", "nullable": true"#,
                r#"["as", "@x", "instant"]"#
            ) > 0,
            "control: an instant is not a number"
        );
    }

    #[test]
    fn a_null_test_does_not_narrow_a_shadowing_let_in_the_branch() {
        let emit = r#"["emit", "Parsed", { "n": "@x" }]"#;
        let shadowed = format!(r#"["let", [["x", ["str/to-number", "@entity.content"]]], {emit}]"#);
        assert_eq!(
            narrowed_emit_findings(&format!(
                r#"["if", ["!=", "@x", null], {shadowed}, ["log", "info", "none"]]"#
            )),
            1
        );
    }

    const CREATE_FAILING: &str = r#"["persist", "create", "ThreadPost", { "content": "@entity.content" }, { "emit": { "failure": "ThreadPostFailed" } }]"#;

    /// A persist failure carries `{ error, code }` (EXEC-STEP-8): an event declaring a field the kernel never
    /// emits (the JS-only `entityType`) is reported, so a `?field` read cannot be undefined at runtime.
    #[test]
    fn persist_failure_declaring_a_field_it_never_emits_warns() {
        let ctx = check(
            r#"{ "event": "ThreadPostFailed", "payloadSchema": [{ "name": "error", "type": "string" }, { "name": "entityType", "type": "string" }] }"#,
            CREATE_FAILING,
        );
        assert!(has_wrapped(&ctx, "ThreadPostFailed"));
    }

    /// NEGATIVE CONTROL — `error` and `code` are what a persist failure emits.
    #[test]
    fn persist_failure_declaring_error_and_code_does_not_warn() {
        let ctx = check(
            r#"{ "event": "ThreadPostFailed", "payloadSchema": [{ "name": "error", "type": "string" }, { "name": "code", "type": "string" }] }"#,
            CREATE_FAILING,
        );
        assert!(!has_wrapped(&ctx, "ThreadPostFailed"));
    }

    const VIEWER_EMIT: &str = r#"{ "event": "OUT", "payloadSchema": [{ "name": "viewer", "type": "Viewer", "required": true }] }"#;

    fn viewer_literal_mismatch(literal: &str) -> bool {
        let effect = format!(r#"["emit", "OUT", {{ "viewer": {literal} }}]"#);
        check(VIEWER_EMIT, &effect)
            .result
            .errors
            .iter()
            .any(|e| e.code == ErrorCode::EmitPayloadFieldTypeMismatch)
    }

    /// A record literal fills a program type when it carries the type's required members.
    #[test]
    fn a_record_literal_with_the_required_members_fills_a_program_type_slot() {
        assert!(!viewer_literal_mismatch(r#"{ "id": "a", "claims": [] }"#));
        assert!(!viewer_literal_mismatch(
            r#"{ "id": "anonymous", "role": "anonymous", "permissions": [], "claims": [] }"#
        ));
    }

    /// NEGATIVE CONTROL: a missing required member or a member of the wrong type is still refused.
    #[test]
    fn a_record_literal_missing_a_required_member_or_mistyped_is_refused_in_a_program_type_slot() {
        assert!(viewer_literal_mismatch(r#"{ "claims": [] }"#));
        assert!(viewer_literal_mismatch(r#"{ "id": 5, "claims": [] }"#));
    }

    const GOOD_VIEWER: &str = r#"{ "id": "a", "claims": [] }"#;
    const BAD_VIEWER: &str = r#"{ "claims": [] }"#;

    /// The paths of the viewer-slot mismatches `effect` raises.
    fn viewer_mismatch_paths(effect: &str) -> Vec<String> {
        check(VIEWER_EMIT, effect)
            .result
            .errors
            .iter()
            .filter(|e| {
                e.code == ErrorCode::EmitPayloadFieldTypeMismatch
                    || e.code == ErrorCode::EmitPayloadMissingRequired
            })
            .map(|e| e.path.clone())
            .collect()
    }

    fn emit_viewer(literal: &str) -> String {
        format!(r#"["emit", "OUT", {{ "viewer": {literal} }}]"#)
    }

    #[test]
    fn an_emit_in_a_let_body_is_checked_like_a_top_level_one() {
        let paths = viewer_mismatch_paths(&format!(
            r#"["let", [["k", "x"]], {}]"#,
            emit_viewer(BAD_VIEWER)
        ));
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(paths[0].ends_with(".effects[0].body[0]"), "{paths:?}");
    }

    #[test]
    fn a_well_formed_emit_in_a_let_body_stays_clean() {
        let good = r#"{ "id": "@k", "claims": [] }"#;
        assert!(
            viewer_mismatch_paths(&format!(r#"["let", [["k", "x"]], {}]"#, emit_viewer(good)))
                .is_empty()
        );
        assert!(viewer_mismatch_paths(&format!(
            r#"["let", [["k", "x"]], {}]"#,
            emit_viewer(GOOD_VIEWER)
        ))
        .is_empty());
    }

    #[test]
    fn an_emit_in_a_nested_let_is_checked() {
        let nested = format!(
            r#"["let", [["a", "x"]], ["let", [["b", "@a"]], {}]]"#,
            emit_viewer(BAD_VIEWER)
        );
        let paths = viewer_mismatch_paths(&nested);
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(
            paths[0].ends_with(".effects[0].body[0].body[0]"),
            "{paths:?}"
        );
        let clean = format!(
            r#"["let", [["a", "x"]], ["let", [["b", "@a"]], {}]]"#,
            emit_viewer(GOOD_VIEWER)
        );
        assert!(viewer_mismatch_paths(&clean).is_empty());
    }

    #[test]
    fn an_emit_in_an_if_branch_is_checked() {
        let then_arm = format!(
            r#"["if", true, {}, ["log", "info", "no"]]"#,
            emit_viewer(BAD_VIEWER)
        );
        let paths = viewer_mismatch_paths(&then_arm);
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(paths[0].ends_with(".effects[0].then"), "{paths:?}");
        let else_arm = format!(
            r#"["if", true, ["log", "info", "yes"], {}]"#,
            emit_viewer(BAD_VIEWER)
        );
        let paths = viewer_mismatch_paths(&else_arm);
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(paths[0].ends_with(".effects[0].else"), "{paths:?}");
        let clean = format!(r#"["if", true, {}]"#, emit_viewer(GOOD_VIEWER));
        assert!(viewer_mismatch_paths(&clean).is_empty());
    }

    #[test]
    fn an_emit_in_a_do_block_and_a_when_body_is_checked() {
        let in_do = format!(
            r#"["do", ["log", "info", "a"], {}]"#,
            emit_viewer(BAD_VIEWER)
        );
        let paths = viewer_mismatch_paths(&in_do);
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(paths[0].ends_with(".effects[0].do[1]"), "{paths:?}");
        let in_when = format!(r#"["when", true, {}]"#, emit_viewer(BAD_VIEWER));
        let paths = viewer_mismatch_paths(&in_when);
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(paths[0].ends_with(".effects[0].then[0]"), "{paths:?}");
        let clean = format!(r#"["do", {}]"#, emit_viewer(GOOD_VIEWER));
        assert!(viewer_mismatch_paths(&clean).is_empty());
    }

    #[test]
    fn an_emit_in_a_let_inside_an_if_inside_a_do_is_checked_once() {
        let deep = format!(
            r#"["do", ["if", true, ["let", [["k", "x"]], {}]]]"#,
            emit_viewer(BAD_VIEWER)
        );
        let paths = viewer_mismatch_paths(&deep);
        assert_eq!(paths.len(), 1, "{paths:?}");
        assert!(
            paths[0].ends_with(".effects[0].do[0].then.body[0]"),
            "{paths:?}"
        );
    }

    const EXEC_EMIT: &str =
        r#"{ "event": "EXEC", "payloadSchema": [{ "name": "argv", "type": "[string]" }] }"#;

    fn list_slot_mismatch(argv: &str) -> bool {
        let effect = format!(r#"["emit", "EXEC", {{ "argv": {argv} }}]"#);
        check(EXEC_EMIT, &effect)
            .result
            .errors
            .iter()
            .any(|e| e.code == ErrorCode::EmitPayloadFieldTypeMismatch)
    }

    /// A list literal's element type comes from its items: strings, and an `@`-reference whose type is known, fill
    /// a `[string]` slot without wrapping the list in `array/concat`.
    #[test]
    fn a_list_literal_of_matching_items_fills_a_typed_list_slot() {
        assert!(!list_slot_mismatch(r#"["stop", "x"]"#));
        assert!(!list_slot_mismatch(r#"["stop", "@entity.content"]"#));
        assert!(!list_slot_mismatch("[]"));
    }

    /// NEGATIVE CONTROL — an item of the wrong type is still refused, literal or `@`-referenced.
    #[test]
    fn a_list_literal_with_an_item_of_the_wrong_type_is_refused_in_a_typed_list_slot() {
        assert!(list_slot_mismatch(r#"["stop", 5]"#));
        assert!(list_slot_mismatch(r#"[true]"#));
    }

    #[test]
    fn a_narrowed_let_local_in_a_list_literal_fills_a_typed_list_slot() {
        let found = |body: &str| {
            check(
                r#"{ "event": "GPU_STEP", "payloadSchema": [{ "name": "params", "type": "[number]", "required": true }] }"#,
                &format!(r#"["let", [["p0", ["str/to-number", "@entity.content"]]], {body}]"#),
            )
            .result
            .errors
            .iter()
            .any(|e| e.code == ErrorCode::EmitPayloadFieldTypeMismatch)
        };
        let emit = r#"["emit", "GPU_STEP", { "params": ["@p0"] }]"#;
        let fail = r#"["log", "info", "none"]"#;
        assert!(found(emit), "control: untested, the local may be null");
        assert!(!found(&format!(r#"["if", ["=", "@p0", null], {fail}, {emit}]"#)));
    }

    fn list_alias_mismatch(shape: &str, fallback: &str) -> bool {
        let json = persist_trait_json(
            r#"{ "event": "LISTED", "payloadSchema": [{ "name": "items", "type": "[object]" }] }"#,
            &format!(r#"["emit", "LISTED", {{ "items": ["default", ["json/parse", "[]", "{shape}"], {fallback}] }}]"#),
        )
        .replacen(
            r#""name": "ThreadOrbital","#,
            r#""name": "ThreadOrbital", "types": { "Point": [{ "name": "x", "type": "number" }], "Points": [{ "name": "", "type": "[Point]" }] },"#,
            1,
        );
        let schema: OrbitalSchema = from_json_str(&json).expect("schema parses");
        let mut ctx = ctx_with_seeded_entities(&schema);
        validate_all_emit_payloads(&schema, &mut ctx);
        ctx.result
            .errors
            .iter()
            .any(|e| e.code == ErrorCode::EmitPayloadFieldTypeMismatch)
    }

    /// `json/parse` over a list alias is the list the alias names (null on a misfit), so with a fallback it fills a list slot.
    #[test]
    fn json_parse_over_a_list_alias_fills_a_list_slot() {
        assert!(!list_alias_mismatch("Points", "[]"));
    }

    /// NEGATIVE CONTROL — a struct alias is a record, not a list.
    #[test]
    fn json_parse_over_a_struct_alias_does_not_fill_a_list_slot() {
        assert!(list_alias_mismatch("Point", "{}"));
    }

    const EMBED_TYPES: &str = r#""types": {
        "EmbedDatum": [{ "name": "index", "type": "number" }, { "name": "embedding", "type": "[number]" }],
        "EmbedReply": [{ "name": "data", "type": "[EmbedDatum]" }]
    },"#;

    fn embeddings_mismatch(value: &str) -> bool {
        let json = persist_trait_json(
            r#"{ "event": "EMBEDDED", "payloadSchema": [{ "name": "embeddings", "type": "[[number]]" }] }"#,
            &format!(r#"["emit", "EMBEDDED", {{ "embeddings": {value} }}]"#),
        )
        .replacen(r#""name": "ThreadOrbital","#, &format!(r#""name": "ThreadOrbital", {EMBED_TYPES}"#), 1);
        let schema: OrbitalSchema = from_json_str(&json).expect("schema parses");
        let mut ctx = ctx_with_seeded_entities(&schema);
        validate_all_emit_payloads(&schema, &mut ctx);
        ctx.result
            .errors
            .iter()
            .any(|e| e.code == ErrorCode::EmitPayloadFieldTypeMismatch)
    }

    fn embeddings_expr(inner: &str) -> String {
        format!(
            r#"["let", [["data", ["object/get", ["json/parse", "@payload.body", "EmbedReply"], "data", []]]],
                ["let", [["n", ["array/len", "@data"]]],
                  ["array/map", ["array/sort", ["array/map", "@data", ["fn", "x", ["+", ["*", ["object/get", "@x", "index", 0], "@n"], "@index"]]]],
                    ["fn", "k", {inner}]]]]"#
        )
    }

    /// The element type survives `array/map` over `array/sort`, `array/nth` and `object/get` with a default.
    #[test]
    fn a_mapped_list_of_embeddings_keeps_its_element_type() {
        let embedding =
            r#"["object/get", ["array/nth", "@data", ["math/mod", "@k", "@n"]], "embedding", []]"#;
        assert!(!embeddings_mismatch(&embeddings_expr(embedding)));
    }

    /// NEGATIVE CONTROL: a genuinely wrong element type is still refused.
    #[test]
    fn a_mapped_list_of_numbers_is_not_a_list_of_embeddings() {
        let index =
            r#"["object/get", ["array/nth", "@data", ["math/mod", "@k", "@n"]], "index", 0]"#;
        assert!(embeddings_mismatch(&embeddings_expr(index)));
    }

    /// `trait LookupRun (e : Type = string)`: LOOKUP delivers `accepted : [e]`, OUT emits `entries : [e]`. The program
    /// is inlined the way `orb validate` does (type parameters substituted, the call site's `typeArgs` applied) before the
    /// emit-payload check reads it.
    fn generic_emit_mismatch(type_args: &str, value: &str) -> bool {
        let json = format!(
            r#"{{
                "name": "generic-app",
                "orbitals": [{{
                    "name": "LookupOrbital",
                    "entity": {{ "name": "KeyLookup", "fields": [{{ "name": "id", "type": "string" }}] }},
                    "traits": [{{
                        "name": "LookupRun",
                        "linkedEntity": "KeyLookup",
                        "typeParams": [{{ "name": "e", "kind": "Type", "default": "string" }}],
                        "typeArgs": {type_args},
                        "emits": [{{ "event": "OUT", "payloadSchema": [{{
                            "name": "entries", "type": "[$e]", "required": true,
                            "items": {{ "name": "", "type": "$e" }}
                        }}] }}],
                        "stateMachine": {{
                            "states": [{{ "name": "idle", "isInitial": true }}],
                            "events": [{{ "key": "LOOKUP", "payloadSchema": [{{
                                "name": "accepted", "type": "[$e]", "required": true,
                                "items": {{ "name": "", "type": "$e" }}
                            }}] }}],
                            "transitions": [{{
                                "from": "idle", "to": "idle", "event": "LOOKUP",
                                "effects": [["emit", "OUT", {{ "entries": {value} }}]]
                            }}]
                        }}
                    }}]
                }}]
            }}"#
        );
        let mut schema: OrbitalSchema = from_json_str(&json).expect("schema parses");
        for orbital in &mut schema.orbitals {
            crate::phases::inline::rewrite::resolve_orbital_type_param_sentinels(orbital).expect("shapes close");
        }
        let mut ctx = ctx_with_seeded_entities(&schema);
        validate_all_emit_payloads(&schema, &mut ctx);
        ctx.result
            .errors
            .iter()
            .any(|e| e.code == ErrorCode::EmitPayloadFieldTypeMismatch)
    }

    const ECHO_ACCEPTED: &str = r#"["array/reverse", "@payload.accepted"]"#;
    const NUMBERS: &str = r#"["array/map", "@payload.accepted", ["fn", "x", 1]]"#;
    const STRINGS: &str =
        r#"["array/map", "@payload.accepted", ["fn", "x", ["str/concat", "a", "b"]]]"#;

    /// A generic trait that emits the list it was handed validates clean when the parameter falls back to its default.
    #[test]
    fn a_generic_trait_emitting_its_own_type_parameter_list_validates_with_the_default() {
        assert!(!generic_emit_mismatch("{}", ECHO_ACCEPTED));
    }

    /// EDGE: the same emit validates when the call site binds the parameter to something other than the default.
    #[test]
    fn a_generic_trait_emitting_its_own_type_parameter_list_validates_when_bound_differently_from_its_default(
    ) {
        assert!(!generic_emit_mismatch(
            r#"{ "e": "number" }"#,
            ECHO_ACCEPTED
        ));
    }

    /// CONTROL: a list of numbers into `[e]` still errors when `e` resolves to `string`, by default or by binding.
    #[test]
    fn numbers_emitted_into_a_type_parameter_list_bound_to_string_are_refused() {
        assert!(generic_emit_mismatch("{}", NUMBERS));
        assert!(generic_emit_mismatch(r#"{ "e": "string" }"#, NUMBERS));
    }

    /// CONTROL: the check follows the binding, not the default: strings are refused once `e` is bound to `number`.
    #[test]
    fn strings_emitted_into_a_type_parameter_list_bound_to_number_are_refused() {
        assert!(generic_emit_mismatch(r#"{ "e": "number" }"#, STRINGS));
        assert!(!generic_emit_mismatch(r#"{ "e": "number" }"#, NUMBERS));
    }

    /// A buffer entity holding a list of `DataPoint` (`intrinsic` for embedded rows, plain for the ids of related rows),
    /// emitted as the event's `[DataPoint]` rows; the field the emit declares is the one a config-entity knob resolves
    /// to once inlined (`object` rows stamped with the entity).
    fn buffer_emit_mismatch(intrinsic: bool) -> bool {
        let json = format!(
            r#"{{
                "name": "collector-app",
                "orbitals": [{{
                    "name": "CollectorOrbital",
                    "entity": {{ "name": "DataBuffer", "fields": [{{
                        "name": "buffer", "type": "relation", "intrinsic": {intrinsic},
                        "relation": {{ "cardinality": "many", "entity": "DataPoint" }}
                    }}] }},
                    "auxiliaryEntities": [{{ "name": "DataPoint", "fields": [{{ "name": "id", "type": "string" }}] }}],
                    "traits": [{{
                        "name": "DataCollectorRun",
                        "linkedEntity": "DataBuffer",
                        "emits": [{{ "event": "READY", "payloadSchema": [{{
                            "name": "buffer", "type": "[object]", "required": true, "entity": "DataPoint",
                            "properties": [{{ "name": "id", "type": "string" }}]
                        }}] }}],
                        "stateMachine": {{
                            "states": [{{ "name": "idle", "isInitial": true }}],
                            "transitions": [{{
                                "from": "idle", "to": "idle", "event": "COLLECT",
                                "effects": [["emit", "READY", {{ "buffer": ["array/reverse", "@entity.buffer"] }}]]
                            }}]
                        }}
                    }}]
                }}]
            }}"#
        );
        let schema: OrbitalSchema = from_json_str(&json).expect("schema parses");
        let mut ctx = ctx_with_seeded_entities(&schema);
        for orbital in &schema.orbitals {
            for entity in orbital
                .auxiliary_entities
                .iter()
                .flatten()
                .filter_map(|e| e.as_inline())
            {
                ctx.entity_definitions
                    .insert(entity.name.clone(), entity.clone());
            }
        }
        validate_all_emit_payloads(&schema, &mut ctx);
        ctx.result
            .errors
            .iter()
            .any(|e| e.code == ErrorCode::EmitPayloadFieldTypeMismatch)
    }

    /// Rows held as embedded rows fill a `[DataPoint]` row slot.
    #[test]
    fn an_embedded_row_list_fills_a_list_of_entity_rows_slot() {
        assert!(!buffer_emit_mismatch(true));
    }

    /// CONTROL: a list of related-row ids (the owner ruling of 2026-10-25: a relation reads as the row's id) is not a
    /// list of rows; this is what std-data-collector's `buffer` was declared as.
    #[test]
    fn a_relation_id_list_does_not_fill_a_list_of_entity_rows_slot() {
        assert!(buffer_emit_mismatch(false));
    }

    const FETCH_FAILING: &str = r#"["fetch", "ThreadPost", { "emit": { "success": "ThreadPostsLoaded", "failure": "ThreadPostsFailed" } }]"#;

    /// A fetch failure fires its event with `{ error }` (`fetch_completion_emit`): a declared `message` is
    /// never delivered, so every `?message` read is undefined.
    #[test]
    fn fetch_failure_declaring_a_field_warns() {
        let ctx = check(
            r#"{ "event": "ThreadPostsFailed", "payloadSchema": [{ "name": "message", "type": "string" }] }"#,
            FETCH_FAILING,
        );
        assert!(has_wrapped(&ctx, "ThreadPostsFailed"));
    }

    /// NEGATIVE CONTROL — `error` is what the kernel sends.
    #[test]
    fn fetch_failure_declaring_error_does_not_warn() {
        let ctx = check(
            r#"{ "event": "ThreadPostsFailed", "payloadSchema": [{ "name": "error", "type": "string" }] }"#,
            FETCH_FAILING,
        );
        assert!(!has_wrapped(&ctx, "ThreadPostsFailed"));
    }

    const FETCH_ROUTES: &str =
        r#""emit": { "success": "ThreadPostsLoaded", "failure": "ThreadPostsFailed" }"#;
    const KEYED_FETCH_LOADED: &str = r#"{ "event": "ThreadPostsLoaded", "payloadSchema": [{ "name": "data", "type": "array" }, { "name": "key", "type": "string" }] }"#;
    const KEYED_FETCH_FAILED: &str = r#"{ "event": "ThreadPostsFailed", "payloadSchema": [{ "name": "error", "type": "string" }, { "name": "key", "type": "string" }] }"#;

    /// A keyed `fetch` echoes its `key` in both completions (EXEC-FETCH-3), so an event declaring it validates.
    #[test]
    fn a_keyed_fetch_declaring_its_key_on_success_and_failure_does_not_warn() {
        let keyed =
            format!(r#"["fetch", "ThreadPost", {{ "key": "@entity.id", {FETCH_ROUTES} }}]"#);
        assert!(!has_wrapped(
            &check(KEYED_FETCH_LOADED, &keyed),
            "ThreadPostsLoaded"
        ));
        assert!(!has_wrapped(
            &check(KEYED_FETCH_FAILED, &keyed),
            "ThreadPostsFailed"
        ));
    }

    /// CONTROL — an unkeyed fetch (no `key`, or a null one) delivers no `key`, so a declared one warns.
    #[test]
    fn an_unkeyed_fetch_declaring_a_key_warns() {
        for options in [
            FETCH_ROUTES.to_string(),
            format!(r#""key": null, {FETCH_ROUTES}"#),
        ] {
            let unkeyed = format!(r#"["fetch", "ThreadPost", {{ {options} }}]"#);
            assert!(
                has_wrapped(&check(KEYED_FETCH_LOADED, &unkeyed), "ThreadPostsLoaded"),
                "{options}"
            );
            assert!(
                has_wrapped(&check(KEYED_FETCH_FAILED, &unkeyed), "ThreadPostsFailed"),
                "{options}"
            );
        }
    }

    const KEYED_FAILED: &str = r#"{ "event": "HOOK_FAILED", "payloadSchema": [{ "name": "error", "type": "string" }, { "name": "errors", "type": "array" }, { "name": "key", "type": "string" }] }"#;

    /// A keyed `program/dispatch` echoes its `key` on failure (R-b1), whatever its arity: the two-argument inbound
    /// form and the four-argument address form both carry the key in their emit options.
    #[test]
    fn a_keyed_program_dispatch_failure_declaring_its_key_does_not_warn() {
        for effect in [
            r#"["program/dispatch", { "inbound": "hook", "body": "", "headers": {} }, { "key": "@entity.id", "emit": { "failure": "HOOK_FAILED" } }]"#,
            r#"["program/dispatch", "O.T.E", {}, { "wire": true, "orbital": "O", "event": "E" }, { "key": "k", "emit": { "failure": "HOOK_FAILED" } }]"#,
        ] {
            assert!(
                !has_wrapped(&check(KEYED_FAILED, effect), "HOOK_FAILED"),
                "{effect}"
            );
        }
    }

    /// CONTROL — an unkeyed call echoes no key, so a declared `key` is never delivered; a `key` inside the ask
    /// itself is the ask's data, not the call's key.
    #[test]
    fn an_unkeyed_program_dispatch_failure_declaring_a_key_warns() {
        for effect in [
            r#"["program/dispatch", { "inbound": "hook", "body": "", "headers": {} }, { "emit": { "failure": "HOOK_FAILED" } }]"#,
            r#"["program/dispatch", "O.T.E", { "key": "data" }, { "emit": { "failure": "HOOK_FAILED" } }]"#,
            r#"["program/dispatch", "O.T.E", {}, { "emit": { "failure": "HOOK_FAILED" }, "key": null }]"#,
        ] {
            assert!(
                has_wrapped(&check(KEYED_FAILED, effect), "HOOK_FAILED"),
                "{effect}"
            );
        }
    }

    fn issues_declared(members: &str) -> String {
        format!(
            r#"{{ "event": "DISPATCH_FAILED", "payloadSchema": [{{ "name": "error", "type": "string" }}, {{ "name": "errors", "type": "[Issue]", "properties": [{members}] }}] }}"#
        )
    }

    const DISPATCH_FAILING: &str =
        r#"["program/dispatch", "O.T.E", {}, { "emit": { "failure": "DISPATCH_FAILED" } }]"#;

    #[test]
    fn a_program_dispatch_failure_issue_declaring_a_required_code_is_refused() {
        let ctx = check(&issues_declared(r#"{ "name": "code", "type": "string", "required": true }"#), DISPATCH_FAILING);
        let found = nested_findings(&ctx);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("errors[].code"), "{found:?}");
    }

    #[test]
    fn a_program_dispatch_failure_issue_declaring_an_optional_code_and_a_message_is_clean() {
        let ctx = check(
            &issues_declared(r#"{ "name": "message", "type": "string" }, { "name": "code", "type": "string" }"#),
            DISPATCH_FAILING,
        );
        assert_eq!(nested_findings(&ctx), Vec::<String>::new());
    }

    #[test]
    fn a_program_dispatch_failure_issue_declaring_a_field_no_issue_carries_is_refused() {
        let ctx = check(&issues_declared(r#"{ "name": "detail", "type": "string" }"#), DISPATCH_FAILING);
        let found = nested_findings(&ctx);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("errors[].detail"), "{found:?}");
    }

    #[test]
    fn a_substrate_op_failure_declaring_a_field_it_never_carries_is_refused() {
        let clock = r#"["audio/clock", { "emit": { "failure": "CLOCK_FAILED" } }]"#;
        let declared = |field: &str| {
            format!(r#"{{ "event": "CLOCK_FAILED", "payloadSchema": [{{ "name": "{field}", "type": "string" }}] }}"#)
        };
        assert!(has_wrapped(&check(&declared("status"), clock), "CLOCK_FAILED"));
        assert!(!has_wrapped(&check(&declared("error"), clock), "CLOCK_FAILED"), "control: the message is carried");
    }

    /// NEGATIVE CONTROL — the FIXED shape. A bare `type X = Event ThreadPost`
    /// lowers to the entity's own fields flat at the payload root, which is
    /// exactly what persist emits. Nothing to report.
    #[test]
    fn persist_create_bare_entity_does_not_warn() {
        let ctx = check(
            r#"{ "event": "ThreadPostCreated", "payloadSchema": [{ "name": "id", "type": "string" }, { "name": "content", "type": "string" }] }"#,
            CREATE,
        );
        assert!(
            !has_wrapped(&ctx, "ThreadPostCreated"),
            "a bare flattened-entity payload matches what persist emits"
        );
    }

    /// NEGATIVE CONTROL — **omission is legal**. The rule is width subtyping
    /// (`declared ⊆ produced`): declaring only the fields you actually read is
    /// fine. Equality would reject this, and with it the ~1,400 corpus fetch
    /// sites that legitimately omit `totalCount`.
    #[test]
    fn declaring_a_subset_of_the_produced_fields_is_legal() {
        let ctx = check(
            r#"{ "event": "ThreadPostCreated", "payloadSchema": [{ "name": "id", "type": "string" }] }"#,
            CREATE,
        );
        assert!(
            !has_wrapped(&ctx, "ThreadPostCreated"),
            "declaring fewer fields than are emitted must be allowed"
        );
    }

    /// POSITIVE CONTROL for the case the OLD narrow check was blind to — an
    /// event declaring a field the operator simply never emits. No wrapper
    /// involved, no entity-name coincidence; `summary` is just not part of a
    /// persisted ThreadPost, so `?summary` reads undefined. The predecessor
    /// check could not see this at all: it only pattern-matched a wrapper whose
    /// type named the persisted entity.
    #[test]
    fn declaring_a_field_the_operator_never_emits_warns() {
        let ctx = check(
            r#"{ "event": "ThreadPostCreated", "payloadSchema": [{ "name": "summary", "type": "object", "properties": [{ "name": "id", "type": "string" }, { "name": "unrelatedField", "type": "string" }] }] }"#,
            CREATE,
        );
        assert!(
            has_wrapped(&ctx, "ThreadPostCreated"),
            "a declared field that is never emitted must warn regardless of its shape"
        );
    }

    fn persist_status_findings(declared: &str) -> Vec<String> {
        let json = persist_trait_json(
            &format!(
                r#"{{ "event": "ThreadPostCreated", "payloadSchema": [{{ "name": "status", "type": {declared} }}] }}"#
            ),
            CREATE,
        )
        .replace(
            r#"{ "name": "content", "type": "string" }"#,
            r#"{ "name": "content", "type": "string" }, { "name": "status", "type": "string", "values": ["pending", "approved", "denied"] }"#,
        );
        let schema: OrbitalSchema = from_json_str(&json).expect("schema parses");
        let mut ctx = ctx_with_seeded_entities(&schema);
        validate_all_emit_payloads(&schema, &mut ctx);
        ctx.result
            .errors
            .iter()
            .filter(|e| e.code == ErrorCode::EmitPayloadNotProduced)
            .map(|e| e.message.clone())
            .collect()
    }

    const TAB_APPLY: &str = r#"["browser/tab-apply", { "tab": 1, "elementId": "e", "treatment": "hide" }, { "emit": { "success": "Applied" } }]"#;

    fn tab_apply_findings(values: &str) -> Vec<String> {
        let emit = format!(
            r#"{{ "event": "Applied", "payloadSchema": [{{ "name": "treatment", "type": "string", "values": {values} }}] }}"#
        );
        nested_findings(&check(&emit, TAB_APPLY))
    }

    #[test]
    fn an_operator_field_the_table_declares_as_a_literal_union_fills_an_event_field_declared_as_that_union() {
        let findings = tab_apply_findings(r#"["hide", "blur", "highlight", "label", "restore"]"#);
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn an_operator_field_the_table_declares_as_a_literal_union_is_refused_in_an_event_field_declared_as_another_union() {
        let findings = tab_apply_findings(r#"["hide", "show"]"#);
        assert_eq!(findings.len(), 1, "control: {findings:?}");
    }

    #[test]
    fn a_persist_success_event_that_declares_the_entitys_enum_field_as_that_enum_is_accepted() {
        let findings = persist_status_findings(
            r#""string", "values": ["pending", "approved", "denied"]"#,
        );
        assert!(findings.is_empty(), "the row's declared enum is what persist produces: {findings:?}");
    }

    #[test]
    fn a_persist_success_event_that_declares_a_different_enum_for_the_field_is_refused() {
        let findings = persist_status_findings(r#""string", "values": ["open", "closed"]"#);
        assert_eq!(findings.len(), 1, "control: another enum is not the row's enum: {findings:?}");
    }

    const CREDENTIAL_LIST: &str =
        r#"["credential-list", {}, { "emit": { "success": "CredListed" } }]"#;

    fn nested_findings(ctx: &ValidationContext) -> Vec<String> {
        ctx.result
            .errors
            .iter()
            .filter(|e| e.code == ErrorCode::EmitPayloadNotProduced)
            .map(|e| e.message.clone())
            .collect()
    }

    fn item(name: &str, nested: Vec<PayloadField>, open: bool) -> PayloadField {
        let mut list = produced_shape::scalar_field(name, "array");
        list.properties = Some(nested.into());
        if open {
            list.additional_properties = Some(orbital_core_base::value::Shared::new(produced_shape::scalar_field("", "any")));
        }
        list
    }

    fn declared_items(names: &[&str]) -> Vec<PayloadField> {
        let mut list = produced_shape::scalar_field("entries", "[object]");
        list.properties = Some(
            names
                .iter()
                .map(|n| produced_shape::scalar_field(n, "string"))
                .collect(),
        );
        vec![list]
    }

    fn nested_check(declared: &[&str], open: bool) -> Vec<String> {
        let produced = vec![item(
            "entries",
            vec![
                produced_shape::scalar_field("service", "string"),
                produced_shape::scalar_field("name", "string"),
            ],
            open,
        )];
        let [declared] = <[PayloadField; 1]>::try_from(declared_items(declared)).expect("one declared list");
        let [produced] = <[PayloadField; 1]>::try_from(produced).expect("one produced list");
        produced_findings(produced, declared)
    }

    #[test]
    fn a_list_item_field_a_closed_item_never_emits_is_refused_by_nested_path() {
        let found = nested_check(&["service", "envVar"], false);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("'entries[].envVar'"), "{found:?}");
    }

    #[test]
    fn a_list_item_field_the_operator_emits_is_clean() {
        assert_eq!(
            nested_check(&["service", "name"], false),
            Vec::<String>::new()
        );
    }

    #[test]
    fn an_undeclared_field_read_under_an_open_item_is_clean() {
        assert_eq!(
            nested_check(&["service", "envVar"], true),
            Vec::<String>::new()
        );
    }

    #[test]
    fn an_open_item_of_the_operator_table_admits_an_undeclared_field() {
        let emit = r#"{ "event": "CredListed", "payloadSchema": [{ "name": "declared", "type": "[object]", "properties": [{ "name": "group", "type": "string" }, { "name": "extra", "type": "string" }] }] }"#;
        assert_eq!(
            nested_findings(&check(emit, CREDENTIAL_LIST)),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_top_level_field_the_operator_never_emits_still_names_the_bare_field() {
        let emit =
            r#"{ "event": "CredListed", "payloadSchema": [{ "name": "nope", "type": "string" }] }"#;
        let found = nested_findings(&check(emit, CREDENTIAL_LIST));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("'nope'") && !found[0].contains("[]"),
            "{found:?}"
        );
    }

    const TICK: &str =
        r#"["program/tick", "@entity.program", { "emit": { "success": "Ticked" } }]"#;
    const TICK_KEYED: &str =
        r#"["program/tick", "@entity.program", { "key": "k", "emit": { "success": "Ticked" } }]"#;
    const CATALOG: &str = r#"["behavior/catalog", { "emit": { "success": "Ticked" } }]"#;

    fn ticked(result_type: &str, items: &[(&str, &str)]) -> String {
        let members: Vec<String> = items
            .iter()
            .map(|(n, t)| format!(r#"{{ "name": "{n}", "type": "{t}" }}"#))
            .collect();
        format!(
            r#"{{ "event": "Ticked", "payloadSchema": [{{ "name": "value", "type": "object", "properties": [{{ "name": "ran", "type": "{result_type}", "properties": [{}] }}] }}] }}"#,
            members.join(", ")
        )
    }

    #[test]
    fn a_program_op_result_item_field_the_return_type_lacks_is_refused() {
        let emit = ticked(
            "[WalkTick]",
            &[
                ("trait", "string"),
                ("tick", "string"),
                ("guarded", "boolean"),
            ],
        );
        let found = nested_findings(&check(&emit, TICK));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("'value.ran[].guarded'"), "{found:?}");
    }

    #[test]
    fn a_program_op_result_declared_exactly_as_the_return_type_is_clean() {
        let emit = ticked("[WalkTick]", &[("trait", "string"), ("tick", "string")]);
        assert_eq!(nested_findings(&check(&emit, TICK)), Vec::<String>::new());
    }

    #[test]
    fn a_program_op_result_declared_narrower_than_the_return_type_is_clean() {
        let emit = ticked("[WalkTick]", &[("tick", "string")]);
        assert_eq!(nested_findings(&check(&emit, TICK)), Vec::<String>::new());
    }

    #[test]
    fn a_program_op_payload_field_beside_result_that_it_never_carries_is_refused() {
        let emit =
            r#"{ "event": "Ticked", "payloadSchema": [{ "name": "rows", "type": "string" }] }"#;
        let found = nested_findings(&check(emit, TICK));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("'rows'"), "{found:?}");
    }

    #[test]
    fn a_program_op_key_is_carried_only_when_the_call_names_one() {
        let emit =
            r#"{ "event": "Ticked", "payloadSchema": [{ "name": "key", "type": "string" }] }"#;
        assert_eq!(
            nested_findings(&check(emit, TICK_KEYED)),
            Vec::<String>::new()
        );
        assert_eq!(nested_findings(&check(emit, TICK)).len(), 1);
    }

    #[test]
    fn no_program_op_answers_text_beside_its_value() {
        let dispatch =
            r#"["program/dispatch", "Api.Hook.CALLED", {}, { "emit": { "success": "Ticked" } }]"#;
        let emit =
            r#"{ "event": "Ticked", "payloadSchema": [{ "name": "text", "type": "string" }] }"#;
        assert_eq!(nested_findings(&check(emit, dispatch)).len(), 1);
        assert_eq!(nested_findings(&check(emit, TICK)).len(), 1);
    }

    #[test]
    fn a_program_op_whose_return_type_names_an_unspelled_type_is_not_judged() {
        let schema = r#"{ "event": "Ticked", "payloadSchema": [{ "name": "value", "type": "[Anything]", "properties": [{ "name": "whatever", "type": "string" }] }] }"#;
        assert_eq!(
            nested_findings(&check(schema, CATALOG)),
            Vec::<String>::new()
        );
    }

    /// POSITIVE CONTROL — a wrapper naming a DIFFERENT entity is still a
    /// wrapper: `row` is not a field of a persisted ThreadPost either way.
    /// Under the old check this passed silently, because it required the
    /// wrapper's type to equal the persisted entity's name.
    #[test]
    fn wrapper_naming_a_different_entity_still_warns() {
        let ctx = check(
            r#"{ "event": "ThreadPostCreated", "payloadSchema": [{ "name": "row", "type": "SomeOtherEntity" }] }"#,
            CREATE,
        );
        assert!(
            has_wrapped(&ctx, "ThreadPostCreated"),
            "the field name is what matters — `row` is not emitted whatever it is typed as"
        );
    }

    /// NEGATIVE CONTROL — `persist delete` emits `{ id, deleted }`, a genuinely
    /// different (and correctly declared) shape. An event declaring `id` is
    /// consistent with it, so the check must stay silent: the rule is driven by
    /// each operation's real contract, not by a blanket "persist means flat row".
    #[test]
    fn persist_delete_declaring_id_does_not_warn() {
        let ctx = check(
            r#"{ "event": "ThreadPostDeleted", "payloadSchema": [{ "name": "id", "type": "string" }] }"#,
            r#"["persist", "delete", "ThreadPost", {}, { "emit": { "success": "ThreadPostDeleted" } }]"#,
        );
        assert!(
            !has_wrapped(&ctx, "ThreadPostDeleted"),
            "persist delete really does emit an `id`, so declaring it is correct"
        );
    }

    /// POSITIVE CONTROL — the delete contract is enforced too: `row` is not
    /// part of `{ id, deleted }`.
    #[test]
    fn persist_delete_wrapped_row_warns() {
        let ctx = check(
            r#"{ "event": "ThreadPostDeleted", "payloadSchema": [{ "name": "row", "type": "ThreadPost" }] }"#,
            r#"["persist", "delete", "ThreadPost", {}, { "emit": { "success": "ThreadPostDeleted" } }]"#,
        );
        assert!(
            has_wrapped(&ctx, "ThreadPostDeleted"),
            "persist delete emits {{id, deleted}} — a `row` field is not among them"
        );
    }

    /// NEGATIVE CONTROL — the legacy 3-element persist form
    /// (`["persist", "Entity", data]`) carries no action keyword. The check must
    /// decline rather than assume "create": guessing here would mis-narrow the
    /// produces union and report against the wrong contract.
    #[test]
    fn legacy_three_arg_persist_is_not_guessed_at() {
        let ctx = check(
            r#"{ "event": "ThreadPostCreated", "payloadSchema": [{ "name": "row", "type": "ThreadPost" }] }"#,
            r#"["persist", "ThreadPost", { "content": "@entity.content" }, { "emit": { "success": "ThreadPostCreated" } }]"#,
        );
        assert!(
            !has_wrapped(&ctx, "ThreadPostCreated"),
            "an undecidable call site must produce no finding, not a guessed one"
        );
    }
    fn has_unfired(ctx: &ValidationContext, event: &str) -> bool {
        // EmitDeclaredButUnfired is a hard error; scans both buckets so
        // the helper stays correct regardless of severity.
        ctx.result
            .errors
            .iter()
            .chain(ctx.result.warnings.iter())
            .any(|e| e.code == ErrorCode::EmitDeclaredButUnfired && e.message.contains(event))
    }

    /// std-gallery-shaped regression: an atom declares an event whose ONLY
    /// firing lives in a config field DEFAULT (an `itemActions`-style item
    /// list carrying `{ event: "OPEN_POLICY" }`). No transition fires it and
    /// no call-site override exists. Before the resolved-config walk this
    /// tripped a false-positive `ORB_EMIT_DECLARED_BUT_UNFIRED`.
    #[test]
    fn config_default_firing_suppresses_declared_but_unfired() {
        let json = r#"{
            "name": "gallery-app",
            "orbitals": [{
                "name": "GalleryOrbital",
                "entity": "GalleryItem",
                "traits": [{
                    "name": "GalleryItemGallery",
                    "emits": [{ "event": "OPEN_POLICY", "payloadSchema": [] }],
                    "stateMachine": {
                        "states": [{ "name": "browsing", "isInitial": true }],
                        "transitions": []
                    },
                    "config": {
                        "itemActions": {
                            "type": "unknown",
                            "default": [{ "event": "OPEN_POLICY", "label": "Open" }]
                        }
                    }
                }]
            }]
        }"#;
        let schema: OrbitalSchema = from_json_str(json).expect("schema parses");
        let mut ctx = ValidationContext::new();
        validate_all_emit_payloads(&schema, &mut ctx);
        assert!(
            !has_unfired(&ctx, "OPEN_POLICY"),
            "config-default fired event must not warn as declared-but-unfired"
        );
    }

    /// Negative control: an event fired NOWHERE — not in effects, ticks, or a
    /// config default — must still warn. Proves the resolved-config walk did
    /// not blanket-suppress the rule.
    #[test]
    fn truly_unfired_event_still_warns() {
        let json = r#"{
            "name": "orphan-app",
            "orbitals": [{
                "name": "OrphanOrbital",
                "entity": "Thing",
                "traits": [{
                    "name": "ThingTrait",
                    "emits": [{ "event": "NEVER_FIRED", "payloadSchema": [] }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": []
                    },
                    "config": {
                        "label": { "type": "string", "default": "Hello" }
                    }
                }]
            }]
        }"#;
        let schema: OrbitalSchema = from_json_str(json).expect("schema parses");
        let mut ctx = ValidationContext::new();
        validate_all_emit_payloads(&schema, &mut ctx);
        assert!(
            has_unfired(&ctx, "NEVER_FIRED"),
            "an event fired nowhere must still warn as declared-but-unfired"
        );
    }

    /// POSITIVE CONTROL for the bus-exclusion fix. The only thing naming INIT
    /// is a `Button action={INIT}` — a control the bus never delivers, so it
    /// is DEAD. Counting it as an emitter let the dead button suppress the
    /// very warning that would have found it.
    #[test]
    fn a_dead_lifecycle_button_does_not_count_as_an_emitter() {
        let json = r#"{
            "name": "dead-button-app",
            "orbitals": [{
                "name": "ProbeOrbital",
                "entity": "Probe",
                "traits": [{
                    "name": "ProbeTrait",
                    "emits": [{ "event": "INIT", "payloadSchema": [] }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{
                            "from": "idle", "to": "idle", "event": "INIT",
                            "effects": [["render-ui", "main", {
                                "type": "button", "action": "INIT", "label": "Retry"
                            }]]
                        }]
                    }
                }]
            }]
        }"#;
        let schema: OrbitalSchema = from_json_str(json).expect("schema parses");
        let mut ctx = ValidationContext::new();
        validate_all_emit_payloads(&schema, &mut ctx);
        assert!(
            has_unfired(&ctx, "INIT"),
            "a bus-excluded affordance must not satisfy the declared-but-unfired check"
        );
    }

    /// NEGATIVE CONTROL: a NON-lifecycle affordance still counts as firing.
    #[test]
    fn a_live_button_still_counts_as_an_emitter() {
        let json = r#"{
            "name": "live-button-app",
            "orbitals": [{
                "name": "ProbeOrbital",
                "entity": "Probe",
                "traits": [{
                    "name": "ProbeTrait",
                    "emits": [{ "event": "RETRY", "payloadSchema": [] }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{
                            "from": "idle", "to": "idle", "event": "INIT",
                            "effects": [["render-ui", "main", {
                                "type": "button", "action": "RETRY", "label": "Retry"
                            }]]
                        }]
                    }
                }]
            }]
        }"#;
        let schema: OrbitalSchema = from_json_str(json).expect("schema parses");
        let mut ctx = ValidationContext::new();
        validate_all_emit_payloads(&schema, &mut ctx);
        assert!(
            !has_unfired(&ctx, "RETRY"),
            "a deliverable affordance must still satisfy the check"
        );
    }

    /// `collect_fired_with_knobs` recurses generically through every
    /// array/object node with no `type:`-based gating, so a conditional
    /// (`if`-wrapped) `itemActions` config default is walked into both
    /// branches automatically — proven here rather than assumed: both
    /// branch events must be credited as fired.
    #[test]
    fn conditional_item_actions_config_default_credits_both_branches() {
        let json = r#"{
            "name": "gallery-app",
            "orbitals": [{
                "name": "GalleryOrbital",
                "entity": "GalleryItem",
                "traits": [{
                    "name": "GalleryItemGallery",
                    "emits": [
                        { "event": "EDIT_ITEM", "payloadSchema": [] },
                        { "event": "VIEW_ITEM", "payloadSchema": [] }
                    ],
                    "stateMachine": {
                        "states": [{ "name": "browsing", "isInitial": true }],
                        "transitions": []
                    },
                    "config": {
                        "itemActions": {
                            "type": "unknown",
                            "default": ["if", ["=", "@user.role", "reader"],
                                [{ "event": "EDIT_ITEM", "label": "Edit" }],
                                [{ "event": "VIEW_ITEM", "label": "View" }]
                            ]
                        }
                    }
                }]
            }]
        }"#;
        let schema: OrbitalSchema = from_json_str(json).expect("schema parses");
        let mut ctx = ValidationContext::new();
        validate_all_emit_payloads(&schema, &mut ctx);
        assert!(
            !has_unfired(&ctx, "EDIT_ITEM"),
            "then-branch event must not warn as declared-but-unfired"
        );
        assert!(
            !has_unfired(&ctx, "VIEW_ITEM"),
            "else-branch event must not warn as declared-but-unfired"
        );
    }

    fn button_behind(condition: &str) -> ValidationContext {
        let json = r#"{
            "name": "hub-app",
            "orbitals": [{
                "name": "ProbeOrbital",
                "entity": "Probe",
                "traits": [{
                    "name": "ProbeView",
                    "emits": [{ "event": "OPEN_HUB", "payloadSchema": [] }],
                    "config": { "hubPrefix": { "type": "string", "default": "" } },
                    "stateMachine": {
                        "states": [{ "name": "open", "isInitial": true }],
                        "transitions": [{
                            "from": "open", "to": "open", "event": "INIT",
                            "effects": [["render-ui", "main", {
                                "type": "stack",
                                "children": ["if", @CONDITION@, [{ "type": "button", "action": "OPEN_HUB", "label": "Hub" }], []]
                            }]]
                        }]
                    }
                }]
            }]
        }"#
        .replace("@CONDITION@", condition);
        let schema: OrbitalSchema = from_json_str(&json).expect("schema parses");
        let mut ctx = ValidationContext::new();
        validate_all_emit_payloads(&schema, &mut ctx);
        ctx
    }

    #[test]
    fn a_control_behind_a_knob_left_off_by_default_is_not_declared_but_unfired() {
        let ctx = button_behind(r#"["validate/required", "@config.hubPrefix"]"#);
        assert!(!has_unfired(&ctx, "OPEN_HUB"), "an importer can switch the knob on");
    }

    /// The body a composer's `hubPrefix: ""` bakes: the knob is a constant for that instance.
    #[test]
    fn control_a_control_behind_a_knob_the_composer_fixed_off_is_declared_but_unfired() {
        let ctx = button_behind(r#"["validate/required", ""]"#);
        assert!(has_unfired(&ctx, "OPEN_HUB"), "no configuration of this instance reaches it");
    }

    #[test]
    fn a_scalar_never_fills_a_program_type_slot() {
        assert!(!primitive_types_compatible("Viewer", "number"));
        assert!(!primitive_types_compatible("Viewer", "string"));
    }

    const LISTEN_PAYLOAD_CODE: &str = "ORB_LISTEN_PAYLOAD_TYPE_MISMATCH";

    fn listen_program(
        emitted: &str,
        listened: &str,
        emitter_types: &str,
        listener_types: &str,
        source: &str,
    ) -> OrbitalSchema {
        let json = r#"{
            "name": "listen-app",
            "orbitals": [
                { "name": "Sender", "types": @EMITTER_TYPES@,
                  "entity": { "name": "SenderRow", "fields": [] },
                  "traits": [{ "name": "Emitter",
                    "emits": [{ "event": "EVT", "payloadSchema": [@EMITTED@] }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }] },
                { "name": "Receiver", "types": @LISTENER_TYPES@,
                  "entity": { "name": "ReceiverRow", "fields": [] },
                  "traits": [{ "name": "Listener",
                    "listens": [{ "event": "EVT", "triggers": "MY_EVT", "source": @SOURCE@ }],
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }],
                      "events": [{ "key": "MY_EVT", "payloadSchema": [@LISTENED@] }],
                      "transitions": [] } }] }
            ]
        }"#
        .replace("@EMITTER_TYPES@", emitter_types)
        .replace("@LISTENER_TYPES@", listener_types)
        .replace("@EMITTED@", emitted)
        .replace("@LISTENED@", listened)
        .replace("@SOURCE@", source);
        from_json_str(&json).expect("schema parses")
    }

    const FROM_EMITTER: &str = r#"{ "kind": "orbital", "orbital": "Sender", "trait": "Emitter" }"#;

    fn listen_mismatches(schema: &OrbitalSchema) -> Vec<String> {
        let mut ctx = ctx_with_seeded_entities(schema);
        validate_listen_payload_types(schema, &mut ctx);
        ctx.result
            .errors
            .iter()
            .filter(|e| e.code.as_str() == LISTEN_PAYLOAD_CODE)
            .map(|e| e.message.clone())
            .collect()
    }

    const ML_INPUT_ALIAS: &str = r#"{ "MlInputLike": [{ "name": "", "type": "union", "properties": [
        { "name": "columns", "type": "Map<string,[number]>" },
        { "name": "rows", "type": "[[number]]" } ] }] }"#;

    const ML_INPUT_FIELD: &str = r#"{ "name": "input", "type": "union", "projectedFrom": { "type": "MlInputLike" }, "properties": [
        { "name": "columns", "type": "Map<string,[number]>" },
        { "name": "rows", "type": "[[number]]" } ] }"#;

    #[test]
    fn g_orb_310_a_string_emitted_into_a_union_slot_that_has_no_string_arm_is_refused() {
        let schema = listen_program(
            r#"{ "name": "input", "type": "string" }"#,
            ML_INPUT_FIELD,
            "{}",
            ML_INPUT_ALIAS,
            FROM_EMITTER,
        );
        let found = listen_mismatches(&schema);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("Emitter")
                && found[0].contains("EVT")
                && found[0].contains("input")
                && found[0].contains("string")
                && found[0].contains("MlInputLike"),
            "names emitter, event, field, both types: {}",
            found[0]
        );
    }

    #[test]
    fn g_orb_310_a_map_of_numbers_emitted_into_a_map_of_lists_union_is_refused() {
        let schema = listen_program(
            r#"{ "name": "input", "type": "Map<string,number>" }"#,
            ML_INPUT_FIELD,
            "{}",
            ML_INPUT_ALIAS,
            FROM_EMITTER,
        );
        assert_eq!(listen_mismatches(&schema).len(), 1);
    }

    #[test]
    fn g_orb_310_a_nested_record_member_of_the_wrong_type_is_refused() {
        let schema = listen_program(
            r#"{ "name": "cfg", "type": "object", "properties": [{ "name": "n", "type": "string" }] }"#,
            r#"{ "name": "cfg", "type": "object", "properties": [{ "name": "n", "type": "number" }] }"#,
            "{}",
            "{}",
            FROM_EMITTER,
        );
        assert_eq!(listen_mismatches(&schema).len(), 1);
    }

    #[test]
    fn g_orb_310_a_wildcard_and_an_absent_source_still_reach_the_emitter() {
        for source in [r#"{ "kind": "any" }"#, "null"] {
            let schema = listen_program(
                r#"{ "name": "n", "type": "string" }"#,
                r#"{ "name": "n", "type": "number" }"#,
                "{}",
                "{}",
                source,
            );
            assert_eq!(listen_mismatches(&schema).len(), 1, "source {source}");
        }
    }

    #[test]
    fn g_orb_310_control_a_route_pinned_to_another_trait_is_not_this_emitters() {
        let schema = listen_program(
            r#"{ "name": "n", "type": "string" }"#,
            r#"{ "name": "n", "type": "number" }"#,
            "{}",
            "{}",
            r#"{ "kind": "orbital", "orbital": "Sender", "trait": "Other" }"#,
        );
        assert!(listen_mismatches(&schema).is_empty());
    }

    fn recursive_alias(behavior: &str, name: &str) -> String {
        let me = format!("{behavior}::{name}");
        format!(
            r#"{{ "{me}": [{{ "name": "", "type": "union", "properties": [
                {{ "name": "s", "type": "string" }},
                {{ "name": "n", "type": "number" }},
                {{ "name": "b", "type": "boolean" }},
                {{ "name": "items", "type": "[{me}]" }},
                {{ "name": "byName", "type": "Map<string,{me}>" }} ] }}] }}"#
        )
    }

    #[test]
    fn g_orb_310_control_a_program_value_read_through_a_declared_structure_is_undecidable() {
        let schema = listen_program(
            r#"{ "name": "program", "type": "object", "properties": [{ "name": "orbitals", "type": "[orbital]" }] }"#,
            r#"{ "name": "program", "type": "object", "properties": [{ "name": "orbitals", "type": "array", "items": { "name": "", "type": "object", "properties": [{ "name": "name", "type": "string", "required": true }] } }] }"#,
            "{}",
            "{}",
            FROM_EMITTER,
        );
        assert!(listen_mismatches(&schema).is_empty());
    }

    #[test]
    fn g_orb_310_a_string_into_a_program_value_is_still_refused() {
        let schema = listen_program(
            r#"{ "name": "program", "type": "string" }"#,
            r#"{ "name": "program", "type": "orbital" }"#,
            "{}",
            "{}",
            FROM_EMITTER,
        );
        assert_eq!(listen_mismatches(&schema).len(), 1);
    }

    #[test]
    fn g_orb_310_control_identical_shape_aliases_from_two_behaviors_are_silent() {
        let schema = listen_program(
            r#"{ "name": "effects", "type": "[behA::TrcVal]" }"#,
            r#"{ "name": "effects", "type": "[behB::FiredNode]" }"#,
            &recursive_alias("behA", "TrcVal"),
            &recursive_alias("behB", "FiredNode"),
            FROM_EMITTER,
        );
        assert!(listen_mismatches(&schema).is_empty());
    }

    #[test]
    fn g_orb_310_control_a_record_with_a_nullable_extra_member_accepts_the_narrower_record() {
        let schema = listen_program(
            r#"{ "name": "cfg", "type": "object", "properties": [{ "name": "effects", "type": "[behA::TrcVal]" }] }"#,
            r#"{ "name": "cfg", "type": "object", "properties": [
                { "name": "guard", "type": "behB::FiredNode", "nullable": true },
                { "name": "effects", "type": "[behB::FiredNode]" }] }"#,
            &recursive_alias("behA", "TrcVal"),
            &recursive_alias("behB", "FiredNode"),
            FROM_EMITTER,
        );
        assert!(listen_mismatches(&schema).is_empty());
    }

    #[test]
    fn g_orb_310_control_a_value_into_a_nullable_slot_is_silent() {
        let schema = listen_program(
            r#"{ "name": "n", "type": "number" }"#,
            r#"{ "name": "n", "type": "number", "nullable": true }"#,
            "{}",
            "{}",
            FROM_EMITTER,
        );
        assert!(listen_mismatches(&schema).is_empty());
    }

    #[test]
    fn g_orb_310_control_a_field_one_side_does_not_declare_is_not_this_checks_to_report() {
        let schema = listen_program(
            r#"{ "name": "only_sent", "type": "string" }"#,
            r#"{ "name": "only_taken", "type": "number" }"#,
            "{}",
            "{}",
            FROM_EMITTER,
        );
        assert!(listen_mismatches(&schema).is_empty());
    }

    #[test]
    fn g_orb_310_control_a_map_of_lists_fits_the_union_that_holds_it() {
        let schema = listen_program(
            r#"{ "name": "input", "type": "Map<string,[number]>" }"#,
            ML_INPUT_FIELD,
            "{}",
            ML_INPUT_ALIAS,
            FROM_EMITTER,
        );
        assert!(listen_mismatches(&schema).is_empty());
    }
    fn computed_emit_findings(effect: &str) -> Vec<(String, String)> {
        let json = r#"{
            "name": "nested-app",
            "orbitals": [{
                "name": "Reader",
                "entity": { "name": "ReaderRow", "fields": [] },
                "traits": [{
                    "name": "Read",
                    "emits": [{ "event": "OUT", "payloadSchema": [
                        { "name": "n", "type": "string", "required": true },
                        { "name": "m", "type": "string", "required": true }
                    ] }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "READ", "payloadSchema": [
                            { "name": "value", "type": "object", "required": true, "properties": [
                                { "name": "found", "type": "boolean", "required": true },
                                { "name": "inner", "type": "object", "properties": [
                                    { "name": "n", "type": "string", "required": true },
                                    { "name": "m", "type": "string", "required": true }
                                ] }
                            ] }
                        ] }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "READ", "effects": [@EFFECT@] }]
                    }
                }]
            }]
        }"#
        .replace("@EFFECT@", effect);
        let schema: OrbitalSchema = from_json_str(&json).expect("schema parses");
        let mut ctx = ctx_with_seeded_entities(&schema);
        validate_all_emit_payloads(&schema, &mut ctx);
        ctx.result
            .errors
            .iter()
            .filter(|e| {
                matches!(
                    e.code,
                    ErrorCode::EmitPayloadMissingRequired
                        | ErrorCode::EmitPayloadFieldTypeMismatch
                        | ErrorCode::OperatorNullOperand
                )
            })
            .map(|e| (e.code.as_str().to_string(), e.message.clone()))
            .collect()
    }

    #[test]
    fn a_nested_optional_payload_read_emitted_into_a_required_payload_is_refused_once() {
        let found = computed_emit_findings(r#"["emit", "OUT", "@payload.value.inner"]"#);
        assert_eq!(found.len(), 1, "one finding, not one per required field: {found:?}");
        assert_eq!(found[0].0, ErrorCode::EmitPayloadFieldTypeMismatch.as_str(), "{found:?}");
        assert!(found[0].1.contains("may be absent"), "{found:?}");
    }

    #[test]
    fn control_a_nested_optional_payload_read_under_a_default_is_admitted() {
        let found = computed_emit_findings(r#"["emit", "OUT", ["default", "@payload.value.inner", { "n": "a", "m": "b" }]]"#);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn control_a_required_nested_payload_read_is_not_reported_as_absent() {
        let found = computed_emit_findings(r#"["emit", "OUT", "@payload.value.found"]"#);
        assert_eq!(found.len(), 1, "a boolean is not the declared record: {found:?}");
        assert!(!found[0].1.contains("may be absent"), "{found:?}");
    }

}
