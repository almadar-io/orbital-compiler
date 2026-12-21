//! Entity reference inlining and field-merge overrides.

use super::context::{parse_reference, InlineContext, ParsedReference};
use super::trait_facts::TraitFacts;
use super::InlineError;
use orbital_core_base::schema::{
    EntityDefinition, EntityRef, EntityRefExtends, ExpectDeclaration, FieldDefinition, Orbital,
    TraitDefinition,
};
use std::collections::HashSet;
use std::sync::Arc;

/// Apply override fields from an `EntityRefExtends` to a resolved
/// `EntityDefinition`. Mirrors `apply_overrides_to_service` (Phase 3.5.G.A.4)
/// for entities. The merged entity carries the upstream fields with the
/// molecule's `fields` appended; on name collision the molecule's field
/// replaces the inherited one (the user wins). `name`, `persistence`, and
/// `collection` overrides directly replace the corresponding upstream value.
///
/// `FieldDefinition.name` is `Option<String>` (anonymous fields appear in
/// nested `properties`/`items` slots), so the dedup logic only compares
/// fields that have a name. Anonymous fields are passed through unchanged
/// from the upstream entity, and any anonymous fields the molecule supplies
/// are appended after the inherited ones. Inherited fields whose name
/// matches an extra field's name are dropped from the merged result before
/// the extras are appended, preserving the molecule's intent without
/// duplicating the field.
fn apply_overrides_to_entity(entity_def: &mut EntityDefinition, extends: &EntityRefExtends) {
    // Rename first so any subsequent debug output reflects the final name.
    if let Some(new_name) = &extends.name {
        entity_def.name = new_name.clone();
    }
    if let Some(p) = &extends.persistence {
        entity_def.persistence = Some(p.clone());
    }
    if let Some(c) = &extends.collection {
        entity_def.collection = Some(c.clone());
    }

    // Merge fields. Extras are appended after the inherited fields, with
    // collision-by-name resolved in favor of the extras (the user's override
    // wins). Anonymous fields on either side are passed through unchanged
    // because there is no key to dedup on.
    if let Some(extra_fields) = &extends.fields {
        let extra_names: HashSet<String> =
            extra_fields.iter().filter_map(|f| f.name.clone()).collect();

        let mut merged: Vec<FieldDefinition> =
            Vec::with_capacity(entity_def.fields.len() + extra_fields.len());
        for f in &entity_def.fields {
            match f.name.as_ref() {
                Some(fname) if extra_names.contains(fname) => {
                    // Drop the inherited field; the extras loop below
                    // will push the molecule's replacement.
                }
                _ => merged.push(f.clone()),
            }
        }
        for f in extra_fields {
            merged.push(f.clone());
        }
        entity_def.fields = merged.into();
    }
}

/// Auto-merge imported entity fields into the caller's entity.
///
/// For each field in the imported behavior's canonical entity, if the
/// caller's entity doesn't already have a field with that name, add it.
/// Caller's fields win on name collision (the caller can override the
/// type/default of a shared field like `id`). Anonymous fields (those
/// with `name: None`) from the import are skipped — there is no key to
/// dedup on and they could silently duplicate structure.
///
/// On an explicit rebind (`intrinsic_only == false`) a field only carries
/// when it's also in `referenced_fields` —
/// R-ENTITY-FIELD-UNION-ACROSS-SAME-NAMED-ENTITY: the composed trait's own
/// field usage decides what merges onto a differently-named host entity,
/// never the imported entity's whole field list (see
/// `collect_trait_referenced_entity_fields`). The no-rebind
/// `intrinsic_only` path is gated the same way: an intrinsic field of a trait
/// the consumer does not compose never carries.
pub(crate) fn merge_imported_entity_fields(
    caller_entity: &mut EntityDefinition,
    imported_entity: &EntityDefinition,
    // When true, carry ONLY fields marked `intrinsic` (machinery/view-state the
    // imported trait computes itself). Used for the no-rebind same-name
    // composition path (depth-propagation fix) where blindly merging every
    // imported DATA field would mask a genuinely-missing field. When false,
    // the imported field set is narrowed to `referenced_fields` instead (the
    // explicit-rebind behavior).
    intrinsic_only: bool,
    // Required DATA fields (the trait's `entity_contract.requires`). These are
    // never auto-merged: a required DATA read must be satisfied by the target
    // (present or remapped), so merging it from the source would silently mask a
    // missing field and defeat ORB_T_REBIND_MISSING_FIELDS.
    required_data: &HashSet<String>,
    // Field names the composed trait (or a hoisted synthetic child of it)
    // actually reads, writes, fetch-includes, or persists — see
    // `collect_trait_referenced_entity_fields`.
    referenced_fields: &HashSet<String>,
) {
    let existing_names: HashSet<String> = caller_entity
        .fields
        .iter()
        .filter_map(|f| f.name.clone())
        .collect();

    // The imported entity's SELF-referential relations target the imported
    // entity's own name (e.g. a thread variant's `replies : [CommentsLinearPost]`,
    // or a nested `focusedRow.replies : [EmailThreadedPost]`). Merging into the
    // caller's entity IS a linkedEntity rebind, so those self-references must be
    // retargeted to the caller entity or they dangle (ORB_E_INVALID_RELATION /
    // ORB_X_UNRESOLVED_RELATION_TARGET). Relations targeting OTHER entities are
    // left alone — only the self-reference (== imported_entity.name) is rewritten.
    let new_name = caller_entity.name.clone();
    let new_id = caller_entity.id.clone();
    let old_name = imported_entity.name.as_str();

    for field in &imported_entity.fields {
        if let Some(fname) = merge_carried_field_name(field, intrinsic_only, required_data, referenced_fields) {
            if !existing_names.contains(fname) {
                let mut f = field.clone();
                rewrite_self_relation_target(&mut f, old_name, &new_name, new_id.as_deref());
                // Provenance: this field was ADDED to the host from the
                // imported entity, never authored by the host itself — its
                // `required: true` is the imported atom's own write contract,
                // never the host's `persist create` obligation. See
                // `required_create_field_names`.
                f.merged_from = Some(imported_entity.name.clone());
                caller_entity.fields.push(f);
            }
        }
    }
}

/// The name of an imported field the rebind merge carries onto its target, `None` for one it leaves behind.
fn merge_carried_field_name<'a>(
    field: &'a FieldDefinition,
    intrinsic_only: bool,
    required_data: &HashSet<String>,
    referenced_fields: &HashSet<String>,
) -> Option<&'a str> {
    if intrinsic_only && field.intrinsic != Some(true) {
        return None;
    }
    let fname = field.name.as_deref()?;
    // Never carry a required DATA field — unless it's intrinsic (an
    // intrinsic field is never required, but guard defensively).
    if required_data.contains(fname) && field.intrinsic != Some(true) {
        return None;
    }
    // Explicit rebind: the composed trait's own field usage gates
    // the merge (R-ENTITY-FIELD-UNION-ACROSS-SAME-NAMED-ENTITY).
    if !referenced_fields.contains(fname) {
        return None;
    }
    Some(fname)
}

/// A field the merge would carry that the target already declares under the same name with another type or enum
/// domain: the target's declaration would win silently. Each item is `(field, target's declaration, imported's)`.
pub(crate) fn merge_field_disagreements(
    target: &EntityDefinition,
    imported: &EntityDefinition,
    intrinsic_only: bool,
    required_data: &HashSet<String>,
    referenced_fields: &HashSet<String>,
    written_fields: &HashSet<String>,
) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    for field in &imported.fields {
        let Some(fname) = merge_carried_field_name(field, intrinsic_only, required_data, referenced_fields) else {
            continue;
        };
        // A field the composed side only reads cannot hand the target a value its declaration refuses.
        if !written_fields.contains(fname) {
            continue;
        }
        let Some(existing) = target.fields.iter().find(|f| f.name.as_deref() == Some(fname)) else {
            continue;
        };
        if let Some((declared, carried)) = orbital_core_base::type_compat::field_declarations_disagree(existing, field) {
            found.push((fname.to_string(), declared, carried));
        }
    }
    found
}

/// Locate the orbital (within `orbitals`, primary checked before
/// auxiliaries, first match wins) whose entity is named `target`, and merge
/// `imported`'s fields into it via [`merge_imported_entity_fields`]. Returns
/// whether a target was found.
///
/// This is the ONE §52 rebind-merge landing-site resolver: called with a
/// single caller orbital (`std::slice::from_mut`) to try the LOCAL landing
/// first, then — if that fails — again with every orbital in the schema
/// once all of them have finished inlining (so every Gap #22 no-rebind
/// auxiliary is registered and every sibling orbital's primary entity is
/// known). There is no other landing site: a target this can't find is not
/// merged anywhere, and `ORB_T_REBIND_TARGET_UNRESOLVED`
/// (`validation::trait_validator::validate_entity_rebind`) reports it — the
/// retired behavior silently merged onto the caller's own primary entity
/// instead.
pub(crate) fn merge_into_named_entity(
    orbitals: &mut [Orbital],
    target: &str,
    imported: &EntityDefinition,
    intrinsic_only: bool,
    required_data: &HashSet<String>,
    referenced_fields: &HashSet<String>,
) -> bool {
    // Every copy of the target is the same entity (orbitals that each pull it hold a copy), so the merge lands
    // on all of them: a copy left without the merged fields would disagree with the one its trait reads.
    let mut landed = false;
    for orbital in orbitals.iter_mut() {
        let primary = std::iter::once(&mut orbital.entity);
        let auxiliaries = orbital.auxiliary_entities.iter_mut().flatten();
        for entity_ref in primary.chain(auxiliaries) {
            if let EntityRef::Inline(entity) = entity_ref {
                if entity.name == target {
                    merge_imported_entity_fields(entity, imported, intrinsic_only, required_data, referenced_fields);
                    landed = true;
                }
            }
        }
    }
    landed
}

/// A target only an `expects entity` names has no entity to land on: the composed atom's `@intrinsic` machinery
/// (never data, so the provider owes none of it) joins the promised shape, where the trait's `@entity` reads find its
/// type. Tried after every entity of every orbital has had its chance.
pub(crate) fn merge_into_expected_entity_shape(
    orbitals: &mut [Orbital],
    target: &str,
    imported: &EntityDefinition,
    referenced_fields: &HashSet<String>,
) -> bool {
    for expectation in orbitals.iter_mut().flat_map(|orbital| orbital.expects.iter_mut().flatten()) {
        let (ExpectDeclaration::Entity { name, shape: Some(shape), .. }
        | ExpectDeclaration::Identity { name: Some(name), shape: Some(shape), .. }) = expectation
        else {
            continue;
        };
        if name == target {
            merge_intrinsic_into_expected_shape(shape, name, imported, referenced_fields);
            return true;
        }
    }
    false
}

fn merge_intrinsic_into_expected_shape(
    shape: &mut Vec<FieldDefinition>,
    target: &str,
    imported: &EntityDefinition,
    referenced_fields: &HashSet<String>,
) {
    for field in &imported.fields {
        let Some(name) = field.name.as_ref() else { continue };
        if field.intrinsic != Some(true) || !referenced_fields.contains(name) {
            continue;
        }
        if !shape.iter().any(|existing| existing.name.as_ref() == Some(name)) {
            let mut carried = field.clone();
            rewrite_self_relation_target(&mut carried, &imported.name, target, None);
            carried.merged_from = Some(imported.name.clone());
            shape.push(carried);
        }
    }
}

/// Every field of `imported_entity` that `trait_def` — or a hoisted
/// synthetic render child of it, recursively — actually reads, writes,
/// fetch-includes, or persists (R-ENTITY-FIELD-UNION-ACROSS-SAME-NAMED-ENTITY,
/// `docs/Almadar_Runtime_Gaps.md`). Four sources, unioned:
///
/// 1. `@entity.<field>` reads/writes across guards, transition effects, tick
///    effects, and config defaults (render-ui is itself an effect, so it is
///    covered by the same pass).
/// 2. `fetch <imported_entity.name> { include: [...] }` relation names,
///    resolved the way `validate_fetch_include` resolves them
///    (`resolve_fetch_include_field` — the one matcher, reused not copied).
/// 3. `persist create/update <imported_entity.name> { ... }` data-literal
///    keys, read at the same array position `validate_persist` reads them
///    (`persist_entity_index`).
/// 4. The same three sets for every hoisted synthetic render child. Hoisting
///    happens in the lolo parser and the parent link isn't stored on the
///    resolved schema, so children are rediscovered structurally: the
///    trait's `@trait.<Sibling>` embeds (`TraitFacts::children`) are
///    followed into every name that resolves to a real trait inside the same
///    imported behavior (`ctx.get_trait`) — a name that doesn't resolve
///    there isn't one of its children. `visited` guards a self-referential
///    embed cycle.
///
/// `entity_contract.requires` fields count as referenced by definition (a
/// required read is a read) even though `merge_imported_entity_fields`
/// separately excludes them from ever being auto-merged.
pub(crate) fn collect_trait_referenced_entity_fields(
    trait_def: &Arc<TraitDefinition>,
    imported_entity: &EntityDefinition,
    alias: &str,
    ctx: &InlineContext,
    visited: &mut HashSet<String>,
) -> HashSet<String> {
    let facts = ctx.trait_facts(alias, trait_def);
    let mut fields = facts.references_entity_fields(imported_entity);
    fields.extend(facts.contract_requires.iter().cloned());

    for sibling in facts.children(alias, ctx) {
        if !visited.insert(sibling.clone()) {
            continue;
        }
        if let Some(child_def) = ctx.get_trait(alias, sibling).ok().and_then(|tr| orbital_core_eval::link::linked(&tr)) {
            fields.extend(collect_trait_referenced_entity_fields(
                &child_def,
                imported_entity,
                alias,
                ctx,
                visited,
            ));
        }
    }
    fields
}

/// [`TraitFacts::written_entity_fields`] over a composed trait and every hoisted render child of it, the children
/// walked the way [`collect_trait_referenced_entity_fields`] walks them.
pub(crate) fn collect_trait_written_entity_fields(
    trait_def: &Arc<TraitDefinition>,
    imported_entity: &EntityDefinition,
    alias: &str,
    ctx: &InlineContext,
    visited: &mut HashSet<String>,
) -> HashSet<String> {
    let facts = ctx.trait_facts(alias, trait_def);
    let mut fields = facts.written_entity_fields(imported_entity, true);
    for sibling in facts.children(alias, ctx) {
        if !visited.insert(sibling.clone()) {
            continue;
        }
        if let Some(child_def) = ctx.get_trait(alias, sibling).ok().and_then(|tr| orbital_core_eval::link::linked(&tr)) {
            fields.extend(collect_trait_written_entity_fields(&child_def, imported_entity, alias, ctx, visited));
        }
    }
    fields
}

/// [`TraitFacts::referenced_fields_of_entity`], unioned over `trait_def` and every
/// hoisted synthetic render child of it, recursively via
/// `TraitFacts::children` — a child's OWN binding to `candidate` counts as
/// own-entity for ITSELF regardless of `trait_def`'s. Returns `(references,
/// fields)`: `references` is "does this trait (or a child) reference
/// `candidate` at all" — true whenever `candidate` IS some level's own
/// binding, even one with zero field-level accesses (a trivial child), the
/// check the Gap #22 aux-travel decision uses — while `fields` is what
/// survives when `candidate`'s merged fields are filtered for travel
/// (narrower than `references`: a bare own-binding with no field accesses
/// contributes no fields, only the travel signal).
pub(crate) fn trait_referenced_fields_of_entity_recursive(
    trait_def: &Arc<TraitDefinition>,
    candidate: &EntityDefinition,
    is_own_entity: bool,
    alias: &str,
    ctx: &InlineContext,
    visited: &mut HashSet<String>,
) -> (bool, HashSet<String>) {
    let facts = ctx.trait_facts(alias, trait_def);
    let mut fields = facts.referenced_fields_of_entity(candidate, is_own_entity);
    let mut references = is_own_entity || !fields.is_empty();
    // The sibling pull retargets a child bound to its parent's raw binding with the parent's rebind.
    let rebound_away = !is_own_entity && facts.linked_entity.as_deref() == Some(candidate.name.as_str());
    for sibling in facts.children(alias, ctx) {
        if !visited.insert(sibling.clone()) {
            continue;
        }
        if let Some(child_def) = ctx.get_trait(alias, sibling).ok().and_then(|tr| orbital_core_eval::link::linked(&tr)) {
            let child_is_own = !rebound_away
                && child_def.linked_entity.as_deref() == Some(candidate.name.as_str());
            let (child_references, child_fields) = trait_referenced_fields_of_entity_recursive(
                &child_def,
                candidate,
                child_is_own,
                alias,
                ctx,
                visited,
            );
            references = references || child_references;
            fields.extend(child_fields);
        }
    }
    (references, fields)
}

/// Retarget a field's self-referential `relation.entity` (and its dual-carry
/// `relation.entity_id`) from `old`/imported-entity-id to `new`/`new_id`,
/// recursing into array `items` and object `properties` so nested relations
/// (e.g. an object field's `replies` relation) are rewritten too. Only relations
/// whose target equals `old` (the imported entity's own name) are changed. The
/// id sibling MUST move together with the name — leaving the imported entity's
/// id in place while renaming the target dangles a ledger-mismatched reference
/// (`ORB_ID_NAME_MISMATCH`: the id still resolves to the imported entity's own
/// ledger row, not the rebind target's).
fn rewrite_self_relation_target(
    field: &mut FieldDefinition,
    old: &str,
    new: &str,
    new_id: Option<&str>,
) {
    if let Some(rel) = field.relation.as_mut() {
        if rel.entity == old {
            rel.entity = new.to_string();
            rel.entity_id = new_id.map(str::to_string);
        }
    }
    if let Some(projection) = field.projected_from.as_mut() {
        if projection.type_name == old {
            projection.type_name = new.to_string();
        }
    }
    if let Some(items) = field.items.as_mut() {
        rewrite_self_relation_target(items, old, new, new_id);
    }
    if let Some(props) = field.properties.as_mut() {
        for v in props.values_mut() {
            rewrite_self_relation_target(v, old, new, new_id);
        }
    }
}

/// Inline entity reference. Handles all three `EntityRef` variants:
///
/// - `Inline` — pass through unchanged.
/// - `Reference("Alias.entity")` — resolve via the import context and
///   substitute the upstream `Inline` entity.
/// - `Extends { reference, name?, fields?, .. }` — resolve via the import
///   context, clone the upstream `Inline` entity, then apply the rename /
///   field-merge / persistence / collection overrides via
///   `apply_overrides_to_entity`. The result is always a single
///   `EntityRef::Inline(merged_entity)` so downstream phases never see
///   `Extends`. This mirrors how `inline_traits` collapses
///   `TraitReference::Reference` to a merged `Inline`.
pub(crate) fn inline_entity(
    entity: &EntityRef,
    ctx: &InlineContext,
) -> Result<EntityRef, InlineError> {
    match entity {
        EntityRef::Inline(_) => Ok(entity.clone()),
        EntityRef::Reference(ref_str) => {
            let parsed = parse_reference(ref_str)?;
            match parsed {
                ParsedReference::Entity { alias } => ctx.get_entity(&alias),
                _ => Err(InlineError::InvalidReference(ref_str.clone())),
            }
        }
        EntityRef::Extends(extends) => {
            let parsed = parse_reference(&extends.reference)?;
            match parsed {
                ParsedReference::Entity { alias } => {
                    // V4: prefer the dual-carry `extendsId` when present —
                    // resolves to the same entity node the `extends` alias
                    // path would. Falls back to `get_entity` unchanged when
                    // absent or unmatched (pre-id imports).
                    let inherited = match extends
                        .extends_id
                        .as_deref()
                        .and_then(|id| ctx.get_entity_by_extends_id(&alias, id))
                    {
                        Some(e) => EntityRef::Inline(e),
                        None => ctx.get_entity(&alias)?,
                    };
                    match inherited {
                        EntityRef::Inline(mut entity_def) => {
                            apply_overrides_to_entity(&mut entity_def, extends);
                            Ok(EntityRef::Inline(entity_def))
                        }
                        // Defensive: `ctx.get_entity` is documented to
                        // return Inline for any successful lookup. If a
                        // future change relaxes that, surface the same
                        // EntityNotFound error so the molecule author
                        // sees a clear failure rather than a panic.
                        _ => Err(InlineError::EntityNotFound(alias)),
                    }
                }
                _ => Err(InlineError::InvalidReference(extends.reference.clone())),
            }
        }
    }
}

#[cfg(test)]
mod render_ui_pattern_contract_reference_tests {
    use super::*;
    use orbital_core_base::schema::{
        FieldDefinition, FieldType, SExpression, Persistence, StateDefinition, StateMachine, StringOrArray,
        TransitionDefinition,
    };

    fn entity(name: &str) -> EntityDefinition {
        EntityDefinition {
            timestamps: None,
            soft_delete: None,
            description: None,
            visual_prompt: None,
            asset_ref: None,
            store: None,
            shared: false,
            identity: false,
            browser: false,
            locale_instances: None,
            read_policy: None,
            create_policy: None,
            update_policy: None,
            delete_policy: None,
            access_waivers: None,
            name: name.to_string(),
            collection: None,
            persistence: Some(Persistence::Persistent),
            instances: None,
            fields: (vec![FieldDefinition {
                nullable: None,
                additional_properties: None,
                mock: None,
                merged_from: None,
                name: Some("id".to_string()),
                field_type: FieldType::String,
                required: None,
                primary_key: None,
                unique: None,
                relation: None,
                items: None,
                values: None,
                default: None,
                properties: None,
                intrinsic: None,
                description: None,
                synonyms: None,
                projected_from: None,
                record: None,
                derived: None,
                update: None,
            }]).into(),
            id: None,
            invariants: None,
            indexes: None,
        }
    }

    fn trait_with_render_ui(linked_entity: &str, node: SExpression) -> TraitDefinition {
        let render_effect = SExpression::Array(vec![
            SExpression::String(("render-ui".to_string()).into()),
            SExpression::String(("main".to_string()).into()),
            node,
        ].into());
        TraitDefinition { use_view: Default::default(), dropped_listens: None,
            dispatch: None,
            effect_row: None,
            type_params: None,
            type_args: None,
            name: "TestTrait".to_string(),
            entity_rebindable: None,
            entity_contract: None,
            description: None,
            linked_entity: Some(linked_entity.to_string()),
            emits: None,
            listens: None,
            state_machine: StateMachine {
                states: vec![StateDefinition {
                    name: orbital_core_base::schema::NonEmptyText::lit("idle"),
                    is_initial: Some(true),
                    is_terminal: None,
                    description: None,
                    time_bound_ms: None,
                    holds: None,
                }],
                events: None,
                transitions: vec![TransitionDefinition {
                    event_id: None,
                    from: StringOrArray::Single("idle".to_string()),
                    to: "idle".to_string(),
                    event: "INIT".to_string(),
                    guard: None,
                    effects: Some(vec![render_effect]),
                    ensures: None,
                    await_render: None,
                }],
            }.into(),
            ticks: None,
            config: None,
            data_entities: None,
            source_declaration: None,
            source_behavior: None,
            source_entity_definition: None,
            id: None,
            linked_entity_id: None,
            entity_ref_ids: None,
            trait_embed_ids: None,
        }
    }

    fn calendar_grid_node() -> SExpression {
        let mut obj = orbital_core_base::schema::SObject::new();
        obj.insert(
            "type".into(),
            SExpression::String(("calendar-grid".to_string()).into()),
        );
        // No literal "entity" key — defaults to the trait's own linked_entity,
        // matching `ui-calendar-grid.lolo`'s real render-ui node.
        obj.insert(
            "events".into(),
            SExpression::String(("@entity".to_string()).into()),
        );
        SExpression::object(obj)
    }

    /// PASS: a render-ui node whose pattern (`calendar-grid`) declares
    /// `requiredFields` on a prop bound (whole-entity) to this trait's own
    /// entity — the pattern's contract is a reference `@entity.<field>`
    /// literal-grepping never sees, so it must count as referenced.
    #[test]
    fn render_ui_pattern_contract_field_counts_as_referenced() {
        let e = entity("Schedule");
        let t = trait_with_render_ui("Schedule", calendar_grid_node());
        let fields = TraitFacts::build(&t).references_entity_fields(&e);
        assert!(
            fields.contains("title") && fields.contains("startTime"),
            "calendar-grid's requiredFields (title, startTime) must be referenced: {:?}",
            fields
        );
    }

    /// FAIL (control): the SAME pattern node, but bound to a DIFFERENT
    /// entity name via a literal `entity: "Other"` — the requiredFields
    /// apply to `Other`, not to the entity under test, so nothing is added.
    #[test]
    fn render_ui_pattern_contract_field_not_referenced_for_a_different_bound_entity() {
        let e = entity("Schedule");
        let mut obj = match calendar_grid_node() {
            SExpression::Object(o) => o.into_inner(),
            _ => unreachable!(),
        };
        obj.insert(
            "entity".into(),
            SExpression::String(("Other".to_string()).into()),
        );
        let t = trait_with_render_ui("Schedule", SExpression::object(obj));
        let fields = TraitFacts::build(&t).references_entity_fields(&e);
        assert!(
            !fields.contains("title") && !fields.contains("startTime"),
            "a node bound to a DIFFERENT entity must not contribute fields to this one: {:?}",
            fields
        );
    }
}

/// G-ORBITAL-COMPILER-031: the root program's merged fields (`mergedFrom`) that no trait of the
/// whole program references leave it, by [`TraitFacts::referenced_fields_of_entity`]. Root only: an
/// upstream inlined for an import keeps them, since its consumer's other orbitals may read them.
pub(crate) fn drop_unreferenced_merged_fields(orbitals: &mut [Orbital]) {
    let mut kept: std::collections::HashMap<String, HashSet<String>> = std::collections::HashMap::new();
    {
        let entities: Vec<&EntityDefinition> = orbitals
            .iter()
            .flat_map(|o| std::iter::once(&o.entity).chain(o.auxiliary_entities.iter().flatten()))
            .filter_map(|e| match e {
                EntityRef::Inline(ed) if ed.fields.iter().any(|f| f.merged_from.is_some()) => Some(ed),
                _ => None,
            })
            .collect();
        if entities.is_empty() {
            return;
        }
        for o in orbitals.iter() {
            let primary = match &o.entity {
                EntityRef::Inline(ed) => Some(ed.name.as_str()),
                _ => None,
            };
            for td in o.traits.iter().filter_map(|t| orbital_core_eval::link::linked(t)) {
                let facts = TraitFacts::build(&td);
                let bound = td.linked_entity.as_deref().or(primary);
                for ed in &entities {
                    let own = bound == Some(ed.name.as_str());
                    kept.entry(ed.name.clone())
                        .or_default()
                        .extend(facts.referenced_fields_of_entity(ed, own));
                }
            }
        }
    }
    for o in orbitals.iter_mut() {
        for e in std::iter::once(&mut o.entity).chain(o.auxiliary_entities.iter_mut().flatten()) {
            if let EntityRef::Inline(ed) = e {
                if let Some(used) = kept.get(&ed.name) {
                    ed.fields.retain(|f| {
                        f.merged_from.is_none() || f.name.as_deref().is_none_or(|n| used.contains(n))
                    });
                }
            }
        }
    }
}
