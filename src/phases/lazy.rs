//! `uses lazy`: a behavior imported lazily is compiled with the rest of its program and written to its own `.orb`,
//! loaded when one of its pages is opened. Each `orbital X = Alias.orbitals.Y` reference through a lazy alias joins the
//! program for its resolve, so it may name the importer's entities, traits and store (G-CROSS-732); the resolved orbital
//! is then moved out into a program of its own, and the importer keeps only `lazyPages`.

use super::inline::InlineError;
use super::{resolve_schema_with_inline, CompileResult, CompilerOptions};
use orbital_core_base::schema::{embedded_trait_refs, EntityRef, LazyPage, LazyTrait, NonEmptyText, Orbital, OrbitalSchema, PageRef, TraitReference};
use orbital_core_base::logging::ns;
use orbital_core_eval::link::RefusalLog;
use std::path::Path;

/// One `uses lazy` orbital of a program, recorded before the program resolves.
#[derive(Debug, Clone)]
pub struct LazyPlan {
    /// The importer's orbital name for it, also the name of the program it is moved into.
    pub orbital: String,
    /// Where that program's `.orb` lives, relative to the importer's `.orb`.
    pub orb_ref: String,
    /// The eager orbital that preceded it in the importer.
    pub after: Option<String>,
}

/// A resolved lazily-loaded behavior, ready to write at `orb_ref` (relative to its importer's `.orb`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ResolvedLazy {
    pub orbital: String,
    pub orb_ref: String,
    pub schema: OrbitalSchema,
    pub lazy: Vec<ResolvedLazy>,
    /// The key this behavior is stored under in the options' `LazyResolveCache`, when there is one; never written.
    #[serde(skip)]
    pub cache_key: Option<String>,
}

/// One lazily-used behavior as a cache stores it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CachedLazy {
    pub resolved: ResolvedLazy,
    pub reads: orbital_core_base::read_set::ReadSet,
}

/// Where resolved lazy behaviors are kept out of memory, each under a key naming its content. Storage only.
pub trait LazyResolveCache: Send + Sync {
    fn get(&self, key: &str) -> Option<CachedLazy>;
    /// Store `entry` under `key`; `slot` names the lazy behavior (its importer and file), whose older entries it replaces.
    fn put(&self, slot: &str, key: &str, entry: CachedLazyRef<'_>);
}

/// A [`CachedLazy`] borrowed, serialized as the same bytes.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct CachedLazyRef<'a> {
    pub resolved: &'a ResolvedLazy,
    pub reads: &'a orbital_core_base::read_set::ReadSet,
}

impl CachedLazyRef<'_> {
    pub fn to_owned_entry(self) -> CachedLazy {
        CachedLazy { resolved: self.resolved.clone(), reads: self.reads.clone() }
    }
}

impl CachedLazy {
    pub fn as_ref(&self) -> CachedLazyRef<'_> {
        CachedLazyRef { resolved: &self.resolved, reads: &self.reads }
    }
}

/// The resolve options' lazy cache; none by default.
#[derive(Clone, Default)]
pub struct LazyCache(pub Option<std::sync::Arc<dyn LazyResolveCache>>);

impl std::fmt::Debug for LazyCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() { "LazyCache(set)" } else { "LazyCache(none)" })
    }
}

fn hex(bytes: &[u8], take: usize) -> String {
    orbital_core_base::codec::sha256(bytes).iter().take(take).map(|b| format!("{b:02x}")).collect()
}

/// The lazy behavior an entry is for, whatever its content: its importer and its file.
fn lazy_cache_slot(orb_ref: &str, source_path: Option<&Path>) -> String {
    hex(format!("{}\n{orb_ref}", source_path.map(|p| p.display().to_string()).unwrap_or_default()).as_bytes(), 12)
}

pub fn lazy_orb_ref(orbital: &str) -> String {
    format!("lazy/{orbital}.orb")
}

fn reference_alias(orbital: &Orbital) -> Option<&str> {
    let reference = orbital.reference.as_ref()?;
    reference.reference.split('.').next()
}

pub(crate) fn is_lazy_reference(orbital: &Orbital) -> bool {
    let Some(alias) = reference_alias(orbital) else {
        return false;
    };
    orbital
        .uses
        .iter()
        .flatten()
        .any(|u| u.alias == alias && u.lazy == Some(true))
}

/// Joins every lazy reference of `schema` into the program for its resolve: its own import loses the lazy mark, so it
/// inlines like an eager one, while every other orbital keeps the mark and may not reach through the alias. Returns
/// what [`split_resolved_lazy`] moves out once the program is resolved.
pub fn join_lazy(schema: &mut OrbitalSchema) -> Vec<LazyPlan> {
    let mut plan = Vec::new();
    let mut last_eager: Option<String> = None;
    for orbital in &mut schema.orbitals {
        if !is_lazy_reference(orbital) {
            last_eager = Some(orbital.name.clone());
            continue;
        }
        let own_alias = reference_alias(orbital).unwrap_or_default().to_string();
        for u in orbital.uses.iter_mut().flatten().filter(|u| u.alias == own_alias) {
            u.lazy = None;
        }
        plan.push(LazyPlan { orbital: orbital.name.clone(), orb_ref: lazy_orb_ref(&orbital.name), after: last_eager.clone() });
    }
    plan
}

/// Adds a [`LazyPlan`] for every page-bearing orbital after the first page (the program's entry stays eager).
fn route_page_paths(orbital: &Orbital) -> Vec<&str> {
    orbital
        .pages
        .iter()
        .flatten()
        .filter_map(|page| match page {
            PageRef::Inline(def) if def.is_route() => Some(def.path.as_str()),
            _ => None,
        })
        .collect()
}

/// Adds a [`LazyPlan`] for every route page-bearing orbital except the one that owns the program's default page (its
/// `[initial]` route page, else its first route page, the rule `page_circuit` and `initial_of` use). An orbital whose
/// route path ties an eager page's path stays eager: splitting the tie would let the lazy program's own schema name
/// decide the route.
fn plan_page_parts(schema: &OrbitalSchema, plan: &mut Vec<LazyPlan>) {
    let entry = schema
        .orbitals
        .iter()
        .find(|orbital| orbital.pages.iter().flatten().any(|page| matches!(page, PageRef::Inline(def) if def.is_route() && def.is_initial == Some(true))))
        .map(|orbital| orbital.name.clone())
        .or_else(|| schema.orbitals.iter().find(|orbital| !route_page_paths(orbital).is_empty()).map(|orbital| orbital.name.clone()));
    let Some(entry) = entry else { return; };
    let kept: Vec<String> = schema
        .orbitals
        .iter()
        .find(|orbital| orbital.name == entry)
        .map(|orbital| route_page_paths(orbital).into_iter().map(str::to_string).collect())
        .unwrap_or_default();
    let mut after: Option<String> = None;
    for orbital in &schema.orbitals {
        let paths = route_page_paths(orbital);
        if paths.is_empty() {
            after = Some(orbital.name.clone());
            continue;
        }
        if orbital.name == entry {
            after = Some(orbital.name.clone());
            continue;
        }
        if plan.iter().any(|p| p.orbital == orbital.name) {
            continue;
        }
        if paths.iter().any(|path| kept.iter().any(|kept| kept == path)) {
            after = Some(orbital.name.clone());
            continue;
        }
        plan.push(LazyPlan { orbital: orbital.name.clone(), orb_ref: lazy_orb_ref(&orbital.name), after: after.clone() });
    }
}

/// Every ledger row of the orbital `orbital_id` and of everything under it, taken from `ledger`.
fn take_ledger_tree(
    ledger: &mut Option<orbital_core_base::identity::IdentityLedger>,
    orbital_id: Option<&str>,
) -> Option<orbital_core_base::identity::IdentityLedger> {
    let (ledger, orbital_id) = (ledger.as_mut()?, orbital_id?);
    let mut owned: std::collections::BTreeSet<String> = std::collections::BTreeSet::from([orbital_id.to_string()]);
    loop {
        let before = owned.len();
        for entry in ledger.entries.values() {
            if entry.parent.as_deref().is_some_and(|p| owned.contains(p)) {
                owned.insert(entry.id.clone());
            }
        }
        if owned.len() == before {
            break;
        }
    }
    Some(orbital_core_base::identity::IdentityLedger {
        schema_version: ledger.schema_version,
        entries: owned.into_iter().filter_map(|id| ledger.entries.remove_entry(&id)).collect(),
    })
}

/// The program a resolved lazy `orbital` is written as: the importer's app-level declarations around it, so it joins
/// the running program on the same footing. Per-program facts the importer's registration already installed
/// (operator sites, protocols, dispatch facts, server listens) stay with the importer.
fn lazy_program(importer: &OrbitalSchema, orbital: Orbital, ledger: Option<orbital_core_base::identity::IdentityLedger>) -> OrbitalSchema {
    OrbitalSchema {
        type_contract_version: importer.type_contract_version,
        resolved: importer.resolved.clone(),
        types: importer.types.clone(),
        store: importer.store.clone(),
        theme_definitions: importer.theme_definitions.clone(),
        themes: importer.themes.clone(),
        site: importer.site.clone(),
        public_dir: None,
        name: orbital.name.clone(),
        version: importer.version.clone(),
        description: None,
        theme: importer.theme.clone(),
        config: importer.config.clone(),
        orbitals: vec![orbital],
        locales: importer.locales.clone(),
        format_locale: importer.format_locale.clone(),
        currency: importer.currency.clone(),
        sign_up: importer.sign_up,
        messages: None,
        lazy_pages: None,
        metadata: None,
        schema_version: importer.schema_version,
        ledger,
        dispatch_kernel: None,
        trace: None,
        egress: importer.egress.clone(),
        inbound: importer.inbound.clone(),
        hosts: None,
        os_grants: importer.os_grants.clone(),
        deployment: None,
    }
}

/// Whether the resolved `schema` can give up the orbitals `plan` names: each is still there with a page, and no page
/// of an orbital that stays mounts one of their traits, since nothing would load it, and no orbital uses an entity
/// only another lazy orbital declares, since its definition and policies load only with that orbital.
pub fn check_lazy_split(schema: &OrbitalSchema, plan: &[LazyPlan]) -> Result<(), InlineError> {
    check_lazy_plan(schema, plan, &std::collections::HashSet::new())
}

fn declared_entities(o: &Orbital) -> Vec<String> {
    o.entity_refs()
        .filter_map(|e| e.as_inline().map(|d| d.name.clone()))
        .collect()
}

/// The entities `orbital` names without declaring them: its traits' linked entities and `entity_ref_ids` keys, and the
/// relation targets of its own entities.
fn referenced_entities(orbital: &Orbital) -> Vec<String> {
    let own = declared_entities(orbital);
    let traits = orbital.traits.iter().flat_map(|t| match t {
        TraitReference::Inline(def) => def.linked_entity.iter().cloned().chain(def.entity_ref_ids.iter().flat_map(|m| m.keys().cloned())).collect::<Vec<_>>(),
        TraitReference::Reference { binding, .. } => binding.linked_entity.iter().cloned().collect(),
        TraitReference::Bound { .. } => orbital_core_eval::link::linked(t)
            .iter()
            .flat_map(|def| def.linked_entity.iter().cloned().chain(def.entity_ref_ids.iter().flat_map(|m| m.keys().cloned())).collect::<Vec<_>>())
            .collect(),
    });
    let relations = orbital.entity_refs()
        .filter_map(|e| e.as_inline())
        .flat_map(|d| d.fields.iter().filter_map(|f| f.relation.as_ref().map(|r| r.entity.clone())).collect::<Vec<_>>());
    traits.chain(relations).filter(|e| !own.contains(e)).collect()
}

/// Entities declared only by a lazy orbital, each with that orbital's name.
fn lazy_only_entities<'a>(schema: &'a OrbitalSchema, plan: &[LazyPlan]) -> std::collections::HashMap<String, &'a str> {
    let is_lazy = |o: &Orbital| plan.iter().any(|p| p.orbital == o.name);
    let eager: std::collections::HashSet<String> = schema.orbitals.iter().filter(|o| !is_lazy(o)).flat_map(declared_entities).collect();
    let mut lazy_entities = std::collections::HashMap::new();
    for orbital in schema.orbitals.iter().filter(|o| is_lazy(o)) {
        for name in declared_entities(orbital).into_iter().filter(|n| !eager.contains(n)) {
            lazy_entities.entry(name).or_insert(orbital.name.as_str());
        }
    }
    lazy_entities
}

/// The plan orbitals whose entity another orbital references, and so stays in the importer as a stub: an importer
/// orbital and a lazy part orbital with the same name are stub + part, and the part's entity is `Reference("<name>.entity")`.
fn stub_lazy_entities(schema: &OrbitalSchema, plan: &[LazyPlan]) -> std::collections::HashSet<String> {
    lazy_only_entities(schema, plan).into_values().map(str::to_string).collect()
}

fn check_lazy_plan(schema: &OrbitalSchema, plan: &[LazyPlan], stubbed: &std::collections::HashSet<String>) -> Result<(), InlineError> {
    let mut moved: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for entry in plan {
        let orbital = schema.orbitals.iter().find(|o| o.name == entry.orbital);
        if !orbital.is_some_and(|o| o.pages.iter().flatten().any(|p| matches!(p, PageRef::Inline(_)))) {
            return Err(InlineError::LazyNoPages { orbital: entry.orbital.clone() });
        }
        for name in orbital.into_iter().flat_map(|o| o.traits.iter().filter_map(|t| t.trait_name())) {
            moved.insert(name, entry.orbital.as_str());
        }
    }
    let is_lazy = |o: &Orbital| plan.iter().any(|p| p.orbital == o.name);
    let mut lazy_entities = lazy_only_entities(schema, plan);
    lazy_entities.retain(|_, owner| !stubbed.contains(*owner));
    for orbital in &schema.orbitals {
        for entity in referenced_entities(orbital) {
            if let Some(lazy_orbital) = lazy_entities.get(&entity) {
                return Err(InlineError::LazyEagerRef {
                    alias: (*lazy_orbital).to_string(),
                    path: format!("orbitals[name={}].entity[{entity}]", orbital.name),
                });
            }
        }
    }
    for orbital in schema.orbitals.iter().filter(|o| !is_lazy(o)) {
        for page in orbital.pages.iter().flatten() {
            let PageRef::Inline(def) = page else { continue };
            for name in def.listed_traits() {
                if let Some(lazy_orbital) = moved.get(name) {
                    return Err(InlineError::LazyEagerRef {
                        alias: (*lazy_orbital).to_string(),
                        path: format!("orbitals[name={}].pages[path={}].traits[{name}]", orbital.name, def.path),
                    });
                }
            }
        }
    }
    Ok(())
}

/// Moves back into `importer` the rows of the entities in `entities` (and what hangs under them) from `part`, with a
/// copy of the orbital row they hang from, so the stub keeps the entity's identity.
fn keep_entity_rows(
    importer: &mut Option<orbital_core_base::identity::IdentityLedger>,
    part: &mut Option<orbital_core_base::identity::IdentityLedger>,
    orbital_id: Option<&str>,
    entity_ids: &[&str],
) {
    let (Some(importer), Some(part)) = (importer.as_mut(), part.as_mut()) else { return };
    let mut owned: std::collections::BTreeSet<String> = entity_ids.iter().map(|id| id.to_string()).collect();
    loop {
        let before = owned.len();
        for entry in part.entries.values() {
            if entry.parent.as_deref().is_some_and(|p| owned.contains(p)) {
                owned.insert(entry.id.clone());
            }
        }
        if owned.len() == before {
            break;
        }
    }
    if let Some(row) = orbital_id.and_then(|id| part.entries.get(id)).cloned() {
        importer.entries.insert(row.id.clone(), row);
    }
    for id in owned {
        if let Some((id, row)) = part.entries.remove_entry(&id) {
            importer.entries.insert(id, row);
        }
    }
}

/// Moves each orbital `plan` names out of the resolved `schema` into a program of its own and records its pages on
/// `schema`, once [`check_lazy_split`] allows it. Under `split_pages` an orbital whose entity an eager orbital
/// references leaves a stub (entity, no traits, no pages) in `schema`; see [`stub_lazy_entities`].
pub fn split_resolved_lazy(schema: &mut OrbitalSchema, plan: &[LazyPlan], split_pages: bool) -> Result<Vec<ResolvedLazy>, InlineError> {
    let stubbed = if split_pages { stub_lazy_entities(schema, plan) } else { Default::default() };
    check_lazy_plan(schema, plan, &stubbed)?;
    let mut children = Vec::with_capacity(plan.len());
    let mut moved_keys: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for entry in plan {
        let index = schema.orbitals.iter().position(|o| o.name == entry.orbital).ok_or_else(|| InlineError::LazyNoPages { orbital: entry.orbital.clone() })?;
        let mut orbital = schema.orbitals.remove(index);
        let mut ledger = take_ledger_tree(&mut schema.ledger, orbital.id.as_deref());
        if stubbed.contains(&entry.orbital) {
            let entity = std::mem::replace(&mut orbital.entity, EntityRef::Reference(format!("{}.entity", orbital.name)));
            let auxiliary = orbital.auxiliary_entities.take();
            let (traits, pages) = (std::mem::take(&mut orbital.traits), orbital.pages.take());
            let mut stub = Orbital { traits: Vec::new(), pages: None, auxiliary_entities: None, ..orbital.clone() };
            orbital.traits = traits;
            orbital.pages = pages;
            let ids: Vec<String> = std::iter::once(&entity)
                .chain(auxiliary.iter().flatten())
                .filter_map(|e| e.as_inline().and_then(|d| d.id.clone()))
                .collect();
            let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
            keep_entity_rows(&mut schema.ledger, &mut ledger, orbital.id.as_deref(), &ids);
            stub.entity = entity;
            stub.auxiliary_entities = auxiliary;
            schema.orbitals.insert(index, stub);
        }
        let mut child = lazy_program(schema, orbital, ledger);
        let used = orbital_core_base::messages::used_message_keys(&child)?;
        child.messages = kept_catalogs(schema.messages.as_ref(), |key| used.contains(key));
        record_lazy_pages(schema, entry, &child)?;
        moved_keys.extend(used);
        children.push(ResolvedLazy { orbital: entry.orbital.clone(), orb_ref: entry.orb_ref.clone(), schema: child, lazy: Vec::new(), cache_key: None });
    }
    if !moved_keys.is_empty() {
        let own = orbital_core_base::messages::used_message_keys(schema)?;
        keep_catalog_keys(schema, |key| own.contains(key) || !moved_keys.contains(key));
    }
    Ok(children)
}

type Catalogs = std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>;

/// Keeps in every locale's catalog of `schema` only the keys `keep` accepts.
fn keep_catalog_keys(schema: &mut OrbitalSchema, keep: impl Fn(&str) -> bool) {
    for catalog in schema.messages.iter_mut().flat_map(|m| m.values_mut()) {
        catalog.retain(|key, _| keep(key));
    }
}

/// `catalogs` cut to the keys `keep` accepts, copying only those; the same cut as [`keep_catalog_keys`].
fn kept_catalogs(catalogs: Option<&Catalogs>, keep: impl Fn(&str) -> bool) -> Option<Catalogs> {
    catalogs.map(|locales| {
        locales
            .iter()
            .map(|(locale, catalog)| (locale.clone(), catalog.iter().filter(|(key, _)| keep(key)).map(|(k, v)| (k.clone(), v.clone())).collect()))
            .collect()
    })
}

/// Stores each of `lazy` in the options' lazy cache under a key naming its content, so a reader may hold the key
/// instead of the program.
fn store_lazy(lazy: &mut [ResolvedLazy], options: &CompilerOptions, source_path: Option<&Path>) {
    let Some(cache) = options.lazy_cache.0.as_ref() else { return };
    // Each part is digested and written on its own, so the parts are stored on worker threads.
    let store = |part: &mut [ResolvedLazy]| {
        for child in part {
            let Ok(digest) = orbital_core_base::program_ref::ProgramDigest::of(&child.schema) else { continue };
            let key = digest.to_hex();
            let reads = Default::default();
            cache.put(&lazy_cache_slot(&child.orb_ref, source_path), &key, CachedLazyRef { resolved: child, reads: &reads });
            child.cache_key = Some(key);
        }
    };
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    if workers < 2 || lazy.len() < 2 {
        return store(lazy);
    }
    let size = lazy.len().div_ceil(workers);
    std::thread::scope(|scope| {
        for part in lazy.chunks_mut(size) {
            scope.spawn(|| store(part));
        }
    });
}

/// Records the pages of a resolved lazy behavior on its importer, with what the kernel judges them by before it loads.
fn record_lazy_pages(importer: &mut OrbitalSchema, plan: &LazyPlan, resolved: &OrbitalSchema) -> Result<(), InlineError> {
    let text = |value: &str, what: &str| {
        NonEmptyText::new(value.to_string()).map_err(|e| InlineError::InvalidReference(format!("lazy {what}: {e}")))
    };
    let links = crate::phases::validation::page::reachability_targets(resolved)
        .iter()
        .map(|link| text(link, "link"))
        .collect::<Result<Vec<_>, _>>()?;
    let mut traits: Vec<LazyTrait> = Vec::new();
    for def in resolved.orbitals.iter().flat_map(|o| o.traits.iter()).filter_map(|t| match t {
        TraitReference::Inline(_) | TraitReference::Bound { .. } => orbital_core_eval::link::linked(t),
        TraitReference::Reference { .. } => None,
    }) {
        traits.push(LazyTrait {
            name: text(&def.name, "trait name")?,
            dispatch_mode: def.dispatch_mode(None, &orbital_core_base::runs_on::Residence::none()),
            listens: def.listens.iter().flat_map(|l| l.iter()).cloned().collect(),
            background_ticks: def.ticks_in_background_at_rest(),
            embeds: embedded_trait_refs(&def)?.iter().map(|child| text(child, "embed")).collect::<Result<Vec<_>, _>>()?,
        });
    }
    let orbital = text(&plan.orbital, "orbital")?;
    let orb_ref = text(&plan.orb_ref, "orb_ref")?;
    let after = plan.after.as_deref().map(|after| text(after, "after")).transpose()?;
    let browser_stores = resolved
        .orbitals
        .iter()
        .flat_map(|o| o.entity_refs())
        .filter_map(|entity| match entity {
            EntityRef::Inline(def) if def.browser => Some((def.name.clone(), def.collection.clone().unwrap_or_else(|| def.name.clone()))),
            _ => None,
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut pages: Vec<LazyPage> = Vec::new();
    for def in resolved.orbitals.iter().flat_map(|o| o.pages.iter().flatten()).filter_map(|p| match p {
        PageRef::Inline(def) => Some(def),
        _ => None,
    }) {
        let places = def.listed_traits().map(|place| text(place, "place")).collect::<Result<Vec<_>, _>>()?;
        pages.push(LazyPage {
            name: text(&def.name, "page name")?,
            access: def.access,
            path: def.path.clone(),
            orbital: orbital.clone(),
            orb_ref: orb_ref.clone(),
            links: links.clone(),
            protocol: def.protocol.clone(),
            after: after.clone(),
            places,
            traits: traits.clone(),
            browser_stores: browser_stores.clone(),
        });
    }
    if pages.is_empty() {
        return Err(InlineError::LazyNoPages { orbital: plan.orbital.clone() });
    }
    importer.lazy_pages.get_or_insert_with(Vec::new).extend(pages);
    Ok(())
}

/// One inline session for a whole program: every behavior it imports is loaded once.
fn program_inline(options: &CompilerOptions) -> super::inline::InlineConfig {
    let mut inline = options.inline.clone();
    inline.session.get_or_insert_with(Default::default);
    inline
}

/// [`resolve_schema_with_path`](super::resolve_schema_with_path) for a schema that may `uses lazy`: the program resolved
/// as one, then every lazily-used orbital moved out into its own resolved program.
pub fn resolve_program_with_path(
    mut schema: OrbitalSchema,
    options: &CompilerOptions,
    source_path: Option<&Path>,
) -> CompileResult<(OrbitalSchema, Vec<ResolvedLazy>, RefusalLog)> {
    if let Some(path) = source_path {
        crate::loader::anchor_relative_uses(&mut schema, path);
    }
    if super::already_resolved(&schema, source_path)? {
        return Ok((schema, Vec::new(), RefusalLog::default()));
    }
    let mut plan = join_lazy(&mut schema);
    let inline = program_inline(options);
    let mut schema = resolve_schema_with_inline(schema, options, &inline, source_path)?;
    let refusals = inline.session.as_ref().map(|session| session.take_refusals()).unwrap_or_default();
    tracing::info_span!(target: ns::COMPILER, "session drop").in_scope(|| drop(inline));
    tracing::info_span!(target: ns::COMPILER, "fold").in_scope(|| super::reflect::fold_program(&mut schema, &mut [], source_path, &options.inline.loader_config.reads))?;
    if options.split_pages {
        plan_page_parts(&schema, &mut plan);
    }
    let lazy = tracing::info_span!(target: ns::COMPILER, "lazy split").in_scope(|| -> CompileResult<Vec<ResolvedLazy>> {
        let mut lazy = split_resolved_lazy(&mut schema, &plan, options.split_pages)?;
        store_lazy(&mut lazy, options, source_path);
        Ok(lazy)
    })?;
    Ok((schema, lazy, refusals))
}

/// The compiled path loads a lazily-used behavior through its route: every
/// page is already its own dynamically imported chunk, so the program is
/// compiled whole and each lazy behavior's code is fetched when its page opens.
pub fn compile_lazy_as_routes(schema: &mut OrbitalSchema) {
    for orbital in &mut schema.orbitals {
        for u in orbital.uses.iter_mut().flatten() {
            u.lazy = None;
        }
    }
}

/// Writes each lazily-used behavior at its `orb_ref`, relative to `dir` (the
/// folder of the `.orb` that imports it); nested lazy imports land relative
/// to their own importer.
pub fn write_lazy(
    dir: &Path,
    lazy: &[ResolvedLazy],
    serialize: &dyn Fn(&OrbitalSchema) -> std::io::Result<String>,
) -> std::io::Result<()> {
    for item in lazy {
        let out = dir.join(&item.orb_ref);
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&out, serialize(&item.schema)?)?;
        write_lazy(
            out.parent().unwrap_or(dir),
            &item.lazy,
            serialize,
        )?;
    }
    Ok(())
}

/// The resolved program as a key-sorted JSON tree with the awaiting-server skeleton predictions attached (resolve output
/// only, never persisted): `HashMap` iteration varies run to run, so the keys are sorted before the tree is printed.
pub fn resolved_tree(resolved: &OrbitalSchema) -> Result<serde_json::Value, String> {
    let mut tree = serde_json::to_value(resolved).map_err(|e| format!("Failed to serialize resolved schema: {e}"))?;
    super::await_render::attach_await_renders(resolved, &mut tree).map_err(|e| e.to_string())?;
    Ok(orbital_core_eval::util::into_canonical_json(tree))
}

/// The text `orb resolve` prints and writes: [`resolved_value`] with each repeated list or record written once
/// (`$def`, G-CROSS-637), read back by `parse_schema`; a program with no repeat is [`resolved_tree`]'s text.
pub fn resolved_json(resolved: &OrbitalSchema) -> Result<String, String> {
    Ok(orbital_core_base::json_value::program_json_string_with_defs(&resolved_value(resolved)?))
}

/// The resolved program as a key-sorted core value, built straight from the schema with no JSON tree between.
pub fn resolved_value(resolved: &OrbitalSchema) -> Result<orbital_core_base::value::Value, String> {
    let mut value = orbital_core_base::value_serialize::to_canonical_value(resolved).map_err(|e| format!("Failed to serialize resolved schema: {e}"))?;
    super::await_render::attach_await_renders(resolved, &mut value).map_err(|e| e.to_string())?;
    Ok(value)
}

/// A compiled program as the bundle downstream tools parse (`resolved.orb` beside a compile's output): its keys sorted and
/// each repeated list or record written once (`$def`, read by `parse_schema`).
pub fn program_json(program: &OrbitalSchema) -> Result<String, String> {
    orbital_core_base::json_value::program_document(program).map_err(|e| format!("Failed to serialize program: {e}"))
}

/// [`write_lazy`] with each child printed by [`resolved_json`].
pub fn write_resolved_lazy(dir: &Path, lazy: &[ResolvedLazy]) -> std::io::Result<()> {
    write_lazy(dir, lazy, &|schema| resolved_json(schema).map_err(std::io::Error::other))
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    #[test]
    fn kept_catalogs_cuts_the_same_keys_as_keep_catalog_keys() {
        let catalogs: Catalogs = [("en".to_string(), [("a".to_string(), "A".to_string()), ("b".to_string(), "B".to_string())].into()), ("ar".to_string(), Default::default())].into();
        let mut trimmed: OrbitalSchema = orbital_core_base::json_value::from_json_value(&serde_json::json!({ "name": "p", "orbitals": [] })).unwrap();
        trimmed.messages = Some(catalogs.clone());
        keep_catalog_keys(&mut trimmed, |k| k == "a");
        assert_eq!(kept_catalogs(Some(&catalogs), |k| k == "a"), trimmed.messages);
        assert_eq!(kept_catalogs(None, |_| true), None);
    }
}
