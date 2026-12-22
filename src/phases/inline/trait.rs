//! Trait reference inlining: call-site overrides, collision detection,
//! sibling auto-pull, and source-scoped listener pruning.

use super::context::{parse_reference, InlineContext, ParsedReference};
use super::rewrite::apply_inline_config_defaults;
use orbital_core_eval::link::{instantiate, instantiate_in, instantiate_outcome, InstantiateContext};
use orbital_core_eval::link::overrides::{apply_overrides_to_trait, bind_deferred_use, override_outcome};
use orbital_core_eval::link::{record_refusal, ShareRefusal};
#[cfg(test)]
use orbital_core_eval::link::overrides::local_payload_fields_for_knob;
use orbital_core_base::schema::instantiate::rewrite_trait_embed_tokens;
use orbital_core_eval::link::edit_linked;
use super::InlineError;
use orbital_core_base::schema::{
    ConfigField, ConfigProvenanceRecord, EntityDefinition, EntityRef, FieldType, OrbitalSchema,
    NonEmptyText, SExpression, SourceBehaviorMetadata, TraitBinding, TraitDefinition, TraitReference,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The links of a trait after its overrides. The body still embeds exactly what the import's cached facts say
/// unless a baked `@config` value could have brought in an `@trait.` token, so the cached siblings are reused when
/// the substitution was deferred or the trait has no config to bake; the config events are read from the trait as
/// it now stands, since forwards and call-site config change them.
fn links_after_overrides(
    td: &TraitDefinition,
    source: &super::trait_facts::TraitFacts,
    call_site_config: bool,
) -> super::trait_facts::TraitLinks {
    if !call_site_config && td.config.as_ref().is_none_or(|c| c.is_empty()) {
        super::trait_facts::TraitLinks::with_siblings(td, source.links.siblings.clone())
    } else {
        super::trait_facts::TraitLinks::of(td)
    }
}

#[cfg(debug_assertions)]
fn first_json_difference(a: &serde_json::Value, b: &serde_json::Value, path: &str) -> Option<String> {
    use serde_json::Value;
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for (key, left) in x {
                let here = format!("{path}/{key}");
                match y.get(key) {
                    Some(right) => {
                        if let Some(found) = first_json_difference(left, right, &here) {
                            return Some(found);
                        }
                    }
                    None => return Some(here),
                }
            }
            y.keys().find(|key| !x.contains_key(*key)).map(|key| format!("{path}/{key}"))
        }
        (Value::Array(x), Value::Array(y)) => {
            for (at, (left, right)) in x.iter().zip(y).enumerate() {
                if let Some(found) = first_json_difference(left, right, &format!("{path}/{at}")) {
                    return Some(found);
                }
            }
            (x.len() != y.len()).then(|| format!("{path}/{}", x.len().min(y.len())))
        }
        _ => (a != b).then(|| path.to_string()),
    }
}

/// True for an array-shaped payload type (`[T]` or the literal `array`). The
/// display-buffer wrap below must never fire for one of these — stringifying
/// an array is display corruption, not a display fix; such a field just
/// type-checks normally downstream instead.
fn is_array_shaped_payload_type(ty: &str) -> bool {
    ty.starts_with('[') || ty == "array"
}

/// Clears every payload field's now-resolved `type_when` on `trait_def` (the
/// emitted `.orb` must carry only the resolved truth, never the conditional
/// — a still-forwarded/unresolved condition has no further chance to resolve
/// once this, the last pre-codegen schema pass, has run) and reports whether
/// the trait's own `"value"` transport field — the read `wrap_narrowed_
/// display_set` below targets — was narrowed AWAY FROM `string` to a
/// non-array scalar by `apply_payload_type_conditionals` above. Presence of
/// `type_when` (regardless of whether it matched) is exactly that signal: a
/// field never declared `@typeWhen` never carries it, so an organically
/// `number`-typed `value` field (no conditional involved) correctly reports
/// `false` here.
fn finalize_payload_type_conditionals(trait_def: &mut TraitDefinition) -> bool {
    let mut value_narrowed_to_scalar = false;
    let mut sweep = |fields: &mut [orbital_core_base::schema::PayloadField]| {
        for f in fields.iter_mut() {
            let was_conditional = f.type_when.take().is_some();
            if was_conditional
                && f.name == "value"
                && f.field_type != "string"
                && !is_array_shaped_payload_type(&f.field_type)
            {
                value_narrowed_to_scalar = true;
            }
        }
    };
    if let Some(emits) = trait_def.emits.as_mut() {
        emits.edit(|emits| {
            for emit in emits.iter_mut() {
                if let Some(fields) = emit.payload_schema.as_mut() {
                    sweep(fields);
                }
            }
        });
    }
    trait_def.state_machine.edit(|machine| {
        for ev in machine.events.iter_mut().flatten() {
            if let Some(fields) = ev.payload_schema.as_mut() {
                sweep(fields);
            }
        }
    });
    value_narrowed_to_scalar
}

/// §61 OPEN 1, FIX 2: the atom's OWN internal `(set @entity.<f> ?value)` —
/// its DOM display buffer, historically and honestly typed `string` on the
/// atom's own entity — must not be handed a now-non-string wire value
/// directly once its event narrowed (the pass above). Wraps the read in
/// `(str/concat ?value)` — NOT bare `concat` (the JS evaluator maps bare
/// `concat` to ARRAY concat; `str/concat` is string-concat on both the JS
/// and Rust paths) — so codegen stringifies the value back into the
/// string-typed buffer field. Only fires when `<f>`'s declared type on the
/// trait's RESOLVED linked entity is actually `string` — a non-string
/// buffer field needs no conversion.
///
/// NOT gated by the TRIGGERING event matching the narrowed (renamed)
/// definer-knob event: ui-input's own internal display-sync transition
/// listens on its fixed internal key (`ACTION`), independent of whatever
/// external name the `action` knob resolves the OUTBOUND emit to (e.g.
/// `SET_TTL`) — confirmed against the real service-atom UiInput3
/// composition, where `transitions[1].event` stays `"ACTION"` while
/// `emits[0].event` is `"SET_TTL"`. The type-validator itself (`phases/
/// validation/effect/mod.rs`'s `collect_payload_field_types`) already
/// resolves `?value`/`@payload.value` the SAME event-untethered way — by
/// FIELD NAME across the trait's declared emits, not per triggering event —
/// so this mirrors that, not a new assumption: within a trait that narrowed
/// at least one definer-knob emit's `value` field away from `string`, a
/// `set` reading the literal `value` field is the narrowed one, wherever in
/// the trait it lives.
///
/// Whole-schema, run once after `resolve_sigil_types` (mirrors its own
/// per-orbital entity-name→fields walk) so a rebind target entity declared
/// in a sibling orbital is visible the same way sigil resolution needs it to
/// be, and so it runs after every trait's own inline (hence its own
/// `apply_payload_type_conditionals` pass) has landed — this IS the point
/// that finalizes and clears every trait's `type_when`, gated trait or not.
pub(crate) fn rewrite_narrowed_number_display_writes(schema: &mut OrbitalSchema) -> Result<(), InlineError> {
    let mut entities: HashMap<String, orbital_core_base::value::Shared<Vec<orbital_core_base::schema::FieldDefinition>>> =
        HashMap::new();
    for orbital in &schema.orbitals {
        if let EntityRef::Inline(def) = &orbital.entity {
            entities.insert(def.name.clone(), def.fields.clone());
        }
        for aux in orbital.auxiliary_entities.iter().flatten() {
            if let EntityRef::Inline(def) = aux {
                entities
                    .entry(def.name.clone())
                    .or_insert_with(|| def.fields.clone());
            }
        }
    }

    for orbital in &mut schema.orbitals {
        for trait_ref in &mut orbital.traits {
            if let TraitReference::Reference { .. } = trait_ref {
                continue;
            }
            edit_linked(trait_ref, |trait_def| {
            let conditional = |fields: &[orbital_core_base::schema::PayloadField]| fields.iter().any(|f| f.type_when.is_some());
            let in_emits = trait_def.emits.as_deref().map(Vec::as_slice).unwrap_or(&[]).iter().any(|e| e.payload_schema.as_deref().is_some_and(|f| conditional(f)));
            let in_events = trait_def.state_machine.events.iter().flatten().any(|e| e.payload_schema.as_deref().is_some_and(|f| conditional(f)));
            if !in_emits && !in_events {
                return;
            }
            let trait_def = Arc::make_mut(trait_def);
            // Always finalize (clear) `type_when` — the wrap below is an
            // ADDITIONAL step gated on the return value, not a precondition
            // for clearing.
            if !finalize_payload_type_conditionals(trait_def) {
                return;
            }
            let Some(linked) = trait_def.linked_entity.clone() else {
                return;
            };
            let Some(fields) = entities.get(&linked) else {
                return;
            };
            let string_fields: HashSet<String> = fields
                .iter()
                .filter(|f| f.field_type == FieldType::String)
                .filter_map(|f| f.name.clone())
                .collect();
            if string_fields.is_empty() {
                return;
            }
            for transition in trait_def.state_machine.transitions.iter_mut() {
                if let Some(effects) = transition.effects.as_mut() {
                    for effect in effects.iter_mut() {
                        wrap_narrowed_display_set(effect, &string_fields);
                    }
                }
            }
            })?;
        }
    }
    Ok(())
}

/// `(set @entity.<f> ?value)` (or `@payload.value`) → `(set @entity.<f>
/// (str/concat ?value))` for any `<f>` in `string_fields` — matched by the
/// FIELD the value is read from (the narrowed contract's own `value` name,
/// never a name-blind match on every `set`), not by trait/atom name.
/// Recurses into every array/object position so a `set` inside a guard-gated
/// branch is caught too.
fn wrap_narrowed_display_set(expr: &mut SExpression, string_fields: &HashSet<String>) {
    if let SExpression::Array(items) = expr {
        let is_narrowed_set = items.len() >= 3
            && matches!(&items[0], SExpression::String(op) if op == "set")
            && matches!(
                &items[2],
                SExpression::String(s) if s == "?value" || s == "@payload.value"
            )
            && set_entity_field(&items[1]).is_some_and(|f| string_fields.contains(f));
        if is_narrowed_set {
            let value = items[2].clone();
            items[2] = SExpression::Array(vec![SExpression::string("str/concat"), value].into());
        }
        for item in items.iter_mut() {
            wrap_narrowed_display_set(item, string_fields);
        }
    } else if let SExpression::Object(map) = expr {
        for v in map.values_mut() {
            wrap_narrowed_display_set(v, string_fields);
        }
    }
}

/// Extract `<field>` from a `@entity.<field>` string target. Local twin of
/// `phases::validation::effect::set::set_entity_field` (private to that
/// module, and that file has unrelated in-flight edits) — same one-line
/// prefix-strip contract, not a divergent rule.
fn set_entity_field(target: &SExpression) -> Option<&str> {
    let SExpression::String(s) = target else {
        return None;
    };
    s.strip_prefix("@entity.").filter(|f| !f.is_empty())
}

/// Walk an SExpression and collect every string literal of the exact form
/// Values for a pulled sibling's `@config.<knob>` forward defaults, taken from
/// the trait that embeds it.
///
/// `MasterListView = DataList.traits.DataListRender { config { fields:
/// @config.fields } }` inside `std-browse` means "take `fields` from whoever
/// embeds me" — the wrapper-forward contract. The embedder is known at exactly
/// one place, this pull site: a sibling is materialised PER EMBEDDER, and its
/// own declared default IS the forward string, so `apply_inline_config_defaults`'
/// self-reference guard leaves it standing and every consumer downstream reads
/// `@config.fields` where a value belongs — a populated list rendering blank.
///
/// Only whole-string forwards resolve here. A `@config.<knob>.<path>` form and
/// a knob none of the three rungs declare are left alone for the binding
/// validator to judge.
///
/// `parent_name` names the trait (already resolved in `result`) that embeds
/// `sibling` via `@trait.<sibling.name>` at THIS pull site — `None` only
/// when this particular sibling genuinely has no embedder in `result` (e.g.
/// a same-owner pull whose parent isn't in `result` yet). `parent_of` maps
/// every already-pulled sibling's FINAL name to its own pulling parent's
/// final name; walking it from `parent_name` outward (innermost first)
/// builds the full embedder chain, so a forward hoisted through several
/// layers of JSX-generated chrome — `Feed` embeds `Stack8` embeds `Stack5`
/// embeds `Typography4`, and only `Feed` declares the knob — still resolves
/// even though `Typography4`'s IMMEDIATE embedder (`Stack5`) does not
/// declare it. The orbital-import materialization path (`inline/orbital.rs`)
/// has its own embedder lookup (a trait can be embedded by more than one
/// surviving sibling there, keyed child → embedders rather than child →
/// parent) and calls `forwarded_sibling_config_from` directly with its own
/// chain, rather than through this `result`-scoped wrapper.
/// `orbital_config`/`schema_config` are the two Almadar_Orbital_Import.md
/// §4.5 rungs both call sites fall through to, one rung further out than the
/// outermost embedder.
pub(super) fn forwarded_sibling_config(
    sibling: &TraitDefinition,
    result: &[TraitReference],
    parent_name: Option<&str>,
    parent_of: &orbital_core_base::collections::IndexMap<String, String>,
    orbital_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    schema_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
) -> Option<orbital_core_base::collections::IndexMap<String, ConfigField>> {
    let declared_trait_of =
        |name: &str| -> Option<Arc<TraitDefinition>> { result.iter().find(|tr| !matches!(tr, TraitReference::Reference { .. }) && tr.trait_name() == Some(name)).and_then(orbital_core_eval::link::linked) };
    // Innermost-first: `parent_name` itself, then its own parent (via
    // `parent_of`), and so on out to the top-level trait. Bounded by
    // `result.len()` (the chain can never be longer than the traits
    // materialised so far) with a `visited` guard — defensive, `parent_of`
    // is acyclic by construction (each entry is recorded exactly once, at
    // the pull that resolves that final name).
    let mut held: Vec<Arc<TraitDefinition>> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut current = parent_name.map(|s| s.to_string());
    let bound = result.len().max(1);
    while let Some(name) = current {
        if held.len() >= bound || !visited.insert(name.clone()) {
            break;
        }
        if let Some(td) = declared_trait_of(&name).filter(|td| td.config.is_some()) {
            held.push(td);
        }
        current = parent_of.get(&name).cloned();
    }
    let chain: Vec<&orbital_core_base::collections::IndexMap<String, ConfigField>> =
        held.iter().filter_map(|td| td.config.as_ref()).collect();
    forwarded_sibling_config_from(
        sibling.config.as_ref(),
        &chain,
        orbital_config,
        None,
        None,
        schema_config,
    )
}

/// Lower-level twin of `forwarded_sibling_config` that takes the resolved
/// embedder chain directly instead of looking each rung up by name — used
/// by the orbital-import splice (`inline/orbital.rs`), whose `embedders_of`
/// map is keyed the other way round (child → embedders, not child →
/// parent), and by the `TraitReference::Reference` call-site resolution in
/// `inline_traits` below, via `EmbedGraph::embedder_chain`. THE single owner
/// of this walk — `phases::embed_graph::EmbedGraph` builds the chain,
/// `validate_dangling_config_refs` judges reachability over the same graph,
/// and this function is the only place either forward is actually resolved
/// to a value.
///
/// `declared` is the trait/entry's own declared values to check for
/// forwards — an `Inline` trait's `config {}`, or a `Reference` entry's
/// call-site config override map (see `phases::embed_graph` module doc for
/// why the latter counts as "declared"). `embedder_chain` is INNERMOST
/// FIRST: `embedder_chain[0]` is the direct embedder's declared values,
/// `embedder_chain[1]` is that embedder's own embedder, and so on out to the
/// orbital's top-level trait. For each of `declared`'s knobs whose default
/// is a whole-string `@config.<knob>` forward, the walk asks each rung in
/// turn, under the knob name being chased:
///   - the rung doesn't declare it → move to the next rung, same knob.
///   - the rung's own value is ALSO a whole-string `@config.<other>`
///     forward → the knob being chased SWITCHES to `<other>` (a rung can
///     itself relay a forward under a different key, e.g.
///     `Stack.title = @config.heading`) and the walk continues outward
///     under the new name — including the self-forward case
///     (`@config.<same knob>`, meaning "no override here"), which switches
///     to itself and is indistinguishable from "not declared".
///   - anything else (a concrete value, or a dotted `@config.<k>.<path>`
///     form left for the binding validator) is the answer; the walk stops.
/// Reaching the end of the chain without a concrete value falls through to
/// `orbital_config`, then — §B4-R5, the two extra rungs a trait-form
/// reference (`Alias.traits.X`) needs that no other caller does —
/// `upstream_orbital_config` (the `config {}` of the orbital that actually
/// DECLARES the trait being imported, e.g. an orbital-level knob no
/// consumer ever composed the orbital of) and `upstream_schema_config`
/// (that alias's own app-level `config {}`, already folded with any
/// `uses { config }` call-site override — same fold `resolve_orbital_reference`
/// uses for the orbital-reference form, `fold_declared_config_override`),
/// then finally `schema_config`. Every rung is looked up under whatever knob
/// name the walk ended on (the FINAL key, post any switches). Every caller
/// but the trait-form `Reference` arm passes `None, None` for the two
/// upstream rungs, leaving their resolution exactly as before — a plain
/// sibling pull or an orbital-import splice already receives the RIGHT
/// "orbital_config" for its own shape and has no separate "upstream" rung to
/// fall through to.
///
/// The chain is finite and each rung is consulted at most once per knob, so
/// a key switch can never loop even if two rungs relay each other's knobs.
///
/// Every collapsed field's `forwarded_from` is stamped with the FINAL
/// `@config.<knob>` token (post any key-switching) that actually supplied
/// the value — the provenance `validate_orbital_config_forwarding`'s
/// dead-knob check reads once the literal token itself is gone from
/// `default` (`ConfigField::forwarded_from`'s doc comment).
#[allow(clippy::too_many_arguments)]
pub(super) fn forwarded_sibling_config_from(
    declared: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    embedder_chain: &[&orbital_core_base::collections::IndexMap<String, ConfigField>],
    orbital_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    upstream_orbital_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    upstream_schema_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    schema_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
) -> Option<orbital_core_base::collections::IndexMap<String, ConfigField>> {
    forwarded_sibling_config_from_tracked(
        declared,
        embedder_chain,
        orbital_config,
        upstream_orbital_config,
        upstream_schema_config,
        schema_config,
        None,
    )
}

/// {@link forwarded_sibling_config_from}, with an optional out-set of the
/// resolved keys whose value came ONLY from the outermost `schema_config`
/// rung — the CONSUMER's single app-level `config {}`, shared by every
/// orbital import in the schema, as opposed to `embedder_chain`/
/// `orbital_config`/`upstream_*`, each scoped to the one import/trait doing
/// the resolving. Used by the orbital-import splice
/// (`rewrite_role_literals_in_config_lists`) to leave the consumer's own,
/// possibly multi-orbital data alone.
#[allow(clippy::too_many_arguments)]
pub(super) fn forwarded_sibling_config_from_tracked(
    declared: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    embedder_chain: &[&orbital_core_base::collections::IndexMap<String, ConfigField>],
    orbital_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    upstream_orbital_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    upstream_schema_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    schema_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    schema_only_keys: Option<&mut HashSet<String>>,
) -> Option<orbital_core_base::collections::IndexMap<String, ConfigField>> {
    forwarded_sibling_config_keeping(
        declared,
        embedder_chain,
        orbital_config,
        upstream_orbital_config,
        upstream_schema_config,
        schema_config,
        schema_only_keys,
        None,
    )
}

/// {@link forwarded_sibling_config_from_tracked}, leaving every `@config.<knob>` forward
/// whose knob `keep` names untouched: that knob stays the importer's to set.
#[allow(clippy::too_many_arguments)]
pub(super) fn forwarded_sibling_config_keeping(
    declared: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    embedder_chain: &[&orbital_core_base::collections::IndexMap<String, ConfigField>],
    orbital_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    upstream_orbital_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    upstream_schema_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    schema_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    mut schema_only_keys: Option<&mut HashSet<String>>,
    keep: Option<&dyn Fn(&str) -> bool>,
) -> Option<orbital_core_base::collections::IndexMap<String, ConfigField>> {
    let declared = declared?;
    let rungs = ForwardRungs {
        embedder_chain,
        orbital_config,
        upstream_orbital_config,
        upstream_schema_config,
        schema_config,
        keep,
    };
    let mut out: orbital_core_base::collections::IndexMap<String, ConfigField> =
        orbital_core_base::collections::IndexMap::default();
    for (key, field) in declared.iter() {
        match field.default.as_ref() {
            Some(SExpression::String(forward)) => {
                let Some(knob) = forward.strip_prefix("@config.") else {
                    continue;
                };
                let Some(hit) = rungs.resolve(knob) else {
                    continue;
                };
                if hit.schema_only {
                    if let Some(set) = schema_only_keys.as_deref_mut() {
                        set.insert(key.clone());
                    }
                }
                let mut forwarded = field.clone();
                forwarded.forward_source = field.forward_source.clone().or_else(|| field.default.clone());
                forwarded.default = Some(hit.value.clone());
                if forwarded.items.is_none() && forwarded.properties.is_none() {
                    forwarded.items = hit.source.items.clone();
                    forwarded.properties = hit.source.properties.clone();
                }
                forwarded.forwarded_from = Some(hit.target);
                out.insert(key.clone(), forwarded);
            }
            Some(value @ (SExpression::Array(_) | SExpression::Object(_))) => {
                // G-CROSS-024: `@config.<knob>` tokens nested in the value
                // resolve along the same chain; a knob this trait declares
                // itself stays its own live read.
                let mut tokens: Vec<String> = Vec::new();
                let mut schema_only = false;
                let Some(resolved) = substitute_nested_forwards(
                    value,
                    declared,
                    Some(key.as_str()),
                    &rungs,
                    &mut tokens,
                    &mut schema_only,
                ) else {
                    continue;
                };
                if schema_only {
                    if let Some(set) = schema_only_keys.as_deref_mut() {
                        set.insert(key.clone());
                    }
                }
                let mut forwarded = field.clone();
                forwarded.forward_source = field.forward_source.clone().or_else(|| field.default.clone());
                forwarded.default = Some(resolved);
                for token in tokens {
                    if !forwarded.nested_forwarded_from.contains(&token) {
                        forwarded.nested_forwarded_from.push(token);
                    }
                }
                // The tokens arrive in the value's map-walk order; sorted, the output is reproducible.
                forwarded.nested_forwarded_from.sort();
                out.insert(key.clone(), forwarded);
            }
            _ => {}
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The rungs a `@config.<knob>` forward walks, innermost first: the embedder
/// chain, the owning orbital, the upstream orbital and app (§8 trait-form
/// references only), then the consumer's app config.
struct ForwardRungs<'a> {
    embedder_chain: &'a [&'a orbital_core_base::collections::IndexMap<String, ConfigField>],
    orbital_config: Option<&'a orbital_core_base::collections::IndexMap<String, ConfigField>>,
    upstream_orbital_config:
        Option<&'a orbital_core_base::collections::IndexMap<String, ConfigField>>,
    upstream_schema_config:
        Option<&'a orbital_core_base::collections::IndexMap<String, ConfigField>>,
    schema_config: Option<&'a orbital_core_base::collections::IndexMap<String, ConfigField>>,
    keep: Option<&'a dyn Fn(&str) -> bool>,
}

struct ForwardHit<'a> {
    value: &'a SExpression,
    /// The declaration the value was read from; its `items`/`properties` shape rides the forward.
    source: &'a ConfigField,
    /// `@config.<key>` of the rung key the value was finally read from.
    target: String,
    /// Only the outermost app rung supplied it.
    schema_only: bool,
}

impl<'a> ForwardRungs<'a> {
    /// Walk `knob` through the rungs, following a rung that relays under
    /// another whole `@config.<key>`. `None` for a dotted knob or when no
    /// rung supplies a concrete value.
    fn resolve(&self, knob: &str) -> Option<ForwardHit<'a>> {
        if knob.is_empty() || knob.contains('.') || self.keep.is_some_and(|keep| keep(knob)) {
            return None;
        }
        let mut current_key = knob.to_string();
        let mut resolved: Option<&'a SExpression> = None;
        let mut source: Option<&'a ConfigField> = None;
        for rung in self.embedder_chain {
            let Some(value) = rung.get(&current_key).and_then(|f| f.default.as_ref()) else {
                continue;
            };
            if let SExpression::String(s) = value {
                if let Some(next_key) = s.strip_prefix("@config.") {
                    if !next_key.contains('.') {
                        current_key = next_key.to_string();
                        continue;
                    }
                }
            }
            resolved = Some(value);
            source = rung.get(&current_key);
            break;
        }
        let target = format!("@config.{current_key}");
        let is_still_forward =
            |v: &SExpression| matches!(v, SExpression::String(s) if s == &target);
        let from =
            |c: Option<&'a orbital_core_base::collections::IndexMap<String, ConfigField>>| {
                c.and_then(|c| c.get(&current_key))
                    .and_then(|f| f.default.as_ref().map(|d| (d, f)))
            };
        let mut value = resolved;
        if value.is_none_or(is_still_forward) {
            if let Some((v, f)) = from(self.orbital_config) { value = Some(v); source = Some(f); } else { value = None; }
        }
        if value.is_none_or(is_still_forward) {
            if let Some((v, f)) = from(self.upstream_orbital_config) { value = Some(v); source = Some(f); } else { value = None; }
        }
        if value.is_none_or(is_still_forward) {
            if let Some((v, f)) = from(self.upstream_schema_config) { value = Some(v); source = Some(f); } else { value = None; }
        }
        // Every nearer rung came up empty or self-forwarding — whatever the
        // app rung supplies next is ONLY reachable through it.
        let schema_only = value.is_none_or(is_still_forward);
        if schema_only {
            if let Some((v, f)) = from(self.schema_config) { value = Some(v); source = Some(f); } else { value = None; }
        }
        let value = value?;
        let source = source?;
        if is_still_forward(value) {
            return None;
        }
        Some(ForwardHit {
            value,
            source,
            target,
            schema_only,
        })
    }
}

/// `expr` with every `@config.<knob>` leaf the orbital's or the app's config
/// supplies replaced by its value; `None` when nothing changed.
pub(super) fn forwarded_expression(
    expr: &SExpression,
    orbital_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    schema_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
) -> Option<SExpression> {
    let rungs = ForwardRungs {
        embedder_chain: &[],
        orbital_config,
        upstream_orbital_config: None,
        upstream_schema_config: None,
        schema_config,
        keep: None,
    };
    substitute_nested_forwards(
        expr,
        &orbital_core_base::collections::IndexMap::default(),
        None,
        &rungs,
        &mut Vec::new(),
        &mut false,
    )
}

/// `expr` with every nested `@config.<knob>` leaf that `rungs` resolves
/// replaced by its value — `None` when nothing changed. A knob `own`
/// declares is the trait's own read and is never folded, except the knob
/// `resolving` itself: a field's default reading its own name cannot be a
/// live read of itself, so that name is the enclosing orbital's knob.
fn substitute_nested_forwards(
    expr: &SExpression,
    own: &orbital_core_base::collections::IndexMap<String, ConfigField>,
    resolving: Option<&str>,
    rungs: &ForwardRungs<'_>,
    tokens: &mut Vec<String>,
    schema_only: &mut bool,
) -> Option<SExpression> {
    match expr {
        SExpression::String(s) => {
            let knob = s.strip_prefix("@config.")?;
            if own.contains_key(knob) && resolving != Some(knob) {
                return None;
            }
            let hit = rungs.resolve(knob)?;
            tokens.push(hit.target);
            *schema_only |= hit.schema_only;
            Some(hit.value.clone())
        }
        SExpression::Array(items) => {
            let mut changed = false;
            let next: Vec<SExpression> = items
                .iter()
                .map(|item| {
                    match substitute_nested_forwards(item, own, resolving, rungs, tokens, schema_only) {
                        Some(v) => {
                            changed = true;
                            v
                        }
                        None => item.clone(),
                    }
                })
                .collect();
            changed.then_some(SExpression::Array(next.into()))
        }
        SExpression::Object(map) => {
            let mut changed = false;
            let next: orbital_core_base::schema::SObject = map
                .iter()
                .map(|(k, v)| {
                    match substitute_nested_forwards(v, own, resolving, rungs, tokens, schema_only) {
                        Some(nv) => {
                            changed = true;
                            (k.clone(), nv)
                        }
                        None => (k.clone(), v.clone()),
                    }
                })
                .collect();
            changed.then_some(SExpression::object(next))
        }
        SExpression::Null | SExpression::Bool(_) | SExpression::Number(_) => None,
    }
}

/// Scan a resolved trait's render trees (every SExpr inside transition effects
/// + guards, and tick effects + guards) for `@trait.<Sibling>` references.
///
/// Also scans every config-field DEFAULT value. A `@trait.<Sibling>` reference
/// can live inside a config-field's default render tree (e.g. std-browse's
/// `denseBodyContent`/`feedBodyContent` bodies, selected by a `browseLook`
/// guard) rather than directly in a transition effect. When the effect that
/// consumes such a field is still an unsubstituted `@config.<field>` binding
/// — as it is during a deferred import-load inline — the transition walk alone
/// misses those refs, so the siblings never get pulled into the intermediate
/// clone and dangle once a downstream consumer substitutes the binding.
/// Scanning config defaults makes sibling discovery independent of whether the
/// config binding has been substituted yet.
///
/// Returns names sorted alphabetically, not in encounter order: the walk
/// below visits `trait_def.config`'s HashMap values and recurses into
/// `SExpression::Object` maps (also HashMap-backed), so "encounter order" is
/// itself a hash-iteration artifact — a Vec built straight off it would
/// differ between runs of the same process. Collecting into a HashSet first
/// (still order-free) then sorting by name is the one canonical order this
/// set of names can carry; both call sites (the explicit-ref sibling-pull
/// worklist and its recursive nested-sibling walk) feed a deterministic
/// stack from it, so the resulting pull/append order into `orbital.traits`
/// is reproducible across runs. (Found pre-existing — this function and its
/// callers predate the orbital-import program; the auto-pulled render
/// siblings it discovers, e.g. std-browse's `MasterListView`/`DataGrid1`/
/// `DenseTableView` look variants, were already unordered before Stage A/B.)
pub(crate) fn sibling_trait_refs_of(
    links: &super::trait_facts::TraitLinks,
    alias: &str,
    source_trait_name: &str,
    ctx: &InlineContext,
    host_routes: &HashSet<(String, String)>,
) -> Vec<(String, bool)> {
    let out: HashSet<&str> = links.siblings.iter().map(String::as_str).collect();
    use orbital_core_base::payload_check::{resolve_event_ref, EventTarget};
    let mut receivers: HashSet<String> = HashSet::new();
    // A consumer route for this event out of the composed trait is the
    // receiver; pulling the upstream's own would handle it twice.
    let config_events: HashSet<&str> = links
        .config_events
        .iter()
        .filter(|event| !host_routes.contains(&(links.name.clone(), (*event).clone())))
        .map(String::as_str)
        .collect();
    if !config_events.is_empty() {
        if let Ok(entry) = ctx.get_entry(alias) {
            for orbital in entry.orbitals.iter() {
                if !orbital
                    .traits
                    .iter()
                    .any(|entry| entry.trait_name() == Some(source_trait_name))
                {
                    continue;
                }
                for candidate in &orbital.traits {
                    let Some(candidate) = orbital_core_eval::link::linked(&candidate) else {
                        continue;
                    };
                    let listens = candidate
                        .listens
                        .as_deref()
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    let depends = listens.iter().any(|listen| {
                        if !config_events.contains(listen.event.as_str()) {
                            return false;
                        }
                        match resolve_event_ref(listen.source.as_ref(), Some(&orbital.name), None) {
                            EventTarget::Any => true,
                            EventTarget::Trait { orbital: o, trait_name } => o == orbital.name && trait_name == source_trait_name,
                            EventTarget::Unresolved => false,
                        }
                    });
                    if depends {
                        receivers.insert(candidate.name.clone());
                    }
                }
            }
        }
    }
    let mut sorted: Vec<(String, bool)> = out
        .iter()
        .map(|name| (name.to_string(), false))
        .chain(
            receivers
                .into_iter()
                .filter(|name| !out.contains(name.as_str()))
                .map(|name| (name, true)),
        )
        .collect();
    sorted.sort();
    sorted
}

pub(crate) type InlinedTraits = (
    Vec<TraitReference>,
    orbital_core_base::collections::IndexMap<String, String>,
    Vec<EntityDefinition>,
    // Names of traits added by the auto-pull loop (siblings referenced via
    // `@trait.<Sibling>`). These keep their source name within an orbital so
    // the `@trait` ref resolves, but identical pulls in two orbitals collide
    // app-wide; `inline_schema` uniquifies those after all orbitals resolve.
    Vec<String>,
    // (owner final name, pulled event receiver final name)
    Vec<(String, String)>,
);

/// A pending sibling pull: (alias, sibling, rebind target, pulling parent,
/// owner, embedder atom's own entity).
type SiblingPull = (
    String,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    // pulled as an event receiver (mounted beside its owner), not a render sibling
    bool,
);

/// Inline trait references.
///
/// For each `TraitReference::Reference { ref, linkedEntity, config, .. }`,
/// this function resolves the imported `TraitDefinition`, applies any
/// `linkedEntity` (and, eventually, `config`) overrides via
/// `apply_overrides_to_trait`, and pushes a single
/// `TraitReference::Inline(merged_trait)` to the result. The downstream
/// `compose` and `resolve` phases only handle `TraitReference::Inline`, so
/// emitting a single merged Inline is what makes the override actually
/// reach the lowered OIR.
///
/// Phase 3.5.G.A.3 — Collision detection. After A.1 + A.2 produce the
/// merged `TraitDefinition` (with any `name` override applied), this
/// function tracks the resulting trait names in a `HashSet` and rejects
/// duplicates. The check covers three cases:
///
/// 1. Two `TraitReference::Reference` entries that both resolve to the same
///    upstream trait WITHOUT a `name` override on either: both end up with
///    the same `trait_def.name` (the upstream original) → collision.
/// 2. Two `Reference` entries where exactly one has a distinguishing `name`
///    override: the renamed one and the original-named one differ →
///    NO collision, both inlined.
/// 3. A literal `TraitReference::Inline` and a `Reference` that resolves
///    to the same name: also rejected as a collision.
///
/// On collision, the function returns
/// [`InlineError::DuplicateTraitName`] with the offending name and a
/// message that tells the molecule author exactly how to fix it: provide a
/// `name` override on at least one reference. The error fires AFTER the
/// rename has been applied, so users with two distinct `name` overrides
/// (e.g. `CartItemAddItem` and `CartItemEditItem`) are unaffected.
#[allow(clippy::too_many_arguments)]
fn inherit_embedder_dispatch(
    child: &mut TraitDefinition,
    traits: &[TraitReference],
    embedder: &str,
) {
    if child.dispatch.is_some() {
        return;
    }
    child.dispatch = traits.iter().find(|tr| !matches!(tr, TraitReference::Reference { .. }) && tr.trait_name() == Some(embedder)).and_then(orbital_core_eval::link::linked).and_then(|td| td.dispatch);
}

/// `(alias, entity)` pairs an explicit ref of the alias stays bound to. A sibling ref that rebinds such an
/// entity is its own instance, not a rename of the alias's entity: the ref that keeps it still names it.
pub(crate) fn alias_kept_entities(
    traits: &[TraitReference],
    ctx: &InlineContext,
) -> HashSet<(String, String)> {
    let mut kept = HashSet::new();
    for trait_ref in traits {
        let TraitReference::Reference {
            reference: Some(ref_str),
            ref_id,
            binding: TraitBinding { linked_entity, .. },
        } = trait_ref
        else {
            continue;
        };
        let Ok(ParsedReference::Trait { alias, name }) = parse_reference(ref_str) else {
            continue;
        };
        let Some(natural) = ctx.get_bound_entity_for_trait_orbital(&alias, &name, ref_id.as_deref()) else {
            continue;
        };
        if linked_entity.as_ref().is_none_or(|to| to == &natural.name) {
            kept.insert((alias, natural.name));
        }
    }
    kept
}

pub(crate) fn inline_traits(
    traits: &[TraitReference],
    ctx: &InlineContext,
    path_prefix: &str,
    // Consumer-scope entity name → id map, used to keep every rebound
    // `linkedEntity` name's dual-carry id sibling pointing at the consumer's
    // entity node (see `apply_overrides_to_trait`).
    entity_ids: &orbital_core_base::collections::IndexMap<String, String>,
    recorder: &mut Vec<ConfigProvenanceRecord>,
    // The two outer §4.5 config-forward rungs a pulled sibling's `@config.X`
    // falls through to when the embedder doesn't (yet) resolve it: this
    // orbital's own declared `config {}` (already final by the time this
    // runs — see `inline_orbital`), then the schema's app-level `config {}`.
    orbital_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    schema_config: Option<&orbital_core_base::collections::IndexMap<String, ConfigField>>,
    // §B4-R5: per-alias upstream app config, already folded with that
    // alias's `uses { config }` call-site override (`inline_orbital`'s
    // `alias_schema_configs`, built by the shared `fold_declared_config_override`
    // — one owner with `resolve_orbital_reference`'s own orbital-rung fold).
    // Consulted only by the `Alias.traits.X` trait-form reference arm, as
    // the outer of the two extra rungs a trait's own unresolved `@config.X`
    // default falls through to when the consumer's chain doesn't resolve it.
    alias_schema_configs: &orbital_core_base::collections::IndexMap<
        String,
        orbital_core_base::collections::IndexMap<String, ConfigField>,
    >,
) -> Result<InlinedTraits, InlineError> {
    let mut result = Vec::new();
    // Auxiliary entities surfaced by no-rebind sibling-pulls (see the pull loop).
    let mut pulled_aux_entities: Vec<EntityDefinition> = Vec::new();
    // Track every trait NAME that has already been pushed to `result`.
    // Names are unique across the orbital, so a second push of the same
    // name is a collision regardless of whether it came from a literal
    // Inline or a resolved Reference.
    let mut seen_names: HashSet<String> = HashSet::new();
    // Capture each `name:` override applied to a TraitReference so callers
    // (specifically `inline_orbital`) can propagate the rename through the
    // orbital's pages. Without this, `pages[].traits: [{ref: "OldName"}]`
    // entries become stale after the rename and fail validation with
    // `ORB_P_INVALID_TRAIT_REF`.
    let mut rename_map: orbital_core_base::collections::IndexMap<String, String> =
        orbital_core_base::collections::IndexMap::default();
    // Per-trait event renames applied at the call site (`events {OLD: NEW}`),
    // keyed by the trait's FINAL name. A pulled sibling's source-scoped listen
    // names the host's emit by its pre-rename name; Phase 9.5 chases the
    // listen through this map so the route survives the rename
    // (C-EVENTS-RENAME-MISSES-FETCH-EMIT-MAP's listener half).
    let mut event_renames_by_trait: orbital_core_base::collections::IndexMap<
        String,
        orbital_core_base::collections::IndexMap<String, String>,
    > = orbital_core_base::collections::IndexMap::default();
    // App atoms keep a hand-rolled main trait and embed a curated variation as
    // a SIBLING trait, referencing it inside the main trait's render-ui as the
    // string literal `@trait.<SiblingName>`. When an organism composes ONLY the
    // main trait via a trait ref, the sibling is never instantiated and the
    // `@trait.<SiblingName>` dangles (`ORB_BINDING_TRAIT_UNKNOWN`). For each
    // resolved Reference trait we record the source alias + the linkedEntity
    // rebind it used, so a post-pass can auto-instantiate any same-alias
    // siblings the cloned body references — applying the SAME rebind a
    // hand-written sibling ref would have, keeping the sibling's original name
    // so `@trait.<SiblingName>` resolves.
    // (alias, sibling name, linkedEntity rebind, PULLING PARENT's final name,
    // OWNER's final name, the embedder atom's own entity the rebind replaces).
    // The parent name lets a name collision rewrite exactly that parent's
    // `@trait.<Sibling>` tokens to the disambiguated pull name; the owner is the
    // top-level consumer trait that started the chain, and is the unit a pulled
    // sibling belongs to (see `pulled_as` below).
    let mut sibling_pull_work: Vec<SiblingPull> = Vec::new();
    // (source trait, event) every consumer-declared trait of this orbital already
    // routes: the consumer's own receiver for that event (see the receiver pull).
    let host_routes: HashSet<(String, String)> = traits
        .iter()
        .flat_map(|entry| {
            let linked = orbital_core_eval::link::linked(&entry);
            let listens = match entry {
                TraitReference::Inline(_) | TraitReference::Bound { .. } => linked
                    .as_ref()
                    .and_then(|def| def.listens.as_deref())
                    .map(Vec::as_slice)
                    .unwrap_or_default(),
                TraitReference::Reference { binding, .. } => binding.listens.as_deref().unwrap_or_default(),
            };
            listens
                .iter()
                .filter_map(|listen| match &listen.source {
                    Some(orbital_core_base::schema::ListenSource::Trait { trait_name, .. }) => {
                        Some((trait_name.clone(), listen.event.to_string()))
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect();
    // (owner final name, receiver final name): a pulled event receiver is mounted
    // on every page that mounts the owner it serves.
    let mut receiver_mounts: Vec<(String, String)> = Vec::new();
    // Explicitly declared Reference instances keyed by (alias, SOURCE trait
    // name, linkedEntity rebind) → final (post-`name`-override) name. A
    // sibling pull that matches one of these keys is satisfied by the
    // explicit composition — regardless of the local name the consumer chose
    // — so the pull is suppressed and the owner's `@trait.<Source>` tokens
    // are rewritten to the explicit instance. This is what makes one atom
    // rebindable N times in one orbital (N entities, N explicit transport
    // rebinds, each owning its entity's companion slot).
    let mut explicit_ref_instances: HashMap<(String, String, Option<String>), String> =
        HashMap::new();
    // Per-owner source-name → final-name map for the traits materialised under
    // that owner: the owner itself (keyed by the atom's original trait name) plus
    // every sibling pulled for it. A pulled copy's source-scoped `listens` names
    // its host and co-siblings by their ATOM names; resolving them through the
    // orbital-wide `rename_map` cannot work once one atom is bound twice, because
    // that map holds one entry per source name.
    let mut owner_subs: orbital_core_base::collections::IndexMap<
        String,
        orbital_core_base::collections::IndexMap<String, String>,
    > = orbital_core_base::collections::IndexMap::default();
    // Pulled sibling final name → the owner it was materialised for.
    let mut pulled_owner: orbital_core_base::collections::IndexMap<String, String> =
        orbital_core_base::collections::IndexMap::default();
    // §B4-R2: the "who embeds whom" graph over THIS orbital's pre-resolution
    // `traits` list — built once, up front, since it reads the untouched
    // `traits` slice, not `result`. Used below to resolve a `Reference`
    // entry's own call-site `config` when THAT override value is itself a
    // `@config.<knob>` forward (the JSX-hoisted top-level `ref:` shape,
    // e.g. `InlineTypographyRender4.config.content = "@config.title"`) —
    // distinct from `forwarded_sibling_config`/`parent_of` below, which
    // resolves a PULLED SIBLING's own declared config and is keyed by names
    // only known once the pull loop discovers them.
    let embed_graph = crate::phases::embed_graph::EmbedGraph::build(traits);

    // C1-R2 item 2 (std-wiki TS2552): a rename established by ONE explicit
    // pull's `linked_entity` override (`trait WikiHistory = PageAtom.traits.
    // WikiHistory -> WikiRevision`, whose ATOM-LOCAL name was
    // `WikiPageRevision`) is invisible to a SIBLING pull from the SAME alias
    // (`trait WikiRevisionCapture = PageAtom.traits.WikiRevisionCapture ->
    // WikiPage`) whose own `linked_entity` override targets something else
    // entirely — `apply_overrides_to_trait` only ever sees ONE pull's OWN
    // delta, never another pull's. But `WikiRevisionCapture`'s body carries a
    // SECONDARY, positional (non-`@entity`) reference to that SAME
    // atom-local name (`persist create WikiPageRevision {…}`), which no
    // rebind of ITS OWN ever touches. Collected here, once, from every
    // explicit `Alias.traits.X -> Y` pull in this orbital's `traits` list:
    // `(alias, atom_local_name) -> override_name`. Applied below, per pull,
    // as an EXTRA substitution alongside that pull's own `entity_subs` —
    // scoped to the SAME alias, so it only ever fires on a token this
    // orbital's own authoring already established a rebind for.
    let mut alias_entity_renames: orbital_core_base::collections::IndexMap<
        String,
        orbital_core_base::collections::IndexMap<String, String>,
    > = orbital_core_base::collections::IndexMap::default();
    let kept_entities = alias_kept_entities(traits, ctx);
    for trait_ref in traits {
        let TraitReference::Reference {
            reference: Some(ref_str),
            binding:
                TraitBinding {
                    linked_entity: Some(new_entity),
                    ..
                },
            ..
        } = trait_ref
        else {
            continue;
        };
        let Ok(ParsedReference::Trait { alias, name }) = parse_reference(ref_str) else {
            continue;
        };
        let Some(atom_def) = ctx.get_trait(&alias, &name).ok().and_then(|tr| orbital_core_eval::link::linked(&tr)) else {
            continue;
        };
        if let Some(atom_local) = atom_def.linked_entity.clone() {
            if &atom_local != new_entity && !kept_entities.contains(&(alias.clone(), atom_local.clone())) {
                alias_entity_renames
                    .entry(alias)
                    .or_default()
                    .entry(atom_local)
                    .or_insert_with(|| new_entity.clone());
            }
        }
    }

    for (idx, trait_ref) in traits.iter().enumerate() {
        let trait_path = format!("{path_prefix}.traits[{idx}]");
        match trait_ref {
            TraitReference::Inline(trait_def) => {
                if !seen_names.insert(trait_def.name.clone()) {
                    return Err(InlineError::DuplicateTraitName {
                        name: trait_def.name.clone(),
                        path: trait_path,
                    });
                }
                // Atom-scope config-default substitution. When an inline
                // trait carries `@config.X` bindings (e.g. `limit:
                // @config.pageSize`) and is compiled standalone (no import
                // call site supplying overrides), the codegen path emits
                // `Number(undefined)` for those bindings — see codegen/guard.rs
                // OirBindingRoot::Config which assumes the inline phase has
                // already substituted every @config.X with a literal.
                //
                // Only do this when the orbital is NOT being loaded as an
                // import for a downstream consumer (`ctx.defer_config_subst`).
                // On an import load, folding here would substitute `@config.X`
                // with this atom's OWN declared default BEFORE the consumer's
                // `apply_overrides_to_trait` pass (which runs afterwards on the
                // caller's `TraitReference`) can apply the consumer's override
                // — permanently clobbering the override for any knob that has a
                // declared default. That is the guard-fold bug: a guard
                // `["=", "@config.browseLook", "dense"]` was baked to the atom
                // default `["=", "table", "dense"]` instead of the consumer
                // override `["=", "dense", "dense"]`. Deferring leaves
                // `@config.X` live so the override substitution reaches it; the
                // consumer's own top-level resolution (Reference arm / sibling
                // pull, both defer=false) then folds it to the effective value.
                if ctx.defer_config_subst || trait_def.config.is_none() {
                    result.push(TraitReference::Inline(Arc::clone(trait_def)));
                    continue;
                }
                let mut td = TraitDefinition::clone(trait_def);
                if !ctx.defer_config_subst {
                    // §157 `config-knobs`, §12 three-level chain: a top-level
                    // inline trait (declared directly in the orbital, not
                    // pulled via `uses`) has no embedder, so its OWN declared
                    // config defaults that are themselves a whole-string
                    // `@config.<knob>` forward (`label: string = @config.title`)
                    // are never chased by the sibling-pull machinery below —
                    // resolve them here, one rung out, against THIS orbital's
                    // (then the app's) config, the same two outer rungs a
                    // pulled sibling's forward already falls through to.
                    // Collapsed fields get `forwarded_from` stamped (same
                    // provenance contract `ORB_O_CONFIG_DEAD_KNOB` reads) and
                    // land in `td.config` BEFORE `apply_inline_config_defaults`
                    // folds every `@config.<knob>` occurrence in this trait's
                    // own transitions/ticks, so a render-ui prop referencing
                    // the knob bakes the resolved value, not the forward token.
                    if let Some(resolved) = forwarded_sibling_config_from(
                        td.config.as_ref(),
                        &[],
                        orbital_config,
                        None,
                        None,
                        schema_config,
                    ) {
                        let cfg = td
                            .config
                            .get_or_insert_with(orbital_core_base::collections::IndexMap::default);
                        for (key, field) in resolved {
                            cfg.insert(key, field);
                        }
                    }
                    let outcome = apply_inline_config_defaults(&mut td);
                    recorder.extend(outcome.provenance);
                    ctx.gated_os_uses.borrow_mut().absorb(outcome.gated_os_uses);
                }
                result.push(TraitReference::Inline(Arc::new(td)));
            }
            TraitReference::Reference {
                reference,
                ref_id,
                binding:
                    TraitBinding {
                        id: decl_id,
                        name: name_override,
                        linked_entity,
                        config,
                        events: events_override,
                        fields: fields_override,
                        listens: listens_override,
                        emits_scope: emits_scope_override,
                        type_args: type_args_override,
                        dispatch: call_site_dispatch,
                        ..
                    },
            } => {
                if let Some(ref_str) = reference {
                    let parsed = parse_reference(ref_str)?;
                    match parsed {
                        ParsedReference::Trait { alias, name } => {
                            // V4: prefer the ref's dual-carry `ref_id` when
                            // present — resolves to the same node the name
                            // path would, but disambiguates same-named
                            // traits across orbitals. Falls back to the
                            // name-based `get_trait` unchanged.
                            let inlined = match ref_id
                                .as_deref()
                                .and_then(|rid| ctx.get_trait_by_ref_id(&alias, rid))
                            {
                                Some(t) => t,
                                None => ctx.get_trait(&alias, &name)?,
                            };
                            let declared = inlined.clone();
                            // STUDIO-1: capture provenance BEFORE override
                            // application. `source_label` is the imported
                            // behavior's human-readable name (set by
                            // `add_alias_multi`). `source_entity_def` is
                            // the entity from the orbital that owns this
                            // trait — already plumbed for the auto-merge
                            // path, reused here so the client-side mock
                            // generator (STUDIO-2) can produce rows for
                            // the trait's linkedEntity without walking
                            // the import graph at runtime.
                            let source_label = ctx.get_entry(&alias)?.source_label.clone();
                            // §52: the trait's TRUE source entity is the one
                            // its own `->` binding names — for a source trait
                            // bound to a source aux entity, the owning
                            // orbital's slot-0 primary is the wrong answer
                            // (spurious/suppressed rebind verdicts downstream).
                            let source_entity_def = ctx.get_bound_entity_for_trait_orbital(
                                &alias,
                                &name,
                                ref_id.as_deref(),
                            );
                            // A use whose target is itself a shared use reads the trait that use stands for, so the
                            // caller's own name, id and overrides apply to it like to any other.
                            let inlined = ctx.linked_use(&alias, inlined)?;
                            let source_origin = match &inlined {
                                TraitReference::Inline(td) => ctx.trait_origin(td, &alias),
                                _ => None,
                            };
                            let provenance = source_behavior_of(&source_label, &alias, &name)?;
                            match inlined {
                                TraitReference::Inline(trait_def) => {
                                    let source_facts = ctx.trait_facts(&alias, &trait_def);
                                    let upstream_declaration = match ctx.collect_references {
                                        true => match ctx.linked_use(&alias, declared.clone())? {
                                            TraitReference::Inline(definition) => Some(definition),
                                            _ => None,
                                        },
                                        false => None,
                                    };
                                    let pristine = Arc::clone(&trait_def);
                                    let mut body_touched = false;
                                    let mut config_forwarded = false;
                                    let mut trait_def = Arc::unwrap_or_clone(trait_def);
                                    if let Some(definition) = upstream_declaration {
                                        let entry = ctx.get_entry(&alias)?;
                                        let file = entry.source_path.clone().ok_or_else(|| {
                                            InlineError::ReferenceFileUnknown(
                                                entry.source_label.clone(),
                                            )
                                        })?;
                                        let import = entry.import_key.clone().ok_or_else(|| {
                                            InlineError::ReferenceFileUnknown(
                                                entry.source_label.clone(),
                                            )
                                        })?;
                                        let (orbital, index) = entry
                                            .orbitals
                                            .iter()
                                            .enumerate()
                                            .find_map(|(oi, o)| {
                                                o.traits.iter().position(|t| super::context::same_use(t, &declared)).map(|ti| (oi, ti))
                                            })
                                            .ok_or_else(|| InlineError::TraitNotFound(name.clone(), entry.source_label.clone()))?;
                                        let declaration = super::TraitDeclaration::new(
                                            definition,
                                            std::rc::Rc::clone(&entry.orbitals),
                                            orbital,
                                            index,
                                            file,
                                            import,
                                        );
                                        ctx.reference_pairs.borrow_mut().push(
                                            super::ReferencePair {
                                                kind: super::ReferenceKind::Trait,
                                                alias: alias.clone(),
                                                name: name.clone(),
                                                path: trait_path.clone(),
                                                call_site: super::ReferenceCallSite::Trait(
                                                    trait_ref.clone(),
                                                ),
                                                declaration: super::ReferenceDeclaration::Trait(
                                                    declaration,
                                                ),
                                            },
                                        );
                                    }
                                    // Carry the CONSUMER's declaration id onto
                                    // the resolved trait. `Reference.id` is the
                                    // "V4 LOCAL DECLARATION id — the identity of
                                    // this trait AS DECLARED in its orbital";
                                    // after inlining, this clone IS that
                                    // declaration in the consumer's schema, so it
                                    // is the node that must carry the id.
                                    //
                                    // Keeping the SOURCE atom's id instead left
                                    // the consumer's ledger row carried by
                                    // nothing — one `ORB_ID_LEDGER_ORPHAN` per
                                    // newly-composed trait reference (reproduced
                                    // by adding a single ref to an otherwise
                                    // clean std-retail-pos). Source identity is
                                    // not lost: `source_behavior` records the
                                    // behavior/alias/original name, and the
                                    // reference's `ref_id` addressed the source
                                    // node during resolution.
                                    if let Some(decl) = decl_id.as_ref() {
                                        trait_def.id = Some(decl.clone());
                                    }
                                    ctx.record_composed_trait_origin(&trait_def, source_origin);
                                    // Apply name / linkedEntity / events /
                                    // config overrides to the cloned trait
                                    // so the single Inline pushed below
                                    // carries the caller's intent
                                    // end-to-end.
                                    // Capture the original trait name (the
                                    // ref's `name` segment, BEFORE override)
                                    // so the rename map below records the
                                    // before/after pair when a `name:`
                                    // override is supplied.
                                    let original_name = trait_def.name.clone();
                                    // §B4-R2 (C-CONFIG-DANGLING-REF-NO-VALIDATE's
                                    // third composition shape): this entry's
                                    // OWN call-site `config` may itself be a
                                    // whole-string `@config.<knob>` forward —
                                    // JSX-hoisted top-level `ref:` entries
                                    // publish their forward as the override
                                    // value directly (`InlineTypographyRender4
                                    // .config.content = "@config.title"`)
                                    // rather than as a declared default on
                                    // their own atom, so neither the sibling-
                                    // auto-pull path below nor the atom's own
                                    // `apply_inline_config_defaults` ever
                                    // sees it. Resolve through the SAME
                                    // embedder-chain walk the validator
                                    // judges reachability over, BEFORE
                                    // `apply_overrides_to_trait` bakes the
                                    // raw token into the trait body. An
                                    // import load defers — the consumer's own
                                    // resolution (this same arm, running
                                    // again with `defer_config_subst=false`
                                    // at the top-level target) resolves it
                                    // later, same as every other config fold
                                    // in this function.
                                    let mut effective_ref_config: orbital_core_base::collections::IndexMap<String, ConfigField> =
                                        config.clone().unwrap_or_default();
                                    if !ctx.defer_config_subst {
                                        let entry_key = name_override.as_deref().unwrap_or("");
                                        let embedder_chain = embed_graph.embedder_chain(entry_key);
                                        if let Some(resolved) = forwarded_sibling_config_from(
                                            config.as_ref(),
                                            &embedder_chain,
                                            orbital_config,
                                            None,
                                            None,
                                            schema_config,
                                        ) {
                                            effective_ref_config.extend(resolved);
                                        }
                                        // §B4-R5: the trait fetched from `ctx.get_trait`
                                        // above may itself carry an unresolved
                                        // `@config.<knob>` forward on ITS OWN declared
                                        // config — a knob native to the orbital that
                                        // DECLARES the trait (e.g. an orbital-level knob
                                        // like `TimesheetPanelOrbital.config.browseColumns`
                                        // forwarded by its inline `TimesheetBrowseList.
                                        // config.columns`), left raw because the recursive
                                        // import load that produced this trait deferred
                                        // substitution for exactly this consumer's benefit.
                                        // A trait-form reference (`Alias.traits.X`) has no
                                        // equivalent to `resolve_orbital_reference`'s own
                                        // re-inline against the upstream orbital's config,
                                        // so without this the forward is judged only
                                        // against the CONSUMER's rungs and never resolves —
                                        // the validator then reports a knob no trait in the
                                        // referrer chain declares (C-TRAIT-REF-CONFIG-
                                        // FORWARD-WRONG-RUNG). Same chain as above, plus the
                                        // two rungs only this call site needs: the orbital
                                        // that actually owns the trait, then that alias's
                                        // app config folded with any `uses { config }`
                                        // override — the SAME chain the knob would have
                                        // resolved through inside its own home file. The
                                        // consumer's embedders/orbital rungs are still tried
                                        // FIRST, so a consumer override of the same knob
                                        // name still wins.
                                        if let Some(resolved) = forwarded_sibling_config_from(
                                            trait_def.config.as_ref(),
                                            &embedder_chain,
                                            orbital_config,
                                            ctx.get_orbital_config_for_trait(
                                                &alias,
                                                &name,
                                                ref_id.as_deref(),
                                            )
                                            .as_ref(),
                                            alias_schema_configs.get(&alias),
                                            schema_config,
                                        ) {
                                            config_forwarded = true;
                                            let cfg = trait_def.config.get_or_insert_with(
                                                orbital_core_base::collections::IndexMap::default,
                                            );
                                            for (k, v) in resolved {
                                                cfg.insert(k, v);
                                            }
                                        }
                                    } else {
                                        // An import load still fixes the forwards this file can
                                        // never override: a knob found in neither its embedders nor
                                        // its own orbital config resolves first at the trait's home
                                        // rungs on every path, so its importer could not reach it.
                                        let entry_key = name_override.as_deref().unwrap_or("");
                                        let embedder_chain = embed_graph.embedder_chain(entry_key);
                                        let overridable = |knob: &str| {
                                            embedder_chain.iter().any(|c| c.contains_key(knob))
                                                || orbital_config
                                                    .is_some_and(|c| c.contains_key(knob))
                                        };
                                        if let Some(resolved) = forwarded_sibling_config_keeping(
                                            trait_def.config.as_ref(),
                                            &[],
                                            None,
                                            ctx.get_orbital_config_for_trait(
                                                &alias,
                                                &name,
                                                ref_id.as_deref(),
                                            )
                                            .as_ref(),
                                            alias_schema_configs.get(&alias),
                                            None,
                                            None,
                                            Some(&overridable),
                                        ) {
                                            body_touched = true;
                                            let cfg = trait_def.config.get_or_insert_with(
                                                orbital_core_base::collections::IndexMap::default,
                                            );
                                            for (k, v) in resolved {
                                                cfg.insert(k, v);
                                            }
                                        }
                                    }
                                    let ref_config_arg = (!effective_ref_config.is_empty())
                                        .then_some(&effective_ref_config);
                                    let source_linked_entity = trait_def.linked_entity.clone();
                                    let declared_types = ctx.get_types_for_trait_orbital(&alias, &name, ref_id.as_deref());
                                    let local_types = ctx.local_types_for_trait_orbital(&alias, &name, ref_id.as_deref());
                                    let alias_subs = alias_entity_renames.get(&alias).filter(|subs| !subs.is_empty());
                                    let binding = TraitBinding {
                                        name: name_override.clone(),
                                        entities: alias_subs.map(|subs| {
                                            subs.iter()
                                                .filter_map(|(from, to)| {
                                                    Some((NonEmptyText::new(from.clone()).ok()?, NonEmptyText::new(to.clone()).ok()?))
                                                })
                                                .collect()
                                        }),
                                        linked_entity: linked_entity.clone(),
                                        config: ref_config_arg.cloned(),
                                        events: events_override.clone(),
                                        fields: fields_override.clone(),
                                        listens: listens_override.clone(),
                                        emits_scope: emits_scope_override.clone(),
                                        type_args: type_args_override.clone(),
                                        dispatch: *call_site_dispatch,
                                        source_behavior: Some(provenance),
                                        bake: (!ctx.defer_config_subst).then_some(true),
                                        source_entity_definition: source_entity_def.map(|mut entity| {
                                            if let Some(local) = &local_types {
                                                local.entity(&mut entity);
                                            }
                                            Arc::new(entity)
                                        }),
                                        ..TraitBinding::default()
                                    };
                                    let mut after_overrides = |trait_def: &mut TraitDefinition| {
                                        if let Some(local) = &local_types {
                                            local.trait_definition(trait_def);
                                        }
                                    };
                                    let gate = if body_touched {
                                        Err(ShareRefusal::BodyTouched)
                                    } else if config_forwarded {
                                        Err(ShareRefusal::ConfigForwardTopLevel)
                                    } else if local_types.as_ref().is_some_and(|local| local.trait_needs_qualify(&pristine)) {
                                        Err(ShareRefusal::LocalTypes)
                                    } else {
                                        Ok(())
                                    };
                                    let bound_binding = gate
                                        .inspect_err(|reason| record_refusal("bind_gate", *reason))
                                        .and_then(|()| {
                                            bind_deferred_use(
                                                &pristine,
                                                TraitBinding { id: decl_id.clone(), ..binding.clone() },
                                                entity_ids,
                                            )
                                        })
                                        .ok();
                                    let (use_name, links, use_reference, outcome) = match bound_binding {
                                        Some(bound_binding) => {
                                            let mut outcome = override_outcome(&pristine, &bound_binding, Some(&declared_types))?;
                                            let baked = if bound_binding.bake == Some(true) {
                                                let (linked, bake_outcome) = instantiate_outcome(&pristine, &bound_binding)
                                                    .map_err(orbital_core_eval::link::overrides::LinkError::from)?;
                                                outcome = bake_outcome;
                                                Some(linked)
                                            } else {
                                                None
                                            };
                                            #[cfg(debug_assertions)]
                                            {
                                                let mut legacy_body = (*pristine).clone();
                                                if let Some(decl) = decl_id.as_ref() {
                                                    legacy_body.id = Some(decl.clone());
                                                }
                                                let mut keep = |_: &mut TraitDefinition| {};
                                                let (expected, _) = instantiate_in(
                                                    Arc::new(legacy_body),
                                                    &bound_binding,
                                                    &mut InstantiateContext {
                                                        entity_ids,
                                                        defer_config_subst: ctx.defer_config_subst,
                                                        declared_types: Some(&declared_types),
                                                        after_overrides: &mut keep,
                                                    },
                                                )?;
                                                let actual = instantiate(&pristine, &bound_binding)
                                                    .unwrap_or_else(|error| panic!("bound use of trait `{}` refused: {error:?}", pristine.name));
                                                let expected = serde_json::to_value(&*expected).expect("trait serializes");
                                                let actual = serde_json::to_value(&*actual).expect("trait serializes");
                                                if let Some(path) = first_json_difference(&expected, &actual, "") {
                                                    panic!(
                                                        "bound use of trait `{}` differs from its copy at `{path}`",
                                                        pristine.name
                                                    );
                                                }
                                            }
                                            let use_name = bound_binding.name.clone().unwrap_or_else(|| pristine.name.clone());
                                            let links = if let Some(linked) = &baked {
                                                links_after_overrides(linked, &source_facts, ref_config_arg.is_some())
                                            } else if ref_config_arg.is_none()
                                                && pristine.config.as_ref().is_none_or(|c| c.is_empty())
                                            {
                                                let mut links = super::trait_facts::TraitLinks::with_siblings(
                                                    &pristine,
                                                    source_facts.links.siblings.clone(),
                                                );
                                                links.name = use_name.clone();
                                                links
                                            } else {
                                                let folded = instantiate(
                                                    &pristine,
                                                    &TraitBinding {
                                                        name: bound_binding.name.clone(),
                                                        config: bound_binding.config.clone(),
                                                        ..TraitBinding::default()
                                                    },
                                                )
                                                .map_err(orbital_core_eval::link::overrides::LinkError::from)?;
                                                super::trait_facts::TraitLinks::of(&folded)
                                            };
                                            let reference = TraitReference::Bound {
                                                body: Arc::clone(&pristine),
                                                binding: Arc::new(bound_binding),
                                            };
                                            (use_name, links, reference, outcome)
                                        }
                                        None => {
                                            let (linked_def, outcome) = instantiate_in(
                                                Arc::new(trait_def),
                                                &binding,
                                                &mut InstantiateContext {
                                                    entity_ids,
                                                    defer_config_subst: ctx.defer_config_subst,
                                                    declared_types: Some(&declared_types),
                                                    after_overrides: &mut after_overrides,
                                                },
                                            )?;
                                            let links = links_after_overrides(&linked_def, &source_facts, ref_config_arg.is_some());
                                            (linked_def.name.clone(), links, TraitReference::Inline(linked_def), outcome)
                                        }
                                    };
                                    recorder.extend(outcome.provenance);
                                    ctx.gated_os_uses.borrow_mut().absorb(outcome.gated_os_uses);
                                    ctx.knob_reads.borrow_mut().extend(
                                        outcome.knob_reads.into_iter().map(|read| (use_name.clone(), read)),
                                    );
                                    owner_subs
                                        .entry(use_name.clone())
                                        .or_default()
                                        .insert(original_name.clone(), use_name.clone());
                                    if use_name != original_name {
                                        rename_map.insert(original_name, use_name.clone());
                                    }
                                    if let Some(evmap) = events_override.as_ref() {
                                        let pruned: orbital_core_base::collections::IndexMap<
                                            String,
                                            String,
                                        > = evmap
                                            .iter()
                                            .filter(|(from, to)| {
                                                from != to && !from.is_empty() && !to.is_empty()
                                            })
                                            .map(|(from, to)| (from.to_string(), to.to_string()))
                                            .collect();
                                        if !pruned.is_empty() {
                                            event_renames_by_trait
                                                .insert(use_name.clone(), pruned);
                                        }
                                    }
                                    // Collision check happens AFTER
                                    // override application so
                                    // post-rename names are what we
                                    // compare. Two references with
                                    // distinct `name` overrides will
                                    // never collide here.
                                    if !seen_names.insert(use_name.clone()) {
                                        return Err(InlineError::DuplicateTraitName {
                                            name: use_name.clone(),
                                            path: trait_path.clone(),
                                        });
                                    }
                                    // Register this explicit composition so a
                                    // sibling pull targeting the same (alias,
                                    // source trait, entity) resolves to it
                                    // instead of materialising a duplicate
                                    // companion — the local name is free.
                                    // An instance that stays on the entity its source already
                                    // binds is one instance however a pull spells that entity:
                                    // unwritten, or written out.
                                    let stays_on_source_entity = linked_entity.is_none()
                                        || linked_entity.as_ref() == source_linked_entity.as_ref();
                                    let mut instance_keys =
                                        vec![(alias.clone(), name.clone(), linked_entity.clone())];
                                    if stays_on_source_entity {
                                        instance_keys.push((alias.clone(), name.clone(), None));
                                        instance_keys.push((
                                            alias.clone(),
                                            name.clone(),
                                            source_linked_entity.clone(),
                                        ));
                                    }
                                    for key in instance_keys {
                                        explicit_ref_instances.insert(key, use_name.clone());
                                    }
                                    // Record this resolved ref so the sibling-pull
                                    // pass below can instantiate any same-alias
                                    // `@trait.X` siblings its body references,
                                    // rebinding them with the SAME linkedEntity.
                                    for (sibling, receiver) in
                                        sibling_trait_refs_of(&links, &alias, &name, ctx, &host_routes)
                                    {
                                        sibling_pull_work.push((
                                            alias.clone(),
                                            sibling,
                                            linked_entity.clone(),
                                            use_name.clone(),
                                            use_name.clone(),
                                            source_linked_entity.clone(),
                                            receiver,
                                        ));
                                    }
                                    result.push(use_reference);
                                }
                                other => {
                                    // Defensive: `ctx.get_trait` is
                                    // expected to return Inline. If it
                                    // returns a Reference (e.g. the
                                    // imported orbital had not been
                                    // inlined yet), pass it through
                                    // unchanged so a later pass can
                                    // resolve it. We still record the
                                    // name (via `trait_name()`) so a
                                    // subsequent collision against the
                                    // same name is rejected.
                                    if let Some(name) = other.trait_name() {
                                        if !seen_names.insert(name.to_string()) {
                                            return Err(InlineError::DuplicateTraitName {
                                                name: name.to_string(),
                                                path: trait_path.clone(),
                                            });
                                        }
                                    }
                                    result.push(other);
                                }
                            }
                        }
                        _ => return Err(InlineError::InvalidReference(ref_str.clone())),
                    }
                } else {
                    // No reference string, keep as-is (named trait
                    // reference). Track the name if available so a
                    // collision against an Inline or a resolved
                    // Reference with the same name is still rejected.
                    if let Some(name) = trait_ref.trait_name() {
                        if !seen_names.insert(name.to_string()) {
                            return Err(InlineError::DuplicateTraitName {
                                name: name.to_string(),
                                path: trait_path.clone(),
                            });
                        }
                    }
                    result.push(trait_ref.clone());
                }
            }
            TraitReference::Bound { .. } => {
                if let Some(name) = trait_ref.trait_name() {
                    if !seen_names.insert(name.to_string()) {
                        return Err(InlineError::DuplicateTraitName {
                            name: name.to_string(),
                            path: trait_path.clone(),
                        });
                    }
                }
                result.push(trait_ref.clone());
            }
        }
    }

    // Sibling-trait auto-pull. Process the worklist gathered above: for each
    // `@trait.<Sibling>` a resolved trait references, instantiate the sibling
    // from the SAME source alias if it isn't already present in the consumer,
    // applying the SAME linkedEntity rebind the parent ref used. The pulled
    // sibling KEEPS its original name (so `@trait.<Sibling>` still resolves)
    // and gets NO page. Recurse: a pulled sibling's body may reference further
    // siblings. `visited` guards against cycles; `seen_names` dedups against
    // traits the consumer already declares (explicit composition) and against
    // siblings already pulled.
    let mut pulled_names: Vec<String> = Vec::new();
    {
        let mut worklist = sibling_pull_work;
        let mut visited: HashSet<(String, String, String)> = HashSet::new();
        // Final name each pulled sibling landed under, keyed by (alias, source
        // name, OWNER). Inline chrome names are numbered PER SOURCE ATOM
        // (`InlineButtonRender26` exists in many atoms), so a name-only dedup
        // silently binds the second atom's parent tree to the FIRST atom's
        // trait (cross-atom capture — the std-finance-tracker Charge button
        // firing REPRINT_RECEIPT). The owner is in the key because a sibling is
        // materialised PER EMBEDDER, not per atom: two rebinds of one atom in one
        // orbital (`ChannelRail -> Channel` and `ChatThread -> ChatMessage`, both
        // `std-browse`) carry different entity rebinds, different call-site
        // config, and different hosts to listen to, so one shared copy can only
        // serve one of them. Collisions pull under an owner-prefixed name and
        // rewrite the pulling parent's tokens; owner names are unique within the
        // orbital, so the prefixed name is unique by construction. This subsumes
        // the cross-ALIAS case — an owner pulls from exactly one alias.
        let mut pulled_as: HashMap<(String, String, String), String> = HashMap::new();
        // Pulled sibling final name → its own pulling parent's final name —
        // the embedder chain `forwarded_sibling_config` walks to resolve a
        // forward hoisted through several layers of pulled chrome (see its
        // doc comment). Recorded once per pull, right after `final_name` is
        // known, alongside `pulled_as`/`pulled_owner` below.
        let mut parent_of: orbital_core_base::collections::IndexMap<String, String> =
            orbital_core_base::collections::IndexMap::default();
        // Consumer-declared names (explicit composition) keep first-wins skip.
        let consumer_declared: HashSet<String> = seen_names.clone();
        // Provenance of each consumer-declared trait, for the skip's gate
        // below: a pull is satisfied by a consumer trait only when that trait
        // is an instance of the SAME source trait (alias + original name). A
        // name-only match is coincidence — L1 numbers generated inline chrome
        // per FILE (`InlineStackRender8` exists in most atoms AND in any
        // consumer whose own markup reaches eight stacks), and skipping on the
        // name alone binds the pulled body's `@trait.<Sibling>` tokens to the
        // consumer's unrelated trait: a phantom `ORB_BINDING_TRAIT_CYCLE` when
        // the consumer's copy embeds the pulling parent, a silently vanished
        // affordance when the atom's copy carried the behavior (both measured,
        // std-devops-dashboard / std-marketing-campaign single-orbital drafts).
        let consumer_declared_provenance: HashMap<String, (String, String)> = result
            .iter()
            .filter_map(|tr| {
                orbital_core_eval::link::linked(tr).and_then(|td| {
                    td.source_behavior
                        .as_ref()
                        .map(|sb| (td.name.clone(), (sb.alias.to_string(), sb.original_name.to_string())))
                })
            })
            .collect();
        // Rewrite one parent's `@trait.<from>` tokens to the disambiguated
        // name, scoped to that parent only (never schema-wide).
        let rewrite_parent =
            |result: &mut Vec<TraitReference>, parent: &str, from: &str, to: &str| -> Result<(), InlineError> {
                let subs: orbital_core_base::collections::IndexMap<String, String> =
                    <orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
                        from.to_string(),
                        to.to_string(),
                    )]);
                for tr in result.iter_mut() {
                    match tr {
                        TraitReference::Inline(_) | TraitReference::Bound { .. } => edit_linked(tr, |td| {
                            if td.name == parent {
                                rewrite_trait_embed_tokens(Arc::make_mut(td), &subs);
                            }
                        })?,
                        TraitReference::Reference { .. } => {}
                    }
                }
                Ok(())
            };
        while let Some((
            alias,
            sibling_name,
            linked_entity,
            parent_name,
            owner,
            rebind_from,
            receiver,
        )) = worklist.pop()
        {
            // An explicit Reference to this same source trait, rebound to the
            // SAME entity, satisfies the pull no matter what local name the
            // consumer gave it — rewrite the pulling parent's `@trait.<Source>`
            // tokens to the explicit instance and materialise nothing. This is
            // the multi-instance case: N rebinds of one atom in one orbital,
            // each pair (transport + sim) sharing one entity under free names.
            if let Some(explicit_final) = explicit_ref_instances.get(&(
                alias.clone(),
                sibling_name.clone(),
                linked_entity.clone(),
            )) {
                if explicit_final != &sibling_name {
                    rewrite_parent(&mut result, &parent_name, &sibling_name, explicit_final)?;
                }
                owner_subs
                    .entry(owner.clone())
                    .or_default()
                    .insert(sibling_name.clone(), explicit_final.clone());
                continue;
            }
            // Resolve where this (alias, sibling, owner) should land.
            let mut final_name = sibling_name.clone();
            if let Some(existing) =
                pulled_as.get(&(alias.clone(), sibling_name.clone(), owner.clone()))
            {
                // Already pulled for THIS owner — shared within the owner's own
                // instantiation (two traits of one atom embedding one sibling).
                // If it landed under a disambiguated name, this parent's tokens
                // still say the source name and need the same rewrite.
                if existing != &sibling_name {
                    rewrite_parent(&mut result, &parent_name, &sibling_name, existing)?;
                }
                continue;
            }
            if seen_names.contains(&sibling_name) {
                if consumer_declared.contains(&sibling_name)
                    && consumer_declared_provenance
                        .get(&sibling_name)
                        .is_some_and(|(a, o)| a == &alias && o == &sibling_name)
                {
                    // Explicit composition wins (documented override surface) —
                    // but only when the consumer's trait IS this source trait;
                    // a coincidental name (no provenance, or a different
                    // source) falls through to disambiguation like any other
                    // taken name.
                    continue;
                }
                // Taken by a coincidentally-named consumer trait or ANOTHER
                // owner's pull: disambiguate under this owner.
                final_name = format!("{owner}{sibling_name}");
                if seen_names.contains(&final_name) {
                    // Even the prefixed name is taken by something that is not
                    // this pull — leave the token dangling for the validator
                    // rather than capture a wrong trait.
                    continue;
                }
            }
            if !visited.insert((alias.clone(), sibling_name.clone(), owner.clone())) {
                continue;
            }
            // The sibling must exist as a trait in the SAME source atom — and when the alias holds
            // several orbitals composing that atom, in the orbital that declares the pulling parent.
            let parent_source = result
                .iter()
                .filter(|tr| !matches!(tr, TraitReference::Reference { .. }) && tr.trait_name() == Some(parent_name.as_str()))
                .find_map(|tr| {
                    orbital_core_eval::link::linked(tr).map(|td| {
                        td.source_behavior
                            .as_ref()
                            .filter(|sb| sb.alias == alias)
                            .map(|sb| sb.original_name.to_string())
                            .unwrap_or_else(|| td.name.clone())
                    })
                })
                .unwrap_or_else(|| parent_name.clone());
            let Some((sibling_def, sibling_facts)) = ctx
                .get_trait_beside(&alias, &parent_source, &sibling_name)
                .ok()
                .and_then(|sibling| ctx.use_facts(&alias, &sibling))
            else {
                // Not a same-alias sibling (or not resolvable to a trait)
                // — leave the `@trait.X` for the validator to flag.
                continue;
            };
            let mut sibling_def = Arc::unwrap_or_clone(sibling_def);
            let source_origin = ctx.trait_origin(&sibling_def, &alias);
            // Apply the SAME rebind a hand-written sibling ref would: rewrite
            // every `@X.path` / fetch/persist literal to the
            // consumer's entity. KEEP the original name (no `name` override) so
            // `@trait.<Sibling>` resolves against it.
            // Resolve the sibling's forward defaults against the embedder
            // before substitution runs, so its body reads the embedder's value
            // instead of an unresolvable `@config.X`. A deferred import load
            // leaves the forward live — the downstream consumer's own override
            // has not been applied yet and must still win.
            let forwarded_config = if ctx.defer_config_subst {
                None
            } else {
                forwarded_sibling_config(
                    &sibling_def,
                    &result,
                    Some(&parent_name),
                    &parent_of,
                    orbital_config,
                    schema_config,
                )
            };
            // The rebind replaces the embedder atom's own entity; a sibling bound
            // to a different entity of the atom keeps its binding (G-ORB-042).
            let sibling_rebind = match (&sibling_def.linked_entity, &rebind_from) {
                (Some(own), Some(from)) if own != from => None,
                _ => linked_entity.clone(),
            };
            let source_entity = sibling_def.source_entity_definition.clone().or_else(|| {
                ctx.get_bound_entity_for_trait_orbital(&alias, &sibling_name, None)
                    .map(Arc::new)
            });
            let outcome = apply_overrides_to_trait(
                &mut sibling_def,
                sibling_rebind.as_ref(),
                entity_ids,
                forwarded_config.as_ref(),
                None,
                None,
                None,
                ctx.defer_config_subst,
                None,
            )?;
            recorder.extend(outcome.provenance);
            ctx.gated_os_uses.borrow_mut().absorb(outcome.gated_os_uses);
            ctx.knob_reads
                .borrow_mut()
                .extend(outcome.knob_reads.into_iter().map(|read| (final_name.clone(), read)));
            if final_name != sibling_name {
                // Per-owner disambiguation: rename the pulled copy and point
                // the pulling parent's tokens at it. The copy's own body still
                // references ITS atom's siblings by source name — those pulls
                // recurse below carrying THIS copy as parent, so they follow
                // the same collision handling.
                sibling_def.name = final_name.clone();
                // A distinct declaration needs a distinct id: listens match sources by id.
                if let Some(source_id) = sibling_def.id.clone() {
                    sibling_def.id =
                        Some(orbital_core_base::identity::derive_id(&source_id, &owner));
                }
                rewrite_parent(&mut result, &parent_name, &sibling_name, &final_name)?;
            }
            ctx.record_trait_origin(&sibling_def, source_origin);
            // Provenance + source entity, mirroring the main ref path so Studio
            // and the mock generator treat the pulled sibling like any ref.
            if let Ok(entry) = ctx.get_entry(&alias) {
                sibling_def.source_behavior = Some(source_behavior_of(&entry.source_label, &alias, &sibling_name)?);
            }
            // Sibling pulls come from an `@trait.<Sibling>` string literal in
            // render-ui — there is no ref object here, so no `ref_id` to try.
            sibling_def.source_entity_definition = source_entity;
            // No-rebind sibling: it keeps its OWN bound entity (e.g. a
            // step-flow's `ProgressVerticalView`). That entity is auxiliary in
            // the source behavior; carry it into the consumer so the sibling's
            // `(fetch X)` / `linkedEntity` resolve. With a rebind, the sibling
            // was retargeted to the consumer's entity and needs nothing here.
            // The pulled sibling's bound entity must EXIST in the consumer
            // orbital, or any later phase needing its SHAPE has nothing to
            // resolve against (measured: `@entity` on a `data-list` row payload
            // failed to monomorphize in 3 apps — `ORB_T_UNRESOLVED_TYPE_PARAM`
            // — because the orbital held `MasterListView -> AuditEntry` while
            // `AuditEntry` was absent from its entity set).
            //
            // Two ways the sibling ends up bound, and BOTH need the carry:
            //   - no rebind: it keeps the source behavior's own entity, which
            //     is auxiliary in that behavior;
            //   - rebind: it was retargeted to an entity the CONSUMER names,
            //     which may come from a different `uses` alias than the one the
            //     sibling was pulled from — hence the any-alias fallback.
            // Duplicates are harmless: the merge in `inline_orbital` dedupes
            // against the primary entity and existing auxiliaries.
            if let Some(bound) = &sibling_def.linked_entity {
                if let Some(aux) =
                    ctx.sibling_bound_entity(&alias, &parent_source, &sibling_name, bound, path_prefix)?
                {
                    pulled_aux_entities.push(aux);
                }
            }
            // Recurse into the rebound sibling's own `@trait.Y` references,
            // with this pull (under its FINAL name) as the parent.
            for (next, next_receiver) in
                sibling_trait_refs_of(
                    &links_after_overrides(&sibling_def, &sibling_facts, forwarded_config.is_some()),
                    &alias,
                    &sibling_name,
                    ctx,
                    &host_routes,
                )
            {
                worklist.push((
                    alias.clone(),
                    next,
                    linked_entity.clone(),
                    final_name.clone(),
                    owner.clone(),
                    rebind_from.clone(),
                    next_receiver,
                ));
            }
            pulled_as.insert(
                (alias.clone(), sibling_name.clone(), owner.clone()),
                final_name.clone(),
            );
            // Record this pull's parent so a DEEPER pull (a sibling THIS
            // sibling itself embeds) can walk the chain back out through it.
            parent_of.insert(final_name.clone(), parent_name.clone());
            owner_subs
                .entry(owner.clone())
                .or_default()
                .insert(sibling_name.clone(), final_name.clone());
            if receiver {
                receiver_mounts.push((owner.clone(), final_name.clone()));
            }
            pulled_owner.insert(final_name.clone(), owner);
            seen_names.insert(final_name.clone());
            pulled_names.push(final_name);
            inherit_embedder_dispatch(&mut sibling_def, &result, &parent_name);
            result.push(TraitReference::Inline(Arc::new(sibling_def)));
        }
    }

    // Phase 9.5: drop source-scoped listeners whose source trait was not
    // imported into this orbital. When an atom's trait (e.g. the Browse trait
    // in std-agent-memory) listens for a sibling trait's emits
    // (`AgentMemoryAgent PINNED -> INIT`), and a consumer imports ONLY the
    // Browse trait via a trait ref, the sibling trait is not present in the
    // consumer's orbital, so the listen can never fire. Silently dropping it
    // prevents a false-positive validation error while preserving the
    // source-filter semantics wherever the sibling IS imported.
    //
    // `ListenSource::Orbital` entries are left alone — they point at a
    // trait in another orbital (cross-orbital filter) and are not validated
    // against the local trait set.
    let local_trait_names: HashSet<String> = result
        .iter()
        .filter_map(|tr| tr.trait_name().map(|s| s.to_string()))
        .collect();

    // Post-dedup id alignment: a skipped duplicate pull (seen_names) leaves its
    // host's listens resolving by NAME to the surviving declaration while the
    // `traitId` side-map still carries the DROPPED copy's id — the survivor's
    // ledger row then disagrees with the reference name downstream
    // (ORB_ID_NAME_MISMATCH at listens[..].source). The name is the handle
    // after dedup; the id must follow the surviving declaration.
    let local_inline_trait_ids: HashMap<String, Option<String>> = result
        .iter()
        .filter(|tr| !matches!(tr, TraitReference::Reference { .. }))
        .filter_map(|tr| tr.trait_name().map(|name| (name.to_string(), tr.trait_decl_id().map(str::to_string))))
        .collect();

    for trait_ref in result.iter_mut() {
        match trait_ref {
            TraitReference::Inline(_) | TraitReference::Bound { .. } => {}
            TraitReference::Reference { .. } => continue,
        }
        edit_linked(trait_ref, |trait_def| {
            let trait_sourced_listen = trait_def.listens.as_deref().is_some_and(|listens| {
                listens.iter().any(|listen| matches!(listen.source, Some(orbital_core_base::schema::ListenSource::Trait { .. })))
            });
            if !trait_sourced_listen && trait_def.config.as_ref().is_none_or(|config| config.is_empty()) {
                return;
            }
            let (mut config, mut edited_listens) = (trait_def.config.clone(), trait_def.listens.clone());
            // A pulled sibling resolves its listen sources against ITS OWNER's
            // map, not the orbital-wide `rename_map`: the map holds one entry per
            // source name, so when one atom is bound twice the second rebind
            // overwrites the first and every copy would point at the last host.
            // An owner resolves through its own map too: its siblings may have
            // landed under disambiguated names when another owner pulled them first.
            let own_subs = pulled_owner
                .get(&trait_def.name)
                .and_then(|owner| owner_subs.get(owner))
                .or_else(|| owner_subs.get(&trait_def.name));
            // A `Trait.EVENT` config value is the same address as a sourced
            // listen: it follows the host rename and the host's event renames.
            let config_changed = config.as_mut().is_some_and(|config| orbital_core_base::schema::instantiate::map_config_fields_event_addresses(
                config,
                &mut |event, source| {
                    let orbital_core_base::schema::ListenSource::Trait { trait_name, .. } = source
                    else {
                        return None;
                    };
                    let renamed = renamed_listen_source(
                        own_subs,
                        &rename_map,
                        &local_trait_names,
                        trait_name.as_str(),
                    )
                    .cloned()
                    .unwrap_or_else(|| trait_name.clone());
                    let new_event = event_renames_by_trait
                        .get(renamed.as_str())
                        .and_then(|subs| subs.get(event))
                        .cloned()
                        .unwrap_or_else(|| event.to_string());
                    Some((
                        new_event,
                        orbital_core_base::schema::ListenSource::Trait {
                            trait_name: renamed,
                            trait_id: None,
                        },
                    ))
                },
            ));
            if let Some(listens) = edited_listens.as_mut() {
                listens.edit(|listens| {
                    // Rewrite listen SOURCES through the consumer's rename map
                    // BEFORE the retain: a sub-trait pulled alongside a renamed
                    // host still names the host's ORIGINAL trait as its source
                    // (`DataGrid1 listens { Host.EVENT -> X }` with the consumer
                    // binding the host as `TransactionHost`). Without the rewrite
                    // the retain below sees a non-local name and silently drops
                    // the route — and renaming the host is the universal case.
                    for listen in listens.iter_mut() {
                        if let Some(orbital_core_base::schema::ListenSource::Trait {
                            trait_name,
                            ..
                        }) = listen.source.as_mut()
                        {
                            if let Some(renamed) = renamed_listen_source(
                                own_subs,
                                &rename_map,
                                &local_trait_names,
                                trait_name.as_str(),
                            ) {
                                *trait_name = renamed.clone();
                            }
                        }
                        // The listen's EVENT follows the source trait's call-site
                        // event renames too — a sibling listening for the host's
                        // `BrowseItemLoaded` must listen for `CoursesLoaded` once
                        // the host's emit was renamed, or the route (and the
                        // emitter index) dangles on the pre-rename name.
                        let source_name = match listen.source.as_ref() {
                            Some(orbital_core_base::schema::ListenSource::Trait {
                                trait_name,
                                ..
                            }) => Some(trait_name.clone()),
                            _ => None,
                        };
                        if let Some(source_name) = source_name {
                            if let Some(subs) = event_renames_by_trait.get(source_name.as_str()) {
                                if let Some(new_event) = subs.get(listen.event.as_str()) {
                                    if let Ok(new_event) = orbital_core_base::schema::NonEmptyText::new(new_event.clone()) {
                                        listen.event = new_event;
                                    }
                                }
                            }
                        }
                    }
                    listens.retain(|listen| match &listen.source {
                        Some(orbital_core_base::schema::ListenSource::Trait {
                            trait_name, ..
                        }) => local_trait_names.contains(trait_name),
                        _ => true,
                    });
                    for listen in listens.iter_mut() {
                        if let Some(orbital_core_base::schema::ListenSource::Trait {
                            trait_name,
                            trait_id,
                        }) = listen.source.as_mut()
                        {
                            if let Some(decl_id) = local_inline_trait_ids.get(trait_name.as_str()) {
                                if trait_id != decl_id {
                                    *trait_id = decl_id.clone();
                                }
                            }
                        }
                    }
                });
            }
            let listens_changed = edited_listens.as_deref() != trait_def.listens.as_deref();
            // P-086 R18: a use this pass leaves unchanged still becomes its own copy here; staying shared changes the
            // stored program (digest gate), so the copy stays until the passes after this one read shared uses alike.
            let trait_def = Arc::make_mut(trait_def);
            if config_changed {
                trait_def.config = config;
            }
            if listens_changed {
                trait_def.listens = edited_listens;
            }
        })?;
    }

    Ok((
        result,
        rename_map,
        pulled_aux_entities,
        pulled_names,
        receiver_mounts,
    ))
}

/// True when an SExpression tree contains the bare `@config.<knob>` token
/// (`token` = `"@config.<knob>"`) as a value — the position where a whole-knob
/// value (a render-ui body, a scalar) is spliced into the child's own body.
pub(super) fn sexpr_references_config(expr: &SExpression, token: &str) -> bool {
    match expr {
        SExpression::String(s) => s == token,
        SExpression::Array(items) => items.iter().any(|i| sexpr_references_config(i, token)),
        SExpression::Object(map) => map.values().any(|v| sexpr_references_config(v, token)),
        _ => false,
    }
}

#[cfg(test)]
mod entity_id_reader_tests {
    use super::*;
    use orbital_core_base::schema::{
        EventDefinition, PayloadField, StateDefinition, StateMachine, StringOrArray,
        TransitionDefinition,
    };

    fn s(v: &str) -> SExpression {
        SExpression::String(v.to_string().into())
    }

    use orbital_core_base::schema::DispatchMode;

    fn named_with(name: &str, dispatch: Option<DispatchMode>) -> TraitDefinition {
        let mut td = trait_rendering_knob("k", "E", None);
        td.name = name.to_string();
        td.dispatch = dispatch;
        td
    }

    fn embed(parent: Option<DispatchMode>, child: Option<DispatchMode>) -> Option<DispatchMode> {
        let traits = [TraitReference::Inline(Arc::new(named_with(
            "Parent", parent,
        )))];
        let mut c = named_with("Child", child);
        inherit_embedder_dispatch(&mut c, &traits, "Parent");
        c.dispatch
    }

    #[test]
    fn embed_child_without_mode_takes_the_client_embedder_mode() {
        assert_eq!(
            embed(Some(DispatchMode::Client), None),
            Some(DispatchMode::Client)
        );
    }

    #[test]
    fn embed_child_declaring_server_keeps_it_under_a_client_embedder() {
        assert_eq!(
            embed(Some(DispatchMode::Client), Some(DispatchMode::Server)),
            Some(DispatchMode::Server)
        );
    }

    #[test]
    fn embed_child_stays_server_under_an_embedder_with_no_mode() {
        assert_eq!(embed(None, None), None);
    }

    #[test]
    fn grandchild_inherits_through_the_child() {
        let mut traits = vec![TraitReference::Inline(Arc::new(named_with(
            "Parent",
            Some(DispatchMode::Client),
        )))];
        let mut child = named_with("Child", None);
        inherit_embedder_dispatch(&mut child, &traits, "Parent");
        traits.push(TraitReference::Inline(Arc::new(child)));
        let mut grand = named_with("Grand", None);
        inherit_embedder_dispatch(&mut grand, &traits, "Child");
        assert_eq!(grand.dispatch, Some(DispatchMode::Client));
    }

    fn payload_field(name: &str) -> PayloadField {
        PayloadField {
            nullable: None,
            additional_properties: None,
            values: None,
            name: name.to_string(),
            field_type: "string".to_string(),
            required: None,
            description: None,
            properties: None,
            type_when: None,
            entity: None,
            projected_from: None,
            items: None,
            relation: None,
        }
    }

    /// A child trait that renders `@config.<knob>` under a transition whose
    /// event declares `<payload_field>`. Mirrors std-browse rendering
    /// `galleryBodyContent` under `BrowseItemLoaded { data }`.
    fn trait_rendering_knob(
        knob: &str,
        event: &str,
        payload_field_name: Option<&str>,
    ) -> TraitDefinition {
        let events = payload_field_name.map(|f| {
            vec![EventDefinition {
                key: event.to_string(),
                id: None,
                name: None,
                description: None,
                synonyms: None,
                tier: None,
                payload_schema: Some((vec![payload_field(f)]).into()),
                payload_entity: None,
                payload_spread: None,
                input: None,
                listened: None,
                inbound: None,
            }]
        });
        TraitDefinition { dropped_listens: None,
            dispatch: None,
            effect_row: None,
            type_params: None,
            type_args: None,
            name: "Body".to_string(),
            entity_rebindable: Some(true),
            entity_contract: None,
            description: None,
            linked_entity: None,
            emits: None,
            listens: None,
            state_machine: StateMachine {
                states: vec![StateDefinition {
                    name: orbital_core_base::schema::NonEmptyText::lit("s"),
                    is_initial: Some(true),
                    is_terminal: None,
                    description: None,
                    time_bound_ms: None,
                    holds: None,
                }],
                events,
                transitions: vec![TransitionDefinition {
                    event_id: None,
                    from: StringOrArray::Single("s".to_string()),
                    to: "s".to_string(),
                    event: event.to_string(),
                    guard: None,
                    effects: Some(vec![SExpression::Array(
                        vec![s("render-ui"), s("main"), s(&format!("@config.{knob}"))].into(),
                    )]),
                    ensures: None,
                    await_render: None,
                }],
            }
            .into(),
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

    /// A child trait whose transitions all render `@config.<knob>`, one per
    /// `(event, declared payload fields)` entry — the shape of a detail panel
    /// that paints its title under INIT (no payload) and under its own
    /// `Loaded { data }` arm.
    fn trait_rendering_knob_in_arms(knob: &str, arms: &[(&str, &[&str])]) -> TraitDefinition {
        let mut td = trait_rendering_knob(knob, arms[0].0, None);
        let mut events = Vec::new();
        let mut transitions = Vec::new();
        for (event, fields) in arms {
            if !fields.is_empty() {
                events.push(EventDefinition {
                    key: event.to_string(),
                    id: None,
                    name: None,
                    description: None,
                    synonyms: None,
                    tier: None,
                    payload_schema: Some(fields.iter().map(|f| payload_field(f)).collect()),
                    payload_entity: None,
                    payload_spread: None,
                    input: None,
                    listened: None,
                    inbound: None,
                });
            }
            let mut tr = td.state_machine.transitions[0].clone();
            tr.event = event.to_string();
            transitions.push(tr);
        }
        td.state_machine.events = Some(events);
        td.state_machine.transitions = transitions;
        td
    }

    #[test]
    fn capture_named_like_a_loaded_field_stays_a_capture_when_an_init_arm_also_renders_it() {
        // G-ORB-033: `title: ?data.name` on a detail panel. The panel renders
        // `title` under INIT arms (no payload) AND under `Loaded { data }`.
        // `data` does not resolve in the INIT arms, so the host's `?data` can
        // only be the composing host's capture — never the child's own field.
        let td = trait_rendering_knob_in_arms(
            "title",
            &[("INIT", &[]), ("INIT", &[]), ("Loaded", &["data"])],
        );
        let local = local_payload_fields_for_knob(&td, "title");
        assert!(local.is_empty(), "data must stay a capture: {local:?}");
    }

    #[test]
    fn field_declared_by_every_rendering_arm_is_local() {
        // Paired control: a knob the child itself binds from its own payload in
        // EVERY arm that renders it keeps resolving locally.
        let td = trait_rendering_knob_in_arms(
            "body",
            &[("Loaded", &["data"]), ("Refreshed", &["data"])],
        );
        let local = local_payload_fields_for_knob(&td, "body");
        assert_eq!(local, ["data".to_string()].into_iter().collect());
    }

    #[test]
    fn only_the_field_every_arm_declares_is_local() {
        // Edge: `data` is declared everywhere, `totalCount` only in one arm →
        // only `data` is local; `totalCount` is a capture.
        let td = trait_rendering_knob_in_arms(
            "body",
            &[
                ("Loaded", &["data", "totalCount"]),
                ("Refreshed", &["data"]),
            ],
        );
        let local = local_payload_fields_for_knob(&td, "body");
        assert!(local.contains("data") && !local.contains("totalCount"));
    }

    #[test]
    fn arm_without_a_payload_schema_makes_every_field_a_capture() {
        // Edge: an arm whose event declares no payload at all (or has no event
        // entry) declares nothing, so the intersection is empty.
        let td = trait_rendering_knob_in_arms("body", &[("Loaded", &["data"]), ("Idle", &[])]);
        assert!(local_payload_fields_for_knob(&td, "body").is_empty());
    }

    #[test]
    fn single_arm_render_is_unchanged() {
        // Edge: one rendering arm behaves exactly as the old union did.
        let td = trait_rendering_knob_in_arms("body", &[("Loaded", &["data", "row"])]);
        let local = local_payload_fields_for_knob(&td, "body");
        assert_eq!(local.len(), 2);
    }

    #[test]
    fn local_fields_include_rendering_transition_payload() {
        // Knob rendered under an event that declares `data` → data is local.
        let td = trait_rendering_knob("galleryBodyContent", "BrowseItemLoaded", Some("data"));
        let local = local_payload_fields_for_knob(&td, "galleryBodyContent");
        assert!(local.contains("data"), "data must be local: {local:?}");
        // A knob the child never renders itself → no local fields (flows up).
        let none = local_payload_fields_for_knob(&td, "idleContent");
        assert!(
            none.is_empty(),
            "unrendered knob has no local fields: {none:?}"
        );
    }

    #[test]
    fn leaf_render_under_init_has_no_local_payload() {
        // A leaf that renders `@config.content` under INIT (no payload) → no
        // local fields, so `@payload.error` stays a call-site capture.
        let td = trait_rendering_knob("content", "INIT", None);
        let local = local_payload_fields_for_knob(&td, "content");
        assert!(
            local.is_empty(),
            "INIT-rendered leaf has no local payload: {local:?}"
        );
    }

    /// A trait bound to entity id `ent-1` whose body references the entity by
    /// name `token` in an `@<name>.title` read and a `["fetch", name]`.
    /// `linked_entity`/`entity_ref_ids` are set by the caller so the two scenarios (renamed vs not) can be expressed.
    fn trait_with_entity_token(token: &str) -> TraitDefinition {
        TraitDefinition { dropped_listens: None,
            dispatch: None,
            effect_row: None,
            type_params: None,
            type_args: None,
            name: "Feed".to_string(),
            entity_rebindable: Some(true),
            entity_contract: None,
            description: None,
            linked_entity: None,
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
                    effects: Some(vec![SExpression::Array(
                        vec![
                            s("render-ui"),
                            s("main"),
                            SExpression::object(
                                vec![
                                    ("title".into(), s(&format!("@{}.title", token))),
                                    (
                                        "rows".into(),
                                        SExpression::Array(vec![s("fetch"), s(token)].into()),
                                    ),
                                ]
                                .into_iter()
                                .collect(),
                            ),
                        ]
                        .into(),
                    )]),
                    ensures: None,
                    await_render: None,
                }],
            }
            .into(),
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

    fn effect_json(td: &TraitDefinition) -> String {
        serde_json::to_string(&td.state_machine.transitions[0].effects).unwrap()
    }

    #[test]
    fn rebind_rewrites_stale_token_via_entity_ref_id() {
        // The bound entity declaration was renamed `Product` -> `Item` (id
        // `ent-1` stable), so `linked_entity` is now `Item` while the body
        // tokens kept the OLD name `Product`. The `entity_ref_ids` side-map
        // ties `Product` -> `ent-1`. A rebind to `Cart` must still rewrite the
        // stale `@Product` / `(fetch Product)` tokens.
        let mut td = trait_with_entity_token("Product");
        td.linked_entity = Some("Item".to_string());
        td.linked_entity_id = Some("ent-1".to_string());
        td.entity_ref_ids = Some(<orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
            "Product".to_string(),
            "ent-1".to_string(),
        )]));

        let entity_ids = <orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
            "Cart".to_string(),
            "ent-9".to_string(),
        )]);
        apply_overrides_to_trait(
            &mut td,
            Some(&"Cart".to_string()),
            &entity_ids,
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .expect("overrides apply");

        let json = effect_json(&td);
        assert!(
            json.contains("@Cart.title") && !json.contains("@Product.title"),
            "stale @Product token must rebind to @Cart via the side-map id: {json}"
        );
        assert!(
            !json.contains("\"Product\""),
            "stale (fetch Product) literals must rebind to Cart: {json}"
        );
        assert_eq!(td.linked_entity.as_deref(), Some("Cart"));
        assert_eq!(td.linked_entity_id.as_deref(), Some("ent-9"));
        // `entity_ref_ids` must track the rebind in lockstep with
        // `linked_entity`/`linked_entity_id` above — a key still naming
        // "Product" (an entity this trait no longer references) or a value
        // still carrying "ent-1" (Product's OLD id) is exactly the class of
        // bug the orbital-import splice had.
        let refs = td
            .entity_ref_ids
            .as_ref()
            .expect("entityRefIds side-map survives the rebind");
        assert_eq!(
            refs.get("Cart"),
            Some(&"ent-9".to_string()),
            "entityRefIds must key the REBOUND name and carry its CURRENT id: {refs:?}"
        );
        assert!(
            !refs.contains_key("Product"),
            "the stale pre-rebind key must not survive: {refs:?}"
        );
    }

    #[test]
    fn rebind_without_side_map_uses_name_path() {
        // No `entity_ref_ids`: the trait's bound-entity NAME matches its body
        // tokens (`Product`), so the existing name path rebinds them. Proves
        // the id path is purely additive — absent the side-map, resolution is
        // the unchanged name-driven behavior.
        let mut td = trait_with_entity_token("Product");
        td.linked_entity = Some("Product".to_string());
        td.linked_entity_id = Some("ent-1".to_string());
        assert!(td.entity_ref_ids.is_none(), "fixture has no side-map");

        let entity_ids = <orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
            "Cart".to_string(),
            "ent-9".to_string(),
        )]);
        apply_overrides_to_trait(
            &mut td,
            Some(&"Cart".to_string()),
            &entity_ids,
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .expect("overrides apply");

        let json = effect_json(&td);
        assert!(
            json.contains("@Cart.title") && !json.contains("@Product.title"),
            "name path must rebind @Product -> @Cart: {json}"
        );
        assert!(
            !json.contains("\"Product\""),
            "name path must rebind (fetch Product): {json}"
        );
    }

    /// C1-R2 item 2 (std-wiki TS2552): a trait rebound TWICE — once inside
    /// the atom it's authored in (`Product` -> `Item`, applied by a FIRST
    /// `apply_overrides_to_trait` call, mirroring `RevisionManage -> WikiPageRevision`
    /// inside `std-wiki-page.lolo`), then again at the organism call site
    /// (`Item` -> `Cart`, a SECOND call, mirroring `PageAtom.traits.WikiHistory
    /// -> WikiRevision` inside `std-wiki.lolo`). After the SECOND rebind, the
    /// positional (non-`@entity`) `fetch` tokens must read the FINAL
    /// name `Cart`, not the intermediate `Item` — reproduced at the real
    /// registry: `orb emit ts std-wiki.orb` server handlers keep
    /// `getDataService().list<WikiPageRevision>(...)` after `WikiHistory`
    /// resolves to `WikiRevision`.
    #[test]
    fn double_rebind_rewrites_positional_tokens_to_the_final_name() {
        let mut td = trait_with_entity_token("Product");
        td.linked_entity = Some("Product".to_string());

        // First rebind: Product -> Item (the atom's own internal rebind).
        let entity_ids_1 = <orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
            "Item".to_string(),
            "ent-1".to_string(),
        )]);
        apply_overrides_to_trait(
            &mut td,
            Some(&"Item".to_string()),
            &entity_ids_1,
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .expect("overrides apply");
        let json_after_first = effect_json(&td);
        assert!(
            json_after_first.contains("@Item.title") && json_after_first.contains("\"Item\""),
            "sanity: first rebind must land on Item: {json_after_first}"
        );

        // Second rebind: Item -> Cart (the organism's call-site rebind of the
        // ALREADY-rebound trait pulled from the atom).
        let entity_ids_2 = <orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
            "Cart".to_string(),
            "ent-9".to_string(),
        )]);
        apply_overrides_to_trait(
            &mut td,
            Some(&"Cart".to_string()),
            &entity_ids_2,
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .expect("overrides apply");

        let json = effect_json(&td);
        assert!(
            json.contains("@Cart.title") && !json.contains("@Item.title"),
            "the @entity-scoped binding root must land on the FINAL name: {json}"
        );
        assert!(
            json.contains("\"Cart\"")
                && !json.contains("\"Item\"")
                && !json.contains("\"Product\""),
            "positional (fetch) tokens must land on the FINAL name too, not the \
             intermediate one from the first rebind: {json}"
        );
        assert_eq!(td.linked_entity.as_deref(), Some("Cart"));
    }

    /// C1-R2 item 2 (std-wiki TS2552), the SECONDARY-reference shape:
    /// `WikiRevisionCapture` is hand-authored `-> WikiPage` inside its atom
    /// (`std-wiki-page.lolo`) — the organism's call site rebinds it `->
    /// WikiPage` too, a NO-OP for `linked_entity` (empty `entity_subs` from
    /// that path alone). But the trait's body ALSO writes a SECONDARY,
    /// positional target (`persist create WikiPageRevision {…}`, unrelated to
    /// `@entity`) whose `entity_ref_ids` id the CONSUMER's own roster already
    /// knows under a DIFFERENT name (`WikiRevision` — the organism's real
    /// revision entity, established by the SIBLING `WikiHistory` pull's OWN
    /// rebind, but never communicated to this trait directly). This trait's
    /// pull must still resolve `WikiPageRevision -> WikiRevision` from the id
    /// alone — no cross-trait bookkeeping, just the CONSUMER roster every
    /// pull already receives via `entity_ids`.
    #[test]
    fn secondary_reference_rebinds_via_consumer_known_id_even_with_no_op_primary_rebind() {
        let mut td = trait_with_entity_token("WikiPage");
        // A second, POSITIONAL-only reference this trait's own rebind never
        // touches: append a `(persist create WikiPageRevision {…})` effect.
        td.state_machine.transitions[0]
            .effects
            .as_mut()
            .unwrap()
            .push(SExpression::Array(
                vec![
                    s("persist"),
                    s("create"),
                    s("WikiPageRevision"),
                    SExpression::object(orbital_core_base::schema::SObject::new()),
                ]
                .into(),
            ));
        td.linked_entity = Some("WikiPage".to_string());
        td.linked_entity_id = Some("ent-page".to_string());
        // The atom's own side-map: WikiPage (primary) + WikiPageRevision
        // (secondary) each carry THEIR OWN id.
        td.entity_ref_ids = Some(<orbital_core_base::collections::IndexMap<_, _>>::from_iter([
            ("WikiPage".to_string(), "ent-page".to_string()),
            ("WikiPageRevision".to_string(), "ent-revision".to_string()),
        ]));

        // The CONSUMER (organism) roster: its OWN entity `WikiRevision`
        // happens to carry the SAME id the atom's `WikiPageRevision` side-map
        // entry does — established elsewhere (the sibling `WikiHistory`
        // pull's own rebind), not by this call.
        let entity_ids = <orbital_core_base::collections::IndexMap<_, _>>::from_iter([
            ("WikiPage".to_string(), "ent-page".to_string()),
            ("WikiRevision".to_string(), "ent-revision".to_string()),
        ]);
        apply_overrides_to_trait(
            &mut td,
            Some(&"WikiPage".to_string()), // no-op: already WikiPage
            &entity_ids,
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .expect("overrides apply");

        let json = effect_json(&td);
        assert!(
            json.contains("\"WikiRevision\""),
            "the secondary positional target must resolve to the consumer's \
             own name for the same id: {json}"
        );
        assert!(
            !json.contains("\"WikiPageRevision\""),
            "the stale atom-local name must not survive: {json}"
        );
        assert_eq!(
            td.entity_ref_ids
                .as_ref()
                .and_then(|m| m.get("WikiRevision")),
            Some(&"ent-revision".to_string()),
            "entityRefIds must key the consumer's name for the same id"
        );
    }

    /// C1-R3 item 2: the SAME-NAME, DIFFERENT-id secondary-reference shape —
    /// the general case `secondary_reference_rebinds_via_consumer_known_id_
    /// even_with_no_op_primary_rebind` above does NOT cover, because that
    /// test's secondary reference gets a DIFFERENT name in the consumer
    /// (`WikiPageRevision` -> `WikiRevision`), joinable by id equality alone.
    /// Reproduces std-wiki's real `WikiAttachmentList = PageAtom.traits.
    /// WikiAttachmentList -> WikiAttachment`: the primary rebind is a no-op
    /// (`WikiAttachment` -> `WikiAttachment`, so `entity_subs` never gets a
    /// "WikiPage" key), and the trait's OWN secondary reference "WikiPage" is
    /// the atom's OWN local declaration — a DIFFERENT entity than the
    /// consumer's OWN "WikiPage" (same name, unrelated ids, no id-equality
    /// join possible). Only a pure NAME join against `entity_ids` (this
    /// trait's own consumer roster) recovers it — `ORB_ID_UNKNOWN_REF` on
    /// `entityRefIds[WikiPage]` before this fix.
    #[test]
    fn secondary_reference_same_name_different_id_rebinds_by_name_join() {
        let mut td = trait_with_entity_token("WikiAttachment");
        // A second, POSITIONAL-only reference naming "WikiPage" — the ATOM's
        // OWN local WikiPage entity, unrelated to the consumer's WikiPage.
        td.state_machine.transitions[0]
            .effects
            .as_mut()
            .unwrap()
            .push(SExpression::Array(vec![s("fetch"), s("WikiPage")].into()));
        td.linked_entity = Some("WikiAttachment".to_string());
        td.linked_entity_id = Some("ent-atom-attachment".to_string());
        td.entity_ref_ids = Some(<orbital_core_base::collections::IndexMap<_, _>>::from_iter([
            (
                "WikiAttachment".to_string(),
                "ent-atom-attachment".to_string(),
            ),
            ("WikiPage".to_string(), "ent-atom-page".to_string()),
        ]));

        // The CONSUMER roster: its OWN "WikiAttachment" and "WikiPage" carry
        // ENTIRELY DIFFERENT ids than the atom's own copies — genuinely
        // different declarations that happen to share a name.
        let entity_ids = <orbital_core_base::collections::IndexMap<_, _>>::from_iter([
            (
                "WikiAttachment".to_string(),
                "ent-consumer-attachment".to_string(),
            ),
            ("WikiPage".to_string(), "ent-consumer-page".to_string()),
        ]);
        apply_overrides_to_trait(
            &mut td,
            Some(&"WikiAttachment".to_string()), // no-op: already WikiAttachment
            &entity_ids,
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .expect("overrides apply");

        assert_eq!(
            td.linked_entity_id.as_deref(),
            Some("ent-consumer-attachment"),
            "sanity: the primary bound entity's id already refreshes unconditionally"
        );
        let refs = td.entity_ref_ids.as_ref().expect("side-map survives");
        assert_eq!(
            refs.get("WikiAttachment"),
            Some(&"ent-consumer-attachment".to_string()),
            "the primary key must also carry the consumer's id: {refs:?}"
        );
        assert_eq!(
            refs.get("WikiPage"),
            Some(&"ent-consumer-page".to_string()),
            "a same-named secondary reference with NO rename must still join the \
             consumer roster BY NAME, not keep the atom's foreign id: {refs:?}"
        );
    }

    /// The name-join fallback (previous test) only fires when the consumer
    /// roster actually declares the name. A genuinely atom-internal
    /// reference with no consumer counterpart keeps its old id — the only
    /// honest choice left, and unchanged from before this fix.
    #[test]
    fn secondary_reference_unknown_to_consumer_keeps_old_id() {
        let mut td = trait_with_entity_token("Widget");
        td.linked_entity = Some("Widget".to_string());
        td.linked_entity_id = Some("ent-atom-widget".to_string());
        td.entity_ref_ids = Some(<orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
            "InternalHelper".to_string(),
            "ent-atom-helper".to_string(),
        )]));

        let entity_ids = <orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
            "Widget".to_string(),
            "ent-consumer-widget".to_string(),
        )]);
        apply_overrides_to_trait(
            &mut td,
            Some(&"Widget".to_string()),
            &entity_ids,
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .expect("overrides apply");

        assert_eq!(
            td.entity_ref_ids
                .as_ref()
                .and_then(|m| m.get("InternalHelper")),
            Some(&"ent-atom-helper".to_string()),
            "a name the consumer roster does not know at all keeps its old id"
        );
    }
}

/// Unit coverage for the hoisted-forward chain walk (`forwarded_sibling_config_from`)
/// and the pull-site chain builder (`forwarded_sibling_config`). End-to-end
/// coverage of the SAME contract, exercised through the real sibling
/// auto-pull, lives in `tests/it/config_override_round_trip.rs`
/// (`sibling_forward_resolves_through_three_deep_hoisted_chain` /
/// `sibling_forward_switches_key_through_relaying_rung`).
#[cfg(test)]
mod forwarded_sibling_config_tests {
    use orbital_core_base::json_value::{from_json_value};
    use super::*;

    fn config_field(default: serde_json::Value) -> ConfigField {
        from_json_value(&serde_json::json!({ "type": "unknown", "default": default }))
            .expect("config field deserializes")
    }

    fn config_map(
        entries: &[(&str, serde_json::Value)],
    ) -> orbital_core_base::collections::IndexMap<String, ConfigField> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), config_field(v.clone())))
            .collect()
    }

    fn trait_with_config(
        name: &str,
        config: orbital_core_base::collections::IndexMap<String, ConfigField>,
    ) -> TraitDefinition {
        from_json_value(&serde_json::json!({
            "name": name,
            "linkedEntity": "Item",
            "config": config,
            "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "transitions": [] }
        }))
        .expect("trait deserializes")
    }

    /// `Typography4.content` forwards `@config.title`; its immediate embedder
    /// `Stack5` and the next rung `Stack8` both declare unrelated knobs, so
    /// the walk must reach the THIRD rung (`Feed`, declaring `title`)
    /// before it resolves — the exact JSX-hoisted shape `std-timeline` hit.
    #[test]
    fn resolves_through_three_deep_chain() {
        let sibling = trait_with_config(
            "Typography4",
            config_map(&[("content", serde_json::json!("@config.title"))]),
        );
        let stack5 = config_map(&[("direction", serde_json::json!("column"))]);
        let stack8 = config_map(&[("gap", serde_json::json!("8"))]);
        let feed = config_map(&[("title", serde_json::json!("FeedTitle"))]);
        let chain: Vec<&orbital_core_base::collections::IndexMap<String, ConfigField>> =
            vec![&stack5, &stack8, &feed];

        let resolved =
            forwarded_sibling_config_from(sibling.config.as_ref(), &chain, None, None, None, None)
                .expect("content must resolve");
        assert_eq!(
            resolved.get("content").and_then(|f| f.default.as_ref()),
            Some(&SExpression::String(("FeedTitle".to_string()).into())),
        );
    }

    /// The immediate embedder relays the forward under a DIFFERENT key
    /// (`Stack8.title = @config.heading`) rather than declaring a concrete
    /// value — the walk must switch the knob being chased and keep going
    /// outward, landing on `Feed.heading`.
    #[test]
    fn switches_key_through_a_relaying_rung() {
        let sibling = trait_with_config(
            "Sibling",
            config_map(&[("title", serde_json::json!("@config.title"))]),
        );
        let stack8 = config_map(&[("title", serde_json::json!("@config.heading"))]);
        let feed = config_map(&[("heading", serde_json::json!("X"))]);
        let chain: Vec<&orbital_core_base::collections::IndexMap<String, ConfigField>> =
            vec![&stack8, &feed];

        let resolved =
            forwarded_sibling_config_from(sibling.config.as_ref(), &chain, None, None, None, None)
                .expect("title must resolve via the switched key");
        assert_eq!(
            resolved.get("title").and_then(|f| f.default.as_ref()),
            Some(&SExpression::String(("X".to_string()).into())),
        );
    }

    /// A self-forward rung (`Stack.title = @config.title`, restating the
    /// same knob) carries no information — the walk treats it exactly like
    /// "not declared" and keeps going outward instead of stopping.
    #[test]
    fn self_forward_rung_is_skipped() {
        let sibling = trait_with_config(
            "Sibling",
            config_map(&[("title", serde_json::json!("@config.title"))]),
        );
        let stack = config_map(&[("title", serde_json::json!("@config.title"))]);
        let feed = config_map(&[("title", serde_json::json!("FeedTitle"))]);
        let chain: Vec<&orbital_core_base::collections::IndexMap<String, ConfigField>> =
            vec![&stack, &feed];

        let resolved =
            forwarded_sibling_config_from(sibling.config.as_ref(), &chain, None, None, None, None)
                .expect("title must resolve past the self-forward rung");
        assert_eq!(
            resolved.get("title").and_then(|f| f.default.as_ref()),
            Some(&SExpression::String(("FeedTitle".to_string()).into())),
        );
    }

    /// The pull-site wrapper's `parent_of` walk is bounded by `result.len()`
    /// with a `visited` guard — a malformed/cyclic `parent_of` (defensive:
    /// it is acyclic by construction) must terminate rather than loop
    /// forever, returning whatever it resolved from the partial chain it
    /// managed to walk before the cycle was detected.
    #[test]
    fn parent_of_cycle_terminates() {
        let sibling = trait_with_config(
            "Sibling",
            config_map(&[("title", serde_json::json!("@config.title"))]),
        );
        let a = TraitReference::Inline(Arc::new(trait_with_config(
            "A",
            config_map(&[("title", serde_json::json!("@config.title"))]),
        )));
        let b = TraitReference::Inline(Arc::new(trait_with_config(
            "B",
            config_map(&[("title", serde_json::json!("@config.title"))]),
        )));
        let result = vec![a, b];
        // A ↔ B: each names the other as its parent — a cycle that must
        // never occur in real pull data (each `parent_of` entry is written
        // once, at the pull that resolves that final name) but is guarded
        // against defensively.
        let parent_of: orbital_core_base::collections::IndexMap<String, String> =
            <orbital_core_base::collections::IndexMap<_, _>>::from_iter([
                ("A".to_string(), "B".to_string()),
                ("B".to_string(), "A".to_string()),
            ]);

        // Must return promptly (no infinite loop) with nothing resolved —
        // neither A nor B ever declares a concrete value.
        let resolved =
            forwarded_sibling_config(&sibling, &result, Some("A"), &parent_of, None, None);
        assert!(
            resolved.is_none(),
            "a pure cycle resolves nothing: {resolved:?}"
        );
    }

    /// §157 `config-knobs`, §12 three-level chain: a TOP-LEVEL trait (no
    /// embedder — the shape `inline/mod.rs`'s no-`uses[]` branch and
    /// `inline_traits`'s top-level `Inline` arm both resolve before folding a
    /// trait's own effective config) falls through an EMPTY embedder_chain
    /// straight to `orbital_config`, then `schema_config` when the orbital
    /// itself doesn't declare the knob either.
    #[test]
    fn config_forward_resolves_orbital_and_app_rungs() {
        let sibling = trait_with_config(
            "WidgetView",
            config_map(&[("label", serde_json::json!("@config.title"))]),
        );
        let orbital_config = config_map(&[("title", serde_json::json!("Widgets"))]);

        let resolved = forwarded_sibling_config_from(
            sibling.config.as_ref(),
            &[],
            Some(&orbital_config),
            None,
            None,
            None,
        )
        .expect("label must resolve against the orbital's own config rung");
        assert_eq!(
            resolved.get("label").and_then(|f| f.default.as_ref()),
            Some(&SExpression::String(("Widgets".to_string()).into())),
        );
        assert_eq!(
            resolved
                .get("label")
                .and_then(|f| f.forwarded_from.as_deref()),
            Some("@config.title"),
            "the collapsed field must record its provenance"
        );

        // The orbital doesn't declare the knob at all — falls through one
        // more rung, to the app-level schema config.
        let empty_orbital_config: orbital_core_base::collections::IndexMap<String, ConfigField> =
            orbital_core_base::collections::IndexMap::default();
        let schema_config = config_map(&[("title", serde_json::json!("App Widgets"))]);
        let resolved_via_app = forwarded_sibling_config_from(
            sibling.config.as_ref(),
            &[],
            Some(&empty_orbital_config),
            None,
            None,
            Some(&schema_config),
        )
        .expect("label must fall through to the app-level schema config rung");
        assert_eq!(
            resolved_via_app
                .get("label")
                .and_then(|f| f.default.as_ref()),
            Some(&SExpression::String(("App Widgets".to_string()).into())),
        );
    }

    /// G-CROSS-024: a `@config.<knob>` token NESTED in a field's value (an
    /// object inside an array, `metrics[].target`) resolves along the same
    /// embedder → orbital → app chain as a whole-value forward, and the
    /// token is recorded in `nested_forwarded_from`.
    #[test]
    fn nested_config_token_resolves_through_the_app_rung() {
        let stats = trait_with_config(
            "WeeklyStats",
            config_map(&[(
                "metrics",
                serde_json::json!([{ "label": "Wins", "target": "@config.weeklyWinTarget" }]),
            )]),
        );
        let schema_config = config_map(&[("weeklyWinTarget", serde_json::json!(2))]);
        let resolved = forwarded_sibling_config_from(
            stats.config.as_ref(),
            &[],
            None,
            None,
            None,
            Some(&schema_config),
        )
        .expect("the nested token must resolve against the app rung");
        let metrics = resolved.get("metrics").expect("metrics resolved");
        assert_eq!(
            metrics.default,
            Some(
                from_json_value::<SExpression>(&serde_json::json!([{ "label": "Wins", "target": 2 }]))
                .expect("sexpr")
            ),
        );
        assert_eq!(
            metrics.nested_forwarded_from,
            vec!["@config.weeklyWinTarget".to_string()]
        );
        assert_eq!(
            metrics.forwarded_from, None,
            "a nested resolution is not a whole-value forward"
        );
    }

    /// Control: a nested token naming one of the trait's OWN declared knobs
    /// is that trait's live read (the runtime evaluates it against its own
    /// config), never folded from an outer rung.
    #[test]
    fn nested_token_naming_an_own_knob_is_left_alone() {
        let stats = trait_with_config(
            "WeeklyStats",
            config_map(&[
                ("title", serde_json::json!("Deals")),
                (
                    "body",
                    serde_json::json!({ "type": "typography", "content": "@config.title" }),
                ),
            ]),
        );
        let schema_config = config_map(&[("title", serde_json::json!("App title"))]);
        let resolved = forwarded_sibling_config_from(
            stats.config.as_ref(),
            &[],
            None,
            None,
            None,
            Some(&schema_config),
        );
        assert!(
            resolved.as_ref().and_then(|r| r.get("body")).is_none(),
            "an own-knob read must not be substituted: {resolved:?}"
        );
    }

    /// Edges: an unresolvable nested token and a dotted `@config.a.b` path
    /// stay as written, with no provenance recorded.
    #[test]
    fn nested_unresolved_and_dotted_tokens_stay_as_written() {
        let stats = trait_with_config(
            "WeeklyStats",
            config_map(&[(
                "metrics",
                serde_json::json!([{ "target": "@config.nobodyDeclares", "max": "@config.limits.max" }]),
            )]),
        );
        let schema_config = config_map(&[("limits", serde_json::json!({ "max": 5 }))]);
        let resolved = forwarded_sibling_config_from(
            stats.config.as_ref(),
            &[],
            None,
            None,
            None,
            Some(&schema_config),
        );
        assert!(
            resolved.as_ref().and_then(|r| r.get("metrics")).is_none(),
            "nothing nested resolved, so the field is not in the delta: {resolved:?}"
        );
    }
}

/// A `trait`-typed knob's call-site override written as plain wiring
/// (`config { uiTrait: none }`) has no static type at L1 — the override's raw
/// `ConfigField` carries `field_type: "unknown"`. `apply_overrides_to_trait`
/// is the first point that knows the WRAPPED atom's declared `field_type`
/// ("trait"), so it must canonicalize the override's literal string `"none"`
/// to `Null` — the language's single "unbound" representation — both in the
/// `effective_config` map (drives body substitution) and in the folded
/// `trait_def.config[k].default` (what the trait-typed-default validator and
/// the unbound-embed check read post-inline).
#[cfg(test)]
mod unbound_trait_knob_override_tests {
    use orbital_core_base::json_value::{from_json_value};
    use orbital_core_base::schema::PayloadField;
    use super::*;

    fn config_field(field_type: &str, default: serde_json::Value) -> ConfigField {
        from_json_value(&serde_json::json!({ "type": field_type, "default": default }))
            .expect("config field deserializes")
    }

    fn trait_with_config(
        name: &str,
        config: orbital_core_base::collections::IndexMap<String, ConfigField>,
    ) -> TraitDefinition {
        from_json_value(&serde_json::json!({
            "name": name,
            "linkedEntity": "Item",
            "config": config,
            "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "transitions": [] }
        }))
        .expect("trait deserializes")
    }

    fn persisting_trait(refs: &[(&str, &str)]) -> TraitDefinition {
        let mut td: TraitDefinition = from_json_value(&serde_json::json!({
            "name": "Minter",
            "linkedEntity": "Cursor",
            "config": { "e": { "type": "entity", "default": "AtomRecord" } },
            "stateMachine": {
                "states": [ { "name": "idle", "isInitial": true } ],
                "transitions": [ { "from": "idle", "to": "idle", "event": "GO",
                    "effects": [ ["persist", "create", "@config.e", { "id": "x" }] ] } ]
            }
        }))
        .expect("trait deserializes");
        td.entity_ref_ids = Some(
            refs.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        );
        td
    }

    fn entity_knob(default: &str, ref_id: Option<&str>) -> ConfigField {
        let mut field = config_field("entity", serde_json::json!(default));
        field.ref_id = ref_id.map(str::to_string);
        field
    }

    fn override_entity_knob(over: ConfigField) -> ConfigField {
        let mut td = trait_with_config(
            "Binder",
            <orbital_core_base::collections::IndexMap<_, _>>::from_iter([("who".to_string(), entity_knob("AtomRow", Some("ent_atom")))]),
        );
        let config = <orbital_core_base::collections::IndexMap<_, _>>::from_iter([("who".to_string(), over)]);
        apply_overrides_to_trait(
            &mut td,
            None,
            &orbital_core_base::collections::IndexMap::default(),
            Some(&config),
            None,
            None,
            None,
            false,
            None,
        )
        .expect("overrides apply");
        td.config.expect("config kept").swap_remove("who").expect("knob kept")
    }

    /// G-ORB-622: a call-site value for an `entity`-typed knob replaces the default; the knob's `refId` follows the
    /// value, so the atom's own default entity (no node of the composed program) is never left behind as a dangling id.
    #[test]
    fn a_call_site_entity_value_does_not_keep_the_atoms_ref_id() {
        let forwarded = override_entity_knob(config_field("unknown", serde_json::json!("@config.who")));
        assert_eq!(forwarded.default, Some(SExpression::string("@config.who")));
        assert_eq!(forwarded.ref_id, None, "a forward names no entity: the atom's id is dropped");

        let named = override_entity_knob(entity_knob("AppRow", Some("ent_app")));
        assert_eq!(named.default, Some(SExpression::string("AppRow")));
        assert_eq!(named.ref_id.as_deref(), Some("ent_app"), "the id is the call-site entity's");
    }

    /// Control: a call site that gives the knob no value keeps the atom's default and its id.
    #[test]
    fn control_a_call_site_without_a_value_keeps_the_atoms_default_and_ref_id() {
        let mut silent = config_field("unknown", serde_json::Value::Null);
        silent.default = None;
        let kept = override_entity_knob(silent);
        assert_eq!(kept.default, Some(SExpression::string("AtomRow")));
        assert_eq!(kept.ref_id.as_deref(), Some("ent_atom"));
    }

    /// An atom persisting to an `entity`-typed knob (`persist create @config.e`) keeps the knob DEFAULT's entity in its
    /// `entity_ref_ids`. A call-site override `config { e: MyEntity }` retargets the persist, so the side-map must follow
    /// it: the stale `AtomRecord` id names no node in the consumer's program (`ORB_ID_UNKNOWN_REF`, std-queue's
    /// `jobEntity`).
    #[test]
    fn an_overridden_entity_knob_retargets_the_entity_ref_ids() {
        let mut td = persisting_trait(&[("AtomRecord", "ent-atom-record")]);
        let overrides = <orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
            "e".to_string(),
            config_field("entity", serde_json::json!("MyEntity")),
        )]);
        let entity_ids = <orbital_core_base::collections::IndexMap<_, _>>::from_iter([
            ("MyEntity".to_string(), "ent-my".to_string()),
            ("Cursor".to_string(), "ent-cursor".to_string()),
        ]);
        apply_overrides_to_trait(
            &mut td,
            None,
            &entity_ids,
            Some(&overrides),
            None,
            None,
            None,
            false,
            None,
        )
        .expect("overrides apply");
        let refs = td.entity_ref_ids.as_ref().expect("side-map survives");
        assert_eq!(
            refs.get("MyEntity"),
            Some(&"ent-my".to_string()),
            "{refs:?}"
        );
        assert!(
            !refs.contains_key("AtomRecord"),
            "the default's foreign id must not survive the override: {refs:?}"
        );
    }

    /// Control: with no override the knob keeps its default and so does the side-map; an override that names an
    /// entity the consumer does not declare drops the stale key rather than carry a foreign id.
    #[test]
    fn control_an_unoverridden_entity_knob_keeps_its_entity_ref_ids() {
        let mut td = persisting_trait(&[("AtomRecord", "ent-atom-record")]);
        let entity_ids = <orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
            "Cursor".to_string(),
            "ent-cursor".to_string(),
        )]);
        apply_overrides_to_trait(
            &mut td,
            None,
            &entity_ids,
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .expect("overrides apply");
        assert_eq!(
            td.entity_ref_ids.as_ref().and_then(|m| m.get("AtomRecord")),
            Some(&"ent-atom-record".to_string())
        );
        let mut unknown = persisting_trait(&[("AtomRecord", "ent-atom-record")]);
        let overrides = <orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
            "e".to_string(),
            config_field("entity", serde_json::json!("Elsewhere")),
        )]);
        apply_overrides_to_trait(
            &mut unknown,
            None,
            &entity_ids,
            Some(&overrides),
            None,
            None,
            None,
            false,
            None,
        )
        .expect("overrides apply");
        assert!(unknown
            .entity_ref_ids
            .as_ref()
            .is_none_or(|m| !m.contains_key("AtomRecord")));
    }

    /// A declared `uiTrait : trait = @trait.DefaultForm` atom, composed with
    /// a plain-wiring call-site override `uiTrait: none` (L1 lowers the bare
    /// identifier to the string `"none"`, since it can't see the atom's own
    /// field type at that call site) — post-inline, the folded
    /// `trait_def.config["uiTrait"].default` must be `Null`, not the literal
    /// string `"none"`.
    #[test]
    fn plain_wiring_none_override_canonicalizes_to_null() {
        let mut td = trait_with_config(
            "Body",
            <orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
                "uiTrait".to_string(),
                config_field("trait", serde_json::json!("@trait.DefaultForm")),
            )]),
        );
        let overrides = <orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
            "uiTrait".to_string(),
            config_field("unknown", serde_json::json!("none")),
        )]);
        apply_overrides_to_trait(
            &mut td,
            None,
            &orbital_core_base::collections::IndexMap::default(),
            Some(&overrides),
            None,
            None,
            None,
            false,
            None,
        )
        .expect("overrides apply");

        assert_eq!(
            td.config
                .as_ref()
                .and_then(|c| c.get("uiTrait"))
                .and_then(|f| f.default.as_ref()),
            Some(&SExpression::Null),
            "a plain-wiring `none` override of a trait-typed knob must fold to Null"
        );
    }

    /// A non-trait knob's plain-wiring override of the literal string
    /// `"none"` is an ordinary string value — `field_type != "trait"` must
    /// leave it untouched (no heuristic on the text "none" itself).
    #[test]
    fn plain_wiring_none_override_on_non_trait_knob_is_untouched() {
        let mut td = trait_with_config(
            "Body",
            <orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
                "mode".to_string(),
                config_field("string", serde_json::json!("edit")),
            )]),
        );
        let overrides = <orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
            "mode".to_string(),
            config_field("unknown", serde_json::json!("none")),
        )]);
        apply_overrides_to_trait(
            &mut td,
            None,
            &orbital_core_base::collections::IndexMap::default(),
            Some(&overrides),
            None,
            None,
            None,
            false,
            None,
        )
        .expect("overrides apply");

        assert_eq!(
            td.config
                .as_ref()
                .and_then(|c| c.get("mode"))
                .and_then(|f| f.default.as_ref()),
            Some(&SExpression::String(("none".to_string()).into())),
            "a string-typed knob's literal \"none\" override is an ordinary value, not the unbound sentinel"
        );
    }

    fn wiring(
        field_type: &str,
        source: &str,
    ) -> orbital_core_base::collections::IndexMap<String, ConfigField> {
        let field: ConfigField = from_json_value(&serde_json::json!({
            "type": field_type, "wired": true, "default": source
        }))
        .expect("wired entry deserializes");
        <orbital_core_base::collections::IndexMap<_, _>>::from_iter([("mode".to_string(), field)])
    }

    fn apply_wiring(callee: &str, wired: &str) -> Result<TraitDefinition, InlineError> {
        apply_wiring_in(callee, wired, None)
    }

    fn string_or_number() -> std::collections::BTreeMap<String, Vec<PayloadField>> {
        let members: Vec<PayloadField> = from_json_value(&serde_json::json!([{
            "name": "", "type": "union",
            "properties": [{"name": "string", "type": "string"}, {"name": "number", "type": "number"}]
        }]))
        .expect("union alias members deserialize");
        std::collections::BTreeMap::from([("SN".to_string(), members)])
    }

    fn apply_wiring_in(
        callee: &str,
        wired: &str,
        types: Option<&std::collections::BTreeMap<String, Vec<PayloadField>>>,
    ) -> Result<TraitDefinition, InlineError> {
        let mut td = trait_with_config(
            "Body",
            <orbital_core_base::collections::IndexMap<_, _>>::from_iter([(
                "mode".to_string(),
                config_field(callee, serde_json::json!("edit")),
            )]),
        );
        let overrides = wiring(wired, "@config.source");
        apply_overrides_to_trait(
            &mut td,
            None,
            &orbital_core_base::collections::IndexMap::default(),
            Some(&overrides),
            None,
            None,
            None,
            false,
            types,
        )
        .map(|_| td)
        .map_err(InlineError::from)
    }

    #[test]
    fn a_wired_source_of_another_type_than_the_callee_knob_is_a_shape_mismatch() {
        let err = apply_wiring("string", "number").expect_err("number does not fit string");
        assert_eq!(err.structured_code(), "ORB_T_CONFIG_SHAPE_MISMATCH");
        assert!(err.to_string().contains("mode"), "{err}");
    }

    #[test]
    fn a_wired_number_fits_a_knob_declared_with_a_union_alias_that_has_number_and_a_boolean_does_not(
    ) {
        let types = string_or_number();
        apply_wiring_in("SN", "number", Some(&types)).expect("number is a member of SN");
        apply_wiring_in("SN", "string", Some(&types)).expect("string is a member of SN");
        let err =
            apply_wiring_in("SN", "boolean", Some(&types)).expect_err("boolean is no member of SN");
        assert_eq!(err.structured_code(), "ORB_T_CONFIG_SHAPE_MISMATCH");
    }

    #[test]
    fn a_literal_call_site_value_takes_the_callee_knob_type_and_no_unknown_survives_inlining() {
        let td = apply_wiring("string", "unknown").expect("a literal override folds");
        let knob = &td.config.as_ref().expect("config")["mode"];
        assert_eq!(
            knob.field_type, "string",
            "the callee's declared type is the one kept"
        );
        assert!(td
            .config
            .as_ref()
            .expect("config")
            .values()
            .all(|f| f.field_type != "unknown"));
        let err = apply_wiring("unknown", "unknown")
            .expect_err("control: a callee knob that declares no type is refused");
        assert!(
            err.to_string().contains("mode") && err.to_string().contains("unknown"),
            "{err}"
        );
    }

    fn call_site_null_probe(knob: serde_json::Value, overrides: Option<&str>) -> String {
        let mut td: TraitDefinition = from_json_value(&serde_json::json!({
            "name": "Body",
            "config": { "knob": knob },
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "RUN", "effects": [
                    ["set", "@entity.n", ["if", ["=", "@config.knob", null], 1, 2]]
                ] }]
            }
        }))
        .expect("trait");
        let site = overrides.map(|v| {
            let field: ConfigField =
                from_json_value(&serde_json::json!({ "type": "string", "default": v }))
                    .expect("override");
            <orbital_core_base::collections::IndexMap<_, _>>::from_iter([("knob".to_string(), field)])
        });
        apply_overrides_to_trait(
            &mut td,
            None,
            &orbital_core_base::collections::IndexMap::default(),
            site.as_ref(),
            None,
            None,
            None,
            false,
            None,
        )
        .expect("folds");
        serde_json::to_string(&td.state_machine).expect("machine")
    }

    #[test]
    fn a_call_site_that_leaves_an_optional_knob_unset_folds_it_as_null() {
        let optional = serde_json::json!({ "type": "string", "nullable": true });
        let unset = call_site_null_probe(optional.clone(), None);
        assert!(!unset.contains("@config.knob"), "{unset}");
        let required = call_site_null_probe(
            serde_json::json!({ "type": "string", "nullable": true, "required": true }),
            None,
        );
        assert!(required.contains("@config.knob"), "control: a required knob is not folded: {required}");
        let set = call_site_null_probe(optional, Some("x"));
        assert!(!set.contains("@config.knob"), "{set}");
        assert_ne!(set, unset, "control: a set value takes the other arm");
    }

    #[test]
    fn a_wired_source_that_fits_or_is_untyped_folds_and_is_not_a_declaration() {
        let td = apply_wiring("string", "string").expect("same type fits");
        assert_eq!(
            td.config
                .as_ref()
                .and_then(|c| c.get("mode"))
                .and_then(|f| f.default.as_ref()),
            Some(&SExpression::String("@config.source".to_string().into()))
        );
        apply_wiring("string", "unknown").expect("control: a literal value carries no source type");
        assert!(!wiring("string", "@config.source")["mode"].is_declaration_form());
    }
}

/// The name a listen source resolves to after the call-site renames. The owner's own map
/// decides first; the orbital-wide map covers a source that names an atom trait renamed at
/// some call site. A source that names a trait declared in this orbital stays that trait:
/// an instance may keep the atom trait's name while another instance of the same atom
/// renames it, and the orbital-wide entry for that name must not capture the kept one.
fn renamed_listen_source<'a>(
    own_subs: Option<&'a orbital_core_base::collections::IndexMap<String, String>>,
    rename_map: &'a orbital_core_base::collections::IndexMap<String, String>,
    local_trait_names: &HashSet<String>,
    name: &str,
) -> Option<&'a String> {
    own_subs.and_then(|subs| subs.get(name)).or_else(|| {
        if local_trait_names.contains(name) {
            None
        } else {
            rename_map.get(name)
        }
    })
}

#[cfg(test)]
mod call_site_listen_tests {
    use super::*;

    #[test]
    fn g_orbital_core_186_a_source_naming_a_kept_instance_is_not_captured_by_another_instances_rename() {
        let mut rename_map = orbital_core_base::collections::IndexMap::default();
        rename_map.insert("SetPlanner".to_string(), "LivePlanner".to_string());
        let local: HashSet<String> = ["SetPlanner", "LivePlanner"].into_iter().map(String::from).collect();
        assert_eq!(renamed_listen_source(None, &rename_map, &local, "SetPlanner"), None);
    }

    #[test]
    fn control_g_orbital_core_186_a_source_naming_a_renamed_atom_trait_still_follows_it() {
        let mut rename_map = orbital_core_base::collections::IndexMap::default();
        rename_map.insert("SetPlanner".to_string(), "LivePlanner".to_string());
        let local: HashSet<String> = ["LivePlanner"].into_iter().map(String::from).collect();
        assert_eq!(
            renamed_listen_source(None, &rename_map, &local, "SetPlanner").map(String::as_str),
            Some("LivePlanner")
        );
    }
}

fn source_behavior_of(behavior: &str, alias: &str, original_name: &str) -> Result<SourceBehaviorMetadata, InlineError> {
    let text = |value: &str, what: &str| {
        orbital_core_base::schema::NonEmptyText::new(value.to_string())
            .map_err(|e| InlineError::InvalidReference(format!("source behavior {what}: {e}")))
    };
    Ok(SourceBehaviorMetadata {
        behavior: text(behavior, "behavior")?,
        alias: text(alias, "alias")?,
        original_name: text(original_name, "original name")?,
    })
}

#[cfg(test)]
mod per_use_cached_work_tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use orbital_core_base::schema::Orbital;
    use serde_json::json;

    fn atom(effects: serde_json::Value) -> TraitDefinition {
        from_json_value(&json!({
            "name": "Task",
            "linkedEntity": "Task",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "events": [{ "key": "INIT", "name": "INIT" }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": effects }]
            }
        }))
        .expect("trait")
    }

    fn rebind(td: &mut TraitDefinition) {
        apply_overrides_to_trait(
            td,
            Some(&"Other".to_string()),
            &orbital_core_base::collections::IndexMap::default(),
            None,
            None,
            None,
            None,
            true,
            None,
        )
        .expect("applies");
    }

    #[test]
    fn an_override_that_names_nothing_in_the_machine_leaves_it_shared() {
        let source = atom(json!([["render-ui", "main", { "type": "box" }]]));
        let mut copy = source.clone();
        rebind(&mut copy);
        assert!(
            orbital_core_base::value::Shared::ptr_eq(&source.state_machine, &copy.state_machine),
            "no string names the rebound entity, so the machine is not copied"
        );
    }

    #[test]
    fn control_an_override_that_names_an_entity_in_the_machine_rewrites_a_private_copy() {
        let source = atom(json!([["fetch", "Task"]]));
        let mut copy = source.clone();
        rebind(&mut copy);
        assert!(!orbital_core_base::value::Shared::ptr_eq(&source.state_machine, &copy.state_machine));
        assert!(serde_json::to_string(&copy.state_machine).expect("machine").contains("Other"));
        assert!(!serde_json::to_string(&source.state_machine).expect("machine").contains("Other"));
    }

    fn reference(name: &str, source: &str) -> TraitReference {
        TraitReference::Reference {
            reference: Some(format!("Up.traits.{source}")),
            ref_id: None,
            binding: TraitBinding {
                name: Some(name.to_string()),
                ..Default::default()
            },
        }
    }

    #[test]
    fn the_links_of_an_imported_trait_are_built_once_across_its_uses() {
        let machine = |effects: serde_json::Value| json!({
            "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "INIT", "name": "INIT" }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": effects }] });
        let upstream: Orbital = from_json_value(&json!({
            "name": "UpOrbital",
            "entity": { "name": "Listing", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
            "traits": [
                { "name": "One", "linkedEntity": "Listing", "stateMachine": machine(json!([["render-ui", "main", { "type": "stack", "children": ["@trait.Two"] }]])) },
                { "name": "Two", "linkedEntity": "Listing", "stateMachine": machine(json!([])) }
            ]
        }))
        .expect("orbital");
        let mut ctx = InlineContext::new();
        ctx.add_alias("Up", &upstream);
        let traits = vec![reference("OneA", "One"), reference("OneB", "One"), reference("OneC", "One")];
        super::super::trait_facts::reset_use_builds();
        inline_traits(
            &traits,
            &ctx,
            "<test>",
            &orbital_core_base::collections::IndexMap::default(),
            &mut Vec::new(),
            None,
            None,
            &orbital_core_base::collections::IndexMap::default(),
        )
        .expect("inlines");
        assert_eq!(
            super::super::trait_facts::use_builds(),
            2,
            "One and Two are each walked once for their facts; no use rebuilds the links"
        );
    }
}
