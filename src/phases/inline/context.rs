//! Reference parsing and the inline alias context.

use super::InlineError;
use orbital_core_base::schema::{
    ConfigField, EntityDefinition, EntityRef, ExpectDeclaration, Orbital, PageRef, PayloadField,
    ServiceRef, ThemeRef, TraitReference,
};
use std::collections::{BTreeMap, HashMap};

fn declares_id(tr: &TraitReference, want_id: &str) -> bool {
    match tr {
        TraitReference::Inline(_) | TraitReference::Bound { .. } => tr.trait_decl_id() == Some(want_id),
        TraitReference::Reference { ref_id: Some(rid), .. } => rid == want_id,
        TraitReference::Reference { ref_id: None, .. } => false,
    }
}

fn declares_name(tr: &TraitReference, trait_name: &str) -> bool {
    match tr {
        TraitReference::Inline(_) | TraitReference::Bound { .. } => tr.trait_name() == Some(trait_name),
        TraitReference::Reference { reference, binding, .. } => match (&binding.name, reference) {
            (Some(n), _) => n == trait_name,
            (None, Some(r)) => r.ends_with(&format!(".{}", trait_name)),
            (None, None) => false,
        },
    }
}

// ============================================================================
// Reference Parser
// ============================================================================

/// Parsed reference components
#[derive(Debug, Clone)]
pub(crate) enum ParsedReference {
    /// Alias.entity
    Entity { alias: String },
    /// Alias.traits.TraitName
    Trait { alias: String, name: String },
    /// Alias.pages.PageName
    Page { alias: String, name: String },
    /// Alias.theme
    Theme { alias: String },
    /// Alias.services.ServiceName
    Service { alias: String, name: String },
    /// Alias.orbitals.OrbitalName
    Orbital { alias: String, name: String },
}

/// Parse a reference string into components
pub(crate) fn parse_reference(reference: &str) -> Result<ParsedReference, InlineError> {
    let parts: Vec<&str> = reference.split('.').collect();

    if parts.len() < 2 {
        return Err(InlineError::InvalidReference(reference.to_string()));
    }

    let alias = parts[0].to_string();
    if !orbital_core_base::schema::is_pascal(&alias) {
        return Err(InlineError::InvalidReference(reference.to_string()));
    }
    let named = |name: &str| -> Result<String, InlineError> {
        if orbital_core_base::schema::is_pascal(name) {
            Ok(name.to_string())
        } else {
            Err(InlineError::InvalidReference(reference.to_string()))
        }
    };

    match parts[1] {
        "entity" => {
            if parts.len() != 2 {
                return Err(InlineError::InvalidReference(reference.to_string()));
            }
            Ok(ParsedReference::Entity { alias })
        }
        "traits" => {
            if parts.len() != 3 {
                return Err(InlineError::InvalidReference(reference.to_string()));
            }
            Ok(ParsedReference::Trait {
                alias,
                name: named(parts[2])?,
            })
        }
        "pages" => {
            if parts.len() != 3 {
                return Err(InlineError::InvalidReference(reference.to_string()));
            }
            Ok(ParsedReference::Page {
                alias,
                name: named(parts[2])?,
            })
        }
        "theme" => {
            if parts.len() != 2 {
                return Err(InlineError::InvalidReference(reference.to_string()));
            }
            Ok(ParsedReference::Theme { alias })
        }
        "services" => {
            if parts.len() != 3 {
                return Err(InlineError::InvalidReference(reference.to_string()));
            }
            Ok(ParsedReference::Service {
                alias,
                name: parts[2].to_string(),
            })
        }
        "orbitals" => {
            if parts.len() != 3 {
                return Err(InlineError::InvalidReference(reference.to_string()));
            }
            Ok(ParsedReference::Orbital {
                alias,
                name: named(parts[2])?,
            })
        }
        _ => Err(InlineError::InvalidReference(reference.to_string())),
    }
}

/// A reference's override map (`events`, `fields`, `type_args`) as the plain strings the rewriters read.
pub(crate) fn plain_text_map(
    map: &orbital_core_base::collections::IndexMap<orbital_core_base::schema::NonEmptyText, orbital_core_base::schema::NonEmptyText>,
) -> orbital_core_base::collections::IndexMap<String, String> {
    map.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// Plain strings written back into a reference's override map.
pub(crate) fn non_empty_text_map(
    map: &orbital_core_base::collections::IndexMap<String, String>,
) -> Result<
    orbital_core_base::collections::IndexMap<orbital_core_base::schema::NonEmptyText, orbital_core_base::schema::NonEmptyText>,
    InlineError,
> {
    use orbital_core_base::schema::NonEmptyText;
    let text = |value: &str| {
        NonEmptyText::new(value.to_string())
            .map_err(|e| InlineError::InvalidReference(format!("override map entry `{value}`: {e}")))
    };
    map.iter().map(|(k, v)| Ok((text(k)?, text(v)?))).collect()
}

// ============================================================================
// Inline Context
// ============================================================================

/// One imported behavior's orbitals plus the source label used in errors.
///
/// `orbitals` holds every orbital from the imported `.orb` — not just orbital
/// 0 — so a trait/page/service that lives in orbital 1+ of a multi-orbital
/// behavior (all 32 organism registries fit this shape) can still be found by
/// `Alias.traits.X` / `Alias.pages.X` / etc. See the bug fix in the module
/// doc above.
///
/// `source_label` is the human-readable name of the imported behavior (e.g.
/// `"std-arcade-game"` for `std/behaviors/std-arcade-game`). It appears in
/// `*NotFound` error messages instead of "orbital 0's name", which was
/// misleading once the resolver started searching all orbitals — the author
/// needs to know which imported behavior is missing the symbol.
#[derive(Clone)]
pub(crate) struct AliasEntry {
    /// Shared: one inlined import serves every orbital that uses it.
    pub(crate) orbitals: std::rc::Rc<Vec<Orbital>>,
    pub(crate) source_label: String,
    /// The name the imported behavior declares for itself: the scope its local type names are written in.
    pub(crate) behavior_name: String,
    pub(crate) source_path: Option<std::path::PathBuf>,
    /// Per orbital of this import: the (shell trait name, final trait name) pairs its own import resolution recorded.
    pub(crate) composed: std::rc::Rc<HashMap<String, Vec<(String, String)>>>,
    /// The memo key of the import this alias reads; two aliases of one import share it.
    pub(crate) import_key: Option<std::path::PathBuf>,
    /// Per orbital of this import, the copy with its local type names qualified: built once per import.
    pub(crate) qualified: QualifiedCache,
    /// Per trait of this import, what it says about entities: built once per import.
    pub(crate) facts: std::rc::Rc<super::trait_facts::ImportTraitFacts>,
}

pub(crate) type QualifiedCache = std::rc::Rc<std::cell::RefCell<HashMap<String, std::rc::Rc<Orbital>>>>;

/// An orbital as an importer reads it: the import's own, or the qualified copy the import holds.
pub(crate) enum UpstreamOrbital<'a> {
    Borrowed(&'a Orbital),
    Qualified(std::rc::Rc<Orbital>),
}

impl std::ops::Deref for UpstreamOrbital<'_> {
    type Target = Orbital;
    fn deref(&self) -> &Orbital {
        match self {
            Self::Borrowed(orbital) => orbital,
            Self::Qualified(orbital) => orbital,
        }
    }
}

/// Context for inlining references within an orbital
/// Uses owned copies to avoid borrow checker issues with loader cache
pub(crate) struct InlineContext {
    pub(crate) current_source_path: Option<std::path::PathBuf>,
    pub(crate) trait_origins: std::rc::Rc<std::cell::RefCell<crate::loader::SourceTraitOrigins>>,
    /// Mapping from alias to the full set of orbitals loaded under that alias.
    pub(crate) aliases: HashMap<String, AliasEntry>,
    /// When true, this orbital is being resolved as an IMPORT (not the
    /// top-level compilation target), so `@config.X` bindings inside resolved
    /// traits MUST NOT be substituted with the import's own declared defaults.
    /// The defaults are still folded into the resolved trait's `config[k].default`
    /// (so they carry forward as the new defaults), but the `@config.X` strings
    /// in the state machine are left intact so the consumer's
    /// `apply_overrides_to_trait` pass can replace them. Without this, a config
    /// override on a variation (consumer → variation → base) is clobbered by the
    /// variation's own default at import-load time. See the long note on
    /// `inline_orbital`'s `is_top_level` param.
    pub(crate) defer_config_subst: bool,
    /// When true, every resolved reference is recorded in `reference_pairs`
    /// with the upstream declaration as this context holds it.
    pub(crate) collect_references: bool,
    pub(crate) reference_pairs: std::cell::RefCell<Vec<super::ReferencePair>>,
    /// Type names a reference-form orbital took from its upstream, with the file that declares them.
    /// (shell trait name, final trait name) pairs the reference being resolved composed, drained per orbital.
    pub(crate) composed_names: std::cell::RefCell<Vec<(String, String)>>,
    pub(crate) pulled_type_files: std::cell::RefCell<Vec<(String, std::path::PathBuf)>>,
    /// The imported orbitals this orbital's call sites reference, as (alias, orbital name), in
    /// declaration order: `Alias.orbitals.Y`, the source orbital of each `Alias.traits.X`, and the
    /// orbital behind `Alias.entity`. An orbital nothing references contributes nothing.
    pub(crate) referenced_orbitals: Vec<(String, String)>,
    /// Per composed trait (by its name in this orbital), the binding knobs each of its effects read.
    pub(crate) knob_reads: std::cell::RefCell<Vec<(String, orbital_core_eval::link::overrides::EffectKnobRead)>>,
    /// The `os/` needs of the knob-reading guards the composed traits' substitutions found.
    pub(crate) gated_os_uses: std::cell::RefCell<orbital_core_eval::link::overrides::GatedOsUses>,
    pub(crate) refusals: std::cell::RefCell<orbital_core_eval::link::RefusalLog>,
    /// (alias, the `entities {}` entries its orbital reference applied): the orbital's redeclared traits take them too.
    pub(crate) reference_entities: Option<(String, orbital_core_base::collections::IndexMap<String, String>)>,
}

impl InlineContext {
    pub(crate) fn new() -> Self {
        Self {
            current_source_path: None,
            trait_origins: Default::default(),
            aliases: HashMap::new(),
            defer_config_subst: false,
            collect_references: false,
            reference_pairs: Default::default(),
            composed_names: Default::default(),
            pulled_type_files: Default::default(),
            referenced_orbitals: Vec::new(),
            knob_reads: Default::default(),
            gated_os_uses: Default::default(),
            refusals: Default::default(),
            reference_entities: None,
        }
    }

    pub(crate) fn trait_origin(
        &self,
        td: &orbital_core_base::schema::TraitDefinition,
        alias: &str,
    ) -> Option<crate::loader::SourceTraitOrigin> {
        let source_id = td
            .source_declaration
            .as_ref()
            .map(|s| &s.trait_id)
            .or(td.id.as_ref())?;
        let source_path = self
            .aliases
            .get(alias)
            .and_then(|entry| entry.source_path.clone());
        if let Some(path) = source_path.as_ref() {
            if let Some(origin) = td.id.as_ref().and_then(|id| {
                self.trait_origins
                    .borrow()
                    .get(&(path.clone(), id.clone()))
                    .cloned()
            }) {
                return Some(origin);
            }
        }
        Some(crate::loader::SourceTraitOrigin {
            root_callsite: None,
            trait_id: source_id.clone(),
            source_path,
            composed_at: None,
        })
    }

    pub(crate) fn record_composed_trait_origin(
        &self,
        td: &orbital_core_base::schema::TraitDefinition,
        origin: Option<crate::loader::SourceTraitOrigin>,
    ) {
        let composed_at = self.current_source_path.clone().zip(td.id.clone());
        self.record_trait_origin(
            td,
            origin.map(|o| crate::loader::SourceTraitOrigin { composed_at, ..o }),
        );
    }

    pub(crate) fn record_trait_origin(
        &self,
        td: &orbital_core_base::schema::TraitDefinition,
        origin: Option<crate::loader::SourceTraitOrigin>,
    ) {
        if let (Some(path), Some(id), Some(origin)) = (&self.current_source_path, &td.id, origin) {
            self.trait_origins
                .borrow_mut()
                .insert((path.clone(), id.clone()), origin);
        }
    }

    /// Back-compat helper for tests and call sites that import a single
    /// orbital. Wraps the orbital in an `AliasEntry` using the orbital's own
    /// `name` as the source label.
    #[allow(dead_code)] // used only by #[cfg(test)] call sites
    pub(crate) fn add_alias(&mut self, alias: &str, orbital: &Orbital) {
        let label = orbital.name.clone();
        self.aliases.insert(
            alias.to_string(),
            AliasEntry {
                orbitals: std::rc::Rc::new(vec![orbital.clone()]),
                behavior_name: label.clone(),
                source_label: label,
                source_path: None,
                composed: Default::default(),
                import_key: None,
                qualified: Default::default(),
                facts: Default::default(),
            },
        );
    }

    /// Register an alias whose imported behavior has multiple orbitals. The
    /// resolver searches every orbital in `orbitals` when resolving
    /// `Alias.traits.X`, `Alias.pages.X`, `Alias.services.X`, and
    /// `Alias.entity`. `source_label` is used only in error messages.
    pub(crate) fn add_alias_multi(
        &mut self,
        alias: &str,
        orbitals: impl Into<std::rc::Rc<Vec<Orbital>>>,
        source_label: String,
    ) {
        self.aliases.insert(
            alias.to_string(),
            AliasEntry {
                orbitals: orbitals.into(),
                behavior_name: source_label.clone(),
                source_label,
                source_path: None,
                composed: Default::default(),
                import_key: None,
                qualified: Default::default(),
                facts: Default::default(),
            },
        );
    }

    pub(crate) fn set_behavior_name(&mut self, alias: &str, behavior_name: String) {
        if let Some(entry) = self.aliases.get_mut(alias) {
            entry.behavior_name = behavior_name;
        }
    }

    /// The types the behavior behind a trait reference declares itself, qualified by that behavior (R13).
    pub(crate) fn local_types_for_trait_orbital(
        &self,
        alias: &str,
        trait_name: &str,
        trait_ref_id: Option<&str>,
    ) -> Option<super::qualify::LocalTypes> {
        let entry = self.aliases.get(alias)?;
        let types = self.get_types_for_trait_orbital(alias, trait_name, trait_ref_id);
        let local = super::qualify::LocalTypes::declared_by(&entry.behavior_name, &types);
        (!local.is_empty()).then_some(local)
    }

    /// The trait a use of `alias` reads, from the import's copy with its behavior's local type names qualified: the
    /// qualifier is the declaring behavior, so the import holds one qualified body for every use.
    pub(crate) fn local_types_qualified(&self, alias: &str, found: TraitReference) -> Result<TraitReference, InlineError> {
        if matches!(found, TraitReference::Reference { .. }) {
            return Ok(found);
        }
        let entry = self.get_entry(alias)?;
        let owner = entry.orbitals.iter().find_map(|orbital| {
            let index = orbital.traits.iter().position(|t| same_use(t, &found))?;
            Some((orbital, index))
        });
        let Some((orbital, index)) = owner else {
            return Ok(found);
        };
        if !entry.orbitals.iter().find(|o| o.name == orbital.name).is_some_and(|first| std::ptr::eq(first, orbital)) {
            return Ok(found);
        }
        match self.get_orbital(alias, &orbital.name)? {
            UpstreamOrbital::Qualified(qualified) => Ok(qualified.traits.get(index).cloned().unwrap_or(found)),
            UpstreamOrbital::Borrowed(_) => Ok(found),
        }
    }

    /// A use of `alias`'s import as an importer reads it: a shared use is the trait it stands for, linked once per import.
    pub(crate) fn linked_use(&self, alias: &str, found: TraitReference) -> Result<TraitReference, InlineError> {
        let facts = &self.get_entry(alias)?.facts;
        match facts.linked(&found).map_err(orbital_core_eval::link::overrides::LinkError::from)? {
            Some(linked) => Ok(TraitReference::Inline(linked)),
            None => Ok(found),
        }
    }

    /// The facts of a trait of `alias`'s import, as `get_trait` returned it.
    pub(crate) fn trait_facts(
        &self,
        alias: &str,
        td: &std::sync::Arc<orbital_core_base::schema::TraitDefinition>,
    ) -> std::rc::Rc<super::trait_facts::TraitFacts> {
        self.aliases.get(alias).expect("alias registered").facts.of(td)
    }

    /// The trait a use of `alias`'s import stands for, with its facts: an inline trait's facts are cached by its
    /// allocation, a bound use's trait is instantiated fresh and its facts are built uncached.
    pub(crate) fn use_facts(
        &self,
        alias: &str,
        tr: &TraitReference,
    ) -> Option<(std::sync::Arc<orbital_core_base::schema::TraitDefinition>, std::rc::Rc<super::trait_facts::TraitFacts>)> {
        match tr {
            TraitReference::Inline(td) => Some((std::sync::Arc::clone(td), self.trait_facts(alias, td))),
            TraitReference::Bound { .. } => orbital_core_eval::link::linked(tr).map(|td| {
                let facts = std::rc::Rc::new(super::trait_facts::TraitFacts::build_shared(&td));
                (td, facts)
            }),
            TraitReference::Reference { .. } => None,
        }
    }

    pub(crate) fn get_entry(&self, alias: &str) -> Result<&AliasEntry, InlineError> {
        self.aliases
            .get(alias)
            .ok_or_else(|| InlineError::UnknownAlias(alias.to_string()))
    }

    /// Find the entity belonging to the specific orbital that contains a
    /// given trait name. Used by the auto-merge logic: when a caller's trait
    /// ref points at `Alias.traits.X` with a `linkedEntity`, we need the
    /// entity from the orbital that owns trait `X` (not necessarily orbital 0).
    /// Returns `None` if the trait is not found or the owning orbital has no
    /// inline entity.
    ///
    /// `trait_ref_id` is the V4 dual-carry id sibling of the caller's ref
    /// (trait def `id`, or a `Reference`'s `ref_id`). When present it is
    /// tried FIRST against every orbital's trait id; only when it is absent
    /// or matches nothing does the existing name-based scan below run —
    /// so old imports without ids resolve exactly as before.
    pub(crate) fn get_entity_for_trait_orbital(
        &self,
        alias: &str,
        trait_name: &str,
        trait_ref_id: Option<&str>,
    ) -> Option<EntityDefinition> {
        let entry = self.aliases.get(alias)?;

        if let Some(want_id) = trait_ref_id {
            for orbital in entry.orbitals.iter() {
                let has_trait = orbital.traits.iter().any(|tr| declares_id(tr, want_id));
                if has_trait {
                    if let EntityRef::Inline(entity_def) = &orbital.entity {
                        return Some(entity_def.clone());
                    }
                }
            }
        }

        for orbital in entry.orbitals.iter() {
            let has_trait = orbital.traits.iter().any(|tr| declares_name(tr, trait_name));
            if has_trait {
                if let EntityRef::Inline(entity_def) = &orbital.entity {
                    return Some(entity_def.clone());
                }
            }
        }
        None
    }

    /// The imported orbital's OWN auxiliary entities (inline defs) for the
    /// orbital that carries `trait_name`. Companion to
    /// `get_entity_for_trait_orbital`: that returns the trait-bound primary,
    /// this returns the sibling entities the trait's body references by name
    /// (fetch/persist across a multi-entity atom). Same orbital-matching
    /// rules — `ref_id` first, then name.
    pub(crate) fn get_aux_entities_for_trait_orbital(
        &self,
        alias: &str,
        trait_name: &str,
        trait_ref_id: Option<&str>,
    ) -> Vec<EntityDefinition> {
        let Some(entry) = self.aliases.get(alias) else {
            return Vec::new();
        };
        let collect = |orbital: &Orbital| -> Vec<EntityDefinition> {
            orbital
                .auxiliary_entities
                .iter()
                .flatten()
                .filter_map(|e| match e {
                    EntityRef::Inline(def) => Some(def.clone()),
                    _ => None,
                })
                .collect()
        };
        if let Some(want_id) = trait_ref_id {
            for orbital in entry.orbitals.iter() {
                let has_trait = orbital.traits.iter().any(|tr| declares_id(tr, want_id));
                if has_trait {
                    return collect(orbital);
                }
            }
        }
        for orbital in entry.orbitals.iter() {
            let has_trait = orbital.traits.iter().any(|tr| declares_name(tr, trait_name));
            if has_trait {
                return collect(orbital);
            }
        }
        Vec::new()
    }

    /// The `expects` declarations of the orbital that owns an imported trait.
    ///
    /// Expectations must travel with an import for exactly the reason auxiliary
    /// entities do: `uses` inlines individual TRAITS, never orbitals, so an
    /// organism's `expects entity [identity] { … }` is otherwise invisible to the app
    /// composing it. The contract would then be checked only when the organism
    /// is validated STANDALONE — where its own roster satisfies it trivially —
    /// and a composing app whose roster lacks a field the organism reads off
    /// `@user` would validate clean. Merging the declarations onto the consuming
    /// orbital is what makes the host's roster actually get verified.
    pub(crate) fn get_expects_for_trait_orbital(
        &self,
        alias: &str,
        trait_name: &str,
        trait_ref_id: Option<&str>,
    ) -> Vec<ExpectDeclaration> {
        let Some(entry) = self.aliases.get(alias) else {
            return Vec::new();
        };
        let Some((orbital, _)) = Self::find_orbital_for_trait(entry, trait_name, trait_ref_id)
        else {
            return Vec::new();
        };
        orbital.expects.clone().unwrap_or_default()
    }

    /// The orbital that owns an imported trait (same matching as [`Self::get_expects_for_trait_orbital`]).
    pub(crate) fn get_trait_orbital(
        &self,
        alias: &str,
        trait_name: &str,
        trait_ref_id: Option<&str>,
    ) -> Option<&Orbital> {
        let entry = self.aliases.get(alias)?;
        Self::find_orbital_for_trait(entry, trait_name, trait_ref_id).map(|(orbital, _)| orbital)
    }

    /// The `types` map (Gap A struct aliases, `docs/Almadar_LOLO.md`) of the
    /// orbital that owns an imported trait — the LEXICAL scope a `::`
    /// struct-alias arg or a declared param default resolves against for a
    /// spliced trait. `inline_orbital`'s pre-pass merges the SPECIFIC alias
    /// shapes such a clause references onto the consuming orbital's own
    /// `types` map (never onto the trait itself), so the existing
    /// per-orbital sentinel-resolution pass — which only ever consults the
    /// CURRENT orbital's `types` — finds an alias declared in the imported
    /// atom's file. Same orbital-matching rules as `get_expects_for_trait_orbital`.
    pub(crate) fn get_types_for_trait_orbital(
        &self,
        alias: &str,
        trait_name: &str,
        trait_ref_id: Option<&str>,
    ) -> BTreeMap<String, Vec<PayloadField>> {
        let Some(entry) = self.aliases.get(alias) else {
            return BTreeMap::new();
        };
        let Some((orbital, _)) = Self::find_orbital_for_trait(entry, trait_name, trait_ref_id)
        else {
            return BTreeMap::new();
        };
        orbital.types.clone().unwrap_or_default()
    }

    /// §52 (C-RESOLVE-ATOM-MERGE-FIRST-ENTITY): the entity the trait's OWN
    /// `->` binding names, resolved across the owning orbital's primary AND
    /// auxiliary entities. Falls back to the orbital's primary — the
    /// historical `get_entity_for_trait_orbital` result — when the trait
    /// declares no binding or the name matches nothing, so every
    /// single-entity source resolves exactly as before. Same
    /// orbital-matching rules: `ref_id` first, then name.
    pub(crate) fn get_bound_entity_for_trait_orbital(
        &self,
        alias: &str,
        trait_name: &str,
        trait_ref_id: Option<&str>,
    ) -> Option<EntityDefinition> {
        self.get_declared_binding_for_trait_orbital(alias, trait_name, trait_ref_id)
            .or_else(|| self.get_entity_for_trait_orbital(alias, trait_name, trait_ref_id))
    }

    /// The entity the trait's own `->` binding names in its atom; `None` without one.
    pub(crate) fn get_declared_binding_for_trait_orbital(
        &self,
        alias: &str,
        trait_name: &str,
        trait_ref_id: Option<&str>,
    ) -> Option<EntityDefinition> {
        let entry = self.aliases.get(alias)?;
        let (orbital, matched) = Self::find_orbital_for_trait(entry, trait_name, trait_ref_id)?;
        let linked = orbital_core_eval::link::linked(matched);
        let bound = match matched {
            TraitReference::Inline(_) | TraitReference::Bound { .. } => linked.as_ref().and_then(|def| def.linked_entity.as_deref()),
            TraitReference::Reference { binding, .. } => binding.linked_entity.as_deref(),
        };
        let name = bound?;
        orbital.entity_refs().find_map(|entity| match entity {
            EntityRef::Inline(e) if e.name == name => Some(e.clone()),
            _ => None,
        })
    }

    /// §B4-R5: the declared `config {}` of the orbital that OWNS an imported
    /// trait — the rung a `Alias.traits.X` reference falls through to when
    /// neither the consumer's embedder chain nor its own `orbital.config`
    /// resolves one of the trait's `@config.<knob>` forwards. Mirrors
    /// `get_expects_for_trait_orbital`/`get_types_for_trait_orbital`: same
    /// orbital-matching rules (`trait_ref_id` first, then the name scan),
    /// same shared `find_orbital_for_trait` lookup — one owner for "which
    /// orbital declares this trait".
    pub(crate) fn get_orbital_config_for_trait(
        &self,
        alias: &str,
        trait_name: &str,
        trait_ref_id: Option<&str>,
    ) -> Option<orbital_core_base::collections::IndexMap<String, ConfigField>> {
        let entry = self.aliases.get(alias)?;
        let (orbital, _) = Self::find_orbital_for_trait(entry, trait_name, trait_ref_id)?;
        orbital.config.clone()
    }

    /// Locate the orbital under `entry` that carries `trait_name` and the
    /// matched trait itself — `trait_ref_id` first, then the name scan, the
    /// same precedence `get_entity_for_trait_orbital` applies.
    fn find_orbital_for_trait<'a>(
        entry: &'a AliasEntry,
        trait_name: &str,
        trait_ref_id: Option<&str>,
    ) -> Option<(&'a Orbital, &'a TraitReference)> {
        if let Some(want_id) = trait_ref_id {
            for orbital in entry.orbitals.iter() {
                let matched = orbital.traits.iter().find(|tr| declares_id(tr, want_id));
                if let Some(tr) = matched {
                    return Some((orbital, tr));
                }
            }
        }
        for orbital in entry.orbitals.iter() {
            let matched = orbital.traits.iter().find(|tr| declares_name(tr, trait_name));
            if let Some(tr) = matched {
                return Some((orbital, tr));
            }
        }
        None
    }

    /// V4: resolve a trait by its dual-carry `ref_id` (an imported
    /// `TraitDefinition.id`, or a same-alias `Reference`'s own `ref_id`)
    /// instead of by name. Returns `None` — not an error — when nothing
    /// matches, so callers try this first and fall back to `get_trait` by
    /// name unchanged; this never replaces the name path.
    pub(crate) fn get_trait_by_ref_id(&self, alias: &str, ref_id: &str) -> Option<TraitReference> {
        let entry = self.aliases.get(alias)?;
        for orbital in entry.orbitals.iter() {
            for trait_ref in &orbital.traits {
                match trait_ref {
                    TraitReference::Inline(trait_def) => {
                        if trait_def.id.as_deref() == Some(ref_id) {
                            return Some(TraitReference::Inline(trait_def.clone()));
                        }
                    }
                    TraitReference::Bound { binding, body } => {
                        if binding.id.as_deref().or(body.id.as_deref()) == Some(ref_id) {
                            return Some(trait_ref.clone());
                        }
                    }
                    TraitReference::Reference {
                        ref_id: rid,
                        binding,
                        ..
                    } => {
                        let id = &binding.id;
                        // Match the entry's TARGET id (transitive re-export
                        // semantics) OR its LOCAL declaration id (the
                        // composed-surface backbone mints one per Reference
                        // declaration, and cross-file refIds now resolve to it).
                        if rid.as_deref() == Some(ref_id) || id.as_deref() == Some(ref_id) {
                            return Some(trait_ref.clone());
                        }
                    }
                }
            }
        }
        None
    }

    /// V4: resolve a page by its dual-carry `refId` instead of by name.
    /// Returns `None` when nothing matches so callers fall back to
    /// `get_page` by name unchanged.
    pub(crate) fn get_page_by_ref_id(&self, alias: &str, ref_id: &str) -> Option<PageRef> {
        let entry = self.aliases.get(alias)?;
        for orbital in entry.orbitals.iter() {
            if let Some(pages) = &orbital.pages {
                for page_ref in pages {
                    if let PageRef::Inline(page_def) = page_ref {
                        if page_def.id.as_deref() == Some(ref_id) {
                            return Some(PageRef::Inline(page_def.clone()));
                        }
                    }
                }
            }
        }
        None
    }

    /// V4: resolve an entity by its dual-carry `extendsId` instead of by
    /// alias-only lookup. Searches each orbital's primary AND auxiliary
    /// entities. Returns `None` when nothing matches so callers fall back
    /// to `get_entity` (alias's first orbital) unchanged.
    pub(crate) fn get_entity_by_extends_id(
        &self,
        alias: &str,
        extends_id: &str,
    ) -> Option<EntityDefinition> {
        let entry = self.aliases.get(alias)?;
        for orbital in entry.orbitals.iter() {
            if let EntityRef::Inline(e) = &orbital.entity {
                if e.id.as_deref() == Some(extends_id) {
                    return Some(e.clone());
                }
            }
            if let Some(aux) = &orbital.auxiliary_entities {
                for a in aux {
                    if let EntityRef::Inline(e) = a {
                        if e.id.as_deref() == Some(extends_id) {
                            return Some(e.clone());
                        }
                    }
                }
            }
        }
        None
    }

    /// Find an entity definition by NAME across an alias's orbitals, searching
    /// each orbital's primary entity AND its auxiliary entities. Used when a
    /// sibling-pulled no-rebind trait keeps its own bound entity (e.g. a
    /// step-flow's `ProgressVerticalView`): that entity lives in the source
    /// behavior's auxiliary list after the source was recursively inlined, and
    /// must be carried into the consumer that pulls the sibling.
    pub(crate) fn reference_orbital(&mut self, alias: &str, orbital: &str) {
        let key = (alias.to_string(), orbital.to_string());
        if !self.referenced_orbitals.contains(&key) {
            self.referenced_orbitals.push(key);
        }
    }

    /// The entity `bound` a sibling pulled beside `parent` in `alias` is bound to, found by declared
    /// linkage: the orbital that declares `parent`, then the other orbitals the call site references.
    /// Two referenced orbitals declaring `bound` with different fields are ambiguous.
    pub(crate) fn sibling_bound_entity(
        &self,
        alias: &str,
        parent: &str,
        sibling: &str,
        bound: &str,
        path: &str,
    ) -> Result<Option<EntityDefinition>, InlineError> {
        let Some(entry) = self.aliases.get(alias) else {
            return Ok(None);
        };
        let declared = |orbital: &Orbital| -> Option<EntityDefinition> {
            orbital.entity_refs()
                .find_map(|e| match e {
                    EntityRef::Inline(e) if e.name == bound => Some(e.clone()),
                    _ => None,
                })
        };
        let declares_trait = |orbital: &Orbital, name: &str| {
            orbital
                .traits
                .iter()
                .any(|t| match t {
                    TraitReference::Inline(_) | TraitReference::Bound { .. } => t.trait_name() == Some(name),
                    TraitReference::Reference { .. } => false,
                })
        };
        let home = entry
            .orbitals
            .iter()
            .find(|o| declares_trait(o, parent))
            .or_else(|| entry.orbitals.iter().find(|o| declares_trait(o, sibling)));
        if let Some(found) = home.and_then(declared) {
            return Ok(Some(found));
        }
        let mut found: Vec<(&str, &str, EntityDefinition)> = Vec::new();
        for (a, name) in &self.referenced_orbitals {
            if a == alias && home.is_some_and(|h| &h.name == name) {
                continue;
            }
            let Some(orbital) = self
                .aliases
                .get(a)
                .and_then(|e| e.orbitals.iter().find(|o| &o.name == name))
            else {
                continue;
            };
            if let Some(def) = declared(orbital) {
                found.push((a.as_str(), name.as_str(), def));
            }
        }
        let Some((first_alias, first_name, first)) = found.first() else {
            return Ok(None);
        };
        let shape =
            |d: &EntityDefinition| serde_json::to_value(&d.fields).expect("fields serialize");
        let first_shape = shape(first);
        if let Some((second_alias, second_name, _)) = found
            .iter()
            .skip(1)
            .find(|(_, _, d)| shape(d) != first_shape)
        {
            return Err(InlineError::AmbiguousSiblingEntity {
                entity: bound.to_string(),
                first: format!("{first_alias}.orbitals.{first_name}"),
                second: format!("{second_alias}.orbitals.{second_name}"),
                path: path.to_string(),
            });
        }
        Ok(Some(first.clone()))
    }

    pub(crate) fn get_entity(&self, alias: &str) -> Result<EntityRef, InlineError> {
        let entry = self.get_entry(alias)?;

        // `Alias.entity` is historically the first orbital's entity — every
        // std atom/molecule has exactly one orbital, so this preserves
        // long-standing behaviour. For multi-orbital imports the first
        // orbital is treated as the "primary" entity. Callers that need a
        // specific orbital's entity go through the trait/page/service
        // lookups which do iterate all orbitals.
        let Some(orbital) = entry.orbitals.first() else {
            return Err(InlineError::EntityNotFound(entry.source_label.clone()));
        };

        match &orbital.entity {
            EntityRef::Inline(entity) => Ok(EntityRef::Inline(entity.clone())),
            EntityRef::Reference(_) | EntityRef::Extends(_) => {
                // The referenced orbital itself still has a non-inline
                // entity (Reference or Extends). The inline phase processes
                // imports breadth-first via the loader, so by the time the
                // alias is added to this context the upstream entity should
                // already be Inline. If it isn't, the import order is wrong
                // or the upstream registry produced a non-inline entity —
                // either way the molecule cannot resolve it here. Surface
                // the same EntityNotFound the original `Reference` arm
                // returned so callers don't need a new error variant.
                Err(InlineError::EntityNotFound(entry.source_label.clone()))
            }
        }
    }

    pub(crate) fn get_trait(&self, alias: &str, name: &str) -> Result<TraitReference, InlineError> {
        let entry = self.get_entry(alias)?;

        // Iterate every orbital of the imported behavior. Traits with a given
        // name are unique across a single behavior's orbitals by convention;
        // the first match wins if duplicates somehow appear.
        for orbital in entry.orbitals.iter() {
            for trait_ref in &orbital.traits {
                match trait_ref {
                    TraitReference::Inline(trait_def) => {
                        if trait_def.name == name {
                            return Ok(TraitReference::Inline(trait_def.clone()));
                        }
                    }
                    TraitReference::Bound { .. } => {
                        if trait_ref.trait_name() == Some(name) {
                            return Ok(trait_ref.clone());
                        }
                    }
                    TraitReference::Reference {
                        reference,
                        binding,
                        ..
                    } => {
                        let trait_name = &binding.name;
                        // Check if the reference matches or name matches
                        if trait_name.as_deref() == Some(name) {
                            // Return as-is - it's still a reference that might need further resolution
                            return Ok(trait_ref.clone());
                        }
                        if let Some(ref_str) = reference {
                            // If ref matches the pattern we're looking for
                            if ref_str.ends_with(&format!(".{}", name)) {
                                return Ok(trait_ref.clone());
                            }
                        }
                    }
                }
            }
        }

        Err(InlineError::TraitNotFound(
            name.to_string(),
            entry.source_label.clone(),
        ))
    }

    /// The trait `name` as the orbital of `alias` declaring the trait `beside` has it; the
    /// alias-wide lookup ([`Self::get_trait`]) only when no orbital declaring `beside` has it.
    /// Two orbitals composing one atom each hold that atom's traits under the same names.
    pub(crate) fn get_trait_beside(
        &self,
        alias: &str,
        beside: &str,
        name: &str,
    ) -> Result<TraitReference, InlineError> {
        let entry = self.get_entry(alias)?;
        let declares = |traits: &[TraitReference], wanted: &str| {
            traits.iter().find_map(|t| match t {
                TraitReference::Inline(_) | TraitReference::Bound { .. } => (t.trait_name() == Some(wanted)).then(|| t.clone()),
                TraitReference::Reference { .. } => None,
            })
        };
        for orbital in entry.orbitals.iter() {
            if declares(&orbital.traits, beside).is_some() {
                if let Some(found) = declares(&orbital.traits, name) {
                    return Ok(found);
                }
            }
        }
        self.get_trait(alias, name)
    }

    pub(crate) fn get_page(&self, alias: &str, name: &str) -> Result<PageRef, InlineError> {
        let entry = self.get_entry(alias)?;

        // Iterate every orbital — pages, like traits, may live in orbital
        // 1+ of a multi-orbital behavior.
        for orbital in entry.orbitals.iter() {
            if let Some(pages) = &orbital.pages {
                for page_ref in pages {
                    match page_ref {
                        PageRef::Inline(page_def) => {
                            if page_def.name == name {
                                return Ok(PageRef::Inline(page_def.clone()));
                            }
                        }
                        PageRef::Object(obj) => {
                            // Object references need further resolution
                            if obj.reference.ends_with(&format!(".{}", name)) {
                                return Ok(page_ref.clone());
                            }
                        }
                        PageRef::Reference(ref_str) => {
                            if ref_str.ends_with(&format!(".{}", name)) {
                                return Ok(page_ref.clone());
                            }
                        }
                    }
                }
            }
        }

        Err(InlineError::PageNotFound(
            name.to_string(),
            entry.source_label.clone(),
        ))
    }

    pub(crate) fn get_theme(&self, alias: &str) -> Result<ThemeRef, InlineError> {
        let entry = self.get_entry(alias)?;

        // Theme lives at the schema level in `.orb` files, but the loader
        // currently surfaces each orbital individually. Search every orbital
        // for an inline theme; the first match wins.
        for orbital in entry.orbitals.iter() {
            match &orbital.theme {
                Some(ThemeRef::Inline(theme)) => return Ok(ThemeRef::Inline(theme.clone())),
                _ => continue,
            }
        }
        Err(InlineError::ThemeNotFound(entry.source_label.clone()))
    }

    pub(crate) fn get_service(&self, alias: &str, name: &str) -> Result<ServiceRef, InlineError> {
        let entry = self.get_entry(alias)?;

        // Iterate every orbital — services, like traits/pages, may live in
        // orbital 1+ of a multi-orbital behavior.
        for orbital in entry.orbitals.iter() {
            if let Some(services) = &orbital.services {
                for service_ref in services {
                    match service_ref {
                        ServiceRef::Inline(service_def) => {
                            if service_def.name() == name {
                                return Ok(ServiceRef::Inline(service_def.clone()));
                            }
                        }
                        ServiceRef::Object(obj) => {
                            // Object references inside the upstream registry
                            // need further resolution. Mirrors the PageRef::Object
                            // case in `get_page` above.
                            if obj.reference.ends_with(&format!(".{}", name)) {
                                return Ok(service_ref.clone());
                            }
                        }
                        ServiceRef::Reference(ref_str) => {
                            if ref_str.ends_with(&format!(".{}", name)) {
                                return Ok(service_ref.clone());
                            }
                        }
                    }
                }
            }
        }

        Err(InlineError::ServiceNotFound(
            name.to_string(),
            entry.source_label.clone(),
        ))
    }

    /// Look up an orbital by name within an imported behavior — the
    /// orbital-keyed twin of `get_trait`/`get_page`/`get_service`. The
    /// returned `Orbital` is already fully inlined: `add_alias_multi` only
    /// ever stores orbitals that have themselves been through
    /// `inline_orbital` (recursively, for every loaded import), so a
    /// reference-form orbital among `entry.orbitals` has already had its own
    /// `reference` resolved by the time this runs — nested orbital-imports
    /// come for free.
    pub(crate) fn get_orbital(&self, alias: &str, name: &str) -> Result<UpstreamOrbital<'_>, InlineError> {
        let entry = self.get_entry(alias)?;
        let orbital = entry
            .orbitals
            .iter()
            .find(|o| o.name == name)
            .ok_or_else(|| InlineError::OrbitalNotFound(name.to_string(), entry.source_label.clone()))?;
        let Some(types) = orbital.types.as_ref() else {
            return Ok(UpstreamOrbital::Borrowed(orbital));
        };
        let local = super::qualify::LocalTypes::declared_by(&entry.behavior_name, types);
        if local.is_empty() {
            return Ok(UpstreamOrbital::Borrowed(orbital));
        }
        let mut cache = entry.qualified.borrow_mut();
        if !cache.contains_key(name) {
            let mut copy = orbital.clone();
            local.orbital(&mut copy)?;
            cache.insert(name.to_string(), std::rc::Rc::new(copy));
        }
        Ok(UpstreamOrbital::Qualified(std::rc::Rc::clone(&cache[name])))
    }
}

/// Whether two uses are one use of one import: the same allocations.
pub(crate) fn same_use(a: &TraitReference, b: &TraitReference) -> bool {
    match (a, b) {
        (TraitReference::Inline(x), TraitReference::Inline(y)) => std::sync::Arc::ptr_eq(x, y),
        (TraitReference::Bound { body: x, binding: p }, TraitReference::Bound { body: y, binding: q }) => {
            std::sync::Arc::ptr_eq(x, y) && std::sync::Arc::ptr_eq(p, q)
        }
        _ => false,
    }
}
