//! Resolve Phase
//!
//! Resolves all references and produces the final OIR (Orbital Intermediate Representation).

use orbital_core_base::json_value::{from_json_value};
use crate::phases::embed_graph::EmbedGraph;
use orbital_core_base::ir::{
    OirBindingRoot, OirCardinality, OirConfigFieldType, OirConstraint, OirEffect, OirEmit,
    OirEntity, OirEvent, OirEventScope, OirExpr, OirField, OirInterval, OirListener, OirMetadata,
    OirModule, OirPage, OirPattern, OirPayloadField, OirPersistence, OirRelation, OirSection,
    OirState, OirTick, OirTrait, OirTraitBinding, OirTraitSource, OirTransition, OirTransitionFrom,
    OirType, OirValue,
};
use orbital_core_base::schema::{
    Cardinality, EntityDefinition, EntityRef, FieldDefinition, FieldType, OrbitalSchema,
    PageDefinition, PageRef, SExpression, SectionDefinition, ServiceRef, StringOrArray, ThemeRef,
    TraitDefinition, TraitReference, TransitionDefinition,
};
use orbital_core_eval::lower::{ExprLowerer, LowerError};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};
use thiserror::Error;

/// Resolution error
#[derive(Debug, Error)]
pub enum ResolveError {
    #[error("Failed to resolve entity reference: {0}")]
    EntityNotFound(String),

    #[error("Failed to resolve trait reference: {0}")]
    TraitNotFound(String),

    #[error("Failed to resolve type: {0}")]
    InvalidType(String),

    #[error("Failed to resolve S-expression: {0}")]
    InvalidSExpr(String),

    #[error("Relation field '{field}' declares `@display {display}`, but entity '{target}' has no field '{display}'")]
    RelationDisplayUnknown {
        field: String,
        target: String,
        display: String,
    },
    #[error("Failed to resolve type: {0}")]
    NoShape(#[from] orbital_core_base::ir::types::ShapeError),

    #[error("Invalid tick interval '{0}': expected 'frame', a duration ('5ms'/'5s'/'1m'/'1h'), or a 5-field cron expression")]
    InvalidTickInterval(String),

    #[error("Type '{0}' is declared with different shapes by two orbitals of this program; a declared type name has one shape in a program, so rename one of them")]
    ConflictingTypeAlias(String),

    #[error("Failed to stamp entity fields: {0}")]
    FieldStamp(#[from] orbital_core_base::language::field_stamp::FieldStampError),
}

/// A schema id map (unordered) as the IR's, keys sorted so the IR is deterministic.
fn sorted_id_map(map: &orbital_core_base::collections::IndexMap<String, String>) -> orbital_core_base::ir::OirIdMap {
    let mut entries: Vec<(String, String)> =
        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    entries.sort();
    entries.into_iter().collect()
}

impl From<LowerError> for ResolveError {
    fn from(error: LowerError) -> Self {
        match error {
            LowerError::InvalidSExpr(message) => ResolveError::InvalidSExpr(message),
        }
    }
}

/// Resolve a schema to OIR
pub fn resolve_to_oir(schema: &OrbitalSchema) -> Result<OirModule, ResolveError> {
    refuse_conflicting_aliases(schema)?;
    let mut resolver = Resolver::new(schema);
    let mut module = resolver.resolve()?;
    let predictions = super::await_render::predict_await_renders(schema);
    if !predictions.is_empty() {
        for oir_trait in &mut module.traits {
            for (idx, transition) in oir_trait.transitions.iter_mut().enumerate() {
                if let Some(renders) = predictions.get(&(oir_trait.name.clone(), idx)) {
                    transition.await_render = renders.clone();
                }
            }
        }
    }
    Ok(module)
}

/// Lower a standalone expression through the one canonical lowering
/// (`orbital_core::lower`).
pub fn resolve_sexpr_standalone(sexpr: &SExpression) -> Result<OirExpr, ResolveError> {
    Ok(orbital_core_eval::lower::lower_sexpr(sexpr)?)
}

/// Resolver state
pub struct Resolver<'a> {
    schema: &'a OrbitalSchema,
    /// Named struct types discovered while resolving entity/payload fields —
    /// see `OirModule::named_types`'s doc for the registration rule. Interior
    /// mutability because every resolve method below is `&self` (recursive
    /// descent shares the same borrow); flushed into the module at the end
    /// of `resolve()`.
    named_types: RefCell<BTreeMap<String, OirType>>,
    /// Names currently being looked up in `schema.orbitals[].types` (Gap A)
    /// to build a `named_types` entry — guards MUTUAL recursion (`type A = {
    /// b : B }`, `type B = { a : A }`): computing A's shape by name-lookup
    /// recurses into B's shape, which itself contains a `TypeRef` back to A;
    /// without this, that recursion never terminates (A isn't in
    /// `named_types` yet — it's still being computed). A name found here
    /// mid-lookup is left as a bare `TypeRef` for THIS occurrence; the outer
    /// frame that's already computing it owns the eventual registration.
    named_types_in_progress: RefCell<HashSet<String>>,
    /// Every entity name declared by this schema (primary + auxiliary, across
    /// every orbital) — computed once so `payload_field_to_oir_type` can tell
    /// "this payload field's `entity` marker names a real declared entity"
    /// from "this is an out-of-scope/foreign name the flattener stamped
    /// defensively". Mirrors exactly the entities `resolve()` itself pushes
    /// into `OirModule.entities` (`get_entity_from_ref` on `orbital.entity` +
    /// `orbital.auxiliary_entities`), so the two never disagree.
    entity_names: HashSet<String>,
    /// Every shared block of the program lowered once for the whole resolve.
    lowering: orbital_core_eval::lower::LowerSession,
}

impl<'a> Resolver<'a> {
    fn new(schema: &'a OrbitalSchema) -> Self {
        Self {
            schema,
            named_types: RefCell::new(BTreeMap::new()),
            named_types_in_progress: RefCell::new(HashSet::new()),
            entity_names: declared_entity_names(schema),
            lowering: orbital_core_eval::lower::LowerSession::default(),
        }
    }

    /// Borrow the four pieces `register_named_type_children` /
    /// `payload_field_to_oir_type` / `lookup_named_type_shape` need, bundled
    /// as one `NamedTypeCtx`.
    fn named_type_ctx(&self) -> NamedTypeCtx<'_> {
        NamedTypeCtx {
            schema: self.schema,
            named_types: &self.named_types,
            in_progress: &self.named_types_in_progress,
            entity_names: &self.entity_names,
        }
    }

    /// Get entity definition from EntityRef
    fn get_entity_from_ref<'b>(
        &'b self,
        entity_ref: &'a EntityRef,
    ) -> Option<&'a EntityDefinition> {
        match entity_ref {
            EntityRef::Inline(entity) => Some(entity),
            EntityRef::Reference(_ref_str) => {
                // Format: "Alias.entity" - for now, we don't support external loading in the resolver
                // This would be handled by a pre-processing step that loads external orbitals
                // and replaces references with inline definitions
                None
            }
            EntityRef::Extends(_) => {
                // Phase 3.5.G.A.5: `EntityRef::Extends` is rewritten to
                // `EntityRef::Inline` by `inline_entity` before the resolve
                // phase runs. If an Extends survives into the resolver
                // there is no upstream entity to inline against, so the
                // resolver returns None just like it does for `Reference`.
                None
            }
        }
    }

    /// The route page a PageRef declares; protocol pages (http, stdio, boot) are endpoints, not routes, and stay in the schema
    fn get_page_from_ref<'b>(&'b self, page_ref: &'a PageRef) -> Option<&'a PageDefinition> {
        match page_ref {
            PageRef::Inline(page) => page.is_route().then_some(page),
            PageRef::Reference(_) | PageRef::Object(_) => {
                // References would be resolved by pre-processing step
                None
            }
        }
    }

    fn resolve(&mut self) -> Result<OirModule, ResolveError> {
        let version = self
            .schema
            .version
            .clone()
            .unwrap_or_else(|| "1.0.0".to_string());
        let mut module = OirModule::new(&self.schema.name, version);
        module.locales = self.schema.locales.iter().flatten().map(ToString::to_string).collect();
        module.site = self.schema.site.clone();
        module.sign_up = self.schema.sign_up;
        module.description = self.schema.description.clone();

        // Carry `expects` names into the IR so OIR-level existence checks can
        // tell a promised entity from an undefined one (see the field doc on
        // `OirModule::expected_entities`). Names only — never an `OirEntity`.
        for orbital in &self.schema.orbitals {
            let Some(expects) = &orbital.expects else {
                continue;
            };
            for expectation in expects {
                let name = match expectation {
                    orbital_core_base::schema::ExpectDeclaration::Entity { name, .. } => Some(name),
                    orbital_core_base::schema::ExpectDeclaration::Identity { name, .. } => {
                        name.as_ref()
                    }
                    _ => None,
                };
                if let Some(name) = name {
                    if !module.expected_entities.iter().any(|n| n == name) {
                        module.expected_entities.push(name.clone());
                    }
                }
            }
        }

        // Resolve entities from all orbitals (only inline entities)
        for orbital in &self.schema.orbitals {
            if let Some(entity) = self.get_entity_from_ref(&orbital.entity) {
                let mut resolved = self.resolve_entity(entity)?;
                resolved.orbital_name = orbital.name.clone();
                module.entities.push(resolved);
            }
            // Gap #22 — auxiliary entities are imported atom entities
            // surfaced when a trait reference omits the `-> Entity` rebind.
            // They get the same OirEntity treatment as the primary entity
            // so codegen emits their TypeScript types + Zod schemas and
            // runtime registers persistence for them.
            if let Some(aux_list) = &orbital.auxiliary_entities {
                for aux_ref in aux_list {
                    if let Some(aux_entity) = self.get_entity_from_ref(aux_ref) {
                        let mut resolved = self.resolve_entity(aux_entity)?;
                        resolved.orbital_name = orbital.name.clone();
                        module.entities.push(resolved);
                    }
                }
            }
            // Note: EntityRef::Reference would be resolved by pre-processing
        }

        // Access is a property of the DATA, so an entity that declares no
        // directive adopts the one declared on its `persistent:` collection —
        // otherwise a spliced-in atom entity sharing the organism's collection
        // emits no policy const and the generated server serves it ALLOW-ALL
        // (`R-SHADOW-ENTITY-SHARES-COLLECTION-DIRECTIVES-DONT-APPLY`).
        module.resolve_collection_policy_inheritance();

        // Resolve inline traits from orbitals. Stamp each with its
        // owning orbital name so codegen / runtime can build the
        // qualified `Orbital.Trait` bus scope (gap #13). Without this,
        // the IR's flat trait list erases orbital boundaries and bus
        // qualification can't disambiguate same-named traits across
        // orbitals.
        for orbital in &self.schema.orbitals {
            // Same embed graph `@config.<knob>` forwarding uses
            // (`inline/trait.rs`, `forwarded_sibling_config_from`) — one
            // walk, so "who embeds whom" can't disagree between the two
            // consumers. Built per-orbital since `@trait.X` references
            // never cross an orbital boundary.
            let embed_graph = EmbedGraph::build(&orbital.traits);
            for trait_ref in &orbital.traits {
                if let TraitReference::Inline(trait_def) = trait_ref {
                    let mut resolved = self.resolve_trait(trait_def)?;
                    self.stamp_entity_fields(orbital, &mut resolved)?;
                    resolved.orbital_name = orbital.name.clone();
                    for ev in &mut resolved.events {
                        if let Some(input) = ev.external.as_mut() {
                            input.orbital = orbital.name.clone();
                        }
                    }
                    resolved.host_trait = embed_graph
                        .direct_host(&trait_def.name)
                        .map(|s| s.to_string());
                    module.traits.push(resolved);
                }
            }
        }

        // Resolve pages from orbitals (only inline pages)
        for orbital in &self.schema.orbitals {
            if let Some(pages) = &orbital.pages {
                for page_ref in pages {
                    if let Some(page) = self.get_page_from_ref(page_ref) {
                        module.pages.push(self.resolve_page(page)?);
                    }
                    // Note: PageRef::Reference would be resolved by pre-processing
                }
            }
        }

        // Every theme the program declares ships its CSS (an inline theme as written, a preset key as the installed
        // preset); the first app-level or orbital theme is the default.
        let presets = orbital_core_base::theme::ThemePresets::installed();
        if module.default_theme.is_none() {
            module.default_theme = self
                .schema
                .theme
                .iter()
                .chain(self.schema.orbitals.iter().filter_map(|o| o.theme.as_ref()))
                .find_map(|theme_ref| match theme_ref {
                    ThemeRef::Inline(theme) => Some(format!("{}-light", theme.name)),
                    ThemeRef::Reference(key) if key.is_empty() => None,
                    ThemeRef::Reference(key) => Some(key.clone()),
                });
        }
        module.themes.extend(orbital_core_base::theme::program_theme_definitions(&self.schema, presets));

        // Collect services from orbitals (only inline services, skip duplicates)
        let mut seen_services = std::collections::HashSet::new();
        for orbital in &self.schema.orbitals {
            if let Some(services) = &orbital.services {
                for service_ref in services {
                    if let ServiceRef::Inline(service) = service_ref {
                        let service_name = match service {
                            orbital_core_base::schema::ServiceDefinition::Rest(r) => r.name.clone(),
                            orbital_core_base::schema::ServiceDefinition::Socket(s) => {
                                s.name.clone()
                            }
                            orbital_core_base::schema::ServiceDefinition::Mcp(m) => m.name.clone(),
                        };
                        if seen_services.insert(service_name) {
                            module.services.push(service_ref.clone());
                        }
                    }
                    // Note: ServiceRef::Reference would be resolved by pre-processing
                }
            }
        }

        // Add metadata
        module.metadata = OirMetadata {
            generated_at: Some(chrono::Utc::now().to_rfc3339()),
            compiler_version: Some(env!("CARGO_PKG_VERSION").to_string()),
            source_file: None,
            checksum: None,
        };

        // P3 — resolve render-resolved schema sigils (`@pages`/`@currentTheme`)
        // to concrete values sourced from the OrbitalSchema. These are
        // config-default-only bindings; they must not survive as bindings into
        // codegen (which has no schema context). `@pages` → `NavItem[]`
        // (app-wide); `@currentTheme` → the per-orbital `data-theme` key.
        //
        // `@pages` is APP-WIDE: an orbital is authored in isolation and
        // cannot know which sibling orbitals will be registered in the
        // composed app, so the nav is assembled from the union of root pages
        // (paths without `:` params — detail pages aren't nav entries) across
        // ALL orbitals, deduped by path. Only a page that declares its nav
        // entry (`@label`) is listed, in declaration order, with its `@icon`
        // and `@roles` when present.
        let page_entries = orbital_core_base::schema::types::nav_entries(self.schema.orbitals.iter().flat_map(|o| o.pages.iter().flatten()));
        for oir_trait in &mut module.traits {
            let theme_key = resolve_theme_key(
                self.schema
                    .orbitals
                    .iter()
                    .find(|o| o.name == oir_trait.orbital_name)
                    .and_then(|o| o.theme.as_ref()),
                self.schema.theme.as_ref(),
            );
            for trans in &mut oir_trait.transitions {
                for effect in &mut trans.effects {
                    substitute_schema_sigils(effect, &page_entries, &theme_key);
                }
            }
        }

        if let Some(exports) = &self.schema.types {
            for (name, fields) in exports {
                if !self.named_types.borrow().contains_key(name) {
                    let shape = orbital_core_base::ir::types::declared_alias_shape(fields)?;
                    self.named_types.borrow_mut().insert(name.clone(), shape);
                }
            }
        }
        module.named_types = self.named_types.take();
        let ctx = self.named_type_ctx();
        module.close_named_types(|name| lookup_named_type_shape(name, &ctx))?;

        Ok(module)
    }
}

/// The baseline theme `@currentTheme` falls back to when neither the orbital
/// nor the app header declares a `theme` (precedence: orbital → app →
/// this default): core's default, the preset a program without themes paints.
use orbital_core_base::theme::DEFAULT_THEME_KEY;

use orbital_core_base::schema::types::NavEntry;

/// Derive the `data-theme` selector-key string from an orbital's `Orbital.theme`.
/// `Reference(name)` → the name; `Inline(ThemeDefinition { name, .. })` → the
/// name; `None` → empty. The active-variant suffix (`-light`/`-dark`) is the
/// variant-axis open decision; for now the base name is the key.
fn theme_data_key(theme: &ThemeRef) -> String {
    match theme {
        ThemeRef::Reference(name) => name.clone(),
        ThemeRef::Inline(def) => def.name.to_string(),
    }
}

/// The `@currentTheme` precedence chain: the orbital's own `theme` beats the
/// app-header `theme "<key>"`, which beats the baseline default.
fn resolve_theme_key(orbital_theme: Option<&ThemeRef>, app_theme: Option<&ThemeRef>) -> String {
    orbital_theme
        .map(theme_data_key)
        .filter(|k| !k.is_empty())
        .or_else(|| app_theme.map(theme_data_key).filter(|k| !k.is_empty()))
        .unwrap_or_else(|| DEFAULT_THEME_KEY.to_string())
}

/// Substitute render-resolved schema sigils with their concrete values, in place. `@pages` → a `NavItem[]` array;
/// `@currentTheme` → the `data-theme` key string, anywhere they appear (including inside conditional/computed
/// overrides like `(if @user.prefersDark "x" @currentTheme)`). Only the path to a sigil is copied: a shared block
/// without one stays shared.
fn substitute_schema_sigils(expr: &mut OirExpr, pages: &[NavEntry], theme_key: &str) {
    if !has_schema_sigil(expr) {
        return;
    }
    let child = |c: &mut orbital_core_base::value::Shared<OirExpr>| {
        if has_schema_sigil(c) {
            substitute_schema_sigils(&mut **c, pages, theme_key);
        }
    };
    let children = |items: &mut orbital_core_base::value::Shared<Vec<OirExpr>>| {
        for item in items.iter_mut() {
            substitute_schema_sigils(item, pages, theme_key);
        }
    };
    match expr {
        OirExpr::Binding { binding } => match binding.root {
            OirBindingRoot::Pages => *expr = pages_expr(pages),
            OirBindingRoot::CurrentTheme => *expr = OirExpr::string(theme_key.to_string()),
            _ => {}
        },
        OirExpr::Array { items } => children(items),
        OirExpr::Call { args, .. } => children(args),
        OirExpr::Object { fields } => {
            for value in fields.values_mut() {
                substitute_schema_sigils(value, pages, theme_key);
            }
        }
        OirExpr::BinaryOp { left, right, .. } => {
            child(left);
            child(right);
        }
        OirExpr::UnaryOp { operand, .. } => child(operand),
        OirExpr::Conditional { condition, then_branch, else_branch } => {
            child(condition);
            child(then_branch);
            child(else_branch);
        }
        OirExpr::Map { source, body, .. } => {
            child(source);
            child(body);
        }
        OirExpr::Filter { source, predicate, .. } => {
            child(source);
            child(predicate);
        }
        OirExpr::Reduce { source, initial, body, .. } => {
            child(source);
            child(initial);
            child(body);
        }
        OirExpr::Lambda { body, .. } => child(body),
        // render-ui carries its props (navItems, data-theme, …) as `OirValue`s inside `OirPattern.config`.
        OirExpr::Effect { effect } => {
            if let OirEffect::RenderUi { pattern, .. } = &mut **effect {
                for v in pattern.config.values_mut() {
                    if value_has_schema_sigil(v) {
                        *v = substitute_value_sigils(v.clone(), pages, theme_key);
                    }
                }
            }
        }
        _ => {}
    }
}

fn pages_expr(pages: &[NavEntry]) -> OirExpr {
    OirExpr::array(
        pages
            .iter()
            .map(|entry| {
                let mut fields = orbital_core_base::ir::OirFields::default();
                fields.insert("href".to_string(), OirExpr::string(entry.href.clone()));
                fields.insert("label".to_string(), OirExpr::string(entry.label.clone()));
                if let Some(ic) = &entry.icon {
                    fields.insert("icon".to_string(), OirExpr::string(ic.clone()));
                }
                if let Some(roles) = &entry.roles {
                    fields.insert("roles".to_string(), OirExpr::array(roles.iter().cloned().map(OirExpr::string).collect()));
                }
                OirExpr::object(fields)
            })
            .collect(),
    )
}

fn has_schema_sigil(expr: &OirExpr) -> bool {
    match expr {
        OirExpr::Binding { binding } => matches!(binding.root, OirBindingRoot::Pages | OirBindingRoot::CurrentTheme),
        OirExpr::Array { items } => items.iter().any(has_schema_sigil),
        OirExpr::Call { args, .. } => args.iter().any(has_schema_sigil),
        OirExpr::Object { fields } => fields.values().any(has_schema_sigil),
        OirExpr::BinaryOp { left, right, .. } => has_schema_sigil(left) || has_schema_sigil(right),
        OirExpr::UnaryOp { operand, .. } => has_schema_sigil(operand),
        OirExpr::Conditional { condition, then_branch, else_branch } => {
            has_schema_sigil(condition) || has_schema_sigil(then_branch) || has_schema_sigil(else_branch)
        }
        OirExpr::Map { source, body, .. } => has_schema_sigil(source) || has_schema_sigil(body),
        OirExpr::Filter { source, predicate, .. } => has_schema_sigil(source) || has_schema_sigil(predicate),
        OirExpr::Reduce { source, initial, body, .. } => {
            has_schema_sigil(source) || has_schema_sigil(initial) || has_schema_sigil(body)
        }
        OirExpr::Lambda { body, .. } => has_schema_sigil(body),
        OirExpr::Effect { effect } => match &**effect {
            OirEffect::RenderUi { pattern, .. } => pattern.config.values().any(value_has_schema_sigil),
            _ => false,
        },
        _ => false,
    }
}

fn value_has_schema_sigil(value: &OirValue) -> bool {
    match value {
        OirValue::String(s) => s == "@pages" || s == "@currentTheme",
        OirValue::Array(items) => items.iter().any(value_has_schema_sigil),
        OirValue::Object(fields) => fields.values().any(value_has_schema_sigil),
        _ => false,
    }
}

/// The `OirValue` twin of `substitute_schema_sigils` — render-ui props are
/// stored as `OirValue`s, so `@pages`/`@currentTheme` appearing there need
/// their own recursive substitution.
fn substitute_value_sigils(value: OirValue, pages: &[NavEntry], theme_key: &str) -> OirValue {
    match value {
        OirValue::String(s) if s == "@pages" => OirValue::Array(
            pages
                .iter()
                .map(|entry| {
                    let mut fields: Vec<(String, OirValue)> = vec![
                        ("href".to_string(), OirValue::String(entry.href.clone())),
                        ("label".to_string(), OirValue::String(entry.label.clone())),
                    ];
                    if let Some(ic) = &entry.icon {
                        fields.push(("icon".to_string(), OirValue::String(ic.clone())));
                    }
                    if let Some(roles) = &entry.roles {
                        fields.push((
                            "roles".to_string(),
                            OirValue::Array(roles.iter().cloned().map(OirValue::String).collect()),
                        ));
                    }
                    OirValue::Object(fields.into_iter().collect())
                })
                .collect(),
        ),
        OirValue::String(s) if s == "@currentTheme" => OirValue::String(theme_key.to_string()),
        OirValue::Array(items) => OirValue::Array(
            items
                .into_iter()
                .map(|v| substitute_value_sigils(v, pages, theme_key))
                .collect(),
        ),
        OirValue::Object(fields) => OirValue::Object(
            fields
                .into_iter()
                .map(|(k, v)| (k, substitute_value_sigils(v, pages, theme_key)))
                .collect(),
        ),
        other => other,
    }
}

impl<'a> Resolver<'a> {
    fn resolve_entity(&self, entity: &EntityDefinition) -> Result<OirEntity, ResolveError> {
        let mut oir_entity = OirEntity::new(&entity.name);
        oir_entity.id = entity.id.clone();

        if let Some(collection) = &entity.collection {
            oir_entity.collection = collection.clone();
        }

        if let Some(persistence) = &entity.persistence {
            oir_entity.persistence = match persistence {
                orbital_core_base::schema::Persistence::Persistent => OirPersistence::Persistent,
                orbital_core_base::schema::Persistence::Runtime => OirPersistence::Runtime,
            };
        }

        oir_entity.shared = entity.shared;
        oir_entity.identity = entity.identity;
        oir_entity.browser = entity.browser;

        oir_entity.read_policy = entity
            .read_policy
            .as_ref()
            .map(|e| self.resolve_sexpr(e))
            .transpose()?;
        oir_entity.create_policy = entity
            .create_policy
            .as_ref()
            .map(|e| self.resolve_sexpr(e))
            .transpose()?;
        oir_entity.update_policy = entity
            .update_policy
            .as_ref()
            .map(|e| self.resolve_sexpr(e))
            .transpose()?;
        oir_entity.delete_policy = entity
            .delete_policy
            .as_ref()
            .map(|e| self.resolve_sexpr(e))
            .transpose()?;

        for field in &entity.fields {
            oir_entity.fields.push(self.resolve_field(field)?);
        }

        // Copy pre-authored instances, converting SExpression values to OirValue
        if let Some(instances) = &entity.instances {
            let mut rows = Vec::with_capacity(instances.len());
            for instance in instances {
                let mut oir_instance = orbital_core_base::ir::OirObject::default();
                for (key, value) in instance {
                    oir_instance.insert(key.to_string(), self.sexpr_to_value(value));
                }
                rows.push(oir_instance);
            }
            oir_entity.instances = Some(rows);
        }

        Ok(oir_entity)
    }

    fn check_relation_display(
        &self,
        field_name: &str,
        relation: &orbital_core_base::schema::RelationDefinition,
    ) -> Result<(), ResolveError> {
        let Some(display) = &relation.display else {
            return Ok(());
        };
        let target = self.schema.orbitals.iter().find_map(|orbital| {
            std::iter::once(&orbital.entity)
                .chain(orbital.auxiliary_entities.iter().flatten())
                .filter_map(|entity| match entity {
                    EntityRef::Inline(entity) => Some(entity),
                    _ => None,
                })
                .find(|entity| entity.name == relation.entity)
        });
        match target {
            Some(entity)
                if !entity
                    .fields
                    .iter()
                    .any(|f| f.name.as_deref() == Some(display.as_str())) =>
            {
                Err(ResolveError::RelationDisplayUnknown {
                    field: field_name.to_string(),
                    target: relation.entity.clone(),
                    display: display.clone(),
                })
            }
            _ => Ok(()),
        }
    }

    fn resolve_field(&self, field: &FieldDefinition) -> Result<OirField, ResolveError> {
        let field_type = self.resolve_field_shape(field)?;
        let field_name = field.name.clone().unwrap_or_default();

        // `None` means the `.lolo` field carried no `!` — lowering
        // (`orbital-lolo/src/lower/entity.rs`) already documents the
        // contract for the object-type-field sibling of this same lowering:
        // "`name : T!` lowers to `required: Some(true)`, unmarked stays
        // `Some(false)` so codegen emits optional-by-default TS fields
        // matching lolo authoring semantics." The entity-field lowering
        // (same file, entity body) instead leaves unmarked fields `None`,
        // and this `unwrap_or` was defaulting that `None` to REQUIRED —
        // the opposite of the documented contract, and inconsistent with
        // this crate's own `resolve_emit` (payload fields: `unwrap_or(false)`).
        // Net effect measured on the corpus: an unmarked (non-`!`) entity
        // field NEVER emitted as TS-optional (`field?:`) — 0 of 203 fields
        // across std-iot-dashboard's 20 entities, verified before this fix —
        // so an honest `(set @entity.X @config.Y)` with no resolvable value
        // (ORB_X_SET_REQUIRED_FIELD_FROM_OPTIONAL_KNOB's target class) hit a
        // bogus TS2352 on every field the author never marked required.
        let required = field.required.unwrap_or(false);
        let mut oir_field = if required {
            OirField::new(&field_name, field_type)
        } else {
            OirField::optional(&field_name, field_type)
        };

        oir_field.intrinsic = field.intrinsic.unwrap_or(false);
        oir_field.merged_from = field.merged_from.clone();
        oir_field.declared = serde_json::to_value(field).ok();

        // A type union carries its arm names in `values` beside their types; they are not literal values.
        if !matches!(oir_field.effective_type().0, OirType::Union { .. }) {
            oir_field.enum_values = field.values.clone();
        }

        // Carry the field's @description into the OIR — codegen turns it
        // into the form input's help text (`hint`), the compiled twin of
        // the runtime path's enrichFormFields injection.
        oir_field.description = field.description.clone();

        // Attach the constraint the declared domain implies. `OirConstraint::{Email,
        // Url,Uuid}` and the zod `.email()`/`.url()`/`.uuid()` emitter were both
        // already built and never fed — nothing ever populated `constraints`, and a
        // dead `let _ = OirConstraint::Email` keepalive existed to prove it. This is
        // the line that lights the pipeline up.
        match field.field_type {
            FieldType::Email => oir_field.constraints.push(OirConstraint::Email),
            FieldType::Url | FieldType::Image => oir_field.constraints.push(OirConstraint::Url),
            FieldType::Uuid => oir_field.constraints.push(OirConstraint::Uuid),
            FieldType::Phone => oir_field.constraints.push(OirConstraint::Phone),
            _ => {}
        }

        // Add relation
        if let Some(relation) = &field.relation {
            self.check_relation_display(&field_name, relation)?;
            oir_field.relation = Some(OirRelation {
                target_entity: relation.entity.clone(),
                target_entity_id: relation.entity_id.clone(),
                cardinality: relation
                    .cardinality
                    .as_ref()
                    .map(|c| match c {
                        Cardinality::One => OirCardinality::ManyToOne,
                        Cardinality::Many => OirCardinality::OneToMany,
                        Cardinality::OneToMany => OirCardinality::OneToMany,
                        Cardinality::ManyToOne => OirCardinality::ManyToOne,
                        Cardinality::ManyToMany => OirCardinality::ManyToMany,
                    })
                    .unwrap_or(OirCardinality::ManyToOne),
                foreign_key: None,
                display: relation.display.clone(),
            });
        }

        // Resolve default value
        if let Some(default) = &field.default {
            oir_field.default = Some(self.sexpr_to_value(default));
        }

        Ok(oir_field)
    }

    /// Reads `field.items`/`field.properties` so arrays-of-structs and inline
    /// objects keep their shape in OIR (`OirType::Struct { fields }`).
    fn resolve_field_shape(&self, field: &FieldDefinition) -> Result<OirType, ResolveError> {
        let shape = self.resolve_field_shape_inner(field)?;
        Ok(if field.nullable == Some(true) {
            OirType::optional(shape)
        } else {
            shape
        })
    }

    fn resolve_field_shape_inner(&self, field: &FieldDefinition) -> Result<OirType, ResolveError> {
        if field.field_type == FieldType::Tuple {
            let items = field
                .tuple_slots()
                .into_iter()
                .map(|slot| self.resolve_field_shape(slot))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(OirType::Tuple { items });
        }
        match &field.field_type {
            // Tagged union: `values` holds the variant names in DECLARATION
            // order, `properties` their shapes. Iterating `values` (not the
            // HashMap) is what keeps variant order stable across runs, which
            // codegen output depends on. A by-name reference
            // (`FieldDefinition::by_name_reference`: the recursive
            // back-reference `lower/entity.rs`'s RESOLVING cycle guard leaves
            // where a self-referential alias would expand forever) resolves
            // to a `TypeRef` naming the type, so a backend with a named-type
            // facility (the TS shell) emits a real recursive reference.
            FieldType::Union => {
                if let Some(name) = field.by_name_reference() {
                    return Ok(OirType::TypeRef {
                        name: name.to_string(),
                    });
                }
                let (Some(names), Some(props)) = (&field.values, &field.properties) else {
                    return Err(ResolveError::InvalidType(
                        "a union type declares its variants (values + properties) or names one type".to_string(),
                    ));
                };
                let mut variants: Vec<OirField> = Vec::new();
                for name in names {
                    let Some(def) = props.get(name) else { continue };
                    let mut v = self.resolve_field(def)?;
                    if v.name.is_empty() {
                        v.name = name.clone();
                    }
                    // A member is never optional: the value IS one member or another.
                    if def.nullable != Some(true) || !v.required {
                        if let OirType::Optional { inner } = &v.field_type {
                            v.field_type = (**inner).clone();
                        }
                    }
                    v.required = true;
                    variants.push(v);
                }
                if variants.is_empty() {
                    return Err(ResolveError::InvalidType(
                        "a union type names no variant that has a shape".to_string(),
                    ));
                }
                Ok(OirType::Union { variants: variants.into() })
            }
            // Recurses via `self` (not the free `field_shape`): an item that
            // is Object-with-`properties` or a Union back-reference needs
            // `&self` to fully expand.
            FieldType::Array => {
                let Some(items) = &field.items else {
                    return Err(orbital_core_base::ir::types::ShapeError::at(orbital_core_base::ir::types::ShapeGap::ArrayWithoutItems).into());
                };
                Ok(OirType::array(self.resolve_field_shape(items)?))
            }
            FieldType::Object => {
                if field.properties.is_some() || field.additional_properties.is_some() {
                    let mut struct_fields: Vec<OirField> = Vec::new();
                    for (name, def) in field.properties.iter().flatten() {
                        let mut nested = self.resolve_field(def)?;
                        if nested.name.is_empty() {
                            nested.name = name.clone();
                        }
                        struct_fields.push(nested);
                    }
                    struct_fields.sort_by(|a, b| a.name.cmp(&b.name));
                    // Named-type registration — see `register_named_type_children`'s doc.
                    register_named_type_children(&struct_fields, &self.named_type_ctx())?;
                    Ok(OirType::Struct {
                        fields: struct_fields.into(),
                        additional: field.additional_properties.as_deref()
                            .map(|value| self.resolve_field_shape(value).map(Box::new))
                            .transpose()?,
                    })
                } else if let Some(items) = &field.items {
                    // A `Map K V` field nested inside a struct/alias lowers to
                    // `FieldType::Object` with the VALUE shape carried in `items`
                    // (no `properties`) — the same carrier the entity lowerer
                    // uses for maps. Emit `Record<string, V>`.
                    // (Top-level config-field maps are handled string-side in
                    // `resolve_config_field_shape`; this covers maps reached via
                    // a struct property / array element / map value.)
                    Ok(OirType::map(
                        OirType::String,
                        self.resolve_field_shape(items)?,
                    ))
                } else {
                    Err(orbital_core_base::ir::types::ShapeError::at(orbital_core_base::ir::types::ShapeGap::ObjectWithoutShape).into())
                }
            }
            FieldType::Relation => match &field.relation {
                Some(_) => Ok(orbital_core_base::ir::types::field_shape(field)?),
                None => Err(ResolveError::InvalidType(
                    "Relation type requires relation definition".to_string(),
                )),
            },
            _ => Ok(orbital_core_base::ir::types::field_shape(field)?),
        }
    }

    /// A knob declared without `!` and without a default is `T?` (G-ORBITAL-CORE-210, the entity and payload field
    /// convention): a composition may omit it and the atom guards its absence.
    ///
    /// Resolve a `ConfigField` (trait config slot) into a structurally-rich
    /// `OirType`. Prefers the new `items` / `properties` carriers populated
    /// by the lolo lowerer for named-type slots (e.g. `metrics : [MetricSpec]`
    /// — `items` carries the MetricSpec field-by-field shape). Falls back to
    /// the string-based `type_string_to_oir` only when neither carrier is
    /// present (legacy primitives like `"string"`, `"number"`, `"boolean"`,
    /// closed-string enums where `values` already encodes the union).
    ///
    /// Mirrors `resolve_field_shape` on `FieldDefinition` — same recursion
    /// rules so a typed config slot's TS shape parallels what entity fields
    /// emit.
    fn resolve_config_field_shape(
        &self,
        field: &orbital_core_base::schema::ConfigField,
    ) -> Result<OirType, ResolveError> {
        let shape = self.resolve_config_field_shape_inner(field)?;
        let unset_allowed = field.default.is_none() && field.required != Some(true);
        Ok(if field.nullable == Some(true) || unset_allowed {
            OirType::optional(shape)
        } else {
            shape
        })
    }

    fn resolve_config_field_shape_inner(
        &self,
        field: &orbital_core_base::schema::ConfigField,
    ) -> Result<OirType, ResolveError> {
        // Tuple slot: `[T1, T2, …]` with each slot's shape riding `properties` by index.
        if orbital_core_base::type_compat::tuple_type_slots(&field.field_type).is_some() {
            let slots = orbital_core_base::schema::tuple_slots_of(field.properties.as_deref());
            if !slots.is_empty() {
                return Ok(OirType::Tuple {
                    items: slots
                        .into_iter()
                        .map(|slot| self.resolve_field_shape(slot))
                        .collect::<Result<_, _>>()?,
                });
            }
            return self.type_string_to_oir(&field.field_type);
        }
        // Map slot: `params : Map string SimParam` lowers to
        // `field_type: "Map<string,SimParam>"` plus `items: FieldDefinition`
        // carrying the VALUE's resolved shape (reusing the array `items`
        // carrier; the `Map<…>` field-type string disambiguates from arrays).
        // Inline the value struct so the emitted `Record<string, …>` is
        // self-contained (no undefined alias name). Key is always `string`.
        if let Some(inner) = field
            .field_type
            .trim_start()
            .strip_prefix("Map<")
            .and_then(|s| s.strip_suffix('>'))
        {
            // The `items` FieldDefinition carrier holds the fully-resolved,
            // inlined value shape (named structs inlined, arrays preserved) and
            // is authoritative for every value type EXCEPT the `SExpr` brand:
            // entity.rs lowers `SExpr` lossily to `FieldType::Object`, so the
            // carrier would degrade it. For a bare `SExpr` value, the
            // field-type string is authoritative — emit the real `SExpr` brand.
            let value_str = inner.splitn(2, ',').nth(1).map(str::trim).unwrap_or("");
            let value = if value_str.eq_ignore_ascii_case("SExpr") {
                OirType::SExpr
            } else {
                let Some(items) = field.items.as_ref() else {
                    return Err(orbital_core_base::ir::types::ShapeError::at(orbital_core_base::ir::types::ShapeGap::ObjectWithoutShape).within("[]").into());
                };
                self.resolve_field_shape(items)?
            };
            return Ok(OirType::map(OirType::String, value));
        }
        // A field reference: `record` is the record `R` and `items` the type of the field it names, not a list element.
        if field.field_type == "field" {
            return Ok(OirType::FieldRef {
                record: Box::new(orbital_core_base::ir::types::record_shape(
                    field.record.as_deref(),
                    field.properties.as_deref(),
                )?),
                value: field
                    .items
                    .as_ref()
                    .map(|it| self.resolve_field_shape(it).map(Box::new))
                    .transpose()?,
            });
        }
        // Array slot with a typed element shape: `metrics : [MetricSpec]`
        // lowers to `field_type: "[MetricSpec]"` plus `items: FieldDefinition`
        // carrying MetricSpec's fields. Walk items via the existing
        // FieldDefinition-shaped resolver.
        if let Some(items) = &field.items {
            return Ok(OirType::array(self.resolve_field_shape(items)?));
        }
        // Union slot: lowering tags `host : string | Env` `union`, with `values` (the variant names, in
        // declaration order) beside `properties` (their shapes).
        if field.union == Some(true) {
            let (Some(names), Some(props)) = (&field.values, &field.properties) else {
                return Err(ResolveError::InvalidType("a union knob carries no variant names or shapes".to_string()));
            };
            let mut variants: Vec<OirField> = Vec::new();
            for name in names {
                let Some(def) = props.get(name) else { continue };
                let mut v = self.resolve_field(def)?;
                if v.name.is_empty() {
                    v.name = name.clone();
                }
                if let OirType::Optional { inner } = &v.field_type {
                    v.field_type = (**inner).clone();
                }
                v.required = true;
                variants.push(v);
            }
            if variants.is_empty() {
                return Err(ResolveError::InvalidType("a union type names no variant that has a shape".to_string()));
            }
            return Ok(OirType::Union { variants: variants.into() });
        }
        // Object slot with inline / named struct: `prefs : { theme: string }`
        // lowers to `field_type: "object"` plus `properties: {...}`. Walk each
        // property via the existing resolver.
        if field.properties.is_some() || field.additional_properties.is_some() {
            let mut struct_fields: Vec<OirField> = Vec::new();
            for (name, def) in field.properties.iter().flatten() {
                let mut nested = self.resolve_field(def)?;
                if nested.name.is_empty() {
                    nested.name = name.clone();
                }
                struct_fields.push(nested);
            }
            struct_fields.sort_by(|a, b| a.name.cmp(&b.name));
            return Ok(OirType::Struct {
                fields: struct_fields.into(),
                additional: field.additional_properties.as_deref()
                    .map(|extra| orbital_core_base::ir::types::field_shape(extra).map(Box::new))
                    .transpose()?,
            });
        }
        // No structural carrier — primitives / closed-string enums.
        self.type_string_to_oir(&field.field_type)
    }

    /// Convert a string type name to OirType (for payload fields and
    /// declared config schema). Handles array form `T[]` by recursing on
    /// the inner base type, and `[T]` form (lolo array notation).
    fn type_string_to_oir(&self, type_str: &str) -> Result<OirType, ResolveError> {
        let trimmed = type_str.trim();
        if let Some(slots) = orbital_core_base::type_compat::tuple_type_slots(trimmed) {
            return Ok(OirType::Tuple {
                items: slots
                    .into_iter()
                    .map(|t| self.type_string_to_oir(t))
                    .collect::<Result<_, _>>()?,
            });
        }
        if let Some(base) = trimmed.strip_suffix("[]") {
            return Ok(OirType::array(self.type_string_to_oir(base)?));
        }
        if let Some(stripped) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            return Ok(OirType::array(self.type_string_to_oir(stripped)?));
        }
        // `Map<K,V>` config-knob type. Delegate to the free
        // `parse_payload_field_type`, which (unlike this method's `_ => String`
        // default) resolves a Named value type to `Reference` — so the value
        // emits as `Record<string, SimParam>`, not `Record<string, string>`.
        if trimmed.starts_with("Map<") {
            return Ok(parse_payload_field_type(trimmed)?);
        }
        Ok(match trimmed {
            "string" => OirType::String,
            // Keep the numeric/collection arms converged with
            // `parse_payload_field_type` — a `float` config knob emitted
            // `string` when this arm lacked the aliases (TS2352 on the
            // DEFAULT_CONFIG cast).
            "number" | "float" | "double" => OirType::Number,
            "integer" | "int" => OirType::Integer,
            "boolean" | "bool" => OirType::Boolean,
            "date" => OirType::Date,
            "datetime" | "timestamp" => OirType::DateTime,
            "instant" => OirType::Instant,
            width if orbital_core_base::num_width::NumWidth::from_name(width).is_some() => {
                orbital_core_base::num_width::NumWidth::from_name(width).map_or(OirType::Number, |w| w.oir_type())
            }
            "array" | "list" => return Err(orbital_core_base::ir::types::ShapeError::at(orbital_core_base::ir::types::ShapeGap::BareArrayText).into()),
            "object" => OirType::Struct { fields: orbital_core_base::ir::types::no_fields(), additional: None },
            "json" | "tensor" => return Err(orbital_core_base::ir::types::ShapeError::at(orbital_core_base::ir::types::ShapeGap::GenericText(trimmed.to_string())).into()),
            // Renderable content — keeps its tag so codegen emits the
            // canonical pattern-tree type (type-integrity campaign).
            "node" => OirType::Node,
            // Layer 3 — render-ui SExpr tree carried as a config knob value.
            "render-ui" => OirType::SExpr,
            // `SExpr` brand config knob — emits the recursive `SExpr` TS type.
            "SExpr" => OirType::SExpr,
            "MessageKey" => OirType::MessageKey,
            "CallKey" => OirType::CallKey,
            _ => OirType::String, // Default to string for unknown types
        })
    }

    fn resolve_trait(&self, trait_def: &TraitDefinition) -> Result<OirTrait, ResolveError> {
        let mut oir_trait = OirTrait::new(&trait_def.name);
        oir_trait.id = trait_def.id.clone();
        oir_trait.description = trait_def.description.clone();
        oir_trait.linked_entity = trait_def.linked_entity.clone();
        oir_trait.linked_entity_id = trait_def.linked_entity_id.clone();
        oir_trait.entity_ref_ids = trait_def.entity_ref_ids.as_ref().map(sorted_id_map);
        oir_trait.trait_embed_ids = trait_def.trait_embed_ids.as_ref().map(sorted_id_map);
        oir_trait.source = OirTraitSource::Schema;
        oir_trait.dispatch = trait_def.dispatch;

        // Find initial state from states with is_initial = true
        let sm = &trait_def.state_machine;
        let initial_state_name = sm
            .states
            .iter()
            .find(|s| s.is_initial == Some(true))
            .map(|s| &s.name)
            .or_else(|| sm.states.first().map(|s| &s.name));

        for state in &sm.states {
            let is_initial = initial_state_name == Some(&state.name);
            let mut oir_state = if is_initial {
                OirState::initial(state.name.as_str())
            } else {
                OirState::new(state.name.as_str())
            };
            oir_state.time_bound_ms = state.time_bound_ms;
            oir_trait.states.push(oir_state);
        }

        // Resolve events from state machine
        if let Some(events) = &sm.events {
            for event in events {
                // EventDefinition has key and name (optional)
                let event_key = &event.key;
                // A config-forward event (`@config.<knob> -> external { ... }`)
                // resolves its key to the knob's effective value earlier in the
                // inline phase (`resolve_config_ref_emit_names`). An unset knob
                // legitimately resolves to its declared default — which can be
                // `""` (the "this optional event slot is unfulfilled" contract,
                // e.g. `extraAddonEvent : string = ""`). Such a slot has no
                // event to carry, so it must not become an OirEvent at all —
                // every codegen backend would otherwise emit an empty-name row.
                if event_key.is_empty() {
                    continue;
                }
                let mut oir_event = OirEvent::new(event_key);
                oir_event.description = event.name.clone();
                // The owning orbital is stamped with `orbital_name` after this returns.
                oir_event.external = orbital_core_base::external_inputs::external_input_of(
                    "",
                    &trait_def.name,
                    event,
                );

                // Populate payload_schema from event's payload field.
                // `field_type` is the string produced by the lolo lowerer
                // (`type_expr_to_string`). It can be a primitive keyword
                // ("string", "number"), the `"object"` / `"json"` fallback,
                // or a structural expression:
                //   - `"[X]"` → array of X (X is usually an entity name,
                //     which we represent as `OirType::Reference`).
                //   - `"X"` (any PascalCase identifier that isn't a primitive)
                //     → reference to entity X.
                // Preserving the reference is what lets `data : [CartItem]`
                // reach the TypeScript codegen as `data: CartItem[]` instead
                // of collapsing to `EventPayload`.
                if let Some(payload_fields) = &event.payload_schema {
                    let mut schema = orbital_core_base::ir::OirTypeMap::default();
                    let mut required = std::collections::BTreeSet::new();
                    for field in payload_fields {
                        let oir_type = payload_field_to_oir_type(field, &self.named_type_ctx())?;
                        schema.insert(field.name.clone(), oir_type);
                        if field.required.unwrap_or(false) {
                            required.insert(field.name.clone());
                        }
                    }
                    oir_event.payload_schema = Some(schema);
                    oir_event.payload_required_fields = required;
                }

                // `sm.events` can carry the same key twice (a bare machine
                // event plus a payload-schema'd declaration). One OirEvent per
                // key — the payload-typed entry wins — or every downstream
                // keyed emission (payload maps, action creators, useUIEvents
                // lists) duplicates the key (TS1117/TS2300).
                match oir_trait.events.iter_mut().find(|e| e.key == oir_event.key) {
                    Some(existing) => {
                        let external = oir_event
                            .external
                            .clone()
                            .or_else(|| existing.external.take());
                        if existing.payload_schema.is_none() && oir_event.payload_schema.is_some() {
                            *existing = oir_event;
                        }
                        existing.external = external;
                    }
                    None => oir_trait.events.push(oir_event),
                }
            }
        }

        // Also add events from transitions if not already added
        for trans in &sm.transitions {
            if trans.event.is_empty() {
                continue;
            }
            if !oir_trait.events.iter().any(|e| e.key == trans.event) {
                oir_trait.events.push(OirEvent::new(&trans.event));
            }
        }

        // Resolve transitions
        for trans in &sm.transitions {
            oir_trait.transitions.push(self.resolve_transition(trans)?);
        }

        // Collect slots used from all transitions' render-ui effects
        let mut slots_used: std::collections::HashSet<String> = std::collections::HashSet::new();
        for trans in &oir_trait.transitions {
            for effect in &trans.effects {
                Self::collect_slots_from_effect(effect, &mut slots_used);
            }
        }
        oir_trait.slots_used = slots_used.into_iter().collect();

        // Resolve ticks
        if let Some(ticks) = &trait_def.ticks {
            for tick in ticks {
                oir_trait.ticks.push(self.resolve_tick(tick)?);
            }
        }

        // Resolve listeners
        if let Some(listens) = &trait_def.listens {
            for listen in listens {
                // triggers defaults to the event name if not specified
                let triggers = listen.triggers.as_deref().unwrap_or(listen.event.as_str());
                let mut oir = OirListener::new(listen.event.as_str(), triggers);
                // Map the structured ListenSource into the OIR's source_* fields
                // so the codegen can emit source-filtered `eventBus.on(…)` hooks.
                if let Some(src) = &listen.source {
                    match src {
                        orbital_core_base::schema::ListenSource::Any => {
                            oir.source_any = true;
                        }
                        orbital_core_base::schema::ListenSource::Trait {
                            trait_name,
                            trait_id,
                        } => {
                            oir.source_trait = Some(trait_name.clone());
                            oir.source_trait_id = trait_id.clone();
                        }
                        orbital_core_base::schema::ListenSource::Orbital {
                            orbital,
                            orbital_id,
                            trait_name,
                            trait_id,
                        } => {
                            oir.source_orbital = Some(orbital.clone());
                            oir.source_orbital_id = orbital_id.clone();
                            oir.source_trait = Some(trait_name.clone());
                            oir.source_trait_id = trait_id.clone();
                        }
                    }
                }
                // Carry the listen refinement surface (`when` guard + `with{}`
                // projection) into OIR — dropping it here silently stripped it
                // from every compiled shell (C-OIR-LISTENER-DROPS-WITH-AND-GUARD).
                if let Some(guard) = &listen.guard {
                    oir.guard = Some(self.resolve_sexpr(guard)?);
                }
                if let Some(key) = &listen.key {
                    oir.key = Some(self.resolve_sexpr(key)?);
                }
                if let Some(mapping) = &listen.payload_mapping {
                    let mut resolved = orbital_core_base::ir::OirFields::default();
                    for (field, expr) in mapping {
                        resolved.insert(field.to_string(), self.resolve_sexpr(expr)?);
                    }
                    oir.payload_mapping = Some(resolved);
                }
                oir_trait.listeners.push(oir);
            }
        }

        // Resolve emits (events this trait can emit to other traits)
        if let Some(emits) = &trait_def.emits {
            for emit in emits {
                oir_trait.emits.push(self.resolve_emit(emit)?);
            }
        }

        // Phase VG8-C: capture the atom's declared config schema so the
        // TypeScript backend can emit a strongly-typed `<TraitName>Config`
        // interface. Each ConfigField.field_type is mapped via the same
        // rules as payload fields.
        //
        // G24-followup (Solution 1): also capture per-field default values
        // so the codegen can emit a `DEFAULT_CONFIG` constant in the trait
        // logic hook. This makes atoms render correctly when verified
        // standalone (no consumer call site) — the defaults declared in the
        // .lolo's `config { ... }` block flow through to the runtime.
        if let Some(cfg) = &trait_def.config {
            if !cfg.is_empty() {
                let mut schema = orbital_core_base::ir::OirConfigSchema::default();
                let mut defaults = orbital_core_base::ir::OirObject::default();
                for (key, field) in cfg {
                    schema.insert(
                        key.clone(),
                        OirConfigFieldType {
                            field_type: self.resolve_config_field_shape(field)?,
                            values: field.values.clone().filter(|_| field.union != Some(true)),
                        },
                    );
                    if let Some(default_expr) = &field.default {
                        defaults.insert(key.clone(), self.sexpr_to_value(default_expr));
                    }
                }
                oir_trait.declared_config_schema = Some(schema);
                if !defaults.is_empty() {
                    oir_trait.declared_config_defaults = Some(defaults);
                }
            }
        }

        Ok(oir_trait)
    }

    fn resolve_emit(
        &self,
        emit: &orbital_core_base::schema::EmitDefinition,
    ) -> Result<OirEmit, ResolveError> {
        let mut oir_emit = OirEmit::new(&emit.event);
        oir_emit.event_id = emit.event_id.clone();
        oir_emit.description = emit.description.clone();

        // Convert scope
        if let Some(scope) = &emit.scope {
            oir_emit.scope = match scope {
                orbital_core_base::schema::EventScope::Internal => OirEventScope::Internal,
                orbital_core_base::schema::EventScope::External => OirEventScope::External,
            };
        }

        // Convert payload fields
        if let Some(payload) = &emit.payload_schema {
            for field in payload {
                oir_emit.payload.push(OirPayloadField {
                    name: field.name.clone(),
                    field_type: self.type_string_to_oir(&field.field_type)?,
                    required: field.required.unwrap_or(false),
                    description: field.description.clone(),
                });
            }
        }

        Ok(oir_emit)
    }

    fn resolve_transition(
        &self,
        trans: &TransitionDefinition,
    ) -> Result<OirTransition, ResolveError> {
        let from = match &trans.from {
            StringOrArray::Single(s) if s == "*" => OirTransitionFrom::Any,
            StringOrArray::Single(s) => OirTransitionFrom::Single(s.clone()),
            StringOrArray::Multiple(states) => OirTransitionFrom::Multiple(states.clone()),
        };

        let mut oir_trans = OirTransition {
            from,
            to: trans.to.clone(),
            event: trans.event.clone(),
            guard: None,
            effects: vec![],
            await_render: vec![],
        };

        // Resolve guard
        if let Some(guard) = &trans.guard {
            oir_trans.guard = Some(self.resolve_sexpr(guard)?);
        }

        // Resolve effects
        if let Some(effects) = &trans.effects {
            for effect in effects {
                oir_trans.effects.push(self.resolve_sexpr(effect)?);
            }
        }

        Ok(oir_trans)
    }

    fn resolve_tick(
        &self,
        tick: &orbital_core_base::schema::TickDefinition,
    ) -> Result<OirTick, ResolveError> {
        let interval = match &tick.interval {
            None if tick.at.is_some() => OirInterval::Deadline,
            None => return Err(ResolveError::InvalidTickInterval(format!("tick '{}' has neither an interval nor an at", tick.name))),
            Some(orbital_core_base::schema::StringOrNumber::String(s)) => {
                // Order matters: check "ms" before "s" (a suffix of "ms").
                if s == "frame" {
                    OirInterval::Frame
                } else if let Some(digits) = s.strip_suffix("ms") {
                    let ms: u64 = digits
                        .parse()
                        .map_err(|_| ResolveError::InvalidTickInterval(s.clone()))?;
                    OirInterval::Milliseconds { value: ms }
                } else if let Some(digits) = s.strip_suffix("s") {
                    let value: u64 = digits
                        .parse()
                        .map_err(|_| ResolveError::InvalidTickInterval(s.clone()))?;
                    OirInterval::Seconds { value }
                } else if let Some(digits) = s.strip_suffix("m") {
                    let value: u64 = digits
                        .parse()
                        .map_err(|_| ResolveError::InvalidTickInterval(s.clone()))?;
                    OirInterval::Minutes { value }
                } else if let Some(digits) = s.strip_suffix("h") {
                    let hours: u64 = digits
                        .parse()
                        .map_err(|_| ResolveError::InvalidTickInterval(s.clone()))?;
                    OirInterval::Milliseconds {
                        value: hours * 60 * 60 * 1000,
                    }
                } else if let Some(digits) = s.strip_suffix("d") {
                    let days: u64 = digits
                        .parse()
                        .map_err(|_| ResolveError::InvalidTickInterval(s.clone()))?;
                    OirInterval::Milliseconds {
                        value: days * 24 * 60 * 60 * 1000,
                    }
                } else if orbital_core_base::cron::is_valid_cron_expression(s) {
                    // A real 5-field cron expression (e.g. "0 9 * * *") —
                    // previously silently collapsed to `Seconds { value: 1 }`.
                    OirInterval::Cron {
                        expression: s.clone(),
                    }
                } else {
                    return Err(ResolveError::InvalidTickInterval(s.clone()));
                }
            }
            Some(orbital_core_base::schema::StringOrNumber::Number(n)) => {
                OirInterval::Milliseconds { value: *n as u64 }
            }
        };

        let mut oir_tick = OirTick::new(tick.name.as_str(), interval);
        oir_tick.background = tick.background;
        oir_tick.while_visible = tick.while_visible;
        oir_tick.applies_to = tick.applies_to.clone().unwrap_or_default();

        if let Some(guard) = &tick.guard {
            oir_tick.guard = Some(self.resolve_sexpr(guard)?);
        }
        if let Some(at) = &tick.at {
            oir_tick.at = Some(self.resolve_sexpr(at)?);
        }

        // effects is Vec<SExpression>, not Option<Vec>
        for effect in &tick.effects {
            oir_tick.effects.push(self.resolve_sexpr(effect)?);
        }

        Ok(oir_tick)
    }

    fn resolve_page(&self, page: &PageDefinition) -> Result<OirPage, ResolveError> {
        let mut oir_page = OirPage::new(&page.name, &page.path);
        oir_page.id = page.id.clone();
        oir_page.label = page.label.clone();
        oir_page.access = page.access;
        oir_page.indexing = page.indexing;
        oir_page.source_page = page.source_page.as_ref().map(ToString::to_string);
        oir_page.translation_of = page.translation_of.as_ref().map(ToString::to_string);
        oir_page.image = page.image.as_ref().map(ToString::to_string);
        oir_page.is_initial = page.is_initial == Some(true);
        oir_page.is_not_found = page.is_not_found == Some(true);
        oir_page.title = page.title.clone();
        oir_page.description = page.description.clone();

        // Resolve sections if present
        if let Some(sections) = &page.sections {
            for section in sections {
                oir_page.sections.push(self.resolve_section(section)?);
            }
        }

        // Resolve trait bindings. Prefer the CURRENT name of the trait the
        // ref_id points at over the page ref's own `reference` name: after a
        // cross-orbital dedup rename the ref may carry a stale name while its
        // ref_id stays stable, and codegen/render key off `binding.trait_name`.
        // Resolving by id here (the OIR-construction seam) means no page-ref
        // token rewrite is needed downstream. Falls back to the ref name when no
        // id (unstamped input).
        if let Some(traits) = &page.traits {
            for trait_ref in traits {
                let trait_id = trait_ref.trait_ref_id();
                let current_name = trait_id
                    .and_then(|id| self.trait_name_by_id(id))
                    .or_else(|| trait_ref.trait_name());
                if let Some(name) = current_name {
                    let mut binding = OirTraitBinding::new(name.to_string());
                    binding.trait_id = trait_id.map(str::to_string);
                    oir_page.traits.push(binding);
                }
            }
        }

        Ok(oir_page)
    }

    /// Current name of the inline trait carrying `id`, scanning every orbital
    /// (a page ref_id may point across orbital boundaries). Backs the page
    /// binding's id-first name resolution.
    fn trait_name_by_id(&self, id: &str) -> Option<&'a str> {
        self.schema
            .orbitals
            .iter()
            .flat_map(|o| o.traits.iter())
            .find_map(|tr| match tr {
                TraitReference::Inline(td) if td.id.as_deref() == Some(id) => {
                    Some(td.name.as_str())
                }
                _ => None,
            })
    }

    fn resolve_section(&self, section: &SectionDefinition) -> Result<OirSection, ResolveError> {
        let pattern_type = section
            .pattern
            .as_ref()
            .map(|p| p.pattern_type.clone())
            .unwrap_or_else(|| "custom".to_string());

        let mut pattern = OirPattern::new(&pattern_type);

        // Copy props to pattern config
        if let Some(props) = &section.props {
            for (key, value) in props {
                pattern
                    .config
                    .insert(key.to_string(), self.sexpr_to_value(value));
            }
        }

        // Use slot as section id, or generate one
        let section_id = section.slot.clone().unwrap_or_else(|| "main".to_string());
        let oir_section = OirSection::new(&section_id, pattern);

        Ok(oir_section)
    }

    pub fn resolve_sexpr(&self, sexpr: &SExpression) -> Result<OirExpr, ResolveError> {
        Ok(ExprLowerer.resolve_sexpr_in(sexpr, &self.lowering)?)
    }

    fn sexpr_to_value(&self, sexpr: &SExpression) -> OirValue {
        ExprLowerer.sexpr_to_value(sexpr)
    }
    /// Stamp each `render-ui` of the trait from its linked entity's field definitions
    /// (`@fieldsContract` patterns only). A trait with no linked entity is left as authored.
    fn stamp_entity_fields(
        &self,
        orbital: &'a orbital_core_base::schema::Orbital,
        oir_trait: &mut OirTrait,
    ) -> Result<(), ResolveError> {
        let Some(linked) = oir_trait.linked_entity.as_deref() else {
            return Ok(());
        };
        let Some(entity) = std::iter::once(&orbital.entity)
            .chain(orbital.auxiliary_entities.iter().flatten())
            .filter_map(|r| self.get_entity_from_ref(r))
            .find(|e| e.name == linked)
        else {
            return Ok(());
        };
        let stamps = orbital_core_base::language::field_stamp::EntityFieldStamps::of(entity)?;
        for trans in &mut oir_trait.transitions {
            for effect in &mut trans.effects {
                Self::stamp_render_ui(effect, &stamps)?;
            }
        }
        Ok(())
    }

    fn stamp_render_ui(
        effect: &mut OirExpr,
        stamps: &orbital_core_base::language::field_stamp::EntityFieldStamps,
    ) -> Result<(), ResolveError> {
        match effect {
            OirExpr::Effect { effect } => {
                if let OirEffect::RenderUi { pattern, .. } = &mut **effect {
                    stamps.stamp_pattern(pattern)?;
                }
            }
            OirExpr::Conditional {
                then_branch,
                else_branch,
                ..
            } => {
                Self::stamp_render_ui(then_branch, stamps)?;
                Self::stamp_render_ui(else_branch, stamps)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Collect every slot a render-ui effect reaches, including branches of
    /// an `(if …)` — a config-driven switch (`std-board`'s boardLook,
    /// `std-browse`'s browseLook) still targets a real slot from EITHER
    /// arm. A top-level-only check here (this used to return at most one
    /// `Option<String>` and never looked inside `OirExpr::Conditional`)
    /// under-reports `OirTrait.slots_used` for any trait whose render-ui is
    /// entirely conditional — `slots_used` gates whether the TS backend
    /// even imports/mounts `ModalSlot`/`DrawerSlot`/`ToastSlot` on the page
    /// (backend/pages.rs), so a trait whose only `modal`/`drawer` render-ui
    /// sits behind a config switch got NO portal host on the page at all:
    /// the trait's own view computes the right JSX, but it has nowhere to
    /// portal into, so nothing visibly happens (C-SLOTS-USED-CONDITIONAL-
    /// BLIND — plausible root cause of "modal doesn't open" reports on any
    /// look-switched trait).
    fn collect_slots_from_effect(effect: &OirExpr, out: &mut std::collections::HashSet<String>) {
        match effect {
            OirExpr::Effect { effect } => {
                if let OirEffect::RenderUi { slot, .. } = &**effect {
                    out.insert(slot.clone());
                }
            }
            OirExpr::Conditional {
                then_branch,
                else_branch,
                ..
            } => {
                Self::collect_slots_from_effect(then_branch, out);
                Self::collect_slots_from_effect(else_branch, out);
            }
            _ => {}
        }
    }
}

/// Parse the `field_type` string produced by the lolo lowerer
/// (`type_expr_to_string`) into a narrow `OirType`. Handles:
///
/// | Input          | Output                                       |
/// |----------------|----------------------------------------------|
/// | `"string"`     | `OirType::String`                            |
/// | `"int"`        | `OirType::Integer`                           |
/// | `"[X]"`        | `OirType::Array { inner: parse_type(X) }`    |
/// | `"X"` (other)  | `OirType::Reference { entity: X }`           |
/// | `"object"`     | an empty record                              |
///
/// Recursive on arrays so `[[X]]` (unlikely in practice) still resolves.
/// Resolve a `PayloadField` to an `OirType`. A field carrying a nested
/// `properties` shape (an anonymous struct payload — inline `{ … }` or a
/// `type X = { … }` alias) becomes an `OirType::Struct` so codegen emits a
/// strict inline object type; everything else uses the flat `field_type`
/// string parse.
/// Bundles what the named-type registration path needs, so
/// `payload_field_to_oir_type` / `register_named_type_children` /
/// `lookup_named_type_shape` thread one reference instead of four.
struct NamedTypeCtx<'a> {
    schema: &'a OrbitalSchema,
    named_types: &'a RefCell<BTreeMap<String, OirType>>,
    /// See `Resolver::named_types_in_progress`'s doc — the mutual-recursion
    /// guard for `lookup_named_type_shape`.
    in_progress: &'a RefCell<HashSet<String>>,
    /// See `Resolver::entity_names`'s doc.
    entity_names: &'a HashSet<String>,
}

/// The `OirType` a declared trait config knob has.
pub(crate) fn config_field_oir_type(
    field: &orbital_core_base::schema::ConfigField,
    schema: &OrbitalSchema,
) -> Result<OirType, ResolveError> {
    Resolver::new(schema).resolve_config_field_shape(field)
}

/// The declared types of one program's config knobs and payload fields, read through one resolver: the program's
/// entity names and named types are worked out once for every field typed through it, not once per field.
pub(crate) struct DeclaredTypes<'a> {
    resolver: Resolver<'a>,
}

impl<'a> DeclaredTypes<'a> {
    pub(crate) fn new(schema: &'a OrbitalSchema) -> Self {
        Self { resolver: Resolver::new(schema) }
    }

    /// [`config_field_oir_type`] through this program's resolver.
    pub(crate) fn config_field(&self, field: &orbital_core_base::schema::ConfigField) -> Result<OirType, ResolveError> {
        self.resolver.resolve_config_field_shape(field)
    }

    /// [`payload_field_oir_type`] through this program's resolver.
    pub(crate) fn payload_field(&self, field: &orbital_core_base::schema::PayloadField) -> Result<OirType, ResolveError> {
        payload_field_to_oir_type(field, &self.resolver.named_type_ctx())
    }
}

/// The `OirType` of a config knob whose shape its own `items` / `properties` carriers spell out, read where no program
/// is in hand (the inline pass): every named type in a carrier is already inlined.
pub(crate) fn config_field_carried_type(field: &orbital_core_base::schema::ConfigField) -> Result<OirType, ResolveError> {
    thread_local! {
        static NO_PROGRAM: OrbitalSchema =
            from_json_value(&serde_json::json!({ "name": "", "orbitals": [] })).expect("the empty program");
    }
    NO_PROGRAM.with(|schema| Resolver::new(schema).resolve_config_field_shape(field))
}

/// The `OirType` a declared payload field has, named types resolved against the schema.
pub(crate) fn payload_field_oir_type(
    field: &orbital_core_base::schema::PayloadField,
    schema: &OrbitalSchema,
) -> Result<OirType, ResolveError> {
    let named_types = RefCell::new(BTreeMap::new());
    let in_progress = RefCell::new(HashSet::new());
    let entity_names = declared_entity_names(schema);
    let ctx = NamedTypeCtx {
        schema,
        named_types: &named_types,
        in_progress: &in_progress,
        entity_names: &entity_names,
    };
    payload_field_to_oir_type(field, &ctx)
}

/// The struct a declared alias (`type X = { … }`) names, as an `OirType`, else the installed language's program type
/// of that name (`Viewer`, `BehaviorRef`, …); `None` when neither declares it.
pub(crate) fn declared_struct_type(schema: &OrbitalSchema, name: &str) -> Result<Option<OirType>, orbital_core_base::ir::types::ShapeError> {
    use orbital_core_base::ir::types::DeclaredShape;
    for aliases in schema.orbitals.iter().filter_map(|orbital| orbital.types.as_ref()).chain(schema.types.as_ref()) {
        if let Some(shape) = DeclaredShape::of_alias(name, aliases)? {
            return Ok(Some(shape.ty));
        }
    }
    Ok(orbital_core_base::language::program_types::program_type(name).cloned())
}

/// Every entity name `resolve()` will push into `OirModule.entities`: each
/// orbital's own primary entity plus its auxiliary entities (Gap #22). One
/// owner, shared by `Resolver::new` (the real run) and the `payload_field_to_oir_type`
/// tests below (a fresh `HashSet` built the same way from a fixture schema) —
/// re-deriving this list a second way would let the two silently drift.
fn declared_entity_names(schema: &OrbitalSchema) -> HashSet<String> {
    let mut names = HashSet::new();
    for orbital in &schema.orbitals {
        if let EntityRef::Inline(entity) = &orbital.entity {
            names.insert(entity.name.clone());
        }
        if let Some(aux_list) = &orbital.auxiliary_entities {
            for aux_ref in aux_list {
                if let EntityRef::Inline(entity) = aux_ref {
                    names.insert(entity.name.clone());
                }
            }
        }
    }
    names
}


fn payload_field_to_oir_type(
    field: &orbital_core_base::schema::PayloadField,
    ctx: &NamedTypeCtx,
) -> Result<OirType, ResolveError> {
    let shape = orbital_core_base::ir::types::payload_field_shape_named(
        field,
        &|entity| ctx.entity_names.contains(entity) || crate::phases::inline::is_expected_entity(ctx.schema, entity),
        &|name| declared_alias(name, ctx.schema).is_some(),
    )?;
    if let OirType::Struct { fields, .. } = &shape {
        register_named_type_children(fields, ctx)?;
    }
    let declared = orbital_core_base::ir::types::DeclaredShape::with_resolver(
        None,
        shape,
        |name| lookup_named_type_shape(name, ctx),
    )?;
    for (name, shape) in declared.named {
        ctx.named_types.borrow_mut().entry(name).or_insert(shape);
    }
    Ok(declared.ty)
}

/// The alias name a resolved `OirType` self-references, if it is (or wraps,
/// one Array/Optional layer deep, since a recursive field is almost always
/// `[Name]`/`Name?`) a `TypeRef`.
fn typeref_name(ty: &OirType) -> Option<&str> {
    match ty {
        OirType::TypeRef { name } => Some(name),
        OirType::Array { inner } | OirType::Optional { inner } => typeref_name(inner),
        _ => None,
    }
}

/// For every name a `TypeRef` among `fields` (this struct's OWN, possibly
/// Array/Optional-wrapped, direct children) self-references, register that
/// name's definition — looked up by NAME in `schema.orbitals[].types` (Gap
/// A's alias table, the authoritative name→shape carrier every struct alias
/// is keyed under regardless of where a `TypeRef` to it happens to occur).
/// `fields` itself (the CONTAINING struct) is only a fallback for a name Gap
/// A doesn't carry (a pre-Gap-A `.orb` authored/emitted before that table
/// existed) — using it as the primary source was the bug: for DIRECT
/// self-reference the containing struct genuinely IS the definition, but
/// under MUTUAL recursion (`type A = { b : B }`, `type B = { a : A }`) the
/// struct that CONTAINS the back-reference to "A" is B's, not A's.
///
/// Shared by `resolve_field_shape`'s Object branch (entity/config fields)
/// and `payload_field_to_oir_type` (emit/listen payload fields) — one rule,
/// both wire shapes. First registration for a name wins; a name is stable
/// across the module once it's been looked up once.
fn register_named_type_children(fields: &[OirField], ctx: &NamedTypeCtx) -> Result<(), ResolveError> {
    for f in fields {
        let Some(name) = typeref_name(&f.field_type) else {
            continue;
        };
        if ctx.named_types.borrow().contains_key(name) {
            continue;
        }
        if !ctx.in_progress.borrow_mut().insert(name.to_string()) {
            // Already being computed higher up this same call stack (a
            // mutual-recursion cycle) — that frame owns the eventual
            // registration; recursing again here would never terminate.
            continue;
        }
        let shape = match lookup_named_type_shape(name, ctx) {
            Ok(Some(shape)) => shape,
            Ok(None) => OirType::Struct {
                additional: None,
                fields: fields.to_vec().into(),
            },
            Err(error) => {
                ctx.in_progress.borrow_mut().remove(name);
                return Err(error.into());
            }
        };
        ctx.named_types
            .borrow_mut()
            .entry(name.to_string())
            .or_insert(shape);
        ctx.in_progress.borrow_mut().remove(name);
    }
    Ok(())
}

/// Look up a named struct alias's own shape by NAME in `schema.orbitals[].
/// types` (Gap A) — every struct alias in an orbital's file, and (via the
/// inline pre-pass) imported ones, keyed under its OWN declared name.
/// Searches every orbital's map; first hit wins. `None` when no orbital
/// carries the name (the pre-Gap-A fallback case).
///
/// The looked-up `Vec<PayloadField>` may carry one extra expansion level
/// before hitting the by-name back-reference marker, versus the shape a
/// `TypeRef` OCCURRENCE site produces — the map is built by lowering from
/// the alias's own BODY (not from a call site re-entering it), so the cycle
/// guard triggers one level deeper. Structurally equivalent; not normalized.
fn lookup_named_type_shape(name: &str, ctx: &NamedTypeCtx) -> Result<Option<OirType>, orbital_core_base::ir::types::ShapeError> {
    let declared = declared_alias(name, ctx.schema)
        .map(|members| {
            orbital_core_base::ir::types::declared_alias_shape_named(members, &|next| declared_alias(next, ctx.schema).is_some())
        })
        .transpose()?;
    Ok(declared.or_else(|| orbital_core_base::sealed::sealed_record(name)))
}

/// The members of the type `name` this program declares (an orbital's `types` or the program's); one shape per name,
/// which [`refuse_conflicting_aliases`] holds before resolving.
fn declared_alias<'s>(name: &str, schema: &'s OrbitalSchema) -> Option<&'s Vec<orbital_core_base::schema::PayloadField>> {
    schema.orbitals.iter().filter_map(|orbital| orbital.types.as_ref()).chain(schema.types.iter()).find_map(|types| types.get(name))
}

/// A declared type name that two orbitals (or an orbital and the program) give different shapes is refused: codegen
/// names one model per declared name.
fn refuse_conflicting_aliases(schema: &OrbitalSchema) -> Result<(), ResolveError> {
    let mut seen: BTreeMap<&str, serde_json::Value> = BTreeMap::new();
    for types in schema.orbitals.iter().filter_map(|orbital| orbital.types.as_ref()).chain(schema.types.iter()) {
        for (name, members) in types {
            let shape = serde_json::to_value(members).map_err(|e| ResolveError::InvalidType(e.to_string()))?;
            match seen.get(name.as_str()) {
                Some(first) if *first != shape => return Err(ResolveError::ConflictingTypeAlias(name.clone())),
                Some(_) => {}
                None => {
                    seen.insert(name.as_str(), shape);
                }
            }
        }
    }
    Ok(())
}

fn parse_payload_field_type(field_type: &str) -> Result<OirType, orbital_core_base::ir::types::ShapeError> {
    orbital_core_base::ir::types::payload_type_shape(field_type)
}

#[cfg(test)]
mod tests {
    use orbital_core_base::json_value::{from_json_str, from_json_value};
    use super::*;
    use orbital_core_base::ir::{OirBinaryOp, OirBinding};
    use orbital_core_base::schema::DispatchMode;

    #[test]
    fn a_key_typed_knob_keeps_its_nominal_type() {
        let schema = empty_schema();
        let knob = |ty: &str| -> orbital_core_base::schema::ConfigField {
            from_json_value(&serde_json::json!({ "type": ty, "required": true })).unwrap()
        };
        assert_eq!(config_field_oir_type(&knob("MessageKey"), &schema).unwrap(), OirType::MessageKey);
        assert_eq!(config_field_oir_type(&knob("[MessageKey]"), &schema).unwrap(), OirType::array(OirType::MessageKey));
        assert_eq!(config_field_oir_type(&knob("CallKey"), &schema).unwrap(), OirType::CallKey);
        assert_eq!(config_field_oir_type(&knob("string"), &schema).unwrap(), OirType::String, "control");
    }

    #[test]
    fn a_knob_without_bang_or_default_is_optional_and_the_controls_are_not() {
        let schema = empty_schema();
        let knob = |extra: serde_json::Value| -> OirType {
            let mut carrier = serde_json::json!({ "type": "MessageKey" });
            carrier.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let field: orbital_core_base::schema::ConfigField = from_json_value(&carrier).unwrap();
            config_field_oir_type(&field, &schema).unwrap()
        };
        assert_eq!(knob(serde_json::json!({})), OirType::optional(OirType::MessageKey), "G-ORBITAL-CORE-210");
        assert_eq!(knob(serde_json::json!({ "required": true })), OirType::MessageKey, "control: `!`");
        assert_eq!(knob(serde_json::json!({ "default": "k" })), OirType::MessageKey, "control: a default");
    }

    #[test]
    fn native_contract_nested_explicit_entity_markers_keep_nominal_identity() {
        let schema = empty_schema();
        let named_types = RefCell::new(BTreeMap::new());
        let in_progress = RefCell::new(HashSet::new());
        let entity_names: HashSet<String> = ["Note".to_string()].into_iter().collect();
        let ctx = NamedTypeCtx { schema: &schema, named_types: &named_types, in_progress: &in_progress, entity_names: &entity_names };
        for entity in ["Note", "Ghost"] {
            let field: orbital_core_base::schema::PayloadField = from_json_value(&serde_json::json!({
                "name": "envelope", "type": "object",
                "properties": [{ "name": "rows", "type": "[object]", "nullable": true, "entity": entity,
                    "properties": [{ "name": "id", "type": "string", "required": true }] }],
                "additionalProperties": { "name": "", "type": "object", "entity": entity,
                    "properties": [{ "name": "id", "type": "string", "required": true }] }
            })).unwrap();
            let OirType::Struct { fields, additional: Some(additional) } = payload_field_to_oir_type(&field, &ctx).unwrap() else { panic!("envelope must retain its catchall") };
            let OirType::Optional { inner } = &fields[0].field_type else { panic!("nullable nested list must retain nullability") };
            let OirType::Array { inner } = inner.as_ref() else { panic!("nested rows must remain a list") };
            if entity == "Note" {
                assert!(matches!(inner.as_ref(), OirType::Row { entity } if entity == "Note"));
                assert!(matches!(additional.as_ref(), OirType::Row { entity } if entity == "Note"));
            } else {
                assert!(matches!(inner.as_ref(), OirType::Struct { .. }));
                assert!(matches!(additional.as_ref(), OirType::Struct { .. }));
            }
        }
    }

    #[test]
    fn collect_slots_from_effect_reaches_a_render_ui_nested_inside_a_conditional() {
        let effect = OirExpr::Conditional {
            condition: orbital_core_base::value::Shared::new(OirExpr::BinaryOp {
                op: OirBinaryOp::Eq,
                left: orbital_core_base::value::Shared::new(OirExpr::Binding {
                    binding: OirBinding::new(OirBindingRoot::Config, vec!["look".to_string()]),
                }),
                right: orbital_core_base::value::Shared::new(OirExpr::String {
                    value: "compact".to_string(),
                }),
            }),
            then_branch: orbital_core_base::value::Shared::new(OirExpr::Effect {
                effect: orbital_core_base::value::Shared::new(OirEffect::RenderUi {
                    slot: "modal".to_string(),
                    pattern: OirPattern::new("form-section"),
                }),
            }),
            else_branch: orbital_core_base::value::Shared::new(OirExpr::Effect {
                effect: orbital_core_base::value::Shared::new(OirEffect::RenderUi {
                    slot: "modal".to_string(),
                    pattern: OirPattern::new("form-section-wide"),
                }),
            }),
        };

        let mut slots = std::collections::HashSet::new();
        Resolver::collect_slots_from_effect(&effect, &mut slots);
        assert!(
            slots.contains("modal"),
            "a render-ui nested inside a conditional must still register its slot, got: {slots:?}"
        );
    }

    fn resolved_call_service(json: &str) -> OirEffect {
        let sexpr: SExpression = from_json_str(json).expect("sexpr");
        match resolve_sexpr_standalone(&sexpr).expect("resolve") {
            OirExpr::Effect { effect } => orbital_core_base::value::Shared::into_inner(effect),
            other => panic!("expected an effect, got {other:?}"),
        }
    }

    #[test]
    fn call_service_options_resolve_key_and_cancelled() {
        let effect = resolved_call_service(
            r#"["call-service", "test-svc", "run", {"items": "@entity.items"},
                {"key": "@entity.batchId", "emit": {"success": "OK", "failure": "BAD", "cancelled": "STOPPED"}}]"#,
        );
        let OirEffect::CallService {
            key, emit, args, ..
        } = effect
        else {
            panic!("expected CallService");
        };
        assert!(matches!(key, Some(OirExpr::Binding { .. })), "{key:?}");
        assert!(matches!(args, OirExpr::Object { .. }));
        let emit = emit.expect("emit");
        assert_eq!(emit.cancelled.as_deref(), Some("STOPPED"));
        assert_eq!(emit.success.as_deref(), Some("OK"));
    }

    #[test]
    fn call_service_key_without_emit_is_still_options_not_args() {
        let effect = resolved_call_service(
            r#"["call-service", "test-svc", "run", {"userPrompt": "hi"}, {"key": "k1"}]"#,
        );
        let OirEffect::CallService {
            key, emit, args, ..
        } = effect
        else {
            panic!("expected CallService");
        };
        assert!(matches!(key, Some(OirExpr::String { .. })), "{key:?}");
        assert!(emit.is_none());
        let OirExpr::Object { fields } = args else {
            panic!("args must stay the payload");
        };
        assert!(fields.contains_key("userPrompt") && !fields.contains_key("key"));
    }

    #[test]
    fn call_service_three_arg_object_with_key_field_stays_the_payload() {
        let effect =
            resolved_call_service(r#"["call-service", "test-svc", "get", {"key": "@entity.key"}]"#);
        let OirEffect::CallService { key, args, .. } = effect else {
            panic!("expected CallService");
        };
        assert!(key.is_none());
        let OirExpr::Object { fields } = args else {
            panic!("expected object args");
        };
        assert!(fields.contains_key("key"));
    }

    #[test]
    fn cancel_call_resolves_its_key_expression() {
        let effect = resolved_call_service(r#"["cancel-call", "@entity.batchId"]"#);
        let OirEffect::CancelCall { key } = effect else {
            panic!("expected CancelCall");
        };
        assert!(matches!(key, OirExpr::Binding { .. }), "{key:?}");
    }

    #[test]
    fn cancel_call_requires_exactly_one_argument() {
        let none: SExpression = from_json_str(r#"["cancel-call"]"#).unwrap();
        assert!(resolve_sexpr_standalone(&none).is_err());
        let two: SExpression = from_json_str(r#"["cancel-call", "a", "b"]"#).unwrap();
        assert!(resolve_sexpr_standalone(&two).is_err());
    }

    /// A schema with no orbitals — every named-type test that doesn't
    /// exercise Gap A's `orbital.types` lookup itself uses this, so
    /// `lookup_named_type_shape` finds nothing and `register_named_type_children`
    /// falls back to the containing-struct inference (the pre-Gap-A path).
    fn empty_schema() -> OrbitalSchema {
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
            name: String::new(),
            version: None,
            description: None,
            theme: None,
            orbitals: Vec::new(),
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            schema_version: None,
            config: None,
            egress: None,
            inbound: None,
            hosts: None,
            os_grants: None,
            deployment: None,
        }
    }

    /// A config knob declared `string | Env` is tagged `union`, its variant names in `values` and their shapes in
    /// `properties`: reading `properties` alone made a record of optional members (G-ORB-629).
    #[test]
    fn a_config_knob_tagged_union_resolves_to_a_union_not_a_struct() {
        let knob = |carrier: serde_json::Value| -> OirType {
            let field: orbital_core_base::schema::ConfigField = from_json_value(&carrier).expect("knob");
            config_field_carried_type(&field).expect("resolves")
        };
        let members = serde_json::json!({
            "string": { "name": "string", "type": "string" },
            "Env": { "name": "Env", "type": "object", "properties": { "anchor": { "name": "anchor", "type": "string", "required": true } } }
        });
        let OirType::Union { variants } = knob(serde_json::json!({ "type": "string", "union": true, "values": ["string", "Env"], "properties": members, "required": true })) else {
            panic!("a union knob is a union");
        };
        assert_eq!(variants.iter().map(|v| v.name.as_str()).collect::<Vec<_>>(), ["string", "Env"], "declaration order");
        assert!(variants.iter().all(|v| v.required), "a member is never optional");
        assert!(matches!(knob(serde_json::json!({ "type": "Env", "required": true, "properties": { "anchor": { "name": "anchor", "type": "string" } } })), OirType::Struct { .. }), "control: properties alone is a record");
        assert_eq!(knob(serde_json::json!({ "type": "string", "values": ["a", "b"], "required": true })), OirType::String, "control: a literal union has no properties and stays a string");
        assert!(
            !matches!(knob(serde_json::json!({ "type": "Env", "values": ["string", "Env"], "properties": members })), OirType::Union { .. }),
            "an untagged knob is never read as a union from its field combination"
        );
    }

    /// A payload field tagged `union` carries VARIANTS in `properties`, not the
    /// members of one object. Resolving it as a struct emitted
    /// `{ string?: string; number?: number; … }` — an object of optional variant
    /// keys that the value a control actually sends (`"hello"`) does not satisfy.
    #[test]
    fn union_payload_field_resolves_to_a_union_not_a_struct() {
        let variant = |name: &str, ty: &str| orbital_core_base::schema::PayloadField {
            nullable: None,
            additional_properties: None,
            values: None,
            name: name.to_string(),
            field_type: ty.to_string(),
            required: None,
            description: None,
            properties: None,
            type_when: None,
            entity: None,
            projected_from: None,
            items: None,
            relation: None,
        };
        let field = orbital_core_base::schema::PayloadField {
            nullable: None,
            additional_properties: None,
            values: None,
            name: "value".to_string(),
            field_type: "union".to_string(),
            required: Some(true),
            description: None,
            properties: Some((vec![
                variant("string", "string"),
                variant("number", "number"),
                variant("array", "[string]"),
            ]).into()),
            type_when: None,
            entity: None,
            projected_from: None,
            items: None,
            relation: None,
        };
        let schema = empty_schema();
        let named_types = RefCell::new(BTreeMap::new());
        let in_progress = RefCell::new(HashSet::new());
        let entity_names = HashSet::new();
        let ctx = NamedTypeCtx {
            schema: &schema,
            named_types: &named_types,
            in_progress: &in_progress,
            entity_names: &entity_names,
        };
        match payload_field_to_oir_type(&field, &ctx).unwrap() {
            OirType::Union { variants } => {
                assert_eq!(variants.len(), 3);
                assert!(matches!(variants[0].field_type, OirType::String));
                assert!(matches!(variants[1].field_type, OirType::Number));
                assert!(matches!(variants[2].field_type, OirType::Array { .. }));
            }
            other => panic!("expected a union, got {other:?}"),
        }
    }

    /// A tagged-union entity field's members are never optional: the value IS
    /// one member or another. A member shape declared without `required`
    /// resolved through `resolve_field`'s optional wrapper, so every backend
    /// rendered `A | null | B | null` (TS) / `.optional()` per member (Zod).
    #[test]
    fn tagged_union_entity_field_members_are_never_optional() {
        let field: FieldDefinition = from_json_value(&serde_json::json!({
            "name": "entry",
            "type": "union",
            "values": ["MessageEntry", "ErrorEntry"],
            "properties": {
                "MessageEntry": { "type": "object", "properties": { "type": { "type": "string", "required": true } } },
                "ErrorEntry": { "type": "object", "required": true, "properties": { "type": { "type": "string", "required": true } } }
            }
        }))
        .expect("field fixture must deserialize");
        let schema = empty_schema();
        let resolved = Resolver::new(&schema)
            .resolve_field_shape(&field)
            .expect("field resolves");
        let OirType::Union { variants } = &resolved else {
            panic!("expected a union, got {resolved:?}");
        };
        assert_eq!(variants.len(), 2);
        for v in variants {
            assert!(v.required, "member {} must not be optional", v.name);
            assert!(
                matches!(v.field_type, OirType::Struct { .. }),
                "member {} must be its struct, got {:?}",
                v.name,
                v.field_type
            );
        }
    }

    /// The safety half: a plain `object` payload field with `properties` is a
    /// STRUCT and must stay one — the union arm keys strictly off `"union"`.
    #[test]
    fn object_payload_field_with_properties_still_resolves_to_a_struct() {
        let field = orbital_core_base::schema::PayloadField {
            nullable: None,
            additional_properties: None,
            values: None,
            name: "change".to_string(),
            field_type: "object".to_string(),
            required: Some(true),
            description: None,
            properties: Some((vec![orbital_core_base::schema::PayloadField {
                nullable: None,
                additional_properties: None,
                values: None,
                name: "fieldId".to_string(),
                field_type: "string".to_string(),
                required: Some(true),
                description: None,
                properties: None,
                type_when: None,
                entity: None,
                projected_from: None,
                items: None,
                relation: None,
            }]).into()),
            type_when: None,
            entity: None,
            projected_from: None,
            relation: None,
            items: None,
        };
        let schema = empty_schema();
        let named_types = RefCell::new(BTreeMap::new());
        let in_progress = RefCell::new(HashSet::new());
        let entity_names = HashSet::new();
        let ctx = NamedTypeCtx {
            schema: &schema,
            named_types: &named_types,
            in_progress: &in_progress,
            entity_names: &entity_names,
        };
        assert!(matches!(
            payload_field_to_oir_type(&field, &ctx).unwrap(),
            OirType::Struct { .. }
        ));
    }

    #[test]
    fn a_verified_payload_field_stays_the_nominal_sealed_type_and_reads_its_record() {
        let field = |field_type: &str| orbital_core_base::schema::PayloadField {
            nullable: None,
            additional_properties: None,
            values: None,
            name: "credential".to_string(),
            field_type: field_type.to_string(),
            required: Some(true),
            description: None,
            properties: None,
            type_when: None,
            entity: None,
            projected_from: None,
            items: None,
            relation: None,
        };
        let schema = empty_schema();
        let named_types = RefCell::new(BTreeMap::new());
        let in_progress = RefCell::new(HashSet::new());
        let entity_names = HashSet::new();
        let ctx = NamedTypeCtx { schema: &schema, named_types: &named_types, in_progress: &in_progress, entity_names: &entity_names };
        let shape = payload_field_to_oir_type(&field("Verified"), &ctx).unwrap();
        assert_eq!(shape, orbital_core_base::sealed::sealed_type_ref("Verified"));
        assert_eq!(
            named_types.borrow().get("Verified"),
            orbital_core_base::sealed::sealed_record("Verified").as_ref(),
            "a read through the payload finds the record's fields"
        );
        assert!(
            payload_field_to_oir_type(&field("Verifed"), &ctx).is_err() || !named_types.borrow().contains_key("Verifed"),
            "control: a misspelt name is no sealed type"
        );
    }

    /// The `PayloadField.entity` marker's whole reason to exist: an
    /// entity-typed payload field (`rows : [Note]`) is flattened to
    /// `[object]` + `properties` by the lolo lowerer, but when `entity`
    /// names a REAL declared entity, `payload_field_to_oir_type` must hand
    /// codegen `OirType::Reference` (array-wrapped), not the flattened
    /// struct — the struct loses the entity's identity, and an inferred
    /// client read of the field (e.g. a filtered collection bound into a
    /// component's `entity:` prop) then emits an inline literal that fails
    /// TS2322 against `readonly EntityRow[]` (C-COMPILED-PATH-RED, std-notes
    /// `NoteTagNotesOverlay`).
    #[test]
    fn entity_marked_payload_field_resolves_to_its_row_when_entity_is_declared() {
        let field = orbital_core_base::schema::PayloadField {
            nullable: None,
            additional_properties: None,
            values: None,
            name: "data".to_string(),
            field_type: "[object]".to_string(),
            required: None,
            description: None,
            properties: Some((vec![orbital_core_base::schema::PayloadField {
                nullable: None,
                additional_properties: None,
                values: None,
                name: "id".to_string(),
                field_type: "string".to_string(),
                required: Some(true),
                description: None,
                properties: None,
                type_when: None,
                entity: None,
                projected_from: None,
                items: None,
                relation: None,
            }]).into()),
            type_when: None,
            entity: Some(orbital_core_base::schema::NonEmptyText::lit("Note")),
            projected_from: None,
            relation: None,
            items: None,
        };
        let schema = empty_schema();
        let named_types = RefCell::new(BTreeMap::new());
        let in_progress = RefCell::new(HashSet::new());
        let entity_names: HashSet<String> = ["Note".to_string()].into_iter().collect();
        let ctx = NamedTypeCtx {
            schema: &schema,
            named_types: &named_types,
            in_progress: &in_progress,
            entity_names: &entity_names,
        };
        match payload_field_to_oir_type(&field, &ctx).unwrap() {
            OirType::Array { inner } => {
                assert!(
                    matches!(inner.as_ref(), OirType::Row { entity } if entity == "Note"),
                    "a payload field typed by an entity carries its rows: expected Array<Row(Note)>, got Array<{:?}>",
                    inner
                );
            }
            other => panic!("expected an array of Row, got {other:?}"),
        }
    }

    /// The safety fallback: when `entity` names something this schema does
    /// NOT declare (a foreign/out-of-scope name), there is no local
    /// interface to reference — keep the existing flattened-struct
    /// behavior rather than emitting a `Reference` to an entity codegen
    /// cannot import.
    #[test]
    fn entity_marked_payload_field_falls_back_to_struct_when_entity_is_not_declared() {
        let field = orbital_core_base::schema::PayloadField {
            nullable: None,
            additional_properties: None,
            values: None,
            name: "data".to_string(),
            field_type: "[object]".to_string(),
            required: None,
            description: None,
            properties: Some((vec![orbital_core_base::schema::PayloadField {
                nullable: None,
                additional_properties: None,
                values: None,
                name: "id".to_string(),
                field_type: "string".to_string(),
                required: Some(true),
                description: None,
                properties: None,
                type_when: None,
                entity: None,
                projected_from: None,
                items: None,
                relation: None,
            }]).into()),
            type_when: None,
            entity: Some(orbital_core_base::schema::NonEmptyText::lit("Ghost")),
            projected_from: None,
            relation: None,
            items: None,
        };
        let schema = empty_schema();
        let named_types = RefCell::new(BTreeMap::new());
        let in_progress = RefCell::new(HashSet::new());
        let entity_names: HashSet<String> = HashSet::new();
        let ctx = NamedTypeCtx {
            schema: &schema,
            named_types: &named_types,
            in_progress: &in_progress,
            entity_names: &entity_names,
        };
        match payload_field_to_oir_type(&field, &ctx).unwrap() {
            OirType::Array { inner } => {
                assert!(
                    matches!(inner.as_ref(), OirType::Struct { .. }),
                    "expected the flattened-struct fallback, got Array<{:?}>",
                    inner
                );
            }
            other => panic!("expected an array of Struct, got {other:?}"),
        }
    }

    /// Recursive named struct type (test 1 of the spec's required suite):
    /// a payload field shaped like the lolo lowerer's cycle-guard output for
    /// `type MenuItem = { label: string!, subMenu: [MenuItem] }` — `subMenu`
    /// carries the empty-`properties` back-reference marker — resolves to a
    /// real recursive shape (`Array<TypeRef>`), not `Reference` (which would
    /// wrongly read it as an entity) nor an infinite/empty struct, and
    /// registers `MenuItem`'s definition in the named-types registry.
    #[test]
    fn recursive_struct_payload_field_resolves_to_type_ref_and_registers() {
        let sub_menu_backref = orbital_core_base::schema::PayloadField {
            nullable: None,
            additional_properties: None,
            values: None,
            name: "subMenu".to_string(),
            field_type: "[MenuItem]".to_string(),
            required: None,
            description: None,
            properties: Some((vec![]).into()), // the back-reference marker
            type_when: None,
            entity: None,
            projected_from: None,
            items: None,
            relation: None,
        };
        let row = orbital_core_base::schema::PayloadField {
            nullable: None,
            additional_properties: None,
            values: None,
            name: "row".to_string(),
            field_type: "object".to_string(),
            required: Some(true),
            description: None,
            properties: Some((vec![
                orbital_core_base::schema::PayloadField {
                    nullable: None,
                    additional_properties: None,
                    values: None,
                    name: "label".to_string(),
                    field_type: "string".to_string(),
                    required: Some(true),
                    description: None,
                    properties: None,
                    type_when: None,
                    entity: None,
                    projected_from: None,
                    items: None,
                    relation: None,
                },
                sub_menu_backref,
            ]).into()),
            type_when: None,
            entity: None,
            projected_from: None,
            relation: None,
            items: None,
        };
        let schema = empty_schema();
        let named_types = RefCell::new(BTreeMap::new());
        let in_progress = RefCell::new(HashSet::new());
        let entity_names = HashSet::new();
        let ctx = NamedTypeCtx {
            schema: &schema,
            named_types: &named_types,
            in_progress: &in_progress,
            entity_names: &entity_names,
        };
        let resolved = payload_field_to_oir_type(&row, &ctx).unwrap();
        let OirType::Struct { fields, .. } = &resolved else {
            panic!("expected a struct, got {resolved:?}");
        };
        let sub_menu = fields
            .iter()
            .find(|f| f.name == "subMenu")
            .expect("subMenu field present");
        match &sub_menu.field_type {
            OirType::Array { inner } => {
                assert!(
                    matches!(inner.as_ref(), OirType::TypeRef { name } if name == "MenuItem"),
                    "subMenu[] element must be a TypeRef to MenuItem, got {:?}",
                    inner
                );
            }
            other => panic!("expected subMenu to be an array, got {other:?}"),
        }
        let registered = named_types
            .borrow()
            .get("MenuItem")
            .cloned()
            .expect("MenuItem must be registered");
        assert_eq!(
            registered, resolved,
            "MenuItem's registered definition must be row's own struct"
        );
    }

    /// Feature test 1's ENTITY half: a `.orb` entity field shaped like
    /// `lower/entity.rs`'s cycle-guard output for `field x : MenuItem` (a
    /// direct self-referential struct field) resolves through
    /// `resolve_field_shape` to a real recursive `OirType` — the array
    /// element is `TypeRef { name: "MenuItem" }`, not `Json` — and registers
    /// `MenuItem`'s definition.
    #[test]
    fn recursive_struct_entity_field_resolves_to_type_ref_and_registers() {
        let field: FieldDefinition = from_json_value(&serde_json::json!({
            "name": "x",
            "type": "object",
            "properties": {
                "label": { "type": "string", "required": true },
                "subMenu": {
                    "type": "array",
                    "items": { "type": "union", "values": ["MenuItem"] }
                }
            }
        }))
        .expect("field fixture must deserialize");
        let schema = OrbitalSchema {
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
            name: String::new(),
            version: None,
            description: None,
            theme: None,
            orbitals: Vec::new(),
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            schema_version: None,
            config: None,
            egress: None,
            inbound: None,
            hosts: None,
            os_grants: None,
            deployment: None,
        };
        let resolver = Resolver::new(&schema);
        let resolved = resolver
            .resolve_field_shape(&field)
            .expect("field resolves");
        let OirType::Struct { fields, .. } = &resolved else {
            panic!("expected a struct, got {resolved:?}");
        };
        let sub_menu = fields
            .iter()
            .find(|f| f.name == "subMenu")
            .expect("subMenu field present");
        // `subMenu` carries no `required` key in the fixture — the honest
        // read (`resolve_field`'s `unwrap_or(false)`) is optional, so
        // `OirField::optional` wraps the shape in `Optional`; unwrap it the
        // same way entity-interface codegen does (`!field.required` arm)
        // before checking the recursive element type this test cares about.
        assert!(!sub_menu.required, "unmarked field must resolve optional");
        let sub_menu_type = match &sub_menu.field_type {
            OirType::Optional { inner } => inner.as_ref(),
            other => other,
        };
        match sub_menu_type {
            OirType::Array { inner } => {
                assert!(
                    matches!(inner.as_ref(), OirType::TypeRef { name } if name == "MenuItem"),
                    "subMenu[] element must be a TypeRef to MenuItem, got {:?}",
                    inner
                );
            }
            other => panic!("expected subMenu to be an array, got {other:?}"),
        }
        let registered = resolver
            .named_types
            .borrow()
            .get("MenuItem")
            .cloned()
            .expect("MenuItem must be registered");
        assert_eq!(registered, resolved);
    }

    /// Mutual recursion (coordinator review 2026-09-02): `type A = { b : B
    /// }`, `type B = { a : A }` — the containing-struct inference
    /// (`register_named_type_children`'s old, buggy sole source) would
    /// register B's struct (`{ a: TypeRef A }`) as "A"'s definition, since B
    /// is what directly contains the back-reference to A. The fix looks
    /// "A" up BY NAME in `schema.orbitals[].types` (Gap A) instead, which
    /// carries A's own true shape (`{ b: … }`) independent of where the
    /// `TypeRef` occurrence happens to sit.
    #[test]
    fn mutual_recursion_registers_each_name_under_its_own_shape_not_the_containing_struct() {
        // `Orbital.types`, as `lower/mod.rs`'s Gap-A pre-pass would populate
        // it: each alias keyed under its OWN name, body-first (one extra
        // expansion level before the by-name marker — see
        // `lookup_named_type_shape`'s doc; not normalized).
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "MutualApp",
            "version": "1.0.0",
            "orbitals": [{
                "name": "MutualOrbital",
                "entity": { "name": "Container", "fields": [] },
                "traits": [],
                "pages": [],
                "types": {
                    "A": [{
                        "name": "b", "type": "object", "properties": [
                            { "name": "a", "type": "object", "properties": [
                                { "name": "b", "type": "B", "properties": [] }
                            ]}
                        ]
                    }],
                    "B": [{
                        "name": "a", "type": "object", "properties": [
                            { "name": "b", "type": "object", "properties": [
                                { "name": "a", "type": "A", "properties": [] }
                            ]}
                        ]
                    }]
                }
            }]
        }))
        .expect("schema fixture must deserialize");

        // An entity field `x : A` — `lower/entity.rs`'s lowered shape for a
        // mutually-recursive struct field: full expansion down to the FIRST
        // re-entrant occurrence (`x.b.a` re-enters "A").
        let field: FieldDefinition = from_json_value(&serde_json::json!({
            "name": "x",
            "type": "object",
            "properties": {
                "b": {
                    "type": "object",
                    "properties": {
                        "a": { "type": "union", "values": ["A"] }
                    }
                }
            }
        }))
        .expect("field fixture must deserialize");

        let resolver = Resolver::new(&schema);
        resolver
            .resolve_field_shape(&field)
            .expect("field resolves");

        let registered = resolver
            .named_types
            .borrow()
            .get("A")
            .cloned()
            .expect("A must be registered");
        let OirType::Struct { fields, .. } = &registered else {
            panic!("expected a struct, got {registered:?}");
        };
        assert_eq!(
            fields.len(),
            1,
            "A's registered shape must be its OWN single field, not the containing B-shaped struct"
        );
        assert_eq!(
            fields[0].name, "b",
            "A's registered shape must start with field 'b' (its own field) — 'a' would mean the \
             containing struct (B's) was registered instead, the mutual-recursion bug"
        );
    }

    /// Safety test 3's L2 half: a single-member back-reference resolves to a
    /// `TypeRef`, never something a downstream reader could mistake for an
    /// enum's declared-value list (the field carries no `Enum`/values at
    /// all — `TypeRef` is a distinct variant).
    #[test]
    fn single_member_backref_is_not_an_enum_shape() {
        let field: FieldDefinition = from_json_value(&serde_json::json!({
            "type": "union",
            "values": ["MenuItem"]
        }))
        .expect("field fixture must deserialize");
        let schema = OrbitalSchema {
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
            name: String::new(),
            version: None,
            description: None,
            theme: None,
            orbitals: Vec::new(),
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            schema_version: None,
            config: None,
            egress: None,
            inbound: None,
            hosts: None,
            os_grants: None,
            deployment: None,
        };
        let resolver = Resolver::new(&schema);
        let resolved = resolver.resolve_field_shape(&field).expect("resolves");
        assert!(
            matches!(&resolved, OirType::TypeRef { name } if name == "MenuItem"),
            "expected TypeRef, got {resolved:?}"
        );
        assert!(
            !matches!(resolved, OirType::Enum { .. }),
            "a back-reference must never resolve to Enum"
        );
    }

    /// A union that names a list of types without a shape for them is not a type: resolution refuses it
    /// rather than inventing an untyped value. Control: the single-name form is the by-name reference.
    #[test]
    fn a_union_without_variant_shapes_is_refused_not_degraded() {
        let schema = OrbitalSchema {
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
            name: String::new(),
            version: None,
            description: None,
            theme: None,
            orbitals: Vec::new(),
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            schema_version: None,
            config: None,
            egress: None,
            inbound: None,
            hosts: None,
            os_grants: None,
            deployment: None,
        };
        let resolver = Resolver::new(&schema);
        for malformed in [
            serde_json::json!({ "type": "union" }),
            serde_json::json!({ "type": "union", "values": ["A", "B"] }),
            serde_json::json!({ "type": "union", "values": ["A"], "properties": {} }),
        ] {
            let field: FieldDefinition = from_json_value(&malformed).unwrap();
            assert!(resolver.resolve_field_shape(&field).is_err(), "{malformed}");
        }
        let by_name: FieldDefinition =
            from_json_value(&serde_json::json!({ "type": "union", "values": ["Node"] }))
                .unwrap();
        assert!(matches!(
            resolver.resolve_field_shape(&by_name),
            Ok(OirType::TypeRef { .. })
        ));
    }

    #[test]
    fn theme_key_precedence_orbital_over_app_over_default() {
        let orb = ThemeRef::Reference("clay-light".to_string());
        let app = ThemeRef::Reference("linear-clean-light".to_string());
        assert_eq!(resolve_theme_key(Some(&orb), Some(&app)), "clay-light");
        assert_eq!(resolve_theme_key(None, Some(&app)), "linear-clean-light");
        assert_eq!(resolve_theme_key(None, None), DEFAULT_THEME_KEY);
        let empty = ThemeRef::Reference(String::new());
        assert_eq!(
            resolve_theme_key(Some(&empty), Some(&app)),
            "linear-clean-light"
        );
    }

    /// `.lolo` `[number, number, number]` is a tuple in both type-string parsers (payload
    /// fields and declared config/struct types); `[T]` stays an array.
    #[test]
    fn a_tuple_type_string_resolves_to_a_tuple() {
        let n3 = OirType::Tuple {
            items: vec![OirType::Number, OirType::Number, OirType::Number],
        };
        assert_eq!(parse_payload_field_type("[number, number, number]").unwrap(), n3);
        assert_eq!(
            parse_payload_field_type("[number]").unwrap(),
            OirType::array(OirType::Number)
        );
        let schema: OrbitalSchema =
            from_json_value(&serde_json::json!({ "name": "T", "orbitals": [] })).unwrap();
        let resolver = Resolver::new(&schema);
        assert_eq!(resolver.type_string_to_oir("[number, number, number]").unwrap(), n3);
        assert_eq!(
            resolver.type_string_to_oir("[string, number]").unwrap(),
            OirType::Tuple {
                items: vec![OirType::String, OirType::Number]
            }
        );
        assert_eq!(
            resolver.type_string_to_oir("[number]").unwrap(),
            OirType::array(OirType::Number)
        );
    }

    /// A tuple's slots ride `properties` by index; resolution must read them as slots, not
    /// as a struct with fields `0`, `1`, `2` (member and knob alike).
    #[test]
    fn a_tuple_field_and_knob_resolve_to_tuples() {
        let n3 = OirType::Tuple {
            items: vec![OirType::Number, OirType::Number, OirType::Number],
        };
        let slots = serde_json::json!({ "0": { "type": "number" }, "1": { "type": "number" }, "2": { "type": "number" } });
        let schema: OrbitalSchema =
            from_json_value(&serde_json::json!({ "name": "T", "orbitals": [] })).unwrap();
        let resolver = Resolver::new(&schema);
        let member: FieldDefinition = from_json_value(&serde_json::json!({ "name": "position", "type": "tuple", "properties": slots }))
        .unwrap();
        assert_eq!(resolver.resolve_field_shape(&member).expect("resolves"), n3);
        let knob: orbital_core_base::schema::ConfigField = from_json_value(&serde_json::json!({ "type": "[number, number, number]", "properties": slots, "required": true }))
        .unwrap();
        assert_eq!(resolver.resolve_config_field_shape(&knob).unwrap(), n3);
    }

    #[test]
    fn a_row_of_the_entity_an_unset_knob_names_is_an_empty_record() {
        assert_eq!(
            parse_payload_field_type("@entity(captureEntity)").unwrap(),
            OirType::Struct { additional: None, fields: Default::default() }
        );
        assert_eq!(
            parse_payload_field_type("$t").unwrap(),
            OirType::Var { name: "t".into() }
        );
        assert_eq!(
            parse_payload_field_type("[$t]").unwrap(),
            OirType::array(OirType::Var { name: "t".into() })
        );
        assert_eq!(
            parse_payload_field_type("$").unwrap(),
            OirType::Reference { entity: "$".into() },
            "control: no name"
        );
        assert_eq!(
            parse_payload_field_type("[@entity(captureEntity)]").unwrap(),
            OirType::array(OirType::Struct { additional: None, fields: Default::default() })
        );
        // control: a bare name stays a reference to the entity it names.
        assert_eq!(
            parse_payload_field_type("Order").unwrap(),
            OirType::Reference {
                entity: "Order".to_string()
            }
        );
    }

    #[test]
    fn a_type_with_no_shape_fails_resolution_with_the_position() {
        let schema = empty_schema();
        let resolver = Resolver::new(&schema);
        let field = |ty: &str| -> orbital_core_base::schema::ConfigField {
            from_json_value(&serde_json::json!({ "type": ty, "required": true })).unwrap()
        };
        for generic in ["array", "list", "json"] {
            let error = resolver.resolve_config_field_shape(&field(generic)).unwrap_err();
            assert!(matches!(error, ResolveError::NoShape(_)), "{generic}: {error}");
        }
        assert_eq!(resolver.resolve_config_field_shape(&field("[string]")).unwrap(), OirType::array(OirType::String), "control: a typed list resolves");
        assert_eq!(
            resolver.resolve_config_field_shape(&field("object")).unwrap(),
            OirType::Struct { fields: orbital_core_base::ir::types::no_fields(), additional: None },
            "an `object` text is the same empty record a payload's is"
        );
        assert_eq!(resolver.resolve_config_field_shape(&field("render-ui")).unwrap(), OirType::SExpr, "render-ui is an expression tree");
        let entity: FieldDefinition = from_json_value(&serde_json::json!({ "type": "object" })).unwrap();
        assert!(matches!(resolver.resolve_field_shape(&entity), Err(ResolveError::NoShape(_))));
        let array: FieldDefinition = from_json_value(&serde_json::json!({ "type": "array" })).unwrap();
        assert!(matches!(resolver.resolve_field_shape(&array), Err(ResolveError::NoShape(_))));
    }

    #[test]
    fn parse_payload_field_type_primitives() {
        assert_eq!(parse_payload_field_type("string").unwrap(), OirType::String);
        assert_eq!(parse_payload_field_type("int").unwrap(), OirType::Integer);
        assert_eq!(parse_payload_field_type("boolean").unwrap(), OirType::Boolean);
        assert_eq!(
            parse_payload_field_type("object").unwrap(),
            OirType::Struct { additional: None, fields: Default::default() }
        );
    }

    #[test]
    fn parse_payload_field_type_semantic_scalars() {
        // @entity payload expansion feeds entity field-type strings verbatim —
        // every FieldType keyword must resolve, never fall through to Reference
        assert_eq!(parse_payload_field_type("email").unwrap(), OirType::Email);
        assert_eq!(parse_payload_field_type("phone").unwrap(), OirType::Phone);
        assert_eq!(parse_payload_field_type("money").unwrap(), OirType::Money);
        assert_eq!(parse_payload_field_type("file").unwrap(), OirType::File);
        assert_eq!(parse_payload_field_type("timestamp").unwrap(), OirType::DateTime);
        assert_eq!(parse_payload_field_type("relation").unwrap(), OirType::String);
        assert_eq!(parse_payload_field_type("enum").unwrap(), OirType::String);
    }

    #[test]
    fn parse_payload_field_type_array_of_reference() {
        let parsed = parse_payload_field_type("[CartItem]").unwrap();
        match parsed {
            OirType::Array { inner } => match *inner {
                OirType::Reference { entity } => assert_eq!(entity, "CartItem"),
                other => panic!("expected Reference inside Array, got {:?}", other),
            },
            other => panic!("expected Array, got {:?}", other),
        }
    }

    #[test]
    fn parse_payload_field_type_map() {
        let parsed = parse_payload_field_type("Map<string,SimulationParameter>").unwrap();
        match parsed {
            OirType::Map { key, value } => {
                assert_eq!(*key, OirType::String);
                match *value {
                    OirType::Reference { entity } => assert_eq!(entity, "SimulationParameter"),
                    other => panic!("expected Reference value, got {:?}", other),
                }
            }
            other => panic!("expected Map, got {:?}", other),
        }
    }

    #[test]
    fn parse_payload_field_type_map_nested_value() {
        // `Map string (Map string Foo)` — value is itself a map.
        let parsed = parse_payload_field_type("Map<string,Map<string,Foo>>").unwrap();
        match parsed {
            OirType::Map { key, value } => {
                assert_eq!(*key, OirType::String);
                match *value {
                    OirType::Map { value: inner, .. } => match *inner {
                        OirType::Reference { entity } => assert_eq!(entity, "Foo"),
                        other => panic!("expected nested Reference, got {:?}", other),
                    },
                    other => panic!("expected nested Map, got {:?}", other),
                }
            }
            other => panic!("expected Map, got {:?}", other),
        }
    }

    #[test]
    fn parse_payload_field_type_bare_reference() {
        match parse_payload_field_type("User").unwrap() {
            OirType::Reference { entity } => assert_eq!(entity, "User"),
            other => panic!("expected Reference, got {:?}", other),
        }
    }

    fn alias_schema(second_text_shape: &str) -> OrbitalSchema {
        let matched = r#"[{ "name": "", "type": "union", "projectedFrom": { "type": "Matched" }, "properties": [
            { "name": "MatchedText", "type": "object", "projectedFrom": { "type": "MatchedText" },
              "properties": [{ "name": "text", "type": "string", "required": true }] },
            { "name": "MatchedIndex", "type": "object", "projectedFrom": { "type": "MatchedIndex" },
              "properties": [{ "name": "index", "type": "int", "required": true }] } ] }]"#;
        let text = r#"[{ "name": "text", "type": "string", "required": true }]"#;
        let index = r#"[{ "name": "index", "type": "int", "required": true }]"#;
        let payload = r#"[{ "name": "matched", "type": "union", "required": true, "projectedFrom": { "type": "Matched" }, "properties": [
            { "name": "MatchedText", "type": "object", "projectedFrom": { "type": "MatchedText" },
              "properties": [{ "name": "text", "type": "string", "required": true }] },
            { "name": "MatchedIndex", "type": "object", "projectedFrom": { "type": "MatchedIndex" },
              "properties": [{ "name": "index", "type": "int", "required": true }] } ] },
            { "name": "note", "type": "object", "properties": [{ "name": "n", "type": "string" }] }]"#;
        from_json_str(&format!(
            r#"{{ "name": "t", "version": "1.0.0", "orbitals": [
              {{ "name": "O", "types": {{ "Matched": {matched}, "MatchedText": {text}, "MatchedIndex": {index} }},
                "entity": {{ "name": "W", "fields": [] }},
                "traits": [{{ "name": "Sink", "stateMachine": {{
                  "states": [{{ "name": "idle", "isInitial": true }}],
                  "events": [{{ "key": "GOT", "payloadSchema": {payload} }}],
                  "transitions": [] }} }}] }},
              {{ "name": "P", "types": {{ "MatchedText": {second_text_shape} }},
                "entity": {{ "name": "V", "fields": [] }}, "traits": [] }} ] }}"#
        ))
        .expect("fixture parses")
    }

    /// A payload field typed by a declared alias resolves to the alias by name, and the alias's union arms to their
    /// own declared names, each registered once in `named_types`; an anonymous record stays inline.
    #[test]
    fn a_payload_field_typed_by_a_declared_alias_is_a_type_ref_and_its_arms_are_named() {
        let text = r#"[{ "name": "text", "type": "string", "required": true }]"#;
        let module = resolve_to_oir(&alias_schema(text)).expect("resolves");
        let event = module.traits[0].events.iter().find(|e| e.key == "GOT").expect("GOT");
        let schema = event.payload_schema.as_ref().expect("payload");
        assert_eq!(schema.get("matched"), Some(&OirType::TypeRef { name: "Matched".to_string() }));
        assert!(matches!(schema.get("note"), Some(OirType::Struct { .. })), "control: an anonymous record stays inline");
        let Some(OirType::Union { variants }) = module.named_types.get("Matched") else {
            panic!("Matched is registered as its union: {:?}", module.named_types.keys().collect::<Vec<_>>())
        };
        let arms: Vec<(&str, &OirType)> = variants.iter().map(|v| (v.name.as_str(), &v.field_type)).collect();
        assert_eq!(arms, [
            ("MatchedText", &OirType::TypeRef { name: "MatchedText".to_string() }),
            ("MatchedIndex", &OirType::TypeRef { name: "MatchedIndex".to_string() })
        ]);
        assert!(matches!(module.named_types.get("MatchedText"), Some(OirType::Struct { .. })));
        assert!(matches!(module.named_types.get("MatchedIndex"), Some(OirType::Struct { .. })));
    }

    /// One declared name with two shapes across orbitals is refused; the same shape twice is one type.
    #[test]
    fn a_declared_type_name_with_two_shapes_is_refused_and_one_shape_twice_resolves() {
        let other = r#"[{ "name": "text", "type": "number", "required": true }]"#;
        assert!(matches!(
            resolve_to_oir(&alias_schema(other)),
            Err(ResolveError::ConflictingTypeAlias(name)) if name == "MatchedText"
        ));
        let same = r#"[{ "name": "text", "type": "string", "required": true }]"#;
        assert!(resolve_to_oir(&alias_schema(same)).is_ok(), "control: the same shape declared twice is one type");
    }

    /// `(navigate path payload)` must resolve the payload arg into
    /// `OirEffect::Navigate.params` — §48 closure: the JS runtime path
    /// already merges route params + navigate payload into INIT, and the
    /// compiled path was silently dropping this arg.
    #[test]
    fn navigate_with_payload_resolves_params() {
        let schema: OrbitalSchema = from_json_str(
            r#"{
              "name": "t", "version": "1.0.0",
              "orbitals": [{
                "name": "O",
                "entity": { "name": "W", "fields": [] },
                "traits": [{
                  "name": "Panel",
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{
                      "from": "idle", "to": "idle", "event": "GO",
                      "effects": [["navigate", "/detail", { "foo": "bar" }]]
                    }]
                  }
                }]
              }]
            }"#,
        )
        .expect("fixture parses");

        let module = resolve_to_oir(&schema).expect("resolves");
        let effect = module.traits[0].transitions[0].effects[0]
            .as_effect()
            .expect("navigate resolves to an effect expr");
        match effect {
            OirEffect::Navigate { params, .. } => {
                assert!(params.is_some(), "payload arg must resolve into params");
            }
            other => panic!("expected Navigate, got {:?}", other),
        }
    }

    /// `(navigate path)` with no payload arg must serialize byte-identically
    /// to before — `params` stays `None` and, via `skip_serializing_if`,
    /// contributes no `"params"` key to the OIR JSON at all.
    #[test]
    fn navigate_without_payload_omits_params_key_from_oir_json() {
        let schema: OrbitalSchema = from_json_str(
            r#"{
              "name": "t", "version": "1.0.0",
              "orbitals": [{
                "name": "O",
                "entity": { "name": "W", "fields": [] },
                "traits": [{
                  "name": "Panel",
                  "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "transitions": [{
                      "from": "idle", "to": "idle", "event": "GO",
                      "effects": [["navigate", "/detail"]]
                    }]
                  }
                }]
              }]
            }"#,
        )
        .expect("fixture parses");

        let module = resolve_to_oir(&schema).expect("resolves");
        let effect = module.traits[0].transitions[0].effects[0]
            .as_effect()
            .expect("navigate resolves to an effect expr");
        match effect {
            OirEffect::Navigate { params, .. } => assert!(params.is_none()),
            other => panic!("expected Navigate, got {:?}", other),
        }

        let json = serde_json::to_string(&module).expect("module serializes");
        assert!(
            !json.contains("\"params\""),
            "a payload-less navigate must not serialize a params key:\n{json}"
        );
    }

    #[test]
    fn page_binding_takes_current_trait_name_via_ref_id() {
        // V4 codegen surface: a page trait ref carrying a STALE `reference` name
        // but a stable `refId` must resolve to the trait's CURRENT name in the
        // OIR binding — this is what replaced the deleted `rewrite_page_trait_refs`
        // token rewrite for codegen. The inline trait is named "RenamedTrait" and
        // carries id "trt_x"; the page ref says "OldName" + refId "trt_x".
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "App",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "fields": [{ "name": "title", "type": "string" }] },
                "traits": [{
                    "name": "RenamedTrait",
                    "id": "trt_x00000000000000000000000",
                    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] }
                }],
                "pages": [{
                    "name": "P",
                    "path": "/p",
                    "traits": [{ "ref": "OldName", "refId": "trt_x00000000000000000000000" }]
                }]
            }]
        }))
        .expect("fixture parses");

        let oir = resolve_to_oir(&schema).expect("resolves");
        let page = oir.pages.first().expect("one page");
        let binding = page.traits.first().expect("one binding");
        assert_eq!(
            binding.trait_name, "RenamedTrait",
            "page binding must take the current name resolved via ref_id, not the stale ref name"
        );
        assert_eq!(
            binding.trait_id.as_deref(),
            Some("trt_x00000000000000000000000")
        );
    }

    #[test]
    fn entity_collection_is_the_declared_one_else_the_entity_name() {
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "app", "version": "1.0.0",
            "orbitals": [
                { "name": "A", "entity": { "name": "InterviewSlot", "fields": [{ "name": "title", "type": "string" }] }, "traits": [], "pages": [] },
                { "name": "B", "entity": { "name": "Booking", "collection": "bookings_v2", "fields": [{ "name": "title", "type": "string" }] }, "traits": [], "pages": [] }
            ]
        }))
        .expect("fixture parses");
        let oir = resolve_to_oir(&schema).expect("resolves");
        let collection = |name: &str| oir.entities.iter().find(|e| e.name == name).unwrap().collection.clone();
        assert_eq!(collection("InterviewSlot"), "InterviewSlot");
        assert_eq!(collection("Booking"), "bookings_v2");
    }

    fn relation_schema(display: serde_json::Value) -> OrbitalSchema {
        from_json_value(&serde_json::json!({
            "name": "app", "version": "1.0.0",
            "orbitals": [
                { "name": "O", "traits": [], "pages": [],
                  "entity": { "name": "Item", "fields": [
                    { "name": "id", "type": "string" },
                    { "name": "owner", "type": "relation", "relation": { "entity": "Owner", "cardinality": "one", "display": display } }
                ] } },
                { "name": "P", "traits": [], "pages": [],
                  "entity": { "name": "Owner", "fields": [{ "name": "id", "type": "string" }, { "name": "callsign", "type": "string" }] } }
            ]
        }))
        .expect("fixture parses")
    }

    #[test]
    fn a_relation_display_names_a_field_of_the_target_and_reaches_the_ir() {
        let oir = resolve_to_oir(&relation_schema(serde_json::json!("callsign"))).expect("resolves");
        let item = oir.entities.iter().find(|e| e.name == "Item").unwrap();
        let relation = item.fields.iter().find(|f| f.name == "owner").unwrap().relation.clone().unwrap();
        assert_eq!(relation.display.as_deref(), Some("callsign"));
        let control = resolve_to_oir(&relation_schema(serde_json::Value::Null)).expect("an undeclared display resolves");
        let item = control.entities.iter().find(|e| e.name == "Item").unwrap();
        assert_eq!(item.fields.iter().find(|f| f.name == "owner").unwrap().relation.clone().unwrap().display, None);
    }

    #[test]
    fn a_relation_display_naming_no_field_of_the_target_is_refused() {
        let err = resolve_to_oir(&relation_schema(serde_json::json!("nickname"))).unwrap_err();
        assert!(matches!(&err, ResolveError::RelationDisplayUnknown { target, display, .. } if target == "Owner" && display == "nickname"), "{err}");
    }

    #[test]
    fn a_traits_render_ui_fields_are_stamped_from_its_linked_entity() {
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "app", "version": "1.0.0",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "fields": [
                    { "name": "title", "type": "string", "required": true },
                    { "name": "status", "type": "string", "values": ["open", "done"] }
                ] },
                "traits": [{
                    "name": "T", "linkedEntity": "E",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "OPEN" }],
                        "transitions": [{
                            "from": "idle", "to": "idle", "event": "OPEN",
                            "effects": [["render-ui", "main", { "type": "form", "fields": ["title", { "name": "status", "label": "S" }, "ghost"] }]]
                        }]
                    }
                }],
                "pages": []
            }]
        }))
        .expect("fixture parses");
        let oir = resolve_to_oir(&schema).expect("resolves");
        let effect = oir.traits[0].transitions[0].effects[0].clone();
        let OirExpr::Effect { effect } = effect else { panic!("render-ui effect expected") };
        let OirEffect::RenderUi { pattern, .. } = orbital_core_base::value::Shared::into_inner(effect) else { panic!("render-ui expected") };
        let fields = serde_json::to_value(&pattern.config["fields"]).expect("serializes");
        assert_eq!(
            fields,
            serde_json::json!([
                { "name": "title", "label": "title", "type": "string", "required": true },
                { "name": "status", "label": "S", "type": "string", "values": ["open", "done"] },
                "ghost"
            ])
        );
    }

    #[test]
    fn page_not_found_marker_is_stamped_on_the_resolved_page() {
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "app", "version": "1.0.0",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "fields": [{ "name": "title", "type": "string" }] },
                "traits": [],
                "pages": [
                    { "name": "First", "path": "/first", "traits": [] },
                    { "name": "Gone", "path": "/gone", "isNotFound": true, "traits": [] }
                ]
            }]
        }))
        .expect("fixture parses");
        let oir = resolve_to_oir(&schema).expect("resolves");
        assert!(!oir.pages[0].is_not_found);
        assert!(oir.pages[1].is_not_found);
        assert_eq!(oir.not_found_page().map(|p| p.name.as_str()), Some("Gone"));
    }

    #[test]
    fn page_initial_marker_is_stamped_on_the_resolved_page() {
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "app", "version": "1.0.0",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "fields": [{ "name": "title", "type": "string" }] },
                "traits": [],
                "pages": [
                    { "name": "First", "path": "/first", "traits": [] },
                    { "name": "Second", "path": "/second", "isInitial": true, "traits": [] }
                ]
            }]
        }))
        .expect("fixture parses");
        let oir = resolve_to_oir(&schema).expect("resolves");
        assert!(!oir.pages[0].is_initial);
        assert!(oir.pages[1].is_initial);
        assert_eq!(oir.initial_page().map(|p| p.name.as_str()), Some("Second"));
    }

    #[test]
    fn config_forward_event_resolved_empty_is_omitted_from_oir() {
        // Mirrors what the inline phase leaves behind for a config-forward
        // event (`@config.extraAddonEvent -> external {...}`) whose knob is
        // unset at every call site: `resolve_config_ref_event_name` resolves
        // it to the knob's declared default, `""` — a real, deliberate value
        // meaning "this optional event slot is unfulfilled", not a
        // substitution failure. Resolve must not turn that into an OirEvent.
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "App",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "fields": [{ "name": "title", "type": "string" }] },
                "traits": [{
                    "name": "Board",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [],
                        "events": [{
                            "key": "",
                            "name": "extra addon event",
                            "payloadSchema": [{ "name": "id", "type": "string" }]
                        }]
                    }
                }]
            }]
        }))
        .expect("fixture parses");

        let oir = resolve_to_oir(&schema).expect("resolves");
        let board = oir
            .traits
            .iter()
            .find(|t| t.name == "Board")
            .expect("trait present");
        assert!(
            board.events.iter().all(|e| !e.key.is_empty()),
            "an unfulfilled config-forward event slot must not become an OirEvent: {:?}",
            board.events
        );
        assert!(board.events.is_empty());
    }

    #[test]
    fn config_forward_event_resolved_to_a_name_survives_with_payload_schema() {
        // Same slot, but the knob resolved to a concrete literal (what the
        // inline phase leaves behind when a call site sets it, e.g.
        // `extraAddonEvent: "PRODUCE"`) — the event must reach OIR intact.
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "App",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "fields": [{ "name": "title", "type": "string" }] },
                "traits": [{
                    "name": "Board",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "transitions": [],
                        "events": [{
                            "key": "PRODUCE",
                            "name": "extra addon event",
                            "payloadSchema": [{ "name": "id", "type": "string" }]
                        }]
                    }
                }]
            }]
        }))
        .expect("fixture parses");

        let oir = resolve_to_oir(&schema).expect("resolves");
        let board = oir
            .traits
            .iter()
            .find(|t| t.name == "Board")
            .expect("trait present");
        let event = board
            .events
            .iter()
            .find(|e| e.key == "PRODUCE")
            .expect("named config-forward event survives");
        assert!(event
            .payload_schema
            .as_ref()
            .expect("payload schema kept")
            .contains_key("id"));
    }

    #[test]
    fn test_resolve_minimal_schema() {
        let schema = OrbitalSchema {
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
            name: "TestApp".to_string(),
            version: Some("1.0.0".to_string()),
            description: None,
            orbitals: vec![],
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            schema_version: None,
            config: None,
            egress: None,
            inbound: None,
            hosts: None,
            os_grants: None,
            deployment: None,
        };

        let result = resolve_to_oir(&schema);
        assert!(result.is_ok());

        let oir = result.unwrap();
        assert_eq!(oir.name, "TestApp");
        assert_eq!(oir.version, "1.0.0");
    }

    fn tick_with_interval(
        interval: orbital_core_base::schema::StringOrNumber,
    ) -> orbital_core_base::schema::TickDefinition {
        orbital_core_base::schema::TickDefinition {
            name: orbital_core_base::schema::NonEmptyText::lit("testTick"),
            interval: Some(interval),
            at: None,
            guard: None,
            effects: vec![],
            applies_to: None,
            description: None,
            background: false,
            while_visible: false,
            hot: false,
            after_entry_ms: None,
        }
    }

    fn empty_resolver() -> Resolver<'static> {
        static SCHEMA: std::sync::OnceLock<OrbitalSchema> = std::sync::OnceLock::new();
        let schema = SCHEMA.get_or_init(|| OrbitalSchema {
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
            name: "Test".to_string(),
            version: None,
            description: None,
            orbitals: vec![],
            metadata: None,
            ledger: None,
            dispatch_kernel: None,
            schema_version: None,
            config: None,
            egress: None,
            inbound: None,
            hosts: None,
            os_grants: None,
            deployment: None,
        });
        Resolver::new(schema)
    }

    fn relation_field_json(cardinality: &str) -> FieldDefinition {
        from_json_value(&serde_json::json!({
            "name": "revisions",
            "type": "relation",
            "relation": { "entity": "Revision", "cardinality": cardinality }
        }))
        .expect("relation field")
    }

    #[test]
    fn resolve_field_shape_to_many_relation_is_array_of_reference() {
        let resolver = empty_resolver();
        for c in ["many", "one-to-many", "many-to-many"] {
            assert_eq!(
                resolver
                    .resolve_field_shape(&relation_field_json(c))
                    .unwrap(),
                OirType::array(OirType::reference("Revision")),
                "{c}"
            );
        }
    }

    #[test]
    fn resolve_field_shape_intrinsic_to_many_relation_is_array_of_row() {
        let resolver = empty_resolver();
        for c in ["many", "one-to-many", "many-to-many"] {
            let mut field = relation_field_json(c);
            field.intrinsic = Some(true);
            assert_eq!(
                resolver.resolve_field_shape(&field).unwrap(),
                OirType::array(OirType::row("Revision")),
                "{c}"
            );
        }
    }

    /// `loadedRow : RecordItem @intrinsic` holds the fetched row, not its id (core `field_shape`).
    #[test]
    fn resolve_field_shape_intrinsic_to_one_relation_is_a_row() {
        let resolver = empty_resolver();
        let mut field = relation_field_json("many-to-one");
        field.intrinsic = Some(true);
        assert_eq!(
            resolver.resolve_field_shape(&field).unwrap(),
            OirType::row("Revision")
        );
    }

    #[test]
    fn resolve_field_shape_to_one_relation_is_reference() {
        let resolver = empty_resolver();
        for c in ["one", "many-to-one"] {
            assert_eq!(
                resolver
                    .resolve_field_shape(&relation_field_json(c))
                    .unwrap(),
                OirType::reference("Revision"),
                "{c}"
            );
        }
    }

    #[test]
    fn resolve_tick_keeps_the_states_it_applies_to() {
        let resolver = empty_resolver();
        let mut tick = tick_with_interval(orbital_core_base::schema::StringOrNumber::String(
            "1s".to_string(),
        ));
        tick.applies_to = Some(vec!["editing".to_string(), "review".to_string()]);
        let resolved = resolver.resolve_tick(&tick).expect("tick resolves");
        assert_eq!(
            resolved.applies_to,
            vec!["editing".to_string(), "review".to_string()]
        );
    }

    #[test]
    fn control_a_tick_without_applies_to_runs_in_every_state() {
        let resolver = empty_resolver();
        let tick = tick_with_interval(orbital_core_base::schema::StringOrNumber::String(
            "1s".to_string(),
        ));
        assert!(resolver
            .resolve_tick(&tick)
            .expect("tick resolves")
            .applies_to
            .is_empty());
    }

    #[test]
    fn resolve_tick_cron_expression_becomes_oir_cron() {
        let resolver = empty_resolver();
        let tick = tick_with_interval(orbital_core_base::schema::StringOrNumber::String(
            "0 9 * * *".to_string(),
        ));
        let resolved = resolver
            .resolve_tick(&tick)
            .expect("valid cron should resolve");
        assert_eq!(
            resolved.interval,
            OirInterval::Cron {
                expression: "0 9 * * *".to_string()
            }
        );
    }

    #[test]
    fn resolve_tick_garbage_string_is_rejected_not_silently_1s() {
        let resolver = empty_resolver();
        let tick = tick_with_interval(orbital_core_base::schema::StringOrNumber::String(
            "not a valid interval".to_string(),
        ));
        let err = resolver
            .resolve_tick(&tick)
            .expect_err("garbage interval must be rejected, not silently default to 1s");
        assert!(matches!(err, ResolveError::InvalidTickInterval(_)));
    }

    #[test]
    fn resolve_tick_duration_suffixes_all_resolve() {
        let resolver = empty_resolver();
        let cases: &[(&str, OirInterval)] = &[
            ("500ms", OirInterval::Milliseconds { value: 500 }),
            ("30s", OirInterval::Seconds { value: 30 }),
            ("5m", OirInterval::Minutes { value: 5 }),
            (
                "2h",
                OirInterval::Milliseconds {
                    value: 2 * 60 * 60 * 1000,
                },
            ),
            (
                "1d",
                OirInterval::Milliseconds {
                    value: 24 * 60 * 60 * 1000,
                },
            ),
            ("frame", OirInterval::Frame),
        ];
        for (input, expected) in cases {
            let tick = tick_with_interval(orbital_core_base::schema::StringOrNumber::String(
                input.to_string(),
            ));
            let resolved = resolver
                .resolve_tick(&tick)
                .unwrap_or_else(|e| panic!("expected '{input}' to resolve, got error: {e}"));
            assert_eq!(&resolved.interval, expected, "mismatch for input '{input}'");
        }
    }

    // helper: build an s-expr call `[op, ...args]` from string args.
    fn sexpr_call(op: &str, args: &[&str]) -> SExpression {
        let mut elems = vec![SExpression::String(op.to_string().into())];
        elems.extend(args.iter().map(|a| SExpression::String(a.to_string().into())));
        SExpression::Array(elems.into())
    }

    #[test]
    fn max_arity_rejects_excess_args_namespaced_op() {
        // math/cos: minArity 1, maxArity 1. Two args must error.
        let sexpr = sexpr_call("math/cos", &["@x", "@y"]);
        let err = resolve_sexpr_standalone(&sexpr)
            .expect_err("math/cos with 2 args must be rejected, not silently drop one");
        assert!(matches!(err, ResolveError::InvalidSExpr(_)), "got {err:?}");
        let msg = format!("{err}");
        assert!(
            msg.contains("math/cos") && msg.contains("at most 1"),
            "msg: {msg}"
        );
    }

    #[test]
    fn max_arity_rejects_excess_args_binary_op() {
        // vec/add: maxArity 2. Three args must error (the C-EMIT silent-drop case:
        // binary_op used to keep the first two and discard the third).
        let sexpr = sexpr_call("vec/add", &["@x", "@y", "@z"]);
        let err = resolve_sexpr_standalone(&sexpr)
            .expect_err("vec/add with 3 args must be rejected, not silently drop @z");
        assert!(matches!(err, ResolveError::InvalidSExpr(_)));
        let msg = format!("{err}");
        assert!(
            msg.contains("vec/add") && msg.contains("at most 2"),
            "msg: {msg}"
        );
    }

    /// A `let` pair's name is a binding, never a call — even when it spells an
    /// operator (`set`, `max`) — and its value still resolves as an expression.
    #[test]
    fn let_binding_names_never_resolve_as_calls() {
        for name in ["set", "max", "total"] {
            let sexpr: SExpression = from_json_value(&serde_json::json!([
                "let",
                [[name, [">", "@a", "@b"]]],
                ["+", format!("@{name}"), 1]
            ]))
            .unwrap();
            let resolved = resolve_sexpr_standalone(&sexpr)
                .unwrap_or_else(|e| panic!("`{name}` binding must resolve: {e}"));
            let OirExpr::Call { function, args } = &resolved else {
                panic!("let must stay a call, got {resolved:?}");
            };
            assert_eq!(function, "let");
            assert_eq!(args.len(), 2, "{name}");
            let OirExpr::Array { items } = &args[0] else {
                panic!("bindings must stay an array, got {:?}", args[0]);
            };
            let OirExpr::Array { items: pair } = &items[0] else {
                panic!("`{name}` pair must stay [name, value], got {:?}", items[0]);
            };
            assert!(
                matches!(&pair[0], OirExpr::String { value } if value == name),
                "{name}: {:?}",
                pair[0]
            );
            assert!(
                matches!(&pair[1], OirExpr::BinaryOp { .. }),
                "{name} value: {:?}",
                pair[1]
            );
            assert!(
                matches!(&args[1], OirExpr::BinaryOp { .. }),
                "{name} body: {:?}",
                args[1]
            );
        }
    }

    #[test]
    fn variadic_ops_accept_many_args() {
        // array/concat: maxArity null (variadic). Five args must NOT error.
        let sexpr = sexpr_call("array/concat", &["@a", "@b", "@c", "@d", "@e"]);
        assert!(
            resolve_sexpr_standalone(&sexpr).is_ok(),
            "variadic op must accept any number of args"
        );
    }

    #[test]
    fn exact_max_arity_passes() {
        // vec/add with exactly 2 args (== maxArity) must resolve cleanly.
        let sexpr = sexpr_call("vec/add", &["@x", "@y"]);
        assert!(resolve_sexpr_standalone(&sexpr).is_ok());
    }

    #[test]
    fn variadic_or_keeps_every_branch() {
        // `(or A B C)` must lower to `Or(Or(A,B), C)`. Before the fold, args[2..]
        // were dropped: std-helpdesk's three-role @read silently lost its
        // customer branch, so no customer could ever read their own ticket.
        let expr = SExpression::Array(vec![
            SExpression::String(("or".to_string()).into()),
            SExpression::Bool(false),
            SExpression::Bool(false),
            SExpression::Bool(true),
        ].into());
        let lowered = resolve_sexpr_standalone(&expr).expect("lowers");
        let round_tripped = lowered.to_sexpression().expect("has a guard form");
        let json = serde_json::to_string(&round_tripped.to_canonical_json()).expect("serializes");
        assert_eq!(
            json, r#"["or",["or",false,false],true]"#,
            "every branch of a variadic or must survive lowering"
        );
    }

    #[test]
    fn variadic_and_keeps_every_branch() {
        let expr = SExpression::Array(vec![
            SExpression::String(("and".to_string()).into()),
            SExpression::Bool(true),
            SExpression::Bool(true),
            SExpression::Bool(false),
        ].into());
        let lowered = resolve_sexpr_standalone(&expr).expect("lowers");
        let round_tripped = lowered.to_sexpression().expect("has a guard form");
        let json = serde_json::to_string(&round_tripped.to_canonical_json()).expect("serializes");
        assert_eq!(json, r#"["and",["and",true,true],false]"#);
    }

    /// `FieldDefinition.intrinsic` (schema) must survive `resolve_field` into
    /// `OirField.intrinsic` — it is the ONLY frame allow-list downstream
    /// (`OirEntity::frame_fields`), so a dropped flag would silently make an
    /// intrinsic field look like ordinary persisted data to every later phase.
    #[test]
    fn resolve_field_carries_intrinsic_true() {
        let schema = empty_schema();
        let resolver = Resolver::new(&schema);
        let field: orbital_core_base::schema::FieldDefinition =
            from_json_value(&serde_json::json!({
                "name": "currentStepIndex",
                "type": "number",
                "intrinsic": true
            }))
            .expect("valid field definition");
        let oir_field = resolver.resolve_field(&field).expect("resolves");
        assert!(oir_field.intrinsic, "intrinsic must survive resolve_field");
    }

    #[test]
    fn resolve_field_defaults_intrinsic_false_when_absent() {
        let schema = empty_schema();
        let resolver = Resolver::new(&schema);
        let field: orbital_core_base::schema::FieldDefinition =
            from_json_value(&serde_json::json!({
                "name": "title",
                "type": "string"
            }))
            .expect("valid field definition");
        let oir_field = resolver.resolve_field(&field).expect("resolves");
        assert!(!oir_field.intrinsic);
    }

    /// `TraitDefinition.dispatch` must survive `resolve_trait` into
    /// `OirTrait.dispatch` — `OirTrait::dispatch_mode` reads it directly, so a
    /// dropped flag would silently flip a client-only trait back to
    /// server-gated dispatch.
    #[test]
    fn resolve_trait_carries_dispatch_client() {
        let schema = empty_schema();
        let resolver = Resolver::new(&schema);
        let trait_def: orbital_core_base::schema::TraitDefinition =
            from_json_value(&serde_json::json!({
                "name": "DraftEditor",
                "dispatch": "client",
                "stateMachine": {
                    "states": [{"name": "idle", "isInitial": true}],
                    "transitions": []
                }
            }))
            .expect("valid trait definition");
        let oir_trait = resolver.resolve_trait(&trait_def).expect("resolves");
        assert_eq!(oir_trait.dispatch, Some(DispatchMode::Client), "dispatch must survive resolve_trait");
    }

    #[test]
    fn resolve_trait_defaults_dispatch_none_when_absent() {
        let schema = empty_schema();
        let resolver = Resolver::new(&schema);
        let trait_def: orbital_core_base::schema::TraitDefinition =
            from_json_value(&serde_json::json!({
                "name": "ServerTrait",
                "stateMachine": {
                    "states": [{"name": "idle", "isInitial": true}],
                    "transitions": []
                }
            }))
            .expect("valid trait definition");
        let oir_trait = resolver.resolve_trait(&trait_def).expect("resolves");
        assert_eq!(oir_trait.dispatch, None);
    }

    #[test]
    fn only_route_pages_become_oir_pages() {
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "app", "version": "1.0.0",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [],
                "pages": [
                    { "name": "Home", "path": "/", "label": "Home", "traits": [] },
                    { "name": "Api", "path": "", "protocol": "http", "label": "Api",
                      "address": { "host": "h", "port": 1, "path": "/" }, "traits": [] }
                ]
            }]
        }))
        .expect("schema");
        let module = resolve_to_oir(&schema).expect("resolves");
        let paths: Vec<&str> = module.pages.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(paths, vec!["/"]);
    }

    #[test]
    fn a_string_field_with_declared_values_carries_them_as_enum_values() {
        let schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "app", "version": "1.0.0",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "Transaction", "persistence": "runtime", "fields": [
                    { "name": "id", "type": "string", "required": true },
                    { "name": "type", "type": "string", "values": ["income", "expense"] },
                    { "name": "status", "type": "enum", "values": ["draft", "posted"] },
                    { "name": "account", "type": "relation", "relation": { "entity": "Account", "cardinality": "one" } },
                    { "name": "description", "type": "string" },
                    { "name": "when", "type": "union", "nullable": true, "values": ["date", "datetime"], "properties": {
                        "date": { "name": "date", "type": "date" }, "datetime": { "name": "datetime", "type": "datetime" } } }
                ] },
                "traits": [],
                "pages": []
            }, {
                "name": "A",
                "entity": { "name": "Account", "persistence": "runtime", "fields": [{ "name": "id", "type": "string" }] },
                "traits": [],
                "pages": []
            }]
        }))
        .expect("schema");
        let module = resolve_to_oir(&schema).expect("resolves");
        let entity = module.entities.iter().find(|e| e.name == "Transaction").expect("entity");
        let values = |name: &str| entity.fields.iter().find(|f| f.name == name).expect("field").enum_values.clone();
        assert_eq!(values("type"), Some(vec!["income".to_string(), "expense".to_string()]));
        assert_eq!(values("status"), Some(vec!["draft".to_string(), "posted".to_string()]));
        assert_eq!(values("description"), None);
        assert_eq!(values("account"), None);
        assert_eq!(values("when"), None, "a type union's arm names are not literal values");
        let when = entity.fields.iter().find(|f| f.name == "when").expect("field");
        assert!(matches!(when.effective_type().0, OirType::Union { .. }), "{:?}", when.field_type);
    }

    fn resolve_json(value: serde_json::Value) -> OirExpr {
        let sexpr: SExpression = from_json_value(&value).unwrap();
        resolve_sexpr_standalone(&sexpr).unwrap()
    }

    fn callback_arg(resolved: &OirExpr, op: &str, pos: usize) -> OirExpr {
        let OirExpr::Call { function, args } = resolved else {
            panic!("{op} must stay a call, got {resolved:?}");
        };
        assert_eq!(function, op);
        args[pos].clone()
    }

    fn lambda_params(expr: &OirExpr) -> Option<Vec<String>> {
        match expr {
            OirExpr::Lambda { params, .. } => Some(params.clone()),
            _ => None,
        }
    }

    /// A callback written as a raw body (no `(fn …)`) is evaluated with `@item`/`@index`
    /// (`@acc`/`@item` for reduce) bound. Resolve lowers it to that same lambda, so a
    /// backend never sees a body whose `@item` it has no binding for (std-algo-gameoflife:
    /// the compiled page threw `item is not defined`).
    #[test]
    fn raw_body_callbacks_lower_to_the_lambda_the_evaluator_binds() {
        let filter = resolve_json(serde_json::json!([
            "array/filter",
            "@entity.cells",
            ["==", ["object/get", "@item", "value"], 1]
        ]));
        assert_eq!(
            lambda_params(&callback_arg(&filter, "array/filter", 1)),
            Some(vec!["item".to_string(), "index".to_string()])
        );

        let map = resolve_json(serde_json::json!([
            "array/map",
            "@entity.cells",
            [
                "let",
                [["r", ["object/get", "@item", "row"]]],
                ["+", "@r", "@index"]
            ]
        ]));
        assert_eq!(
            lambda_params(&callback_arg(&map, "array/map", 1)),
            Some(vec!["item".to_string(), "index".to_string()])
        );

        let reduce = resolve_json(serde_json::json!([
            "array/reduce",
            "@entity.cells",
            0,
            ["+", "@acc", "@item"]
        ]));
        assert_eq!(
            lambda_params(&callback_arg(&reduce, "array/reduce", 2)),
            Some(vec!["acc".to_string(), "item".to_string()])
        );

        let count = resolve_json(serde_json::json!([
            "array/count",
            "@entity.cells",
            [">", "@index", 0]
        ]));
        assert_eq!(
            lambda_params(&callback_arg(&count, "array/count", 1)),
            Some(vec!["item".to_string(), "index".to_string()])
        );
    }

    #[test]
    fn an_explicit_lambda_keeps_its_own_params() {
        let filter = resolve_json(serde_json::json!([
            "array/filter",
            "@entity.cells",
            ["fn", "cell", ["==", "@cell.value", 1]]
        ]));
        assert_eq!(
            lambda_params(&callback_arg(&filter, "array/filter", 1)),
            Some(vec!["cell".to_string()])
        );
    }

    /// A raw value that binds no per-element name is evaluated once and applied when it
    /// yields a function (std-stats' configurable predicate slot), so it stays a value.
    #[test]
    fn a_raw_callback_value_that_binds_no_element_name_stays_a_value() {
        let filter = resolve_json(serde_json::json!([
            "array/filter",
            "@entity.rows",
            ["object/get", "@config", "pred"]
        ]));
        assert_eq!(
            lambda_params(&callback_arg(&filter, "array/filter", 1)),
            None
        );
    }

    #[test]
    fn a_raw_body_is_lowered_only_in_the_callback_slot() {
        // The array slot references @item from an enclosing lambda; it is not a callback.
        let filter = resolve_json(serde_json::json!([
            "array/filter",
            ["object/get", "@item", "children"],
            ["fn", "c", true]
        ]));
        assert_eq!(
            lambda_params(&callback_arg(&filter, "array/filter", 0)),
            None
        );
        // findIndex takes only a real lambda; its raw body is not given one.
        let find_index = resolve_json(serde_json::json!([
            "array/findIndex",
            "@entity.cells",
            [">", "@item", 1]
        ]));
        assert_eq!(
            lambda_params(&callback_arg(&find_index, "array/findIndex", 1)),
            None
        );
    }

    #[test]
    fn nested_raw_bodies_each_bind_their_own_item() {
        let map = resolve_json(serde_json::json!([
            "array/map",
            "@entity.rows",
            [
                "array/len",
                ["array/filter", "@entity.rows", ["==", "@item", 1]]
            ]
        ]));
        assert_eq!(
            lambda_params(&callback_arg(&map, "array/map", 1)),
            Some(vec!["item".to_string(), "index".to_string()])
        );
        let OirExpr::Lambda { body, .. } = callback_arg(&map, "array/map", 1) else {
            unreachable!()
        };
        let OirExpr::Call { args: len_args, .. } = orbital_core_base::value::Shared::into_inner(body) else {
            panic!("array/len call expected")
        };
        assert_eq!(
            lambda_params(&callback_arg(&len_args[0], "array/filter", 1)),
            Some(vec!["item".to_string(), "index".to_string()])
        );
    }
}
