//! Inline Phase
//!
//! Resolves `uses` declarations and inlines external references.
//!
//! This phase runs between Enrich and Resolve. It:
//! 1. Processes `uses` declarations in each orbital
//! 2. Loads external .orb files via the loader
//! 3. Replaces references with inline definitions
//!
//! Reference formats:
//! - `"Alias.entity"` → Entity from the aliased orbital
//! - `"Alias.traits.TraitName"` → Trait by name from aliased orbital
//! - `"Alias.pages.PageName"` → Page by name from aliased orbital
//! - `"Alias.theme"` → Theme from aliased schema
//! - `"Alias.services.ServiceName"` → Service by name from aliased orbital

mod context;
mod effect_row;
mod entity;
mod event_id_hygiene;
mod trait_facts;
mod trait_id_hygiene;
mod host_entity;
mod identity_normalize;
mod orbital;
mod page;
mod qualify;
pub(crate) mod rewrite;
mod service;
pub(crate) mod sigil_types;
mod splice;
#[path = "trait.rs"]
mod r#trait;
mod trait_value_refs;

// V4-W4 pre-inline identity normalization — rewrite id-carrying entity tokens to
// their current declaration name so a post-stamp rename resolves through the
// name-based inliner + validators (compiled-path twin of the runtime's
// `resolveEntityTokensById`). Called from `phases::resolve_schema_with_path`.
pub use identity_normalize::normalize_identity_tokens;
use orbital_core_base::schema::instantiate::{rewrite_trait_embed_tokens, swap_event_ids};
use orbital_core_eval::link::{edit_bodies, edit_linked};
use std::sync::Arc;

/// Rename records carry no wall-clock time: a resolve is a pure function of its input.
const RENAME_UNSTAMPED: &str = "";

// Re-exports so the orchestration fns below — and the in-module
// `#[cfg(test)] mod tests { use super::*; }` block — keep resolving every helper
// under its original unqualified name after the split into submodules.
use context::{parse_reference, InlineContext, ParsedReference};
use entity::{
    collect_trait_referenced_entity_fields, inline_entity, merge_imported_entity_fields,
    merge_field_disagreements, merge_into_expected_entity_shape, merge_into_named_entity, trait_referenced_fields_of_entity_recursive,
};
use page::inline_pages;
use r#trait::{alias_kept_entities, inline_traits, ConfigScopes, ForwardRungs};
pub(crate) use r#trait::sibling_trait_refs_of;
use orbital_core_eval::link::override_fold::fold_declared_config_override;
use orbital_core_base::schema::instantiate::rename_relation_targets_in_fields;
// Diagnostics collected while resolving `orbital X = Alias.orbitals.Y { … }`
// references — re-exported so `phases::validation` (W4-R) can name them.
use orbital::{
    derive_materialized_id, effective_page_remap,
    materialized_primary_entity, materialized_trait_subs, only_closure,
    reads_any, trait_refs_unmemoized,
    resolve_orbital_reference, ConsumerScope, OrbitalRefSinks, SiblingImportInfo,
};
pub use orbital::{OrbitalRefDiagnostic, UsesConfigSite};
pub(crate) use orbital::{expected_entity_names, expected_entity_shape};
use orbital_core_eval::link::overrides::{EffectKnobRead, GatedOsUses};
use rewrite::{apply_inline_config_defaults, trait_ref_name};
use service::inline_services;
use splice::splice_lambda_trait_refs;

// Test-only helpers exercised directly by the unit tests below; gated so a
// non-test build doesn't flag them as unused.
#[cfg(test)]
use orbital_core_eval::link::overrides::{apply_overrides_to_trait, Overrides};
#[cfg(test)]
use orbital_core_base::schema::instantiate::{rewrite_entity_refs, rewrite_identifiers};

use crate::loader::{ExternalOrbitalLoader, ImportChain, LoaderConfig, LoaderError};
use orbital_core_base::schema::{
    ConfigField, ConfigProvenanceRecord, EntityDefinition, EntityRef, ExpectDeclaration,
    ListenSource, Orbital, OrbitalSchema, PageRef, PayloadField, SchemaMetadata, ThemeRef,
    TraitBinding, TraitDefinition, TraitReference,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use thiserror::Error;

// orbital_core schema types referenced only by the `tests` module via
// `use super::*`. Gated so a non-test build doesn't flag them as unused.
#[cfg(test)]
use orbital_core_base::schema::{
    EntityRefExtends, FieldDefinition, SExpression, ServiceDefinition, ServiceRef,
    ServiceRefObject,
};

// ============================================================================
// Errors
// ============================================================================

#[derive(Debug, Error)]
pub enum InlineError {
    #[error("Loader error: {0}")]
    Loader(#[from] LoaderError),

    #[error("Invalid reference format: {0}")]
    InvalidReference(String),

    #[error("Unknown alias: {0}")]
    UnknownAlias(String),

    #[error("Entity not found in orbital '{0}'")]
    EntityNotFound(String),

    #[error("Trait '{0}' not found in orbital '{1}'")]
    TraitNotFound(String, String),

    #[error("Page '{0}' not found in orbital '{1}'")]
    PageNotFound(String, String),

    #[error("`{list}` names '{name}', and orbital '{orbital}' has no trait of that name; its traits are: {available}")]
    UnknownCompositionName {
        list: &'static str,
        name: String,
        orbital: String,
        available: String,
    },

    #[error("Service '{0}' not found in orbital '{1}'")]
    ServiceNotFound(String, String),

    #[error("Orbital '{0}' not found in imported behavior '{1}'")]
    OrbitalNotFound(String, String),

    #[error("The import '{0}' has no source file to address a reference declaration in")]
    ReferenceFileUnknown(String),

    #[error("Theme not found in schema '{0}'")]
    ThemeNotFound(String),

    #[error("The program could not be read as written: {0}")]
    Walk(#[from] orbital_core_base::serde_walk::WalkError),

    #[error(
        "Trait '{name}' has multiple references with conflicting names at {path}. \
         Provide a `name` override on at least one reference to disambiguate."
    )]
    DuplicateTraitName {
        /// The colliding trait name. Carried verbatim so callers can match
        /// on the conflict without reparsing the formatted message.
        name: String,
        /// Source-tagged path to the conflicting trait reference, e.g.
        /// `orbitals[name=CartItemOrbital].traits[5]`. Empty when the
        /// error originated outside an orbital context (test fixtures).
        /// Consumed by `orbital-cli`'s validation JSON output so the
        /// agent's dispatcher can route UPDATE_SPEC by orbital owner.
        path: String,
    },

    #[error(
        "Trait '{name}' keeps its own state machine (multiple states, listens, ticks, guards, \
         or non-render effects) and cannot be expanded per list item at {path} — per-item \
         interactive traits are not supported; use the list pattern's item events"
    )]
    LambdaStatefulTrait {
        /// The referenced trait that failed the structural render-only test.
        name: String,
        /// Source-tagged path to the host trait whose lambda references it.
        path: String,
    },

    #[error(
        "Emit '{event}' from inline-expanded trait '{name}' collides with an emit already \
         declared on trait '{host}' with a different payload shape at {path} — rename one \
         or align the payload declarations"
    )]
    EmitMergeConflict {
        /// The colliding event name.
        event: String,
        /// The spliced wrapper trait contributing the emit.
        name: String,
        /// The host trait the emit was being merged into.
        host: String,
        /// Source-tagged path to the host trait.
        path: String,
    },

    #[error(
        "Struct-alias '{name}' at {path} is declared BOTH locally and by an imported trait's \
         `::` argument / declaration default with a DIFFERENT shape — ambiguity is never \
         resolved silently. Rename one of the two declarations."
    )]
    ConflictingTypeAlias {
        /// The colliding struct-alias name.
        name: String,
        /// Source-tagged path to the consuming orbital.
        path: String,
    },

    #[error(
        "Type '{name}' at {path} is declared by behavior {owner}, not by this program. A behavior declares its own \
         types and none is imported: declare '{name}' here, or share the shape through a std entity."
    )]
    TypeImportRefused {
        /// The type name as the declaring behavior wrote it.
        name: String,
        /// The behavior that declares it.
        owner: String,
        /// Source-tagged path to the consuming orbital.
        path: String,
    },

    #[error("{0}")]
    AmbiguousTypeName(Box<AmbiguousTypeName>),

    #[error(
        "Entity '{entity}' bound by a pulled sibling at {path} is declared by both {first} and {second} with DIFFERENT fields; \
         reference only the orbital whose entity is meant, or rename one of the two."
    )]
    AmbiguousSiblingEntity {
        /// The entity name both referenced orbitals declare.
        entity: String,
        /// The first referenced orbital declaring it.
        first: String,
        /// The second, differing one.
        second: String,
        /// Source-tagged path to the composing orbital.
        path: String,
    },

    #[error("{0}")]
    EntityFieldDisagrees(Box<EntityFieldDisagrees>),

    #[error(
        "Orbital import `listens` at {path} routes into '{target}', which is not a trait of the imported set (after omit/only)"
    )]
    OrbitalRefListenTargetUnknown {
        /// The upstream trait name the route names as its target.
        target: String,
        /// Source-tagged path to the importing orbital.
        path: String,
    },

    #[error(
        "Orbital import `listens` at {path} routes from '{from_trait}', which is neither a trait of the imported set (after omit/only) nor a trait authored in the import body; the imported traits are: {candidates}"
    )]
    OrbitalRefListenSourceUnknown {
        /// The trait name the route names as its source.
        from_trait: String,
        /// The imported set's trait names, sorted, so the author sees what the name could mean.
        candidates: String,
        /// Source-tagged path to the importing orbital.
        path: String,
    },

    #[error("Duplicate import alias '{alias}' at {path} — each `uses` alias names one import")]
    DuplicateUseAlias {
        /// The alias declared more than once in one orbital's `uses`.
        alias: String,
        /// Source-tagged path to the repeated declaration.
        path: String,
    },

    #[error(
        "'{alias}' is imported with `uses lazy` at {path}, so only a whole page-bearing \
         `orbital X = {alias}.orbitals.Y` can use it — its traits, entity and pages are not \
         available to an eager orbital"
    )]
    LazyEagerRef { alias: String, path: String },

    #[error(
        "Orbital '{orbital}' is imported lazily but declares no pages, so nothing can ever load it"
    )]
    LazyNoPages { orbital: String },

    #[error(
        "Orbital '{orbital}' references a `uses lazy` import; split it out with \
         `phases::lazy::join_lazy` before inlining"
    )]
    LazyNotSplit { orbital: String },

    #[error(
        "Page reference '{reference}' at {path} sets `access: public` on an upstream page declared \
         `access: authenticated` — an import cannot weaken inherited protection"
    )]
    PageAccessWeakened { reference: String, path: String },

    #[error(
        "Page reference '{reference}' at {path} is written as `{found}` but the page it references is `{expected}`; \
         restate the referenced page's protocol word"
    )]
    PageProtocolMismatch { reference: String, path: String, expected: String, found: String },

    #[error("Behavior value '{literal}' at {path} does not resolve: {reason}")]
    BehaviorRefUnresolved {
        literal: String,
        path: String,
        reason: String,
    },

    #[error(
        "`behavior/ref` at {path} takes a computed argument; a behavior that comes from data \
         must arrive as a `behavior` value (the `value` of a `program/eval` result or a catalog \
         entry), not as text re-parsed at run time"
    )]
    BehaviorRefNotLiteral { path: String },

    #[error(
        "Trait '{trait_name}' wires config knob '{knob}' from a source of type `{wired}`, but the knob is declared `{declared}`"
    )]
    ConfigWiringTypeMismatch {
        trait_name: String,
        knob: String,
        wired: String,
        declared: String,
    },

    #[error(
        "Trait '{trait_name}' keeps config knob '{knob}' typed `unknown` after inlining; a call-site value takes the callee knob's declared type, so the callee must declare one"
    )]
    UnstampedConfigKnob { trait_name: String, knob: String },

    #[error(
        "Trait '{trait_name}' declares delivery of '{trigger}' per a key, and the call site's listens restates a route to '{trigger}' without `per`: a listens override replaces the atom's set, so restate the `per` clause with the route"
    )]
    ListenKeyDropped { trait_name: String, trigger: String },

    #[error("`unquote` at {path} appears outside a quasiquote body")]
    UnquoteOutsideQuasiquote { path: String },

    #[error(
        "Trait '{trait_name}' renames event '{event}' but {site} carries no id; the program is not stamped"
    )]
    UnknownEventRef {
        trait_name: String,
        event: String,
        site: String,
    },

    #[error(
        "Trait '{trait_name}' at {path} types a record over '{shape}', whose declared shape cannot be closed: {reason}. \
         A typed `let` over it would be checked against nothing; give the field a type with a shape"
    )]
    EntityShapeUnclosed {
        trait_name: String,
        /// The entity or type name whose shape the closure could not build.
        shape: String,
        /// The member and gap the shape builder named.
        reason: String,
        path: String,
    },

    #[error("{0}")]
    LanguageData(#[from] orbital_core_base::language_data::LanguageDataError),
}

#[derive(Debug, Error)]
#[error(
    "Type name '{name}' is declared by {first} and by {second} with DIFFERENT shapes ({difference}); \
     a named type is one program-wide name, so one of the two would silently stand in for \
     the other. Rename one of the two declarations."
)]
pub struct AmbiguousTypeName {
    /// The type name both declarations carry.
    pub name: String,
    /// The first declaration's owner (`orbital 'X'` or `the program`).
    pub first: String,
    /// The second, differing declaration's owner.
    pub second: String,
    /// The first differing members: name with both types, or which side alone declares it.
    pub difference: String,
    /// Source-tagged path to the second declaration.
    pub path: String,
}

#[derive(Debug, Error)]
#[error(
    "Entity '{target}' (at {path}) already declares field '{field}' as {declared}, and the composed entity '{composed}' \
     carries '{field}' as {carried}; one declaration would stand in for the other and the kernel would refuse the \
     rows the other writes. Rename one of the two fields, or map the entities with `fields {{ ... }}` so they stop sharing the name."
)]
pub struct EntityFieldDisagrees {
    /// The entity the merge lands on.
    pub target: String,
    /// The composed entity whose field was carried.
    pub composed: String,
    /// The field both declare.
    pub field: String,
    /// The target's declaration of it.
    pub declared: String,
    /// The composed entity's declaration of it.
    pub carried: String,
    /// Source-tagged path to the orbital holding the target.
    pub path: String,
}

impl From<orbital_core_base::schema::instantiate::InstantiateError> for InlineError {
    fn from(error: orbital_core_base::schema::instantiate::InstantiateError) -> Self {
        match error {
            orbital_core_base::schema::instantiate::InstantiateError::UnknownEventRef { trait_name, event, site } => {
                InlineError::UnknownEventRef { trait_name, event, site }
            }
            orbital_core_base::schema::instantiate::InstantiateError::ListenKeyDropped { trait_name, trigger } => {
                InlineError::ListenKeyDropped { trait_name, trigger }
            }
        }
    }
}

impl From<orbital_core_eval::link::overrides::LinkError> for InlineError {
    fn from(error: orbital_core_eval::link::overrides::LinkError) -> Self {
        use orbital_core_eval::link::overrides::LinkError;
        match error {
            LinkError::ConfigWiringTypeMismatch { trait_name, knob, wired, declared } => {
                InlineError::ConfigWiringTypeMismatch { trait_name, knob, wired, declared }
            }
            LinkError::UnstampedConfigKnob { trait_name, knob } => InlineError::UnstampedConfigKnob { trait_name, knob },
            LinkError::Instantiate(error) => InlineError::from(error),
        }
    }
}

impl InlineError {
    /// Structured path to the source-position that produced this error,
    /// when the variant carries one. Returns an empty string for
    /// variants that don't yet have a path (gap closure ongoing).
    pub fn structured_path(&self) -> &str {
        match self {
            InlineError::DuplicateTraitName { path, .. } => path,
            InlineError::LambdaStatefulTrait { path, .. } => path,
            InlineError::EmitMergeConflict { path, .. } => path,
            InlineError::ConflictingTypeAlias { path, .. } => path,
            InlineError::AmbiguousTypeName(detail) => &detail.path,
            InlineError::AmbiguousSiblingEntity { path, .. } => path,
            InlineError::EntityFieldDisagrees(detail) => &detail.path,
            InlineError::TypeImportRefused { path, .. } => path,
            InlineError::DuplicateUseAlias { path, .. } => path,
            InlineError::OrbitalRefListenTargetUnknown { path, .. } => path,
            InlineError::OrbitalRefListenSourceUnknown { path, .. } => path,
            InlineError::LazyEagerRef { path, .. } => path,
            InlineError::PageAccessWeakened { path, .. } => path,
            InlineError::PageProtocolMismatch { path, .. } => path,
            InlineError::BehaviorRefUnresolved { path, .. } => path,
            InlineError::BehaviorRefNotLiteral { path } => path,
            InlineError::UnquoteOutsideQuasiquote { path } => path,
            InlineError::EntityShapeUnclosed { path, .. } => path,
            _ => "",
        }
    }

    /// Stable diagnostic code for this inline-phase error, mirroring the
    /// validator's `ErrorCode::as_str()` vocabulary. Variants without a
    /// dedicated code fall back to the generic `INLINE_ERROR` tag so the CLI
    /// JSON output carries a concrete `ORB_*` code where one exists.
    pub fn structured_code(&self) -> &'static str {
        match self {
            InlineError::DuplicateTraitName { .. } => "ORB_T_DUPLICATE_NAME",
            InlineError::LambdaStatefulTrait { .. } => T_LAMBDA_STATEFUL_TRAIT.code,
            InlineError::EmitMergeConflict { .. } => T_EMIT_MERGE_CONFLICT.code,
            InlineError::ConflictingTypeAlias { .. } => T_CONFLICTING_TYPE_ALIAS.code,
            InlineError::AmbiguousTypeName(_) => T_AMBIGUOUS_TYPE_NAME.code,
            InlineError::AmbiguousSiblingEntity { .. } => O_SIBLING_ENTITY_AMBIGUOUS.code,
            InlineError::EntityFieldDisagrees(_) => O_ENTITY_FIELD_DISAGREES.code,
            InlineError::TypeImportRefused { .. } => T_TYPE_IMPORT_REFUSED.code,
            InlineError::DuplicateUseAlias { .. } => "ORB_O_DUPLICATE_USE_ALIAS",
            InlineError::InvalidReference(_) => "ORB_GEN_INVALID_REFERENCE",
            InlineError::OrbitalRefListenTargetUnknown { .. } => O_LISTEN_TARGET_UNKNOWN.code,
            InlineError::OrbitalRefListenSourceUnknown { .. } => O_LISTEN_SOURCE_UNKNOWN.code,
            InlineError::LazyEagerRef { .. } => LAZY_EAGER_REF.code,
            InlineError::LazyNoPages { .. } => LAZY_NO_PAGES.code,
            InlineError::LazyNotSplit { .. } => LAZY_NOT_SPLIT.code,
            InlineError::LanguageData(error) => error.code(),
            InlineError::PageAccessWeakened { .. } => O_PAGE_ACCESS_WEAKENED.code,
            InlineError::PageProtocolMismatch { .. } => O_PAGE_PROTOCOL_MISMATCH.code,
            InlineError::BehaviorRefUnresolved { .. } => "ORB_T_BEHAVIOR_REF_UNRESOLVED",
            InlineError::BehaviorRefNotLiteral { .. } => "ORB_T_BEHAVIOR_REF_NOT_LITERAL",
            InlineError::UnquoteOutsideQuasiquote { .. } => "ORB_T_UNQUOTE_OUTSIDE_QUASIQUOTE",
            InlineError::UnknownEventRef { .. } => "ORB_ID_UNKNOWN_REF",
            InlineError::ListenKeyDropped { .. } => T_LISTEN_KEY_DROPPED.code,
            InlineError::EntityShapeUnclosed { .. } => T_ENTITY_SHAPE_UNCLOSED.code,
            InlineError::ConfigWiringTypeMismatch { .. } | InlineError::UnstampedConfigKnob { .. } => "ORB_T_CONFIG_SHAPE_MISMATCH",
            InlineError::Loader(LoaderError::PackageNotInstalled { .. })
            | InlineError::Loader(LoaderError::BehaviorPackageNotInstalled { .. }) => {
                BEHAVIOR_PACKAGE_NOT_INSTALLED.code
            }
            InlineError::Loader(LoaderError::BehaviorNotFound { .. }) => BEHAVIOR_NOT_FOUND.code,
            InlineError::Loader(LoaderError::BehaviorAmbiguous { .. }) => BEHAVIOR_AMBIGUOUS.code,
            InlineError::Loader(LoaderError::BehaviorPackage(error)) => match **error {
                orbital_core_base::behavior_packages::DiscoverError::DuplicateBehaviorName { .. } => {
                    BEHAVIOR_NAME_DUPLICATE.code
                }
                _ => BEHAVIOR_PACKAGE_INVALID.code,
            },
            InlineError::Loader(LoaderError::PrefixConflict(_)) => {
                BEHAVIOR_PREFIX_CONFLICT.code
            }
            _ => "INLINE_ERROR",
        }
    }
}

/// A code `InlineError::structured_code` raises that `validation::ErrorCode` does not own.
pub struct InlineCode {
    pub code: &'static str,
    pub category: &'static str,
    pub description: &'static str,
}

const BEHAVIOR_AMBIGUOUS: InlineCode = InlineCode { code: "ORB_BEHAVIOR_AMBIGUOUS", category: "behavior", description: "A behavior name resolves in more than one installed package" };
const BEHAVIOR_NAME_DUPLICATE: InlineCode = InlineCode { code: "ORB_BEHAVIOR_NAME_DUPLICATE", category: "behavior", description: "A package declares the same behavior name twice" };
const BEHAVIOR_NOT_FOUND: InlineCode = InlineCode { code: "ORB_BEHAVIOR_NOT_FOUND", category: "behavior", description: "An imported behavior is found in no installed package" };
const BEHAVIOR_PACKAGE_INVALID: InlineCode = InlineCode { code: "ORB_BEHAVIOR_PACKAGE_INVALID", category: "behavior", description: "An installed behavior package cannot be read or has an invalid layout" };
const BEHAVIOR_PACKAGE_NOT_INSTALLED: InlineCode = InlineCode { code: "ORB_BEHAVIOR_PACKAGE_NOT_INSTALLED", category: "behavior", description: "A behavior package a program imports from is not installed" };
const BEHAVIOR_PREFIX_CONFLICT: InlineCode = InlineCode { code: "ORB_BEHAVIOR_PREFIX_CONFLICT", category: "behavior", description: "Two installed packages claim the same behavior prefix" };
const LAZY_EAGER_REF: InlineCode = InlineCode { code: "ORB_LAZY_EAGER_REF", category: "uses", description: "An eager orbital references a lazily imported alias beyond a whole page-bearing orbital" };
const LAZY_NOT_SPLIT: InlineCode = InlineCode { code: "ORB_LAZY_NOT_SPLIT", category: "uses", description: "An orbital that references a lazy import reached inlining before the lazy split" };
const LAZY_NO_PAGES: InlineCode = InlineCode { code: "ORB_LAZY_NO_PAGES", category: "uses", description: "An orbital imported lazily declares no pages, so nothing can load it" };
const O_ENTITY_FIELD_DISAGREES: InlineCode = InlineCode { code: "ORB_O_ENTITY_FIELD_DISAGREES", category: "orbital_ref", description: "An entity map or rebind merges two entities whose same-named field differs in type or enum domain" };
const O_LISTEN_SOURCE_UNKNOWN: InlineCode = InlineCode { code: "ORB_O_LISTEN_SOURCE_UNKNOWN", category: "orbital_ref", description: "An orbital import listens route names a source trait that is neither imported nor authored in the import body" };
const O_LISTEN_TARGET_UNKNOWN: InlineCode = InlineCode { code: "ORB_O_LISTEN_TARGET_UNKNOWN", category: "orbital_ref", description: "An orbital import listens route targets a trait that is not in the imported set" };
const O_PAGE_ACCESS_WEAKENED: InlineCode = InlineCode { code: "ORB_O_PAGE_ACCESS_WEAKENED", category: "orbital_ref", description: "A page reference sets public access on an upstream page that requires authentication" };
const O_PAGE_PROTOCOL_MISMATCH: InlineCode = InlineCode { code: "ORB_O_PAGE_PROTOCOL_MISMATCH", category: "orbital_ref", description: "A page reference is written with a protocol other than the referenced page's" };
const O_SIBLING_ENTITY_AMBIGUOUS: InlineCode = InlineCode { code: "ORB_O_SIBLING_ENTITY_AMBIGUOUS", category: "orbital_ref", description: "A sibling entity is declared by two imports with different fields" };
const T_AMBIGUOUS_TYPE_NAME: InlineCode = InlineCode { code: "ORB_T_AMBIGUOUS_TYPE_NAME", category: "trait", description: "A type name is declared by two sources with different shapes" };
const T_CONFLICTING_TYPE_ALIAS: InlineCode = InlineCode { code: "ORB_T_CONFLICTING_TYPE_ALIAS", category: "trait", description: "A struct alias is declared both locally and by an imported trait with different shapes" };
const T_EMIT_MERGE_CONFLICT: InlineCode = InlineCode { code: "ORB_T_EMIT_MERGE_CONFLICT", category: "trait", description: "An emit from an inline-expanded trait collides with an emit of different payload" };
const T_ENTITY_SHAPE_UNCLOSED: InlineCode = InlineCode { code: "ORB_T_ENTITY_SHAPE_UNCLOSED", category: "trait", description: "A trait's typed record names an entity or type whose declared shape cannot be closed" };
const T_LAMBDA_STATEFUL_TRAIT: InlineCode = InlineCode { code: "ORB_T_LAMBDA_STATEFUL_TRAIT", category: "trait", description: "A trait used as a lambda keeps its own state machine" };
const T_LISTEN_KEY_DROPPED: InlineCode = InlineCode { code: "ORB_T_LISTEN_KEY_DROPPED", category: "trait", description: "A call-site listens override restates a keyed route without its per clause" };
const T_TYPE_IMPORT_REFUSED: InlineCode = InlineCode { code: "ORB_T_TYPE_IMPORT_REFUSED", category: "trait", description: "A program uses a type declared by a behavior instead of declaring or sharing it" };

/// Every code `structured_code` takes from the constants above, so `orb reference` lists them.
pub const INLINE_CODES: &[&InlineCode] = &[
    &BEHAVIOR_AMBIGUOUS,
    &BEHAVIOR_NAME_DUPLICATE,
    &BEHAVIOR_NOT_FOUND,
    &BEHAVIOR_PACKAGE_INVALID,
    &BEHAVIOR_PACKAGE_NOT_INSTALLED,
    &BEHAVIOR_PREFIX_CONFLICT,
    &LAZY_EAGER_REF,
    &LAZY_NOT_SPLIT,
    &LAZY_NO_PAGES,
    &O_ENTITY_FIELD_DISAGREES,
    &O_LISTEN_SOURCE_UNKNOWN,
    &O_LISTEN_TARGET_UNKNOWN,
    &O_PAGE_ACCESS_WEAKENED,
    &O_PAGE_PROTOCOL_MISMATCH,
    &O_SIBLING_ENTITY_AMBIGUOUS,
    &T_AMBIGUOUS_TYPE_NAME,
    &T_CONFLICTING_TYPE_ALIAS,
    &T_EMIT_MERGE_CONFLICT,
    &T_ENTITY_SHAPE_UNCLOSED,
    &T_LAMBDA_STATEFUL_TRAIT,
    &T_LISTEN_KEY_DROPPED,
    &T_TYPE_IMPORT_REFUSED,
];

// ============================================================================
// Main Inline Function
// ============================================================================

/// Inline configuration
#[derive(Debug, Clone, Default)]
pub struct InlineConfig {
    /// Loader configuration
    pub loader_config: LoaderConfig,
    /// Whether to skip inlining (for testing)
    pub skip_inline: bool,
    /// Shared across every schema of one program (the program and its lazy
    /// behaviors): loaded files and each imported behavior's inlined result.
    /// `None` gives each inline call its own.
    pub session: Option<InlineSession>,
}

/// One program's inline state, shared by clones: the loader (parsed files)
/// and each imported behavior's inlined result, so a behavior imported in many
/// places is loaded and inlined once.
#[derive(Clone, Default)]
pub struct InlineSession(std::rc::Rc<std::cell::RefCell<InlineSessionState>>);

impl InlineSession {
    pub fn trait_origins(&self) -> crate::loader::SourceTraitOrigins {
        self.0
            .borrow()
            .loader
            .as_ref()
            .map(|loader| loader.trait_origins().borrow().clone())
            .unwrap_or_default()
    }

    /// Every behavior file the last inline through this session loaded, as
    /// parsed (before `@config.<knob>` reads were substituted).
    pub fn each_loaded_schema(&self, visit: &mut dyn FnMut(&crate::loader::LoadedSchema)) {
        if let Some(loader) = &self.0.borrow().loader {
            loader.each_touched_schema(visit);
        }
    }
}

impl std::fmt::Debug for InlineSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InlineSession")
    }
}

#[derive(Default)]
struct InlineSessionState {
    loader: Option<ExternalOrbitalLoader>,
    imports: ImportMemo,
    references: ReferenceSink,
}

impl InlineSession {
    /// The files the session's loader holds current (see [`crate::loader::ExternalOrbitalLoader::warm_files`]).
    pub(crate) fn warm_files(&self, config: &LoaderConfig) -> crate::loader::WarmFiles {
        let mut state = self.0.borrow_mut();
        state.loader.get_or_insert_with(|| ExternalOrbitalLoader::new(config.clone())).warm_files()
    }

    /// Gives the session's loader the files `export` loaded elsewhere (see [`crate::loader::prelower`]).
    pub(crate) fn adopt_loaded(&self, config: &LoaderConfig, export: crate::loader::LoaderExport) {
        let mut state = self.0.borrow_mut();
        state.loader.get_or_insert_with(|| ExternalOrbitalLoader::new(config.clone())).adopt(export);
    }

    /// Records, from now on, every trait and orbital reference this session resolves.
    pub fn collect_references(&self) {
        self.0.borrow_mut().references.enabled = true;
    }

    /// Leaves every trait's `@config` reads as written, for the prover only: the resolved program is not the one codegen or the run time gets.
    pub fn keep_config_reads(&self) {
        self.0.borrow_mut().references.keep_config_reads = true;
    }

    /// The binding knobs each composed trait's effects read in the last inline run, as (orbital, trait, read).
    pub(crate) fn take_knob_reads(&self) -> Vec<(String, String, EffectKnobRead)> {
        std::mem::take(&mut self.0.borrow_mut().references.knob_reads)
    }

    /// Every refusal to share a use the program's link passes recorded so far; the record is emptied.
    pub fn take_refusals(&self) -> orbital_core_eval::link::RefusalLog {
        std::mem::take(&mut self.0.borrow_mut().references.refusals)
    }

    pub(crate) fn absorb_refusals(&self, log: orbital_core_eval::link::RefusalLog) {
        self.0.borrow_mut().references.refusals.absorb(log);
    }

    /// The references recorded so far, in resolution order; the record is emptied.
    pub fn take_references(&self) -> Vec<ReferencePair> {
        std::mem::take(&mut self.0.borrow_mut().references.pairs)
    }

    /// The references recorded so far, answered with each imported file's orbitals once under a key (its canonical
    /// path relative to `root`, the program's canonical directory); the record is emptied.
    pub fn take_reference_answer(&self, root: &Path) -> ReferenceAnswer {
        let mut keys = FileKeys { root, keys: Vec::new() };
        let mut files = std::collections::BTreeMap::new();
        let mut references = Vec::new();
        for pair in self.take_references() {
            let declaration = match pair.declaration {
                ReferenceDeclaration::Orbital(d) => {
                    let file = keys.key(&d.file, &d.import);
                    files.entry(file.clone()).or_insert_with(|| ImportedFile { orbitals: d.orbitals });
                    DeclarationAddress::Orbital { file, index: d.index }
                }
                ReferenceDeclaration::Trait(d) => {
                    let file = keys.key(&d.file, &d.import);
                    files.entry(file.clone()).or_insert_with(|| ImportedFile { orbitals: d.orbitals });
                    DeclarationAddress::Trait { file, orbital: d.orbital, r#trait: d.index }
                }
                ReferenceDeclaration::AliasConfig(config) => DeclarationAddress::AliasConfig(config),
            };
            references.push(ReferenceEntry {
                kind: pair.kind,
                alias: pair.alias,
                name: pair.name,
                path: pair.path,
                call_site: pair.call_site,
                declaration,
            });
        }
        ReferenceAnswer { files, references }
    }
}

fn drain_knob_reads(ctx: &InlineContext, orbital: &str, sink: &mut ReferenceSink) {
    sink.knob_reads.extend(ctx.knob_reads.take().into_iter().map(|(name, read)| (orbital.to_string(), name, read)));
    sink.gated_os_uses.absorb(ctx.gated_os_uses.take());
    sink.refusals.absorb(ctx.refusals.take());
}

#[derive(Default)]
struct ReferenceSink {
    enabled: bool,
    keep_config_reads: bool,
    pairs: Vec<ReferencePair>,
    /// (orbital, shell trait name, final trait name) for each trait an orbital import composed, this schema run.
    composed_names: Vec<(String, String, String)>,
    /// (orbital, trait, read) for each composed trait's effects that read a binding knob, this schema run.
    knob_reads: Vec<(String, String, EffectKnobRead)>,
    /// The `os/` needs of knob-reading guards found since the orbital being inlined began.
    gated_os_uses: GatedOsUses,
    refusals: orbital_core_eval::link::RefusalLog,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReferenceKind {
    Trait,
    Orbital,
    Uses,
    /// A `uses` of a spec file: its declaration is the spec orbital whose obligations bind the composer.
    Spec,
}

/// The reference node as the author wrote it, before any override is applied.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(untagged)]
pub enum ReferenceCallSite {
    Trait(Box<TraitReference>),
    Orbital(Box<orbital_core_base::schema::OrbitalRefObject>),
    Uses(orbital_core_base::schema::UseDeclaration),
}

/// The upstream declaration a reference resolves to, as the inliner holds it:
/// loaded as an import, with `@config.X` still deferred.
#[derive(Debug, Clone)]
pub enum ReferenceDeclaration {
    Trait(TraitDeclaration),
    Orbital(OrbitalDeclaration),
    /// A `uses` import: the app-level `config {}` the imported file declares (empty when it declares none).
    AliasConfig(orbital_core_base::collections::IndexMap<String, ConfigField>),
}

/// One orbital of an inlined import, held by position in the import's shared orbital list.
#[derive(Debug, Clone)]
pub struct OrbitalDeclaration {
    orbitals: std::rc::Rc<Vec<Orbital>>,
    index: usize,
    file: PathBuf,
    import: PathBuf,
}

impl OrbitalDeclaration {
    pub(crate) fn new(orbitals: std::rc::Rc<Vec<Orbital>>, index: usize, file: PathBuf, import: PathBuf) -> Self {
        Self { orbitals, index, file, import }
    }

    pub fn orbital(&self) -> &Orbital {
        &self.orbitals[self.index]
    }

    pub fn shares_allocation_with(&self, other: &Self) -> bool {
        self.import == other.import && self.index == other.index
    }
}

/// One trait of an inlined import, held with the position of its orbital in the import's shared list and its own
/// position in that orbital's traits.
#[derive(Debug, Clone)]
pub struct TraitDeclaration {
    definition: Arc<TraitDefinition>,
    orbitals: std::rc::Rc<Vec<Orbital>>,
    orbital: usize,
    index: usize,
    file: PathBuf,
    import: PathBuf,
}

impl TraitDeclaration {
    pub(crate) fn new(
        definition: Arc<TraitDefinition>,
        orbitals: std::rc::Rc<Vec<Orbital>>,
        orbital: usize,
        index: usize,
        file: PathBuf,
        import: PathBuf,
    ) -> Self {
        Self { definition, orbitals, orbital, index, file, import }
    }

    pub fn definition(&self) -> &Arc<TraitDefinition> {
        &self.definition
    }
}

/// One reference paired with the declaration it resolves to; `path` is the
/// call-site path the reference diagnostics use.
#[derive(Debug, Clone)]
pub struct ReferencePair {
    pub kind: ReferenceKind,
    pub alias: String,
    pub name: String,
    pub path: String,
    pub call_site: ReferenceCallSite,
    pub declaration: ReferenceDeclaration,
}

/// `program/read { references: true }`: each imported file's orbitals once, and the references naming them by key.
#[derive(Debug, serde::Serialize)]
pub struct ReferenceAnswer {
    pub files: std::collections::BTreeMap<String, ImportedFile>,
    pub references: Vec<ReferenceEntry>,
}

#[derive(Debug, serde::Serialize)]
pub struct ImportedFile {
    pub orbitals: std::rc::Rc<Vec<Orbital>>,
}

/// Where a reference's declaration sits: the orbital at `index` of `files.<file>.orbitals`, or the trait at `trait`
/// of `files.<file>.orbitals[orbital].traits`. An import's other orbitals are `files.<file>.orbitals` without `index`.
#[derive(Debug, serde::Serialize)]
#[serde(untagged)]
pub enum DeclarationAddress {
    Orbital { file: String, index: usize },
    Trait { file: String, orbital: usize, r#trait: usize },
    AliasConfig(orbital_core_base::collections::IndexMap<String, ConfigField>),
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceEntry {
    pub kind: ReferenceKind,
    pub alias: String,
    pub name: String,
    pub path: String,
    pub call_site: ReferenceCallSite,
    pub declaration: DeclarationAddress,
}

/// `file` relative to `root` (both canonical), `/`-separated, with `..` for each step up.
fn relative_file_key(root: &Path, file: &Path) -> String {
    let root: Vec<_> = root.components().collect();
    let file: Vec<_> = file.components().collect();
    let shared = root.iter().zip(&file).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = root[shared..].iter().map(|_| "..".to_string()).collect();
    parts.extend(file[shared..].iter().map(|c| c.as_os_str().to_string_lossy().into_owned()));
    parts.join("/")
}

struct FileKeys<'a> {
    root: &'a Path,
    keys: Vec<(PathBuf, PathBuf, String)>,
}

impl FileKeys<'_> {
    /// The key of the import `orbitals` came from: its path relative to the program's directory, with `#2`, `#3`, ...
    /// appended to the later allocations of a file imported under differing `config` (resolution order).
    fn key(&mut self, file: &Path, import: &Path) -> String {
        if let Some((_, _, key)) = self.keys.iter().find(|(_, i, _)| i == import) {
            return key.clone();
        }
        let base = relative_file_key(self.root, file);
        let same = self.keys.iter().filter(|(f, _, _)| f == file).count();
        let key = if same == 0 { base } else { format!("{base}#{}", same + 1) };
        self.keys.push((file.to_path_buf(), import.to_path_buf(), key.clone()));
        key
    }
}

/// What one use of an import shares: its orbitals, composed names, qualified cache and trait facts.
type SharedImport = (
    std::rc::Rc<Vec<Orbital>>,
    std::rc::Rc<HashMap<String, Vec<(String, String)>>>,
    context::QualifiedCache,
    std::rc::Rc<trait_facts::ImportTraitFacts>,
);

/// An imported behavior inlined once (keyed by its canonical file): its
/// orbitals as `inline_orbital` left them, plus everything that work reported
/// and loaded, replayed on reuse so each use reports exactly what it did before.
#[derive(Clone)]
struct InlinedImport {
    orbitals: std::rc::Rc<Vec<Orbital>>,
    provenance: Vec<ConfigProvenanceRecord>,
    orbital_ref_diagnostics: Vec<orbital::OrbitalRefDiagnostic>,
    uses_config_sites: Vec<orbital::UsesConfigSite>,
    deferred_merges: Vec<DeferredMerge>,
    loaded_files: HashSet<PathBuf>,
    reads: orbital_core_base::read_set::ReadSet,
    composed: std::rc::Rc<HashMap<String, Vec<(String, String)>>>,
    qualified: context::QualifiedCache,
    facts: std::rc::Rc<trait_facts::ImportTraitFacts>,
    served: u32,
}

#[derive(Default)]
struct ImportMemo {
    inlined: HashMap<PathBuf, InlinedImport>,
    /// Per canonical file: what its orbitals and every file it imports read, computed once on the file's first overridden use.
    reads: HashMap<PathBuf, std::rc::Rc<orbital_core_eval::config_use::ClosureKnobReads>>,
}

/// Everything a file's orbitals, app-level config and nested imports read, through the loader's cache.
fn closure_reads(
    loader: &mut ExternalOrbitalLoader,
    from: &str,
    source_path: Option<&Path>,
    chain: &mut ImportChain,
    reads: &mut orbital_core_eval::config_use::ClosureKnobReads,
    seen: &mut HashSet<PathBuf>,
) -> Result<(), InlineError> {
    let (file, nested) = {
        let loaded = loader.load(from, source_path, chain)?;
        let file = loaded.source_path.clone();
        if !seen.insert(file.clone()) {
            return Ok(());
        }
        reads.add_config(loaded.schema.config.iter().flat_map(|config| config.values()));
        let mut nested: Vec<String> = Vec::new();
        for orbital in &loaded.schema.orbitals {
            reads.add(orbital);
            if let Some(reference) = &orbital.reference {
                reads.add_reference(reference);
            }
            nested.extend(orbital.uses.iter().flatten().map(|declaration| declaration.from.to_string()));
        }
        (file, nested)
    };
    for from in nested {
        closure_reads(loader, &from, Some(&file), chain, reads, seen)?;
    }
    Ok(())
}

/// Inline all external references in a schema
pub fn inline_schema(
    schema: &mut OrbitalSchema,
    config: &InlineConfig,
    source_path: Option<&Path>,
) -> Result<(), InlineError> {
    let mut orbital_ref_diagnostics = Vec::new();
    let mut uses_config_sites = Vec::new();
    inline_schema_with_orbital_diagnostics(
        schema,
        config,
        source_path,
        &mut orbital_ref_diagnostics,
        &mut uses_config_sites,
    )
}

/// Same as [`inline_schema`], additionally collecting
/// the two orbital-import diagnostic classes (Almadar_Orbital_Import.md §4.5,
/// §8): a call-site `config {}` override on an `orbital X = Alias.orbitals.Y
/// { … }` reference (or on the `uses … { config }` that feeds it) naming a
/// knob the upstream doesn't declare, and an `omit {}` that drops a trait a
/// surviving trait still embeds via `@trait.<X>`. W4-R's validators turn
/// these into `ORB_O_CONFIG_UNKNOWN_KEY` / `ORB_O_OMIT_EMBEDDED_TRAIT` /
/// `ORB_U_CONFIG_UNKNOWN_KEY`.
pub fn inline_schema_with_orbital_diagnostics(
    schema: &mut OrbitalSchema,
    config: &InlineConfig,
    source_path: Option<&Path>,
    orbital_ref_diagnostics: &mut Vec<orbital::OrbitalRefDiagnostic>,
    uses_config_sites: &mut Vec<orbital::UsesConfigSite>,
) -> Result<(), InlineError> {
    orbital_core_base::intern::scope(|| {
        inline_in_scope(schema, config, source_path, orbital_ref_diagnostics, uses_config_sites)?;
        if !config.skip_inline {
            entity::drop_unreferenced_merged_fields(&mut schema.orbitals);
        }
        share_schema(schema);
        Ok(())
    })
}

fn share_schema(schema: &mut OrbitalSchema) {
    #[cfg(test)]
    SHARE_CALLS.with(|c| c.set(c.get() + 1));
    edit_bodies(schema, |td| share_trait(Arc::make_mut(td)));
}

/// Every expression of `orbitals`' traits interned in the active scope: an import's traits specialized for two importers
/// alike, or built apart by two rewrites, are held once.
#[cfg(test)]
thread_local! {
    static SHARE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static QUALIFICATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static IMPORT_INLINES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn share_orbitals(orbitals: &mut [Orbital]) {
    #[cfg(test)]
    SHARE_CALLS.with(|c| c.set(c.get() + 1));
    for orbital in orbitals.iter_mut() {
        for tref in orbital.traits.iter_mut() {
            match tref {
                TraitReference::Inline(td) => share_trait(std::sync::Arc::make_mut(td)),
                TraitReference::Bound { body, .. } => {
                    if let Some(body) = std::sync::Arc::get_mut(body) {
                        share_trait(body);
                    }
                }
                TraitReference::Reference { .. } => {}
            }
        }
    }
}

fn share_trait(td: &mut TraitDefinition) {
    share_trait_expressions(td);
    for field in td.config.iter_mut().flat_map(|config| config.values_mut()) {
        if let Some(default) = field.default.as_mut() {
            orbital_core_base::intern::share(default);
        }
    }
}

/// Interning changes allocations, never content, so it writes through `make_mut`: a content-compared `edit` would
/// keep the unshared original.
fn share_trait_expressions(td: &mut TraitDefinition) {
    use orbital_core_base::intern::share;
    let machine = &mut *td.state_machine;
    machine.propositions_mut().for_each(share);
    for transition in machine.transitions.iter_mut() {
        transition.guard.iter_mut().for_each(share);
        transition.effects.iter_mut().flatten().for_each(share);
    }
    for tick in td.ticks.iter_mut().flatten() {
        tick.guard.iter_mut().for_each(share);
        tick.effects.iter_mut().for_each(share);
    }
    for listen in td.listens.iter_mut().flat_map(|listens| listens.iter_mut()) {
        listen.guard.iter_mut().for_each(share);
        listen.key.iter_mut().for_each(share);
    }
}

fn inline_in_scope(
    schema: &mut OrbitalSchema,
    config: &InlineConfig,
    source_path: Option<&Path>,
    orbital_ref_diagnostics: &mut Vec<orbital::OrbitalRefDiagnostic>,
    uses_config_sites: &mut Vec<orbital::UsesConfigSite>,
) -> Result<(), InlineError> {
    if config.skip_inline {
        return Ok(());
    }

    if let Some(orbital) = schema
        .orbitals
        .iter()
        .find(|o| super::lazy::is_lazy_reference(o))
    {
        return Err(InlineError::LazyNotSplit {
            orbital: orbital.name.clone(),
        });
    }

    // Intrinsic identity, belt-and-suspenders: `resolve_schema_with_path`
    // already stamps before calling inline, but direct `inline_schema` callers
    // (unit tests, tooling) may hand in a ledger-less schema. Stamp here too so
    // the id side-maps (`trait_embed_ids`/`entity_ref_ids`) always cover their
    // tokens by the time the cross-orbital dedup rename runs — the invariant
    // that lets the name-fallback rewriters be deleted. No-op when stamped.
    orbital_core_eval::stamp::ensure_stamped(schema)?;

    // V4-W4 identity normalization (compiled-path twin of the runtime's id-first
    // resolution). Rewrite every id-carrying reference token — entity tokens
    // (`@entity`/`fetch`/`persist`/`linkedEntity` via `entityRefIds`/
    // `linkedEntityId`), `@trait.<x>` embeds (via `traitEmbedIds`), and page trait
    // `ref`s (via `refId`) — to the CURRENT declaration name, so a post-stamp
    // rename (declaration + ledger updated, tokens kept canonical) resolves
    // through the name-based inline loop + the downstream validators. Runs on the
    // orbital's OWN inline traits before the import inline loop below (imports
    // carry their own rebind path). Additive: no side-map / no rename →
    // byte-identical passthrough. This is what lets the factory stop rewriting
    // tokens (`rebindInlineTraitEntity` / `applyTraitRenames`).
    normalize_identity_tokens(schema)?;

    let session = config.session.clone().unwrap_or_default();
    let mut session_state = session.0.borrow_mut();
    let InlineSessionState { loader, imports, references } = &mut *session_state;
    references.knob_reads.clear();
    let loader =
        loader.get_or_insert_with(|| ExternalOrbitalLoader::new(config.loader_config.clone()));
    loader.begin_schema();
    let mut chain = ImportChain::new();

    // If we have a source path, add it to the chain
    if let Some(path) = source_path {
        chain.push(path);
    }

    trait_value_refs::resolve_trait_value_refs(schema, loader, &chain, source_path)?;

    // Computed once: threaded into every orbital as the outermost §4.5
    // config-forward rung. Cloned (not borrowed) so the per-orbital loop
    // below can hold `&mut schema.orbitals` without fighting the borrow
    // checker over a second field on the same `schema`.
    let schema_config = schema.config.clone();

    // Stage B: every CONSUMER orbital's own primary + auxiliary entity name
    // → id, built ONCE here (before any orbital-reference resolves) so an
    // `entities {}` remap can repoint a relation at an already-declared
    // consumer entity and know its id. Only `EntityRef::Inline` entities
    // count — a reference-form orbital's own (not-yet-resolved) placeholder
    // entity is excluded by construction, which is exactly right: its real
    // entity doesn't exist yet at this point, so it can't be a valid
    // `entities {}` target anyway.
    let mut consumer_entity_ids: orbital_core_base::collections::IndexMap<String, String> = inline_entity_ids(&schema.orbitals);

    // (B) fix: the build above excludes reference-form orbitals BY
    // CONSTRUCTION (their real primary entity doesn't exist until THEY
    // resolve), which made the approved two-import Project Friday shape
    // order-dependent — orbital N's `entities {}` naming orbital M's own
    // materialized primary only worked if M happened to already be inline.
    // Add every reference-form orbital's OWN materialized primary name →
    // derived id too, so `entities {}` targeting works ORDER-FREE across
    // sibling imports in the same file. `extend` never overwrites an
    // already-inline orbital's OWN entry (this schema's orbitals are either
    // inline XOR reference-form, never both, so no name can collide with
    // itself) — the shallow pre-pass below only ever adds NEW keys.
    consumer_entity_ids.extend(precompute_reference_form_primary_ids(
        &schema.orbitals,
        loader,
        &mut chain,
        source_path,
    ));

    // G1 (`docs/Almadar_Compiler_Gaps.md` §82): same order-free precompute,
    // for listen-source rewriting instead of entity ids — built once, before
    // any orbital in `schema` resolves, so a listen source naming ANY
    // reference-form orbital of this schema resolves regardless of
    // declaration order.
    let (listen_source_targets, imported_trait_names) =
        precompute_reference_form_listen_targets(&schema.orbitals, loader, &mut chain, source_path);

    // Process each orbital, recording the names the auto-pull loop added and
    // the config→knob provenance for substituted render-ui props.
    let mut pulled_by_orbital: Vec<(usize, Vec<String>)> = Vec::new();
    let mut all_provenance: orbital_core_base::collections::IndexMap<String, Vec<ConfigProvenanceRecord>> = orbital_core_base::collections::IndexMap::default();
    // One orbital's inline failure must not leave its SIBLINGS un-inlined: a
    // `?` here abandoned every later orbital, and validators (which index
    // Inline traits only) then cascaded spurious ORB_T_UNDEFINED_TRAIT /
    // ORB_X_LISTEN_SOURCE_UNRESOLVED findings across the rest of the file.
    // Inline everything that resolves, then report the first real failure.
    let mut first_error: Option<InlineError> = None;
    // §52: rebind-merge targets no orbital could resolve locally, retried
    // schema-wide once every orbital below has finished inlining — see
    // `DeferredMerge`.
    let mut deferred_merges: Vec<DeferredMerge> = Vec::new();
    let mut spliced_wrapper_ids: Vec<String> = Vec::new();
    let written_os_grants: orbital_core_base::collections::IndexMap<String, orbital_core_base::os_grants::OsGrants> = schema
        .orbitals
        .iter()
        .filter_map(|o| o.os_grants.clone().map(|g| (o.name.clone(), g)))
        .collect();
    let loop_span = tracing::info_span!(target: orbital_core_base::logging::ns::COMPILER, "inline loop").entered();
    for (idx, orbital) in schema.orbitals.iter_mut().enumerate() {
        let mut pulled: Vec<String> = Vec::new();
        let mut provenance: Vec<ConfigProvenanceRecord> = Vec::new();
        let lazy_aliases: HashSet<String> = orbital
            .uses
            .iter()
            .flatten()
            .filter(|u| u.lazy == Some(true))
            .map(|u| u.alias.to_string())
            .collect();
        let orbital_name = orbital.name.clone();
        let authored: Option<HashSet<String>> = orbital
            .reference
            .as_ref()
            .map(|_| orbital.traits.iter().filter_map(trait_ref_name).map(str::to_string).collect());
        references.gated_os_uses = GatedOsUses::default();
        if let Err(e) = inline_orbital(
            orbital,
            source_path,
            true,
            Some(idx),
            ConsumerScope {
                schema_config: schema_config.as_ref(),
                entity_ids: &consumer_entity_ids,
                listen_source_targets: &listen_source_targets,
            },
            ImportRun { loader: &mut *loader, chain: &mut chain, imports: &mut *imports, references: &mut *references },
            InlineOutputs {
                pulled_names: Some(&mut pulled),
                recorder: &mut provenance,
                diagnostics: &mut *orbital_ref_diagnostics,
                uses_config_sites: &mut *uses_config_sites,
                deferred_merges: &mut deferred_merges,
                spliced_wrapper_ids: &mut spliced_wrapper_ids,
            },
        ) {
            let e = match e {
                InlineError::UnknownAlias(alias) if lazy_aliases.contains(&alias) => {
                    InlineError::LazyEagerRef {
                        path: format!("orbitals[name={orbital_name}]"),
                        alias,
                    }
                }
                e => e,
            };
            if first_error.is_none() {
                first_error = Some(e);
            }
            continue;
        }
        let gated = std::mem::take(&mut references.gated_os_uses).finish()?;
        if !gated.is_empty() {
            orbital.os_grants.get_or_insert_with(Default::default).union(&orbital_core_base::os_grants::OsGrants {
                config_gated: gated,
                ..Default::default()
            });
        }
        // Feed this orbital's now-final entity set — including any
        // NO-REBIND sibling pull `inline_orbital` just merged into
        // `orbital.auxiliary_entities` (a trait composed with no `-> X`
        // override keeps the SOURCE atom's own bound entity, carried in
        // verbatim with the atom's OWN id, e.g. `Audit.traits.
        // AuditCaptureListener` pulling `AuditEntry`) — FORWARD into
        // `consumer_entity_ids` for every orbital still to come. Without
        // this, a LATER orbital composing the SAME entity NAME through a
        // DIFFERENT atom with an EXPLICIT rebind (`Browse.traits.
        // BrowseItemBrowse -> AuditEntry`, std-api-gateway's
        // `GatewayUserOrbital.AuditBrowseList`) never finds "AuditEntry" in
        // its own `entity_ids` snapshot (built once, before ANY orbital
        // inlines) and keeps the rebind atom's foreign id
        // (`ORB_ID_UNKNOWN_REF`) even though an EARLIER orbital in this same
        // file already established the canonical id for that name. This
        // orbital's own names still win within itself via
        // `collect_orbital_entity_ids` layered on top inside
        // `inline_orbital` — this only widens what LATER orbitals see.
        // First id wins: an entity name keeps the id the schema established first (an owner's
        // primary, or an import's precomputed one) — a later orbital's pulled same-named copy
        // never re-points it to a foreign id.
        for (name, id) in collect_orbital_entity_ids(orbital) {
            consumer_entity_ids.entry(name).or_insert(id);
        }
        // Increment 3-I (`docs/Almadar_LOLO.md` ~line 315/1387): now that this
        // orbital's traits are fully inlined — every `linkedEntity` rebind,
        // sibling-pull, and auxiliary-entity import resolved — monomorphize
        // any `$E`/`[$E]` type-param sentinel an event alias's payload
        // carries against the trait's FINAL bound entity. Must run before
        // `uniquify_cross_orbital_pulled_siblings` reads `orbital.traits`
        // only for renaming, so ordering here doesn't matter relative to
        // that call; it must simply happen once per orbital, post-inline.
        if let Err(e) = rewrite::resolve_orbital_type_param_sentinels(orbital) {
            if first_error.is_none() {
                first_error = Some(e);
            }
            continue;
        }

        // The trait bodies are final here — call-site config merged and
        // substituted, every ref materialized — so the effect row L1 stamped
        // from single-file knowledge is now re-derivable with real resources.
        if let Err(e) = effect_row::recompute_effect_rows(orbital) {
            if first_error.is_none() {
                first_error = Some(e);
            }
            continue;
        }

        // An import carries its upstream's atom-internal children under their source names; two imports can
        // carry the same one, so they are uniquified like pulled siblings.
        if let Some(authored) = authored {
            for tr in &orbital.traits {
                if let Some(td) = orbital_core_eval::link::linked(tr) {
                    if !authored.contains(&td.name) && !pulled.contains(&td.name) {
                        pulled.push(td.name.clone());
                    }
                }
            }
        }
        if !pulled.is_empty() {
            pulled_by_orbital.push((idx, pulled));
        }
        if !provenance.is_empty() {
            // Deterministic order: `record_config_provenance` walks each
            // trait's render-ui pattern nodes (`HashMap<String,
            // SExpression>` props) and config-default trees, so the order
            // records land in `provenance` for one trait is a hash-iteration
            // artifact — it can differ between runs even though the SET of
            // `{trait, patternPath, prop, knob}` records is identical.
            // Canonicalize once here, at the point `_metadata.configProvenance`
            // is finalized for this orbital, rather than reordering the
            // render-ui walker itself. (Found pre-existing — this recorder
            // and its walk predate the orbital-import program.)
            provenance.sort_by(|a, b| {
                (&a.trait_name, &a.pattern_path, &a.prop, &a.knob).cmp(&(
                    &b.trait_name,
                    &b.pattern_path,
                    &b.prop,
                    &b.knob,
                ))
            });
            all_provenance.insert(orbital.name.clone(), provenance);
        }
    }
    drop(loop_span);
    let _post_span = tracing::info_span!(target: orbital_core_base::logging::ns::COMPILER, "inline post").entered();
    if let Some(e) = first_error {
        return Err(e);
    }
    reject_ambiguous_type_names(schema, loader)?;
    address_imported_traits(&mut schema.orbitals, &imported_trait_names)?;

    // An entity another orbital owns as its primary is that entity: a copy pulled in as an
    // auxiliary (a sibling trait still bound to its source behavior's same-named entity) would
    // shadow it by name and drop the fields only the owner carries. Before the retry, so merges
    // land on the owner.
    // §52 schema-wide retry: every orbital has now inlined (every Gap #22
    // no-rebind auxiliary registered, every primary entity declared), so a
    // merge target unresolved LOCALLY may resolve here — a later no-rebind
    // import in the same orbital, or a sibling orbital's own entity. A
    // target still unresolved after this is left unmerged; there is no
    // further fallback, and `ORB_T_REBIND_TARGET_UNRESOLVED` reports it.
    reject_disagreeing_entity_merges(&schema.orbitals, &deferred_merges)?;
    let shadow_dropped = settle_shadowed_auxiliaries(&mut schema.orbitals, &deferred_merges);
    rewrite::resolve_schema_type_param_sentinels(&mut schema.orbitals)?;
    if let Some(ledger) = schema.ledger.as_mut() {
        for id in shadow_dropped.keys() {
            ledger.entries.remove(id);
        }
    }

    drop_spliced_wrapper_ledger_rows(schema, &spliced_wrapper_ids);

    uniquify_cross_orbital_pulled_siblings(&mut schema.orbitals, schema.ledger.as_mut(), &pulled_by_orbital)?;

    // Preserve cross-file identity: copy the ledger rows of any source id that a
    // cloned node still references but the consumer arena/ledger doesn't carry.
    // Runs after all orbitals inline (so every reference position is final) and
    // uses the loader's caches as the source-ledger source of truth.
    merge_source_ledgers(schema, &loader.source_ledger_union());

    // Expansion copies an atom's baked event ids into every `use` instance, so
    // a multi-bound atom leaves one id declared by N traits — ambiguous for
    // every id→name reader (the identity-normalize clobber, id-primary
    // dispatch). Re-derive per instance (deterministic, `derive_id`) and
    // reconcile the ledger; runs after the source-ledger merge so retired rows'
    // metadata is copyable onto the derived rows. No shared ids → no-op.
    trait_id_hygiene::uniquify_instance_trait_ids(schema)?;
    event_id_hygiene::uniquify_instance_event_ids(schema)?;

    // A rename (`events { OLD: NEW }`, trait scope or orbital scope) changes an
    // event KEY and keeps its id, so one id can name several things (G-ORB-550,
    // G5 §82). Re-derive per instance where the id is shared; rename the ledger
    // row in place where it is not.
    reconcile_event_id_renames(schema)?;

    // An imported auxiliary entity never displaces a consumer's own entity.
    drop_unreferenced_colliding_auxiliaries(schema)?;

    orbital::bind_inherited_entity_expectations(schema, orbital_ref_diagnostics.as_mut_slice())?;

    // Before sigil types, so `@entity <knob>` sees the binding.
    orbital_core_eval::link::bind_unlinked_traits_to_host_entity(schema)?;

    // Sigil type constructors (`@payload <knob>`, `@entity <knob>`, `@user`)
    // resolve here: after every orbital has inlined, so a knob's value is the
    // call site's folded override and an event declared on a SIBLING orbital is
    // visible. Unresolved sentinels are surfaced by the caller as blocking
    // errors — never left to ship as a literal string.
    // Anything it cannot resolve is left as a sentinel and reported by the
    // Phase-5f sweep — resolution mutates, reporting validates, same split the
    // type-parameter sentinels already use.
    sigil_types::resolve_sigil_types(schema)?;

    // §61 OPEN 1, FIX 2: once every trait has inlined (so FIX 1's own
    // narrowing above has already run per-trait), rewrite the ui-input
    // atom's OWN internal display-buffer `set` to stringify the now-numeric
    // wire value back into its string-typed entity field. Whole-schema for
    // the same reason `resolve_sigil_types` is: a rebind target entity can
    // live on a sibling orbital.
    r#trait::rewrite_narrowed_number_display_writes(schema)?;

    // EXEC-GRANTS-2: composition stamps an import's grants onto every orbital it brings, but a grant belongs on the
    // orbital whose `os/` call uses it. With every trait inlined and every knob folded, drop the stamped entries no
    // call of their orbital uses; what the program wrote on an orbital stays.
    orbital_core_eval::os_grants::prune_composed_unused_grants(schema, &written_os_grants)?;

    // Emit the config→knob provenance into `_metadata.configProvenance` so a
    // consumer (Studio contextual edit) can trace a substituted render-ui
    // literal back to the config knob it came from.
    if !all_provenance.is_empty() {
        match schema.metadata.as_mut() {
            Some(meta) => meta.config_provenance = Some(all_provenance),
            None => {
                schema.metadata = Some(SchemaMetadata {
                    message_sources: None,
                    version: None,
                    created_at: None,
                    source: None,
                    updated_at: None,
                    config_provenance: Some(all_provenance),
                    operator_sites: None,
                    dispatch_facts: None,
                    protocols: None,
                    server_listens: None,
                    server_inputs: None,
                    projection: None,
                });
            }
        }
    }

    if let Some(locales) = loader.composed_locales(schema.locales.as_deref()) {
        schema.locales = Some(locales);
        if let Some(root) = source_path {
            let sources = loader.message_sources(root, &schema.name);
            schema
                .metadata
                .get_or_insert_with(SchemaMetadata::default)
                .message_sources = Some(sources);
        }
    }

    // The wire contract (Almadar_Orbital_Import.md §6): `reference` is
    // transient, set only by lowering an unresolved `orbital X =
    // Alias.orbitals.Y { … }` and must never survive inline into validation,
    // codegen, or a committed `.orb`. Every orbital (including ones loaded
    // purely as imports, never spliced into `schema.orbitals` — those never
    // carried a reference at this level to begin with) must show `None` here.
    debug_assert!(
        schema.orbitals.iter().all(|o| o.reference.is_none()),
        "orbital.reference must be cleared by inline_orbital's resolve_orbital_reference call"
    );
    orbital_core_eval::stamp::refresh_trait_embed_ids(schema)?;
    orbital_core_base::policy::bind_user_relations(schema);

    Ok(())
}

/// A named type is one program-wide name (`OirModule::named_types` keeps one entry per name), so two declarations of
/// a name with different shapes across the composed program's orbitals are refused, never resolved by order.
fn reject_ambiguous_type_names(schema: &OrbitalSchema, loader: &ExternalOrbitalLoader) -> Result<(), InlineError> {
    let mut seen: HashMap<&str, (String, &Vec<PayloadField>)> = HashMap::new();
    let scopes = schema
        .types
        .iter()
        .map(|types| (None, "the program".to_string(), "types".to_string(), types))
        .chain(schema.orbitals.iter().filter_map(|o| {
            o.types.as_ref().map(|types| {
                (Some(o.name.as_str()), format!("orbital '{}'", o.name), format!("orbitals[name={}]", o.name), types)
            })
        }));
    for (orbital, owner, path, types) in scopes {
        for (name, shape) in types {
            let declared_by = |orbital: Option<&str>, owner: &str| match orbital.and_then(|o| loader.type_origin(o, name)) {
                Some(file) => format!("{owner} (declared in {})", file.display()),
                None => owner.to_string(),
            };
            match seen.get(name.as_str()) {
                Some((first, existing)) if *existing != shape => {
                    return Err(InlineError::AmbiguousTypeName(Box::new(AmbiguousTypeName {
                        name: name.clone(),
                        first: first.clone(),
                        second: declared_by(orbital, &owner),
                        difference: differing_members(existing, shape),
                        path,
                    })));
                }
                Some(_) => {}
                None => {
                    seen.insert(name.as_str(), (declared_by(orbital, &owner), shape));
                }
            }
        }
    }
    Ok(())
}

fn payload_field_spelling(field: &PayloadField) -> String {
    let mut spelling = field.field_type.clone();
    if let Some(values) = &field.values {
        spelling = format!("{spelling} one of [{}]", values.join(", "));
    }
    if let Some(items) = &field.items {
        spelling = format!("{spelling} of {}", payload_field_spelling(items));
    }
    if let Some(properties) = &field.properties {
        let members: Vec<String> = properties.iter().map(|p| format!("{}: {}", p.name, payload_field_spelling(p))).collect();
        spelling = format!("{spelling} {{ {} }}", members.join(", "));
    }
    if field.nullable == Some(true) {
        spelling.push('?');
    }
    if field.required == Some(true) {
        spelling.push_str(" (required)");
    }
    spelling
}

/// Every member that differs between two declarations of one type, in declaration order: a member on both sides with
/// another spelling names both, a member on one side only names that side.
fn differing_members(first: &[PayloadField], second: &[PayloadField]) -> String {
    let mut differences: Vec<String> = Vec::new();
    for field in first {
        match second.iter().find(|other| other.name == field.name) {
            Some(other) if other != field => differences.push(format!(
                "member '{}': {} vs {}",
                field.name,
                payload_field_spelling(field),
                payload_field_spelling(other)
            )),
            Some(_) => {}
            None => differences.push(format!("member '{}' only in the first", field.name)),
        }
    }
    for field in second {
        if !first.iter().any(|other| other.name == field.name) {
            differences.push(format!("member '{}' only in the second", field.name));
        }
    }
    if differences.is_empty() {
        return "the same members in a different order".to_string();
    }
    differences.join("; ")
}

/// Drop an imported auxiliary entity when its name collides with a PRIMARY
/// entity the consumer declares AND nothing in the importing orbital references
/// it.
///
/// `uses` imports individual TRAITS, but auxiliary entities travel per ORBITAL:
/// the inliner carries the source orbital's whole closure, because a trait body
/// can fetch or persist a sibling entity by name and stranding that effect fails
/// at runtime. The granularity mismatch means asking for one browse trait can
/// hand you an unrelated subsystem — importing `std-hr-portal`'s
/// `TimeOffBrowseList` carries seven auxiliaries, among them `CalendarEvent` and
/// `CalendarSyncRun` from the `std-calendar-sync` that orbital also composes.
///
/// When the consumer already declares its own `CalendarEvent`, that is a hard
/// `DuplicateDefinition` — and unlike a trait's bound entity there is no call
/// site to rebind, because no imported trait named it. This is the same shape as
/// the `[identity]` roster rule (a primary roster shadows an imported copy),
/// minus the tag.
///
/// The guard is what makes it safe: the name must appear NOWHERE in the
/// importing orbital's resolved traits. Then dropping it strands nothing — there
/// is no fetch, persist, `linkedEntity` or binding left to resolve. If an
/// imported trait DOES use the name, the collision stays a hard error, which is
/// correct: two different shapes under one name, both live, is a real conflict
/// only the consumer can resolve.
fn drop_unreferenced_colliding_auxiliaries(schema: &mut OrbitalSchema) -> Result<(), InlineError> {
    let primary_ids: HashMap<String, Option<String>> = schema
        .orbitals
        .iter()
        .filter_map(|o| match &o.entity {
            EntityRef::Inline(def) => Some((def.name.clone(), def.id.clone())),
            _ => None,
        })
        .collect();
    if primary_ids.is_empty() {
        return Ok(());
    }
    let primary_names: HashSet<&String> = primary_ids.keys().collect();
    let mut dropped_ids: HashMap<String, String> = HashMap::new();

    for orbital in schema.orbitals.iter_mut() {
        let own_primary = match &orbital.entity {
            EntityRef::Inline(def) => Some(def.name.clone()),
            _ => None,
        };
        let Some(aux) = orbital.auxiliary_entities.as_mut() else {
            continue;
        };
        // Conservative reference test over the RESOLVED traits: if the name
        // appears anywhere in them we keep the entity, so this can only ever
        // narrow where the analysis is provably complete.
        let traits = &orbital.traits;
        aux.retain(|e| {
            let EntityRef::Inline(def) = e else {
                return true;
            };
            // Only a collision with ANOTHER orbital's primary is at issue; an
            // aux matching this orbital's own primary is already filtered when
            // the list is built.
            if own_primary.as_deref() == Some(def.name.as_str()) {
                return true;
            }
            if !primary_names.contains(&def.name) {
                return true;
            }
            // `retain` KEEPS on true: hold the entity only while something
            // still names it. Unreferenced + colliding is the drop case.
            let kept = traits.iter().any(|tr| trait_references_entity(tr, &def.name));
            if !kept {
                if let (Some(dropped), Some(Some(owner))) = (&def.id, primary_ids.get(&def.name)) {
                    dropped_ids.insert(dropped.clone(), owner.clone());
                }
            }
            kept
        });
    }
    retarget_dropped_entity_ids(schema, &dropped_ids)
}

/// A spliced-away wrapper trait is carried by no node any more, so its ledger row and its events' rows (carried by
/// the trait as their parent) go, unless another live node still declares or references the id.
fn drop_spliced_wrapper_ledger_rows(schema: &mut OrbitalSchema, removed_trait_ids: &[String]) {
    if removed_trait_ids.is_empty() || schema.ledger.is_none() {
        return;
    }
    let live: HashSet<String> = collect_declared_ids(schema)
        .union(&collect_referenced_ids(schema))
        .cloned()
        .collect();
    let removed: HashSet<&str> = removed_trait_ids.iter().map(String::as_str).collect();
    if let Some(ledger) = schema.ledger.as_mut() {
        ledger.entries.retain(|id, row| {
            let carried_by_removed = removed.contains(id.as_str())
                || row.parent.as_deref().is_some_and(|parent| removed.contains(parent));
            !carried_by_removed || live.contains(id)
        });
    }
}

/// A dropped auxiliary's id names the same-named primary from now on: every entity-typed config value that carried
/// the dropped id re-points at the primary, and the dropped declaration's ledger row (now carried by no node) goes.
fn retarget_dropped_entity_ids(schema: &mut OrbitalSchema, dropped_ids: &HashMap<String, String>) -> Result<(), InlineError> {
    use orbital_core_base::schema::{PageRef, TraitReference};
    if dropped_ids.is_empty() {
        return Ok(());
    }
    let retarget = |config: &mut orbital_core_base::collections::IndexMap<String, orbital_core_base::schema::ConfigField>| {
        for field in config.values_mut() {
            if let Some(owner) = field.ref_id.as_ref().and_then(|id| dropped_ids.get(id)) {
                field.ref_id = Some(owner.clone());
            }
        }
    };
    let retarget_trait = |tr: &mut TraitReference| -> Result<(), InlineError> {
        match tr {
            TraitReference::Inline(_) | TraitReference::Bound { .. } => edit_linked(tr, |td| {
                if td.config.as_ref().is_some_and(|c| c.values().any(|f| f.ref_id.as_ref().is_some_and(|id| dropped_ids.contains_key(id)))) {
                    if let Some(config) = Arc::make_mut(td).config.as_mut() {
                        retarget(config);
                    }
                }
            })?,
            TraitReference::Reference { binding, .. } => {
                if let Some(config) = binding.config.as_mut() {
                    retarget(config);
                }
            }
        }
        Ok(())
    };
    for orbital in schema.orbitals.iter_mut() {
        for tr in orbital.traits.iter_mut() {
            retarget_trait(tr)?;
        }
        for page in orbital.pages.iter_mut().flatten() {
            let traits = match page {
                PageRef::Inline(pd) => pd.traits.as_mut(),
                PageRef::Object(po) => po.traits.as_mut(),
                PageRef::Reference(_) => None,
            };
            for tr in traits.into_iter().flatten() {
                retarget_trait(tr)?;
            }
        }
    }
    if let Some(ledger) = schema.ledger.as_mut() {
        for id in dropped_ids.keys() {
            ledger.entries.remove(id);
        }
    }
    Ok(())
}

/// Whether a resolved trait carries a typed reference to this entity: its bound entity, an entity operand or binding
/// in a guard, effect, ensure or tick, a config field's record or default, or an event payload typed by it. A
/// description or any other prose is not read. A trait still held by reference cannot be told, so it counts as a use.
fn trait_references_entity(tr: &TraitReference, entity: &str) -> bool {
    let names = |text: &str| {
        text == entity
            || text.strip_prefix('@').unwrap_or(text).strip_prefix(entity).is_some_and(|rest| rest.starts_with('.'))
    };
    let in_expr = |e: &orbital_core_base::schema::SExpression| e.any_string(names);
    let Some(td) = orbital_core_eval::link::linked(tr) else {
        return true;
    };
    td.linked_entity.as_deref() == Some(entity)
        || td.entity_ref_ids.as_ref().is_some_and(|ids| ids.contains_key(entity))
        || td.state_machine.transitions.iter().any(|t| {
            t.guard.iter().any(in_expr)
                || t.effects.iter().flatten().any(in_expr)
                || t.ensures.iter().flatten().any(in_expr)
        })
        || td
            .ticks
            .iter()
            .flatten()
            .any(|k| k.guard.iter().any(in_expr) || k.at.iter().any(in_expr) || k.effects.iter().any(in_expr))
        || td.config.iter().flat_map(|c| c.values()).any(|f| {
            f.record.as_deref() == Some(entity) || f.default.as_ref().is_some_and(in_expr)
        })
        || td.emits.iter().flat_map(|e| e.iter()).any(|e| {
            e.payload_schema.iter().flat_map(|p| p.iter()).any(|f| payload_field_typed_by(f, entity))
        })
}

fn payload_field_typed_by(field: &orbital_core_base::schema::PayloadField, entity: &str) -> bool {
    field.field_type.trim_matches(|c| c == '[' || c == ']') == entity
        || field.properties.iter().flat_map(|p| p.iter()).any(|f| payload_field_typed_by(f, entity))
        || field.additional_properties.as_deref().is_some_and(|f| payload_field_typed_by(f, entity))
}

/// Make auto-pulled sibling traits app-unique across orbitals.
///
/// An auto-pulled sibling keeps its source name within its orbital so the
/// pulling trait's `@trait.<Sibling>` reference still resolves. When two
/// orbitals compose the SAME source atom, each pulls a sibling with the same
/// name, colliding app-wide (`ORB_T_DUPLICATE_NAME`). Trait names must be
/// unique per app, so rename the colliding pulled siblings — prefixing with the
/// owning orbital name — and rewrite that orbital's `@trait.<old>` literals so
/// the reference tracks the rename. Only renames a pulled sibling when its name
/// also appears (pulled or explicit) in another orbital, so single-use pulls
/// keep their clean source name. A derived orbital can already carry its
/// upstream's `<Orbital><Name>` copy; its own pull then takes the next free
/// `<Orbital><Name><N>` rather than staying bare.
fn uniquify_cross_orbital_pulled_siblings(
    orbitals: &mut [Orbital],
    mut ledger: Option<&mut orbital_core_base::identity::IdentityLedger>,
    pulled_by_orbital: &[(usize, Vec<String>)],
) -> Result<(), InlineError> {
    if pulled_by_orbital.is_empty() {
        return Ok(());
    }
    // Count how many orbitals declare each trait name (any kind).
    let mut name_orbital_count: HashMap<String, usize> = HashMap::new();
    for orbital in orbitals.iter() {
        let mut local: HashSet<String> = HashSet::new();
        for tr in &orbital.traits {
            if let Some(n) = trait_ref_name(tr) {
                local.insert(n.to_string());
            }
        }
        for n in local {
            *name_orbital_count.entry(n).or_default() += 1;
        }
    }
    // Stamp-before-rename: a display rename applies to the DECLARATION + the
    // ledger. The first copy of a stamped pulled sibling keeps its id (ledger
    // row renamed along); every ADDITIONAL copy of the same source trait is a
    // distinct declaration and gets its own deterministic identity
    // (`derive_id(source_id, orbital_name)` + a cloned ledger row) — one ledger
    // row cannot carry two curNames.
    let mut id_claimed: HashSet<String> = HashSet::new();
    let mut taken: HashSet<String> = name_orbital_count.keys().cloned().collect();
    let mut qualified_renames: Vec<(String, orbital_core_base::collections::IndexMap<String, RenamedTrait>)> = Vec::new();
    for (orbital_idx, pulled) in pulled_by_orbital {
        let orbital_name = orbitals[*orbital_idx].name.clone();
        let colliding: Vec<(String, String)> = pulled
            .iter()
            .filter(|old| name_orbital_count.get(old.as_str()).copied().unwrap_or(0) > 1)
            .map(|old| {
                let base = format!("{orbital_name}{old}");
                let mut new_name = base.clone();
                let mut n = 2;
                while taken.contains(&new_name) {
                    new_name = format!("{base}{n}");
                    n += 1;
                }
                taken.insert(new_name.clone());
                (old.clone(), new_name)
            })
            .collect();
        let renames = prefix_orbital_traits(orbitals, ledger.as_deref_mut(), &mut id_claimed, *orbital_idx, &colliding)?;
        if !renames.is_empty() {
            qualified_renames.push((orbital_name, renames));
        }
    }
    follow_qualified_listens(orbitals, &qualified_renames)
}

/// Where a renamed trait went: its new name and the id it now carries.
struct RenamedTrait {
    name: String,
    id: Option<String>,
}

/// Renames each `(old, new)` of `names` declared inline in `orbitals[orbital_idx]`, with its ledger row, its sibling
/// listens, `@trait.<name>` embeds and page references; returns old name -> the renamed trait.
fn prefix_orbital_traits(
    orbitals: &mut [Orbital],
    ledger: Option<&mut orbital_core_base::identity::IdentityLedger>,
    id_claimed: &mut HashSet<String>,
    orbital_idx: usize,
    names: &[(String, String)],
) -> Result<orbital_core_base::collections::IndexMap<String, RenamedTrait>, InlineError> {
    let orbital_idx = &orbital_idx;
    let orbital_name = orbitals[*orbital_idx].name.clone();
    let mut renames: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
    let mut renamed: orbital_core_base::collections::IndexMap<String, RenamedTrait> = orbital_core_base::collections::IndexMap::default();
    {
        let mut id_renames: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        // (source_id, new_name, derived_copy_id) — applied to the ledger after
        // the trait borrow ends.
        let mut ledger_ops: Vec<(String, String, Option<String>)> = Vec::new();
        for (old_name, new_name) in names {
            let new_name = new_name.clone();
            let orbital = &mut orbitals[*orbital_idx];
            // The new id is settled before any trait is edited, so a listener declared above its source follows it too.
            let source_id = orbital
                .traits
                .iter()
                .find(|tr| !matches!(tr, TraitReference::Reference { .. }) && tr.trait_name() == Some(old_name.as_str()))
                .and_then(|tr| tr.trait_decl_id().map(str::to_string));
            let new_id = source_id.map(|source_id| {
                if id_claimed.insert(source_id.clone()) {
                    ledger_ops.push((source_id.clone(), new_name.clone(), None));
                    source_id
                } else {
                    let copy_id = orbital_core_base::identity::derive_id(&source_id, &orbital_name);
                    id_renames.insert(source_id.clone(), copy_id.clone());
                    ledger_ops.push((source_id, new_name.clone(), Some(copy_id.clone())));
                    copy_id
                }
            });
            for tr in orbital.traits.iter_mut() {
                match tr {
                    TraitReference::Inline(_) | TraitReference::Bound { .. } => edit_linked(tr, |td| {
                        let renames_self = td.name == *old_name;
                        let follows_listen = td.listens.iter().flatten().any(|l| {
                            matches!(&l.source, Some(orbital_core_base::schema::ListenSource::Trait { trait_name, .. }) if trait_name == old_name)
                        });
                        if !(renames_self || follows_listen) {
                            return;
                        }
                        let td = Arc::make_mut(td);
                        if td.name == *old_name {
                            td.name = new_name.clone();
                            td.id = new_id.clone();
                        }
                        // A sibling-listening parent in the same orbital points its
                        // `listens` source at the old sibling name; track the rename.
                        if let Some(listens) = td.listens.as_mut() {
                            listens.edit(|listens| {
                                for listen in listens.iter_mut() {
                                    if let Some(orbital_core_base::schema::ListenSource::Trait {
                                        trait_name,
                                        trait_id,
                                    }) = listen.source.as_mut()
                                    {
                                        if trait_name == old_name {
                                            *trait_name = new_name.clone();
                                            if trait_id.is_some() {
                                                trait_id.clone_from(&new_id);
                                            }
                                        }
                                    }
                                }
                            });
                        }
                    })?,
                    TraitReference::Reference { .. } => {}
                }
            }
            renamed.insert(old_name.clone(), RenamedTrait { name: new_name.clone(), id: new_id });
            renames.insert(old_name.clone(), new_name);
        }
        if !ledger_ops.is_empty() {
            if let Some(ledger) = ledger {
                let at = RENAME_UNSTAMPED;
                for (source_id, new_name, copy_id) in &ledger_ops {
                    match copy_id {
                        None => ledger.rename(source_id, new_name, at),
                        Some(copy_id) => {
                            if let Some(src) = ledger.entries.get(source_id).cloned() {
                                let mut rename_hist = src.renames;
                                rename_hist.push(orbital_core_base::identity::RenameRecord {
                                    from: src.cur_name,
                                    to: new_name.clone(),
                                    at: at.to_string(),
                                });
                                ledger.entries.insert(
                                    copy_id.clone(),
                                    orbital_core_base::identity::LedgerEntry {
                                        id: copy_id.clone(),
                                        kind: src.kind,
                                        baked_name: src.baked_name,
                                        cur_name: new_name.clone(),
                                        renames: rename_hist,
                                        owner: src.owner,
                                        parent: src.parent,
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }
        // Rewrite the `@trait.<old>` literals this rename orphaned — in effect
        // trees AND config-field defaults. Id-first resolution cannot cover
        // these: a pulled sibling that entered the atom as a trait REFERENCE
        // (std-browse's `DataGrid1`/`DenseTableView` → ui-* atoms) has no local
        // declaration id at stamp time, so the referrer's `trait_embed_ids`
        // never carries the token and the name IS the only handle the binding
        // validator + runtime resolve by.
        if !renames.is_empty() {
            for tr in orbitals[*orbital_idx].traits.iter_mut() {
                match tr {
                    TraitReference::Inline(_) | TraitReference::Bound { .. } => edit_linked(tr, |td| {
                        let mut rewritten = (**td).clone();
                        if rewrite_trait_embed_tokens(&mut rewritten, &renames) {
                            *td = Arc::new(rewritten);
                        }
                    })?,
                    TraitReference::Reference { .. } => {}
                }
            }
            for page in orbitals[*orbital_idx].pages.iter_mut().flatten() {
                let orbital_core_base::schema::PageRef::Inline(pd) = page else { continue };
                for tr in pd.traits.iter_mut().flatten() {
                    match tr {
                        TraitReference::Reference { reference, ref_id, .. } => {
                            if let Some(to) = reference.as_deref().and_then(|name| renames.get(name)) {
                                *reference = Some(to.clone());
                            }
                            if let Some(to) = ref_id.as_deref().and_then(|id| id_renames.get(id)) {
                                *ref_id = Some(to.clone());
                            }
                        }
                        TraitReference::Inline(_) | TraitReference::Bound { .. } => {}
                    }
                }
            }
        }
    }
    if !renames.is_empty() {
        for expect in orbitals[*orbital_idx].expects.iter_mut().flatten() {
            match expect {
                ExpectDeclaration::Event { trait_name, .. }
                | ExpectDeclaration::State { trait_name, .. }
                | ExpectDeclaration::Transition { trait_name, .. } => {
                    if let Some(to) = renames.get(trait_name.as_str()) {
                        *trait_name = to.clone();
                    }
                }
                ExpectDeclaration::Page { traits, .. } => {
                    for name in traits.iter_mut().flatten() {
                        if let Some(to) = renames.get(name.as_str()) {
                            *name = to.clone();
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(renamed)
}

/// A listen in any orbital that names a renamed trait by its orbital (`PostOrbital.LoadingSpinner`) follows it.
fn follow_qualified_listens(
    orbitals: &mut [Orbital],
    qualified_renames: &[(String, orbital_core_base::collections::IndexMap<String, RenamedTrait>)],
) -> Result<(), InlineError> {
    let renamed_to = |source: &str, trait_name: &str| {
        qualified_renames
            .iter()
            .find(|(name, _)| name == source)
            .and_then(|(_, renames)| renames.get(trait_name))
    };
    for orbital in orbitals.iter_mut() {
        for tr in orbital.traits.iter_mut() {
            match tr {
                TraitReference::Inline(_) | TraitReference::Bound { .. } => edit_linked(tr, |td| {
                    let follows = td.listens.iter().flatten().any(|l| {
                        matches!(&l.source, Some(orbital_core_base::schema::ListenSource::Orbital { orbital: source, trait_name, .. })
                            if renamed_to(source, trait_name).is_some())
                    });
                    if !follows {
                        return;
                    }
                    if let Some(listens) = Arc::make_mut(td).listens.as_mut() {
                        listens.edit(|listens| {
                            for listen in listens.iter_mut() {
                                if let Some(orbital_core_base::schema::ListenSource::Orbital { orbital: source, trait_name, trait_id, .. }) =
                                    listen.source.as_mut()
                                {
                                    if let Some(to) = renamed_to(source, trait_name) {
                                        trait_name.clone_from(&to.name);
                                        if trait_id.is_some() {
                                            trait_id.clone_from(&to.id);
                                        }
                                    }
                                }
                            }
                        });
                    }
                })?,
                TraitReference::Reference { .. } => {}
            }
        }
    }
    Ok(())
}

/// (B) fix: the materialized primary name → derived id of every
/// REFERENCE-FORM orbital this schema declares (`orbital X = Alias.orbitals.Y
/// { … }`), computed order-free — WITHOUT requiring any other orbital in
/// `schema` to have resolved first, and without recursively inlining the
/// upstream. Each reference's alias is loaded SHALLOWLY (`loader.load`,
/// which caches by path — the REAL load `inline_orbital`'s own `uses` loop
/// performs moments later is then a cache hit, no duplicate work) and its
/// named orbital looked up directly in the loaded (un-inlined) schema: an
/// upstream's OWN primary entity id/name never change through inline
/// (zero-churn stamping — only a CONSUMER-side CLONE gets a fresh derived
/// id), so the shallow load's `entity.id` is exactly what the real resolve
/// pass would see too. Uses the SAME `materialized_primary_entity` pair
/// `resolve_orbital_reference` computes for itself — one owner. Best-effort:
/// a reference this pre-pass cannot resolve (unknown alias, malformed
/// reference string, upstream orbital not found) is silently skipped here —
/// the REAL `resolve_orbital_reference` call moments later still surfaces
/// the actual `InlineError` for it.
fn precompute_reference_form_primary_ids(
    orbitals: &[Orbital],
    loader: &mut ExternalOrbitalLoader,
    chain: &mut ImportChain,
    source_path: Option<&Path>,
) -> orbital_core_base::collections::IndexMap<String, String> {
    let mut out: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
    for orbital in orbitals {
        let Some(reference) = orbital.reference.as_ref() else {
            continue;
        };
        let Ok(ParsedReference::Orbital { alias, name }) = parse_reference(&reference.reference)
        else {
            continue;
        };
        let Some(use_decl) = orbital.uses.iter().flatten().find(|u| u.alias == alias) else {
            continue;
        };
        let Ok(loaded) = loader.load(&use_decl.from, source_path, chain) else {
            continue;
        };
        let Some(upstream) = loaded
            .schema
            .orbitals
            .iter()
            .find(|o| o.name == name)
            .cloned()
        else {
            continue;
        };
        let upstream_path = loaded.source_path.clone();
        if let Some((primary_name, primary_id)) =
            materialized_primary_entity(&upstream, reference, &orbital.name)
        {
            out.insert(primary_name, primary_id);
        } else if let Some((up_name, up_id, upstream_id)) =
            flattened_primary_entity(&upstream, loader, chain, Some(&upstream_path), 0)
        {
            let primary_name = reference
                .entity
                .clone()
                .unwrap_or_else(|| format!("{}{up_name}", orbital::import_prefix(&orbital.name, reference)));
            let primary_id = derive_materialized_id(
                up_id.as_deref(),
                upstream_id.as_deref(),
                &up_name,
                orbital::import_prefix(&orbital.name, reference),
                orbital_core_base::identity::IdKind::Entity);
            out.insert(primary_name, primary_id);
        }
    }
    out
}

/// An orbital's primary entity once its own import (if any) flattens: (name,
/// id, the orbital's effective id). Recursive through an import of an import;
/// mirrors `resolve_orbital_reference`'s primary naming and id derivation.
fn flattened_primary_entity(
    orbital: &Orbital,
    loader: &mut ExternalOrbitalLoader,
    chain: &mut ImportChain,
    source_path: Option<&Path>,
    depth: usize,
) -> Option<(String, Option<String>, Option<String>)> {
    const MAX_IMPORT_DEPTH: usize = 16;
    if let EntityRef::Inline(def) = &orbital.entity {
        return Some((def.name.clone(), def.id.clone(), orbital.id.clone()));
    }
    let reference = orbital.reference.as_ref()?;
    if depth >= MAX_IMPORT_DEPTH {
        return None;
    }
    let Ok(ParsedReference::Orbital { alias, name }) = parse_reference(&reference.reference) else {
        return None;
    };
    let use_decl = orbital.uses.iter().flatten().find(|u| u.alias == alias)?;
    let loaded = loader.load(&use_decl.from, source_path, chain).ok()?;
    let upstream = loaded
        .schema
        .orbitals
        .iter()
        .find(|o| o.name == name)
        .cloned()?;
    let upstream_path = loaded.source_path.clone();
    let (up_name, up_id, upstream_id) =
        flattened_primary_entity(&upstream, loader, chain, Some(&upstream_path), depth + 1)?;
    let final_name = reference
        .entity
        .clone()
        .unwrap_or_else(|| format!("{}{up_name}", orbital::import_prefix(&orbital.name, reference)));
    let final_id = derive_materialized_id(
        up_id.as_deref(),
        upstream_id.as_deref(),
        &up_name,
        orbital::import_prefix(&orbital.name, reference),
        orbital_core_base::identity::IdKind::Entity);
    let effective_id = orbital.id.clone().or_else(|| {
        upstream_id
            .as_deref()
            .map(|uid| orbital_core_base::identity::derive_id(uid, &orbital.name))
    });
    Some((final_name, Some(final_id), effective_id))
}

/// G1 (`docs/Almadar_Compiler_Gaps.md` §82): every reference-form orbital
/// among `orbitals`, keyed by (upstream alias, upstream orbital name),
/// mapped to that import's local name + every kept trait's final
/// name/derived id (`materialized_trait_subs`) — built ONCE, order-free,
/// straight off each reference's UPSTREAM schema, the same shallow-load
/// pattern `precompute_reference_form_primary_ids` already uses (same
/// caching, same best-effort skip on an unresolvable reference — the REAL
/// `resolve_orbital_reference` call moments later still surfaces the actual
/// error for it). Consulted by `rewrite_listen_sources` so an `Orbital`-kind
/// listen source naming ANY reference-form import of the SAME alias
/// re-points at that import's local name/trait, whichever import — this one
/// or a sibling — was declared first. Takes `&[Orbital]` (not `&OrbitalSchema`)
/// so it can scope to either the TOP-LEVEL schema's own orbitals or one
/// nested alias's own `inlined_orbitals` batch — each is its own "schema" of
/// sibling imports for this purpose.
fn precompute_reference_form_listen_targets(
    orbitals: &[Orbital],
    loader: &mut ExternalOrbitalLoader,
    chain: &mut ImportChain,
    source_path: Option<&Path>,
) -> (
    HashMap<(String, String), SiblingImportInfo>,
    ImportedTraitNames,
) {
    let mut out: HashMap<(String, String), SiblingImportInfo> = HashMap::new();
    let mut by_local: ImportedTraitNames = HashMap::new();
    for orbital in orbitals {
        let Some(reference) = orbital.reference.as_ref() else {
            continue;
        };
        let Ok(ParsedReference::Orbital { alias, name }) = parse_reference(&reference.reference)
        else {
            continue;
        };
        let Some(use_decl) = orbital.uses.iter().flatten().find(|u| u.alias == alias) else {
            continue;
        };
        let Ok(loaded) = loader.load(&use_decl.from, source_path, chain) else {
            continue;
        };
        let Some(upstream) = loaded
            .schema
            .orbitals
            .iter()
            .find(|o| o.name == name)
            .cloned()
        else {
            continue;
        };
        let upstream_path = loaded.source_path.clone();
        let mut trait_subs = materialized_trait_subs(&upstream, reference, &orbital.name, &trait_refs_unmemoized);
        // An upstream that is itself an import carries only its body traits until
        // it flattens; address what it will carry, with the ids inlining gives it.
        if upstream.reference.is_some() {
            let only_kept = reference.only.as_ref().map(|v| only_closure(&upstream, v, &trait_refs_unmemoized));
            let (flattened, upstream_id) =
                flattened_traits(&upstream, loader, chain, Some(&upstream_path), 0);
            trait_subs = flattened
                .into_iter()
                .filter(|(n, _)| match &only_kept {
                    Some(only) => only.contains(n),
                    None => !reference.omit.iter().flatten().any(|o| o == n),
                })
                .map(|(n, id)| {
                    let final_id = derive_materialized_id(
                        id.as_deref(),
                        upstream_id.as_deref(),
                        &n,
                        orbital::import_prefix(&orbital.name, reference),
                        orbital_core_base::identity::IdKind::Trait);
                    (n.clone(), (format!("{}{n}", orbital::import_prefix(&orbital.name, reference)), final_id))
                })
                .collect();
        }
        by_local.insert(orbital.name.clone(), trait_subs.clone());
        let key = (alias, name);
        let (mut page_remaps, mut imports) = out
            .remove(&key)
            .map(|prev: SiblingImportInfo| (prev.page_remaps, prev.imports))
            .unwrap_or_default();
        imports.push((orbital.name.clone(), trait_subs.clone()));
        // An upstream that is itself an import declares its pages only once it flattens.
        let remap = if upstream.reference.is_some() {
            let paths = flattened_page_paths(&upstream, loader, chain, Some(&upstream_path), 0);
            orbital::page_remap_over(&paths, reference)
        } else {
            effective_page_remap(&upstream, reference)
        };
        if !remap.is_empty() {
            page_remaps.push((orbital.name.clone(), remap));
        }
        out.insert(
            key,
            SiblingImportInfo {
                local_name: orbital.name.clone(),
                trait_subs,
                page_remaps,
                imports,
            },
        );
    }
    (out, by_local)
}

/// The page paths an orbital carries once its own import (if any) flattens: its inline
/// pages, plus every surviving upstream page under the path its `pages` remap gives it.
/// Recursive through an import of an import; mirrors `flattened_traits`.
fn flattened_page_paths(
    orbital: &Orbital,
    loader: &mut ExternalOrbitalLoader,
    chain: &mut ImportChain,
    source_path: Option<&Path>,
    depth: usize,
) -> Vec<String> {
    const MAX_IMPORT_DEPTH: usize = 16;
    let mut paths: Vec<String> = orbital
        .pages
        .iter()
        .flatten()
        .filter_map(|p| match p {
            PageRef::Inline(pd) => Some(pd.path.clone()),
            _ => None,
        })
        .collect();
    let Some(reference) = orbital.reference.as_ref() else {
        return paths;
    };
    if depth >= MAX_IMPORT_DEPTH {
        return paths;
    }
    let Ok(ParsedReference::Orbital { alias, name }) = parse_reference(&reference.reference) else {
        return paths;
    };
    let Some(use_decl) = orbital.uses.iter().flatten().find(|u| u.alias == alias) else {
        return paths;
    };
    let Ok(loaded) = loader.load(&use_decl.from, source_path, chain) else {
        return paths;
    };
    let Some(upstream) = loaded.schema.orbitals.iter().find(|o| o.name == name).cloned() else {
        return paths;
    };
    let upstream_path = loaded.source_path.clone();
    for up in flattened_page_paths(&upstream, loader, chain, Some(&upstream_path), depth + 1) {
        if reference.omit.iter().flatten().any(|o| o == &up) {
            continue;
        }
        let local = reference
            .pages
            .as_ref()
            .and_then(|m| m.get(&up))
            .cloned()
            .unwrap_or(up);
        if !paths.contains(&local) {
            paths.push(local);
        }
    }
    paths
}

/// The traits an orbital carries once its own import (if any) flattens — its
/// body traits, plus every surviving upstream trait as `<orbital><upstream>` —
/// each with the id inlining gives it, and the orbital's own effective id.
/// Recursive through an import of an import; mirrors `resolve_orbital_reference`.
fn flattened_traits(
    orbital: &Orbital,
    loader: &mut ExternalOrbitalLoader,
    chain: &mut ImportChain,
    source_path: Option<&Path>,
    depth: usize,
) -> (Vec<(String, Option<String>)>, Option<String>) {
    const MAX_IMPORT_DEPTH: usize = 16;
    let mut traits: Vec<(String, Option<String>)> = orbital
        .traits
        .iter()
        .filter_map(|t| match t {
            TraitReference::Inline(td) => Some((td.name.clone(), td.id.clone())),
            TraitReference::Reference { binding, .. } => binding.name.clone().map(|n| (n, binding.id.clone())),
            TraitReference::Bound { .. } => t.trait_name().map(|n| (n.to_string(), t.trait_decl_id().map(str::to_string))),
        })
        .collect();
    let own_id = orbital.id.clone();
    let Some(reference) = orbital.reference.as_ref() else {
        return (traits, own_id);
    };
    if depth >= MAX_IMPORT_DEPTH {
        return (traits, own_id);
    }
    let Ok(ParsedReference::Orbital { alias, name }) = parse_reference(&reference.reference) else {
        return (traits, own_id);
    };
    let Some(use_decl) = orbital.uses.iter().flatten().find(|u| u.alias == alias) else {
        return (traits, own_id);
    };
    let Ok(loaded) = loader.load(&use_decl.from, source_path, chain) else {
        return (traits, own_id);
    };
    let Some(upstream) = loaded
        .schema
        .orbitals
        .iter()
        .find(|o| o.name == name)
        .cloned()
    else {
        return (traits, own_id);
    };
    let upstream_path = loaded.source_path.clone();
    let only_kept = reference.only.as_ref().map(|v| only_closure(&upstream, v, &trait_refs_unmemoized));
    let (upstream_traits, upstream_id) =
        flattened_traits(&upstream, loader, chain, Some(&upstream_path), depth + 1);
    for (n, id) in upstream_traits {
        let kept = match &only_kept {
            Some(only) => only.contains(&n),
            None => !reference.omit.iter().flatten().any(|o| o == &n),
        };
        if kept {
            let final_id = derive_materialized_id(
                id.as_deref(),
                upstream_id.as_deref(),
                &n,
                orbital::import_prefix(&orbital.name, reference),
                orbital_core_base::identity::IdKind::Trait);
            traits.push((format!("{}{n}", orbital::import_prefix(&orbital.name, reference)), Some(final_id)));
        }
    }
    let effective_id = own_id.or_else(|| {
        upstream_id
            .as_deref()
            .map(|uid| orbital_core_base::identity::derive_id(uid, &orbital.name))
    });
    (traits, effective_id)
}

/// Entity name → id over a batch of orbitals' inline entities (primary and
/// auxiliary); a reference-form orbital's unresolved placeholder doesn't count.
fn inline_entity_ids(orbitals: &[Orbital]) -> orbital_core_base::collections::IndexMap<String, String> {
    orbitals
        .iter()
        .flat_map(Orbital::entity_refs)
        .filter_map(|e| match e {
            EntityRef::Inline(def) => Some((def.name.clone(), def.id.clone())),
            _ => None,
        })
        .filter_map(|(name, id)| id.map(|id| (name, id)))
        .collect()
}

/// Each reference-form orbital by its LOCAL name → upstream trait name →
/// (materialized name, derived id).
type ImportedTraitNames = HashMap<String, HashMap<String, (String, String)>>;

/// A consumer addresses an imported orbital's trait by the import's local name
/// and the trait's upstream name (`Things.ThingPersistor.SAVED`, or
/// `ThingPersistor.SAVED` from a sibling authored in the import body); land
/// every such `listens` source and event-typed config value on the
/// materialized `<Local><Upstream>` trait. Runs once the orbitals are inlined.
fn address_imported_traits(orbitals: &mut [Orbital], imported: &ImportedTraitNames) -> Result<(), InlineError> {
    if imported.is_empty() {
        return Ok(());
    }
    // A trait present under the exact name (one the consumer authored in the
    // import body) is what that name means; only absent names map.
    let present: HashSet<(String, String)> = orbitals
        .iter()
        .flat_map(|o| {
            o.traits.iter().filter_map(|t| match t {
                TraitReference::Inline(_) | TraitReference::Bound { .. } => t.trait_name().map(|n| (o.name.clone(), n.to_string())),
                TraitReference::Reference { .. } => None,
            })
        })
        .collect();
    for orbital in orbitals.iter_mut() {
        let own = orbital.name.clone();
        let resolve = |source: &mut ListenSource| {
            let (scope, trait_name, trait_id) = match source {
                ListenSource::Trait {
                    trait_name,
                    trait_id,
                } => (own.as_str(), trait_name, trait_id),
                ListenSource::Orbital {
                    orbital,
                    trait_name,
                    trait_id,
                    ..
                } => (orbital.as_str(), trait_name, trait_id),
                ListenSource::Any => return,
            };
            if present.contains(&(scope.to_string(), trait_name.clone())) {
                return;
            }
            if let Some((final_name, final_id)) = imported
                .get(scope)
                .and_then(|subs| subs.get(trait_name.as_str()))
            {
                *trait_name = final_name.clone();
                *trait_id = Some(final_id.clone());
            }
        };
        for tr in orbital.traits.iter_mut() {
            match tr {
                TraitReference::Inline(_) | TraitReference::Bound { .. } => edit_linked(tr, |td| {
                    let moves = |source: &ListenSource| {
                        let mut moved = source.clone();
                        resolve(&mut moved);
                        moved != *source
                    };
                    let mut touched = td.listens.iter().flatten().any(|l| l.source.as_ref().is_some_and(&moves));
                    if !touched && td.config.is_some() {
                        let mut probe = (**td).clone();
                        orbital_core_base::schema::instantiate::map_config_event_addresses(&mut probe, &mut |event, source| {
                            let mut moved = source.clone();
                            resolve(&mut moved);
                            (moved != *source).then(|| {
                                touched = true;
                                (event.to_string(), moved)
                            })
                        });
                    }
                    if !touched {
                        return;
                    }
                    let td = Arc::make_mut(td);
                    if let Some(listens) = td.listens.as_mut() {
                        listens.edit(|listens| {
                            for listen in listens.iter_mut() {
                                if let Some(source) = listen.source.as_mut() {
                                    resolve(source);
                                }
                            }
                        });
                    }
                    orbital_core_base::schema::instantiate::map_config_event_addresses(td, &mut |event, source| {
                        let mut moved = source.clone();
                        resolve(&mut moved);
                        (moved != *source).then(|| (event.to_string(), moved))
                    });
                })?,
                TraitReference::Reference { .. } => {}
            }
        }
    }
    Ok(())
}

/// A §52 rebind-merge whose target didn't resolve within its own orbital —
/// no local auxiliary by that name yet, and not the orbital's own primary
/// (`merge_into_named_entity` tried the single-orbital slice and came back
/// empty). Held until `inline_schema_with_orbital_diagnostics` has finished
/// inlining EVERY orbital (so every Gap #22 no-rebind auxiliary is
/// registered and every sibling orbital's primary entity exists), then
/// retried once, schema-wide, via the SAME `merge_into_named_entity`. Covers
/// both known misplacement shapes with one mechanism: a target registered
/// only by a LATER no-rebind import in this same orbital (ordering), and a
/// target that is a SIBLING orbital's primary or auxiliary entity
/// (cross-orbital). A target that still resolves nowhere after the
/// schema-wide retry is simply never merged — `ORB_T_REBIND_TARGET_UNRESOLVED`
/// (`validation::trait_validator::validate_entity_rebind`) reports it; there
/// is no fallback landing site left.
#[derive(Clone)]
struct DeferredMerge {
    target: String,
    imported: EntityDefinition,
    intrinsic_only: bool,
    required_data: HashSet<String>,
    referenced_fields: HashSet<String>,
    written_fields: HashSet<String>,
}

/// The import as its author wrote it: a file import the loader anchored to an absolute path (`anchor_relative_uses`)
/// is spelled relative to the file that declares it again, so a resolved program carries no machine path; a package
/// import is already its qualified id and stays as it is.
fn written_import_label(from: &str, declaring_file: Option<&Path>) -> String {
    let from_path = Path::new(from);
    let Some(dir) = declaring_file
        .and_then(Path::parent)
        .and_then(|dir| std::path::absolute(dir).ok())
    else {
        return from.to_string();
    };
    if !from_path.is_absolute() {
        return from.to_string();
    }
    let target: Vec<_> = from_path.components().collect();
    let base: Vec<_> = dir.components().collect();
    let shared = target.iter().zip(&base).take_while(|(a, b)| a == b).count();
    if shared == 0 {
        return from.to_string();
    }
    let mut spelled = if shared == base.len() { String::from(".") } else { vec![".."; base.len() - shared].join("/") };
    for component in &target[shared..] {
        spelled.push('/');
        spelled.push_str(&component.as_os_str().to_string_lossy());
    }
    spelled
}

/// The import-loading state shared by every orbital of one `inline_schema` run.
struct ImportRun<'a> {
    loader: &'a mut ExternalOrbitalLoader,
    chain: &'a mut ImportChain,
    imports: &'a mut ImportMemo,
    references: &'a mut ReferenceSink,
}

/// What inlining one orbital reports back to its caller.
struct InlineOutputs<'a> {
    /// When set (top-level orbitals only), receives the names of traits added by
    /// the auto-pull loop so `inline_schema` can uniquify cross-orbital collisions.
    pulled_names: Option<&'a mut Vec<String>>,
    recorder: &'a mut Vec<ConfigProvenanceRecord>,
    diagnostics: &'a mut Vec<orbital::OrbitalRefDiagnostic>,
    uses_config_sites: &'a mut Vec<orbital::UsesConfigSite>,
    /// §52 rebind-merge landing sites a call couldn't resolve locally, shared by every
    /// `inline_orbital` call of the run (recursive alias loads included). See `DeferredMerge`.
    deferred_merges: &'a mut Vec<DeferredMerge>,
    spliced_wrapper_ids: &'a mut Vec<String>,
}

/// Inline all references in an orbital.
///
/// `is_top_level` distinguishes the consumer-facing entry call (true) from
/// recursive calls used to load imports (false). When loading an import for a
/// caller, we MUST NOT pre-substitute the imported atom's `@config.X` bindings
/// with its own declared defaults — the caller's `apply_overrides_to_trait`
/// pass needs the raw `@config.X` strings present so its override values can
/// replace them. Eager default substitution at import-load time clobbers the
/// override surface for any field that has a default declared on the atom.
fn inline_orbital(
    orbital: &mut Orbital,
    source_path: Option<&Path>,
    is_top_level: bool,
    // `.lolo` spans (Stage C): this orbital's index into the TOP-LEVEL
    // `schema.orbitals` array (`Some` only when `is_top_level` — a
    // recursively-inlined alias orbital lives in a different file's index
    // space, so `None` there; `diag_path` falls back to the old
    // `orbitals[name=X]` shape, unresolvable but not a regression since it
    // never resolved before either). See `resolve_orbital_reference`'s own
    // `orbital_index` doc.
    orbital_index: Option<usize>,
    // `entity_ids` stays the TOP-LEVEL consumer's roster through recursive calls (an import's own
    // `entities {}` remap resolves against it), except for an alias's own orbitals, which name theirs;
    // `listen_source_targets` is per `uses` namespace.
    consumer: ConsumerScope<'_>,
    run: ImportRun<'_>,
    outputs: InlineOutputs<'_>,
) -> Result<(), InlineError> {
    let ConsumerScope { schema_config, entity_ids: consumer_entity_ids, .. } = consumer;
    let ImportRun { loader, chain, imports, references } = run;
    let InlineOutputs {
        pulled_names: pulled_names_sink,
        recorder,
        diagnostics: orbital_ref_diagnostics,
        uses_config_sites,
        deferred_merges,
        spliced_wrapper_ids,
    } = outputs;
    for reference in &mut orbital.traits {
        match reference {
            TraitReference::Inline(_) | TraitReference::Bound { .. } => edit_linked(reference, |definition| {
                if definition.source_declaration.is_none() && definition.id.is_some() {
                    orbital_core_base::schema::capture_trait_source_declaration(Arc::make_mut(definition))
                        .expect("a trait definition serializes to JSON");
                }
            })?,
            TraitReference::Reference { .. } => {}
        }
    }
    // Skip the import-loading + reference-substitution machinery when
    // the orbital has no `uses[]` declarations (e.g. an atom compiled
    // standalone). Inline traits still need their own declared
    // `@config.X` defaults substituted before codegen, since
    // codegen/guard.rs `OirBindingRoot::Config` emits `undefined` on
    // the assumption the inline phase resolved every config binding.
    // Run that one substitution pass ONLY when this orbital is the
    // top-level compilation target (atom-standalone codegen). When the
    // orbital is being loaded as an import, defer the substitution so
    // the consumer's overrides can replace `@config.X` strings first.
    let mut aliases = HashSet::new();
    for (i, decl) in orbital.uses.iter().flatten().enumerate() {
        if !aliases.insert(decl.alias.as_str()) {
            return Err(InlineError::DuplicateUseAlias {
                alias: decl.alias.to_string(),
                path: format!("orbitals[name={}].uses[{}]", orbital.name, i),
            });
        }
    }
    let uses = match &orbital.uses {
        Some(uses) if !uses.is_empty() => uses.clone(),
        _ => {
            if is_top_level {
                for trait_ref in orbital.traits.iter_mut() {
                    match trait_ref {
                        TraitReference::Inline(_) | TraitReference::Bound { .. } => edit_linked(trait_ref, |trait_def| {
                        if trait_def.config.as_ref().is_none_or(|config| config.is_empty()) {
                            return;
                        }
                        let trait_def = Arc::make_mut(trait_def);
                        // §157 `config-knobs`, §12 three-level chain: an
                        // uncomposed orbital (no `uses[]`) still has traits
                        // whose OWN declared config defaults may forward to
                        // this orbital's (or the app's) `config {}`
                        // (`label: string = @config.title`) — resolve those
                        // BEFORE folding the trait's effective config into its
                        // transitions/ticks below, the same fix the `uses[]`
                        // path applies via `inline_traits`'s top-level `Inline`
                        // arm (`phases/inline/trait.rs`).
                        if let Some(resolved) = r#trait::forwarded_sibling_config_from(
                            trait_def.config.as_ref(),
                            &ForwardRungs { orbital_config: orbital.config.as_ref(), schema_config, ..Default::default() },
                        ) {
                            let cfg = trait_def.config.get_or_insert_with(orbital_core_base::collections::IndexMap::default);
                            for (key, field) in resolved {
                                cfg.insert(key, field);
                            }
                        }
                        let outcome = apply_inline_config_defaults(trait_def);
                        recorder.extend(outcome.provenance);
                        references.gated_os_uses.absorb(outcome.gated_os_uses);
                        })?,
                        TraitReference::Reference { .. } => {}
                    }
                }
                // Lambda-scope splice runs on the top-level target only —
                // AFTER config-default substitution so wrapper templates
                // carry the author's expressions, and only once every
                // `@config.X` is final (an import load defers substitution,
                // so splicing there would freeze pre-override templates).
                spliced_wrapper_ids
                    .extend(splice_lambda_trait_refs(orbital, &format!("orbitals[name={}]", orbital.name))?);
                page::resolve_page_addresses(&mut orbital.pages, orbital.config.as_ref(), schema_config);
            }
            return Ok(());
        }
    };

    // Build context by loading all imports.
    let mut ctx = InlineContext::new();
    ctx.trait_origins = loader.trait_origins();
    ctx.current_source_path = source_path.map(|path| loader.canonical(path));
    // When this orbital is itself an import (not the top-level compilation
    // target), defer `@config.X` substitution in resolved traits so a downstream
    // consumer can still override those bindings. Substituting here with this
    // import's own defaults would bake the value in and clobber the consumer's
    // override surface (the variation → base → consumer config-override path).
    ctx.defer_config_subst = !is_top_level || references.keep_config_reads;
    // Only the compiled file's own references are answered; an import's are the import's business.
    ctx.collect_references = references.enabled && is_top_level;

    // (A) fix: per-alias schema (app-level) config rung for `orbital X =
    // Alias.orbitals.Y { … }` — the ALIAS's own loaded `config {}`, folded
    // with THIS `uses Alias { config {…} }` call-site override. Built here,
    // beside `ctx.add_alias_multi` below, so `resolve_orbital_reference`
    // (called after the whole `uses` loop) can look it up by alias instead
    // of receiving the CONSUMER's own top-level `schema_config` — a
    // different file's app knobs entirely, which is what it was
    // (incorrectly) receiving before.
    let mut alias_schema_configs: orbital_core_base::collections::IndexMap<String, orbital_core_base::collections::IndexMap<String, ConfigField>> = orbital_core_base::collections::IndexMap::default();

    // A lazy import splits off only in the program being compiled; inside an import it resolves like any other.
    for use_decl in uses.iter().filter(|u| u.lazy != Some(true) || !is_top_level) {
        // Phase F.10: recursive composition. The loaded orbital may itself
        // declare `uses[]` and reference traits from yet another orbital
        // (e.g. organism → molecule → atom). Without recursive inlining
        // here, the consumer's `get_trait` lookup would find the loaded
        // orbital's traits as `TraitReference::Reference` (still pointing
        // at the deeper layer) and pass them through unchanged, breaking
        // the chain. We clone every loaded orbital + remember the source
        // path, then recursively call `inline_orbital` so each clone has
        // its own references already inlined before the consumer queries.
        //
        // The loader cache remains the source of truth for raw parsed
        // schemas; the inlined clones exist only in this consumer's
        // context.
        //
        // Multi-orbital fix: organisms (and any behavior that publishes
        // multiple orbitals in one `.orb`) declare traits/pages across
        // orbitals 0..N. Previously this loop took only `orbitals.first()`,
        // so any ref targeting a trait in orbital 1+ failed to resolve with
        // "Trait X not found in orbital Y". We now clone ALL orbitals and
        // stash them in the context, so `get_trait` / `get_page` /
        // `get_service` can iterate every orbital.
        let (loaded_source, loaded_schema_config) = {
            let loaded = loader.load(&use_decl.from, source_path, chain)?;
            if loaded.schema.orbitals.is_empty() {
                // Defensive: a valid imported `.orb` always has at least one
                // orbital (the parser rejects empty ones), so this branch
                // should be unreachable. Skip the alias rather than panic.
                continue;
            }
            (loaded.source_path.clone(), loaded.schema.config.clone())
        };

        // `uses A from "…" { config { … } }` — a call-site override of a
        // knob the imported behavior's app-level `config {}` never declared
        // is the JS twin's ORB_U_CONFIG_UNKNOWN_KEY (Almadar_Orbital_Import.md
        // §4.5). Collected as a diagnostic (not a hard error) so the rest of
        // this orbital still inlines; W4-R turns it into the validator code.
        if ctx.collect_references {
            ctx.reference_pairs.borrow_mut().push(ReferencePair {
                kind: ReferenceKind::Uses,
                alias: use_decl.alias.to_string(),
                name: use_decl.alias.to_string(),
                path: match orbital_index {
                    Some(i) => format!("orbitals[{i}]"),
                    None => format!("orbitals[name={}]", orbital.name),
                },
                call_site: ReferenceCallSite::Uses(use_decl.clone()),
                declaration: ReferenceDeclaration::AliasConfig(loaded_schema_config.clone().unwrap_or_default()),
            });
        }
        if use_decl.config.is_some() {
            let path = match orbital_index {
                Some(i) => format!("orbitals[{i}]"),
                None => format!("orbitals[name={}]", orbital.name),
            };
            uses_config_sites.push(orbital::UsesConfigSite {
                path,
                alias: use_decl.alias.to_string(),
            });
        }

        // Fold this alias's OWN loaded app-config with its call-site
        // override — the SAME fold `resolve_orbital_reference`'s own
        // orbital-rung uses (`fold_declared_config_override`), one owner.
        // `None` when the alias declares no app-level `config {}` at all
        // (nothing to key), matching the prior `Option`-typed passthrough.
        if let Some(mut folded) =
            fold_declared_config_override(loaded_schema_config.as_ref(), use_decl.config.as_ref())
        {
            // A `uses Alias { config { k: @config.j } }` override FORWARDS the
            // consumer's own app knob into the alias's app knob: take that
            // last hop here (whole-string token only, provenance stamped) so
            // the imported shells never see the literal token.
            orbital::forward_consumer_app_knobs(&mut folded, schema_config);
            alias_schema_configs.insert(use_decl.alias.to_string(), folded);
        }

        // An imported behavior inlines the same way wherever it is used with the
        // same `uses { config }` override, so it is inlined once per (file,
        // override) and reused. Its own reference-form orbitals resolve
        // `@config.X` against the alias config folded with that override.
        let alias_config: Option<orbital_core_base::collections::IndexMap<String, ConfigField>> = alias_schema_configs
            .get(use_decl.alias.as_str())
            .cloned()
            .or_else(|| loaded_schema_config.clone());
        let canonical = loader.canonical(&loaded_source);
        let import_key = match use_decl.config.as_ref() {
            Some(overrides) if !overrides.is_empty() => {
                let closure = match imports.reads.get(&canonical) {
                    Some(closure) => std::rc::Rc::clone(closure),
                    None => {
                        let mut closure = orbital_core_eval::config_use::ClosureKnobReads::default();
                        closure_reads(loader, &use_decl.from, source_path, chain, &mut closure, &mut HashSet::new())?;
                        let closure = std::rc::Rc::new(closure);
                        imports.reads.insert(canonical.clone(), std::rc::Rc::clone(&closure));
                        closure
                    }
                };
                let mut keyed: Vec<(&String, String)> = overrides
                    .iter()
                    .filter(|(k, _)| closure.is_read(k))
                    .map(|(k, v)| (k, serde_json::to_string(v).unwrap_or_default()))
                    .collect();
                keyed.sort();
                if keyed.is_empty() {
                    canonical
                } else {
                    std::path::PathBuf::from(format!("{}#uses-config={keyed:?}", canonical.display()))
                }
            }
            _ => canonical,
        };
        let (inlined_orbitals, composed, qualified, facts): SharedImport =
            if let Some(done) = imports.inlined.get_mut(&import_key) {
                done.served += 1;
                if done.served == 1 {
                    let before = trait_facts::trait_ptrs(&done.orbitals);
                    share_orbitals(std::rc::Rc::make_mut(&mut done.orbitals).as_mut_slice());
                    done.facts = std::rc::Rc::new(done.facts.moved(&before, &trait_facts::trait_ptrs(&done.orbitals)));
                }
                recorder.extend(done.provenance.iter().cloned());
                orbital_ref_diagnostics.extend(done.orbital_ref_diagnostics.iter().cloned());
                uses_config_sites.extend(done.uses_config_sites.iter().cloned());
                deferred_merges.extend(done.deferred_merges.iter().cloned());
                loader.mark_loaded(&done.loaded_files);
                loader.reads().replay(&done.reads);
                (
                    std::rc::Rc::clone(&done.orbitals),
                    std::rc::Rc::clone(&done.composed),
                    done.qualified.clone(),
                    std::rc::Rc::clone(&done.facts),
                )
            } else {
                #[cfg(test)]
                IMPORT_INLINES.with(|c| c.set(c.get() + 1));
                loader.reads().begin();
                let loaded_import = match loader.load(&use_decl.from, source_path, chain) {
                    Ok(loaded) => loaded,
                    Err(e) => {
                        loader.reads().end();
                        return Err(e.into());
                    }
                };
                let file_grants = loaded_import.schema.os_grants.clone();
                let mut inlined_orbitals = loaded_import.schema.orbitals.clone();
                for imported in &mut inlined_orbitals {
                    orbital::take_os_grants(imported, file_grants.as_ref());
                }
                let marks = (
                    recorder.len(),
                    orbital_ref_diagnostics.len(),
                    uses_config_sites.len(),
                    deferred_merges.len(),
                );
                let composed_mark = references.composed_names.len();
                loader.begin_recording();
                let inlined: Result<(), InlineError> = (|| {
                    // G1 (`docs/Almadar_Compiler_Gaps.md` §82): this loaded alias's OWN
                    // orbitals are a DIFFERENT `uses`-namespace than the caller's — a
                    // sibling-import listen source inside one of THEM resolves against
                    // THEIR OWN reference-form orbitals, never the caller's. Recomputed
                    // per alias load (cheap: `loader.load` inside it is a cache hit).
                    let (nested_listen_source_targets, nested_imported_trait_names) =
                        precompute_reference_form_listen_targets(
                            &inlined_orbitals,
                            loader,
                            chain,
                            Some(&loaded_source),
                        );
                    // The alias's own `entities {}` targets name ITS entities, never the
                    // importing program's.
                    let mut nested_entity_ids = inline_entity_ids(&inlined_orbitals);
                    nested_entity_ids.extend(precompute_reference_form_primary_ids(
                        &inlined_orbitals,
                        loader,
                        chain,
                        Some(&loaded_source),
                    ));
                    let mut nested_pulled: Vec<(usize, Vec<String>)> = Vec::new();
                    for (nested_idx, inlined_orbital) in inlined_orbitals.iter_mut().enumerate() {
                        let mut pulled: Vec<String> = Vec::new();
                        inline_orbital(
                            inlined_orbital,
                            Some(&loaded_source),
                            false,
                            None,
                            ConsumerScope {
                                schema_config: alias_config.as_ref(),
                                entity_ids: &nested_entity_ids,
                                listen_source_targets: &nested_listen_source_targets,
                            },
                            ImportRun {
                                loader: &mut *loader,
                                chain: &mut *chain,
                                imports: &mut *imports,
                                references: &mut *references,
                            },
                            InlineOutputs {
                                pulled_names: Some(&mut pulled),
                                recorder: &mut *recorder,
                                diagnostics: &mut *orbital_ref_diagnostics,
                                uses_config_sites: &mut *uses_config_sites,
                                deferred_merges: &mut *deferred_merges,
                                spliced_wrapper_ids: &mut Vec::new(),
                            },
                        )?;
                        // As at the top level: an orbital's final entities (an import's
                        // materialized auxiliaries included) are targets the alias's later
                        // orbitals may name.
                        for (name, id) in collect_orbital_entity_ids(inlined_orbital) {
                            nested_entity_ids.entry(name).or_insert(id);
                        }
                        if !pulled.is_empty() {
                            nested_pulled.push((nested_idx, pulled));
                        }
                    }
                    // As at the top level: siblings two of the alias's orbitals pull under one
                    // name are made app-unique, so an import of them carries distinct traits.
                    uniquify_cross_orbital_pulled_siblings(&mut inlined_orbitals, None, &nested_pulled)?;
                    address_imported_traits(&mut inlined_orbitals, &nested_imported_trait_names)?;
                    Ok(())
                })();
                let loaded_files = loader.end_recording();
                let reads = loader.reads().end();
                inlined?;
                // Land the alias's own cross-orbital merges on the alias's orbitals, so a
                // definition copied out of it (an import's clone or retarget) carries the merged
                // fields. Only a merge whose target the alias does not declare travels on to the
                // importing program; a landed one reaches it through the imports that use it.
                let mut unlanded: Vec<DeferredMerge> = Vec::new();
                for dm in deferred_merges.split_off(marks.3) {
                    reject_disagreeing_entity_merges(&inlined_orbitals, std::slice::from_ref(&dm))?;
                    let landed = merge_into_named_entity(
                        &mut inlined_orbitals,
                        &dm.target,
                        &dm.imported,
                        dm.intrinsic_only,
                        &dm.required_data,
                        &dm.referenced_fields,
                    );
                    if !landed {
                        unlanded.push(dm);
                    }
                }
                deferred_merges.extend(unlanded);
                move_copy_merges_to_owners(&mut inlined_orbitals);
                drop_shadowed_auxiliaries(&mut inlined_orbitals);
                let inlined_orbitals = std::rc::Rc::new(inlined_orbitals);
                let mut composed: HashMap<String, Vec<(String, String)>> = HashMap::new();
                for (orbital_name, shell, final_name) in &references.composed_names[composed_mark..] {
                    composed.entry(orbital_name.clone()).or_default().push((shell.clone(), final_name.clone()));
                }
                let composed = std::rc::Rc::new(composed);
                let qualified = context::QualifiedCache::default();
                let facts = std::rc::Rc::new(trait_facts::ImportTraitFacts::default());
                imports.inlined.insert(
                    import_key.clone(),
                    InlinedImport {
                        orbitals: std::rc::Rc::clone(&inlined_orbitals),
                        provenance: recorder[marks.0..].to_vec(),
                        orbital_ref_diagnostics: orbital_ref_diagnostics[marks.1..].to_vec(),
                        uses_config_sites: uses_config_sites[marks.2..].to_vec(),
                        deferred_merges: deferred_merges[marks.3..].to_vec(),
                        loaded_files,
                        reads,
                        composed: std::rc::Rc::clone(&composed),
                        qualified: qualified.clone(),
                        facts: std::rc::Rc::clone(&facts),
                        served: 0,
                    },
                );
                (inlined_orbitals, composed, qualified, facts)
            };

        // The source label used in error messages is the `from` string from
        // the `uses` declaration (e.g. `"std/behaviors/std-arcade-game"`).
        // That is what the author wrote, so it is the actionable label when
        // a trait/page lookup fails.
        ctx.add_alias_multi(&use_decl.alias, inlined_orbitals, written_import_label(&use_decl.from, source_path));
        ctx.set_behavior_name(&use_decl.alias, loader.load(&use_decl.from, source_path, chain)?.schema.name.clone());
        ctx.aliases
            .get_mut(use_decl.alias.as_str())
            .expect("registered alias")
            .source_path = Some(loader.canonical(&loaded_source));
        let entry = ctx.aliases.get_mut(use_decl.alias.as_str()).expect("registered alias");
        entry.composed = composed;
        entry.qualified = qualified;
        entry.facts = facts;
        entry.import_key = Some(import_key);
    }

    // `orbital X = Alias.orbitals.Y { … }` — resolve AFTER every alias in
    // this orbital's `uses` (including file-scope ones merged in above) is
    // loaded, so `Alias` resolves through the SAME per-orbital `ctx` loop
    // every other reference form uses, and BEFORE the entity-field auto-merge
    // below (which reads `orbital.entity`/`orbital.traits` and must see the
    // materialized ones, not the reference-form placeholder).
    if let Some(reference) = orbital.reference.as_ref() {
        if let Ok(ParsedReference::Orbital { alias, name }) = parse_reference(&reference.reference) {
            ctx.reference_orbital(&alias, &name);
        }
    }
    if let Some(reference) = orbital.reference.take() {
        let bound = resolve_orbital_reference(
            orbital,
            &reference,
            &ctx,
            &alias_schema_configs,
            consumer,
            orbital_index,
            OrbitalRefSinks { diagnostics: &mut *orbital_ref_diagnostics, deferred_merges: &mut *deferred_merges },
        )?;
        if let Ok(ParsedReference::Orbital { alias, .. }) = parse_reference(&reference.reference) {
            ctx.reference_entities = Some((alias, bound));
        }
        references.pairs.append(ctx.reference_pairs.get_mut());
        references
            .composed_names
            .extend(ctx.composed_names.take().into_iter().map(|(shell, to)| (orbital.name.clone(), shell, to)));
        drain_knob_reads(&ctx, &orbital.name, references);
        for (type_name, file) in ctx.pulled_type_files.take() {
            loader.record_type_origin(&orbital.name, &type_name, file);
        }
    }

    // ----------------------------------------------------------------
    // Auto-merge imported entity fields (GAP-AGB-MOLECULE-ENTITY-CONTRACT)
    // ----------------------------------------------------------------
    // When the caller's orbital has trait refs pointing at imported behaviors
    // via `linkedEntity`, auto-merge the imported behavior's canonical entity
    // fields INTO the caller's entity. This runs BEFORE entity resolution and
    // trait inlining so the full field set is available when @entity bindings
    // are checked.
    //
    // Merge rule: for each field in the imported behavior's canonical entity,
    // if the caller's entity doesn't already have a field with that name, add
    // it. Caller's fields win on name collision.
    let caller_entity_name = match &orbital.entity {
        EntityRef::Inline(e) => Some(e.name.clone()),
        _ => None,
    };
    if let Some(caller_entity_name) = caller_entity_name {
        // Collect (alias, trait_name) pairs from trait refs of the form
        // "Alias.traits.TraitName". Use a set to avoid merging the same
        // import's entity twice when multiple traits reference it.
        //
        // Two cases carry the imported entity's fields onto the caller entity:
        //   (a) an explicit `linkedEntity` rebind to the caller entity, and
        //   (b) NO rebind, but the imported trait's own bound entity NAME
        //       equals the caller entity name (the consumer re-declares an
        //       entity with the same name and composes the trait over it).
        // Case (b) is the depth-3 propagation fix: an organism that imports a
        // self-contained widget atom WITHOUT rebinding still reads the trait's
        // INTRINSIC `@entity.X` fields against its own same-named entity, so
        // those machinery fields must travel onto it.
        //
        // §52: the rebind target is honored, not assumed — each merge lands on
        // the entity the ref's `linkedEntity` names (primary or auxiliary),
        // falling back to the primary when the name matches neither (today's
        // behavior; the existing ORB_T rebind validators then report). Two
        // passes for borrow safety: collect over `&orbital.traits`, then apply
        // mutably. Known limitation: a rebind target that is an IMPORTED aux
        // entity (surfaced by the Gap-#22 pass below) is not yet present here
        // and falls back to the primary — author-declared extras always are.
        struct PendingMerge {
            target: Option<String>,
            imported: EntityDefinition,
            intrinsic_only: bool,
            required_data: HashSet<String>,
            referenced_fields: HashSet<String>,
            written_fields: HashSet<String>,
        }
        // Keyed on (alias, name, rebind target) — NOT (alias, name) alone.
        // The same imported trait rebound to two DIFFERENT targets in one
        // orbital (e.g. `Modal.traits.ModalRecordModal` composed once
        // `-> Listing` and again `-> ModQueueItem`) is two distinct merges,
        // each with its own destination; collapsing them by (alias, name)
        // silently dropped every rebind after the first one encountered.
        let mut merged_aliases: HashSet<(String, String, Option<String>)> = HashSet::new();
        let mut pending: Vec<PendingMerge> = Vec::new();
        let declared_entity_names: HashSet<String> = orbital
            .entity_refs()
            .filter_map(|entity| match entity {
                EntityRef::Inline(e) => Some(e.name.clone()),
                _ => None,
            })
            .collect();

        for trait_ref in &orbital.traits {
            if let TraitReference::Reference {
                reference: Some(ref ref_str),
                ref_id,
                binding,
            } = trait_ref
            {
                let TraitBinding { linked_entity, fields: field_renames, .. } = &**binding;
                if let Ok(ParsedReference::Trait { alias, name }) = parse_reference(ref_str) {
                    if let Some(mut imported_entity) =
                        ctx.get_bound_entity_for_trait_orbital(&alias, &name, ref_id.as_deref())
                    {
                        let (carries_fields, intrinsic_only) = match linked_entity {
                            // (a) explicit rebind: merge the full field set
                            // (long-standing behavior, unchanged).
                            Some(_) => (true, false),
                            // (b) no rebind: carry only INTRINSIC machinery when
                            // the imported trait's bound entity name matches the
                            // caller's. Genuine DATA fields are NOT merged here —
                            // the consumer re-declared its own entity and owns
                            // them; a missing DATA field surfaces as an error.
                            // The same-named entity may be one of its auxiliaries.
                            None => (
                                declared_entity_names.contains(imported_entity.name.as_str()),
                                true,
                            ),
                        };
                        let target = match linked_entity {
                            None if imported_entity.name != caller_entity_name => {
                                Some(imported_entity.name.clone())
                            }
                            other => other.clone(),
                        };
                        if carries_fields
                            && merged_aliases.insert((
                                alias.clone(),
                                name.clone(),
                                linked_entity.clone(),
                            ))
                        {
                            // A required DATA field (in the trait's
                            // `entity_contract.requires`) must be satisfied by
                            // the target, NOT auto-merged from the source — that
                            // would mask a genuinely-missing field. Skip those so
                            // ORB_T_REBIND_MISSING_FIELDS can fire. Intrinsic +
                            // provided fields still carry.
                            let resolved_trait_def: Option<Arc<TraitDefinition>> = ref_id
                                .as_deref()
                                .and_then(|rid| ctx.get_trait_by_ref_id(&alias, rid))
                                .or_else(|| ctx.get_trait(&alias, &name).ok())
                                .and_then(|tr| orbital_core_eval::link::linked(&tr));
                            let required_data = resolved_trait_def
                                .as_ref()
                                .and_then(|td| td.entity_contract.as_ref())
                                .map(|c| c.requires.iter().cloned().collect::<HashSet<String>>())
                                .unwrap_or_default();
                            // R-ENTITY-FIELD-UNION-ACROSS-SAME-NAMED-ENTITY: only
                            // the fields the composed trait (or its hoisted
                            // children) actually uses merge, on a rebind and on
                            // the no-rebind intrinsic path alike.
                            let mut referenced_fields = resolved_trait_def
                                .as_ref()
                                .map(|td| {
                                    collect_trait_referenced_entity_fields(
                                        td,
                                        &imported_entity,
                                        &alias,
                                        &ctx,
                                        &mut HashSet::new(),
                                    )
                                })
                                .unwrap_or_default();
                            // A call-site `fields { <old>: <new> }` rename
                            // rewrites every `@entity.<old>` read in the
                            // resolved trait to `@entity.<new>` before this
                            // trait's body is inlined (`apply_overrides_to_trait`
                            // / `rewrite_entity_field_paths`, `trait.rs`) — so
                            // `<old>` never survives into the final trait
                            // body. `collect_trait_referenced_entity_fields`
                            // above walked the PRE-rename body and still
                            // reports `<old>` as referenced; without this,
                            // `<old>` merges onto the target as a live field
                            // that nothing will ever read post-rename
                            // (`<new>` is expected to already exist on the
                            // rebind target — that's the point of renaming),
                            // tripping ORB_E_MERGED_FIELD_UNREFERENCED on a
                            // field the merge itself made dead.
                            let mut written_fields = resolved_trait_def
                                .as_ref()
                                .map(|td| {
                                    entity::collect_trait_written_entity_fields(
                                        td,
                                        &imported_entity,
                                        &alias,
                                        &ctx,
                                        &mut HashSet::new(),
                                    )
                                })
                                .unwrap_or_default();
                            if let Some(renames) = field_renames {
                                for old_name in renames.keys() {
                                    referenced_fields.remove(old_name.as_str());
                                    written_fields.remove(old_name.as_str());
                                }
                            }
                            if let Some(local) =
                                ctx.local_types_for_trait_orbital(&alias, &name, ref_id.as_deref())
                            {
                                local.entity(&mut imported_entity);
                            }
                            pending.push(PendingMerge {
                                target,
                                imported: imported_entity,
                                intrinsic_only,
                                required_data,
                                referenced_fields,
                                written_fields,
                            });
                        }
                    }
                }
            }
        }

        for pm in pending {
            match pm.target {
                // No explicit rebind: case (b) always lands on the caller's
                // own primary entity — there is no name to resolve.
                None => {
                    if let EntityRef::Inline(ref mut caller_entity) = orbital.entity {
                        merge_imported_entity_fields(
                            caller_entity,
                            &pm.imported,
                            pm.intrinsic_only,
                            &pm.required_data,
                            &pm.referenced_fields,
                        );
                    }
                    // The schema-wide pass carries it onto every other orbital's copy of the same entity.
                    deferred_merges.push(DeferredMerge {
                        target: caller_entity_name.clone(),
                        imported: pm.imported,
                        intrinsic_only: pm.intrinsic_only,
                        required_data: pm.required_data,
                        referenced_fields: pm.referenced_fields,
                        written_fields: pm.written_fields,
                    });
                }
                // Explicit rebind: try this orbital alone first (covers the
                // caller's own primary and any auxiliary ALREADY registered
                // — e.g. by an earlier no-rebind import in this same
                // orbital). If that fails, defer for the schema-wide retry
                // — a LATER no-rebind import in this orbital, or a sibling
                // orbital's entity, may still resolve it once every orbital
                // has inlined.
                Some(target) => {
                    merge_into_named_entity(
                        std::slice::from_mut(orbital),
                        &target,
                        &pm.imported,
                        pm.intrinsic_only,
                        &pm.required_data,
                        &pm.referenced_fields,
                    );
                    // Deferred even when it landed here: the schema-wide pass carries it onto every other
                    // orbital's copy of the same entity (G-CROSS-576).
                    deferred_merges.push(DeferredMerge {
                        target,
                        imported: pm.imported,
                        intrinsic_only: pm.intrinsic_only,
                        required_data: pm.required_data,
                        referenced_fields: pm.referenced_fields,
                        written_fields: pm.written_fields,
                    });
                }
            }
        }
    }

    // `(alias, type alias key) -> this orbital's own key` for a type alias a same-alias rebind retypes; the
    // traits pulled from that alias name the renamed alias once they are inlined (below `inline_traits`).
    let mut alias_type_renames: HashMap<String, orbital_core_base::collections::IndexMap<String, String>> =
        HashMap::new();
    // ----------------------------------------------------------------
    // Auxiliary entities (Gap #22): when a trait reference imports an
    // atom WITHOUT rebinding linkedEntity (no `-> Entity` at the call
    // site), the imported atom's entity stays the trait's bound entity.
    // The molecule's primary `entity` field can only carry one entity,
    // so surface the imported atom entity in `auxiliary_entities` so
    // validators / codegen / runtime can resolve `linkedEntity =
    // "SearchResult"` lookups, register persistence, and emit the
    // TypeScript type. Dedup by entity name across all no-rebind imports
    // — a molecule that imports two no-rebind traits sharing the same
    // entity gets a single registration.
    {
        let mut seen_aux_names: HashSet<String> = HashSet::new();
        // Never register an imported entity beside a same-named one the orbital already declares.
        for entity in orbital.entity_refs() {
            if let EntityRef::Inline(e) = entity {
                seen_aux_names.insert(e.name.clone());
            }
        }
        // An entity this orbital expects is its composer's: an imported same-named copy would shadow it.
        seen_aux_names.extend(expected_entity_names(orbital).into_iter().map(str::to_string));
        // The imported orbital's OWN auxiliary entities travel ONLY when
        // the composed trait — or one of its hoisted inline children —
        // still references that entity after THIS call site's rebind is
        // applied: as the trait's effective bound entity (the rebind target
        // when there is one, else its natural binding — the no-rebind case
        // below), as a fetch/persist target name anywhere in the trait or a
        // hoisted child's body (e.g. std-calendar-sync's pull-upsert into
        // CalendarEvent, still covered), or as a hoisted child's OWN
        // `linkedEntity` binding. Retired 2026-09-19: this used to travel
        // the WHOLE source aux list unconditionally, which is how an atom's
        // pre-rebind entity (std-wiki-page's `WikiPageRevision`,
        // `WikiHistory`'s OWN binding before std-wiki rebinds it to
        // `WikiRevision`) rode along as a phantom, unreferenced copy no
        // trait of the consumer ever touches.
        //
        // A traveled copy keeps its declared (non-`mergedFrom`) fields plus
        // every `mergedFrom` field ANY importing trait ref in THIS orbital
        // references on it — `trait_referenced_fields_of_entity_recursive`,
        // the SAME primitive `ORB_E_MERGED_FIELD_UNREFERENCED` checks the
        // final schema with. `seen_aux_names` gives the copy one shared
        // entry per name, so the referenced set is UNIONED across every
        // trait ref that travels it (pass 1) before it is filtered and
        // pushed once (pass 2) — never per trait ref, or the first one
        // processed would decide the copy's fate for every other importer.
        struct TravelCandidate {
            entity: EntityDefinition,
            referenced: HashSet<String>,
        }
        let mut travel_by_name: HashMap<String, TravelCandidate> = HashMap::new();
        let mut pulled_types: std::collections::BTreeMap<String, Vec<orbital_core_base::schema::PayloadField>> =
            Default::default();
        // Every rebind this orbital authors, per `uses` alias: `(alias, atom
        // entity) -> rebind target`. A traveled entity of that alias (a view
        // entity whose scene names the atom's domain entity) follows the
        // rebind a SIBLING ref of the same alias declared, as trait bodies do
        // through `alias_entity_renames` in `inline_traits`.
        let mut alias_rebinds: HashMap<String, orbital_core_base::collections::IndexMap<String, String>> =
            HashMap::new();
        let kept_entities = alias_kept_entities(&orbital.traits, &ctx);
        for trait_ref in &orbital.traits {
            let TraitReference::Reference {
                reference: Some(ref_str),
                ref_id,
                binding,
            } = trait_ref
            else {
                continue;
            };
            let Some(to) = &binding.linked_entity else {
                continue;
            };
            let Ok(ParsedReference::Trait { alias, name }) = parse_reference(ref_str) else {
                continue;
            };
            if let Some(natural) = ctx.get_bound_entity_for_trait_orbital(&alias, &name, ref_id.as_deref()) {
                if &natural.name != to && !kept_entities.contains(&(alias.clone(), natural.name.clone())) {
                    alias_rebinds
                        .entry(alias)
                        .or_default()
                        .entry(natural.name)
                        .or_insert_with(|| to.clone());
                }
            }
        }
        if let Some((alias, bound)) = &ctx.reference_entities {
            let rebinds = alias_rebinds.entry(alias.clone()).or_default();
            for (from, to) in bound {
                rebinds.entry(from.clone()).or_insert_with(|| to.clone());
            }
        }
        for (alias, subs) in &alias_rebinds {
            let renames = alias_type_renames.entry(alias.clone()).or_default();
            for (from, to) in subs {
                renames.entry(from.clone()).or_insert_with(|| to.clone());
            }
        }
        for trait_ref in &orbital.traits {
            if let TraitReference::Reference {
                reference: Some(ref ref_str),
                ref_id,
                binding,
            } = trait_ref
            {
                let TraitBinding { linked_entity, fields: field_renames, .. } = &**binding;
                if let Ok(ParsedReference::Trait { alias, name }) = parse_reference(ref_str) {
                    // The trait body reads the aliases its own file declares (a `json/parse x Name` shape).
                    let declaring_file = ctx.aliases.get(&alias).and_then(|entry| entry.source_path.clone());
                    let source_types = ctx.get_types_for_trait_orbital(&alias, &name, ref_id.as_deref());
                    let local_types = ctx.local_types_for_trait_orbital(&alias, &name, ref_id.as_deref());
                    let source_types = match &local_types {
                        Some(local) => local.types(&source_types),
                        None => source_types,
                    };
                    for (type_name, fields) in source_types {
                        if let Some(file) = &declaring_file {
                            loader.record_type_origin(&orbital.name, &type_name, file.clone());
                        }
                        if let Some(subs) = alias_rebinds.get(&alias) {
                            let mut retyped = fields.clone();
                            let used = orbital_core_base::schema::type_rename::rename_types_in_payload_fields(&mut retyped, subs);
                            if !used.is_empty() {
                                let own = format!("{type_name}__{}", used.join("__"));
                                if let Some(file) = &declaring_file {
                                    loader.record_type_origin(&orbital.name, &own, file.clone());
                                }
                                alias_type_renames
                                    .entry(alias.clone())
                                    .or_default()
                                    .insert(type_name.clone(), own.clone());
                                pulled_types.entry(own).or_insert(retyped);
                            }
                        }
                        pulled_types.entry(type_name).or_insert(fields);
                    }
                    let natural_bound_entity =
                        ctx.get_bound_entity_for_trait_orbital(&alias, &name, ref_id.as_deref());
                    let effective_bound_name: Option<String> = linked_entity
                        .clone()
                        .or_else(|| natural_bound_entity.as_ref().map(|e| e.name.clone()));
                    let resolved_trait_def: Option<Arc<TraitDefinition>> = ref_id
                        .as_deref()
                        .and_then(|rid| ctx.get_trait_by_ref_id(&alias, rid))
                        .or_else(|| ctx.get_trait(&alias, &name).ok())
                        .and_then(|tr| orbital_core_eval::link::linked(&tr));

                    let mut union_reference =
                        |mut entity: EntityDefinition, mut referenced: HashSet<String>| {
                            if let Some(local) = &local_types {
                                local.entity(&mut entity);
                            }
                            if let Some(renames) = field_renames {
                                for old_name in renames.keys() {
                                    referenced.remove(old_name.as_str());
                                }
                            }
                            travel_by_name
                                .entry(entity.name.clone())
                                .or_insert_with(|| TravelCandidate {
                                    entity,
                                    referenced: HashSet::new(),
                                })
                                .referenced
                                .extend(referenced);
                        };

                    if linked_entity.is_none() {
                        if let Some(mut imported_entity) = natural_bound_entity.clone() {
                            if let Some(subs) = alias_rebinds.get(&alias) {
                                rename_relation_targets_in_fields(&mut imported_entity.fields, subs, consumer_entity_ids);
                            }
                            let referenced = resolved_trait_def
                                .as_ref()
                                .map(|td| {
                                    trait_referenced_fields_of_entity_recursive(
                                        td,
                                        &imported_entity,
                                        true,
                                        &alias,
                                        &ctx,
                                        &mut HashSet::new(),
                                    )
                                    .1
                                })
                                .unwrap_or_default();
                            union_reference(imported_entity, referenced);
                        }
                    }
                    // The source orbital's PRIMARY entity is a candidate too: a board whose first
                    // `entity` is a persistent row type and whose trait is bound to a later runtime
                    // entity (std-llm-spend-board's `LlmBalanceSnapshot`, std-analytics-collector's
                    // `AnalyticsEvent`) names it only as a fetch/persist target. It travels under the
                    // same reference gate as an auxiliary, with its policies, store binding, `@index`
                    // paths and `@derived` fields (the whole definition), and the host's own
                    // same-named entity wins (`seen_aux_names`).
                    let source_primary =
                        ctx.get_entity_for_trait_orbital(&alias, &name, ref_id.as_deref());
                    let mut rebind_subs: orbital_core_base::collections::IndexMap<String, String> =
                        match (natural_bound_entity.as_ref(), linked_entity.as_deref()) {
                            (Some(natural), Some(to)) if natural.name != to => {
                                std::iter::once((natural.name.clone(), to.to_string())).collect()
                            }
                            _ => Default::default(),
                        };
                    for (from, to) in alias_rebinds.get(&alias).into_iter().flatten() {
                        rebind_subs.entry(from.clone()).or_insert_with(|| to.clone());
                    }
                    for mut aux_entity in ctx
                        .get_aux_entities_for_trait_orbital(&alias, &name, ref_id.as_deref())
                        .into_iter()
                        .chain(source_primary)
                    {
                        rename_relation_targets_in_fields(&mut aux_entity.fields, &rebind_subs, consumer_entity_ids);
                        // An explicit rebind names the entity this trait binds — the consumer's
                        // own or a sibling's, resolved by the rebind merge above. A same-named
                        // source copy must not travel: it would shadow that entity by name.
                        if linked_entity.as_deref() == Some(aux_entity.name.as_str()) {
                            continue;
                        }
                        // A sibling's rebind renames this entity in every trait body of the alias, so no body
                        // names it once inlined: a copy travelling beside its rebind target would only collide.
                        if alias_rebinds.get(&alias).is_some_and(|subs| subs.contains_key(&aux_entity.name)) {
                            continue;
                        }
                        let is_own_entity =
                            effective_bound_name.as_deref() == Some(aux_entity.name.as_str());
                        let travel_result = resolved_trait_def.as_ref().map(|td| {
                            trait_referenced_fields_of_entity_recursive(
                                td,
                                &aux_entity,
                                is_own_entity,
                                &alias,
                                &ctx,
                                &mut HashSet::new(),
                            )
                        });
                        let travels = travel_result.as_ref().is_some_and(|(refd, _)| *refd)
                            // Couldn't resolve the trait body to check —
                            // conservative: keep the pre-existing "always
                            // travels" safety property rather than risk
                            // stranding an effect this can't analyze.
                            || resolved_trait_def.is_none();
                        if travels {
                            let referenced = travel_result.map(|(_, f)| f).unwrap_or_default();
                            union_reference(aux_entity, referenced);
                        }
                    }
                }
            }
        }

        if !pulled_types.is_empty() {
            let own = orbital.types.get_or_insert_with(Default::default);
            for (type_name, fields) in pulled_types {
                own.entry(type_name).or_insert(fields);
            }
        }
        let mut travel_names: Vec<String> = travel_by_name.keys().cloned().collect();
        travel_names.sort_unstable();
        let mut aux_collected: Vec<EntityDefinition> = Vec::new();
        for name in travel_names {
            if !seen_aux_names.insert(name.clone()) {
                continue;
            }
            let candidate = travel_by_name
                .remove(&name)
                .expect("just collected its key");
            let mut entity = candidate.entity;
            entity.fields.retain(|f| {
                f.merged_from.is_none()
                    || f.name
                        .as_deref()
                        .is_some_and(|n| candidate.referenced.contains(n))
            });
            aux_collected.push(entity);
        }
        if !aux_collected.is_empty() {
            let existing = orbital.auxiliary_entities.take().unwrap_or_default();
            let mut combined = existing;
            for entity in aux_collected {
                combined.push(EntityRef::Inline(entity));
            }
            orbital.auxiliary_entities = Some(combined);
        }
    }

    // ----------------------------------------------------------------
    // Imported expectations travel with the trait, exactly like the
    // auxiliary entities above.
    //
    // `uses` inlines individual TRAITS, never orbitals — so an organism's
    // `expects entity [identity] { … }` is invisible to the app composing it. Left
    // un-propagated the contract is only ever checked when the organism is
    // validated STANDALONE, where its own roster satisfies it trivially, and a
    // composing app whose roster lacks a field the organism reads off `@user`
    // validates clean. Merging the declarations onto the CONSUMING orbital is
    // what makes `validate_expectation_links` check the host's roster.
    //
    // Merge, never append: the parser rejects duplicate expectations (two
    // `expects entity [identity]`, or two `expects entity X`), so shapes are unioned
    // per target. A field required by ANY contributor stays required — the
    // strictest wins, since every contributor's need must be met.
    {
        let mut imported: Vec<ExpectDeclaration> = Vec::new();
        // The entities this orbital holds once the auxiliary ones travelled with their traits (above).
        let held: HashSet<String> = orbital.entity_refs()
            .filter_map(|e| match e {
                EntityRef::Inline(def) => Some(def.name.clone()),
                _ => None,
            })
            .collect();
        let deferred = deferred_entity_names(orbital);
        for trait_ref in &orbital.traits {
            if let TraitReference::Reference {
                reference: Some(ref ref_str),
                ref_id,
                binding,
            } = trait_ref
            {
                let TraitBinding { name: local_name, linked_entity, events, fields, .. } = &**binding;
                if let Ok(ParsedReference::Trait { alias, name }) = parse_reference(ref_str) {
                    let Some(source) = ctx.get_trait_orbital(&alias, &name, ref_id.as_deref()) else { continue };
                    let events_plain = events.as_ref().map(context::plain_text_map);
                    let fields_plain = fields.as_ref().map(context::plain_text_map);
                    let renames = ObligationRenames {
                        source,
                        trait_name: &name,
                        local_name: local_name.as_deref().unwrap_or(&name),
                        entity_to: linked_entity.as_deref(),
                        events: events_plain.as_ref(),
                        fields: fields_plain.as_ref(),
                        held: &held,
                        deferred: &deferred,
                        bound: ctx.reference_entities.as_ref().filter(|(from, _)| *from == alias).map(|(_, bound)| bound),
                        entity_ids: consumer_entity_ids,
                    };
                    // An entity expectation other traits of the source read is not owed by a reference that does not.
                    let facts = |tr: &TraitReference| ctx.use_facts(&alias, tr);
                    let kept = only_closure(source, std::slice::from_ref(&name), &|tr| facts(tr).map(|(_, f)| f.links.siblings.clone()).unwrap_or_default());
                    let elsewhere: HashSet<&str> = source
                        .expects
                        .iter()
                        .flatten()
                        .filter_map(|e| match e {
                            ExpectDeclaration::Entity { name, .. } => Some(name.as_str()),
                            _ => None,
                        })
                        .filter(|entity| {
                            let candidates = HashSet::from([entity.to_string()]);
                            let readers: Vec<&str> = source
                                .traits
                                .iter()
                                .filter_map(|tr| {
                                    let (td, f) = facts(tr)?;
                                    if reads_any(&td, &f.entity_slots, &candidates).is_empty() { None } else { tr.trait_name() }
                                })
                                .collect();
                            !readers.is_empty() && !readers.iter().any(|r| kept.contains(*r))
                        })
                        .collect();
                    imported.extend(
                        ctx.get_expects_for_trait_orbital(&alias, &name, ref_id.as_deref())
                            .into_iter()
                            .filter(|decl| !matches!(decl, ExpectDeclaration::Entity { name, .. } if elsewhere.contains(name.as_str())))
                            .filter_map(|decl| carry_obligation(decl, &renames)),
                    );
                }
            }
        }
        if !imported.is_empty() {
            let mut merged = orbital.expects.take().unwrap_or_default();
            for decl in imported {
                merge_expectation(&mut merged, decl);
            }
            orbital.expects = Some(merged);
        }
    }

    // ----------------------------------------------------------------
    // A `uses` of a spec file (an orbital of only strict `expects`) binds its obligations to THIS
    // orbital: the import is the explicit link, so nothing else names the spec.
    {
        let mut obligations: Vec<ExpectDeclaration> = Vec::new();
        for use_decl in orbital.uses.iter().flatten() {
            if let Some(entry) = ctx.aliases.get(use_decl.alias.as_str()) {
                for (index, spec) in entry.orbitals.iter().enumerate().filter(|(_, o)| o.is_spec()) {
                    obligations.extend(spec.expects.iter().flatten().cloned());
                    if let (true, Some(file), Some(import)) =
                        (ctx.collect_references, entry.source_path.clone(), entry.import_key.clone())
                    {
                        ctx.reference_pairs.borrow_mut().push(ReferencePair {
                            kind: ReferenceKind::Spec,
                            alias: use_decl.alias.to_string(),
                            name: spec.name.clone(),
                            path: match orbital_index {
                                Some(i) => format!("orbitals[{i}]"),
                                None => format!("orbitals[name={}]", orbital.name),
                            },
                            call_site: ReferenceCallSite::Uses(use_decl.clone()),
                            declaration: ReferenceDeclaration::Orbital(OrbitalDeclaration::new(
                                std::rc::Rc::clone(&entry.orbitals),
                                index,
                                file,
                                import,
                            )),
                        });
                    }
                }
            }
        }
        if !obligations.is_empty() {
            let deferred = deferred_entity_names(orbital);
            let mut merged = orbital.expects.take().unwrap_or_default();
            for mut decl in obligations {
                if let ExpectDeclaration::Entity { name, strict, .. }
                | ExpectDeclaration::Identity { name: Some(name), strict, .. } = &mut decl
                {
                    *strict &= !deferred.contains(name.as_str());
                }
                merge_expectation(&mut merged, decl);
            }
            orbital.expects = Some(merged);
        }
    }

    // ----------------------------------------------------------------
    // Type-parameter struct-alias resolution (Gap A/C follow-up,
    // `docs/Almadar_LOLO.md`): a `::` struct-alias arg or a declared param
    // default resolves LEXICALLY — against the `types` map of the orbital
    // whose FILE the clause was AUTHORED in, never the consumer's. For a
    // trait imported wholesale via `uses`, that authoring scope is the
    // SOURCE behavior's orbital, not this one. The per-orbital sentinel
    // pass (`rewrite::resolve_orbital_type_param_sentinels`, run once this
    // orbital is fully inlined) only ever consults the CURRENT orbital's
    // `types` map — so the specific alias shapes an imported trait's
    // call-site `::` args or its own declared param defaults reference are
    // merged onto THIS orbital's `types` here, before that pass runs.
    // A name already present locally with a DIFFERENT shape is a blocking
    // conflict — ambiguity is never resolved silently; an identical shape
    // merges fine (harmless re-declaration).
    //
    // TRANSITIVE imports (std-inventory shape: A imports B's trait, which is
    // itself B's `::`-bound reference onto C's atom) need one more step.
    // `ctx.get_trait` returns B's OWN already-spliced clone of the trait,
    // whose `type_args` STILL carries B's `::` binding — `inline_traits`
    // (below, later) hasn't run for THIS orbital's references yet, and the
    // per-orbital sentinel pass never runs on an imported orbital, only on
    // the top-level one — so it survives unconsumed. But when THIS orbital's
    // own reference to B's trait supplies no `::` of its own, `inline_traits`
    // unconditionally OVERWRITES `type_args` with this reference's (here:
    // none), discarding B's binding and stranding the sentinel. So: for any
    // param this reference did NOT itself supply an arg for, the source's
    // still-unconsumed arg is carried FORWARD onto this reference's own
    // `type_args` — exactly as if this orbital had authored the same `::`
    // clause itself (the value string is copied verbatim, never
    // reinterpreted) — so the later splice sees something to preserve
    // instead of a clobbering `None`.
    {
        let mut merged_types: BTreeMap<String, Vec<PayloadField>> =
            orbital.types.clone().unwrap_or_default();
        let orbital_path = format!("orbitals[name={}]", orbital.name);
        for trait_ref in orbital.traits.iter_mut() {
            if let TraitReference::Reference {
                reference: Some(ref ref_str),
                ref_id,
                binding,
            } = trait_ref
            {
                let TraitBinding { type_args, .. } = &mut **binding;
                if let Ok(ParsedReference::Trait { alias, name }) = parse_reference(ref_str) {
                    let source_types =
                        ctx.get_types_for_trait_orbital(&alias, &name, ref_id.as_deref());
                    let source_trait = ref_id
                        .as_deref()
                        .and_then(|rid| ctx.get_trait_by_ref_id(&alias, rid))
                        .or_else(|| ctx.get_trait(&alias, &name).ok());
                    let source_def = source_trait.as_ref().and_then(orbital_core_eval::link::linked);

                    // Inherit forward: fill only the params THIS reference
                    // left unset, from the source's own still-unconsumed
                    // `type_args`.
                    let mut effective_args: orbital_core_base::collections::IndexMap<String, String> =
                        type_args.as_ref().map(context::plain_text_map).unwrap_or_default();
                    let call_site_values: HashSet<String> = effective_args.values().cloned().collect();
                    let source_scope = ctx.local_types_for_trait_orbital(&alias, &name, ref_id.as_deref());
                    if let Some(source_def) = &source_def {
                        if let Some(inherited) = &source_def.type_args {
                            for (k, v) in inherited {
                                effective_args.entry(k.clone()).or_insert_with(|| match &source_scope {
                                    Some(local) => local.rename_text(v),
                                    None => v.clone(),
                                });
                            }
                        }
                    }
                    if !effective_args.is_empty() {
                        *type_args = Some(context::non_empty_text_map(&effective_args)?);
                    }

                    if source_types.is_empty() {
                        continue;
                    }
                    // Candidate names: every effective `::` arg VALUE
                    // (call-site + inherited), plus the source trait's OWN
                    // declared param DEFAULT values — either may name a
                    // struct alias (a primitive/entity name simply isn't
                    // found in `source_types` and is skipped below).
                    let mut candidates: HashSet<String> =
                        effective_args.values().cloned().collect();
                    if let Some(source_def) = &source_def {
                        if let Some(params) = &source_def.type_params {
                            candidates.extend(params.iter().filter_map(|p| p.default.as_ref()).map(|d| match &source_scope {
                                Some(local) => local.rename_text(d.as_str()),
                                None => d.to_string(),
                            }));
                        }
                    }
                    let qualified_source = source_scope.as_ref().map(|local| local.types(&source_types));
                    for candidate in candidates {
                        if let Some(shape) = qualified_source.as_ref().and_then(|q| q.get(&candidate)) {
                            merged_types.entry(candidate).or_insert_with(|| shape.clone());
                            continue;
                        }
                        if merged_types.contains_key(&candidate) {
                            continue;
                        }
                        if call_site_values.contains(&candidate) && source_types.contains_key(&candidate) {
                            return Err(InlineError::TypeImportRefused {
                                owner: ctx.get_entry(&alias).map(|e| e.behavior_name.clone()).unwrap_or_else(|_| alias.clone()),
                                name: candidate,
                                path: orbital_path,
                            });
                        }
                        let Some(shape) = source_types.get(&candidate) else {
                            continue;
                        };
                        match merged_types.get(&candidate) {
                            Some(existing) if existing != shape => {
                                return Err(InlineError::ConflictingTypeAlias {
                                    name: candidate,
                                    path: orbital_path,
                                });
                            }
                            _ => {
                                merged_types.insert(candidate, shape.clone());
                            }
                        }
                    }
                }
            }
        }
        if !merged_types.is_empty() {
            orbital.types = Some(merged_types);
        }
    }

    // Inline entity
    orbital.entity = inline_entity(&orbital.entity, &ctx)?;

    // Inline traits
    // Source-tag every InlineError raised below with the orbital's
    // location in the composed schema so `orbital-cli` can populate the
    // ValidationJsonError's `path` field. Downstream rabit's
    // `dispatch-updates` walker reads this path to route UPDATE_SPEC to
    // the right subagent.
    let orbital_path_prefix = format!("orbitals[name={}]", orbital.name);
    // Consumer-scope entity name → dual-carry id map, so a `linkedEntity` rebind
    // rewrites the cloned trait's id sibling to the consumer's entity node (the
    // primary + any auxiliary entities declared on this orbital, all id-stamped
    // by L1 before the compiler runs). Widened with `consumer_entity_ids` (every
    // SIBLING orbital's own primary+aux roster too, spanning the whole composed
    // `.orb` file) — a trait's SECONDARY (non-`linked_entity`) positional
    // reference can name an entity that lives in a DIFFERENT orbital of the
    // same multi-orbital file (std-wiki: `RevisionOrbital`'s primary
    // `WikiRevision`, not `DocumentOrbital`'s own aux — `WikiRevisionCapture`'s
    // positional `persist create` target needs it to resolve via
    // `consumer_known_entity_rebind_subs`). This orbital's OWN names win on
    // collision — the more specific, authoritative view for entities actually
    // declared here.
    let mut entity_ids = consumer_entity_ids.clone();
    entity_ids.extend(collect_orbital_entity_ids(orbital));
    let mut trait_home_grants: Vec<orbital_core_base::os_grants::OsGrants> = Vec::new();
    for tr in &orbital.traits {
        let source = match tr {
            TraitReference::Reference { reference: Some(r), ref_id, .. } => match parse_reference(r) {
                Ok(ParsedReference::Trait { alias, name }) => Some((alias, name, ref_id.clone())),
                _ => None,
            },
            TraitReference::Inline(_) | TraitReference::Bound { .. } => orbital_core_eval::link::linked(tr).and_then(|td| {
                td.source_behavior
                    .as_ref()
                    .map(|sb| (sb.alias.to_string(), sb.original_name.to_string(), None))
            }),
            TraitReference::Reference { .. } => None,
        };
        if let Some((alias, name, ref_id)) = source {
            if let Some(home) = ctx.get_trait_orbital(&alias, &name, ref_id.as_deref()) {
                let (owner, grants) = (home.name.clone(), home.os_grants.clone());
                trait_home_grants.extend(grants);
                ctx.reference_orbital(&alias, &owner);
            }
        }
    }
    for grants in &trait_home_grants {
        orbital::take_os_grants(orbital, Some(grants));
    }
    if let EntityRef::Reference(r) = &orbital.entity {
        if let Ok(ParsedReference::Entity { alias }) = parse_reference(r) {
            let first = ctx.get_entry(&alias).ok().and_then(|e| e.orbitals.first().map(|o| o.name.clone()));
            if let Some(first) = first {
                ctx.reference_orbital(&alias, &first);
            }
        }
    }
    let (
        inlined_traits,
        // V4: the returned name→name map was consumed only by the deleted
        // `rewrite_page_trait_refs`; page refs now resolve by `ref_id`. The
        // trait-declaration renames still happen INSIDE `inline_traits`.
        _trait_rename_map,
        pulled_aux_entities,
        pulled_sibling_names,
        receiver_mounts,
    ) = inline_traits(
        &orbital.traits,
        &ctx,
        &orbital_path_prefix,
        &entity_ids,
        recorder,
        ConfigScopes { orbital_config: orbital.config.as_ref(), schema_config, alias_schema_configs: &alias_schema_configs },
    )?;
    orbital.traits = inlined_traits;
    if !alias_type_renames.is_empty() {
        for entry in orbital.traits.iter_mut() {
            match entry {
                TraitReference::Inline(_) | TraitReference::Bound { .. } => edit_linked(entry, |td| {
                    let Some(renames) = td
                        .source_behavior
                        .as_ref()
                        .and_then(|source| alias_type_renames.get(source.alias.as_str()))
                    else {
                        return;
                    };
                    orbital_core_base::schema::type_rename::rename_types_in_trait(Arc::make_mut(td), renames);
                })?,
                TraitReference::Reference { .. } => {}
            }
        }
    }
    references.pairs.append(ctx.reference_pairs.get_mut());
    drain_knob_reads(&ctx, &orbital.name, references);
    if let Some(sink) = pulled_names_sink {
        *sink = pulled_sibling_names;
    }

    // Register auxiliary entities surfaced by no-rebind SIBLING-PULLS. A
    // self-contained widget trait pulled transitively via `@trait.<Sibling>`
    // (e.g. a step-flow embedded in an app atom) keeps its own runtime view
    // entity (`ProgressVerticalView`); that entity is auxiliary in the source
    // behavior and must be carried here or the trait's `(fetch X)` /
    // `linkedEntity` dangle (ORB_EFF_FETCH_INVALID_ENTITY / ORB_E_INVALID_RELATION).
    // The pre-`inline_traits` aux pass only saw direct trait refs, so it missed
    // these. Dedup against the primary + already-registered auxiliaries.
    if !pulled_aux_entities.is_empty() {
        let mut known: HashSet<String> = HashSet::new();
        if let EntityRef::Inline(e) = &orbital.entity {
            known.insert(e.name.clone());
        }
        known.extend(expected_entity_names(orbital).into_iter().map(str::to_string));
        let mut combined = orbital.auxiliary_entities.take().unwrap_or_default();
        for a in &combined {
            if let EntityRef::Inline(e) = a {
                known.insert(e.name.clone());
            }
        }
        for e in pulled_aux_entities {
            if known.insert(e.name.clone()) {
                combined.push(EntityRef::Inline(e));
            }
        }
        if !combined.is_empty() {
            orbital.auxiliary_entities = Some(combined);
        }
    }
    drop_ids_of_expected_entities(orbital)?;

    // Inline pages. V4 intrinsic stamping: a `pages[].traits[]` ref that still
    // carries a trait's ORIGINAL name after an `inline_traits` rename is
    // resolved by its stable `ref_id` — the OIR page binding (resolve.rs) takes
    // the trait's current name by id, and the page validator accepts an id that
    // resolves in `trait_ids` — so no page-ref token rewrite is needed. The
    // former `rewrite_page_trait_refs` is deleted.
    orbital.pages = inline_pages(&orbital.pages, &ctx)?;
    if is_top_level {
        page::resolve_page_addresses(&mut orbital.pages, orbital.config.as_ref(), schema_config);
    }
    mount_pulled_receivers(orbital, &receiver_mounts);

    // Inline services
    orbital.services = inline_services(&orbital.services, &ctx)?;

    // Lambda-scope splice for render-only trait references (host-context prop
    // evaluation). Runs AFTER trait inlining + sibling auto-pull so every
    // wrapper is a fully substituted `TraitReference::Inline`, and only on the
    // top-level target (imports defer `@config.X` substitution, so their
    // templates are not final yet — the consumer's own top-level pass splices
    // them after its overrides apply).
    if is_top_level {
        spliced_wrapper_ids.extend(splice_lambda_trait_refs(orbital, &orbital_path_prefix)?);
    }

    // Inline theme if it's a reference. Only `Alias.theme` import-form
    // references are resolved here; bare built-in/inline theme names stay
    // as `Reference`s (they resolve at render via `@currentTheme`).
    if let Some(ThemeRef::Reference(ref_str)) = &orbital.theme {
        if let Ok(ParsedReference::Theme { alias }) = parse_reference(ref_str) {
            orbital.theme = Some(ctx.get_theme(&alias)?);
        }
    }

    Ok(())
}

/// A pulled event receiver joins every inline page that mounts the owner trait
/// it serves (by name or by the owner's id), so its handler is bound wherever
/// the emitter is.
fn mount_pulled_receivers(orbital: &mut Orbital, receiver_mounts: &[(String, String)]) {
    if receiver_mounts.is_empty() {
        return;
    }
    let ids: orbital_core_base::collections::IndexMap<String, String> = orbital
        .traits
        .iter()
        .filter_map(|t| orbital_core_eval::link::linked(t).and_then(|def| def.id.clone().map(|id| (def.name.clone(), id))))
        .collect();
    for page in orbital.pages.iter_mut().flatten() {
        let orbital_core_base::schema::types::PageRef::Inline(page) = page else {
            continue;
        };
        let Some(mounted) = page.traits.as_mut() else {
            continue;
        };
        for (owner, receiver) in receiver_mounts {
            let owner_id = ids.get(owner);
            let mounts_owner = mounted.iter().any(|t| {
                t.trait_name() == Some(owner.as_str())
                    || owner_id.is_some_and(|id| t.trait_ref_id() == Some(id.as_str()))
            });
            let receiver_id = ids.get(receiver);
            let mounts_receiver = mounted.iter().any(|t| {
                t.trait_name() == Some(receiver.as_str())
                    || receiver_id.is_some_and(|id| t.trait_ref_id() == Some(id.as_str()))
            });
            if mounts_owner && !mounts_receiver {
                mounted.push(TraitReference::Reference {
                    reference: Some(receiver.clone()),
                    ref_id: receiver_id.cloned(),
                    binding: Box::new(TraitBinding::default()),
                });
            }
        }
    }
}

/// Build the consumer-scope entity name → dual-carry id map for an orbital: its
/// primary inline entity plus every inline auxiliary entity. Used to keep a
/// rebound `linkedEntity` name's id sibling pointing at the consumer's own
/// entity node instead of the source file's.
fn collect_orbital_entity_ids(orbital: &Orbital) -> orbital_core_base::collections::IndexMap<String, String> {
    let mut ids = orbital_core_base::collections::IndexMap::default();
    for entity in orbital.entity_refs() {
        if let EntityRef::Inline(e) = entity {
            if let Some(id) = &e.id {
                ids.insert(e.name.clone(), id.clone());
            }
        }
    }
    ids
}

// ============================================================================
// Orbital-reference `events {}` id reconciliation (G5)
// ============================================================================
//
// `resolve_orbital_reference` (`inline/orbital.rs`) renames every event KEY
// an `events { OLD: NEW }` override touches, but it operates on one
// `Orbital`, not the whole `OrbitalSchema` — it has no `schema.ledger` to
// update. A renamed declaration's id is therefore left naming its PRE-rename
// key in the ledger (copied in wholesale from the upstream behavior file at
// load time), and the next dual-carry read trips `ORB_ID_NAME_MISMATCH`.

/// One event declaration whose key disagrees with its ledger row's `curName`:
/// a rename (`events { FROM: TO }` at trait or orbital scope) changed the key
/// and left the id. `owner` is the `(orbital, trait name)` instance that
/// declares it.
struct EventIdRenameSite {
    owner: (String, String),
    old_id: String,
    new_key: String,
    parent: Option<String>,
}

fn instance_discriminator(owner: &(String, String)) -> String {
    format!("{}::{}", owner.0, owner.1)
}

/// Declared event ids of one inline trait with their current keys: the
/// state-machine event list plus emits no event entry covers.
fn declared_event_keys(td: &TraitDefinition) -> Vec<(&str, &str)> {
    let mut out: Vec<(&str, &str)> = Vec::new();
    for e in td.emits.iter().flatten() {
        if let Some(id) = e.event_id.as_deref() {
            out.push((id, e.event.as_str()));
        }
    }
    for ev in td.state_machine.events.iter().flatten() {
        if let Some(id) = ev.id.as_deref() {
            out.retain(|(i, _)| *i != id);
            out.push((id, ev.key.as_str()));
        }
    }
    out
}

/// One id = one name. A rename (trait-scope `events { FROM: TO }` on a
/// composed trait, or an orbital reference's) changes an event's key but keeps
/// its id, so an atom composed under several renames leaves one id whose
/// ledger `curName` fits at most one instance (`ORB_ID_NAME_MISMATCH`).
///
/// Every declaration whose key disagrees with the ledger is a rename site. An
/// id whose only declarer is the renamed instance owns its ledger row, which is
/// renamed in place. An id any other instance still declares is re-derived for
/// the renamed instance: `derive_id(old id, "<orbital>::<trait>")` (the
/// per-instance derivation of `event_id_hygiene`), every position inside that
/// instance swaps together, other traits' listens on the old id follow by the
/// renamed key, and the derived id gets its own ledger row. The old row stays
/// while any declaration or reference still holds it.
fn reconcile_event_id_renames(schema: &mut OrbitalSchema) -> Result<(), InlineError> {
    let Some(ledger) = schema.ledger.as_ref() else {
        return Ok(());
    };

    let mut sites: Vec<EventIdRenameSite> = Vec::new();
    let mut declarers: HashMap<String, HashSet<(String, String)>> = HashMap::new();
    for orbital in &schema.orbitals {
        event_id_hygiene::for_each_linked_trait(orbital, &mut |td| {
            let owner = (orbital.name.clone(), td.name.clone());
            for (id, key) in declared_event_keys(td) {
                declarers
                    .entry(id.to_string())
                    .or_default()
                    .insert(owner.clone());
                let Some(entry) = ledger.entries.get(id) else {
                    continue;
                };
                if entry.cur_name == key
                    || sites.iter().any(|s| s.owner == owner && s.old_id == id)
                {
                    continue;
                }
                sites.push(EventIdRenameSite {
                    owner: owner.clone(),
                    old_id: id.to_string(),
                    new_key: key.to_string(),
                    parent: td.id.clone(),
                });
            }
        });
    }
    if sites.is_empty() {
        return Ok(());
    }

    let mut in_place: Vec<(String, String)> = Vec::new();
    let mut derived: Vec<(EventIdRenameSite, String)> = Vec::new();
    for site in sites {
        if declarers.get(&site.old_id).map_or(1, HashSet::len) <= 1 {
            in_place.push((site.old_id, site.new_key));
        } else {
            let new_id = orbital_core_base::identity::derive_id(
                &site.old_id,
                &instance_discriminator(&site.owner),
            );
            derived.push((site, new_id));
        }
    }

    for orbital in schema.orbitals.iter_mut() {
        let orbital_name = orbital.name.clone();
        event_id_hygiene::for_each_trait_ref_mut(orbital, &mut |tr| match tr {
            TraitReference::Inline(_) | TraitReference::Bound { .. } => edit_linked(tr, |td| {
                let owner = (orbital_name.clone(), td.name.clone());
                let subs: HashMap<&str, &str> = derived
                    .iter()
                    .filter(|(site, _)| site.owner == owner)
                    .map(|(site, new_id)| (site.old_id.as_str(), new_id.as_str()))
                    .collect();
                if !subs.is_empty() {
                    swap_event_ids(Arc::make_mut(td), &|id| subs.get(id).map(|to| (*to).to_string()));
                }
            })
            .map_err(InlineError::from),
            TraitReference::Reference { .. } => Ok(()),
        })?;
    }

    for orbital in schema.orbitals.iter_mut() {
        let orbital_name = orbital.name.clone();
        event_id_hygiene::for_each_trait_ref_mut(orbital, &mut |tr| match tr {
            TraitReference::Inline(_) | TraitReference::Bound { .. } => edit_linked(tr, |td| {
            let owner = (orbital_name.clone(), td.name.clone());
            if !td.listens.iter().flatten().any(|l| {
                [(&l.event_id, Some(l.event.as_str())), (&l.triggers_id, l.triggers.as_deref())].into_iter().any(|(slot, name)| {
                    let (Some(id), Some(name)) = (slot.as_ref(), name) else {
                        return false;
                    };
                    derived.iter().any(|(site, _)| site.owner != owner && site.old_id == id.as_str() && site.new_key == name)
                })
            }) {
                return;
            }
            if let Some(listens) = Arc::make_mut(td).listens.as_mut() {
                listens.edit(|listens| {
                    for l in listens.iter_mut() {
                        for (slot, name) in [
                            (&mut l.event_id, Some(l.event.as_str())),
                            (&mut l.triggers_id, l.triggers.as_deref()),
                        ] {
                            let (Some(id), Some(name)) = (slot.as_ref(), name) else {
                                continue;
                            };
                            let mut hits = derived.iter().filter(|(site, _)| {
                                site.owner != owner && site.old_id == *id && site.new_key == name
                            });
                            if let (Some((_, new_id)), None) = (hits.next(), hits.next()) {
                                if let Ok(new_id) = orbital_core_base::schema::NonEmptyText::new(new_id.clone()) {
                                    *slot = Some(new_id);
                                }
                            }
                        }
                    }
                });
            }
            })
            .map_err(InlineError::from),
            TraitReference::Reference { .. } => Ok(()),
        })?;
    }

    let kept = {
        let mut ids = collect_declared_ids(schema);
        for orbital in &schema.orbitals {
            event_id_hygiene::for_each_linked_trait(orbital, &mut |td| {
                ids.extend(declared_event_keys(td).into_iter().map(|(id, _)| id.to_string()));
            });
        }
        ids.extend(collect_referenced_ids(schema));
        ids
    };

    let ledger = schema.ledger.as_mut().expect("checked Some above");
    let at = RENAME_UNSTAMPED;
    for (old_id, new_key) in in_place {
        ledger.rename(&old_id, &new_key, at);
    }
    let retired: HashSet<String> = derived
        .iter()
        .map(|(site, _)| site.old_id.clone())
        .filter(|id| !kept.contains(id))
        .collect();
    for (site, new_id) in derived {
        let Some(src) = ledger.entries.get(&site.old_id) else {
            continue;
        };
        let mut renames = src.renames.clone();
        renames.push(orbital_core_base::identity::RenameRecord {
            from: src.cur_name.clone(),
            to: site.new_key.clone(),
            at: at.to_string(),
        });
        let row = orbital_core_base::identity::LedgerEntry {
            id: new_id.clone(),
            kind: src.kind,
            baked_name: src.baked_name.clone(),
            cur_name: site.new_key,
            renames,
            owner: src.owner,
            parent: site.parent,
        };
        ledger.entries.insert(new_id, row);
    }
    for id in retired {
        ledger.entries.remove(&id);
    }
    Ok(())
}

// ============================================================================
// Cross-file identity-ledger merge (Rabit V4)
// ============================================================================
//
// Inlining clones trait/entity nodes from imported source `.orb` schemas into
// the consumer. Those clones carry dual-carry ids minted in the SOURCE file,
// with ledger rows that live in the source schema's ledger — not the consumer's.
// Where a clone REFERENCES such a foreign id (e.g. a non-rebound `linkedEntity`
// still pointing at the source entity), the consumer's arena ∪ ledger doesn't
// know it and `ORB_ID_UNKNOWN_REF` fires. Preserve identity across the file
// seam by copying the referenced source ledger rows into the consumer ledger.
//
// Only ids that are actually referenced-but-unresolved are merged: an id that is
// a declared consumer node needs no ledger row, and merging an unreferenced
// source row would create an `ORB_ID_LEDGER_ORPHAN`. This keeps the merge
// orphan-free by construction (every merged row is carried by a live reference).

/// Copy referenced-but-unknown source ledger rows into the consumer schema's
/// ledger, preserving cross-file ids. `source_union` is the union of every
/// loaded import's ledger (`id → row`).
fn merge_source_ledgers(
    schema: &mut OrbitalSchema,
    source_union: &HashMap<String, orbital_core_base::identity::LedgerEntry>,
) {
    if source_union.is_empty() {
        return;
    }
    let declared = collect_declared_ids(schema);
    let referenced = collect_referenced_ids(schema);
    let have: HashSet<String> = schema
        .ledger
        .as_ref()
        .map(|l| l.entries.keys().cloned().collect())
        .unwrap_or_default();

    // An event's row is carried by its live parent trait, so a copied event row takes the
    // consumer trait that declares the id; the source atom's trait id no longer exists here.
    let mut event_declarers: HashMap<String, String> = HashMap::new();
    for orbital in &schema.orbitals {
        event_id_hygiene::for_each_linked_trait(orbital, &mut |td| {
            let Some(trait_id) = td.id.as_ref() else {
                return;
            };
            for (id, _) in declared_event_keys(td) {
                event_declarers.entry(id.to_string()).or_insert_with(|| trait_id.clone());
            }
        });
    }

    let mut to_add: Vec<orbital_core_base::identity::LedgerEntry> = Vec::new();
    for id in &referenced {
        if declared.contains(id) || have.contains(id) {
            continue;
        }
        if let Some(row) = source_union.get(id) {
            let mut row = row.clone();
            if row.kind == orbital_core_base::identity::IdKind::Event {
                if let Some(parent) = event_declarers.get(id) {
                    row.parent = Some(parent.clone());
                }
            }
            to_add.push(row);
        }
    }
    if to_add.is_empty() {
        return;
    }
    let ledger = schema
        .ledger
        .get_or_insert_with(|| orbital_core_base::identity::IdentityLedger {
            schema_version: 1,
            entries: std::collections::BTreeMap::new(),
        });
    for row in to_add {
        ledger.entries.entry(row.id.clone()).or_insert(row);
    }
}

/// Ids carried BY a declaration node (orbital/entity/trait/event/page/field) —
/// these are arena-known without a ledger row. Mirrors the declaration sites
/// that the std `id-refs` lint treats as arena nodes.
fn collect_declared_ids(schema: &OrbitalSchema) -> HashSet<String> {
    fn decl_entity(e: Option<&orbital_core_base::schema::EntityDefinition>, out: &mut HashSet<String>) {
        if let Some(id) = e.and_then(|e| e.id.as_ref()) {
            out.insert(id.clone());
        }
    }
    fn decl_trait(tr: &TraitReference, out: &mut HashSet<String>) {
        if let Some(td) = orbital_core_eval::link::linked(tr) {
            if let Some(id) = &td.id {
                out.insert(id.clone());
            }
            for emit in td.emits.iter().flatten() {
                if let Some(id) = &emit.event_id {
                    out.insert(id.clone());
                }
            }
            for de in td.data_entities.iter().flatten() {
                if let Some(id) = &de.id {
                    out.insert(id.clone());
                }
            }
        }
    }
    let mut out = HashSet::new();
    for orbital in &schema.orbitals {
        if let Some(id) = &orbital.id {
            out.insert(id.clone());
        }
        for entity in orbital.entity_refs() {
            decl_entity(entity.as_inline(), &mut out);
        }
        for tr in &orbital.traits {
            decl_trait(tr, &mut out);
        }
        for page in orbital.pages.iter().flatten() {
            if let orbital_core_base::schema::PageRef::Inline(p) = page {
                if let Some(id) = &p.id {
                    out.insert(id.clone());
                }
                for tr in p.traits.iter().flatten() {
                    decl_trait(tr, &mut out);
                }
            }
        }
    }
    out
}

/// Ids that appear in a REFERENCE (edge) position — the id siblings a validator
/// resolves against the arena ∪ ledger. Mirrors the reference walk in
/// the std `id-refs` lint; kept in step with it.
fn collect_referenced_ids(schema: &OrbitalSchema) -> HashSet<String> {
    use orbital_core_base::schema::{EntityRef, ListenSource, PageRef, TraitReference};
    let mut out = HashSet::new();
    fn add<T: AsRef<str>>(id: &Option<T>, out: &mut HashSet<String>) {
        if let Some(id) = id {
            out.insert(id.as_ref().to_string());
        }
    }

    fn field_relations(field: &orbital_core_base::schema::FieldDefinition, out: &mut HashSet<String>) {
        if let Some(rel) = &field.relation {
            if let Some(id) = &rel.entity_id {
                out.insert(id.clone());
            }
        }
        if let Some(items) = &field.items {
            field_relations(items, out);
        }
        for (_, p) in field.properties.iter().flatten() {
            field_relations(p, out);
        }
    }

    fn walk_trait_definition(td: &orbital_core_base::schema::TraitDefinition, out: &mut HashSet<String>) {
        add(&td.linked_entity_id, out);
        for listen in td.listens.iter().flatten() {
            add(&listen.event_id, out);
            add(&listen.triggers_id, out);
            match &listen.source {
                Some(ListenSource::Trait { trait_id, .. }) => add(trait_id, out),
                Some(ListenSource::Orbital {
                    orbital_id,
                    trait_id,
                    ..
                }) => {
                    add(orbital_id, out);
                    add(trait_id, out);
                }
                Some(ListenSource::Any) | None => {}
            }
        }
        for de in td.data_entities.iter().flatten() {
            for f in &de.fields {
                field_relations(f, out);
            }
        }
    }

    let walk_trait_ref = |tr: &TraitReference, out: &mut HashSet<String>| match tr {
        TraitReference::Inline(td) => walk_trait_definition(td, out),
        TraitReference::Reference { ref_id, binding, .. } => {
            add(ref_id, out);
            add(&binding.linked_entity_id, out);
        }
        TraitReference::Bound { binding, .. } => {
            add(&binding.linked_entity_id, out);
            if let Some(td) = orbital_core_eval::link::linked(tr) {
                walk_trait_definition(&td, out);
            }
        }
    };

    for orbital in &schema.orbitals {
        for entity_ref in orbital.entity_refs() {
            match entity_ref {
                EntityRef::Extends(e) => add(&e.extends_id, &mut out),
                EntityRef::Inline(entity) => {
                    for f in &entity.fields {
                        field_relations(f, &mut out);
                    }
                }
                EntityRef::Reference(_) => {}
            }
        }
        for tr in &orbital.traits {
            walk_trait_ref(tr, &mut out);
        }
        for page in orbital.pages.iter().flatten() {
            match page {
                PageRef::Inline(p) => {
                    for tr in p.traits.iter().flatten() {
                        walk_trait_ref(tr, &mut out);
                    }
                }
                PageRef::Object(o) => {
                    add(&o.ref_id, &mut out);
                    add(&o.linked_entity_id, &mut out);
                    if let Some(ref_ids) = &o.trait_ref_ids {
                        for rid in ref_ids {
                            if !rid.is_empty() {
                                out.insert(rid.clone());
                            }
                        }
                    }
                    for tr in o.traits.iter().flatten() {
                        walk_trait_ref(tr, &mut out);
                    }
                }
                PageRef::Reference(_) => {}
            }
        }
    }
    out
}

// ============================================================================
// Tests
// ============================================================================

/// Union one imported expectation into a consuming orbital's `expects` list.
///
/// The `.lolo` parser rejects duplicates (`expects_duplicate`): two
/// `expects entity [identity]` — bare included — or two `expects entity X` are a parse
/// error. So propagated declarations must MERGE with any same-target entry
/// rather than append, or the composed `.orb` would carry a shape the language
/// itself forbids.
///
/// Field union rules: a field contributed by any party is required if ANY
/// contributor marks it required (the strictest need must be satisfiable), and
/// an existing field's declaration wins on type so a consumer's own hand-written
/// expectation is never silently retyped by an import.
/// How one trait reference renames what it imports: the trait, its events, its linked entity and that entity's fields.
struct ObligationRenames<'a> {
    source: &'a Orbital,
    trait_name: &'a str,
    local_name: &'a str,
    entity_to: Option<&'a str>,
    events: Option<&'a orbital_core_base::collections::IndexMap<String, String>>,
    fields: Option<&'a orbital_core_base::collections::IndexMap<String, String>>,
    /// The entities the importing orbital holds after its imports' auxiliary entities travelled.
    held: &'a HashSet<String>,
    /// The entities the importing orbital itself expects without a spec obligation: it defers them to its composer.
    deferred: &'a HashSet<String>,
    /// The orbital reference's `entities {}` bindings, when the trait comes from the same import.
    bound: Option<&'a orbital_core_base::collections::IndexMap<String, String>>,
    entity_ids: &'a orbital_core_base::collections::IndexMap<String, String>,
}

/// An imported trait's obligations travel with it, under the reference's renames (G-ORB-378). An obligation about
/// another trait of the same orbital travels only with a reference to that trait; one about an entity that orbital
/// owns travels with the entity (when the import brought it along); a strict page obligation stays with the orbital
/// that declares the page: a trait reference imports none of these.
fn carry_obligation(decl: ExpectDeclaration, r: &ObligationRenames<'_>) -> Option<ExpectDeclaration> {
    let own_trait = |t: &str| r.source.traits.iter().any(|tr| tr.trait_name() == Some(t));
    let linked = r
        .source
        .traits
        .iter()
        .find_map(|tr| orbital_core_eval::link::linked(tr).filter(|td| td.name == r.trait_name).and_then(|td| td.linked_entity.clone()));
    let event = |e: String| r.events.and_then(|m| m.get(&e).cloned()).unwrap_or(e);
    let fields = |e: &mut orbital_core_base::schema::SExpression| {
        if let Some(subs) = r.fields {
            orbital_core_base::schema::instantiate::rewrite_entity_field_paths(e, subs);
        }
    };
    let rename_trait = |t: String| -> Option<String> {
        if t == r.trait_name {
            Some(r.local_name.to_string())
        } else if own_trait(&t) {
            None
        } else {
            Some(t)
        }
    };
    let mut carried = match decl {
        ExpectDeclaration::State { trait_name, state, mut holds, strict } => {
            let trait_name = rename_trait(trait_name)?;
            holds.iter_mut().for_each(fields);
            ExpectDeclaration::State { trait_name, state, holds, strict }
        }
        ExpectDeclaration::Transition { trait_name, from, event: ev, to, mut ensures, strict } => {
            let trait_name = rename_trait(trait_name)?;
            ensures.iter_mut().flatten().for_each(fields);
            ExpectDeclaration::Transition { trait_name, from, event: event(ev), to, ensures, strict }
        }
        ExpectDeclaration::Event { trait_name, event: ev, payload, strict } => {
            let trait_name = rename_trait(trait_name)?;
            ExpectDeclaration::Event { trait_name, event: event(ev), payload, strict }
        }
        ExpectDeclaration::Page { strict: true, .. } => return None,
        // A knob obligation binds the atom that declares the knob; the composer's call-site config is its own to set.
        ExpectDeclaration::Config { .. } => return None,
        ExpectDeclaration::Entity {
            name,
            mut shape,
            persistence,
            shared,
            browser,
            own,
            mut read_policy,
            mut create_policy,
            mut update_policy,
            mut delete_policy,
            access_waivers,
            mut invariants,
            strict,
        } if linked.as_deref() == Some(name.as_str()) => {
            for policy in [&mut read_policy, &mut create_policy, &mut update_policy, &mut delete_policy] {
                policy.iter_mut().for_each(fields);
            }
            if let Some(subs) = r.fields {
                for f in shape.iter_mut().flatten() {
                    if let Some(to) = f.name.as_ref().and_then(|n| subs.get(n)) {
                        f.name = Some(to.clone());
                    }
                }
            }
            invariants.iter_mut().flatten().for_each(fields);
            let name = r.entity_to.map(str::to_string).unwrap_or(name);
            let strict = strict && !r.deferred.contains(&name);
            ExpectDeclaration::Entity {
                name,
                shape,
                persistence,
                shared,
                browser,
                own,
                read_policy,
                create_policy,
                update_policy,
                delete_policy,
                access_waivers,
                invariants,
                strict,
            }
        }
        ExpectDeclaration::Entity { ref name, strict: true, .. }
            if owned_entity(r.source, name) && !r.held.contains(name) =>
        {
            return None
        }
        ExpectDeclaration::Identity { name: Some(name), shape, strict } => {
            let strict = strict && !r.deferred.contains(&name);
            ExpectDeclaration::Identity { name: Some(name), shape, strict }
        }
        other => other,
    };
    if let Some(bound) = r.bound {
        if let ExpectDeclaration::Entity { name, shape, strict, .. }
        | ExpectDeclaration::Identity { name: Some(name), shape, strict } = &mut carried
        {
            if let Some(fields) = shape {
                rename_relation_targets_in_fields(fields, bound, r.entity_ids);
            }
            if let Some(to) = bound.get(name.as_str()).filter(|_| r.entity_to != Some(name.as_str())) {
                *name = to.clone();
                *strict &= !r.deferred.contains(to.as_str());
            }
        }
    }
    Some(carried)
}

/// The entities the orbital itself expects without a spec obligation: it defers them to its composer, so an obligation
/// bound onto one (carried by an imported trait, or from a shared spec) is deferred with it.
fn deferred_entity_names(orbital: &Orbital) -> HashSet<String> {
    orbital
        .expects
        .iter()
        .flatten()
        .filter_map(|e| match e {
            ExpectDeclaration::Entity { name, strict: false, .. }
            | ExpectDeclaration::Identity { name: Some(name), strict: false, .. } => Some(name.clone()),
            _ => None,
        })
        .collect()
}

/// An entity the orbital only expects has no id here (its composer's provider carries one), so no trait keeps one for it.
fn drop_ids_of_expected_entities(orbital: &mut Orbital) -> Result<(), InlineError> {
    let expected: HashSet<String> = expected_entity_names(orbital)
        .into_iter()
        .filter(|name| !owned_entity(orbital, name))
        .map(str::to_string)
        .collect();
    if expected.is_empty() {
        return Ok(());
    }
    for trait_ref in orbital.traits.iter_mut() {
        match trait_ref {
            TraitReference::Inline(_) | TraitReference::Bound { .. } => edit_linked(trait_ref, |td| {
                if td.entity_ref_ids.as_ref().is_some_and(|refs| refs.keys().any(|k| expected.contains(k))) {
                    let td = Arc::make_mut(td);
                    if let Some(refs) = td.entity_ref_ids.as_mut() {
                        refs.retain(|name, _| !expected.contains(name));
                    }
                    if td.entity_ref_ids.as_ref().is_some_and(|refs| refs.is_empty()) {
                        td.entity_ref_ids = None;
                    }
                }
            })?,
            TraitReference::Reference { .. } => {}
        }
    }
    Ok(())
}

fn owned_entity(orbital: &Orbital, name: &str) -> bool {
    orbital.entity_refs()
        .any(|e| matches!(e, EntityRef::Inline(def) if def.name == name))
}

pub(super) fn merge_expectation(into: &mut Vec<ExpectDeclaration>, incoming: ExpectDeclaration) {
    fn union_shape(
        existing: &mut Option<Vec<orbital_core_base::schema::FieldDefinition>>,
        incoming: Option<Vec<orbital_core_base::schema::FieldDefinition>>,
    ) {
        let Some(add) = incoming else { return };
        let target = existing.get_or_insert_with(Vec::new);
        for field in add {
            let Some(name) = field.name.as_deref() else {
                continue;
            };
            match target.iter_mut().find(|f| f.name.as_deref() == Some(name)) {
                Some(existing_field) => {
                    // Strictest wins: any contributor needing it required makes
                    // it required for the provider.
                    if field.required == Some(true) {
                        existing_field.required = Some(true);
                    }
                }
                None => target.push(field),
            }
        }
    }

    match incoming {
        ExpectDeclaration::Identity { name, shape, strict } => {
            // At most ONE identity expectation per orbital — `@user` is a single
            // viewer, and the parser enforces it. Merge into whichever exists.
            if let Some(ExpectDeclaration::Identity {
                name: existing_name,
                shape: existing_shape,
                strict: existing_strict,
            }) = into
                .iter_mut()
                .find(|d| matches!(d, ExpectDeclaration::Identity { .. }))
            {
                if existing_name.is_none() {
                    // A named expectation is more specific than a bare one, but
                    // an unnamed one resolves to whatever the host tagged
                    // [identity] — keep the bare form, which is what lets a
                    // composed app satisfy imports from several organisms whose
                    // rosters have different names.
                    let _ = &name;
                }
                union_shape(existing_shape, shape);
                *existing_strict |= strict;
            } else {
                into.push(ExpectDeclaration::Identity { name, shape, strict });
            }
        }
        ExpectDeclaration::Entity {
            name,
            shape,
            persistence,
            shared,
            browser,
            own,
            read_policy,
            create_policy,
            update_policy,
            delete_policy,
            access_waivers,
            invariants,
            strict,
        } => {
            if let Some(ExpectDeclaration::Entity {
                shape: existing_shape,
                persistence: existing_persistence,
                shared: existing_shared,
                browser: existing_browser,
                own: existing_own,
                read_policy: existing_read,
                create_policy: existing_create,
                update_policy: existing_update,
                delete_policy: existing_delete,
                access_waivers: existing_waivers,
                invariants: existing_invariants,
                strict: existing_strict,
                ..
            }) = into
                .iter_mut()
                .find(|d| matches!(d, ExpectDeclaration::Entity { name: n, .. } if *n == name))
            {
                union_shape(existing_shape, shape);
                // What an expectation already states wins; a contributor fills only what is unstated.
                if existing_persistence.is_none() {
                    *existing_persistence = persistence;
                }
                *existing_shared |= shared;
                *existing_browser |= browser;
                *existing_own |= own;
                for (slot, incoming) in [
                    (&mut *existing_read, read_policy),
                    (&mut *existing_create, create_policy),
                    (&mut *existing_update, update_policy),
                    (&mut *existing_delete, delete_policy),
                ] {
                    if slot.is_none() {
                        *slot = incoming;
                    }
                }
                if let Some(incoming) = access_waivers {
                    let waivers = existing_waivers.get_or_insert_with(Default::default);
                    waivers.read = waivers.read.take().or(incoming.read);
                    waivers.read_server = waivers.read_server.take().or(incoming.read_server);
                    waivers.read_public = waivers.read_public.take().or(incoming.read_public);
                    waivers.create = waivers.create.take().or(incoming.create);
                    waivers.create_server = waivers.create_server.take().or(incoming.create_server);
                    waivers.update = waivers.update.take().or(incoming.update);
                    waivers.delete = waivers.delete.take().or(incoming.delete);
                    // `@<op> anyone` is a rule of its own: a contributor's opens an operation the expectation leaves unstated.
                    waivers.create_anyone |= incoming.create_anyone
                        && existing_create.is_none()
                        && waivers.create.is_none()
                        && waivers.create_server.is_none();
                    waivers.update_anyone |= incoming.update_anyone && existing_update.is_none() && waivers.update.is_none();
                    waivers.delete_anyone |= incoming.delete_anyone && existing_delete.is_none() && waivers.delete.is_none();
                }
                // Every contributor's invariants are owed.
                for invariant in invariants.into_iter().flatten() {
                    let owed = existing_invariants.get_or_insert_with(Vec::new);
                    if !owed.contains(&invariant) {
                        owed.push(invariant);
                    }
                }
                *existing_strict |= strict;
            } else {
                into.push(ExpectDeclaration::Entity {
                    name,
                    shape,
                    persistence,
                    shared,
                    browser,
                    own,
                    read_policy,
                    create_policy,
                    update_policy,
                    delete_policy,
                    access_waivers,
                    invariants,
                    strict,
                });
            }
        }
        ExpectDeclaration::Event {
            trait_name,
            event,
            payload,
            strict,
        } => {
            if let Some(ExpectDeclaration::Event {
                payload: existing_payload,
                strict: existing_strict,
                ..
            }) = into.iter_mut().find(|d| {
                matches!(d, ExpectDeclaration::Event { trait_name: t, event: e, .. }
                     if *t == trait_name && *e == event)
            }) {
                if existing_payload.is_none() {
                    *existing_payload = payload;
                }
                *existing_strict |= strict;
            } else {
                into.push(ExpectDeclaration::Event {
                    trait_name,
                    event,
                    payload,
                    strict,
                });
            }
        }
        // A route has no shape to union — the path IS the declaration, so
        // dedup by path and keep the first.
        ExpectDeclaration::Page { path, protocol: Some(protocol), traits, strict } => {
            // A protocol page has no address to name it by, so two expectations
            // are two pages; only an equal one is stored once.
            let equal = into.iter_mut().find(|d| {
                matches!(d, ExpectDeclaration::Page { path: p, protocol: Some(q), traits: t, .. }
                    if *p == path && *q == protocol && *t == traits)
            });
            match equal {
                Some(ExpectDeclaration::Page { strict: existing_strict, .. }) => *existing_strict |= strict,
                _ => into.push(ExpectDeclaration::Page { path, protocol: Some(protocol), traits, strict }),
            }
        }
        ExpectDeclaration::Page { path, protocol, traits, strict } => {
            if let Some(ExpectDeclaration::Page {
                traits: existing_traits,
                strict: existing_strict,
                ..
            }) = into
                .iter_mut()
                .find(|d| matches!(d, ExpectDeclaration::Page { path: p, protocol: q, .. } if *p == path && *q == protocol))
            {
                if let Some(incoming) = traits {
                    let mounted = existing_traits.get_or_insert_with(Vec::new);
                    for name in incoming {
                        if !mounted.contains(&name) {
                            mounted.push(name);
                        }
                    }
                }
                *existing_strict |= strict;
            } else {
                into.push(ExpectDeclaration::Page { path, protocol, traits, strict });
            }
        }
        ExpectDeclaration::State { trait_name, state, holds, strict } => {
            if let Some(ExpectDeclaration::State { holds: existing_holds, strict: existing_strict, .. }) = into.iter_mut().find(|d| {
                matches!(d, ExpectDeclaration::State { trait_name: t, state: s, .. } if *t == trait_name && *s == state)
            }) {
                // Both contributors' propositions are owed.
                *existing_holds = match (existing_holds.take(), holds) {
                    (Some(a), Some(b)) if a != b => Some(orbital_core_base::schema::SExpression::Array(vec![orbital_core_base::schema::SExpression::string("and"), a, b].into())),
                    (a, b) => a.or(b),
                };
                *existing_strict |= strict;
            } else {
                into.push(ExpectDeclaration::State { trait_name, state, holds, strict });
            }
        }
        ExpectDeclaration::Transition {
            trait_name,
            from,
            event,
            to,
            ensures,
            strict,
        } => {
            if let Some(ExpectDeclaration::Transition { ensures: existing_ensures, strict: existing_strict, .. }) =
                into.iter_mut().find(|d| {
                    matches!(d, ExpectDeclaration::Transition { trait_name: t, from: f, event: e, to: o, .. }
                        if *t == trait_name && *f == from && *e == event && *o == to)
                })
            {
                // Both contributors' propositions are owed; a structurally equal one is stored once.
                if let Some(incoming) = ensures {
                    let owed = existing_ensures.get_or_insert_with(Vec::new);
                    for p in incoming {
                        if !owed.contains(&p) {
                            owed.push(p);
                        }
                    }
                }
                *existing_strict |= strict;
            } else {
                into.push(ExpectDeclaration::Transition { trait_name, from, event, to, ensures, strict });
            }
        }
        ExpectDeclaration::Config { name, knob, strict } => {
            if let Some(ExpectDeclaration::Config { strict: existing_strict, .. }) =
                into.iter_mut().find(|d| matches!(d, ExpectDeclaration::Config { name: n, .. } if *n == name))
            {
                *existing_strict |= strict;
            } else {
                into.push(ExpectDeclaration::Config { name, knob, strict });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use orbital_core_base::json_value::{from_json_value};
    use super::*;

    #[test]
    fn merged_transition_expectations_conjoin_their_ensures_and_store_an_equal_one_once() {
        let edge = |ensures: serde_json::Value, strict: bool| -> ExpectDeclaration {
            from_json_value(&serde_json::json!({
                "kind": "transition", "traitName": "Wallet", "from": "active", "event": "SPEND", "to": "active",
                "ensures": ensures, "strict": strict
            }))
            .unwrap()
        };
        let a = serde_json::json!(["=", "@entity.balance", ["-", "@fromEntity.balance", "@payload.amount"]]);
        let b = serde_json::json!([">=", "@entity.balance", 0]);
        let mut into = Vec::new();
        merge_expectation(&mut into, edge(serde_json::json!([a.clone()]), false));
        merge_expectation(&mut into, edge(serde_json::json!([a.clone(), b.clone()]), true));
        assert_eq!(into.len(), 1);
        let merged = serde_json::to_value(&into[0]).unwrap();
        assert_eq!(merged["ensures"], serde_json::json!([a, b]), "conjunction, the equal one stored once");
        assert_eq!(merged["strict"], serde_json::json!(true), "a strict contributor keeps it strict");
        let mut other = Vec::new();
        merge_expectation(&mut other, edge(serde_json::json!([b]), false));
        let control: ExpectDeclaration = from_json_value(&serde_json::json!({
            "kind": "transition", "traitName": "Wallet", "from": "idle", "event": "SPEND", "to": "active" })).unwrap();
        merge_expectation(&mut other, control);
        assert_eq!(other.len(), 2, "control: a different edge is its own expectation");
    }

    /// EXEC-FIELD-4: an `@<op> anyone` a contributor states survives the merge of `expects entity` declarations, and
    /// never overrides what the expectation already states for that operation.
    #[test]
    fn a_contributors_anyone_survives_the_merge_and_never_overrides_a_stated_operation() {
        let entity = |waivers: serde_json::Value| -> ExpectDeclaration {
            from_json_value(&serde_json::json!({ "kind": "entity", "name": "Ticket", "access_waivers": waivers })).unwrap()
        };
        let mut into = Vec::new();
        merge_expectation(&mut into, entity(serde_json::json!({ "update": "kept as written" })));
        merge_expectation(&mut into, entity(serde_json::json!({ "create_anyone": true, "update_anyone": true })));
        let merged = serde_json::to_value(&into[0]).unwrap();
        assert_eq!(merged["access_waivers"]["create_anyone"], serde_json::json!(true), "{merged}");
        assert!(merged["access_waivers"].get("update_anyone").is_none(), "the stated `@update none` wins: {merged}");
        assert_eq!(merged["access_waivers"]["update"], serde_json::json!("kept as written"));
    }

    #[test]
    fn protocol_page_expectations_from_different_orbitals_stay_separate() {
        let page = |protocol: Option<&str>, path: &str, traits: &[&str]| -> ExpectDeclaration {
            let mut v = serde_json::json!({ "kind": "page", "path": path, "traits": traits });
            if let Some(word) = protocol {
                v["protocol"] = serde_json::json!(word);
            }
            from_json_value(&v).unwrap()
        };
        let mut boot = Vec::new();
        merge_expectation(&mut boot, page(Some("boot"), "", &["Validate"]));
        merge_expectation(&mut boot, page(Some("boot"), "", &["Compile"]));
        assert_eq!(boot.len(), 2, "each boot expectation is satisfied by its own boot page");
        merge_expectation(&mut boot, page(Some("boot"), "", &["Compile"]));
        assert_eq!(boot.len(), 2, "an equal one is stored once");
        let mut route = Vec::new();
        merge_expectation(&mut route, page(None, "/home", &["Grid"]));
        merge_expectation(&mut route, page(None, "/home", &["Recent"]));
        assert_eq!(route.len(), 1, "control: one route path is one page, so its traits union");
    }
    #[test]
    fn a_file_import_is_labelled_as_written_and_a_package_import_is_untouched() {
        let file = Path::new("/work/app/program.lolo");
        assert_eq!(written_import_label("/work/app/stat-card", Some(file)), "./stat-card");
        assert_eq!(written_import_label("/work/shared/stat-card", Some(file)), "../shared/stat-card");
        assert_eq!(written_import_label("std/behaviors/std-stat-card", Some(file)), "std/behaviors/std-stat-card");
        assert_eq!(written_import_label("/work/app/stat-card", None), "/work/app/stat-card");
    }

    use std::path::PathBuf;

    fn fixtures_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/loader/fixtures")
    }

    #[test]
    fn g_orb_625_inline_codes_are_unique_and_disjoint_from_error_code() {
        let mut seen = std::collections::BTreeSet::new();
        for c in INLINE_CODES {
            assert!(seen.insert(c.code), "{} is listed twice", c.code);
            assert!(!c.description.trim().is_empty(), "{} has no description", c.code);
            assert!(
                !crate::phases::validation::ErrorCode::ALL.iter().any(|e| e.as_str() == c.code),
                "{} is already owned by ErrorCode",
                c.code
            );
        }
        assert_eq!(InlineError::LazyNoPages { orbital: "O".into() }.structured_code(), "ORB_LAZY_NO_PAGES");
    }

    #[test]
    fn structured_code_maps_the_five_behavior_package_loader_errors() {
        let cases = [
            (
                LoaderError::PackageNotInstalled {
                    prefix: "almadar-behaviors".to_string(),
                },
                "ORB_BEHAVIOR_PACKAGE_NOT_INSTALLED",
            ),
            (
                LoaderError::BehaviorPackageNotInstalled {
                    package: "@almadar/std".to_string(),
                },
                "ORB_BEHAVIOR_PACKAGE_NOT_INSTALLED",
            ),
            (
                LoaderError::BehaviorNotFound {
                    name: "rpg-hero".to_string(),
                    searched: vec!["@almadar/std@16.223.0".to_string()],
                },
                "ORB_BEHAVIOR_NOT_FOUND",
            ),
            (
                LoaderError::BehaviorAmbiguous {
                    name: "rpg-hero".to_string(),
                    package_a: "pkg-a".to_string(),
                    package_b: "pkg-b".to_string(),
                },
                "ORB_BEHAVIOR_AMBIGUOUS",
            ),
            (
                LoaderError::PrefixConflict(Box::new(crate::loader::BehaviorPrefixConflict {
                    prefix: "shared".to_string(),
                    package_a: "pkg-a".to_string(),
                    path_a: PathBuf::from("/a"),
                    package_b: "pkg-b".to_string(),
                    path_b: PathBuf::from("/b"),
                })),
                "ORB_BEHAVIOR_PREFIX_CONFLICT",
            ),
        ];
        for (loader_err, expected) in cases {
            let err = InlineError::Loader(loader_err);
            assert_eq!(err.structured_code(), expected);
        }
    }

    // ------------------------------------------------------------------
    // rewrite_entity_refs — Phase 3.5.G.A.1
    // ------------------------------------------------------------------

    fn s(v: &str) -> SExpression {
        SExpression::String(v.to_string().into())
    }

    /// A cross-orbital pulled-sibling rename must drag every `@trait.<old>`
    /// literal with it — in transition effects AND config-field defaults. The
    /// pulled siblings enter as Reference-trait clones with no local id at
    /// stamp time, so `trait_embed_ids` cannot cover these tokens and the name
    /// is the only handle the binding validator + runtime resolve by
    /// (C-INLINE-TRAIT-CONFIG-AT-TRAIT-RENAME / C-PANEL-INLINE-TRAIT-UNKNOWN).
    #[test]
    fn uniquify_rename_rewrites_trait_tokens_in_effects_and_config_defaults() {
        let orbital = |name: &str| {
            serde_json::json!({
                "name": name,
                "entity": { "name": format!("{name}Item"), "fields": [] },
                "traits": [
                    {
                        "name": "DataGrid1",
                        "stateMachine": {
                            "states": [{ "name": "idle", "isInitial": true }],
                            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }]
                        }
                    },
                    {
                        "name": format!("{name}Browse"),
                        "config": {
                            "bodyContent": {
                                "type": "render-ui",
                                "default": { "type": "stack", "children": ["@trait.DataGrid1"] }
                            }
                        },
                        "stateMachine": {
                            "states": [{ "name": "idle", "isInitial": true }],
                            "transitions": [{
                                "from": "idle", "to": "idle", "event": "INIT",
                                "effects": [["render-ui", "main", { "type": "stack", "children": ["@trait.DataGrid1"] }]]
                            }]
                        }
                    }
                ]
            })
        };
        let mut schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "version": "2.0", "name": "T",
            "orbitals": [orbital("Alpha"), orbital("Beta")]
        }))
        .expect("valid schema");

        uniquify_cross_orbital_pulled_siblings(
            &mut schema.orbitals,
            schema.ledger.as_mut(),
            &[
                (0, vec!["DataGrid1".to_string()]),
                (1, vec!["DataGrid1".to_string()]),
            ],
        ).unwrap();

        let serialized = serde_json::to_string(&schema).unwrap();
        assert!(
            !serialized.contains("@trait.DataGrid1"),
            "no dangling pre-rename tokens may remain: {serialized}"
        );
        for (idx, orb_name) in [(0usize, "Alpha"), (1usize, "Beta")] {
            let renamed = format!("{orb_name}DataGrid1");
            let orb = &schema.orbitals[idx];
            assert!(
                orb.traits
                    .iter()
                    .any(|t| matches!(t, TraitReference::Inline(td) if td.name == renamed)),
                "{orb_name}: sibling declaration renamed to {renamed}"
            );
            let host = orb
                .traits
                .iter()
                .find_map(|t| match t {
                    TraitReference::Inline(td) if td.name.ends_with("Browse") => Some(td),
                    _ => None,
                })
                .expect("host trait");
            let effects_json =
                serde_json::to_string(&host.state_machine.transitions[0].effects).unwrap();
            assert!(
                effects_json.contains(&format!("@trait.{renamed}")),
                "{orb_name}: effect token rewritten"
            );
            let config_json = serde_json::to_string(&host.config).unwrap();
            assert!(
                config_json.contains(&format!("@trait.{renamed}")),
                "{orb_name}: config default rewritten"
            );
        }
    }

    /// Stamped pulled siblings: the first renamed copy keeps its id and drags
    /// the ledger row's curName along; a second copy of the SAME source id is
    /// a distinct declaration — it gets a deterministic derived id + its own
    /// ledger row, since one row cannot carry two curNames
    /// (ORB_ID_NAME_MISMATCH storm on app organisms composing shared atoms).
    #[test]
    fn uniquify_rename_propagates_identity_per_copy() {
        let orbital = |name: &str| {
            serde_json::json!({
                "name": name,
                "entity": { "name": format!("{name}Item"), "fields": [] },
                "traits": [{
                    "name": "CloseButton",
                    "id": "trt_CLOSE0000000000000000000000",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "INIT" }]
                    }
                }]
            })
        };
        let mut schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "version": "2.0", "name": "T",
            "orbitals": [orbital("Alpha"), orbital("Beta")],
            "schemaVersion": 1,
            "ledger": {
                "schemaVersion": 1,
                "entries": {
                    "trt_CLOSE0000000000000000000000": {
                        "id": "trt_CLOSE0000000000000000000000",
                        "kind": "trait",
                        "bakedName": "CloseButton",
                        "curName": "CloseButton",
                        "renames": [],
                        "owner": "workspace"
                    }
                }
            }
        }))
        .expect("valid schema");

        uniquify_cross_orbital_pulled_siblings(
            &mut schema.orbitals,
            schema.ledger.as_mut(),
            &[
                (0, vec!["CloseButton".to_string()]),
                (1, vec!["CloseButton".to_string()]),
            ],
        ).unwrap();

        let ledger = schema.ledger.as_ref().expect("ledger kept");
        assert_eq!(
            ledger.cur_name("trt_CLOSE0000000000000000000000"),
            Some("AlphaCloseButton"),
            "first copy renames the source row"
        );
        let beta_td = match &schema.orbitals[1].traits[0] {
            TraitReference::Inline(td) => td,
            other => panic!("inline expected: {other:?}"),
        };
        assert_eq!(beta_td.name, "BetaCloseButton");
        let beta_id = beta_td.id.as_deref().expect("second copy re-minted");
        assert_ne!(beta_id, "trt_CLOSE0000000000000000000000");
        assert_eq!(
            ledger.cur_name(beta_id),
            Some("BetaCloseButton"),
            "second copy carries its own ledger row"
        );
        let alpha_td = match &schema.orbitals[0].traits[0] {
            TraitReference::Inline(td) => td,
            other => panic!("inline expected: {other:?}"),
        };
        assert_eq!(
            alpha_td.id.as_deref(),
            Some("trt_CLOSE0000000000000000000000"),
            "first copy keeps the source id"
        );
    }

    #[test]
    fn rewrite_entity_refs_rewrites_fetch_atom() {
        // ["fetch", "ModalRecord"] → ["fetch", "ShoppingCart"]
        let mut expr = SExpression::Array(vec![s("fetch"), s("ModalRecord")].into());
        rewrite_entity_refs(&mut expr, "ModalRecord", "ShoppingCart");
        assert_eq!(expr, SExpression::Array(vec![s("fetch"), s("ShoppingCart")].into()));
    }

    #[test]
    fn rewrite_entity_refs_rewrites_binding_root() {
        // "@ModalRecord.name" → "@ShoppingCart.name"
        let mut expr = s("@ModalRecord.name");
        rewrite_entity_refs(&mut expr, "ModalRecord", "ShoppingCart");
        assert_eq!(expr, s("@ShoppingCart.name"));

        // Bare "@ModalRecord" (no path) should also rewrite.
        let mut bare = s("@ModalRecord");
        rewrite_entity_refs(&mut bare, "ModalRecord", "ShoppingCart");
        assert_eq!(bare, s("@ShoppingCart"));
    }

    #[test]
    fn rewrite_entity_refs_does_not_rewrite_unrelated_entity() {
        // ["fetch", "OtherEntity"] stays as-is.
        let mut expr = SExpression::Array(vec![s("fetch"), s("OtherEntity")].into());
        let snapshot = expr.clone();
        rewrite_entity_refs(&mut expr, "ModalRecord", "ShoppingCart");
        assert_eq!(expr, snapshot);

        // "@ModalRecordOther" (prefix match without boundary) stays as-is.
        let mut prefixed = s("@ModalRecordOther");
        let snapshot2 = prefixed.clone();
        rewrite_entity_refs(&mut prefixed, "ModalRecord", "ShoppingCart");
        assert_eq!(prefixed, snapshot2);

        // "@ModalRecordOther.field" also stays as-is (not a boundary match).
        let mut prefixed_path = s("@ModalRecordOther.field");
        let snapshot3 = prefixed_path.clone();
        rewrite_entity_refs(&mut prefixed_path, "ModalRecord", "ShoppingCart");
        assert_eq!(prefixed_path, snapshot3);

        // Plain string "ModalRecord" without @ sigil stays as-is.
        let mut plain = s("ModalRecord");
        let snapshot4 = plain.clone();
        rewrite_entity_refs(&mut plain, "ModalRecord", "ShoppingCart");
        assert_eq!(plain, snapshot4);
    }

    #[test]
    fn rewrite_entity_refs_rewrites_nested_lists() {
        // Nested: ["render-ui", "main", { children: [ ["fetch", "ModalRecord"] ] }]
        // plus a nested binding root inside a sibling array.
        let mut obj: orbital_core_base::schema::SObject = orbital_core_base::schema::SObject::new();
        obj.insert(
            "children".into(),
            SExpression::Array(vec![SExpression::Array(vec![s("fetch"), s("ModalRecord")].into())].into()),
        );
        obj.insert("title".into(), s("@ModalRecord.name"));

        let mut expr =
            SExpression::Array(vec![s("render-ui"), s("main"), SExpression::object(obj)].into());

        rewrite_entity_refs(&mut expr, "ModalRecord", "ShoppingCart");

        // Walk the result and assert both the fetch atom and the binding root
        // were rewritten.
        if let SExpression::Array(items) = &expr {
            if let SExpression::Object(map) = &items[2] {
                let children = map.get("children").unwrap();
                assert_eq!(
                    children,
                    &SExpression::Array(vec![SExpression::Array(vec![
                        s("fetch"),
                        s("ShoppingCart")
                    ].into())].into())
                );
                assert_eq!(map.get("title").unwrap(), &s("@ShoppingCart.name"));
            } else {
                panic!("expected object in slot 2");
            }
        } else {
            panic!("expected outer array");
        }
    }

    // ------------------------------------------------------------------
    // apply_overrides_to_trait — Phase 3.5.G.A.2 (trait renaming)
    // ------------------------------------------------------------------

    /// Build a minimal `TraitDefinition` with the given name so the rename
    /// tests don't have to hand-construct every field.
    fn make_trait(name: &str) -> TraitDefinition {
        use orbital_core_base::schema::StateMachine;
        TraitDefinition { use_view: Default::default(), dropped_listens: None,
            dispatch: None,
            effect_row: None,
            type_params: None,
            type_args: None,
            name: name.to_string(),
            entity_rebindable: None,
            entity_contract: None,
            description: None,
            linked_entity: Some("ModalRecord".to_string()),
            emits: None,
            listens: None,
            state_machine: StateMachine {
                states: vec![],
                events: None,
                transitions: vec![],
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

    #[test]
    fn inline_renames_trait_when_name_override_present() {
        // A Reference that supplies `name: Some("CartItemAddItem")` must
        // produce an inlined trait whose `name` is the override (not the
        // resolved upstream `ModalRecordModal`).
        let mut trait_def = make_trait("ModalRecordModal");
        apply_overrides_to_trait(
            &mut trait_def,
            &Overrides { name: Some("CartItemAddItem"), ..Overrides::new(&orbital_core_base::collections::IndexMap::default()) },
        ).expect("overrides apply");
        assert_eq!(
            trait_def.name, "CartItemAddItem",
            "name override must rename the trait"
        );
        // linked_entity is untouched because no linked_entity override was
        // supplied.
        assert_eq!(trait_def.linked_entity.as_deref(), Some("ModalRecord"));
    }

    #[test]
    fn inline_does_not_rename_when_name_matches_resolved() {
        // Passing the same name as the resolved trait's name is a no-op.
        let mut trait_def = make_trait("ModalRecordModal");
        apply_overrides_to_trait(
            &mut trait_def,
            &Overrides { name: Some("ModalRecordModal"), ..Overrides::new(&orbital_core_base::collections::IndexMap::default()) },
        ).expect("overrides apply");
        assert_eq!(trait_def.name, "ModalRecordModal");
    }

    #[test]
    fn inline_does_not_rename_when_name_is_none() {
        // With `name = None`, the resolved trait keeps its original name.
        let mut trait_def = make_trait("ModalRecordModal");
        apply_overrides_to_trait(
            &mut trait_def,
            &Overrides::new(&orbital_core_base::collections::IndexMap::default()),
        ).expect("overrides apply");
        assert_eq!(trait_def.name, "ModalRecordModal");
    }

    #[test]
    fn inline_applies_rename_and_linked_entity_simultaneously() {
        // When BOTH `name` and `linked_entity` are set, both overrides
        // apply: the trait is renamed AND its linked_entity is rewritten
        // (which also walks the state machine — verified separately in the
        // rewrite_entity_refs tests). Here we just confirm both fields
        // change on the TraitDefinition.
        let mut trait_def = make_trait("ModalRecordModal");
        // Seed a transition effect that references the original entity so
        // we can assert the linked_entity rewrite still fires when the
        // rename is in play.
        use orbital_core_base::schema::{StringOrArray, TransitionDefinition};
        trait_def
            .state_machine
            .transitions
            .push(TransitionDefinition {
                event_id: None,
                from: StringOrArray::Single("idle".to_string()),
                to: "open".to_string(),
                event: "OPEN".to_string(),
                guard: None,
                effects: Some(vec![SExpression::Array(vec![
                    SExpression::String(("fetch".to_string()).into()),
                    SExpression::String(("ModalRecord".to_string()).into()),
                ].into())]),
                ensures: None,
            });

        let linked = "CartItem".to_string();
        apply_overrides_to_trait(
            &mut trait_def,
            &Overrides {
                linked_entity: Some(&linked),
                name: Some("CartItemAddItem"),
                ..Overrides::new(&orbital_core_base::collections::IndexMap::default())
            },
        ).expect("overrides apply");

        assert_eq!(
            trait_def.name, "CartItemAddItem",
            "rename must apply alongside linked_entity"
        );
        assert_eq!(
            trait_def.linked_entity.as_deref(),
            Some("CartItem"),
            "linked_entity override must apply alongside rename"
        );

        // The seeded `["fetch", "ModalRecord"]` effect must have been
        // rewritten to `["fetch", "CartItem"]` by the linked_entity
        // override path.
        let effect = &trait_def.state_machine.transitions[0]
            .effects
            .as_ref()
            .expect("effects present")[0];
        assert_eq!(
            effect,
            &SExpression::Array(vec![
                SExpression::String(("fetch".to_string()).into()),
                SExpression::String(("CartItem".to_string()).into()),
            ].into()),
            "rename path must not interfere with linked_entity rewrite"
        );
    }

    #[test]
    fn rebind_remaps_linked_entity_id_to_consumer_node() {
        // A trait cloned from a source file carries the SOURCE file's entity id
        // in `linked_entity_id`. When the call site rebinds `linkedEntity` to a
        // consumer entity, the id sibling MUST be rewritten to the consumer
        // entity's id in the same operation (dual-carry invariant) — leaving the
        // foreign id produces `ORB_ID_UNKNOWN_REF` on the composed schema.
        let mut trait_def = make_trait("ModalRecordModal");
        trait_def.linked_entity_id = Some("ent_SOURCEFOREIGN00000000000".to_string());

        let mut entity_ids = orbital_core_base::collections::IndexMap::default();
        entity_ids.insert(
            "CartItem".to_string(),
            "ent_CONSUMER0000000000000000".to_string(),
        );

        let linked = "CartItem".to_string();
        apply_overrides_to_trait(
            &mut trait_def,
            &Overrides { linked_entity: Some(&linked), ..Overrides::new(&entity_ids) },
        ).expect("overrides apply");

        assert_eq!(trait_def.linked_entity.as_deref(), Some("CartItem"));
        assert_eq!(
            trait_def.linked_entity_id.as_deref(),
            Some("ent_CONSUMER0000000000000000"),
            "id sibling must be remapped to the consumer node, not left stale"
        );
    }

    #[test]
    fn rebind_to_unknown_target_clears_stale_id_not_dangles() {
        // When the rebind target is not a node in the consumer arena (empty
        // map), the stale foreign id is CLEARED (dual-carry drops to name-only)
        // rather than left dangling — dropping is the correct carry only when the
        // target genuinely has no node in the composed graph.
        let mut trait_def = make_trait("ModalRecordModal");
        trait_def.linked_entity_id = Some("ent_SOURCEFOREIGN00000000000".to_string());
        let linked = "CartItem".to_string();
        apply_overrides_to_trait(
            &mut trait_def,
            &Overrides { linked_entity: Some(&linked), ..Overrides::new(&orbital_core_base::collections::IndexMap::default()) },
        ).expect("overrides apply");
        assert_eq!(trait_def.linked_entity.as_deref(), Some("CartItem"));
        assert_eq!(
            trait_def.linked_entity_id, None,
            "unresolvable rebind target must clear the stale foreign id"
        );
    }

    // ------------------------------------------------------------------
    // Cross-file ledger merge (Rabit V4) — foreign-node-not-merged
    // ------------------------------------------------------------------

    #[test]
    fn merge_source_ledgers_preserves_cross_file_id() {
        use orbital_core_base::identity::{IdKind, LedgerEntry, LedgerOwner};

        // Consumer schema: one orbital whose inline trait references a FOREIGN
        // entity id (`ent_SRC...`) that is neither a declared consumer node nor
        // in the consumer ledger — the exact shape a non-rebound cross-file
        // clone leaves behind.
        let json = serde_json::json!({
            "name": "Consumer",
            "orbitals": [{
                "name": "ConsumerOrbital",
                "id": "orb_CON0000000000000000000000",
                "entity": {
                    "name": "Consumer",
                    "id": "ent_CON0000000000000000000000",
                    "fields": [{ "name": "title", "type": "string" }]
                },
                "traits": [{
                    "name": "ImportedWidget",
                    "id": "trt_IMP0000000000000000000000",
                    "linkedEntity": "SourceEntity",
                    "linkedEntityId": "ent_SRC0000000000000000000000",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] }
                }]
            }],
            "schemaVersion": 1,
            "ledger": {
                "schemaVersion": 1,
                "entries": {
                    "orb_CON0000000000000000000000": { "id": "orb_CON0000000000000000000000", "kind": "orbital", "bakedName": "ConsumerOrbital", "curName": "ConsumerOrbital", "renames": [], "owner": "workspace" },
                    "ent_CON0000000000000000000000": { "id": "ent_CON0000000000000000000000", "kind": "entity", "bakedName": "Consumer", "curName": "Consumer", "renames": [], "owner": "workspace" },
                    "trt_IMP0000000000000000000000": { "id": "trt_IMP0000000000000000000000", "kind": "trait", "bakedName": "ImportedWidget", "curName": "ImportedWidget", "renames": [], "owner": "workspace" }
                }
            }
        });
        let mut schema: OrbitalSchema = from_json_value(&json).expect("fixture parses");

        // Before the merge: the consumer ledger has no row for the foreign id its trait links.
        assert!(
            !schema.ledger.as_ref().unwrap().entries.contains_key("ent_SRC0000000000000000000000"),
            "pre-merge: the foreign linkedEntity id has no ledger row"
        );

        // Source ledger union carrying the foreign entity's row.
        let mut source_union = HashMap::new();
        source_union.insert(
            "ent_SRC0000000000000000000000".to_string(),
            LedgerEntry {
                id: "ent_SRC0000000000000000000000".to_string(),
                kind: IdKind::Entity,
                baked_name: "SourceEntity".to_string(),
                cur_name: "SourceEntity".to_string(),
                renames: vec![],
                owner: LedgerOwner::Std,
                parent: None,
            },
        );

        super::merge_source_ledgers(&mut schema, &source_union);

        // The row is now in the consumer ledger (std-orb-lint-id-refs resolves the id through it).
        assert!(schema
            .ledger
            .as_ref()
            .unwrap()
            .entries
            .contains_key("ent_SRC0000000000000000000000"));
    }

    // ------------------------------------------------------------------
    // inline_traits collision detection — Phase 3.5.G.A.3
    // ------------------------------------------------------------------

    /// Build an `Orbital` whose only trait is the supplied `TraitDefinition`,
    /// suitable for stashing in an `InlineContext` under an alias.
    fn make_orbital_with_trait(name: &str, trait_def: TraitDefinition) -> Orbital {
        use orbital_core_base::schema::EntityDefinition;
        Orbital {
            spec: false,
            types: None,
            name: name.to_string(),
            uses: None,
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(EntityDefinition {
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
                name: format!("{}Entity", name),
                collection: None,
                persistence: None,
                fields: (vec![]).into(),
                instances: None,
                id: None,
                invariants: None,
                indexes: None,
            }),
            auxiliary_entities: None,
            traits: vec![TraitReference::Inline(Arc::new(trait_def))],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            id: None,
            reference: None,
            config: None,
        }
    }

    /// Build an `InlineContext` with one alias `Modal` whose only trait is
    /// `ModalRecordModal`. This mirrors the embedded `std-modal` registry
    /// shape that the real fixtures rely on, without dragging the loader
    /// into the test.
    fn make_modal_ctx() -> InlineContext {
        let mut ctx = InlineContext::new();
        let modal_orbital = make_orbital_with_trait("Modal", make_trait("ModalRecordModal"));
        ctx.add_alias("Modal", &modal_orbital);
        ctx
    }

    /// Helper: build a `TraitReference::Reference` pointing at
    /// `Modal.traits.ModalRecordModal` with optional overrides.
    fn modal_ref(name_override: Option<&str>, linked_entity: Option<&str>) -> TraitReference {
        TraitReference::Reference {
            reference: Some("Modal.traits.ModalRecordModal".to_string()),
            ref_id: None,
            binding: Box::new(TraitBinding {
                name: name_override.map(|s| s.to_string()),
                linked_entity: linked_entity.map(|s| s.to_string()),
                ..Default::default()
            }),
        }
    }

    /// Call-site `[client]`: the resolved trait dispatches client-only
    /// whatever the atom declared; without it the atom's own `dispatch` stands.
    #[test]
    fn a_call_site_client_rebind_resolves_client() {
        let ctx = make_modal_ctx();
        let mut local_ref = modal_ref(Some("LocalModal"), Some("CartItem"));
        if let TraitReference::Reference { binding, .. } = &mut local_ref {
            binding.dispatch = Some(orbital_core_base::schema::DispatchMode::Client);
        }
        let traits = vec![local_ref, modal_ref(Some("PlainModal"), Some("CartItem"))];
        let result = inline_traits(
            &traits,
            &ctx,
            "<test>",
            &orbital_core_base::collections::IndexMap::default(),
            &mut Vec::new(),
            ConfigScopes { orbital_config: None, schema_config: None, alias_schema_configs: &orbital_core_base::collections::IndexMap::default() },
        )
        .expect("inlines");
        let dispatch_of = |name: &str| {
            result.0.iter().find_map(|t| {
                orbital_core_eval::link::linked(t).filter(|td| td.name == name).map(|td| td.dispatch)
            })
        };
        assert_eq!(
            dispatch_of("LocalModal"),
            Some(Some(orbital_core_base::schema::DispatchMode::Client))
        );
        assert_eq!(dispatch_of("PlainModal"), Some(None));
    }

    /// Call-site `[server]` overrides an atom that declares `[client]`; a call
    /// site with no word keeps the atom's own mode.
    #[test]
    fn a_call_site_server_rebind_overrides_the_atoms_client() {
        use orbital_core_base::schema::DispatchMode;
        let mut atom = make_trait("ModalRecordModal");
        atom.dispatch = Some(DispatchMode::Client);
        let mut ctx = InlineContext::new();
        ctx.add_alias("Modal", &make_orbital_with_trait("Modal", atom));
        let mut server_ref = modal_ref(Some("ServerModal"), Some("CartItem"));
        if let TraitReference::Reference { binding, .. } = &mut server_ref {
            binding.dispatch = Some(DispatchMode::Server);
        }
        let traits = vec![server_ref, modal_ref(Some("PlainModal"), Some("CartItem"))];
        let result = inline_traits(
            &traits,
            &ctx,
            "<test>",
            &orbital_core_base::collections::IndexMap::default(),
            &mut Vec::new(),
            ConfigScopes { orbital_config: None, schema_config: None, alias_schema_configs: &orbital_core_base::collections::IndexMap::default() },
        )
        .expect("inlines");
        let dispatch_of = |name: &str| {
            result.0.iter().find_map(|t| {
                orbital_core_eval::link::linked(t).filter(|td| td.name == name).map(|td| td.dispatch)
            })
        };
        assert_eq!(dispatch_of("ServerModal"), Some(Some(DispatchMode::Server)));
        assert_eq!(dispatch_of("PlainModal"), Some(Some(DispatchMode::Client)));
    }

    #[test]
    fn inline_collision_two_references_no_name_override_errors() {
        // Two references to Modal.traits.ModalRecordModal, neither carrying
        // a `name` override. After A.1 + A.2 each resolves to a trait whose
        // `name` is the upstream `ModalRecordModal`, so they collide on
        // push #2. The inliner must reject with DuplicateTraitName naming
        // the offending trait.
        let ctx = make_modal_ctx();
        let traits = vec![
            modal_ref(None, Some("CartItem")),
            modal_ref(None, Some("CartItem")),
        ];

        let result = inline_traits(
            &traits,
            &ctx,
            "<test>",
            &orbital_core_base::collections::IndexMap::default(),
            &mut Vec::new(),
            ConfigScopes { orbital_config: None, schema_config: None, alias_schema_configs: &orbital_core_base::collections::IndexMap::default() },
        );
        match result {
            Err(InlineError::DuplicateTraitName { name, .. }) => {
                assert_eq!(
                    name, "ModalRecordModal",
                    "DuplicateTraitName must carry the original (collided) trait name"
                );
            }
            other => panic!(
                "expected Err(DuplicateTraitName(\"ModalRecordModal\")), got {:?}",
                other
            ),
        }
    }

    #[test]
    fn inline_collision_two_references_with_distinct_name_overrides_succeeds() {
        // Two references with two DIFFERENT `name` overrides. Post-rename
        // the trait names differ, so no collision: both inlined traits
        // appear in the result with their renamed names AND their
        // linked_entity overrides applied.
        let ctx = make_modal_ctx();
        let traits = vec![
            modal_ref(Some("CartItemAddItem"), Some("CartItem")),
            modal_ref(Some("CartItemEditItem"), Some("CartItem")),
        ];

        let (result, _rename_map, _aux, _pulled, _receivers) = inline_traits(
            &traits,
            &ctx,
            "<test>",
            &orbital_core_base::collections::IndexMap::default(),
            &mut Vec::new(),
            ConfigScopes { orbital_config: None, schema_config: None, alias_schema_configs: &orbital_core_base::collections::IndexMap::default() },
        )
        .expect("two distinct `name` overrides must inline successfully without collision");
        assert_eq!(result.len(), 2, "both references must be inlined");

        let names: Vec<String> = result
            .iter()
            .filter_map(|t| orbital_core_eval::link::linked(t).map(|def| def.name.clone()))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert!(
            names.contains(&"CartItemAddItem"),
            "first override name missing; got {:?}",
            names
        );
        assert!(
            names.contains(&"CartItemEditItem"),
            "second override name missing; got {:?}",
            names
        );

        // And both carry the linked_entity override.
        for t in &result {
            if let Some(def) = orbital_core_eval::link::linked(t) {
                assert_eq!(def.linked_entity.as_deref(), Some("CartItem"));
            }
        }
    }

    #[test]
    fn inline_collision_one_reference_with_name_override_one_without_succeeds() {
        // One reference renames to `CartItemAddItem`; the other has no
        // `name` override and stays as `ModalRecordModal`. Two distinct
        // post-rename names, so no collision.
        let ctx = make_modal_ctx();
        let traits = vec![
            modal_ref(Some("CartItemAddItem"), Some("CartItem")),
            modal_ref(None, Some("CartItem")),
        ];

        let (result, _rename_map, _aux, _pulled, _receivers) = inline_traits(
            &traits,
            &ctx,
            "<test>",
            &orbital_core_base::collections::IndexMap::default(),
            &mut Vec::new(),
            ConfigScopes { orbital_config: None, schema_config: None, alias_schema_configs: &orbital_core_base::collections::IndexMap::default() },
        )
        .expect("one renamed + one not-renamed must succeed (no name collision)");
        assert_eq!(result.len(), 2);

        let names: Vec<String> = result
            .iter()
            .filter_map(|t| orbital_core_eval::link::linked(t).map(|def| def.name.clone()))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert!(names.contains(&"CartItemAddItem"));
        assert!(names.contains(&"ModalRecordModal"));
    }

    #[test]
    fn inline_collision_inline_and_reference_same_name_errors() {
        // A literal `TraitReference::Inline` named `ModalRecordModal` plus
        // a Reference that resolves to a trait of the same name. The
        // collision must be detected even though one half is a literal
        // (not a Reference). This protects molecules that hand-author one
        // trait and import a same-named one accidentally.
        let ctx = make_modal_ctx();
        let traits = vec![
            TraitReference::Inline(Arc::new(make_trait("ModalRecordModal"))),
            modal_ref(None, None),
        ];

        let result = inline_traits(
            &traits,
            &ctx,
            "<test>",
            &orbital_core_base::collections::IndexMap::default(),
            &mut Vec::new(),
            ConfigScopes { orbital_config: None, schema_config: None, alias_schema_configs: &orbital_core_base::collections::IndexMap::default() },
        );
        match result {
            Err(InlineError::DuplicateTraitName { name, .. }) => {
                assert_eq!(name, "ModalRecordModal");
            }
            other => panic!(
                "expected Err(DuplicateTraitName(\"ModalRecordModal\")), got {:?}",
                other
            ),
        }
    }

    // ------------------------------------------------------------------
    // inline_services + ServiceRef::Object — Phase 3.5.G.A.4
    // ------------------------------------------------------------------

    /// Build a minimal REST `ServiceDefinition` so the service-override
    /// tests don't have to hand-construct every field.
    fn make_rest_service(name: &str, base_url: &str) -> ServiceDefinition {
        use orbital_core_base::schema::RestServiceDefInner;
        ServiceDefinition::Rest(RestServiceDefInner {
            name: name.to_string(),
            description: Some("upstream description".to_string()),
            base_url: base_url.to_string(),
            headers: None,
            auth: None,
            timeout: None,
        })
    }

    /// Build an `Orbital` whose only service is the supplied REST
    /// `ServiceDefinition`. Mirrors `make_orbital_with_trait` for services.
    fn make_orbital_with_service(name: &str, service_def: ServiceDefinition) -> Orbital {
        use orbital_core_base::schema::EntityDefinition;
        Orbital {
            spec: false,
            types: None,
            name: name.to_string(),
            uses: None,
            expects: None,
            theme: None,
            services: Some(vec![ServiceRef::Inline(service_def)]),
            entity: EntityRef::Inline(EntityDefinition {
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
                name: format!("{}Entity", name),
                collection: None,
                persistence: None,
                fields: (vec![]).into(),
                instances: None,
                id: None,
                invariants: None,
                indexes: None,
            }),
            auxiliary_entities: None,
            traits: vec![],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            id: None,
            reference: None,
            config: None,
        }
    }

    /// Build an `InlineContext` with one alias `Llm` whose only service is
    /// `LlmService` (REST, with a placeholder upstream baseUrl). Mirrors
    /// `make_modal_ctx` for the service path.
    fn make_llm_service_ctx() -> InlineContext {
        let mut ctx = InlineContext::new();
        let llm_orbital = make_orbital_with_service(
            "Llm",
            make_rest_service("LlmService", "https://upstream.example.com"),
        );
        ctx.add_alias("Llm", &llm_orbital);
        ctx
    }

    /// Helper: build a `ServiceRef::Object` pointing at
    /// `Llm.services.LlmService` with optional override fields.
    fn llm_service_object(
        base_url_override: Option<&str>,
        description_override: Option<&str>,
    ) -> ServiceRef {
        ServiceRef::Object(ServiceRefObject {
            reference: "Llm.services.LlmService".to_string(),
            description: description_override.map(|s| s.to_string()),
            base_url: base_url_override.map(|s| s.to_string()),
            headers: None,
            url: None,
            server_path: None,
        })
    }

    #[test]
    fn inline_service_object_resolves_with_no_overrides() {
        // A `ServiceRef::Object` with no override fields must resolve to
        // the same Inline service that a plain `Reference` string would
        // produce. The resolved service keeps every upstream field
        // unchanged (here: baseUrl + description).
        let ctx = make_llm_service_ctx();
        let services = Some(vec![llm_service_object(None, None)]);

        let result = inline_services(&services, &ctx)
            .expect("ServiceRef::Object with no overrides must resolve cleanly");
        let result = result.expect("Some result expected");
        assert_eq!(result.len(), 1, "exactly one service must be inlined");

        match &result[0] {
            ServiceRef::Inline(ServiceDefinition::Rest(rest)) => {
                assert_eq!(rest.name, "LlmService");
                assert_eq!(
                    rest.base_url, "https://upstream.example.com",
                    "no override → upstream baseUrl preserved"
                );
                assert_eq!(
                    rest.description.as_deref(),
                    Some("upstream description"),
                    "no override → upstream description preserved"
                );
            }
            other => panic!("expected ServiceRef::Inline(Rest), got {:?}", other),
        }
    }

    #[test]
    fn inline_service_object_applies_endpoint_override() {
        // Same context as above, but the Object carries a baseUrl
        // override. After inlining, the resulting Inline service must
        // have the new baseUrl. Description is also overridden to prove
        // the override-application loop covers more than one field.
        let ctx = make_llm_service_ctx();
        let services = Some(vec![llm_service_object(
            Some("https://custom.example.com"),
            Some("custom description"),
        )]);

        let result = inline_services(&services, &ctx)
            .expect("ServiceRef::Object with baseUrl override must resolve");
        let result = result.expect("Some result expected");
        assert_eq!(result.len(), 1);

        match &result[0] {
            ServiceRef::Inline(ServiceDefinition::Rest(rest)) => {
                assert_eq!(rest.name, "LlmService", "name is not overrideable");
                assert_eq!(
                    rest.base_url, "https://custom.example.com",
                    "baseUrl override must replace upstream value"
                );
                assert_eq!(
                    rest.description.as_deref(),
                    Some("custom description"),
                    "description override must replace upstream value"
                );
            }
            other => panic!("expected ServiceRef::Inline(Rest), got {:?}", other),
        }
    }

    #[test]
    fn inline_service_object_with_unknown_alias_errors() {
        // An Object whose `reference` points to an alias that the
        // InlineContext doesn't know must error with `UnknownAlias`,
        // surfaced through `ctx.get_service` → `get_orbital`.
        let ctx = make_llm_service_ctx();
        let services = Some(vec![ServiceRef::Object(ServiceRefObject {
            reference: "NoSuchAlias.services.SomeService".to_string(),
            description: None,
            base_url: None,
            headers: None,
            url: None,
            server_path: None,
        })]);

        let result = inline_services(&services, &ctx);
        match result {
            Err(InlineError::UnknownAlias(alias)) => {
                assert_eq!(
                    alias, "NoSuchAlias",
                    "UnknownAlias must carry the offending alias name"
                );
            }
            other => panic!(
                "expected Err(UnknownAlias(\"NoSuchAlias\")), got {:?}",
                other
            ),
        }
    }

    #[test]
    fn reference_alias_and_name_must_be_pascal_case() {
        for bad in ["lower.traits.Name", "Alias.traits.lower", "Alias.pages.lower", "Alias.orbitals.lower"] {
            let error = parse_reference(bad).expect_err(bad);
            assert!(matches!(error, InlineError::InvalidReference(_)), "{bad}: {error:?}");
            assert_eq!(error.structured_code(), "ORB_GEN_INVALID_REFERENCE");
        }
        assert!(matches!(
            parse_reference("Alias.traits.Name"),
            Ok(ParsedReference::Trait { .. })
        ));
        assert!(matches!(
            parse_reference("Alias.orbitals.Name"),
            Ok(ParsedReference::Orbital { .. })
        ));
    }

    #[test]
    fn inline_service_object_invalid_reference_format_errors() {
        // An Object whose `reference` is not in the
        // `Alias.services.Name` format must surface as InvalidReference.
        // This guards against typos like `Llm.LlmService` (missing the
        // `services` segment).
        let ctx = make_llm_service_ctx();
        let services = Some(vec![ServiceRef::Object(ServiceRefObject {
            reference: "Llm.LlmService".to_string(),
            description: None,
            base_url: None,
            headers: None,
            url: None,
            server_path: None,
        })]);

        let result = inline_services(&services, &ctx);
        assert!(
            matches!(result, Err(InlineError::InvalidReference(_))),
            "expected InvalidReference, got {:?}",
            result
        );
    }

    // ------------------------------------------------------------------
    // inline_entity + EntityRef::Extends — Phase 3.5.G.A.5
    // ------------------------------------------------------------------

    use orbital_core_base::schema::{FieldType, Persistence};

    /// Build a minimal `EntityDefinition` mirroring the upstream
    /// `ModalRecord` shape from the embedded std-modal registry: 5 fields
    /// (id, name, description, status, createdAt) with `runtime`
    /// persistence. The Extends tests use this as the base entity that the
    /// molecule inherits from, so the field counts and names match the
    /// real registry shape that the cart molecule consumes.
    fn make_modal_entity_def() -> EntityDefinition {
        let make_field = |n: &str, t: FieldType| FieldDefinition {
            nullable: None,
            additional_properties: None,
            mock: None,
            merged_from: None,
            name: Some(n.to_string()),
            field_type: t,
            required: None,
            primary_key: None,
            unique: None,
            default: None,
            values: None,
            relation: None,
            items: None,
            properties: None,
            intrinsic: None,
            description: None,
            synonyms: None,
            projected_from: None,
            record: None,
            derived: None,
            update: None,
        };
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
            name: "ModalRecord".to_string(),
            collection: None,
            persistence: Some(Persistence::Runtime),
            fields: (vec![
                make_field("id", FieldType::String),
                make_field("name", FieldType::String),
                make_field("description", FieldType::String),
                make_field("status", FieldType::String),
                make_field("createdAt", FieldType::String),
            ]).into(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        }
    }

    /// Build an `Orbital` whose only entity is the supplied
    /// `EntityDefinition`. Mirrors `make_orbital_with_trait` /
    /// `make_orbital_with_service` for entities so the Extends tests can
    /// stash a base entity in the InlineContext under an alias.
    fn make_orbital_with_entity(name: &str, entity_def: EntityDefinition) -> Orbital {
        Orbital {
            spec: false,
            types: None,
            name: name.to_string(),
            uses: None,
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(entity_def),
            auxiliary_entities: None,
            traits: vec![],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            id: None,
            reference: None,
            config: None,
        }
    }

    /// Build an `InlineContext` with one alias `Modal` whose only entity
    /// is `ModalRecord` (matching the embedded std-modal registry). Mirrors
    /// `make_modal_ctx` and `make_llm_service_ctx` for the entity path.
    fn make_modal_entity_ctx() -> InlineContext {
        let mut ctx = InlineContext::new();
        let modal_orbital = make_orbital_with_entity("Modal", make_modal_entity_def());
        ctx.add_alias("Modal", &modal_orbital);
        ctx
    }

    /// Helper: build a `FieldDefinition` for an extra field, with just a
    /// name and a type. The Extends tests pass these as the molecule's
    /// `fields` array.
    fn make_extra_field(name: &str, ft: FieldType) -> FieldDefinition {
        FieldDefinition {
            nullable: None,
            additional_properties: None,
            mock: None,
            merged_from: None,
            name: Some(name.to_string()),
            field_type: ft,
            required: None,
            primary_key: None,
            unique: None,
            default: None,
            values: None,
            relation: None,
            items: None,
            properties: None,
            intrinsic: None,
            description: None,
            synonyms: None,
            projected_from: None,
            record: None,
            derived: None,
            update: None,
        }
    }

    #[test]
    fn inline_entity_extends_inherits_all_base_fields_when_no_extras() {
        // EntityRef::Extends with no rename and no extra fields must
        // produce an Inline entity equivalent to a bare
        // EntityRef::Reference("Modal.entity") — same name, same fields,
        // same persistence — confirming the no-op path through the
        // override-application loop is byte-faithful.
        let ctx = make_modal_entity_ctx();
        let entity = EntityRef::Extends(EntityRefExtends {
            reference: "Modal.entity".to_string(),
            name: None,
            fields: None,
            persistence: None,
            collection: None,
            extends_id: None,
        });

        let result =
            inline_entity(&entity, &ctx).expect("Extends with no overrides must inline cleanly");

        let inlined = match result {
            EntityRef::Inline(e) => e,
            other => panic!("expected EntityRef::Inline, got {:?}", other),
        };
        assert_eq!(
            inlined.name, "ModalRecord",
            "no rename → upstream entity name preserved"
        );
        assert_eq!(
            inlined.persistence,
            Some(Persistence::Runtime),
            "no persistence override → upstream value preserved"
        );
        assert_eq!(
            inlined.fields.len(),
            5,
            "no extras → all 5 inherited fields preserved"
        );
        let field_names: Vec<&str> = inlined
            .fields
            .iter()
            .filter_map(|f| f.name.as_deref())
            .collect();
        assert_eq!(
            field_names,
            vec!["id", "name", "description", "status", "createdAt"]
        );
    }

    #[test]
    fn inline_entity_extends_renames_when_name_set() {
        // Extends with `name: Some("CartItem")` and no extras must rename
        // the resulting entity to `CartItem` while still preserving every
        // inherited field. This is what molecules do when they want to
        // inherit a base shape but give it a contextual name.
        let ctx = make_modal_entity_ctx();
        let entity = EntityRef::Extends(EntityRefExtends {
            reference: "Modal.entity".to_string(),
            name: Some("CartItem".to_string()),
            fields: None,
            persistence: None,
            collection: None,
            extends_id: None,
        });

        let result = inline_entity(&entity, &ctx).expect("Extends with rename must inline cleanly");

        let inlined = match result {
            EntityRef::Inline(e) => e,
            other => panic!("expected EntityRef::Inline, got {:?}", other),
        };
        assert_eq!(
            inlined.name, "CartItem",
            "name override must rename the entity"
        );
        assert_eq!(
            inlined.fields.len(),
            5,
            "rename without extras → all 5 inherited fields preserved"
        );
    }

    #[test]
    fn inline_entity_extends_appends_extra_fields() {
        // Extends with both a rename AND two extra fields must produce a
        // 7-field entity: the 5 inherited fields followed by the 2
        // molecule fields, in that order. This is the cart molecule case
        // (5 ModalRecord fields + pendingId + lineItemCount).
        let ctx = make_modal_entity_ctx();
        let entity = EntityRef::Extends(EntityRefExtends {
            reference: "Modal.entity".to_string(),
            name: Some("CartItem".to_string()),
            fields: Some(vec![
                make_extra_field("pendingId", FieldType::String),
                make_extra_field("lineItemCount", FieldType::Number),
            ]),
            persistence: None,
            collection: None,
            extends_id: None,
        });

        let result =
            inline_entity(&entity, &ctx).expect("Extends with rename + extras must inline cleanly");

        let inlined = match result {
            EntityRef::Inline(e) => e,
            other => panic!("expected EntityRef::Inline, got {:?}", other),
        };
        assert_eq!(inlined.name, "CartItem");
        assert_eq!(
            inlined.fields.len(),
            7,
            "5 inherited + 2 extras → 7 total fields"
        );

        let field_names: Vec<&str> = inlined
            .fields
            .iter()
            .filter_map(|f| f.name.as_deref())
            .collect();
        // Order: inherited first, then extras (in declaration order).
        assert_eq!(
            field_names,
            vec![
                "id",
                "name",
                "description",
                "status",
                "createdAt",
                "pendingId",
                "lineItemCount",
            ]
        );
    }

    #[test]
    fn inline_entity_extends_extra_fields_override_collisions() {
        // Extends with an extra field whose `name` matches an inherited
        // field (`status`) must produce only ONE field with that name —
        // the molecule's version. This is the "user wins on conflict"
        // contract from the design notes.
        let ctx = make_modal_entity_ctx();
        let entity = EntityRef::Extends(EntityRefExtends {
            reference: "Modal.entity".to_string(),
            name: Some("CartItem".to_string()),
            // Override `status` (inherited) and add a brand new
            // `pendingId`.
            fields: Some(vec![
                make_extra_field("status", FieldType::Number),
                make_extra_field("pendingId", FieldType::String),
            ]),
            persistence: None,
            collection: None,
            extends_id: None,
        });

        let result = inline_entity(&entity, &ctx)
            .expect("Extends with collision-override must inline cleanly");

        let inlined = match result {
            EntityRef::Inline(e) => e,
            other => panic!("expected EntityRef::Inline, got {:?}", other),
        };
        assert_eq!(
            inlined.fields.len(),
            6,
            "5 inherited - 1 collision + 2 extras (1 collision + 1 new) = 6"
        );

        // The inherited `status` field (FieldType::String) must be gone;
        // the molecule's `status` (FieldType::Number) must be the only one.
        let status_fields: Vec<&FieldDefinition> = inlined
            .fields
            .iter()
            .filter(|f| f.name.as_deref() == Some("status"))
            .collect();
        assert_eq!(
            status_fields.len(),
            1,
            "exactly one `status` field must survive (the molecule's override)"
        );
        assert_eq!(
            status_fields[0].field_type,
            FieldType::Number,
            "molecule's `status` (Number) must replace the inherited `status` (String)"
        );

        // The new `pendingId` is present.
        assert!(
            inlined
                .fields
                .iter()
                .any(|f| f.name.as_deref() == Some("pendingId")),
            "molecule's new `pendingId` field must be present"
        );

        // The other 4 inherited fields must still be there in their
        // original positions (relative order preserved).
        let names: Vec<&str> = inlined
            .fields
            .iter()
            .filter_map(|f| f.name.as_deref())
            .collect();
        assert_eq!(
            names,
            vec![
                "id",
                "name",
                "description",
                "createdAt",
                "status",
                "pendingId"
            ],
            "non-colliding inherited fields keep their order; the molecule's \
             override `status` lands at the extras position, not the inherited slot"
        );
    }

    #[test]
    fn inline_entity_extends_unknown_alias_errors() {
        // Extends with a `reference` pointing at an alias the InlineContext
        // doesn't know must surface UnknownAlias via ctx.get_entity →
        // get_orbital. The error must carry the offending alias name.
        let ctx = make_modal_entity_ctx();
        let entity = EntityRef::Extends(EntityRefExtends {
            reference: "NoSuchAlias.entity".to_string(),
            name: None,
            fields: None,
            persistence: None,
            collection: None,
            extends_id: None,
        });

        let result = inline_entity(&entity, &ctx);
        match result {
            Err(InlineError::UnknownAlias(alias)) => {
                assert_eq!(
                    alias, "NoSuchAlias",
                    "UnknownAlias must carry the offending alias name"
                );
            }
            other => panic!(
                "expected Err(UnknownAlias(\"NoSuchAlias\")), got {:?}",
                other
            ),
        }
    }

    #[test]
    fn rewrite_entity_refs_noop_when_no_match() {
        // An expression with no entity references anywhere should be
        // byte-identical after rewrite.
        let mut obj: orbital_core_base::schema::SObject = orbital_core_base::schema::SObject::new();
        obj.insert("type".into(), s("stack"));
        obj.insert("direction".into(), s("vertical"));
        obj.insert(
            "children".into(),
            SExpression::Array(vec![
                SExpression::Array(vec![s("emit"), s("SAVED")].into()),
                s("@payload.data"),
            ].into()),
        );

        let mut expr =
            SExpression::Array(vec![s("render-ui"), s("main"), SExpression::object(obj)].into());
        let snapshot = expr.clone();
        rewrite_entity_refs(&mut expr, "ModalRecord", "ShoppingCart");
        assert_eq!(expr, snapshot);
    }

    #[test]
    fn test_parse_entity_reference() {
        let result = parse_reference("Health.entity").unwrap();
        assert!(matches!(result, ParsedReference::Entity { alias } if alias == "Health"));
    }

    #[test]
    fn test_parse_trait_reference() {
        let result = parse_reference("Health.traits.HealthTrait").unwrap();
        assert!(matches!(
            result,
            ParsedReference::Trait { alias, name } if alias == "Health" && name == "HealthTrait"
        ));
    }

    #[test]
    fn test_parse_page_reference() {
        let result = parse_reference("Health.pages.HealthStatus").unwrap();
        assert!(matches!(
            result,
            ParsedReference::Page { alias, name } if alias == "Health" && name == "HealthStatus"
        ));
    }

    #[test]
    fn test_parse_theme_reference() {
        let result = parse_reference("Ocean.theme").unwrap();
        assert!(matches!(result, ParsedReference::Theme { alias } if alias == "Ocean"));
    }

    #[test]
    fn test_parse_service_reference() {
        let result = parse_reference("Payment.services.Stripe").unwrap();
        assert!(matches!(
            result,
            ParsedReference::Service { alias, name } if alias == "Payment" && name == "Stripe"
        ));
    }

    #[test]
    fn test_parse_invalid_reference() {
        assert!(parse_reference("Health").is_err());
        assert!(parse_reference("Health.invalid").is_err());
        assert!(parse_reference("Health.traits").is_err());
    }

    #[test]
    fn test_inline_player_schema() {
        use crate::phases::parse::parse_file;

        let player_path = fixtures_dir().join("player.orb");
        let mut schema = parse_file(&player_path).unwrap();

        // Verify entity is a reference before inlining
        assert!(schema.orbitals[0].entity.is_reference());
        assert_eq!(
            schema.orbitals[0].entity.as_reference(),
            Some("Health.entity")
        );

        // Inline the schema
        let config = InlineConfig {
            loader_config: LoaderConfig {
                base_path: fixtures_dir(),
                allow_outside_base_path: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let result = inline_schema(&mut schema, &config, Some(&player_path));
        assert!(result.is_ok(), "Inline failed: {:?}", result.err());

        // Verify entity is now inline
        assert!(!schema.orbitals[0].entity.is_reference());
        let entity = schema.orbitals[0].entity.as_inline().unwrap();
        assert_eq!(entity.name, "HealthEntity");

        // Verify traits are inlined
        assert!(!schema.orbitals[0].traits.is_empty());
        if let TraitReference::Inline(trait_def) = &schema.orbitals[0].traits[0] {
            assert_eq!(trait_def.name, "HealthTrait");
        } else {
            panic!("Expected inlined trait");
        }

        // Verify pages are inlined with path override
        let pages = schema.orbitals[0].pages.as_ref().expect("Expected pages");
        assert!(!pages.is_empty());
        if let PageRef::Inline(page_def) = &pages[0] {
            assert_eq!(page_def.name, "HealthStatus");
            // Path should be overridden
            assert_eq!(page_def.path, "/player/:id/health");
        } else {
            panic!("Expected inlined page");
        }
    }

    // ------------------------------------------------------------------
    // Phase 3.5.G.F.3 — Generic identifier-substitution rewriter
    // ------------------------------------------------------------------

    #[test]
    fn rewrite_identifiers_handles_multi_entry_entity_map() {
        // The walker accepts a HashMap with multiple entries; every entry
        // fires independently. `["fetch", "A"]` and `["fetch", "B"]` in the
        // same tree both get rewritten in a single walk.
        let mut entity_subs: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        entity_subs.insert("A".to_string(), "X".to_string());
        entity_subs.insert("B".to_string(), "Y".to_string());

        let mut expr = SExpression::Array(vec![
            SExpression::Array(vec![
                SExpression::String(("fetch".to_string()).into()),
                SExpression::String(("A".to_string()).into()),
            ].into()),
            SExpression::Array(vec![
                SExpression::String(("fetch".to_string()).into()),
                SExpression::String(("B".to_string()).into()),
            ].into()),
        ].into());

        rewrite_identifiers(&mut expr, &entity_subs, &orbital_core_base::collections::IndexMap::default());

        if let SExpression::Array(items) = &expr {
            // Both nested fetch calls were rewritten in one pass.
            if let SExpression::Array(inner) = &items[0] {
                assert_eq!(inner[1], SExpression::String(("X".to_string()).into()));
            }
            if let SExpression::Array(inner) = &items[1] {
                assert_eq!(inner[1], SExpression::String(("Y".to_string()).into()));
            }
        } else {
            panic!("expected outer array");
        }
    }

    #[test]
    fn rewrite_identifiers_rewrites_emit_arrays_via_event_subs() {
        // `["emit", "OPEN"]` is the symmetric event-side counterpart of
        // `["fetch", "EntityName"]`. With OPEN → ADD_ITEM in event_subs,
        // the second element gets substituted.
        let mut event_subs: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        event_subs.insert("OPEN".to_string(), "ADD_ITEM".to_string());

        let mut expr = SExpression::Array(vec![
            SExpression::String(("emit".to_string()).into()),
            SExpression::String(("OPEN".to_string()).into()),
        ].into());

        rewrite_identifiers(&mut expr, &orbital_core_base::collections::IndexMap::default(), &event_subs);

        if let SExpression::Array(items) = &expr {
            assert_eq!(items[1], SExpression::String(("ADD_ITEM".to_string()).into()));
        } else {
            panic!("expected array");
        }
    }

    #[test]
    fn rewrite_identifiers_rewrites_emit_with_payload_tail() {
        // The 3-element `(emit EVENT payload)` shape — what every state
        // machine actually emits when the event carries data. Pre-fix, the
        // rewriter only matched `items.len() == 2` and silently passed
        // `["emit", "FILTER", { value: "" }]` through unchanged, leaving
        // a stale event reference that the validator flagged as
        // ORB_T_EVT_UNDECLARED.
        let mut event_subs: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        event_subs.insert("FILTER".to_string(), "NARROW".to_string());

        let mut payload_obj: orbital_core_base::schema::SObject = orbital_core_base::schema::SObject::new();
        payload_obj.insert("value".into(), SExpression::String(("".to_string()).into()));
        payload_obj.insert("field".into(), SExpression::String(("".to_string()).into()));
        let mut expr = SExpression::Array(vec![
            SExpression::String(("emit".to_string()).into()),
            SExpression::String(("FILTER".to_string()).into()),
            SExpression::object(payload_obj),
        ].into());

        rewrite_identifiers(&mut expr, &orbital_core_base::collections::IndexMap::default(), &event_subs);

        if let SExpression::Array(items) = &expr {
            assert_eq!(items.len(), 3, "payload tail should be preserved");
            assert_eq!(items[1], SExpression::String(("NARROW".to_string()).into()));
            // Payload object is left alone — only the event name in
            // position 1 was a rename target.
            assert!(matches!(items[2], SExpression::Object(_)));
        } else {
            panic!("expected array");
        }
    }

    #[test]
    fn rewrite_identifiers_emit_payload_tail_inner_ref_still_walks() {
        // After the emit-event rewrite we DON'T return — the walk
        // continues into the payload tail. A nested `["fetch", X]` inside
        // the payload should still get entity-rewritten in the same pass.
        let mut entity_subs: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        entity_subs.insert("OldEntity".to_string(), "NewEntity".to_string());
        let mut event_subs: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        event_subs.insert("OPEN".to_string(), "ADD_ITEM".to_string());

        let mut expr = SExpression::Array(vec![
            SExpression::String(("emit".to_string()).into()),
            SExpression::String(("OPEN".to_string()).into()),
            SExpression::Array(vec![
                SExpression::String(("fetch".to_string()).into()),
                SExpression::String(("OldEntity".to_string()).into()),
            ].into()),
        ].into());

        rewrite_identifiers(&mut expr, &entity_subs, &event_subs);

        if let SExpression::Array(items) = &expr {
            assert_eq!(items[1], SExpression::String(("ADD_ITEM".to_string()).into()));
            if let SExpression::Array(inner) = &items[2] {
                assert_eq!(inner[1], SExpression::String(("NewEntity".to_string()).into()));
            } else {
                panic!("expected inner fetch array");
            }
        } else {
            panic!("expected outer array");
        }
    }

    #[test]
    fn rewrite_identifiers_rewrites_render_ui_event_object_value() {
        // Registry-driven rule: when an SExpression::Object has `type: "button"`
        // and the registry declares `"action"` as button's event-valued prop
        // (see PATTERN_EVENT_PROPS in validation::sync::patterns), a string
        // value under "action" that matches an event_subs key gets rewritten.
        // This handles render-ui button event references that live inside
        // object maps rather than `["emit", X]` arrays.
        let mut event_subs: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        event_subs.insert("OPEN".to_string(), "ADD_ITEM".to_string());

        let mut object = orbital_core_base::schema::SObject::new();
        object.insert(
            "type".into(),
            SExpression::String(("button".to_string()).into()),
        );
        object.insert(
            "action".into(),
            SExpression::String(("OPEN".to_string()).into()),
        );
        let mut expr = SExpression::object(object);

        rewrite_identifiers(&mut expr, &orbital_core_base::collections::IndexMap::default(), &event_subs);

        if let SExpression::Object(map) = &expr {
            assert_eq!(
                map.get("action"),
                Some(&SExpression::String(("ADD_ITEM".to_string()).into())),
                "button action= attribute must be substituted"
            );
            // The unrelated "type" entry is untouched.
            assert_eq!(
                map.get("type"),
                Some(&SExpression::String(("button".to_string()).into()))
            );
        } else {
            panic!("expected object");
        }
    }

    #[test]
    fn rewrite_identifiers_does_not_rewrite_event_substring_in_other_strings() {
        // A plain string value whose key is NOT "event" must NOT be
        // rewritten even if it equals an event key. This protects content
        // strings like `{ "type": "typography", "content": "OPEN" }` from
        // accidental substitution.
        let mut event_subs: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        event_subs.insert("OPEN".to_string(), "ADD_ITEM".to_string());

        let mut object = orbital_core_base::schema::SObject::new();
        object.insert(
            "content".into(),
            SExpression::String(("OPEN".to_string()).into()),
        );
        let mut expr = SExpression::object(object);

        rewrite_identifiers(&mut expr, &orbital_core_base::collections::IndexMap::default(), &event_subs);

        if let SExpression::Object(map) = &expr {
            assert_eq!(
                map.get("content"),
                Some(&SExpression::String(("OPEN".to_string()).into())),
                "content strings must NOT be substituted by event_subs"
            );
        }
    }

    fn rewrite_trait_event_fields(
        trait_def: &mut TraitDefinition,
        event_subs: &orbital_core_base::collections::IndexMap<String, String>,
    ) -> Result<Vec<orbital_core_base::schema::instantiate::EventIdRename>, InlineError> {
        let scope = orbital_core_base::schema::instantiate::resolve_event_scope_renames([&*trait_def], event_subs)?;
        orbital_core_base::schema::instantiate::rewrite_trait_event_fields(trait_def, &scope, None)?;
        Ok(scope.renames)
    }

    #[test]
    fn rewrite_trait_event_fields_renames_state_machine_events_and_transitions() {
        use orbital_core_base::schema::{
            EventDefinition, StateDefinition, StateMachine, StringOrArray, TransitionDefinition,
        };
        let mut trait_def = TraitDefinition { use_view: Default::default(), dropped_listens: None,
            dispatch: None,
            effect_row: None,
            type_params: None,
            type_args: None,
            name: "T".to_string(),
            entity_rebindable: None,
            entity_contract: None,
            description: None,
            linked_entity: None,
            emits: None,
            listens: None,
            state_machine: StateMachine {
                states: vec![StateDefinition {
                    name: orbital_core_base::schema::NonEmptyText::lit("closed"),
                    is_initial: Some(true),
                    is_terminal: None,
                    description: None,
                    time_bound_ms: None,
                    holds: None,
                }],
                events: Some(vec![
                    EventDefinition {
                        id: Some("evt_open".to_string()),
                        key: "OPEN".to_string(),
                        name: None,
                        description: None,
                        synonyms: None,
                        tier: None,
                        payload_schema: None,
                        payload_entity: None,
                        payload_spread: None,
                        input: None,
                        listened: None,
                        inbound: None,
                    },
                    EventDefinition {
                        id: Some("evt_close".to_string()),
                        key: "CLOSE".to_string(),
                        name: None,
                        description: None,
                        synonyms: None,
                        tier: None,
                        payload_schema: None,
                        payload_entity: None,
                        payload_spread: None,
                        input: None,
                        listened: None,
                        inbound: None,
                    },
                ]),
                transitions: vec![
                    TransitionDefinition {
                        event_id: Some("evt_open".to_string()),
                        from: StringOrArray::Single("closed".to_string()),
                        to: "open".to_string(),
                        event: "OPEN".to_string(),
                        guard: None,
                        effects: None,
                        ensures: None,
                    },
                    TransitionDefinition {
                        event_id: Some("evt_close".to_string()),
                        from: StringOrArray::Single("open".to_string()),
                        to: "closed".to_string(),
                        event: "CLOSE".to_string(),
                        guard: None,
                        effects: None,
                        ensures: None,
                    },
                ],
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
        };

        let mut event_subs = orbital_core_base::collections::IndexMap::default();
        event_subs.insert("OPEN".to_string(), "ADD_ITEM".to_string());
        event_subs.insert("CLOSE".to_string(), "CANCEL_ADD".to_string());

        rewrite_trait_event_fields(&mut trait_def, &event_subs).expect("stamped trait");

        // StateMachine.events keys are rewritten.
        let event_keys: Vec<&str> = trait_def
            .state_machine
            .events
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| e.key.as_str())
            .collect();
        assert!(event_keys.contains(&"ADD_ITEM"));
        assert!(event_keys.contains(&"CANCEL_ADD"));
        assert!(!event_keys.contains(&"OPEN"));
        assert!(!event_keys.contains(&"CLOSE"));

        // Transition events are rewritten.
        assert_eq!(trait_def.state_machine.transitions[0].event, "ADD_ITEM");
        assert_eq!(trait_def.state_machine.transitions[1].event, "CANCEL_ADD");
    }

    fn stamped_event_trait() -> TraitDefinition {
        from_json_value(&serde_json::json!({
            "name": "T",
            "stateMachine": {
                "states": [
                    { "name": "closed", "isInitial": true },
                    { "name": "open" }
                ],
                "events": [
                    { "key": "OPEN", "id": "evt_open" },
                    { "key": "CLOSE", "id": "evt_close" }
                ],
                "transitions": [
                    { "from": "closed", "to": "open", "event": "OPEN", "eventId": "evt_open" },
                    { "from": "open", "to": "closed", "event": "CLOSE", "eventId": "evt_close" }
                ]
            },
            "emits": [{ "event": "OPEN", "eventId": "evt_open" }],
            "listens": [
                { "event": "PING", "triggers": "OPEN", "triggersId": "evt_open" },
                { "event": "OPEN", "eventId": "evt_open" }
            ]
        }))
        .expect("trait")
    }

    #[test]
    fn rewrite_trait_event_fields_matches_references_by_id_not_name() {
        let mut t = stamped_event_trait();
        t.state_machine.transitions[1].event = "OPEN".to_string();
        let subs: orbital_core_base::collections::IndexMap<String, String> =
            [("OPEN".to_string(), "ADD_ITEM".to_string())].into_iter().collect();
        rewrite_trait_event_fields(&mut t, &subs).expect("stamped trait");
        assert_eq!(t.state_machine.transitions[0].event, "ADD_ITEM");
        assert_eq!(
            t.state_machine.transitions[1].event, "OPEN",
            "a transition whose eventId names another event is not renamed by its name string"
        );
    }

    #[test]
    fn rewrite_trait_event_fields_renamed_event_carries_transitions_emits_listens_by_id() {
        let mut t = stamped_event_trait();
        let subs: orbital_core_base::collections::IndexMap<String, String> =
            [("OPEN".to_string(), "ADD_ITEM".to_string())].into_iter().collect();
        let renames = rewrite_trait_event_fields(&mut t, &subs).expect("stamped trait");
        assert_eq!(
            renames,
            vec![orbital_core_base::schema::instantiate::EventIdRename {
                id: "evt_open".to_string(),
                from: "OPEN".to_string(),
                to: "ADD_ITEM".to_string()
            }]
        );
        let keys: Vec<&str> = t
            .state_machine
            .events
            .iter()
            .flatten()
            .map(|e| e.key.as_str())
            .collect();
        assert_eq!(keys, vec!["ADD_ITEM", "CLOSE"]);
        let ids: Vec<&str> = t
            .state_machine
            .events
            .iter()
            .flatten()
            .filter_map(|e| e.id.as_deref())
            .collect();
        assert_eq!(ids, vec!["evt_open", "evt_close"]);
        assert_eq!(t.state_machine.transitions[0].event, "ADD_ITEM");
        assert_eq!(
            t.state_machine.transitions[0].event_id.as_deref(),
            Some("evt_open")
        );
        assert_eq!(t.state_machine.transitions[1].event, "CLOSE");
        let emits = t.emits.as_ref().expect("emits");
        assert_eq!(emits[0].event, "ADD_ITEM");
        assert_eq!(emits[0].event_id.as_deref(), Some("evt_open"));
        let listens = t.listens.as_ref().expect("listens");
        assert_eq!(listens[0].event, "PING");
        assert_eq!(listens[0].triggers.as_deref(), Some("ADD_ITEM"));
        assert_eq!(listens[0].triggers_id.as_deref(), Some("evt_open"));
        assert_eq!(listens[1].event, "ADD_ITEM");
    }

    #[test]
    fn rewrite_trait_event_fields_unstamped_declaration_is_a_typed_error_not_a_name_match() {
        let mut t = stamped_event_trait();
        t.state_machine.events.as_mut().expect("events")[0].id = None;
        let subs: orbital_core_base::collections::IndexMap<String, String> =
            [("OPEN".to_string(), "ADD_ITEM".to_string())].into_iter().collect();
        let err = rewrite_trait_event_fields(&mut t, &subs).expect_err("unstamped");
        assert_eq!(err.structured_code(), "ORB_ID_UNKNOWN_REF");
        assert_eq!(t.state_machine.transitions[0].event, "OPEN");

        let mut t = stamped_event_trait();
        t.state_machine.transitions[0].event_id = None;
        let err = rewrite_trait_event_fields(&mut t, &subs).expect_err("unstamped ref");
        assert_eq!(err.structured_code(), "ORB_ID_UNKNOWN_REF");
        assert_eq!(t.state_machine.events.as_ref().expect("events")[0].key, "OPEN");
    }

    fn stamped_emit_only_trait() -> TraitDefinition {
        let mut schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "P",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [{
                    "name": "T",
                    "linkedEntity": "E",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "GO", "name": "GO" }],
                        "transitions": [{ "from": "idle", "to": "idle", "event": "GO" }]
                    },
                    "emits": [{ "event": "DONE" }]
                }],
                "pages": []
            }]
        }))
        .expect("schema");
        orbital_core_eval::stamp::ensure_stamped(&mut schema).expect("a fixture trait stamps");
        match schema.orbitals.remove(0).traits.remove(0) {
            TraitReference::Inline(td) => Arc::unwrap_or_clone(td),
            TraitReference::Reference { .. } | TraitReference::Bound { .. } => unreachable!("fixture trait is inline"),
        }
    }

    #[test]
    fn rewrite_trait_event_fields_renames_an_event_the_trait_only_emits() {
        let mut t = stamped_emit_only_trait();
        assert!(t.emits.as_ref().expect("emits")[0].event_id.is_some());
        let subs: orbital_core_base::collections::IndexMap<String, String> =
            [("DONE".to_string(), "FINISHED".to_string())].into_iter().collect();
        let renames = rewrite_trait_event_fields(&mut t, &subs).expect("emit-only rename");
        assert_eq!(renames.len(), 1);
        assert_eq!(t.emits.as_ref().expect("emits")[0].event, "FINISHED");
        assert_eq!(t.state_machine.transitions[0].event, "GO");
    }

    #[test]
    fn control_renaming_a_declared_event_leaves_an_emit_only_event_alone() {
        let mut t = stamped_emit_only_trait();
        let subs: orbital_core_base::collections::IndexMap<String, String> =
            [("GO".to_string(), "START".to_string())].into_iter().collect();
        rewrite_trait_event_fields(&mut t, &subs).expect("declared rename");
        assert_eq!(t.state_machine.transitions[0].event, "START");
        assert_eq!(t.emits.as_ref().expect("emits")[0].event, "DONE");
    }


    #[test]
    fn apply_overrides_to_trait_renames_events_via_events_arg() {
        // End-to-end of the call_args path: build a trait with an OPEN
        // transition + a corresponding event entry, pass an `events` arg
        // renaming OPEN → ADD_ITEM, and confirm both the structured fields
        // and (would-be) SExpression payloads agree.
        use orbital_core_base::schema::{
            EventDefinition, StateDefinition, StateMachine, StringOrArray, TransitionDefinition,
        };
        let mut trait_def = TraitDefinition { use_view: Default::default(), dropped_listens: None,
            dispatch: None,
            effect_row: None,
            type_params: None,
            type_args: None,
            name: "ModalRecordModal".to_string(),
            entity_rebindable: None,
            entity_contract: None,
            description: None,
            linked_entity: Some("ModalRecord".to_string()),
            emits: None,
            listens: None,
            state_machine: StateMachine {
                states: vec![StateDefinition {
                    name: orbital_core_base::schema::NonEmptyText::lit("closed"),
                    is_initial: Some(true),
                    is_terminal: None,
                    description: None,
                    time_bound_ms: None,
                    holds: None,
                }],
                events: Some(vec![EventDefinition {
                    id: Some("evt_open".to_string()),
                    key: "OPEN".to_string(),
                    name: None,
                    description: None,
                    synonyms: None,
                    tier: None,
                    payload_schema: None,
                    payload_entity: None,
                    payload_spread: None,
                    input: None,
                    listened: None,
                    inbound: None,
                }]),
                transitions: vec![TransitionDefinition {
                    event_id: Some("evt_open".to_string()),
                    from: StringOrArray::Single("closed".to_string()),
                    to: "open".to_string(),
                    event: "OPEN".to_string(),
                    guard: None,
                    effects: Some(vec![SExpression::Array(vec![
                        SExpression::String(("emit".to_string()).into()),
                        SExpression::String(("OPEN".to_string()).into()),
                    ].into())]),
                    ensures: None,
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
        };

        let mut events_arg = orbital_core_base::collections::IndexMap::default();
        events_arg.insert("OPEN".to_string(), "ADD_ITEM".to_string());

        apply_overrides_to_trait(
            &mut trait_def,
            &Overrides { events: Some(&events_arg), ..Overrides::new(&orbital_core_base::collections::IndexMap::default()) },
        ).expect("overrides apply");

        // Structured field rewritten.
        assert_eq!(trait_def.state_machine.transitions[0].event, "ADD_ITEM");
        // SExpression `["emit", "OPEN"]` → `["emit", "ADD_ITEM"]`.
        let effects = trait_def.state_machine.transitions[0]
            .effects
            .as_ref()
            .expect("effects present");
        if let SExpression::Array(items) = &effects[0] {
            assert_eq!(items[1], SExpression::String(("ADD_ITEM".to_string()).into()));
        } else {
            panic!("expected effect array");
        }
    }

    // ------------------------------------------------------------------
    // GAP-COMP-11 — linkedEntity rebinding rewrites fetch/persist shapes
    // ------------------------------------------------------------------

    #[test]
    fn rewrite_identifiers_rewrites_fetch_entity_slot() {
        // Atom trait effect: ["fetch", "Source"]. With entity_subs
        // Source → Target, position 1 must be rewritten.
        let mut entity_subs: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        entity_subs.insert("Source".to_string(), "Target".to_string());

        let mut expr = SExpression::Array(vec![s("fetch"), s("Source")].into());
        rewrite_identifiers(&mut expr, &entity_subs, &orbital_core_base::collections::IndexMap::default());

        assert_eq!(expr, SExpression::Array(vec![s("fetch"), s("Target")].into()));
    }

    #[test]
    fn rewrite_identifiers_rewrites_fetch_entity_slot_with_criteria_tail() {
        // ["fetch", "Source", {criteria...}] — the entity slot at index 1
        // is rewritten; the trailing object is untouched (criteria objects
        // don't carry entity names by convention).
        let mut entity_subs: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        entity_subs.insert("Source".to_string(), "Target".to_string());

        let mut criteria = orbital_core_base::schema::SObject::new();
        criteria.insert("limit".into(), SExpression::Number(10.0));

        let mut expr = SExpression::Array(vec![
            s("fetch"),
            s("Source"),
            SExpression::object(criteria.clone()),
        ].into());
        rewrite_identifiers(&mut expr, &entity_subs, &orbital_core_base::collections::IndexMap::default());

        assert_eq!(
            expr,
            SExpression::Array(vec![s("fetch"), s("Target"), SExpression::object(criteria),].into())
        );
    }

    #[test]
    fn rewrite_identifiers_rewrites_persist_create_entity_slot() {
        // ["persist", "create", "Source", {payload}] — index 2 is the entity
        // name and must be rewritten. The payload object is untouched.
        let mut entity_subs: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        entity_subs.insert("Source".to_string(), "Target".to_string());

        let mut payload = orbital_core_base::schema::SObject::new();
        payload.insert("data".into(), s("@payload.data"));

        let mut expr = SExpression::Array(vec![
            s("persist"),
            s("create"),
            s("Source"),
            SExpression::object(payload.clone()),
        ].into());
        rewrite_identifiers(&mut expr, &entity_subs, &orbital_core_base::collections::IndexMap::default());

        assert_eq!(
            expr,
            SExpression::Array(vec![
                s("persist"),
                s("create"),
                s("Target"),
                SExpression::object(payload),
            ].into())
        );
    }

    #[test]
    fn rewrite_identifiers_rewrites_persist_update_and_delete_entity_slot() {
        // update + delete variants share the single-record shape and must
        // rewrite index 2 identically to create.
        let mut entity_subs: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        entity_subs.insert("Source".to_string(), "Target".to_string());

        let mut update = SExpression::Array(vec![s("persist"), s("update"), s("Source")].into());
        rewrite_identifiers(&mut update, &entity_subs, &orbital_core_base::collections::IndexMap::default());
        assert_eq!(
            update,
            SExpression::Array(vec![s("persist"), s("update"), s("Target")].into())
        );

        let mut delete = SExpression::Array(vec![s("persist"), s("delete"), s("Source")].into());
        rewrite_identifiers(&mut delete, &entity_subs, &orbital_core_base::collections::IndexMap::default());
        assert_eq!(
            delete,
            SExpression::Array(vec![s("persist"), s("delete"), s("Target")].into())
        );
    }

    fn persist_row(entity: &str, key: &str) -> SExpression {
        let mut data = orbital_core_base::schema::SObject::new();
        data.insert(key.into(), s("@payload.v"));
        SExpression::Array(vec![
            s("persist"),
            s("upsert"),
            s(entity),
            SExpression::object(data),
        ].into())
    }

    #[test]
    fn field_remap_renames_the_data_keys_of_a_persist_to_the_bound_entity() {
        let subs: orbital_core_base::collections::IndexMap<String, String> = [("value".to_string(), "renamed".to_string())].into_iter().collect();
        let mut expr = persist_row("Final", "value");
        orbital_core_base::schema::instantiate::rewrite_persist_data_keys(&mut expr, &subs, "Final");
        assert_eq!(expr, persist_row("Final", "renamed"));
    }

    #[test]
    fn control_field_remap_keeps_the_data_keys_of_a_persist_to_another_entity() {
        let subs: orbital_core_base::collections::IndexMap<String, String> = [("value".to_string(), "renamed".to_string())].into_iter().collect();
        let mut expr = persist_row("Other", "value");
        orbital_core_base::schema::instantiate::rewrite_persist_data_keys(&mut expr, &subs, "Final");
        assert_eq!(expr, persist_row("Other", "value"));
    }

    #[test]
    fn rewrite_identifiers_does_not_mangle_persist_batch_rows() {
        // ["persist", "batch", [row1, row2]] — index 2 is a rows array,
        // NOT an entity name. The walker must NOT rewrite it as a string
        // substitution, and the rows array must stay structurally intact.
        let mut entity_subs: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        entity_subs.insert("Source".to_string(), "Target".to_string());

        let mut row1 = orbital_core_base::schema::SObject::new();
        row1.insert("name".into(), s("row-1"));
        let mut row2 = orbital_core_base::schema::SObject::new();
        row2.insert("name".into(), s("row-2"));

        let rows = SExpression::Array(vec![
            SExpression::object(row1.clone()),
            SExpression::object(row2.clone()),
        ].into());

        let mut expr = SExpression::Array(vec![s("persist"), s("batch"), rows.clone()].into());
        let snapshot = expr.clone();
        rewrite_identifiers(&mut expr, &entity_subs, &orbital_core_base::collections::IndexMap::default());

        // Batch shape is byte-identical after rewrite — the walker must not
        // touch the rows array.
        assert_eq!(
            expr, snapshot,
            "persist batch rows array must be untouched by entity rewrite"
        );
    }

    #[test]
    fn rewrite_identifiers_rewrites_nested_fetch_inside_render_ui() {
        // Recursion test: ["render-ui", "main", {children: [["fetch",
        // "Source"]]}] — the nested fetch effect must be found and rewritten
        // by the recursive walk.
        let mut entity_subs: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        entity_subs.insert("Source".to_string(), "Target".to_string());

        let mut obj: orbital_core_base::schema::SObject = orbital_core_base::schema::SObject::new();
        obj.insert(
            "children".into(),
            SExpression::Array(vec![SExpression::Array(vec![s("fetch"), s("Source")].into())].into()),
        );

        let mut expr =
            SExpression::Array(vec![s("render-ui"), s("main"), SExpression::object(obj)].into());
        rewrite_identifiers(&mut expr, &entity_subs, &orbital_core_base::collections::IndexMap::default());

        if let SExpression::Array(items) = &expr {
            if let SExpression::Object(map) = &items[2] {
                let children = map.get("children").unwrap();
                assert_eq!(
                    children,
                    &SExpression::Array(vec![SExpression::Array(vec![s("fetch"), s("Target")].into())].into()),
                    "nested fetch inside render-ui children must be rewritten"
                );
            } else {
                panic!("expected object in slot 2");
            }
        } else {
            panic!("expected outer array");
        }
    }

    #[test]
    fn rewrite_identifiers_leaves_unrelated_fetch_entity_untouched() {
        // Negative: ["fetch", "OtherEntity"] where OtherEntity is NOT the
        // from-entity. The walker must leave it as-is.
        let mut entity_subs: orbital_core_base::collections::IndexMap<String, String> = orbital_core_base::collections::IndexMap::default();
        entity_subs.insert("Source".to_string(), "Target".to_string());

        let mut expr = SExpression::Array(vec![s("fetch"), s("OtherEntity")].into());
        let snapshot = expr.clone();
        rewrite_identifiers(&mut expr, &entity_subs, &orbital_core_base::collections::IndexMap::default());

        assert_eq!(
            expr, snapshot,
            "fetch target that isn't the from-entity must be untouched"
        );
    }

    #[test]
    fn apply_overrides_to_trait_rewrites_fetch_and_persist_via_linked_entity() {
        // End-to-end: build a trait whose transitions carry fetch + persist
        // effects targeting the atom's original entity. Call
        // apply_overrides_to_trait with a linked_entity override and assert
        // both effect shapes are rewritten to the new entity.
        use orbital_core_base::schema::{StateMachine, StringOrArray, TransitionDefinition};

        let mut trait_def = TraitDefinition { use_view: Default::default(), dropped_listens: None,
            dispatch: None,
            effect_row: None,
            type_params: None,
            type_args: None,
            name: "SourceSearchTrait".to_string(),
            entity_rebindable: None,
            entity_contract: None,
            description: None,
            linked_entity: Some("Source".to_string()),
            emits: None,
            listens: None,
            state_machine: StateMachine {
                states: vec![],
                events: None,
                transitions: vec![
                    TransitionDefinition {
                        event_id: None,
                        from: StringOrArray::Single("idle".to_string()),
                        to: "loading".to_string(),
                        event: "LOAD".to_string(),
                        guard: None,
                        effects: Some(vec![SExpression::Array(vec![s("fetch"), s("Source")].into())]),
                        ensures: None,
                    },
                    TransitionDefinition {
                        event_id: None,
                        from: StringOrArray::Single("editing".to_string()),
                        to: "saved".to_string(),
                        event: "SAVE".to_string(),
                        guard: None,
                        effects: Some(vec![SExpression::Array(vec![
                            s("persist"),
                            s("create"),
                            s("Source"),
                            s("@payload.data"),
                        ].into())]),
                        ensures: None,
                    },
                ],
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
        };

        let linked = "Target".to_string();
        apply_overrides_to_trait(
            &mut trait_def,
            &Overrides { linked_entity: Some(&linked), ..Overrides::new(&orbital_core_base::collections::IndexMap::default()) },
        ).expect("overrides apply");

        // linked_entity field flipped.
        assert_eq!(trait_def.linked_entity.as_deref(), Some("Target"));

        // Transition 0: fetch effect rewritten.
        let fetch_effect = &trait_def.state_machine.transitions[0]
            .effects
            .as_ref()
            .expect("fetch effects present")[0];
        assert_eq!(
            fetch_effect,
            &SExpression::Array(vec![s("fetch"), s("Target")].into()),
            "fetch effect entity slot must be rewritten by linked_entity override"
        );

        // Transition 1: persist effect rewritten (position 2 only).
        let persist_effect = &trait_def.state_machine.transitions[1]
            .effects
            .as_ref()
            .expect("persist effects present")[0];
        assert_eq!(
            persist_effect,
            &SExpression::Array(vec![
                s("persist"),
                s("create"),
                s("Target"),
                s("@payload.data"),
            ].into()),
            "persist create effect entity slot must be rewritten by linked_entity override"
        );
    }

    // ------------------------------------------------------------------
    // Multi-orbital imported-behavior resolution — trait/page lookups
    // must iterate every orbital in the imported `.orb`, not just
    // orbital 0.
    //
    // Bug fix: previously `inline_orbital` took `loaded.schema.orbitals
    // .first()` when building the context, so any ref like
    // `Alias.traits.X` whose X lived in orbital 1+ of a multi-orbital
    // behavior (e.g. every organism registry) failed to resolve with
    // "Trait 'X' not found in orbital 'Y'". The resolver now stashes
    // every orbital under the alias and `get_trait` / `get_page`
    // iterate them all.
    // ------------------------------------------------------------------

    /// Build a minimal multi-orbital imported behavior with two orbitals,
    /// each carrying exactly one trait. Returns the list of orbitals in
    /// the order (orbital 0, orbital 1). Used to simulate the shape of an
    /// organism registry without touching the loader or disk.
    fn make_multi_orbital_behavior() -> Vec<Orbital> {
        let orb0 = make_orbital_with_trait("ArcadeState", make_trait("ArcadeStateGameflow"));
        let orb1 = make_orbital_with_trait("ArcadeCanvas", make_trait("ArcadeCanvasGameCanvas2d"));
        vec![orb0, orb1]
    }

    #[test]
    fn multi_orbital_trait_ref_resolves_from_orbital_zero() {
        // Trait name `ArcadeStateGameflow` lives in orbital 0 of the
        // imported behavior. The resolver must find it. This case
        // already worked before the fix, but is pinned here so a future
        // regression that "helpfully" skips orbital 0 is caught.
        let mut ctx = InlineContext::new();
        ctx.add_alias_multi(
            "Arcade",
            make_multi_orbital_behavior(),
            "std/behaviors/std-arcade-game".to_string(),
        );

        let trait_ref = ctx
            .get_trait("Arcade", "ArcadeStateGameflow")
            .expect("trait in orbital 0 must resolve");

        match trait_ref {
            TraitReference::Inline(def) => {
                assert_eq!(def.name, "ArcadeStateGameflow");
            }
            other => panic!("expected Inline trait, got {:?}", other),
        }
    }

    #[test]
    fn multi_orbital_trait_ref_resolves_from_orbital_one() {
        // Trait name `ArcadeCanvasGameCanvas2d` lives in orbital 1 of
        // the imported behavior. Before the fix this failed with
        // "Trait 'ArcadeCanvasGameCanvas2d' not found in orbital
        // 'ArcadeState'" because the resolver only searched orbital 0.
        // This is the regression test for the bug this commit fixes.
        let mut ctx = InlineContext::new();
        ctx.add_alias_multi(
            "Arcade",
            make_multi_orbital_behavior(),
            "std/behaviors/std-arcade-game".to_string(),
        );

        let trait_ref = ctx
            .get_trait("Arcade", "ArcadeCanvasGameCanvas2d")
            .expect("trait in orbital 1 must resolve after multi-orbital fix");

        match trait_ref {
            TraitReference::Inline(def) => {
                assert_eq!(def.name, "ArcadeCanvasGameCanvas2d");
            }
            other => panic!("expected Inline trait, got {:?}", other),
        }
    }

    #[test]
    fn multi_orbital_trait_ref_missing_errors_with_behavior_label() {
        // No orbital in the imported behavior declares this trait. The
        // error must (a) use the updated `TraitNotFound` variant and
        // (b) cite the behavior's `from` path (passed as source_label
        // to `add_alias_multi`) rather than just orbital 0's name, so
        // the author knows which imported .orb is missing the symbol.
        let mut ctx = InlineContext::new();
        ctx.add_alias_multi(
            "Arcade",
            make_multi_orbital_behavior(),
            "std/behaviors/std-arcade-game".to_string(),
        );

        let result = ctx.get_trait("Arcade", "DoesNotExist");
        match result {
            Err(InlineError::TraitNotFound(trait_name, source_label)) => {
                assert_eq!(trait_name, "DoesNotExist");
                assert_eq!(
                    source_label, "std/behaviors/std-arcade-game",
                    "error must cite the imported behavior's `from` path, not orbital 0's name"
                );
            }
            other => panic!(
                "expected Err(TraitNotFound(\"DoesNotExist\", \
                 \"std/behaviors/std-arcade-game\")), got {:?}",
                other
            ),
        }
    }

    // ------------------------------------------------------------------
    // V4 id-keyed cross-file resolution (W3c-Rust). `get_trait_by_ref_id`
    // is tried before the name-based `get_trait`; it must resolve the SAME
    // node the name path would, and must disambiguate same-named traits
    // across orbitals that only an id can distinguish. A ref carrying only
    // a name (no id, the pre-V4 shape) must still fall back to `get_trait`
    // unchanged.
    // ------------------------------------------------------------------

    #[test]
    fn get_trait_by_ref_id_resolves_via_id_when_names_collide() {
        // Two orbitals under the same alias declare a trait with the SAME
        // name ("Dup") but distinct ids. The name-based `get_trait` cannot
        // tell them apart (first match wins); `get_trait_by_ref_id` must
        // return the one whose id actually matches.
        let orb0 = make_orbital_with_trait(
            "OrbZero",
            TraitDefinition {
                id: Some("id-zero".to_string()),
                ..make_trait("Dup")
            },
        );
        let orb1 = make_orbital_with_trait(
            "OrbOne",
            TraitDefinition {
                id: Some("id-one".to_string()),
                ..make_trait("Dup")
            },
        );
        let mut ctx = InlineContext::new();
        ctx.add_alias_multi(
            "Import",
            vec![orb0, orb1],
            "std/behaviors/dup-name".to_string(),
        );

        let resolved = ctx
            .get_trait_by_ref_id("Import", "id-one")
            .expect("id match must resolve the orbital-1 trait");
        match resolved {
            TraitReference::Inline(def) => {
                assert_eq!(def.id.as_deref(), Some("id-one"));
            }
            other => panic!("expected Inline trait, got {:?}", other),
        }
    }

    #[test]
    fn get_trait_by_ref_id_none_when_absent_falls_back_to_name() {
        // A trait carrying only a name (no `id` — the pre-V4 shape) is not
        // found by id. The caller falls back to `get_trait` by name, which
        // still resolves it: the id path is strictly additive.
        let orb = make_orbital_with_trait("Orb", make_trait("Legacy"));
        let mut ctx = InlineContext::new();
        ctx.add_alias_multi("Import", vec![orb], "std/behaviors/legacy".to_string());

        assert!(
            ctx.get_trait_by_ref_id("Import", "anything").is_none(),
            "no orbital carries a matching id, so the id path must return None"
        );
        let by_name = ctx
            .get_trait("Import", "Legacy")
            .expect("name-based fallback must still resolve");
        match by_name {
            TraitReference::Inline(def) => assert_eq!(def.name, "Legacy"),
            other => panic!("expected Inline trait, got {:?}", other),
        }
    }

    #[test]
    fn get_entity_for_trait_orbital_prefers_ref_id_over_name() {
        // Mirrors the ambiguous-name scenario above at the entity level:
        // two orbitals both declare a trait named "Dup" (so the name scan
        // alone can't disambiguate), each owning its own entity. Passing
        // the orbital-1 trait's id must return orbital 1's entity, not
        // orbital 0's (which a name-only lookup would return first).
        let orb0 = make_orbital_with_trait(
            "OrbZero",
            TraitDefinition {
                id: Some("id-zero".to_string()),
                ..make_trait("Dup")
            },
        );
        let orb1 = make_orbital_with_trait(
            "OrbOne",
            TraitDefinition {
                id: Some("id-one".to_string()),
                ..make_trait("Dup")
            },
        );
        let orb1_entity_name = match &orb1.entity {
            EntityRef::Inline(e) => e.name.clone(),
            other => panic!("expected Inline entity, got {:?}", other),
        };
        let mut ctx = InlineContext::new();
        ctx.add_alias_multi(
            "Import",
            vec![orb0, orb1],
            "std/behaviors/dup-name".to_string(),
        );

        let by_id = ctx
            .get_entity_for_trait_orbital("Import", "Dup", Some("id-one"))
            .expect("id match must resolve orbital 1's entity");
        assert_eq!(by_id.name, orb1_entity_name);

        // No id given (pre-V4 shape): falls back to the existing name scan,
        // which returns the FIRST match — orbital 0's entity. Pinned here
        // so the fallback path stays unchanged.
        let by_name = ctx
            .get_entity_for_trait_orbital("Import", "Dup", None)
            .expect("name-based fallback must still resolve");
        assert_eq!(by_name.name, "OrbZeroEntity");
    }

    #[test]
    fn multi_orbital_page_ref_resolves_from_orbital_one() {
        // Same coverage as the trait-in-orbital-1 test, but for pages.
        // Pages follow the same code path in the resolver, so this
        // pins the fix for `Alias.pages.X` as well.
        use orbital_core_base::schema::{EntityDefinition, PageDefinition};

        let orb0 = Orbital {
            spec: false,
            types: None,
            name: "ArcadeState".to_string(),
            uses: None,
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(EntityDefinition {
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
                name: "ArcadeState".to_string(),
                collection: None,
                persistence: None,
                fields: (vec![]).into(),
                instances: None,
                id: None,
                invariants: None,
                indexes: None,
            }),
            auxiliary_entities: None,
            traits: vec![],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            id: None,
            reference: None,
            config: None,
        };

        let canvas_page = PageDefinition {
            translation_of: None,
            image: None,
            head: None,
            source_page: None,
            access: None,
            indexing: None,
            title: None,
            description: None,
            name: "ArcadeCanvasPage".to_string(),
            protocol: None,
            address: None,
            address_forwarded_from: Vec::new(),
            path: "/arcade/canvas".to_string(),
            view_type: None,
            primary_entity: None,
            is_initial: None,
            is_not_found: None,
            traits: None,
            sections: None,
            icon: None,
            label: None,
            id: None,
            roles: None,
        };

        let orb1 = Orbital {
            spec: false,
            types: None,
            name: "ArcadeCanvas".to_string(),
            uses: None,
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(EntityDefinition {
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
                name: "ArcadeCanvas".to_string(),
                collection: None,
                persistence: None,
                fields: (vec![]).into(),
                instances: None,
                id: None,
                invariants: None,
                indexes: None,
            }),
            auxiliary_entities: None,
            traits: vec![],
            pages: Some(vec![PageRef::Inline(canvas_page)]),
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            id: None,
            reference: None,
            config: None,
        };

        let mut ctx = InlineContext::new();
        ctx.add_alias_multi(
            "Arcade",
            vec![orb0, orb1],
            "std/behaviors/std-arcade-game".to_string(),
        );

        let page_ref = ctx
            .get_page("Arcade", "ArcadeCanvasPage")
            .expect("page in orbital 1 must resolve after multi-orbital fix");

        match page_ref {
            PageRef::Inline(def) => {
                assert_eq!(def.name, "ArcadeCanvasPage");
                assert_eq!(def.path, "/arcade/canvas");
            }
            other => panic!("expected Inline page, got {:?}", other),
        }
    }

    // ------------------------------------------------------------------
    // merge_imported_entity_fields — GAP-AGB-MOLECULE-ENTITY-CONTRACT
    // ------------------------------------------------------------------

    /// Helper to build a FieldDefinition with just a name and type.
    fn make_field(name: &str, ft: orbital_core_base::schema::FieldType) -> FieldDefinition {
        FieldDefinition {
            nullable: None,
            additional_properties: None,
            mock: None,
            merged_from: None,
            name: Some(name.to_string()),
            field_type: ft,
            required: None,
            primary_key: None,
            unique: None,
            default: None,
            values: None,
            relation: None,
            items: None,
            properties: None,
            intrinsic: None,
            description: None,
            synonyms: None,
            projected_from: None,
            record: None,
            derived: None,
            update: None,
        }
    }

    /// Helper to extract field names from an EntityDefinition.
    fn field_names(entity: &EntityDefinition) -> Vec<String> {
        entity
            .fields
            .iter()
            .filter_map(|f| f.name.clone())
            .collect()
    }

    #[test]
    fn merge_entity_fields_basic_collision_and_addition() {
        // Caller has [id, price], imported has [id, name, pendingId].
        // After merge: [id, price, name, pendingId] — id from caller wins.
        use orbital_core_base::schema::FieldType;

        let mut caller = EntityDefinition {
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
            name: "MyCartItem".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![
                make_field("id", FieldType::String),
                make_field("price", FieldType::Number),
            ]).into(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        };
        let imported = EntityDefinition {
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
            name: "CartItem".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![
                make_field("id", FieldType::String),
                make_field("name", FieldType::String),
                make_field("pendingId", FieldType::String),
            ]).into(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        };

        // Not testing the field-usage narrowing here — assert this test's
        // own referenced set so the collision/addition mechanics still get
        // exercised the same way they did before the gate existed.
        let referenced: HashSet<String> = ["id", "name", "pendingId"]
            .into_iter()
            .map(String::from)
            .collect();
        merge_imported_entity_fields(&mut caller, &imported, false, &HashSet::new(), &referenced);

        let names = field_names(&caller);
        assert_eq!(names, vec!["id", "price", "name", "pendingId"]);
        // Verify caller's original field count + merged fields.
        assert_eq!(caller.fields.len(), 4);
    }

    #[test]
    fn an_expected_entity_shape_takes_the_intrinsic_fields_of_a_composed_atom_and_no_data_field() {
        let mut orbitals: Vec<Orbital> = vec![from_json_value(&serde_json::json!({
            "name": "O",
            "entity": { "name": "Own", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "expects": [{ "kind": "entity", "name": "Post", "shape": [{ "name": "likes", "type": "number" }] }],
            "traits": [],
            "pages": []
        }))
        .expect("orbital")];
        let imported: EntityDefinition = from_json_value(&serde_json::json!({
            "name": "BrowseItem",
            "persistence": "runtime",
            "fields": [
                { "name": "browseTotalCount", "type": "number", "intrinsic": true },
                { "name": "title", "type": "string" }
            ]
        }))
        .expect("entity");
        let referenced: HashSet<String> = ["browseTotalCount", "title"].into_iter().map(String::from).collect();
        assert!(!merge_into_named_entity(&mut orbitals, "Post", &imported, false, &HashSet::new(), &referenced));
        assert!(merge_into_expected_entity_shape(&mut orbitals, "Post", &imported, &referenced));
        let Some(ExpectDeclaration::Entity { shape: Some(shape), .. }) = orbitals[0].expects.as_ref().and_then(|e| e.first()) else {
            panic!("the expectation keeps its shape")
        };
        let names: Vec<_> = shape.iter().filter_map(|f| f.name.as_deref()).collect();
        assert_eq!(names, vec!["likes", "browseTotalCount"], "the intrinsic field joins, the data field does not");
        assert!(!merge_into_expected_entity_shape(&mut orbitals, "Nobody", &imported, &referenced), "control: a name nothing expects");
    }

    #[test]
    fn an_intrinsic_self_relation_joining_an_expected_shape_points_at_the_expected_entity() {
        let mut orbitals: Vec<Orbital> = vec![from_json_value(&serde_json::json!({
            "name": "O",
            "entity": { "name": "Own", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
            "expects": [{ "kind": "entity", "name": "Budget", "shape": [{ "name": "id", "type": "string" }] }],
            "traits": [],
            "pages": []
        }))
        .expect("orbital")];
        let imported: EntityDefinition = from_json_value(&serde_json::json!({
            "name": "BudgetBurn",
            "id": "ent_BURN",
            "persistence": "runtime",
            "fields": [
                { "name": "readRows", "type": "relation", "intrinsic": true,
                  "relation": { "entity": "BudgetBurn", "entityId": "ent_BURN", "cardinality": "many" } },
                { "name": "owners", "type": "relation", "intrinsic": true,
                  "relation": { "entity": "Person", "cardinality": "many" } }
            ]
        }))
        .expect("entity");
        let referenced: HashSet<String> = ["readRows", "owners"].into_iter().map(String::from).collect();
        assert!(merge_into_expected_entity_shape(&mut orbitals, "Budget", &imported, &referenced));
        let Some(ExpectDeclaration::Entity { shape: Some(shape), .. }) = orbitals[0].expects.as_ref().and_then(|e| e.first()) else {
            panic!("the expectation keeps its shape")
        };
        let target = |n: &str| {
            shape.iter().find(|f| f.name.as_deref() == Some(n)).and_then(|f| f.relation.as_ref()).map(|r| (r.entity.clone(), r.entity_id.clone()))
        };
        assert_eq!(target("readRows"), Some(("Budget".to_string(), None)), "the self-relation follows the rebind, with no id");
        assert_eq!(target("owners"), Some(("Person".to_string(), None)), "control: a relation to another entity is untouched");
    }

    #[test]
    fn merge_entity_fields_no_collision() {
        // Caller has [id, title], imported has [description, status].
        // After merge: [id, title, description, status].
        use orbital_core_base::schema::FieldType;

        let mut caller = EntityDefinition {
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
            name: "MyEntity".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![
                make_field("id", FieldType::String),
                make_field("title", FieldType::String),
            ]).into(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        };
        let imported = EntityDefinition {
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
            name: "ImportedEntity".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![
                make_field("description", FieldType::String),
                make_field("status", FieldType::String),
            ]).into(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        };

        let referenced: HashSet<String> = ["description", "status"]
            .into_iter()
            .map(String::from)
            .collect();
        merge_imported_entity_fields(&mut caller, &imported, false, &HashSet::new(), &referenced);

        let names = field_names(&caller);
        assert_eq!(names, vec!["id", "title", "description", "status"]);
    }

    #[test]
    fn merge_entity_fields_full_collision_no_change() {
        // Caller already has all fields the imported entity declares.
        // After merge: no change.
        use orbital_core_base::schema::FieldType;

        let mut caller = EntityDefinition {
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
            name: "MyEntity".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![
                make_field("id", FieldType::String),
                make_field("name", FieldType::String),
                make_field("description", FieldType::String),
                make_field("status", FieldType::String),
                make_field("createdAt", FieldType::String),
                make_field("pendingId", FieldType::String),
            ]).into(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        };
        let imported = EntityDefinition {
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
            name: "ImportedEntity".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![
                make_field("id", FieldType::String),
                make_field("name", FieldType::String),
                make_field("description", FieldType::String),
                make_field("status", FieldType::String),
                make_field("createdAt", FieldType::String),
                make_field("pendingId", FieldType::String),
            ]).into(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        };

        // Every imported field is treated as referenced — this test is about
        // the name-collision short-circuit, not the usage gate.
        let referenced: HashSet<String> = [
            "id",
            "name",
            "description",
            "status",
            "createdAt",
            "pendingId",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        merge_imported_entity_fields(&mut caller, &imported, false, &HashSet::new(), &referenced);

        let names = field_names(&caller);
        assert_eq!(
            names,
            vec![
                "id",
                "name",
                "description",
                "status",
                "createdAt",
                "pendingId"
            ]
        );
        assert_eq!(caller.fields.len(), 6, "no fields should be added");
    }

    #[test]
    fn merge_entity_fields_multiple_imports() {
        // Caller uses std-browse AND std-modal; each contributes different fields.
        use orbital_core_base::schema::FieldType;

        let mut caller = EntityDefinition {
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
            name: "MyEntity".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![make_field("id", FieldType::String)]).into(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        };
        let import_browse = EntityDefinition {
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
            name: "BrowseRecord".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![
                make_field("id", FieldType::String),
                make_field("name", FieldType::String),
                make_field("status", FieldType::String),
            ]).into(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        };
        let import_modal = EntityDefinition {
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
            name: "ModalRecord".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![
                make_field("id", FieldType::String),
                make_field("pendingId", FieldType::String),
                make_field("description", FieldType::String),
            ]).into(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        };

        // First import adds name, status.
        let browse_referenced: HashSet<String> =
            ["name", "status"].into_iter().map(String::from).collect();
        merge_imported_entity_fields(
            &mut caller,
            &import_browse,
            false,
            &HashSet::new(),
            &browse_referenced,
        );
        // Second import adds pendingId, description (id already present).
        let modal_referenced: HashSet<String> = ["pendingId", "description"]
            .into_iter()
            .map(String::from)
            .collect();
        merge_imported_entity_fields(
            &mut caller,
            &import_modal,
            false,
            &HashSet::new(),
            &modal_referenced,
        );

        let names = field_names(&caller);
        assert_eq!(
            names,
            vec!["id", "name", "status", "pendingId", "description"]
        );
    }

    #[test]
    fn merge_entity_fields_no_uses_no_change() {
        // Standalone orbital with no imports — entity unchanged.
        use orbital_core_base::schema::FieldType;

        let caller = EntityDefinition {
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
            name: "MyEntity".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![
                make_field("id", FieldType::String),
                make_field("title", FieldType::String),
            ]).into(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        };
        let original_len = caller.fields.len();

        // No imports to merge from — just confirm nothing changes.
        let names_before = field_names(&caller);
        // (In the real flow, if there are no uses, the merge loop is never entered.)
        assert_eq!(caller.fields.len(), original_len);
        assert_eq!(field_names(&caller), names_before);
    }

    #[test]
    fn merge_entity_fields_self_relation_retargets_id_with_name() {
        // Caller (rebind target) has its own stamped id; imported entity has a
        // self-relational field (e.g. ThreadPost.replies : [ThreadPost]) whose
        // relation must be retargeted to the caller BOTH by name and by id — a
        // dual-carry mismatch (ORB_ID_NAME_MISMATCH) fires if the id sibling is
        // left pointing at the imported entity's own ledger row.
        use orbital_core_base::schema::{Cardinality, FieldType, RelationDefinition};

        let mut caller = EntityDefinition {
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
            name: "Ticket".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![make_field("id", FieldType::String)]).into(),
            instances: None,
            id: Some("ent_CALLER_TICKET".to_string()),
            invariants: None,
            indexes: None,
        };

        let mut replies_field = make_field("replies", FieldType::Relation);
        replies_field.relation = Some(Box::new(RelationDefinition {
            entity: "ThreadPost".to_string(),
            entity_id: Some("ent_IMPORTED_THREADPOST".to_string()),
            cardinality: Some(Cardinality::Many),
            on_delete: None,
            display: None,
        }));
        let imported = EntityDefinition {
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
            name: "ThreadPost".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![make_field("id", FieldType::String), replies_field]).into(),
            instances: None,
            id: Some("ent_IMPORTED_THREADPOST".to_string()),
            invariants: None,
            indexes: None,
        };

        let referenced: HashSet<String> = ["replies"].into_iter().map(String::from).collect();
        merge_imported_entity_fields(&mut caller, &imported, false, &HashSet::new(), &referenced);

        let merged = caller
            .fields
            .iter()
            .find(|f| f.name.as_deref() == Some("replies"))
            .expect("replies field must be merged onto the caller entity");
        let rel = merged
            .relation
            .as_ref()
            .expect("merged replies field must keep its relation");

        assert_eq!(
            rel.entity, "Ticket",
            "relation name must retarget to the caller entity"
        );
        assert_eq!(
            rel.entity_id.as_deref(),
            Some("ent_CALLER_TICKET"),
            "relation id must move together with the name to the caller entity's own id"
        );
        assert_ne!(
            rel.entity_id.as_deref(),
            Some("ent_IMPORTED_THREADPOST"),
            "the imported source entity's id must not survive the retarget"
        );
    }

    #[test]
    fn merge_entity_fields_stamps_merged_from_on_added_fields_only() {
        // Host `ChatMessage { content! }` rebinds std-browse's `BrowseItem
        // { name! }` onto it (explicit rebind: intrinsic_only = false, the
        // long-standing full-field-set merge). The merged `name` field must
        // carry `merged_from == Some("BrowseItem")` — its `required: true`
        // is BrowseItem's own write contract, never ChatMessage's — while
        // `content`, authored by the host itself, must carry `merged_from
        // == None` even though it was already present before the merge ran.
        use orbital_core_base::schema::FieldType;

        let mut content_field = make_field("content", FieldType::String);
        content_field.required = Some(true);
        let mut caller = EntityDefinition {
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
            name: "ChatMessage".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![content_field]).into(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        };

        let mut name_field = make_field("name", FieldType::String);
        name_field.required = Some(true);
        let imported = EntityDefinition {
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
            name: "BrowseItem".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![name_field]).into(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        };

        let referenced: HashSet<String> = ["name"].into_iter().map(String::from).collect();
        merge_imported_entity_fields(&mut caller, &imported, false, &HashSet::new(), &referenced);

        let content = caller
            .fields
            .iter()
            .find(|f| f.name.as_deref() == Some("content"))
            .expect("host-authored content field must survive the merge");
        assert_eq!(
            content.merged_from, None,
            "a host-declared field must never carry merged_from"
        );

        let name = caller
            .fields
            .iter()
            .find(|f| f.name.as_deref() == Some("name"))
            .expect("imported name field must be merged onto the host");
        assert_eq!(
            name.merged_from,
            Some("BrowseItem".to_string()),
            "a field ADDED by the rebind merge must carry the imported entity's name"
        );
    }

    #[test]
    fn get_entity_for_trait_orbital_finds_correct_orbital() {
        // Multi-orbital import: trait lives in orbital 1, its entity should
        // be returned (not orbital 0's entity).
        use orbital_core_base::schema::FieldType;

        let orb0 = Orbital {
            spec: false,
            types: None,
            name: "StateOrbital".to_string(),
            uses: None,
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(EntityDefinition {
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
                name: "StateEntity".to_string(),
                collection: None,
                persistence: None,
                fields: (vec![make_field("stateField", FieldType::String)]).into(),
                instances: None,
                id: None,
                invariants: None,
                indexes: None,
            }),
            auxiliary_entities: None,
            traits: vec![TraitReference::Inline(Arc::new(make_trait("StateTrait")))],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            id: None,
            reference: None,
            config: None,
        };

        let orb1 = Orbital {
            spec: false,
            types: None,
            name: "ActionOrbital".to_string(),
            uses: None,
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(EntityDefinition {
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
                name: "ActionEntity".to_string(),
                collection: None,
                persistence: None,
                fields: (vec![
                    make_field("actionField", FieldType::String),
                    make_field("pendingId", FieldType::String),
                ]).into(),
                instances: None,
                id: None,
                invariants: None,
                indexes: None,
            }),
            auxiliary_entities: None,
            traits: vec![TraitReference::Inline(Arc::new(make_trait("ActionTrait")))],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            id: None,
            reference: None,
            config: None,
        };

        let mut ctx = InlineContext::new();
        ctx.add_alias_multi(
            "Import",
            vec![orb0, orb1],
            "std/behaviors/test-import".to_string(),
        );

        // Asking for ActionTrait's orbital should return ActionEntity.
        let entity = ctx
            .get_entity_for_trait_orbital("Import", "ActionTrait", None)
            .expect("should find entity for ActionTrait's orbital");
        assert_eq!(entity.name, "ActionEntity");
        assert_eq!(field_names(&entity), vec!["actionField", "pendingId"]);

        // Asking for StateTrait's orbital should return StateEntity.
        let entity = ctx
            .get_entity_for_trait_orbital("Import", "StateTrait", None)
            .expect("should find entity for StateTrait's orbital");
        assert_eq!(entity.name, "StateEntity");
        assert_eq!(field_names(&entity), vec!["stateField"]);

        // Asking for a non-existent trait should return None.
        assert!(ctx
            .get_entity_for_trait_orbital("Import", "NoSuchTrait", None)
            .is_none());
    }

    // ------------------------------------------------------------------
    // PendingMerge — call-site `fields { <old>: <new> }` rename must not
    // resurrect the renamed-away OLD field name (riya-level-sine.lolo's
    // `SinePickup = Pickup.traits.Pickup -> RiyaSineState { fields { pickups:
    // stars } }` corpus case, ORB_E_MERGED_FIELD_UNREFERENCED).
    // ------------------------------------------------------------------

    /// Writes a minimal imported atom — one entity `PickupData` with fields
    /// `id`/`pickups`, one trait `Pickup` bound to it whose only transition
    /// writes `@entity.pickups` — to `<dir>/pickup.orb` so `inline_schema`'s
    /// real `ExternalOrbitalLoader` can load it via a genuine `uses`. This
    /// exercises the actual `PendingMerge` code path (not just
    /// `merge_imported_entity_fields` in isolation), since the bug lived in
    /// what `referenced_fields` the pending-merge loop hands that fn.
    fn write_pickup_atom(dir: &std::path::Path) {
        let pickup_orb = r#"{
            "name": "PickupModule",
            "version": "1.0.0",
            "orbitals": [
                {
                    "name": "PickupOrbital",
                    "entity": {
                        "name": "PickupData",
                        "fields": [
                            { "name": "id", "type": "string" },
                            { "name": "pickups", "type": "string" }
                        ]
                    },
                    "traits": [
                        {
                            "name": "Pickup",
                            "linkedEntity": "PickupData",
                            "stateMachine": {
                                "states": [ { "name": "active", "isInitial": true } ],
                                "events": [],
                                "transitions": [
                                    {
                                        "from": "active",
                                        "to": "active",
                                        "event": "INIT",
                                        "effects": [ ["set", "@entity.pickups", "seed"] ]
                                    }
                                ]
                            }
                        }
                    ]
                }
            ],
            "ledger": { "schemaVersion": 1, "entries": {} }
        }"#;
        std::fs::write(dir.join("pickup.orb"), pickup_orb).expect("write pickup.orb");
    }

    /// Builds the consumer schema: one orbital with primary entity
    /// `HostEntity` (`id`, `stars`), composing `Pickup.traits.Pickup ->
    /// HostEntity` with an optional call-site `fields` rename.
    fn pickup_consumer_schema(field_rename: Option<orbital_core_base::collections::IndexMap<orbital_core_base::schema::NonEmptyText, orbital_core_base::schema::NonEmptyText>>) -> OrbitalSchema {
        let host_entity = EntityDefinition {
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
            name: "HostEntity".to_string(),
            collection: None,
            persistence: None,
            fields: (vec![
                make_field("id", FieldType::String),
                make_field("stars", FieldType::String),
            ]).into(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        };
        let trait_ref = TraitReference::Reference {
            reference: Some("Pickup.traits.Pickup".to_string()),
            ref_id: None,
            binding: Box::new(TraitBinding {
                linked_entity: Some("HostEntity".to_string()),
                fields: field_rename,
                ..Default::default()
            }),
        };
        let consumer_orbital = Orbital {
            spec: false,
            types: None,
            name: "ConsumerOrbital".to_string(),
            id: None,
            uses: Some(vec![orbital_core_base::schema::UseDeclaration {
                lazy: None,
                from: orbital_core_base::schema::NonEmptyText::lit("./pickup.orb"),
                alias: orbital_core_base::schema::NonEmptyText::lit("Pickup"),
                config: None,
            }]),
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(host_entity),
            auxiliary_entities: None,
            traits: vec![trait_ref],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            reference: None,
            config: None,
        };
        OrbitalSchema {
            type_contract_version: None,
            resolved: None,            types: None,
            store: None,
            theme_definitions: None,
            themes: None,
            site: None,
            public_dir: None,
            locales: None,
            format_locale: None,
            currency: None,
            sign_up: false,
            messages: None,
            lazy_pages: None,
            theme: None,
            name: "ConsumerModule".to_string(),
            version: None,
            description: None,
            orbitals: vec![consumer_orbital],
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            trace: None,
            schema_version: None,
            config: None,
    egress: None,
    inbound: None,
    hosts: None,
    os_grants: None,
    deployment: None,
        }
    }

    fn pickup_schema_with_uses(uses: &[(&str, &str)]) -> OrbitalSchema {
        let mut schema = pickup_consumer_schema(None);
        schema.orbitals[0].uses = Some(
            uses.iter()
                .map(|(alias, from)| orbital_core_base::schema::UseDeclaration {
                    lazy: None,
                    from: orbital_core_base::schema::NonEmptyText::new(from.to_string()).expect("from"),
                    alias: orbital_core_base::schema::NonEmptyText::new(alias.to_string()).expect("alias"),
                    config: None,
                })
                .collect(),
        );
        schema
    }

    fn inline_pickup(schema: &mut OrbitalSchema, dir: &std::path::Path) -> Result<(), InlineError> {
        let config = InlineConfig {
            loader_config: LoaderConfig {
                base_path: dir.to_path_buf(),
                ..Default::default()
            },
            skip_inline: false,
            session: None,
        };
        inline_schema(schema, &config, None)
    }

    /// An organism whose orbitals share an entity: `OwnerOrbital` owns `Note` (aux,
    /// `id` only); `UserOrbital`'s trait writes `Note.body` through an atom.
    fn write_shared_entity_organism(dir: &std::path::Path) {
        let atom = serde_json::json!({"name": "NoteAtom", "orbitals": [{"name": "NoteOrbital",
            "entity": {"name": "Note", "persistence": "runtime", "fields": [
                {"name": "id", "type": "string", "required": true}, {"name": "body", "type": "string"}]},
            "traits": [{"name": "NoteKeeper", "linkedEntity": "Note", "stateMachine": {
                "states": [{"name": "idle", "isInitial": true}], "events": [{"key": "WRITE"}],
                "transitions": [{"from": "idle", "to": "idle", "event": "WRITE", "effects": [["set", "@entity.body", "x"]]}]}}],
            "pages": []}]});
        let org = serde_json::json!({"name": "Org", "orbitals": [
            {"name": "OwnerOrbital",
             "entity": {"name": "Owner", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}]},
             "auxiliaryEntities": [{"name": "Note", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}]}],
             "traits": [], "pages": []},
            {"name": "UserOrbital", "uses": [{"from": "./atom.orb", "as": "Atom"}],
             "entity": {"name": "UserView", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}]},
             "traits": [{"ref": "Atom.traits.NoteKeeper", "linkedEntity": "Note"}], "pages": []}]});
        std::fs::write(dir.join("atom.orb"), atom.to_string()).expect("atom.orb");
        std::fs::write(dir.join("org.orb"), org.to_string()).expect("org.orb");
    }

    fn shared_entity_consumer(user_entities: serde_json::Value) -> OrbitalSchema {
        let import = |name: &str, upstream: &str, entity: &str, entities: serde_json::Value| {
            let mut reference =
                serde_json::json!({"ref": format!("Org.orbitals.{upstream}"), "entity": entity});
            if !entities.is_null() {
                reference["entities"] = entities;
            }
            serde_json::json!({"name": name, "uses": [{"from": "./org.orb", "as": "Org"}],
                "entity": format!("Org.orbitals.{upstream}.entity"), "traits": [], "pages": [], "reference": reference})
        };
        from_json_value(&serde_json::json!({"name": "Consumer", "orbitals": [
            import("Owner", "OwnerOrbital", "Owner", serde_json::Value::Null),
            import("User", "UserOrbital", "UserView", user_entities)]}))
        .expect("consumer schema")
    }

    fn aux_fields(schema: &OrbitalSchema, orbital: &str, entity: &str) -> Vec<String> {
        let o = schema
            .orbitals
            .iter()
            .find(|o| o.name == orbital)
            .expect("orbital");
        o.auxiliary_entities
            .iter()
            .flatten()
            .find_map(|e| match e {
                EntityRef::Inline(def) if def.name == entity => {
                    Some(def.fields.iter().filter_map(|f| f.name.clone()).collect())
                }
                _ => None,
            })
            .unwrap_or_default()
    }

    fn linked_entities(schema: &OrbitalSchema, orbital: &str) -> Vec<String> {
        let o = schema
            .orbitals
            .iter()
            .find(|o| o.name == orbital)
            .expect("orbital");
        o.traits
            .iter()
            .filter_map(|t| match t {
                TraitReference::Inline(td) => td.linked_entity.clone(),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_retargeted_shared_entity_carries_the_fields_the_importing_traits_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_shared_entity_organism(dir.path());
        let mut schema = shared_entity_consumer(serde_json::json!({"Note": "OwnerNote"}));
        inline_pickup(&mut schema, dir.path()).expect("inlines");
        assert!(
            linked_entities(&schema, "User").contains(&"OwnerNote".to_string()),
            "{:?}",
            linked_entities(&schema, "User")
        );
        assert!(
            aux_fields(&schema, "Owner", "OwnerNote").contains(&"body".to_string()),
            "{:?}",
            aux_fields(&schema, "Owner", "OwnerNote")
        );
    }

    /// `write_shared_entity_organism`, but the owner's `Note` declares `role: string` and the atom's `Note` declares
    /// `role` as a number; the atom's trait writes `written`.
    fn write_disagreeing_entity_organism(dir: &std::path::Path, written: &str) {
        let atom = serde_json::json!({"name": "NoteAtom", "orbitals": [{"name": "NoteOrbital",
            "entity": {"name": "Note", "persistence": "runtime", "fields": [
                {"name": "id", "type": "string", "required": true}, {"name": "body", "type": "string"},
                {"name": "role", "type": "number"}]},
            "traits": [{"name": "NoteKeeper", "linkedEntity": "Note", "stateMachine": {
                "states": [{"name": "idle", "isInitial": true}], "events": [{"key": "WRITE"}],
                "transitions": [{"from": "idle", "to": "idle", "event": "WRITE", "effects": [["set", format!("@entity.{written}"), "x"]]}]}}],
            "pages": []}]});
        let note_owner = serde_json::json!({"name": "Note", "persistence": "runtime", "fields": [
            {"name": "id", "type": "string", "required": true}, {"name": "role", "type": "string"}]});
        let org = serde_json::json!({"name": "Org", "orbitals": [
            {"name": "OwnerOrbital",
             "entity": {"name": "Owner", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}]},
             "auxiliaryEntities": [note_owner],
             "traits": [], "pages": []},
            {"name": "UserOrbital", "uses": [{"from": "./atom.orb", "as": "Atom"}],
             "entity": {"name": "UserView", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}]},
             "traits": [{"ref": "Atom.traits.NoteKeeper", "linkedEntity": "Note"}], "pages": []}]});
        std::fs::write(dir.join("atom.orb"), atom.to_string()).expect("atom.orb");
        std::fs::write(dir.join("org.orb"), org.to_string()).expect("org.orb");
    }

    #[test]
    fn a_retarget_carries_only_read_fields_so_an_unread_disagreeing_field_does_not_join_the_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_disagreeing_entity_organism(dir.path(), "body");
        let mut schema = shared_entity_consumer(serde_json::json!({"Note": "OwnerNote"}));
        inline_pickup(&mut schema, dir.path()).expect("an unread disagreeing field must not be refused");
        let fields = aux_fields(&schema, "Owner", "OwnerNote");
        assert!(fields.contains(&"body".to_string()), "{fields:?}");
        let o = schema.orbitals.iter().find(|o| o.name == "Owner").expect("orbital");
        let role = o.auxiliary_entities.iter().flatten().find_map(|e| match e {
            EntityRef::Inline(def) if def.name == "OwnerNote" => {
                def.fields.iter().find(|f| f.name.as_deref() == Some("role")).map(|f| f.values.clone())
            }
            _ => None,
        });
        assert_eq!(role, Some(None), "the target keeps its own string role, no enum joined it");
    }

    #[test]
    fn control_a_retarget_whose_trait_writes_the_disagreeing_field_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_disagreeing_entity_organism(dir.path(), "role");
        let mut schema = shared_entity_consumer(serde_json::json!({"Note": "OwnerNote"}));
        let err = inline_pickup(&mut schema, dir.path()).expect_err("a read disagreeing field must be refused");
        assert_eq!(err.structured_code(), "ORB_O_ENTITY_FIELD_DISAGREES", "{err}");
    }

    /// `write_disagreeing_entity_organism` with the atom trait's WRITE effects given whole.
    fn write_disagreeing_entity_organism_with(dir: &std::path::Path, effects: serde_json::Value) {
        write_disagreeing_entity_organism(dir, "body");
        let atom_path = dir.join("atom.orb");
        let mut atom: serde_json::Value =
            orbital_core_base::json_value::from_json_str(&std::fs::read_to_string(&atom_path).expect("atom.orb")).expect("atom json");
        atom["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"] = effects;
        std::fs::write(&atom_path, atom.to_string()).expect("atom.orb");
    }

    #[test]
    fn a_retarget_whose_trait_only_reads_the_disagreeing_field_is_accepted() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_disagreeing_entity_organism_with(
            dir.path(),
            serde_json::json!([["render-ui", "main", {"type": "typography", "content": "@entity.role"}]]),
        );
        let mut schema = shared_entity_consumer(serde_json::json!({"Note": "OwnerNote"}));
        inline_pickup(&mut schema, dir.path()).expect("a field the composed trait only reads cannot carry a refused value");
    }

    #[test]
    fn control_a_retarget_whose_trait_persists_the_whole_row_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_disagreeing_entity_organism_with(
            dir.path(),
            serde_json::json!([
                ["render-ui", "main", {"type": "typography", "content": "@entity.role"}],
                ["persist", "update", "Note", "@payload.data"]
            ]),
        );
        let mut schema = shared_entity_consumer(serde_json::json!({"Note": "OwnerNote"}));
        let err = inline_pickup(&mut schema, dir.path()).expect_err("a whole-row persist writes the disagreeing field");
        assert_eq!(err.structured_code(), "ORB_O_ENTITY_FIELD_DISAGREES", "{err}");
    }

    #[test]
    fn control_without_a_retarget_the_import_keeps_its_own_copy() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_shared_entity_organism(dir.path());
        let mut schema = shared_entity_consumer(serde_json::Value::Null);
        inline_pickup(&mut schema, dir.path()).expect("inlines");
        assert!(
            linked_entities(&schema, "User").contains(&"UserNote".to_string()),
            "{:?}",
            linked_entities(&schema, "User")
        );
    }

    fn diagnose(
        schema: &mut OrbitalSchema,
        dir: &std::path::Path,
    ) -> Vec<orbital::OrbitalRefDiagnostic> {
        let config = InlineConfig {
            loader_config: LoaderConfig {
                base_path: dir.to_path_buf(),
                ..Default::default()
            },
            skip_inline: false,
            session: None,
        };
        let mut orbital_ref = Vec::new();
        inline_schema_with_orbital_diagnostics(
            schema,
            &config,
            None,
            &mut orbital_ref,
            &mut Vec::new(),
        )
        .expect("inlines");
        orbital_ref
    }

    fn import_of(
        name: &str,
        alias: &str,
        from: &str,
        upstream: &str,
        entity: &str,
        entities: serde_json::Value,
    ) -> serde_json::Value {
        let mut reference =
            serde_json::json!({"ref": format!("{alias}.orbitals.{upstream}"), "entity": entity});
        if !entities.is_null() {
            reference["entities"] = entities;
        }
        serde_json::json!({"name": name, "uses": [{"from": from, "as": alias}],
            "entity": format!("{alias}.orbitals.{upstream}.entity"), "traits": [], "pages": [], "reference": reference})
    }

    /// `base.orb`: `PersonOrbital` owns `Person`; `ChatOrbital`'s trait links it.
    /// `solution.orb` imports both, naming `Person` `Customer` and retargeting the chat onto it.
    fn write_nested_import_solution(dir: &std::path::Path, chat_entities: serde_json::Value) {
        let base = serde_json::json!({"name": "Base", "orbitals": [
            {"name": "PersonOrbital",
             "entity": {"name": "Person", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}]},
             "traits": [], "pages": []},
            {"name": "ChatOrbital",
             "entity": {"name": "Chat", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}]},
             "auxiliaryEntities": [{"name": "Person", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}]}],
             "traits": [{"name": "ChatWho", "linkedEntity": "Person", "stateMachine": {
                "states": [{"name": "idle", "isInitial": true}], "events": [{"key": "INIT"}],
                "transitions": [{"from": "idle", "to": "idle", "event": "INIT", "effects": []}]}}],
             "pages": []}]});
        let solution = serde_json::json!({"name": "Solution", "orbitals": [
            import_of("Account", "Base", "./base.orb", "PersonOrbital", "Customer", serde_json::Value::Null),
            import_of("Chat", "Base", "./base.orb", "ChatOrbital", "Chat", chat_entities)]});
        std::fs::write(dir.join("base.orb"), base.to_string()).expect("base.orb");
        std::fs::write(dir.join("solution.orb"), solution.to_string()).expect("solution.orb");
    }

    fn nested_consumer() -> OrbitalSchema {
        from_json_value(&serde_json::json!({"name": "Consumer", "orbitals": [
            import_of("Account", "Sol", "./solution.orb", "Account", "Customer", serde_json::Value::Null),
            import_of("Chat", "Sol", "./solution.orb", "Chat", "Chat", serde_json::json!({"Customer": "Customer"}))]}))
        .expect("consumer schema")
    }

    #[test]
    fn an_imported_programs_own_retarget_resolves_against_its_own_sibling_imports() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_nested_import_solution(dir.path(), serde_json::json!({"Person": "Customer"}));
        let mut schema = nested_consumer();
        diagnose(&mut schema, dir.path());
        assert!(
            linked_entities(&schema, "Chat").contains(&"Customer".to_string()),
            "{:?}",
            linked_entities(&schema, "Chat")
        );
    }

    /// One file, two orbitals sharing `Product`: `ProductOrbital` owns it, `ShelfOrbital`
    /// carries an auxiliary copy (pulled through an atom) its trait writes.
    fn write_same_file_shared_entity(dir: &std::path::Path) {
        let org = serde_json::json!({"name": "Shop", "orbitals": [
            {"name": "ProductOrbital",
             "entity": {"name": "Product", "persistence": "runtime", "fields": [
                {"name": "id", "type": "string", "required": true}, {"name": "title", "type": "string"}]},
             "traits": [], "pages": []},
            {"name": "ShelfOrbital",
             "entity": {"name": "Shelf", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}]},
             "auxiliaryEntities": [{"name": "Product", "persistence": "runtime", "fields": [
                {"name": "id", "type": "string", "required": true}, {"name": "title", "type": "string"}]}],
             "traits": [{"name": "ShelfRows", "linkedEntity": "Product", "stateMachine": {
                "states": [{"name": "idle", "isInitial": true}], "events": [{"key": "INIT"}],
                "transitions": [{"from": "idle", "to": "idle", "event": "INIT", "effects": [["set", "@entity.title", "x"]]}]}}],
             "pages": []}]});
        std::fs::write(dir.join("shop.orb"), org.to_string()).expect("shop.orb");
    }

    fn same_file_consumer(shelf_entities: serde_json::Value) -> OrbitalSchema {
        from_json_value(&serde_json::json!({"name": "Consumer", "orbitals": [
            import_of("ProductOrbital", "Shop", "./shop.orb", "ProductOrbital", "Product", serde_json::Value::Null),
            import_of("ShelfOrbital", "Shop", "./shop.orb", "ShelfOrbital", "Shelf", shelf_entities)]}))
        .expect("consumer schema")
    }

    #[test]
    fn a_same_file_siblings_entity_is_shared_through_the_import_not_copied() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_same_file_shared_entity(dir.path());
        let mut schema = same_file_consumer(serde_json::json!({"Product": "Product"}));
        diagnose(&mut schema, dir.path());
        assert!(
            linked_entities(&schema, "ShelfOrbital").contains(&"Product".to_string()),
            "{:?}",
            linked_entities(&schema, "ShelfOrbital")
        );
        assert!(
            aux_fields(&schema, "ShelfOrbital", "ShelfOrbitalProduct").is_empty(),
            "the shelf import must not keep its own copy"
        );
    }

    /// `exp.orb` declares the app knob `welcomeTitle`; its `Welcome` trait forwards `headline`
    /// to it. `sol.orb` composes `Exp.traits.Welcome` into its own `View` orbital, optionally
    /// re-exposing the knob through its own app config.
    fn write_two_level_forward(
        dir: &std::path::Path,
        sol_uses_config: serde_json::Value,
        sol_config: serde_json::Value,
    ) {
        let exp = serde_json::json!({"name": "Exp", "config": {"welcomeTitle": {"type": "string", "default": "Your ledger"}},
            "orbitals": [{"name": "HomeOrbital",
                "entity": {"name": "Visit", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}]},
                "traits": [{"name": "Welcome", "linkedEntity": "Visit",
                    "config": {"headline": {"type": "string", "default": "@config.welcomeTitle"}},
                    "stateMachine": {"states": [{"name": "idle", "isInitial": true}], "events": [{"key": "INIT"}],
                        "transitions": [{"from": "idle", "to": "idle", "event": "INIT",
                            "effects": [["render-ui", "main", {"type": "typography", "content": "@config.headline"}]]}]}}],
                "pages": [{"name": "Home", "path": "/", "traits": [{"ref": "Welcome"}]}]}]});
        let mut uses = serde_json::json!({"from": "./exp.orb", "as": "Exp"});
        if !sol_uses_config.is_null() {
            uses["config"] = sol_uses_config;
        }
        let mut sol = serde_json::json!({"name": "Sol", "orbitals": [{"name": "View", "uses": [uses],
            "entity": {"name": "ViewVisit", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}]},
            "traits": [{"ref": "Exp.traits.Welcome"}],
            "pages": [{"name": "ViewPage", "path": "/view", "traits": [{"ref": "Welcome"}]}]}]});
        if !sol_config.is_null() {
            sol["config"] = sol_config;
        }
        std::fs::write(dir.join("exp.orb"), exp.to_string()).expect("exp.orb");
        std::fs::write(dir.join("sol.orb"), sol.to_string()).expect("sol.orb");
    }

    fn two_level_consumer(uses_config: serde_json::Value) -> OrbitalSchema {
        let mut import = import_of(
            "View",
            "Sol",
            "./sol.orb",
            "View",
            "ViewVisit",
            serde_json::Value::Null,
        );
        if !uses_config.is_null() {
            import["uses"][0]["config"] = uses_config;
        }
        from_json_value(&serde_json::json!({"name": "Consumer", "orbitals": [import]}))
            .expect("consumer schema")
    }

    fn headline_default(schema: &OrbitalSchema) -> Option<serde_json::Value> {
        schema.orbitals[0].traits.iter().find_map(|t| match t {
            TraitReference::Inline(td) if td.name.ends_with("Welcome") => td
                .config
                .as_ref()
                .and_then(|c| c.get("headline"))
                .and_then(|f| f.default.as_ref())
                .and_then(|d| serde_json::to_value(d).ok()),
            _ => None,
        })
    }

    #[test]
    fn a_forward_to_an_app_knob_two_imports_deep_resolves_in_its_own_home() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_two_level_forward(dir.path(), serde_json::Value::Null, serde_json::Value::Null);
        let mut schema = two_level_consumer(serde_json::Value::Null);
        diagnose(&mut schema, dir.path());
        assert_eq!(
            headline_default(&schema),
            Some(serde_json::json!("Your ledger"))
        );
    }

    #[test]
    fn control_a_knob_the_middle_program_re_exposes_stays_overridable_by_its_importer() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_two_level_forward(
            dir.path(),
            serde_json::json!({"welcomeTitle": {"type": "unknown", "default": "@config.solTitle"}}),
            serde_json::json!({"solTitle": {"type": "string", "default": "Sol default"}}),
        );
        let mut schema = two_level_consumer(
            serde_json::json!({"solTitle": {"type": "unknown", "default": "Candles"}}),
        );
        diagnose(&mut schema, dir.path());
        assert_eq!(
            headline_default(&schema),
            Some(serde_json::json!("Candles"))
        );
    }

    /// `atom.orb`: `List` embeds its sibling `Filter`. `hr.orb` composes the atom twice:
    /// `HomeOrbital` (declared first) rebinds it to `Offboarding`, `EmployeeOrbital` to `Employee`.
    fn write_two_orbitals_composing_one_atom(dir: &std::path::Path) {
        let sm = |effects: serde_json::Value| {
            serde_json::json!({"states": [{"name": "idle", "isInitial": true}], "events": [{"key": "INIT"}],
            "transitions": [{"from": "idle", "to": "idle", "event": "INIT", "effects": effects}]})
        };
        let atom = serde_json::json!({"name": "BrowseAtom", "orbitals": [{"name": "ItemOrbital",
            "entity": {"name": "Item", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}, {"name": "title", "type": "string"}]},
            "traits": [
                {"name": "List", "linkedEntity": "Item", "stateMachine": sm(serde_json::json!([["render-ui", "main", {"type": "stack", "children": ["@trait.Filter"]}]]))},
                {"name": "Filter", "linkedEntity": "Item", "stateMachine": sm(serde_json::json!([["set", "@entity.title", "x"]]))}],
            "pages": []}]});
        let entity = |name: &str| serde_json::json!({"name": name, "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}, {"name": "title", "type": "string"}]});
        let hr = serde_json::json!({"name": "Hr", "orbitals": [
            {"name": "HomeOrbital", "uses": [{"from": "./atom.orb", "as": "HomeAtom"}], "entity": entity("HomeVisit"),
             "auxiliaryEntities": [entity("Offboarding")],
             "traits": [{"ref": "HomeAtom.traits.List", "name": "HomeList", "linkedEntity": "Offboarding"}], "pages": []},
            {"name": "EmployeeOrbital", "uses": [{"from": "./atom.orb", "as": "Atom"}], "entity": entity("Employee"),
             "traits": [{"ref": "Atom.traits.List", "name": "EmployeeList", "linkedEntity": "Employee"}], "pages": []}]});
        std::fs::write(dir.join("atom.orb"), atom.to_string()).expect("atom.orb");
        std::fs::write(dir.join("hr.orb"), hr.to_string()).expect("hr.orb");
    }

    fn consumer_composing(trait_name: &str) -> OrbitalSchema {
        from_json_value(&serde_json::json!({"name": "Consumer", "orbitals": [{"name": "PersonOrbital",
            "uses": [{"from": "./hr.orb", "as": "Hr"}],
            "entity": {"name": "Person", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}, {"name": "title", "type": "string"}]},
            "traits": [{"ref": format!("Hr.traits.{trait_name}"), "linkedEntity": "Person"}], "pages": []}]}))
        .expect("consumer schema")
    }

    #[test]
    fn a_pulled_sibling_comes_from_the_orbital_that_declares_its_parent() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_two_orbitals_composing_one_atom(dir.path());
        let mut schema = consumer_composing("EmployeeList");
        inline_pickup(&mut schema, dir.path()).expect("inlines");
        let linked = linked_entities(&schema, "PersonOrbital");
        assert!(!linked.contains(&"Offboarding".to_string()), "{linked:?}");
        let aux: Vec<String> = schema.orbitals[0]
            .auxiliary_entities
            .iter()
            .flatten()
            .filter_map(|e| match e {
                EntityRef::Inline(d) => Some(d.name.clone()),
                _ => None,
            })
            .collect();
        assert!(!aux.contains(&"Offboarding".to_string()), "{aux:?}");
    }

    #[test]
    fn control_composing_the_first_orbitals_trait_still_pulls_its_own_sibling() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_two_orbitals_composing_one_atom(dir.path());
        let mut schema = consumer_composing("HomeList");
        inline_pickup(&mut schema, dir.path()).expect("inlines");
        let names: Vec<String> = schema.orbitals[0]
            .traits
            .iter()
            .filter_map(|t| match t {
                TraitReference::Inline(td) => Some(td.name.clone()),
                _ => None,
            })
            .collect();
        assert!(names.iter().any(|n| n.ends_with("Filter")), "{names:?}");
    }

    #[test]
    fn duplicate_use_alias_is_rejected() {
        // std-iram declared `uses UiCard from "std/behaviors/ui-card"` twice;
        // the JS resolver rejects it ("Duplicate import alias") while inline
        // silently kept the last — the two paths must agree.
        let dir = tempfile::tempdir().expect("tempdir");
        write_pickup_atom(dir.path());
        for uses in [
            vec![("Pickup", "./pickup.orb"), ("Pickup", "./pickup.orb")],
            vec![("Pickup", "./pickup.orb"), ("Pickup", "./other.orb")],
        ] {
            let mut schema = pickup_schema_with_uses(&uses);
            match inline_pickup(&mut schema, dir.path()) {
                Err(e @ InlineError::DuplicateUseAlias { .. }) => {
                    assert_eq!(e.structured_code(), "ORB_O_DUPLICATE_USE_ALIAS");
                    assert_eq!(
                        e.structured_path(),
                        "orbitals[name=ConsumerOrbital].uses[1]"
                    );
                }
                other => panic!("expected DuplicateUseAlias for {:?}, got {:?}", uses, other),
            }
        }
    }

    #[test]
    fn one_file_under_two_aliases_is_accepted() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_pickup_atom(dir.path());
        let mut schema =
            pickup_schema_with_uses(&[("Pickup", "./pickup.orb"), ("PickupToo", "./pickup.orb")]);
        inline_pickup(&mut schema, dir.path()).expect("distinct aliases must inline");
    }

    #[test]
    fn pending_merge_drops_field_renamed_away_by_call_site_override() {
        // PASS: `fields { pickups: stars }` rewrites every `@entity.pickups`
        // read in Pickup's body to `@entity.stars` BEFORE the trait is
        // inlined (`apply_overrides_to_trait` / `rewrite_entity_field_paths`,
        // trait.rs). `stars` already exists on HostEntity, so nothing should
        // merge — merging `pickups` anyway would add a field the (renamed)
        // final trait body can never reference, tripping
        // ORB_E_MERGED_FIELD_UNREFERENCED on a field the merge itself made
        // dead.
        let dir = tempfile::tempdir().expect("tempdir");
        write_pickup_atom(dir.path());

        let mut rename = orbital_core_base::collections::IndexMap::default();
        rename.insert(orbital_core_base::schema::NonEmptyText::lit("pickups"), orbital_core_base::schema::NonEmptyText::lit("stars"));
        let mut schema = pickup_consumer_schema(Some(rename));

        let config = InlineConfig {
            loader_config: LoaderConfig {
                base_path: dir.path().to_path_buf(),
                ..Default::default()
            },
            skip_inline: false,
            session: None,
        };
        inline_schema(&mut schema, &config, None).expect("inline must succeed");

        let EntityRef::Inline(entity) = &schema.orbitals[0].entity else {
            panic!("expected inline entity post-merge");
        };
        assert!(
            !field_names(entity).contains(&"pickups".to_string()),
            "renamed-away field must not merge back in under its OLD name; fields: {:?}",
            field_names(entity)
        );
    }

    #[test]
    fn pending_merge_still_merges_referenced_field_without_rename_override() {
        // Contrast/guard-rail: with NO `fields` override, `pickups` is
        // genuinely referenced by Pickup's body and HostEntity has no field
        // of that name — the field must still merge (the exclusion above is
        // scoped to renamed keys only, not a blanket suppression).
        let dir = tempfile::tempdir().expect("tempdir");
        write_pickup_atom(dir.path());

        let mut schema = pickup_consumer_schema(None);

        let config = InlineConfig {
            loader_config: LoaderConfig {
                base_path: dir.path().to_path_buf(),
                ..Default::default()
            },
            skip_inline: false,
            session: None,
        };
        inline_schema(&mut schema, &config, None).expect("inline must succeed");

        let EntityRef::Inline(entity) = &schema.orbitals[0].entity else {
            panic!("expected inline entity post-merge");
        };
        let merged = entity
            .fields
            .iter()
            .find(|f| f.name.as_deref() == Some("pickups"))
            .expect("pickups must merge when there is no rename override");
        assert_eq!(merged.merged_from.as_deref(), Some("PickupData"));
    }

    // ------------------------------------------------------------------
    // §52 rebind-merge landing site — retiring the primary-entity fallback.
    // ------------------------------------------------------------------

    /// Writes an imported package with ONE orbital declaring a primary
    /// entity `ExtraFields` (`id`, `note`) and an author-declared auxiliary
    /// entity `SideEntity` (`id`) — to `<dir>/toolkit.orb`. Two traits:
    /// `ExtraTrait` (bound to `ExtraFields`, its only transition writes
    /// `@entity.note`) and `SideThing` (bound to `SideEntity`, a no-op
    /// transition). A consumer composing `ExtraTrait -> SideEntity` (explicit
    /// rebind) alongside `SideThing` (no rebind) exercises the real
    /// `PendingMerge` + Gap #22 code paths together, not a hand-built
    /// `EntityDefinition`.
    fn write_toolkit_atom(dir: &std::path::Path) {
        let toolkit_orb = r#"{
            "name": "ToolkitModule",
            "version": "1.0.0",
            "orbitals": [
                {
                    "name": "ToolkitOrbital",
                    "entity": {
                        "name": "ExtraFields",
                        "fields": [
                            { "name": "id", "type": "string" },
                            { "name": "note", "type": "string" }
                        ]
                    },
                    "auxiliaryEntities": [
                        {
                            "name": "SideEntity",
                            "fields": [ { "name": "id", "type": "string" } ]
                        }
                    ],
                    "traits": [
                        {
                            "name": "ExtraTrait",
                            "linkedEntity": "ExtraFields",
                            "stateMachine": {
                                "states": [ { "name": "active", "isInitial": true } ],
                                "events": [],
                                "transitions": [
                                    {
                                        "from": "active",
                                        "to": "active",
                                        "event": "INIT",
                                        "effects": [ ["set", "@entity.note", "hi"] ]
                                    }
                                ]
                            }
                        },
                        {
                            "name": "SideThing",
                            "linkedEntity": "SideEntity",
                            "stateMachine": {
                                "states": [ { "name": "active", "isInitial": true } ],
                                "events": [],
                                "transitions": [
                                    {
                                        "from": "active",
                                        "to": "active",
                                        "event": "INIT",
                                        "effects": []
                                    }
                                ]
                            }
                        }
                    ]
                }
            ],
            "ledger": { "schemaVersion": 1, "entries": {} }
        }"#;
        std::fs::write(dir.join("toolkit.orb"), toolkit_orb).expect("write toolkit.orb");
    }

    /// One reference-form trait ref: `"<alias>.traits.<name>"`, rebound to
    /// `linked_entity` when given (`None` composes without a rebind).
    fn toolkit_trait_ref(name: &str, linked_entity: Option<&str>) -> TraitReference {
        TraitReference::Reference {
            reference: Some(format!("Toolkit.traits.{name}")),
            ref_id: None,
            binding: Box::new(TraitBinding {
                linked_entity: linked_entity.map(|s| s.to_string()),
                ..Default::default()
            }),
        }
    }

    fn toolkit_uses_decl() -> orbital_core_base::schema::UseDeclaration {
        orbital_core_base::schema::UseDeclaration {
            lazy: None,
            from: orbital_core_base::schema::NonEmptyText::lit("./toolkit.orb"),
            alias: orbital_core_base::schema::NonEmptyText::lit("Toolkit"),
            config: None,
        }
    }

    fn make_entity(name: &str, field_names: &[&str]) -> EntityDefinition {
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
            persistence: None,
            fields: field_names
                .iter()
                .map(|f| make_field(f, FieldType::String))
                .collect(),
            instances: None,
            id: None,
            invariants: None,
            indexes: None,
        }
    }

    #[test]
    fn rebind_lands_on_aux_registered_by_a_later_no_rebind_import() {
        // Ordering case: `ExtraTrait -> SideEntity` is declared BEFORE
        // `SideThing` (whose no-rebind import is what registers `SideEntity`
        // as an auxiliary via Gap #22). The rebind target isn't visible
        // locally until the WHOLE orbital's traits have inlined — this is
        // exactly the std-construction-pm shape (§52 case (a)).
        let dir = tempfile::tempdir().expect("tempdir");
        write_toolkit_atom(dir.path());

        let consumer_orbital = Orbital {
            spec: false,
            types: None,
            name: "ConsumerOrbital".to_string(),
            id: None,
            uses: Some(vec![toolkit_uses_decl()]),
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(make_entity("HostEntity", &["id"])),
            auxiliary_entities: None,
            traits: vec![
                toolkit_trait_ref("ExtraTrait", Some("SideEntity")),
                toolkit_trait_ref("SideThing", None),
            ],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            reference: None,
            config: None,
        };
        let mut schema = OrbitalSchema {
            type_contract_version: None,
            resolved: None,            types: None,
            store: None,
            theme_definitions: None,
            themes: None,
            site: None,
            public_dir: None,
            locales: None,
            format_locale: None,
            currency: None,
            sign_up: false,
            messages: None,
            lazy_pages: None,
            theme: None,
            name: "ConsumerModule".to_string(),
            version: None,
            description: None,
            orbitals: vec![consumer_orbital],
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            trace: None,
            schema_version: None,
            config: None,
    egress: None,
    inbound: None,
    hosts: None,
    os_grants: None,
    deployment: None,
        };

        let config = InlineConfig {
            loader_config: LoaderConfig {
                base_path: dir.path().to_path_buf(),
                ..Default::default()
            },
            skip_inline: false,
            session: None,
        };
        inline_schema(&mut schema, &config, None).expect("inline must succeed");

        let EntityRef::Inline(host) = &schema.orbitals[0].entity else {
            panic!("expected inline primary entity");
        };
        assert!(
            !field_names(host).contains(&"note".to_string()),
            "the retired fallback used to land 'note' on the primary; fields: {:?}",
            field_names(host)
        );

        let side = schema.orbitals[0]
            .auxiliary_entities
            .iter()
            .flatten()
            .find_map(|e| match e {
                EntityRef::Inline(def) if def.name == "SideEntity" => Some(def),
                _ => None,
            })
            .expect("SideEntity must be registered as an auxiliary");
        let merged = side
            .fields
            .iter()
            .find(|f| f.name.as_deref() == Some("note"))
            .expect("'note' must land on SideEntity, the rebind's actual target");
        assert_eq!(merged.merged_from.as_deref(), Some("ExtraFields"));
    }

    #[test]
    fn rebind_lands_on_a_sibling_orbitals_primary_entity() {
        // Cross-orbital case: `ExtraTrait -> SideOrbitalEntity` names another
        // TOP-LEVEL orbital's own primary entity, not anything local to the
        // composing orbital — the std-wiki `WikiHistory -> WikiRevision`
        // shape (§52 case (b)). Resolvable only once every orbital in the
        // schema has inlined (the schema-wide retry).
        let dir = tempfile::tempdir().expect("tempdir");
        write_toolkit_atom(dir.path());

        let consumer_orbital = Orbital {
            spec: false,
            types: None,
            name: "ConsumerOrbital".to_string(),
            id: None,
            uses: Some(vec![toolkit_uses_decl()]),
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(make_entity("HostEntity", &["id"])),
            auxiliary_entities: None,
            traits: vec![toolkit_trait_ref("ExtraTrait", Some("SideOrbitalEntity"))],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            reference: None,
            config: None,
        };
        let sibling_orbital = Orbital {
            spec: false,
            types: None,
            name: "SiblingOrbital".to_string(),
            id: None,
            uses: None,
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(make_entity("SideOrbitalEntity", &["id"])),
            auxiliary_entities: None,
            traits: vec![],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            reference: None,
            config: None,
        };
        let mut schema = OrbitalSchema {
            type_contract_version: None,
            resolved: None,            types: None,
            store: None,
            theme_definitions: None,
            themes: None,
            site: None,
            public_dir: None,
            locales: None,
            format_locale: None,
            currency: None,
            sign_up: false,
            messages: None,
            lazy_pages: None,
            theme: None,
            name: "ConsumerModule".to_string(),
            version: None,
            description: None,
            orbitals: vec![consumer_orbital, sibling_orbital],
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            trace: None,
            schema_version: None,
            config: None,
    egress: None,
    inbound: None,
    hosts: None,
    os_grants: None,
    deployment: None,
        };

        let config = InlineConfig {
            loader_config: LoaderConfig {
                base_path: dir.path().to_path_buf(),
                ..Default::default()
            },
            skip_inline: false,
            session: None,
        };
        inline_schema(&mut schema, &config, None).expect("inline must succeed");

        let EntityRef::Inline(host) = &schema.orbitals[0].entity else {
            panic!("expected inline primary entity");
        };
        assert!(
            !field_names(host).contains(&"note".to_string()),
            "the retired fallback used to land 'note' on the CALLER's primary; fields: {:?}",
            field_names(host)
        );

        let EntityRef::Inline(sibling) = &schema.orbitals[1].entity else {
            panic!("expected inline sibling entity");
        };
        let merged = sibling
            .fields
            .iter()
            .find(|f| f.name.as_deref() == Some("note"))
            .expect("'note' must land on the sibling orbital's own primary entity");
        assert_eq!(merged.merged_from.as_deref(), Some("ExtraFields"));
    }

    #[test]
    fn rebind_to_a_name_absent_from_the_whole_schema_merges_nowhere() {
        // §52 hard stop: `ExtraTrait -> NoSuchEntity` names nothing anywhere
        // in the schema — neither the caller's own primary/auxiliaries nor
        // any sibling orbital's. Inline itself no longer has a fallback
        // landing site, so the field must not appear ANYWHERE; the schema
        // still inlines successfully (the hard error is
        // `ORB_T_REBIND_TARGET_UNRESOLVED`, raised by
        // `validation::trait_validator::validate_entity_rebind` on the
        // (unresolved) result, not by inline).
        let dir = tempfile::tempdir().expect("tempdir");
        write_toolkit_atom(dir.path());

        let consumer_orbital = Orbital {
            spec: false,
            types: None,
            name: "ConsumerOrbital".to_string(),
            id: None,
            uses: Some(vec![toolkit_uses_decl()]),
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(make_entity("HostEntity", &["id"])),
            auxiliary_entities: None,
            traits: vec![toolkit_trait_ref("ExtraTrait", Some("NoSuchEntity"))],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            reference: None,
            config: None,
        };
        let mut schema = OrbitalSchema {
            type_contract_version: None,
            resolved: None,            types: None,
            store: None,
            theme_definitions: None,
            themes: None,
            site: None,
            public_dir: None,
            locales: None,
            format_locale: None,
            currency: None,
            sign_up: false,
            messages: None,
            lazy_pages: None,
            theme: None,
            name: "ConsumerModule".to_string(),
            version: None,
            description: None,
            orbitals: vec![consumer_orbital],
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            trace: None,
            schema_version: None,
            config: None,
    egress: None,
    inbound: None,
    hosts: None,
    os_grants: None,
    deployment: None,
        };

        let config = InlineConfig {
            loader_config: LoaderConfig {
                base_path: dir.path().to_path_buf(),
                ..Default::default()
            },
            skip_inline: false,
            session: None,
        };
        inline_schema(&mut schema, &config, None).expect("inline must succeed");

        let EntityRef::Inline(host) = &schema.orbitals[0].entity else {
            panic!("expected inline primary entity");
        };
        assert!(
            !field_names(host).contains(&"note".to_string()),
            "an unresolvable target must never fall back onto the primary; fields: {:?}",
            field_names(host)
        );
        // `note` must not merge onto ANY entity anywhere — not the caller's
        // primary, and not onto any auxiliary either. `ToolkitOrbital`
        // declares `SideEntity` as its own auxiliary, but nothing in
        // `ExtraTrait`'s body references it by name (no fetch/persist, no
        // hoisted child bound to it), so the §52-follow-up aux-travel filter
        // (`trait_references_entity_by_name`) correctly leaves it behind too
        // — this loop is normally empty for this fixture.
        for aux in schema.orbitals[0].auxiliary_entities.iter().flatten() {
            if let EntityRef::Inline(def) = aux {
                assert!(
                    !field_names(def).contains(&"note".to_string()),
                    "an unresolvable target must not land on an unrelated auxiliary either; entity {:?} fields: {:?}",
                    def.name,
                    field_names(def)
                );
                assert_ne!(
                    def.name, "NoSuchEntity",
                    "an unresolvable target name must never itself materialize as an entity"
                );
            }
        }
    }

    // ------------------------------------------------------------------
    // §52 follow-up — aux-entities-travel is reference-gated, not
    // unconditional (owner ruling 2026-09-19): an imported orbital's
    // auxiliary entity now travels into the consumer only when the composed
    // trait — or a hoisted inline child of it — still references that
    // entity: as a fetch/persist target name, as a hoisted child's OWN
    // `linkedEntity` binding, or as the trait's effective (post-rebind)
    // bound entity. An entity nothing references, including a trait's own
    // PRE-rebind binding once the consumer rebinds it elsewhere (the
    // std-wiki `WikiHistory -> WikiRevision` shape), does not travel.
    // ------------------------------------------------------------------

    /// Writes a source package with one orbital (`SourceOrbital`, primary
    /// `MainWidget`) declaring FOUR auxiliary entities and three traits:
    /// - `MainTrait` (bound to `MainWidget`) `persist create`s `TouchedAux`
    ///   (a real fetch/persist reference) and embeds `@trait.ChildWidget`.
    /// - `ChildWidget`, MainTrait's hoisted child, bound to `ChildBoundAux`
    ///   — referenced only via ITS OWN `linkedEntity`, never fetch/persist.
    /// - `RebindableTrait`, bound to `NestedBoundAux` — analogous to
    ///   std-wiki-page's `WikiHistory -> WikiPageRevision`: nothing in its
    ///   body references `NestedBoundAux` by name, it's simply what the
    ///   trait happens to be bound to until a consumer rebinds it away.
    /// `UntouchedAux` is referenced by nothing anywhere — the baseline
    /// "never travels" case.
    fn write_refs_atom(dir: &std::path::Path) {
        let refs_orb = r#"{
            "name": "RefsModule",
            "version": "1.0.0",
            "orbitals": [
                {
                    "name": "SourceOrbital",
                    "entity": {
                        "name": "MainWidget",
                        "fields": [ { "name": "id", "type": "string" } ]
                    },
                    "auxiliaryEntities": [
                        {
                            "name": "TouchedAux",
                            "fields": [
                                { "name": "id", "type": "string" },
                                { "name": "flag", "type": "boolean" }
                            ]
                        },
                        {
                            "name": "ChildBoundAux",
                            "fields": [ { "name": "id", "type": "string" } ]
                        },
                        {
                            "name": "UntouchedAux",
                            "fields": [ { "name": "id", "type": "string" } ]
                        },
                        {
                            "name": "NestedBoundAux",
                            "fields": [
                                { "name": "id", "type": "string" },
                                { "name": "secret", "type": "string" }
                            ]
                        },
                        {
                            "name": "RevisionLikeAux",
                            "fields": [
                                { "name": "id", "type": "string" },
                                { "name": "mergedFieldA", "type": "string", "mergedFrom": "SourceX" },
                                { "name": "mergedFieldB", "type": "string", "mergedFrom": "SourceX" }
                            ]
                        },
                        {
                            "name": "UnionAux",
                            "fields": [
                                { "name": "id", "type": "string" },
                                { "name": "fieldA", "type": "string", "mergedFrom": "SourceY" },
                                { "name": "fieldB", "type": "string", "mergedFrom": "SourceY" },
                                { "name": "fieldC", "type": "string", "mergedFrom": "SourceY" }
                            ]
                        },
                        {
                            "name": "EmbedSourceAux",
                            "fields": [
                                { "name": "id", "type": "string" },
                                { "name": "value", "type": "string", "mergedFrom": "TextareaItem" }
                            ]
                        }
                    ],
                    "traits": [
                        {
                            "name": "MainTrait",
                            "linkedEntity": "MainWidget",
                            "stateMachine": {
                                "states": [ { "name": "active", "isInitial": true } ],
                                "events": [],
                                "transitions": [
                                    {
                                        "from": "active",
                                        "to": "active",
                                        "event": "INIT",
                                        "effects": [
                                            ["persist", "create", "TouchedAux", { "flag": true }],
                                            ["embed", "@trait.ChildWidget"]
                                        ]
                                    }
                                ]
                            }
                        },
                        {
                            "name": "ChildWidget",
                            "linkedEntity": "ChildBoundAux",
                            "stateMachine": {
                                "states": [ { "name": "active", "isInitial": true } ],
                                "events": [],
                                "transitions": [
                                    {
                                        "from": "active",
                                        "to": "active",
                                        "event": "INIT",
                                        "effects": []
                                    }
                                ]
                            }
                        },
                        {
                            "name": "RebindableTrait",
                            "linkedEntity": "NestedBoundAux",
                            "stateMachine": {
                                "states": [ { "name": "active", "isInitial": true } ],
                                "events": [],
                                "transitions": [
                                    {
                                        "from": "active",
                                        "to": "active",
                                        "event": "INIT",
                                        "effects": []
                                    }
                                ]
                            }
                        },
                        {
                            "name": "RebindableMergedTrait",
                            "linkedEntity": "RevisionLikeAux",
                            "stateMachine": {
                                "states": [ { "name": "active", "isInitial": true } ],
                                "events": [],
                                "transitions": [
                                    {
                                        "from": "active",
                                        "to": "active",
                                        "event": "INIT",
                                        "effects": [ ["set", "@entity.mergedFieldA", "x"] ]
                                    }
                                ]
                            }
                        },
                        {
                            "name": "CrossPersistTrait",
                            "linkedEntity": "MainWidget",
                            "stateMachine": {
                                "states": [ { "name": "active", "isInitial": true } ],
                                "events": [],
                                "transitions": [
                                    {
                                        "from": "active",
                                        "to": "active",
                                        "event": "INIT",
                                        "effects": [
                                            ["persist", "create", "RevisionLikeAux", { "mergedFieldB": "y" }]
                                        ]
                                    }
                                ]
                            }
                        },
                        {
                            "name": "ReadsFieldA",
                            "linkedEntity": "UnionAux",
                            "stateMachine": {
                                "states": [ { "name": "active", "isInitial": true } ],
                                "events": [],
                                "transitions": [
                                    {
                                        "from": "active",
                                        "to": "active",
                                        "event": "INIT",
                                        "effects": [ ["set", "@entity.fieldA", "x"] ]
                                    }
                                ]
                            }
                        },
                        {
                            "name": "ReadsFieldB",
                            "linkedEntity": "UnionAux",
                            "stateMachine": {
                                "states": [ { "name": "active", "isInitial": true } ],
                                "events": [],
                                "transitions": [
                                    {
                                        "from": "active",
                                        "to": "active",
                                        "event": "INIT",
                                        "effects": [ ["set", "@entity.fieldB", "x"] ]
                                    }
                                ]
                            }
                        },
                        {
                            "name": "EmbeddingTrait",
                            "linkedEntity": "EmbedSourceAux",
                            "stateMachine": {
                                "states": [ { "name": "active", "isInitial": true } ],
                                "events": [],
                                "transitions": [
                                    {
                                        "from": "active",
                                        "to": "active",
                                        "event": "INIT",
                                        "effects": [ ["embed", "@trait.EmbeddedTextarea"] ]
                                    }
                                ]
                            }
                        },
                        {
                            "name": "EmbeddedTextarea",
                            "linkedEntity": "EmbedSourceAux",
                            "stateMachine": {
                                "states": [ { "name": "active", "isInitial": true } ],
                                "events": [],
                                "transitions": [
                                    {
                                        "from": "active",
                                        "to": "active",
                                        "event": "INIT",
                                        "effects": [ ["set", "@entity.value", "x"] ]
                                    }
                                ]
                            }
                        }
                    ]
                }
            ],
            "ledger": { "schemaVersion": 1, "entries": {} }
        }"#;
        std::fs::write(dir.join("refs.orb"), refs_orb).expect("write refs.orb");
    }

    fn refs_trait_ref(name: &str, linked_entity: Option<&str>) -> TraitReference {
        TraitReference::Reference {
            reference: Some(format!("Refs.traits.{name}")),
            ref_id: None,
            binding: Box::new(TraitBinding {
                linked_entity: linked_entity.map(|s| s.to_string()),
                ..Default::default()
            }),
        }
    }

    fn refs_uses_decl() -> orbital_core_base::schema::UseDeclaration {
        orbital_core_base::schema::UseDeclaration {
            lazy: None,
            from: orbital_core_base::schema::NonEmptyText::lit("./refs.orb"),
            alias: orbital_core_base::schema::NonEmptyText::lit("Refs"),
            config: None,
        }
    }

    fn aux_names(orbital: &Orbital) -> Vec<String> {
        orbital
            .auxiliary_entities
            .iter()
            .flatten()
            .filter_map(|e| match e {
                EntityRef::Inline(def) => Some(def.name.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn aux_travels_when_named_as_fetch_persist_target_or_hoisted_childs_binding() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_refs_atom(dir.path());

        let consumer_orbital = Orbital {
            spec: false,
            types: None,
            name: "ConsumerOrbital".to_string(),
            id: None,
            uses: Some(vec![refs_uses_decl()]),
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(make_entity("HostEntity", &["id"])),
            auxiliary_entities: None,
            traits: vec![refs_trait_ref("MainTrait", Some("HostEntity"))],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            reference: None,
            config: None,
        };
        let mut schema = OrbitalSchema {
            type_contract_version: None,
            resolved: None,            types: None,
            store: None,
            theme_definitions: None,
            themes: None,
            site: None,
            public_dir: None,
            locales: None,
            format_locale: None,
            currency: None,
            sign_up: false,
            messages: None,
            lazy_pages: None,
            theme: None,
            name: "ConsumerModule".to_string(),
            version: None,
            description: None,
            orbitals: vec![consumer_orbital],
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            trace: None,
            schema_version: None,
            config: None,
    egress: None,
    inbound: None,
    hosts: None,
    os_grants: None,
    deployment: None,
        };

        let config = InlineConfig {
            loader_config: LoaderConfig {
                base_path: dir.path().to_path_buf(),
                ..Default::default()
            },
            skip_inline: false,
            session: None,
        };
        inline_schema(&mut schema, &config, None).expect("inline must succeed");

        let names = aux_names(&schema.orbitals[0]);
        assert!(
            names.contains(&"TouchedAux".to_string()),
            "an auxiliary the trait `persist`s into by name must travel; aux: {names:?}"
        );
        assert!(
            names.contains(&"ChildBoundAux".to_string()),
            "an auxiliary that is a hoisted child's OWN linkedEntity binding must travel; aux: {names:?}"
        );
        assert!(
            !names.contains(&"UntouchedAux".to_string()),
            "an auxiliary nothing references must NOT travel; aux: {names:?}"
        );
    }

    #[test]
    fn aux_does_not_travel_once_rebound_away_from_its_pre_rebind_binding() {
        // The std-wiki shape: `RebindableTrait`'s OWN (pre-rebind) binding is
        // `NestedBoundAux`, exactly like `WikiHistory`'s own binding to
        // `std-wiki-page`'s `WikiPageRevision` before std-wiki rebinds it to
        // `WikiRevision`. Nothing in `RebindableTrait`'s body references
        // `NestedBoundAux` by name, so once the consumer rebinds the trait
        // AWAY from it, `NestedBoundAux` must not ride along as a phantom
        // auxiliary copy.
        let dir = tempfile::tempdir().expect("tempdir");
        write_refs_atom(dir.path());

        let consumer_orbital = Orbital {
            spec: false,
            types: None,
            name: "ConsumerOrbital".to_string(),
            id: None,
            uses: Some(vec![refs_uses_decl()]),
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(make_entity("OtherHost", &["id"])),
            auxiliary_entities: None,
            traits: vec![refs_trait_ref("RebindableTrait", Some("OtherHost"))],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            reference: None,
            config: None,
        };
        let mut schema = OrbitalSchema {
            type_contract_version: None,
            resolved: None,            types: None,
            store: None,
            theme_definitions: None,
            themes: None,
            site: None,
            public_dir: None,
            locales: None,
            format_locale: None,
            currency: None,
            sign_up: false,
            messages: None,
            lazy_pages: None,
            theme: None,
            name: "ConsumerModule".to_string(),
            version: None,
            description: None,
            orbitals: vec![consumer_orbital],
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            trace: None,
            schema_version: None,
            config: None,
    egress: None,
    inbound: None,
    hosts: None,
    os_grants: None,
    deployment: None,
        };

        let config = InlineConfig {
            loader_config: LoaderConfig {
                base_path: dir.path().to_path_buf(),
                ..Default::default()
            },
            skip_inline: false,
            session: None,
        };
        inline_schema(&mut schema, &config, None).expect("inline must succeed");

        let names = aux_names(&schema.orbitals[0]);
        assert!(
            !names.contains(&"NestedBoundAux".to_string()),
            "a trait's PRE-rebind own binding must not travel once the consumer rebinds it elsewhere; aux: {names:?}"
        );
    }

    fn inline_refs_consumer(primary: &str, trait_ref: TraitReference) -> Orbital {
        let dir = tempfile::tempdir().expect("tempdir");
        write_refs_atom(dir.path());
        let consumer_orbital = Orbital {
            spec: false,
            types: None,
            name: "ConsumerOrbital".to_string(),
            id: None,
            uses: Some(vec![refs_uses_decl()]),
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(make_entity(primary, &["id"])),
            auxiliary_entities: None,
            traits: vec![trait_ref],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            reference: None,
            config: None,
        };
        let mut schema = OrbitalSchema {
            type_contract_version: None,
            resolved: None,            types: None,
            store: None,
            theme_definitions: None,
            themes: None,
            site: None,
            public_dir: None,
            locales: None,
            format_locale: None,
            currency: None,
            sign_up: false,
            messages: None,
            lazy_pages: None,
            theme: None,
            name: "ConsumerModule".to_string(),
            version: None,
            description: None,
            orbitals: vec![consumer_orbital],
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            trace: None,
            schema_version: None,
            config: None,
            egress: None,
            inbound: None,
            hosts: None,
            os_grants: None,
            deployment: None,
        };
        let config = InlineConfig {
            loader_config: LoaderConfig { base_path: dir.path().to_path_buf(), ..Default::default() },
            skip_inline: false,
            session: None,
        };
        inline_schema(&mut schema, &config, None).expect("inline must succeed");
        schema.orbitals.remove(0)
    }

    // G-ORB-536: std-accounting's `ApprovalRequestPipeline -> ExpenseApproval` embeds
    // `<UiTextarea.traits.TextareaRender linkedEntity={ApprovalRequest} />`; the pulled child is
    // retargeted with its parent, so the source `ApprovalRequest` (with its merged `value`) must
    // not travel as a copy nothing reads.
    #[test]
    fn a_child_bound_to_the_parents_rebound_entity_does_not_travel_that_entity() {
        let orbital = inline_refs_consumer("HostEntity", refs_trait_ref("EmbeddingTrait", Some("HostEntity")));
        let names = aux_names(&orbital);
        assert!(
            !names.contains(&"EmbedSourceAux".to_string()),
            "a hoisted child retargeted with its parent's rebind must not carry the pre-rebind entity; aux: {names:?}"
        );
        let child = orbital.traits.iter().find_map(|t| match t {
            TraitReference::Inline(d) if d.name == "EmbeddedTextarea" => Some(d),
            _ => None,
        });
        assert_eq!(child.and_then(|d| d.linked_entity.as_deref()), Some("HostEntity"));
    }

    #[test]
    fn control_a_child_of_an_unrebound_parent_travels_its_entity_with_the_field_it_reads() {
        let orbital = inline_refs_consumer("HostEntity", refs_trait_ref("EmbeddingTrait", None));
        let traveled = orbital.auxiliary_entities.iter().flatten().find_map(|e| match e {
            EntityRef::Inline(d) if d.name == "EmbedSourceAux" => Some(d),
            _ => None,
        });
        let fields: Vec<String> = traveled.map(field_names).unwrap_or_default();
        assert!(fields.contains(&"value".to_string()), "fields: {fields:?}");
    }

    // ------------------------------------------------------------------
    // G-ORB-531: a trait-level import carries the persistent entities the
    // trait names even when one is the source orbital's PRIMARY entity and
    // the trait is bound to a later one (std-llm-spend-board: primary
    // `Snapshot`, trait bound to the runtime `Board`). The whole definition
    // travels (policy, store binding, `@index`, `@derived`). Collision rule:
    // the host's own same-named entity wins and is neither duplicated nor
    // overwritten — the rule the auxiliary carry and `drop_shadowed_auxiliaries`
    // already apply, and the one orbital imports apply to "this orbital's
    // OWN names" (`entity_ids`).
    // ------------------------------------------------------------------

    /// A source orbital whose primary `Snapshot` is persistent (with a store, a create policy, an `@index` path and a
    /// `@derived` field) and whose traits are bound to the later runtime `Board`: `Spend` fetches and persists into
    /// `Snapshot`, `Idle` names no entity but its own.
    fn write_board_atom(dir: &std::path::Path) {
        let board_orb = r#"{
            "name": "BoardModule",
            "version": "1.0.0",
            "orbitals": [
                {
                    "name": "BoardOrbital",
                    "entity": {
                        "name": "Snapshot",
                        "persistence": "persistent",
                        "collection": "snapshots",
                        "store": "SnapStore",
                        "create_policy": ["=", "@user.role", "admin"],
                        "indexes": [ { "fields": ["provider"], "orderBy": "at:desc" } ],
                        "fields": [
                            { "name": "id", "type": "string" },
                            { "name": "provider", "type": "string" },
                            { "name": "at", "type": "number" },
                            { "name": "providerKey", "type": "string", "derived": ["str/lower", ["object/get", "@entity", "provider"]] }
                        ]
                    },
                    "auxiliaryEntities": [
                        {
                            "name": "Board",
                            "persistence": "runtime",
                            "fields": [ { "name": "id", "type": "string" } ]
                        }
                    ],
                    "traits": [
                        {
                            "name": "Spend",
                            "linkedEntity": "Board",
                            "stateMachine": {
                                "states": [ { "name": "active", "isInitial": true } ],
                                "events": [],
                                "transitions": [
                                    {
                                        "from": "active",
                                        "to": "active",
                                        "event": "INIT",
                                        "effects": [
                                            ["fetch", "Snapshot", {}],
                                            ["persist", "create", "Snapshot", { "id": "s1", "provider": "A" }]
                                        ]
                                    }
                                ]
                            }
                        },
                        {
                            "name": "Idle",
                            "linkedEntity": "Board",
                            "stateMachine": {
                                "states": [ { "name": "active", "isInitial": true } ],
                                "events": [],
                                "transitions": [
                                    { "from": "active", "to": "active", "event": "INIT", "effects": [] }
                                ]
                            }
                        }
                    ]
                }
            ],
            "ledger": { "schemaVersion": 1, "entries": {} }
        }"#;
        std::fs::write(dir.join("board.orb"), board_orb).expect("write board.orb");
    }

    fn board_trait_ref(name: &str, local_name: &str) -> TraitReference {
        TraitReference::Reference {
            reference: Some(format!("Board.traits.{name}")),
            ref_id: None,
            binding: Box::new(TraitBinding {
                name: Some(local_name.to_string()),
                ..Default::default()
            }),
        }
    }

    /// Inline one consumer orbital (primary `host`) importing the given `Board.traits.*` refs.
    fn inline_board_consumer(host: EntityDefinition, traits: Vec<TraitReference>) -> Orbital {
        let dir = tempfile::tempdir().expect("tempdir");
        write_board_atom(dir.path());
        let orbital = Orbital {
            spec: false,
            types: None,
            name: "ConsumerOrbital".to_string(),
            id: None,
            uses: Some(vec![orbital_core_base::schema::UseDeclaration {
                lazy: None,
                from: orbital_core_base::schema::NonEmptyText::lit("./board.orb"),
                alias: orbital_core_base::schema::NonEmptyText::lit("Board"),
                config: None,
            }]),
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(host),
            auxiliary_entities: None,
            traits,
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            reference: None,
            config: None,
        };
        let mut schema = OrbitalSchema {
            type_contract_version: None,
            resolved: None,            types: None,
            store: None,
            theme_definitions: None,
            themes: None,
            site: None,
            public_dir: None,
            locales: None,
            format_locale: None,
            currency: None,
            sign_up: false,
            messages: None,
            lazy_pages: None,
            theme: None,
            name: "ConsumerModule".to_string(),
            version: None,
            description: None,
            orbitals: vec![orbital],
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            trace: None,
            schema_version: None,
            config: None,
            egress: None,
            inbound: None,
            hosts: None,
            os_grants: None,
            deployment: None,
        };
        let config = InlineConfig {
            loader_config: LoaderConfig {
                base_path: dir.path().to_path_buf(),
                ..Default::default()
            },
            skip_inline: false,
            session: None,
        };
        inline_schema(&mut schema, &config, None).expect("inline must succeed");
        schema.orbitals.remove(0)
    }

    fn aux_named<'a>(orbital: &'a Orbital, name: &str) -> Vec<&'a EntityDefinition> {
        orbital
            .auxiliary_entities
            .iter()
            .flatten()
            .filter_map(|e| match e {
                EntityRef::Inline(def) if def.name == name => Some(def),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_trait_import_carries_the_source_primary_entity_it_names_with_its_whole_definition() {
        let orbital = inline_board_consumer(make_entity("HostEntity", &["id"]), vec![board_trait_ref("Spend", "Spend")]);
        let carried = aux_named(&orbital, "Snapshot");
        assert_eq!(carried.len(), 1, "Snapshot is a fetch/persist target and must travel; aux: {:?}", aux_names(&orbital));
        let snapshot = carried[0];
        assert_eq!(snapshot.store.as_deref(), Some("SnapStore"), "the store binding travels");
        assert!(snapshot.create_policy.is_some(), "the declared policy travels");
        assert_eq!(snapshot.indexes.as_ref().map(Vec::len), Some(1), "the @index paths travel");
        assert!(
            snapshot.fields.iter().any(|f| f.name.as_deref() == Some("providerKey") && f.derived.is_some()),
            "the @derived field travels with its expression"
        );
        assert!(aux_names(&orbital).contains(&"Board".to_string()), "the trait's own bound entity still travels");
    }

    #[test]
    fn control_a_source_primary_nothing_names_does_not_travel() {
        let orbital = inline_board_consumer(make_entity("HostEntity", &["id"]), vec![board_trait_ref("Idle", "Idle")]);
        assert!(aux_named(&orbital, "Snapshot").is_empty(), "an unreferenced primary stays behind; aux: {:?}", aux_names(&orbital));
    }

    #[test]
    fn the_hosts_own_same_named_entity_is_not_duplicated_or_overwritten() {
        let orbital = inline_board_consumer(make_entity("Snapshot", &["id", "hostOnly"]), vec![board_trait_ref("Spend", "Spend")]);
        let EntityRef::Inline(host) = &orbital.entity else {
            panic!("expected inline primary entity");
        };
        assert_eq!(field_names(host), vec!["id".to_string(), "hostOnly".to_string()], "the host's definition is untouched");
        assert!(host.store.is_none(), "the source's store binding does not overwrite the host's entity");
        assert!(aux_named(&orbital, "Snapshot").is_empty(), "no second Snapshot beside the host's; aux: {:?}", aux_names(&orbital));
    }

    #[test]
    fn a_second_import_of_the_same_trait_does_not_duplicate_the_entity() {
        let orbital = inline_board_consumer(
            make_entity("HostEntity", &["id"]),
            vec![board_trait_ref("Spend", "SpendOne"), board_trait_ref("Spend", "SpendTwo")],
        );
        assert_eq!(aux_named(&orbital, "Snapshot").len(), 1, "one copy however many imports name it; aux: {:?}", aux_names(&orbital));
        assert_eq!(aux_named(&orbital, "Board").len(), 1);
    }

    // ------------------------------------------------------------------
    // Owner ruling 2026-09-19: a traveled auxiliary keeps its declared
    // (non-`mergedFrom`) fields plus every `mergedFrom` field the
    // consumer's importing trait refs actually reference on it — the union
    // over every trait ref that travels it, since the copy is one shared
    // entry per name (`seen_aux_names`).
    // ------------------------------------------------------------------

    fn aux_field_names(orbital: &Orbital, entity_name: &str) -> Vec<String> {
        orbital
            .auxiliary_entities
            .iter()
            .flatten()
            .filter_map(|e| match e {
                EntityRef::Inline(def) if def.name == entity_name => Some(def),
                _ => None,
            })
            .flat_map(|def| def.fields.iter().filter_map(|f| f.name.clone()))
            .collect()
    }

    fn refs_consumer_schema(traits: Vec<TraitReference>) -> OrbitalSchema {
        let consumer_orbital = Orbital {
            spec: false,
            types: None,
            name: "ConsumerOrbital".to_string(),
            id: None,
            uses: Some(vec![refs_uses_decl()]),
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(make_entity("HostEntity", &["id"])),
            auxiliary_entities: None,
            traits,
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            reference: None,
            config: None,
        };
        OrbitalSchema {
            type_contract_version: None,
            resolved: None,            types: None,
            store: None,
            theme_definitions: None,
            themes: None,
            site: None,
            public_dir: None,
            locales: None,
            format_locale: None,
            currency: None,
            sign_up: false,
            messages: None,
            lazy_pages: None,
            theme: None,
            name: "ConsumerModule".to_string(),
            version: None,
            description: None,
            orbitals: vec![consumer_orbital],
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            trace: None,
            schema_version: None,
            config: None,
    egress: None,
    inbound: None,
    hosts: None,
    os_grants: None,
    deployment: None,
        }
    }

    fn inline_refs_schema(dir: &std::path::Path, schema: &mut OrbitalSchema) {
        let config = InlineConfig {
            loader_config: LoaderConfig {
                base_path: dir.to_path_buf(),
                ..Default::default()
            },
            skip_inline: false,
            session: None,
        };
        inline_schema(schema, &config, None).expect("inline must succeed");
    }

    fn write_facts_atom(dir: &std::path::Path, merged: bool) {
        let from = if merged { r#", "mergedFrom": "S""# } else { "" };
        let facts_orb = format!(
            r#"{{
            "name": "FactsModule", "version": "1.0.0",
            "orbitals": [{{
                "name": "FactsOrbital",
                "entity": {{ "name": "Main", "fields": [ {{ "name": "id", "type": "string" }} ] }},
                "auxiliaryEntities": [
                    {{ "name": "A", "fields": [ {{ "name": "id", "type": "string" }},
                        {{ "name": "x", "type": "string"{from} }}, {{ "name": "z", "type": "string"{from} }} ] }},
                    {{ "name": "B", "fields": [ {{ "name": "id", "type": "string" }}, {{ "name": "y", "type": "string"{from} }} ] }}
                ],
                "traits": [
                    {{ "name": "Host", "linkedEntity": "Main", "stateMachine": {{
                        "states": [ {{ "name": "active", "isInitial": true }} ], "events": [],
                        "transitions": [ {{ "from": "active", "to": "active", "event": "INIT",
                            "effects": [ ["embed", "@trait.Left"], ["embed", "@trait.Right"] ] }} ] }} }},
                    {{ "name": "Left", "linkedEntity": "A", "stateMachine": {{
                        "states": [ {{ "name": "active", "isInitial": true }} ], "events": [],
                        "transitions": [ {{ "from": "active", "to": "active", "event": "INIT",
                            "effects": [ ["set", "@entity.x", "v"] ] }} ] }} }},
                    {{ "name": "Right", "linkedEntity": "B", "stateMachine": {{
                        "states": [ {{ "name": "active", "isInitial": true }} ], "events": [],
                        "transitions": [ {{ "from": "active", "to": "active", "event": "INIT",
                            "effects": [ ["set", "@entity.y", "v"] ] }} ] }} }}
                ]
            }}],
            "ledger": {{ "schemaVersion": 1, "entries": {{}} }}
        }}"#
        );
        std::fs::write(dir.join("facts.orb"), facts_orb).expect("write facts.orb");
    }

    fn facts_consumer_schema(orbitals: usize) -> OrbitalSchema {
        let mut host = refs_trait_ref("Host", None);
        if let TraitReference::Reference { reference, .. } = &mut host {
            *reference = Some("Facts.traits.Host".to_string());
        }
        let mut schema = refs_consumer_schema(vec![host]);
        let mut first = schema.orbitals.remove(0);
        first.uses = Some(vec![orbital_core_base::schema::UseDeclaration {
            lazy: None,
            from: orbital_core_base::schema::NonEmptyText::lit("./facts.orb"),
            alias: orbital_core_base::schema::NonEmptyText::lit("Facts"),
            config: None,
        }]);
        for i in 0..orbitals {
            let mut orbital = first.clone();
            orbital.name = format!("Consumer{i}");
            orbital.entity = EntityRef::Inline(make_entity(&format!("Host{i}"), &["id"]));
            schema.orbitals.push(orbital);
        }
        schema
    }

    #[test]
    fn a_trait_of_an_import_is_walked_once_however_many_references_siblings_and_aux_entities_ask() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_facts_atom(dir.path(), false);
        let mut schema = facts_consumer_schema(3);
        trait_facts::reset_builds();
        inline_refs_schema(dir.path(), &mut schema);
        for name in ["Host", "Left", "Right"] {
            assert_eq!(trait_facts::builds_of(name), 1, "{name} must be walked once");
        }
        for orbital in &schema.orbitals {
            assert!(aux_names(orbital).contains(&"A".to_string()), "the child's bound entity travels: {:?}", aux_names(orbital));
        }
    }

    #[test]
    fn control_a_memo_miss_and_the_memo_hits_after_it_resolve_identical_aux_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_facts_atom(dir.path(), true);
        let mut schema = facts_consumer_schema(3);
        inline_refs_schema(dir.path(), &mut schema);
        let first_a = aux_field_names(&schema.orbitals[0], "A");
        let first_b = aux_field_names(&schema.orbitals[0], "B");
        assert!(first_a.contains(&"x".to_string()) && !first_a.contains(&"z".to_string()), "A: {first_a:?}");
        assert!(first_b.contains(&"y".to_string()), "B: {first_b:?}");
        for orbital in &schema.orbitals[1..] {
            assert_eq!(aux_field_names(orbital, "A"), first_a);
            assert_eq!(aux_field_names(orbital, "B"), first_b);
        }
    }

    #[test]
    fn no_rebind_import_reading_a_merged_field_keeps_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_refs_atom(dir.path());
        let mut schema = refs_consumer_schema(vec![refs_trait_ref("ReadsFieldA", None)]);
        inline_refs_schema(dir.path(), &mut schema);

        let fields = aux_field_names(&schema.orbitals[0], "UnionAux");
        assert!(
            fields.contains(&"id".to_string()),
            "declared field must survive; fields: {fields:?}"
        );
        assert!(
            fields.contains(&"fieldA".to_string()),
            "referenced merged field must survive; fields: {fields:?}"
        );
        assert!(
            !fields.contains(&"fieldB".to_string()),
            "unreferenced merged field must not survive; fields: {fields:?}"
        );
        assert!(
            !fields.contains(&"fieldC".to_string()),
            "unreferenced merged field must not survive; fields: {fields:?}"
        );
    }

    #[test]
    fn two_imports_of_the_same_entity_keep_the_union_of_what_each_references() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_refs_atom(dir.path());
        let mut schema = refs_consumer_schema(vec![
            refs_trait_ref("ReadsFieldA", None),
            refs_trait_ref("ReadsFieldB", None),
        ]);
        inline_refs_schema(dir.path(), &mut schema);

        let fields = aux_field_names(&schema.orbitals[0], "UnionAux");
        assert!(fields.contains(&"fieldA".to_string()), "fields: {fields:?}");
        assert!(
            fields.contains(&"fieldB".to_string()),
            "the union of both importers must survive; fields: {fields:?}"
        );
        assert!(
            !fields.contains(&"fieldC".to_string()),
            "still unreferenced by either importer; fields: {fields:?}"
        );
    }

    #[test]
    fn rebound_away_drops_unreferenced_merged_field_keeps_declared_and_cross_referenced() {
        // The std-wiki shape: `RebindableMergedTrait` rebinds the atom's
        // `RevisionLikeAux` to `HostEntity`, and no other pull of the alias
        // stays bound to it, so the rebind renames it in every body of the
        // alias (`CrossPersistTrait`'s persist included). No inlined body
        // names `RevisionLikeAux`, so the atom's copy does not travel beside
        // its rebind target.
        let dir = tempfile::tempdir().expect("tempdir");
        write_refs_atom(dir.path());
        let mut schema = refs_consumer_schema(vec![
            refs_trait_ref("RebindableMergedTrait", Some("HostEntity")),
            refs_trait_ref("CrossPersistTrait", None),
        ]);
        inline_refs_schema(dir.path(), &mut schema);

        let fields = aux_field_names(&schema.orbitals[0], "RevisionLikeAux");
        assert!(
            fields.is_empty(),
            "a rebound-away entity no body names must not travel; fields: {fields:?}"
        );
    }

    #[test]
    fn shared_primitive_own_vs_cross_entity() {
        // `TraitFacts::referenced_fields_of_entity` is THE ONE field-usage definition the Gap #22 travel
        // filter and `drop_unreferenced_merged_fields` both call. This exercises its own-entity vs
        // cross-entity branch directly.
        use orbital_core_base::schema::{StringOrArray, TransitionDefinition};
        let bound = make_entity("Bound", &["id", "note"]);
        let other = make_entity("Other", &["id", "flag"]);
        let mut trait_def = make_trait("T");
        trait_def.linked_entity = Some("Bound".to_string());
        trait_def
            .state_machine
            .transitions
            .push(TransitionDefinition {
                event_id: None,
                from: StringOrArray::Single("active".to_string()),
                to: "active".to_string(),
                event: "INIT".to_string(),
                guard: None,
                effects: Some(vec![
                    SExpression::Array(vec![s("set"), s("@entity.note"), s("x")].into()),
                    SExpression::Array(vec![
                        s("persist"),
                        s("create"),
                        s("Other"),
                        SExpression::object(
                            [("flag".into(), s("true"))].into_iter().collect(),
                        ),
                    ].into()),
                ]),
                ensures: None,
            });

        let facts = trait_facts::TraitFacts::build(&trait_def);
        let own = facts.referenced_fields_of_entity(&bound, true);
        assert!(
            own.contains("note"),
            "own-entity must pick up @entity.note; got {own:?}"
        );

        let cross = facts.referenced_fields_of_entity(&other, false);
        assert!(
            cross.contains("flag"),
            "cross-entity must pick up the persist target field; got {cross:?}"
        );
        assert!(
            !cross.contains("note"),
            "cross-entity must NOT pick up @entity.* reads; got {cross:?}"
        );
    }
}

/// A merge onto an entity that already declares a field it would carry, with another type or enum domain, is refused
/// with both declarations named: the target's declaration would win silently and the composed atom would write
/// values the kernel then refuses.
fn reject_disagreeing_entity_merges(orbitals: &[Orbital], deferred_merges: &[DeferredMerge]) -> Result<(), InlineError> {
    for dm in deferred_merges {
        for orbital in orbitals {
            for entity_ref in orbital.entity_refs() {
                let EntityRef::Inline(target) = entity_ref else { continue };
                if target.name != dm.target {
                    continue;
                }
                let found = merge_field_disagreements(target, &dm.imported, dm.intrinsic_only, &dm.required_data, &dm.referenced_fields, &dm.written_fields);
                if let Some((field, declared, carried)) = found.into_iter().next() {
                    return Err(InlineError::EntityFieldDisagrees(Box::new(EntityFieldDisagrees {
                        target: target.name.clone(),
                        composed: dm.imported.name.clone(),
                        field,
                        declared,
                        carried,
                        path: format!("orbitals[name={}]", orbital.name),
                    })));
                }
            }
        }
    }
    Ok(())
}

/// Drop every auxiliary copy that is a narrower view of an entity some orbital owns as its primary.
/// Drop shadowed auxiliary copies, run the deferred merges onto the owners, then drop again: a
/// copy that only lacked a field a deferred merge brings to the owner is a narrower view once the
/// merge lands, while a copy with a shape no merge supplies stays a reported conflict.
fn settle_shadowed_auxiliaries(orbitals: &mut [Orbital], deferred_merges: &[DeferredMerge]) -> HashMap<String, String> {
    move_copy_merges_to_owners(orbitals);
    let mut dropped = drop_shadowed_auxiliaries(orbitals);
    for dm in deferred_merges {
        let landed = merge_into_named_entity(
            orbitals,
            &dm.target,
            &dm.imported,
            dm.intrinsic_only,
            &dm.required_data,
            &dm.referenced_fields,
        );
        if !landed {
            merge_into_expected_entity_shape(orbitals, &dm.target, &dm.imported, &dm.referenced_fields);
        }
    }
    dropped.extend(drop_shadowed_auxiliaries(orbitals));
    dropped
}

/// A merge that landed on an auxiliary copy of an entity another orbital owns (the copy
/// existed before the owner inlined) belongs to the owner's record: its merged fields move
/// there, so which orbital inlined first never decides where a field lives.
fn move_copy_merges_to_owners(orbitals: &mut [Orbital]) {
    let owners: orbital_core_base::collections::IndexMap<String, usize> = orbitals
        .iter()
        .enumerate()
        .filter_map(|(i, o)| match &o.entity {
            EntityRef::Inline(e) => Some((e.name.clone(), i)),
            _ => None,
        })
        .collect();
    let mut moves: Vec<(usize, orbital_core_base::schema::FieldDefinition)> = Vec::new();
    for (i, orbital) in orbitals.iter().enumerate() {
        for aux in orbital.entity_refs().skip(1) {
            let EntityRef::Inline(copy) = aux else {
                continue;
            };
            let Some(&owner) = owners.get(&copy.name).filter(|&&o| o != i) else {
                continue;
            };
            moves.extend(
                copy.fields
                    .iter()
                    .filter(|f| f.merged_from.is_some())
                    .map(|f| (owner, f.clone())),
            );
        }
    }
    for (owner, field) in moves {
        if let EntityRef::Inline(entity) = &mut orbitals[owner].entity {
            if !entity.fields.iter().any(|f| f.name == field.name) {
                entity.fields.push(field);
            }
        }
    }
}

pub(crate) fn drop_shadowed_auxiliaries(orbitals: &mut [Orbital]) -> HashMap<String, String> {
    let owned: orbital_core_base::collections::IndexMap<String, EntityDefinition> = orbitals
        .iter()
        .filter_map(|o| match &o.entity {
            EntityRef::Inline(e) => Some((e.name.clone(), e.clone())),
            _ => None,
        })
        .collect();
    // A narrower view of the owner's entity: every field it declares is the owner's, same type,
    // same collection. A copy with a shape the owner lacks is a real conflict and stays reported.
    let narrower_view = |copy: &EntityDefinition, owner: &EntityDefinition| -> bool {
        copy.collection.is_none() == owner.collection.is_none()
            && copy.collection == owner.collection
            && copy.fields.iter().all(|f| {
                owner
                    .fields
                    .iter()
                    .any(|o| o.name == f.name && o.field_type == f.field_type)
            })
    };
    let mut dropped_ids: HashMap<String, String> = HashMap::new();
    for orbital in orbitals.iter_mut() {
        let Some(aux) = orbital.auxiliary_entities.as_mut() else {
            continue;
        };
        aux.retain(|a| {
            let EntityRef::Inline(e) = a else {
                return true;
            };
            let Some(owner) = owned.get(&e.name).filter(|owner| narrower_view(e, owner)) else {
                return true;
            };
            if let (Some(from), Some(to)) = (&e.id, &owner.id) {
                dropped_ids.insert(from.clone(), to.clone());
            }
            false
        });
        if aux.is_empty() {
            orbital.auxiliary_entities = None;
        }
    }
    repoint_entity_ids(orbitals, &dropped_ids);
    dropped_ids
}

/// A dropped auxiliary copy's id names no node any more; every id reference to it lands on the owner it was a view of.
fn repoint_entity_ids(orbitals: &mut [Orbital], map: &HashMap<String, String>) {
    if map.is_empty() {
        return;
    }
    fn fix(id: &mut Option<String>, map: &HashMap<String, String>) {
        if let Some(to) = id.as_ref().and_then(|i| map.get(i)) {
            *id = Some(to.clone());
        }
    }
    fn fix_field(f: &mut orbital_core_base::schema::FieldDefinition, map: &HashMap<String, String>) {
        if let Some(rel) = f.relation.as_mut() {
            fix(&mut rel.entity_id, map);
        }
        if let Some(items) = f.items.as_mut() {
            fix_field(items, map);
        }
        for (_, p) in f.properties.iter_mut().flatten() {
            fix_field(p, map);
        }
    }
    fn fix_trait(tr: &mut TraitReference, map: &HashMap<String, String>) {
        if let TraitReference::Reference { binding, .. } = tr {
            for field in binding.config.iter_mut().flat_map(|c| c.values_mut()) {
                fix(&mut field.ref_id, map);
            }
        }
        if let TraitReference::Inline(td) = tr {
            let td = Arc::make_mut(td);
            fix(&mut td.linked_entity_id, map);
            for field in td.config.iter_mut().flat_map(|c| c.values_mut()) {
                fix(&mut field.ref_id, map);
            }
            for id in td.entity_ref_ids.iter_mut().flat_map(|m| m.values_mut()) {
                if let Some(to) = map.get(id.as_str()) {
                    *id = to.clone();
                }
            }
        }
    }
    use orbital_core_base::schema::PageRef;
    for orbital in orbitals.iter_mut() {
        for e in orbital.entity_refs_mut() {
            if let EntityRef::Inline(def) = e {
                for f in &mut def.fields {
                    fix_field(f, map);
                }
            }
        }
        for tr in &mut orbital.traits {
            fix_trait(tr, map);
        }
        for page in orbital.pages.iter_mut().flatten() {
            match page {
                PageRef::Inline(p) => p.traits.iter_mut().flatten().for_each(|tr| fix_trait(tr, map)),
                PageRef::Object(o) => {
                    fix(&mut o.linked_entity_id, map);
                    o.traits.iter_mut().flatten().for_each(|tr| fix_trait(tr, map));
                }
                PageRef::Reference(_) => {}
            }
        }
    }
}

#[cfg(test)]
mod shadowed_auxiliary_tests {
    use orbital_core_base::json_value::{from_json_value};
    use super::*;

    fn orbitals() -> Vec<Orbital> {
        from_json_value(&serde_json::json!([
            { "name": "OrderDesk", "entity": { "name": "OrderRecord", "fields": [
                { "name": "id", "type": "string" }, { "name": "title", "type": "string" }, { "name": "stage", "type": "string" } ] },
              "traits": [] },
            { "name": "MyOrdersPage", "entity": { "name": "Visit", "fields": [ { "name": "id", "type": "string" } ] },
              "auxiliaryEntities": [
                { "name": "OrderRecord", "fields": [ { "name": "id", "type": "string" }, { "name": "title", "type": "string" } ] },
                { "name": "ExportPanel", "fields": [ { "name": "id", "type": "string" } ] }
              ],
              "traits": [] }
        ]))
        .expect("orbitals")
    }

    fn aux_names(o: &Orbital) -> Vec<String> {
        o.auxiliary_entities
            .iter()
            .flatten()
            .filter_map(|e| match e {
                EntityRef::Inline(d) => Some(d.name.clone()),
                _ => None,
            })
            .collect()
    }

    fn with_ids() -> Vec<Orbital> {
        from_json_value(&serde_json::json!([
            { "name": "OrderDesk", "entity": { "id": "ent_OWNER", "name": "OrderRecord", "fields": [
                { "name": "id", "type": "string" }, { "name": "title", "type": "string" } ] },
              "traits": [] },
            { "name": "MyOrdersPage", "entity": { "id": "ent_VISIT", "name": "Visit", "fields": [ { "name": "id", "type": "string" } ] },
              "auxiliaryEntities": [
                { "id": "ent_COPY", "name": "OrderRecord", "fields": [ { "name": "id", "type": "string" } ] },
                { "id": "ent_KEEP", "name": "ExportPanel", "fields": [ { "name": "id", "type": "string" } ] }
              ],
              "traits": [ { "name": "T", "stateMachine": { "states": [ { "name": "s", "isInitial": true } ], "events": [], "transitions": [] }, "entityRefIds": { "OrderRecord": "ent_COPY", "ExportPanel": "ent_KEEP", "Ghost": "ent_GHOST" }, "linkedEntityId": "ent_COPY" } ] }
        ]))
        .expect("orbitals")
    }

    fn trait_refs(o: &Orbital) -> (Vec<(String, String)>, Option<String>) {
        match &o.traits[0] {
            TraitReference::Inline(td) => (
                td.entity_ref_ids.iter().flatten().map(|(k, v)| (k.clone(), v.clone())).collect(),
                td.linked_entity_id.clone(),
            ),
            _ => panic!("inline trait"),
        }
    }

    #[test]
    fn a_dropped_auxiliary_copys_id_references_land_on_the_owner() {
        let mut o = with_ids();
        drop_shadowed_auxiliaries(&mut o);
        let (refs, linked) = trait_refs(&o[1]);
        assert!(refs.contains(&("OrderRecord".to_string(), "ent_OWNER".to_string())), "{refs:?}");
        assert_eq!(linked.as_deref(), Some("ent_OWNER"));
    }

    #[test]
    fn control_a_kept_entity_and_an_unknown_id_keep_their_references() {
        let mut o = with_ids();
        drop_shadowed_auxiliaries(&mut o);
        let (refs, _) = trait_refs(&o[1]);
        assert!(refs.contains(&("ExportPanel".to_string(), "ent_KEEP".to_string())), "{refs:?}");
        assert!(refs.contains(&("Ghost".to_string(), "ent_GHOST".to_string())), "{refs:?}");
    }

    #[test]
    fn an_auxiliary_copy_of_an_entity_another_orbital_owns_is_dropped() {
        let mut o = orbitals();
        drop_shadowed_auxiliaries(&mut o);
        assert_eq!(aux_names(&o[1]), vec!["ExportPanel".to_string()]);
    }

    #[test]
    fn control_a_copy_with_a_shape_the_owner_lacks_is_a_real_conflict_and_kept() {
        let mut o = orbitals();
        if let Some(EntityRef::Inline(copy)) =
            o[1].auxiliary_entities.as_mut().and_then(|a| a.first_mut())
        {
            copy.fields.push(
                from_json_value(&serde_json::json!({ "name": "importedOnly", "type": "string" }))
                .expect("field"),
            );
        }
        drop_shadowed_auxiliaries(&mut o);
        assert!(aux_names(&o[1]).contains(&"OrderRecord".to_string()));
    }

    fn copy_with(o: &mut [Orbital], field: &str) {
        if let Some(EntityRef::Inline(copy)) =
            o[1].auxiliary_entities.as_mut().and_then(|a| a.first_mut())
        {
            copy.fields.push(
                from_json_value(&serde_json::json!({ "name": field, "type": "string" }))
                    .expect("field"),
            );
        }
    }

    fn merge_of(field: &str) -> DeferredMerge {
        DeferredMerge {
            target: "OrderRecord".to_string(),
            imported: from_json_value(&serde_json::json!({
                "name": "OrderRecord",
                "fields": [ { "name": "id", "type": "string" }, { "name": field, "type": "string", "mergedFrom": "Stats" } ]
            }))
            .expect("entity"),
            intrinsic_only: false,
            required_data: HashSet::new(),
            referenced_fields: [field.to_string()].into_iter().collect(),
            written_fields: [field.to_string()].into_iter().collect(),
        }
    }

    #[test]
    fn a_copy_that_only_lacked_a_field_a_deferred_merge_brings_is_dropped_after_the_merge() {
        let mut o = orbitals();
        copy_with(&mut o, "cards");
        settle_shadowed_auxiliaries(&mut o, &[merge_of("cards")]);
        assert_eq!(aux_names(&o[1]), vec!["ExportPanel".to_string()]);
        assert!(
            matches!(&o[0].entity, EntityRef::Inline(d) if d.fields.iter().any(|f| f.name.as_deref() == Some("cards")))
        );
    }

    fn copy_with_merged(o: &mut [Orbital], field: &str) {
        if let Some(EntityRef::Inline(copy)) =
            o[1].auxiliary_entities.as_mut().and_then(|a| a.first_mut())
        {
            copy.fields.push(
                from_json_value(&serde_json::json!({ "name": field, "type": "string", "mergedFrom": "Stats" }))
                .expect("field"),
            );
        }
    }

    #[test]
    fn a_merge_that_landed_on_a_shadowing_copy_moves_to_the_owner() {
        let mut o = orbitals();
        copy_with_merged(&mut o, "cards");
        settle_shadowed_auxiliaries(&mut o, &[]);
        assert_eq!(aux_names(&o[1]), vec!["ExportPanel".to_string()]);
        assert!(matches!(&o[0].entity, EntityRef::Inline(d)
            if d.fields.iter().any(|f| f.name.as_deref() == Some("cards") && f.merged_from.as_deref() == Some("Stats"))));
    }

    #[test]
    fn control_an_authored_field_on_a_shadowing_copy_does_not_move() {
        let mut o = orbitals();
        copy_with(&mut o, "importedOnly");
        settle_shadowed_auxiliaries(&mut o, &[]);
        assert!(aux_names(&o[1]).contains(&"OrderRecord".to_string()));
        assert!(matches!(&o[0].entity, EntityRef::Inline(d)
            if !d.fields.iter().any(|f| f.name.as_deref() == Some("importedOnly"))));
    }

    #[test]
    fn control_a_copy_whose_extra_field_no_merge_brings_stays_a_conflict() {
        let mut o = orbitals();
        copy_with(&mut o, "importedOnly");
        settle_shadowed_auxiliaries(&mut o, &[merge_of("cards")]);
        assert!(aux_names(&o[1]).contains(&"OrderRecord".to_string()));
    }

    #[test]
    fn control_owners_and_unowned_auxiliaries_are_untouched() {
        let mut o = orbitals();
        drop_shadowed_auxiliaries(&mut o);
        assert!(
            matches!(&o[0].entity, EntityRef::Inline(d) if d.name == "OrderRecord" && d.fields.len() == 3)
        );
        assert!(aux_names(&o[1]).contains(&"ExportPanel".to_string()));
    }

    fn entity_map_merge(source_field: serde_json::Value, referenced: &str) -> DeferredMerge {
        DeferredMerge {
            target: "OrderRecord".to_string(),
            imported: from_json_value(&serde_json::json!({
                "name": "OnlineUser",
                "fields": [ { "name": "id", "type": "string" }, source_field ]
            }))
            .expect("entity"),
            intrinsic_only: false,
            required_data: HashSet::new(),
            referenced_fields: [referenced.to_string()].into_iter().collect(),
            written_fields: [referenced.to_string()].into_iter().collect(),
        }
    }

    fn owner_with_status() -> Vec<Orbital> {
        from_json_value(&serde_json::json!([
            { "name": "OrderDesk", "entity": { "name": "OrderRecord", "fields": [
                { "name": "id", "type": "string" },
                { "name": "status", "type": "enum", "values": ["active", "inactive"] } ] },
              "traits": [] }
        ]))
        .expect("orbitals")
    }

    #[test]
    fn an_entity_merge_whose_carried_field_has_another_enum_domain_is_refused_naming_both_declarations() {
        let merge = entity_map_merge(
            serde_json::json!({ "name": "status", "type": "enum", "values": ["online", "away", "offline"] }),
            "status",
        );
        let err = reject_disagreeing_entity_merges(&owner_with_status(), &[merge]).expect_err("the domains differ");
        assert_eq!(err.structured_code(), "ORB_O_ENTITY_FIELD_DISAGREES", "{err}");
        let text = err.to_string();
        assert!(text.contains("OrderRecord") && text.contains("OnlineUser") && text.contains("status"), "{text}");
        assert!(text.contains("active | inactive") && text.contains("away | offline | online"), "{text}");
    }

    #[test]
    fn an_entity_merge_whose_disagreeing_field_the_composed_side_never_writes_is_accepted() {
        let mut merge = entity_map_merge(
            serde_json::json!({ "name": "status", "type": "enum", "values": ["online", "away", "offline"] }),
            "status",
        );
        merge.written_fields.clear();
        reject_disagreeing_entity_merges(&owner_with_status(), &[merge]).expect("a read-only status cannot write a refused value");
    }

    #[test]
    fn control_an_entity_merge_with_the_same_domain_or_an_unreferenced_field_is_accepted() {
        let same = entity_map_merge(
            serde_json::json!({ "name": "status", "type": "enum", "values": ["inactive", "active"] }),
            "status",
        );
        assert!(reject_disagreeing_entity_merges(&owner_with_status(), &[same]).is_ok());
        let unread_disagreeing = entity_map_merge(
            serde_json::json!({ "name": "status", "type": "enum", "values": ["online", "away", "offline"] }),
            "id",
        );
        assert!(reject_disagreeing_entity_merges(&owner_with_status(), &[unread_disagreeing]).is_ok());
        let unreferenced = entity_map_merge(
            serde_json::json!({ "name": "status", "type": "enum", "values": ["online", "away", "offline"] }),
            "id",
        );
        assert!(reject_disagreeing_entity_merges(&owner_with_status(), &[unreferenced]).is_ok());
    }
}

#[cfg(test)]
mod ambiguous_type_name_tests {
    use orbital_core_base::json_value::{from_json_value};
    use super::*;

    fn program(types: serde_json::Value) -> OrbitalSchema {
        let mut orbitals = Vec::new();
        for (name, declared) in types.as_object().expect("orbital map") {
            orbitals.push(serde_json::json!({ "name": name, "types": declared,
                "entity": { "name": format!("{name}Row"), "fields": [ { "name": "id", "type": "string" } ] }, "traits": [] }));
        }
        from_json_value(&serde_json::json!({ "name": "p", "orbitals": orbitals })).expect("program")
    }

    fn loader() -> ExternalOrbitalLoader {
        ExternalOrbitalLoader::new(Default::default())
    }

    fn badge(fields: &[(&str, &str)]) -> serde_json::Value {
        let fields: Vec<_> = fields.iter().map(|(n, t)| serde_json::json!({ "name": n, "type": t })).collect();
        serde_json::json!({ "Badge": fields })
    }

    #[test]
    fn two_orbitals_declaring_one_type_name_with_different_shapes_are_refused_naming_both() {
        let schema = program(serde_json::json!({
            "AtomA": badge(&[("id", "string"), ("active", "boolean")]),
            "AtomB": badge(&[("code", "string"), ("score", "number")]),
        }));
        let err = reject_ambiguous_type_names(&schema, &loader()).expect_err("ambiguous name must be refused");
        assert_eq!(err.structured_code(), "ORB_T_AMBIGUOUS_TYPE_NAME");
        let text = err.to_string();
        assert!(text.contains("'Badge'") && text.contains("orbital 'AtomA'") && text.contains("orbital 'AtomB'"), "{text}");
    }

    #[test]
    fn a_clash_on_one_differing_member_names_both_files_and_that_member_with_both_types() {
        let schema = program(serde_json::json!({
            "AtomA": badge(&[("id", "string"), ("score", "number")]),
            "AtomB": badge(&[("id", "string"), ("score", "string")]),
        }));
        let loader = loader();
        loader.record_type_origin("AtomA", "Badge", "/std/atom_a.lolo".into());
        loader.record_type_origin("AtomB", "Badge", "/std/atom_b.lolo".into());
        let text = reject_ambiguous_type_names(&schema, &loader).expect_err("clash").to_string();
        assert!(text.contains("/std/atom_a.lolo") && text.contains("/std/atom_b.lolo"), "{text}");
        assert!(text.contains("member 'score': number vs string"), "{text}");
        assert!(!text.contains("member 'id'"), "{text}");
    }

    #[test]
    fn a_clash_on_a_member_present_in_one_declaration_only_names_that_member() {
        let schema = program(serde_json::json!({
            "AtomA": badge(&[("id", "string"), ("extra", "number")]),
            "AtomB": badge(&[("id", "string")]),
        }));
        let text = reject_ambiguous_type_names(&schema, &loader()).expect_err("clash").to_string();
        assert!(text.contains("member 'extra' only in the first"), "{text}");
        let swapped = program(serde_json::json!({
            "AtomA": badge(&[("id", "string")]),
            "AtomB": badge(&[("id", "string"), ("extra", "number")]),
        }));
        let text = reject_ambiguous_type_names(&swapped, &loader()).expect_err("clash").to_string();
        assert!(text.contains("member 'extra' only in the second"), "{text}");
    }

    #[test]
    fn control_identical_redeclarations_and_distinct_names_pass() {
        let same = program(serde_json::json!({
            "AtomA": badge(&[("id", "string")]),
            "AtomB": badge(&[("id", "string")]),
        }));
        assert!(reject_ambiguous_type_names(&same, &loader()).is_ok());
        let distinct = program(serde_json::json!({
            "AtomA": badge(&[("id", "string")]),
            "AtomB": { "ConnectionBadge": [ { "name": "code", "type": "string" } ] },
        }));
        assert!(reject_ambiguous_type_names(&distinct, &loader()).is_ok());
    }

    #[test]
    fn a_program_level_type_conflicting_with_an_orbital_type_is_refused() {
        let mut schema = program(serde_json::json!({ "AtomA": badge(&[("id", "string")]) }));
        schema.types = from_json_value(&badge(&[("code", "string")])).expect("program types");
        let err = reject_ambiguous_type_names(&schema, &loader()).expect_err("program vs orbital");
        assert!(err.to_string().contains("the program"), "{err}");
    }
}

#[cfg(test)]
mod event_rename_reid_tests {
    use orbital_core_base::json_value::{from_json_value};
    use super::*;
    use serde_json::json;

    fn trait_json(name: &str, tid: &str, key: &str, id: &str) -> serde_json::Value {
        json!({
            "name": name, "id": tid, "linkedEntity": "Note",
            "emits": [{ "event": key, "eventId": id }],
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": key, "eventId": id }],
                "events": [{ "key": key, "id": id }]
            }
        })
    }

    fn orbital_json(name: &str, entity_id: &str, traits: Vec<serde_json::Value>) -> serde_json::Value {
        json!({ "name": name, "entity": { "name": "Note", "fields": [], "id": entity_id }, "traits": traits })
    }

    fn schema(orbitals: Vec<serde_json::Value>) -> OrbitalSchema {
        from_json_value(&json!({
            "version": "2.0", "name": "T", "schemaVersion": 1,
            "orbitals": orbitals,
            "ledger": { "schemaVersion": 1, "entries": {
                "evt_x": { "id": "evt_x", "kind": "event", "bakedName": "EXTRACT", "curName": "EXTRACT", "renames": [], "owner": "std", "parent": "trt_atom" }
            } }
        }))
        .expect("schema")
    }

    fn inline(s: &OrbitalSchema, orbital: usize, i: usize) -> &TraitDefinition {
        match &s.orbitals[orbital].traits[i] {
            TraitReference::Inline(td) => td,
            _ => panic!("inline"),
        }
    }

    fn event_id(td: &TraitDefinition) -> String {
        td.state_machine.events.as_ref().unwrap()[0].id.clone().unwrap()
    }

    fn assert_positions_follow(td: &TraitDefinition) {
        let id = event_id(td);
        assert_eq!(td.emits.as_ref().unwrap()[0].event_id.as_deref(), Some(id.as_str()));
        assert_eq!(td.state_machine.transitions[0].event_id.as_deref(), Some(id.as_str()));
    }

    #[test]
    fn one_atom_composed_twice_under_different_renames_gets_an_id_per_instance() {
        let mut s = schema(vec![
            orbital_json("A", "ent_a", vec![trait_json("OriginatorLlm", "trt_a", "ORIGINATOR_EXTRACT", "evt_x")]),
            orbital_json("B", "ent_b", vec![trait_json("ReviewerLlm", "trt_b", "REVIEWER_EXTRACT", "evt_x")]),
        ]);
        reconcile_event_id_renames(&mut s).unwrap();
        let (a, b) = (inline(&s, 0, 0), inline(&s, 1, 0));
        let (a_id, b_id) = (event_id(a), event_id(b));
        assert_ne!(a_id, b_id);
        assert_ne!(a_id, "evt_x");
        assert_ne!(b_id, "evt_x");
        assert_positions_follow(a);
        assert_positions_follow(b);
        let entries = &s.ledger.as_ref().unwrap().entries;
        assert_eq!(entries[&a_id].cur_name, "ORIGINATOR_EXTRACT");
        assert_eq!(entries[&b_id].cur_name, "REVIEWER_EXTRACT");
        assert_eq!(entries[&a_id].baked_name, "EXTRACT");
        assert_eq!(entries[&a_id].parent.as_deref(), Some("trt_a"));
        assert_eq!(entries[&b_id].parent.as_deref(), Some("trt_b"));
        assert!(!entries.contains_key("evt_x"), "no declaration holds the atom's id any more");
    }

    #[test]
    fn re_derivation_is_deterministic() {
        let build = || {
            let mut s = schema(vec![
                orbital_json("A", "ent_a", vec![trait_json("OriginatorLlm", "trt_a", "ORIGINATOR_EXTRACT", "evt_x")]),
                orbital_json("B", "ent_b", vec![trait_json("ReviewerLlm", "trt_b", "REVIEWER_EXTRACT", "evt_x")]),
            ]);
            reconcile_event_id_renames(&mut s).unwrap();
            serde_json::to_value(&s).unwrap()
        };
        assert_eq!(build(), build());
    }

    #[test]
    fn control_a_single_renamed_composition_renames_its_ledger_row_in_place() {
        let mut s = schema(vec![orbital_json(
            "A",
            "ent_a",
            vec![trait_json("OriginatorLlm", "trt_a", "ORIGINATOR_EXTRACT", "evt_x")],
        )]);
        reconcile_event_id_renames(&mut s).unwrap();
        assert_eq!(event_id(inline(&s, 0, 0)), "evt_x");
        assert_eq!(s.ledger.as_ref().unwrap().entries["evt_x"].cur_name, "ORIGINATOR_EXTRACT");
    }

    #[test]
    fn control_an_unrenamed_composition_keeps_the_atom_id_and_its_row() {
        let mut s = schema(vec![
            orbital_json("A", "ent_a", vec![trait_json("OriginatorLlm", "trt_a", "ORIGINATOR_EXTRACT", "evt_x")]),
            orbital_json("B", "ent_b", vec![trait_json("PlainLlm", "trt_b", "EXTRACT", "evt_x")]),
        ]);
        reconcile_event_id_renames(&mut s).unwrap();
        assert_ne!(event_id(inline(&s, 0, 0)), "evt_x");
        assert_eq!(event_id(inline(&s, 1, 0)), "evt_x");
        let entries = &s.ledger.as_ref().unwrap().entries;
        assert_eq!(entries["evt_x"].cur_name, "EXTRACT");
        assert_eq!(entries[&event_id(inline(&s, 0, 0))].cur_name, "ORIGINATOR_EXTRACT");
    }

    #[test]
    fn a_listen_on_the_old_id_in_another_trait_follows_the_renamed_event_by_key() {
        let mut watcher = trait_json("Watcher", "trt_w", "WATCH", "evt_w");
        watcher["listens"] = json!([{ "event": "ORIGINATOR_EXTRACT", "eventId": "evt_x", "source": { "kind": "any" } }]);
        let mut s = schema(vec![
            orbital_json("A", "ent_a", vec![trait_json("OriginatorLlm", "trt_a", "ORIGINATOR_EXTRACT", "evt_x"), watcher]),
            orbital_json("B", "ent_b", vec![trait_json("ReviewerLlm", "trt_b", "REVIEWER_EXTRACT", "evt_x")]),
        ]);
        s.ledger.as_mut().unwrap().entries.insert(
            "evt_w".into(),
            from_json_value(&json!({ "id": "evt_w", "kind": "event", "bakedName": "WATCH", "curName": "WATCH", "renames": [], "owner": "std", "parent": "trt_w" })).unwrap(),
        );
        reconcile_event_id_renames(&mut s).unwrap();
        let a_id = event_id(inline(&s, 0, 0));
        let listen = &inline(&s, 0, 1).listens.as_ref().unwrap()[0];
        assert_eq!(listen.event_id.as_deref(), Some(a_id.as_str()));
    }
}

#[cfg(test)]
mod merged_ledger_row_tests {
    use orbital_core_base::json_value::{from_json_value};
    use super::*;
    use orbital_core_base::identity::{IdKind, LedgerEntry, LedgerOwner};
    use serde_json::json;

    fn browse(name: &str, tid: &str) -> serde_json::Value {
        json!({
            "name": name, "id": tid, "linkedEntity": "Note",
            "stateMachine": {
                "states": [{ "name": "idle", "isInitial": true }],
                "transitions": [{ "from": "idle", "to": "idle", "event": "REFETCH", "eventId": "evt_x" }],
                "events": [{ "key": "REFETCH", "id": "evt_x" }]
            }
        })
    }

    fn listener(listen: bool) -> serde_json::Value {
        let listens = if listen {
            json!([{ "event": "FILTER", "triggers": "REFETCH", "triggersId": "evt_x", "source": { "kind": "any" } }])
        } else {
            json!([])
        };
        json!({
            "name": "Listener", "id": "trt_l", "linkedEntity": "Note", "listens": listens,
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] }
        })
    }

    fn merged(listen: bool, declared: bool) -> OrbitalSchema {
        let traits = if declared {
            vec![browse("BrowseOne", "trt_1"), listener(listen)]
        } else {
            vec![listener(listen)]
        };
        let mut s: OrbitalSchema = from_json_value(&json!({
            "version": "2.0", "name": "T", "schemaVersion": 1,
            "orbitals": [{
                "name": "A", "entity": { "name": "Note", "fields": [], "id": "ent_a" },
                "traits": traits
            }],
            "ledger": { "schemaVersion": 1, "entries": {} }
        }))
        .expect("schema");
        let source_union = HashMap::from([(
            "evt_x".to_string(),
            LedgerEntry {
                id: "evt_x".into(),
                kind: IdKind::Event,
                baked_name: "REFETCH".into(),
                cur_name: "REFETCH".into(),
                renames: vec![],
                owner: LedgerOwner::Std,
                parent: Some("trt_atom".into()),
            },
        )]);
        merge_source_ledgers(&mut s, &source_union);
        s
    }

    fn row_parent(s: &OrbitalSchema) -> Option<String> {
        s.ledger.as_ref().unwrap().entries.get("evt_x").and_then(|r| r.parent.clone())
    }

    #[test]
    fn a_copied_event_row_takes_the_consumer_trait_that_declares_it() {
        assert_eq!(row_parent(&merged(true, true)).as_deref(), Some("trt_1"));
    }

    #[test]
    fn control_a_copied_event_row_nobody_declares_keeps_its_source_parent() {
        assert_eq!(row_parent(&merged(true, false)).as_deref(), Some("trt_atom"));
    }

    #[test]
    fn control_a_declared_event_nothing_references_copies_no_source_row() {
        assert_eq!(row_parent(&merged(false, true)), None);
    }
}

#[cfg(test)]
mod qualified_local_type_tests {
    use orbital_core_base::json_value::{from_json_value};
    use super::*;
    use serde_json::json;

    fn atom(name: &str, badge: serde_json::Value) -> serde_json::Value {
        json!({"name": name, "orbitals": [{"name": format!("{name}Orbital"),
            "types": {"Badge": badge},
            "entity": {"name": format!("{name}Row"), "persistence": "runtime", "fields": [
                {"name": "id", "type": "string", "required": true}, {"name": "v", "type": "string"}]},
            "traits": [{"name": format!("{name}Reader"), "linkedEntity": format!("{name}Row"), "stateMachine": {
                "states": [{"name": "idle", "isInitial": true}],
                "events": [{"key": "READ", "payloadSchema": [{"name": "badge", "type": "Badge"}]}],
                "transitions": [{"from": "idle", "to": "idle", "event": "READ",
                    "effects": [["set", "@entity.v", ["object/get", ["json/parse", "@payload.x", "Badge"], "id"]]]}]}}],
            "pages": []}]})
    }

    fn badge(members: &[(&str, &str)]) -> serde_json::Value {
        members.iter().map(|(n, t)| json!({"name": n, "type": t})).collect()
    }

    fn consume(dir: &std::path::Path, atoms: &[(&str, serde_json::Value)], own_types: serde_json::Value) -> Result<OrbitalSchema, InlineError> {
        let mut uses = Vec::new();
        let mut traits = Vec::new();
        for (name, body) in atoms {
            std::fs::write(dir.join(format!("{name}.orb")), body.to_string()).expect("atom");
            uses.push(json!({"from": format!("./{name}.orb"), "as": name}));
            traits.push(json!({"ref": format!("{name}.traits.{name}Reader"), "linkedEntity": "Host"}));
        }
        let mut schema: OrbitalSchema = from_json_value(&json!({"name": "Consumer", "orbitals": [{
            "name": "HostOrbital", "uses": uses, "types": own_types,
            "entity": {"name": "Host", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}, {"name": "v", "type": "string"}]},
            "traits": traits, "pages": []}]}))
        .expect("consumer");
        let config = InlineConfig {
            loader_config: LoaderConfig { base_path: dir.to_path_buf(), ..Default::default() },
            skip_inline: false,
            session: None,
        };
        inline_schema(&mut schema, &config, None).map(|_| schema)
    }

    fn shape_arg(schema: &OrbitalSchema, trait_name: &str) -> String {
        let text = serde_json::to_string(&schema.orbitals[0].traits.iter().find_map(|t| match t {
            TraitReference::Inline(td) if td.name.ends_with(trait_name) => Some(td.as_ref().clone()),
            _ => None,
        }).expect("trait")).expect("json");
        let at = text.find("json/parse").expect("parse");
        text[at..].split('"').nth(4).expect("shape").to_string()
    }

    #[test]
    fn two_composed_behaviors_may_each_declare_one_type_name_with_different_shapes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let schema = consume(
            dir.path(),
            &[("AtomA", atom("AtomA", badge(&[("id", "string"), ("on", "boolean")]))), ("AtomB", atom("AtomB", badge(&[("id", "string"), ("score", "number")])))],
            json!(null),
        )
        .expect("two same-named local types must compose");
        let types = schema.orbitals[0].types.as_ref().expect("types");
        let members = |name: &str| types.get(name).unwrap_or_else(|| panic!("{name} in {:?}", types.keys())).iter().map(|f| f.name.clone()).collect::<Vec<_>>();
        assert_eq!(members("AtomA::Badge"), ["id", "on"]);
        assert_eq!(members("AtomB::Badge"), ["id", "score"]);
        assert!(!types.contains_key("Badge"), "{:?}", types.keys());
        assert_eq!(shape_arg(&schema, "AtomAReader"), "AtomA::Badge");
        assert_eq!(shape_arg(&schema, "AtomBReader"), "AtomB::Badge");
    }

    #[test]
    fn a_payload_field_naming_a_local_type_reads_the_qualified_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let schema = consume(dir.path(), &[("AtomA", atom("AtomA", badge(&[("id", "string")])))], json!(null)).expect("inlines");
        let text = serde_json::to_string(&schema.orbitals[0].traits).expect("json");
        assert!(text.contains(r#""type":"AtomA::Badge""#), "{text}");
        assert!(!text.contains(r#""type":"Badge""#), "{text}");
    }

    #[test]
    fn a_let_binding_declared_type_naming_a_local_type_reads_the_qualified_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut body = atom("AtomA", badge(&[("id", "string")]));
        body["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"] =
            json!([["let", [["w", ["array/nth", "@payload.xs", 0], "Badge"]], ["set", "@entity.v", "x"]]]);
        let schema = consume(dir.path(), &[("AtomA", body)], json!(null)).expect("inlines");
        let text = serde_json::to_string(&schema.orbitals[0].traits).expect("json");
        assert!(text.contains(r#"["w",["array/nth","@payload.xs",0],"AtomA::Badge"]"#), "{text}");
    }

    #[test]
    fn control_the_composing_program_keeps_its_own_type_names_unqualified() {
        let dir = tempfile::tempdir().expect("tempdir");
        let schema = consume(
            dir.path(),
            &[("AtomA", atom("AtomA", badge(&[("id", "string"), ("on", "boolean")])))],
            json!({"Badge": badge(&[("code", "string")])}),
        )
        .expect("a program type beside a composed behavior's same-named one");
        let types = schema.orbitals[0].types.as_ref().expect("types");
        assert!(types.contains_key("Badge") && types.contains_key("AtomA::Badge"), "{:?}", types.keys());
        assert_eq!(types["Badge"].len(), 1);
    }
}

#[cfg(test)]
mod import_cost_tests {
    use super::*;

    const UP: &str = r#"{ "name": "up", "version": "1.0.0", "orbitals": [{
      "name": "DocOrbital",
      "entity": { "name": "Doc", "persistence": "persistent", "collection": "docs", "fields": [{ "name": "id", "type": "string", "required": true }] },
      "traits": [{ "name": "DocView", "linkedEntity": "Doc",
        "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "OPEN" }],
          "transitions": [{ "from": "idle", "to": "idle", "event": "OPEN", "effects": [["render-ui", "main", { "type": "typography", "content": "x" }]] }] } }],
      "pages": [{ "name": "DocPage", "path": "/docs", "traits": [{ "ref": "DocView" }] }]__TYPES__
    }] }"#;

    fn user(name: &str) -> String {
        format!(
            r#"{{ "name": "{name}", "uses": [{{ "from": "./upstream.orb", "as": "Up" }}],
              "entity": "Up.orbitals.DocOrbital.entity", "traits": [],
              "reference": {{ "ref": "Up.orbitals.DocOrbital" }} }}"#
        )
    }

    /// (qualifications, share calls, final share passes excluded) of one resolve with `users` orbitals importing one file.
    fn run(types: &str, users: usize) -> (usize, usize) {
        let dir = tempfile::TempDir::new().expect("temp dir");
        std::fs::write(dir.path().join("upstream.orb"), UP.replace("__TYPES__", types)).unwrap();
        let orbitals: Vec<_> = (0..users).map(|i| user(&format!("U{i}"))).collect();
        let path = dir.path().join("consumer.orb");
        std::fs::write(&path, format!(r#"{{ "name": "c", "version": "1.0.0", "orbitals": [{}] }}"#, orbitals.join(","))).unwrap();
        let mut schema = crate::phases::parse::parse_file(&path).expect("parses");
        QUALIFICATIONS.with(|c| c.set(0));
        SHARE_CALLS.with(|c| c.set(0));
        inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inlines");
        (QUALIFICATIONS.with(|c| c.get()), SHARE_CALLS.with(|c| c.get()))
    }

    const TYPES: &str = r#", "types": { "Point": [{ "name": "x", "type": "number" }] }"#;

    #[test]
    fn an_import_is_qualified_once_however_many_orbitals_reference_it() {
        assert_eq!(run(TYPES, 3).0, 1);
        assert_eq!(run(TYPES, 1).0, 1);
    }

    #[test]
    fn control_an_import_without_types_is_never_qualified() {
        assert_eq!(run("", 3).0, 0);
    }

    #[test]
    fn the_nested_share_runs_when_the_import_is_used_again_not_when_it_is_first_loaded() {
        assert_eq!(run("", 1).1, 1, "only the final pass");
        assert_eq!(run("", 3).1, 2, "the final pass and one nested share at the second use");
    }
}

#[cfg(test)]
mod import_override_key_tests {
    use super::*;

    fn upstream(forward: bool) -> String {
        let (trait_config, read) = if forward {
            (r#", "config": { "title": { "type": "string", "default": "@config.label" } }"#, "@config.title")
        } else {
            ("", "fixed")
        };
        format!(
            r#"{{ "name": "up", "version": "1.0.0",
              "config": {{ "label": {{ "type": "string", "default": "base" }} }},
              "orbitals": [{{
                "name": "DocOrbital",
                "entity": {{ "name": "Doc", "persistence": "persistent", "collection": "docs", "fields": [{{ "name": "id", "type": "string", "required": true }}] }},
                "traits": [{{ "name": "DocView", "linkedEntity": "Doc"{trait_config},
                  "stateMachine": {{ "states": [{{ "name": "idle", "isInitial": true }}], "events": [{{ "key": "OPEN" }}],
                    "transitions": [{{ "from": "idle", "to": "idle", "event": "OPEN", "effects": [["render-ui", "main", {{ "type": "stat-card", "label": "{read}" }}]] }}] }} }}],
                "pages": [{{ "name": "DocPage", "path": "/docs", "traits": [{{ "ref": "DocView" }}] }}]
              }}] }}"#
        )
    }

    fn user(name: &str, label: &str) -> String {
        format!(
            r#"{{ "name": "{name}", "uses": [{{ "from": "./upstream.orb", "as": "Up", "config": {{ "label": {{ "type": "string", "default": "{label}" }} }} }}],
              "entity": "Up.orbitals.DocOrbital.entity", "traits": [],
              "reference": {{ "ref": "Up.orbitals.DocOrbital" }} }}"#
        )
    }

    fn without_ids(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => serde_json::Value::Object(
                map.into_iter()
                    .filter(|(k, _)| !(k == "id" || k == "sourcePage" || k == "ledger" || k.ends_with("Id") || k.ends_with("Ids")))
                    .map(|(k, v)| (k, without_ids(v)))
                    .collect(),
            ),
            serde_json::Value::Array(items) => serde_json::Value::Array(items.into_iter().map(without_ids).collect()),
            other => other,
        }
    }

    /// (inline count of the shared import, each user's orbital as JSON) of one resolve of `users` (name, label).
    fn run(forward: bool, users: &[(&str, &str)]) -> (usize, Vec<serde_json::Value>) {
        let dir = tempfile::TempDir::new().expect("temp dir");
        std::fs::write(dir.path().join("upstream.orb"), upstream(forward)).unwrap();
        let orbitals: Vec<_> = users.iter().map(|(name, label)| user(name, label)).collect();
        let path = dir.path().join("consumer.orb");
        std::fs::write(&path, format!(r#"{{ "name": "c", "version": "1.0.0", "orbitals": [{}] }}"#, orbitals.join(","))).unwrap();
        let mut schema = crate::phases::parse::parse_file(&path).expect("parses");
        IMPORT_INLINES.with(|c| c.set(0));
        inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inlines");
        let json = schema.orbitals.iter().map(|o| without_ids(serde_json::to_value(o).expect("json"))).collect();
        (IMPORT_INLINES.with(|c| c.get()), json)
    }

    #[test]
    fn an_override_no_trait_reads_inlines_the_import_once() {
        let (count, both) = run(false, &[("A", "one"), ("B", "two")]);
        assert_eq!(count, 1);
        assert_eq!(both[0], run(false, &[("A", "one")]).1[0]);
        assert_eq!(both[1], run(false, &[("B", "two")]).1[0]);
    }

    #[test]
    fn control_an_override_a_trait_forwards_keeps_one_inline_per_value() {
        let (count, both) = run(true, &[("A", "one"), ("B", "two")]);
        assert_eq!(count, 2);
        assert_ne!(both[0], both[1]);
        assert_eq!(both[1], run(true, &[("B", "two")]).1[0]);
    }
}

#[cfg(test)]
mod untouched_trait_sharing_tests {
    use orbital_core_base::json_value::from_json_value;
    use super::*;
    use serde_json::json;

    fn trait_with(name: &str, source: Option<&str>) -> Arc<TraitDefinition> {
        let mut def = json!({
            "name": name, "linkedEntity": "Row",
            "stateMachine": {
                "states": [{"name": "idle", "isInitial": true}],
                "events": [{"key": "GO"}],
                "transitions": [{"from": "idle", "to": "idle", "event": "GO"}]
            }
        });
        if let Some(source) = source {
            def["listens"] = json!([{"event": "PING", "triggers": "GO", "source": {"kind": "trait", "trait": source}}]);
        }
        Arc::new(from_json_value(&def).expect("trait"))
    }

    #[test]
    fn address_imported_traits_keeps_the_arc_of_a_trait_it_does_not_address() {
        let (plain, addressed) = (trait_with("Plain", None), trait_with("Listener", Some("Saver")));
        let held = (plain.clone(), addressed.clone());
        let mut orbital: Orbital = from_json_value(&json!({
            "name": "Consumer",
            "entity": {"name": "Row", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}]},
            "traits": []
        }))
        .expect("orbital");
        orbital.traits = vec![TraitReference::Inline(plain), TraitReference::Inline(addressed)];
        let imported: ImportedTraitNames = HashMap::from([(
            "Consumer".to_string(),
            HashMap::from([("Saver".to_string(), ("ThingsSaver".to_string(), "id_1".to_string()))]),
        )]);
        let mut orbitals = [orbital];
        address_imported_traits(&mut orbitals, &imported).expect("addresses");
        let (TraitReference::Inline(a), TraitReference::Inline(b)) = (&orbitals[0].traits[0], &orbitals[0].traits[1]) else {
            panic!("inline")
        };
        assert!(Arc::ptr_eq(a, &held.0));
        assert!(!Arc::ptr_eq(b, &held.1));
    }
}
