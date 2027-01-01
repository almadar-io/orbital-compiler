//! Comprehensive Orbital Schema Validation
//!
//! This module provides comprehensive validation for OrbitalSchema,
//! porting all TypeScript validators from `builder/packages/shared/src/orbitals/validation/`.
//!
//! # Architecture
//!
//! The validation system is organized into specialized validators:
//!
//! - [`entity`] - Entity structure, fields, types, relations
//! - [`trait_validator`] - Trait refs, categories, state machines
//! - [`page`] - Page structure, paths, traits
//! - [`effect`] - Effect validation (call_service, set, fetch)
//! - [`render_ui`] - Render-UI effects, patterns, props
//! - [`sexpr`] - S-expression semantic validation
//! - [`service`] - Service definitions
//! - [`binding`] - Binding validation (@entity, @payload)
//! - [`icon`] - Lucide icon names
//!
//! # Usage
//!
//! ```rust,ignore
//! use orbital_compiler::phases::validation::{validate_comprehensive_full, SchemaLanguage};
//!
//! let schema = parse_schema(json)?;
//! let result = validate_comprehensive_full(
//!     &schema, None, SchemaLanguage::English, installed_registry,
//! );
//!
//! if !result.is_valid() {
//!     for error in &result.errors {
//!         eprintln!("{}", error);
//!     }
//! }
//! ```

// shared
pub mod error;

// entities — entity shape, mutation and the row store

// identity — identity and access

// traits
#[path = "identity/user_identity.rs"]
pub mod user_identity;

// circuit — Event → Guard → Transition → Effects → UI → Event, and the payloads it carries
#[path = "circuit/emit_payload.rs"]
pub mod emit_payload;
#[path = "circuit/fired_events.rs"]
pub mod fired_events;
#[path = "circuit/guaranteed_payload.rs"]
pub mod guaranteed_payload;
#[path = "circuit/produced_shape.rs"]
pub mod produced_shape;

// expressions — expressions and effects
#[path = "expressions/effect/mod.rs"]
pub mod effect;
#[path = "expressions/sexpr/mod.rs"]
pub mod sexpr;

// types — types, type integrity and time
#[path = "types/config_type.rs"]
pub mod config_type;
#[path = "types/generic_types.rs"]
pub mod generic_types;
#[path = "types/union_arms.rs"]
pub mod union_arms;

// ui — render-ui, patterns, slots, pages
#[path = "ui/page.rs"]
pub mod page;
#[path = "ui/render_ui/mod.rs"]
pub mod render_ui;
#[path = "ui/render_ui_binding.rs"]
pub mod render_ui_binding;
#[path = "ui/sync/mod.rs"]
pub mod sync;

#[path = "report.rs"]
pub mod report;

pub use orbital_core_base::language::canonical_operators;

// Re-export main types
pub use error::{ErrorCode, Severity, ValidationError, ValidationResult};

use orbital_core_base::schema::{EntityDefinition, OrbitalSchema, TraitReference};
use std::collections::HashSet;
use sync::ExtraPatterns;

/// Build a source-tagged path for a trait that names BOTH the orbital and the
/// trait (not just array indices), so validation errors point at the trait the
/// author actually wrote. Indices are retained for disambiguation (e.g. two
/// auto-pulled siblings that share a name). Shared across the validation
/// phases so every `@trait` / `linkedEntity` / `stateMachine` error row reads
/// the same way.
pub(crate) fn trait_path(
    orbital_index: usize,
    orbital_name: &str,
    trait_index: usize,
    trait_ref: &TraitReference,
) -> String {
    let name = match trait_ref {
        TraitReference::Inline(td) => td.name.as_str(),
        TraitReference::Reference {
            binding, reference, ..
        } => binding
            .name
            .as_deref()
            .or(reference.as_deref())
            .unwrap_or("<anonymous>"),
        TraitReference::Bound { .. } => trait_ref.trait_name().unwrap_or("<anonymous>"),
    };
    format!(
        "orbitals[{} ({})].traits[{} ({})]",
        orbital_index, orbital_name, trait_index, name
    )
}

/// Schema language for i18n-aware validation
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SchemaLanguage {
    /// English (default) — applies ASCII naming conventions
    #[default]
    English,
    /// Non-Latin script language (Arabic, etc.) — skips ASCII naming checks
    NonLatin(String),
}

impl SchemaLanguage {
    /// Returns true if ASCII naming conventions (PascalCase, camelCase) should be enforced
    pub fn should_check_ascii_naming(&self) -> bool {
        matches!(self, SchemaLanguage::English)
    }
}

/// Validation context that accumulates errors across all validators
#[derive(Debug, Default)]
pub struct ValidationContext {
    /// Collected validation result
    pub result: ValidationResult,
    /// All entity names for cross-reference validation
    pub entity_names: HashSet<String>,
    /// Entity definitions keyed by name (for relation field validation)
    pub entity_definitions: std::collections::HashMap<String, EntityDefinition>,
    /// Schema language for i18n-aware validation (GAP-V001)
    pub schema_language: SchemaLanguage,
    /// Extra patterns from project-local patterns.json
    pub extra_patterns: Option<ExtraPatterns>,
    /// Services registry projections (action names + per-action param
    /// contracts), loaded from services-registry.json for call-service
    /// validation — one struct so the two can never drift.
    pub service_registry: crate::embedded::ServiceRegistryData,
    /// The payload fields every producer of an event sets, worked out once for the program this context checks.
    pub guaranteed: orbital_core_eval::type_scope::trait_scopes::GuaranteedPayloads,
}

impl ValidationContext {
    /// Create a new validation context
    pub fn new() -> Self {
        Self::default()
    }


    /// Add an error to the context
    pub fn add_error(&mut self, error: ValidationError) {
        self.result.add_error(error);
    }

    /// Add multiple errors
    pub fn add_errors(&mut self, errors: impl IntoIterator<Item = ValidationError>) {
        self.result.add_errors(errors);
    }

    /// Merge another result
    pub fn merge(&mut self, result: ValidationResult) {
        self.result.merge(result);
    }

    /// Check if validation is passing
    pub fn is_valid(&self) -> bool {
        self.result.is_valid()
    }

    /// Get the final result
    pub fn into_result(self) -> ValidationResult {
        self.result
    }
}

/// Standard library trait names that are always valid
pub const STD_TRAITS: &[&str] = &[
    // Interaction traits
    "std/Form",
    "std/List",
    "std/Detail",
    "std/Dashboard",
    "std/Search",
    "std/Filter",
    "std/Sort",
    "std/Pagination",
    // Integration traits
    "std/Auth",
    "std/Analytics",
    "std/Notifications",
    // Game traits
    "std/GameLoop",
    "std/Physics",
    "std/Collision",
    "std/Input",
    "std/Renderer",
];

/// Check if a trait name is a standard library trait
pub fn is_std_trait(name: &str) -> bool {
    STD_TRAITS.contains(&name) || name.starts_with("std/")
}

/// Iterate every inline trait definition in the schema, yielding the trait and
/// its canonical validation path (`orbitals[i].traits[j]`).
///
/// Reference traits are skipped — they are resolved by the inline phase before
/// validation runs, so per-trait validators only see `TraitReference::Inline`.
/// This collapses the `for orbital { for trait { if let Inline } }` boilerplate
/// repeated across the per-trait validators.
pub fn inline_traits(
    schema: &OrbitalSchema,
) -> impl Iterator<Item = (std::sync::Arc<orbital_core_base::schema::TraitDefinition>, String)> + '_ {
    use orbital_core_base::schema::TraitReference;
    schema.orbitals.iter().enumerate().flat_map(|(i, orbital)| {
        orbital.traits.iter().enumerate().filter_map(move |(j, trait_ref)| match trait_ref {
            TraitReference::Inline(_) | TraitReference::Bound { .. } => orbital_core_eval::link::linked(trait_ref)
                .map(|trait_def| (trait_def, trait_path(i, &orbital.name, j, trait_ref))),
            TraitReference::Reference { .. } => None,
        })
    })
}

/// `check` for every trait of the program, in program order, on every core for a large one: what one trait answers
/// depends on no other trait's answer.
pub(crate) fn each_trait(
    schema: &OrbitalSchema,
    ctx: &mut ValidationContext,
    check: impl Fn(&ValidationContext, &orbital_core_eval::type_scope::declared_types::DeclaredTypes<'_>, &orbital_core_base::schema::Orbital, &orbital_core_base::schema::TraitDefinition, &str) -> ValidationResult + Sync,
) {
    let work: Vec<(usize, usize)> = schema.orbitals.iter().enumerate().flat_map(|(oi, orbital)| (0..orbital.traits.len()).map(move |ti| (oi, ti))).collect();
    let shared: &ValidationContext = ctx;
    let answers = crate::phases::workers::on_workers(
        &work,
        4,
        || orbital_core_eval::type_scope::declared_types::DeclaredTypes::new(schema),
        |declared, part| {
            let mut result = ValidationResult::new();
            for (oi, ti) in part {
                let orbital = &schema.orbitals[*oi];
                let trait_ref = &orbital.traits[*ti];
                if let Some(trait_def) = orbital_core_eval::link::linked(trait_ref) {
                    result.merge(check(shared, declared, orbital, &trait_def, &trait_path(*oi, &orbital.name, *ti, trait_ref)));
                }
            }
            result
        },
    );
    for answer in answers {
        ctx.merge(answer);
    }
}

/// Valid UI slots. Mirrors `UI_SLOTS` in `@almadar/core`
/// (`packages/almadar-core/src/types/effect.ts`) exactly — the TS array is
/// canonical; this list must stay in lockstep with it (see
/// `valid_slots_matches_canonical_ts_source` in this module's tests).
pub const VALID_SLOTS: &[&str] = &[
    // App slots
    "main",
    "sidebar",
    "dock",
    "modal",
    "drawer",
    "overlay",
    "center",
    "toast",
    "floating",
    "system",
    "content",
    "screen",
    // Game HUD slots
    "hud",
    "hud-top",
    "hud-bottom",
    "hud.health",
    "hud.score",
    "hud.inventory",
    "hud.stamina",
    // Game overlay slots
    "overlay.inventory",
    "overlay.dialogue",
    "overlay.menu",
    "overlay.pause",
];

/// Valid field types: core's `FIELD_TYPE_NAMES`, the one list.
pub const VALID_FIELD_TYPES: &[&str] = orbital_core_base::schema::FIELD_TYPE_NAMES;

/// Valid page view types
pub const VALID_VIEW_TYPES: &[&str] = &["list", "detail", "create", "edit", "dashboard", "custom"];

/// Reserved socket event names
pub const RESERVED_SOCKET_EVENTS: &[&str] = &[
    "INIT",
    "ERROR",
    "CONNECT",
    "DISCONNECT",
    "RECONNECT",
    "HEARTBEAT",
    "connection",
    "disconnect",
    "error",
];

/// Run comprehensive validation with an EMPTY service registry: no keyed
/// call-service payload shape, no `ORB_CALL_SERVICE_RESULT_HAS_KEY`. For tests
/// whose fixtures declare no services; production goes through
/// [`validate_comprehensive_full`] with the installed registry.
pub fn validate_comprehensive_without_services(schema: &OrbitalSchema) -> ValidationResult {
    validate_comprehensive_full(
        schema,
        None,
        SchemaLanguage::English,
        crate::embedded::ServiceRegistryData::default(),
    )
}

/// Run comprehensive validation with all options including the service action
/// registry.
// `validate_comprehensive_full_with_phase_f` (the `phase_f_strict: bool`
// toggle) was removed 2026-09-02 along with the legacy `warning()` severity
// alias: the toggle only selected between two spellings of the same blocking
// severity, so "non-strict" was never a real mode.
pub fn validate_comprehensive_full(
    schema: &OrbitalSchema,
    extra_patterns: Option<ExtraPatterns>,
    schema_language: SchemaLanguage,
    service_registry: crate::embedded::ServiceRegistryData,
) -> ValidationResult {
    let mut ctx = ValidationContext::new();
    ctx.extra_patterns = extra_patterns;
    ctx.schema_language = schema_language;
    ctx.service_registry = service_registry;

    let mut linked = schema.clone();
    if let Err(refused) = orbital_core_eval::link::link(&mut linked) {
        ctx.add_error(ValidationError::error(ErrorCode::LinkRefused, "orbitals", refused.to_string()));
        return ctx.into_result();
    }
    let schema = &linked;

    // Phase 1: Collect names for cross-reference validation
    collect_names(schema, &mut ctx);

    // Phase 2: Entity validation
    config_type::validate_all_entity_field_defaults(schema, &mut ctx);

    // Phase 3: Trait validation

    // Phase 3b: Config type validation (slot/pattern defaults)
    config_type::validate_all_config_types(schema, &mut ctx);

    // Phase 3c: `emits { @config.<knob> -> ... }` references left
    // unresolved by inline (unknown knob / non-string / no default).

    // Phase 4: Page validation
    page::validate_all_pages(schema, &mut ctx);

    // Phase 5: Effect validation
    effect::validate_all_effects(schema, &mut ctx);

    // Phase 5b: V2 Phase 0 P0.7 — emit-literal payload shape checks
    // (missing required, extra field, primitive type mismatch). Runs
    // after effect because it reuses emit-declaration data effect
    // collected via `trait_def.emits`. Error severity.
    emit_payload::validate_all_emit_payloads(schema, &mut ctx);

    // Phase 5c: Phase F.2 cross-emitter declared-payload consensus.
    // Compares every event's declared payload across all traits that emit
    // it; errors when two emitters disagree on the field list.

    // Phase 5d: Listen-trigger-matched backstop. Runs POST-inline so the
    // `events: { OLD: NEW }`-rename variant is caught — a `listens { Src.EVENT
    // -> TRIGGER }` whose TRIGGER has no matching transition in the same trait
    // is a silent dead wire. Error severity.

    // Phase 5e: Gate C of the type-integrity campaign — hard error for
    // generic types (json / shapeless object / any) in declaration
    // positions.
    generic_types::validate_generic_types(schema, &mut ctx);
    union_arms::validate_union_arms(schema, &mut ctx);

    // Phase 5e': a bridged embed (`behavior/apply` with `bridge`) whose events the
    // host never sends or never handles is a dead wire.

    // Phase 6: Render-UI validation
    render_ui::validate_all_render_ui(schema, &mut ctx);

    // Phase 8: S-expression validation
    sexpr::validate_all_sexprs(schema, &mut ctx);

    // Phase 9: Service validation

    // Phase 9b: Theme validation

    // Phase 11b: Sigil context validation (Phase 3.4 of Lolo v3 plan)

    // Phase 11c: Cross-registry consistency (Phase 3.5 of Lolo v3 plan)

    // Phase 11c2: `[identity]` entity rules — the declared shape of `@user`.
    // No-ops entirely when the program declares no identity entity. Runs
    // post-inline so config knob defaults carry their call-site values.

    // Phase 11c3: entity access directives (`@read`/`@create`/`@update`/
    // `@delete`) — field/binding checks on the four per-row authorization
    // predicates. Runs immediately after identity for the same reason (needs
    // the resolved `[identity]` entity, post-inline).

    // Phase 11d: Multi-trait entity-mutation trio (SPLIT_ENTITY_MUTATION /
    // SharedEntityFieldConflict / SharedEntityRenderAuthority). Runs
    // post-inline so the fully `uses`-composed trait set and each entity's
    // `shared`/`persistence` flags are visible.

    // Phase 13: Icon validation

    // Phase 14: Rabit V4 dual-carry id integrity (ORB_ID_*). No-op on legacy
    // id-free `.orb`; errors on dangling/kind-mismatched/name-drifted id edges,
    // warns on stale ledger rows.

    // Phase 15: orbital-import declared config forwarding (ORB_O_CONFIG_DEAD_KNOB,
    // Almadar_Orbital_Import.md §4.5). Post-inline so every trait in the
    // flattened schema is visible as a candidate forwarder.

    // Rung 2 (2026-09-24): client-ticked `[runtime]` frames need `[client]` traits.

    ctx.into_result()
}

/// Collect all names for cross-reference validation (Phase 1)
fn collect_names(schema: &OrbitalSchema, ctx: &mut ValidationContext) {
    for orbital in &schema.orbitals {
        // Entity name and definition (only for inline entities, not references)
        if let Some(entity) = orbital.entity.as_inline() {
            ctx.entity_names.insert(entity.name.clone());
        }

        // Gap #22 — auxiliary entities are imported atom entities surfaced
        // when a trait reference omits the `-> Entity` rebind at the call
        // site (populated by the inline phase). Register their names AND
        // definitions so trait-validator's linkedEntity check, fetch /
        // persist effect validators, and any downstream lookup all accept
        // them as legitimate orbital-scope entities.
        if let Some(aux_list) = &orbital.auxiliary_entities {
            for aux_ref in aux_list {
                if let Some(aux_entity) = aux_ref.as_inline() {
                    ctx.entity_names.insert(aux_entity.name.clone());
                }
            }
        }

        // `expects entity X` — the consumer's promise that a sibling provides
        // X. Names only (never `entity_definitions`: an expectation carries no
        // field authority), so relation fields, persist/fetch targets, and
        // `linkedEntity` rebinds naming X resolve standalone. A genuinely
        // absent provider is caught by the compose link-check
        // (`ORB_S_EXPECTATION_UNSATISFIED`), never here.
        for name in crate::phases::inline::expected_entity_names(orbital) {
            ctx.entity_names.insert(name.to_string());
        }
    }

    ctx.entity_definitions = entity_definitions_of(schema);
}

/// The field authority of each entity the program declares inline (primary and auxiliary). A primary name declared
/// in more than one orbital (the grouping ORB_X_DUPLICATE_ENTITY reports; auxiliary entities repeat legitimately) is
/// ambiguous, which orbital's field list being unknown, and carries none, so field-level checks leave the duplicate
/// finding as the one actionable error; its name stays registered elsewhere, so existence checks
/// (linkedEntity, fetch targets) still pass.
pub(crate) fn entity_definitions_of(schema: &OrbitalSchema) -> std::collections::HashMap<String, EntityDefinition> {
    let mut primary_names: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut duplicated: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut definitions = std::collections::HashMap::new();
    for orbital in &schema.orbitals {
        if let Some(entity) = orbital.entity.as_inline() {
            if !primary_names.insert(entity.name.as_str()) {
                duplicated.insert(entity.name.clone());
            }
            definitions.insert(entity.name.clone(), entity.clone());
        }
        for aux in orbital.auxiliary_entities.iter().flatten() {
            if let Some(aux) = aux.as_inline() {
                definitions.insert(aux.name.clone(), aux.clone());
            }
        }
    }
    for name in &duplicated {
        definitions.remove(name);
    }
    definitions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_std_trait() {
        assert!(is_std_trait("std/Form"));
        assert!(is_std_trait("std/List"));
        assert!(is_std_trait("std/CustomTrait"));
        assert!(!is_std_trait("CustomTrait"));
        assert!(!is_std_trait("Form"));
    }

    /// Three hundred traits over the limit of one thread, every one with the same two faults: each is reported, and in
    /// the order the program holds the traits.
    #[test]
    fn a_large_programs_findings_stand_in_program_order_and_none_is_missing() {
        let traits: Vec<serde_json::Value> = (0..300)
            .map(|n| {
                serde_json::json!({
                    "name": format!("T{n}"), "linkedEntity": "Row",
                    "emits": [{ "event": "SAID", "payloadSchema": [{ "name": "text", "type": "string", "required": true }] }],
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "GO", "name": "Go" }, { "key": "SAID", "name": "Said" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "SAID", { "text": 5 }], ["no/such-operator", 1]] }],
                    },
                })
            })
            .collect();
        let schema: OrbitalSchema = orbital_core_base::json_value::from_json_str(&serde_json::json!({
            "name": "Large", "version": "1.0.0",
            "orbitals": [{ "name": "Main", "entity": { "name": "Row", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] }, "traits": traits, "pages": [] }],
        }).to_string())
        .unwrap();
        let errors = validate_comprehensive_without_services(&schema).errors;
        let of_trait = |path: &str| path.split("traits[").nth(1).and_then(|rest| rest.split([' ', ']']).next()).and_then(|n| n.parse::<usize>().ok());
        let mut by_code: std::collections::BTreeMap<String, Vec<usize>> = Default::default();
        for error in &errors {
            by_code.entry(error.code.to_string()).or_default().extend(of_trait(&error.path));
        }
        let all: Vec<usize> = (0..300).collect();
        let whole = by_code.values().filter(|found| { let mut once = (*found).clone(); once.dedup(); once == all }).count();
        assert!(whole >= 2, "two faults, each reported for all 300 traits in order: {:?}", by_code.iter().map(|(code, found)| (code, found.len())).collect::<Vec<_>>());
        assert!(by_code.values().all(|found| found.is_sorted()), "{by_code:?}");
    }

    #[test]
    fn test_validation_context() {
        let mut ctx = ValidationContext::new();
        assert!(ctx.is_valid());

        ctx.add_error(ValidationError::error(
            ErrorCode::EntityMissingName,
            "test",
            "test error",
        ));
        assert!(!ctx.is_valid());
    }

    /// Parity gate: `VALID_SLOTS` must match `UI_SLOTS` in
    /// `packages/almadar-core/src/types/effect.ts` exactly. Nothing to diff
    /// against at test time, so this pins the expected set inline — if
    /// `UI_SLOTS` changes, this test must be hand-updated to match.
    #[test]
    fn valid_slots_matches_canonical_ts_source() {
        const CANONICAL: &[&str] = &[
            "main",
            "sidebar",
            "dock",
            "modal",
            "drawer",
            "overlay",
            "center",
            "toast",
            "floating",
            "system",
            "content",
            "screen",
            "hud",
            "hud-top",
            "hud-bottom",
            "hud.health",
            "hud.score",
            "hud.inventory",
            "hud.stamina",
            "overlay.inventory",
            "overlay.dialogue",
            "overlay.menu",
            "overlay.pause",
        ];
        assert_eq!(
            VALID_SLOTS, CANONICAL,
            "VALID_SLOTS drifted from UI_SLOTS in \
             packages/almadar-core/src/types/effect.ts — update whichever side is stale"
        );
    }
}

#[cfg(test)]
mod valid_field_types_tests {
    use super::VALID_FIELD_TYPES;
    use orbital_core_base::schema::FieldType;

    #[test]
    fn the_behavior_value_types_are_valid_field_types() {
        for ty in [FieldType::Trait, FieldType::Orbital, FieldType::Behavior, FieldType::CallKey, FieldType::Int, FieldType::Tuple] {
            let name = serde_json::to_value(&ty).expect("serializes");
            let name = name.as_str().expect("a string tag");
            assert!(
                VALID_FIELD_TYPES.contains(&name),
                "{name} missing from VALID_FIELD_TYPES"
            );
        }
    }

    #[test]
    fn g_std_145_the_compilers_field_types_are_cores_one_list() {
        assert_eq!(VALID_FIELD_TYPES, orbital_core_base::schema::FIELD_TYPE_NAMES);
        for name in ["i64", "f64"] {
            assert!(VALID_FIELD_TYPES.contains(&name), "{name} missing");
        }
    }
}
