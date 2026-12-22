//! What each trait of an import says about entities, extracted once per (import, trait).

use super::context::InlineContext;
use crate::phases::validation::render_ui::node_fields::render_node_contract;
use crate::phases::validation::effect::{parse_fetch_include_literals, resolve_fetch_include_field};
use orbital_core_base::persist_batch::persist_entity_index;
use orbital_core_base::schema::{EntityDefinition, Orbital, SExpression, TraitDefinition, TraitReference, TraitUse};
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

/// Which uses of an entity's fields a query collects.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldUse {
    /// Fetch includes, persist data keys and render-ui pattern contracts.
    References,
    /// Persist data keys only; a persist that names the entity with data no literal spells writes the whole row.
    Writes,
}

/// A trait's name and the traits it embeds or feeds through config events.
pub(crate) struct TraitLinks {
    pub(crate) name: String,
    /// `@trait.<Name>` embeds, first-met order, deduped.
    pub(crate) siblings: Vec<String>,
    /// Event strings its config declares with no source address, sorted.
    pub(crate) config_events: Vec<String>,
}

impl TraitLinks {
    pub(crate) fn of(td: &TraitDefinition) -> Self {
        Self::with_siblings(td, trait_use(td).trait_refs)
    }

    /// [`TraitLinks::of`] for a trait allocation: the siblings come from the shared `TraitUse`.
    pub(crate) fn of_shared(td: &Arc<TraitDefinition>) -> Self {
        Self::with_siblings(td, TraitUse::shared(td).trait_refs.clone())
    }

    pub(crate) fn with_siblings(td: &TraitDefinition, siblings: Vec<String>) -> Self {
        let mut events = BTreeSet::new();
        if let Some(mut config) = td.config.clone() {
            orbital_core_base::schema::instantiate::map_fields_event_values(&mut config, &mut |value| {
                let (event, source) = orbital_core_base::schema::split_event_address(value);
                if source.is_none() && !event.is_empty() {
                    events.insert(event);
                }
                None
            });
        }
        Self { name: td.name.clone(), siblings, config_events: events.into_iter().collect() }
    }
}

/// A `fetch`, `persist` or render-ui node of a trait body naming an entity.
enum Site {
    Fetch { entity: String, include: Vec<String> },
    Persist { entity: String, keys: Vec<String>, whole_row: bool },
    Render { bound: String, required: HashSet<String> },
}

pub(crate) struct TraitFacts {
    pub(crate) links: TraitLinks,
    /// The raw binding, before any rebind.
    pub(crate) linked_entity: Option<String>,
    pub(crate) contract_requires: Vec<String>,
    pub(crate) entity_slots: HashSet<String>,
    referenced: HashSet<String>,
    sets: HashSet<String>,
    sites: Vec<Site>,
    children: OnceCell<Vec<String>>,
}

/// `TraitUse::of`, counted under test so a resolve can prove it walks each trait body once.
pub(crate) fn trait_use(td: &TraitDefinition) -> TraitUse {
    #[cfg(test)]
    USE_BUILDS.with(|n| n.set(n.get() + 1));
    TraitUse::of(td)
}

#[cfg(test)]
thread_local! {
    static USE_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn use_builds() -> usize {
    USE_BUILDS.with(|n| n.get())
}

#[cfg(test)]
pub(crate) fn reset_use_builds() {
    USE_BUILDS.with(|n| n.set(0));
}

#[cfg(test)]
thread_local! {
    static BUILDS: RefCell<HashMap<String, usize>> = RefCell::new(HashMap::new());
}

#[cfg(test)]
pub(crate) fn builds_of(trait_name: &str) -> usize {
    BUILDS.with(|b| b.borrow().get(trait_name).copied().unwrap_or(0))
}

#[cfg(test)]
pub(crate) fn reset_builds() {
    BUILDS.with(|b| b.borrow_mut().clear());
}

impl TraitFacts {
    pub(crate) fn build(td: &TraitDefinition) -> Self {
        Self::from_use(td, trait_use(td))
    }

    /// [`TraitFacts::build`] for a trait allocation: its `TraitUse` is the shared one.
    pub(crate) fn build_shared(td: &Arc<TraitDefinition>) -> Self {
        #[cfg(test)]
        USE_BUILDS.with(|n| n.set(n.get() + 1));
        Self::from_use(td, TraitUse::shared(td).as_ref().clone())
    }

    fn from_use(td: &TraitDefinition, view: TraitUse) -> Self {
        #[cfg(test)]
        BUILDS.with(|b| *b.borrow_mut().entry(td.name.clone()).or_default() += 1);
        let TraitUse { entity_reads, entity_sets, trait_refs, entity_slots, .. } = view;
        let mut referenced: HashSet<String> = entity_reads.into_keys().collect();
        referenced.extend(entity_sets.iter().cloned());
        let mut sites = Vec::new();
        let linked_entity = td.linked_entity.as_deref();
        for transition in &td.state_machine.transitions {
            for expr in transition.guard.iter().chain(transition.effects.iter().flatten()) {
                collect_sites(expr, linked_entity, &mut sites);
            }
        }
        for tick in td.ticks.iter().flatten() {
            for expr in tick.guard.iter().chain(&tick.effects) {
                collect_sites(expr, linked_entity, &mut sites);
            }
        }
        for field in td.config.iter().flat_map(|config| config.values()) {
            if let Some(default) = &field.default {
                collect_sites(default, linked_entity, &mut sites);
            }
        }
        Self {
            links: TraitLinks::with_siblings(td, trait_refs),
            linked_entity: td.linked_entity.clone(),
            contract_requires: td.entity_contract.iter().flat_map(|c| c.requires.iter().cloned()).collect(),
            entity_slots,
            referenced,
            sets: entity_sets,
            sites,
            children: OnceCell::new(),
        }
    }

    /// The traits this one embeds or feeds through config events, as the alias resolves them.
    pub(crate) fn children(&self, alias: &str, ctx: &InlineContext) -> &[String] {
        self.children.get_or_init(|| {
            super::sibling_trait_refs_of(&self.links, alias, &self.links.name, ctx, &HashSet::new())
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        })
    }

    fn collect_uses(&self, entity_def: &EntityDefinition, mode: FieldUse, out: &mut HashSet<String>, matched: &mut bool) {
        let whole_row = |out: &mut HashSet<String>| out.extend(entity_def.fields.iter().filter_map(|f| f.name.clone()));
        for site in &self.sites {
            match site {
                Site::Render { bound, required } if mode == FieldUse::References && *bound == entity_def.name => {
                    *matched = true;
                    out.extend(required.iter().cloned());
                }
                Site::Fetch { entity, include } if mode == FieldUse::References && *entity == entity_def.name => {
                    *matched = true;
                    out.extend(include.iter().filter_map(|literal| resolve_fetch_include_field(entity_def, literal)));
                }
                Site::Persist { entity, keys, whole_row: writes_whole } if *entity == entity_def.name => {
                    *matched = true;
                    out.extend(keys.iter().cloned());
                    if *writes_whole && mode == FieldUse::Writes {
                        whole_row(out);
                    }
                }
                _ => {}
            }
        }
    }

    /// `@entity.<field>` reads and writes, unioned with the fetch/persist/render-ui references against `entity_def`.
    pub(crate) fn references_entity_fields(&self, entity_def: &EntityDefinition) -> HashSet<String> {
        let mut fields = self.referenced.clone();
        self.collect_uses(entity_def, FieldUse::References, &mut fields, &mut false);
        fields
    }

    /// The fields of `entity_def` this trait writes: its `set @entity.<field>` targets when `entity_def` is its own
    /// binding, and the data keys of every `persist` naming `entity_def` (the whole row when the data is not a literal).
    pub(crate) fn written_entity_fields(&self, entity_def: &EntityDefinition, is_own_entity: bool) -> HashSet<String> {
        let mut fields = if is_own_entity { self.sets.clone() } else { HashSet::new() };
        self.collect_uses(entity_def, FieldUse::Writes, &mut fields, &mut false);
        fields
    }

    /// Fields of `entity_def` this trait references, given whether `entity_def` is its EFFECTIVE bound entity.
    /// Own entity: reads/writes, fetch/persist/render-ui references and `entity_contract.requires`. Otherwise
    /// fetch/persist/render-ui references only, and nothing when `entity_def` is the trait's own RAW binding (a
    /// self-reference an active rebind retargets, never evidence the entity itself is still needed).
    pub(crate) fn referenced_fields_of_entity(&self, entity_def: &EntityDefinition, is_own_entity: bool) -> HashSet<String> {
        if is_own_entity {
            let mut fields = self.references_entity_fields(entity_def);
            fields.extend(self.contract_requires.iter().cloned());
            fields
        } else if self.linked_entity.as_deref() == Some(entity_def.name.as_str()) {
            HashSet::new()
        } else {
            let mut fields = HashSet::new();
            let mut matched = false;
            self.collect_uses(entity_def, FieldUse::References, &mut fields, &mut matched);
            if matched && fields.is_empty() {
                // A bare `fetch X {emit:…}`/`persist … X @entity` loads or writes the WHOLE row, so nothing narrows.
                fields = entity_def.fields.iter().filter_map(|f| f.name.clone()).collect();
            }
            fields
        }
    }
}

/// Every `fetch`/`persist`/render-ui node under `expr`, recursing through arrays and objects so a call nested in an
/// `onSuccess` effect tree or a `children:` list is found too.
fn collect_sites(expr: &SExpression, linked_entity: Option<&str>, sites: &mut Vec<Site>) {
    if let SExpression::Object(obj) = expr {
        if let Some(SExpression::String(pattern_type)) = obj.get("type") {
            if let Some((bound, required)) = render_node_contract(pattern_type, obj, linked_entity) {
                sites.push(Site::Render { bound, required });
            }
        }
    }
    if let SExpression::Array(arr) = expr {
        match arr.first() {
            Some(SExpression::String(op)) if op == "fetch" => {
                if let Some(SExpression::String(entity)) = arr.get(1) {
                    let include = match arr.get(2) {
                        Some(SExpression::Object(opts)) => {
                            opts.get("include").and_then(parse_fetch_include_literals).unwrap_or_default()
                        }
                        _ => Vec::new(),
                    };
                    sites.push(Site::Fetch { entity: entity.to_string(), include });
                }
            }
            Some(SExpression::String(op))
                if op == "persist" && matches!(arr.get(1), Some(SExpression::String(a)) if a == "batch") =>
            {
                if let Some(ops) = arr.get(2) {
                    for w in orbital_core_base::persist_batch::batch_writes(ops) {
                        let (keys, whole_row) = match w.data {
                            Some(SExpression::Object(data_fields)) => (data_fields.keys().map(|k| k.to_string()).collect(), false),
                            Some(_) => (Vec::new(), true),
                            None => (Vec::new(), false),
                        };
                        sites.push(Site::Persist { entity: w.entity.to_string(), keys, whole_row });
                    }
                }
            }
            Some(SExpression::String(op)) if op == "persist" => {
                let entity_index = persist_entity_index(arr);
                if let Some(SExpression::String(entity)) = arr.get(entity_index) {
                    let deletes = matches!(arr.get(1), Some(SExpression::String(a)) if a == "delete");
                    let (keys, whole_row) = match arr.get(entity_index + 1) {
                        Some(SExpression::Object(data_fields)) => (data_fields.keys().map(|k| k.to_string()).collect(), false),
                        Some(_) => (Vec::new(), !deletes),
                        None => (Vec::new(), false),
                    };
                    sites.push(Site::Persist { entity: entity.to_string(), keys, whole_row });
                }
            }
            _ => {}
        }
        for item in arr {
            collect_sites(item, linked_entity, sites);
        }
    } else if let SExpression::Object(obj) = expr {
        for value in obj.values() {
            collect_sites(value, linked_entity, sites);
        }
    }
}

/// The facts of every trait of one import, extracted on first ask and keyed by the trait's allocation: two traits
/// of one name never share an entry. The import's orbitals, held beside this cache in the same `InlinedImport`, keep
/// every keyed allocation alive (holding the `Arc` here would make `share_orbitals`' `make_mut` copy every trait); a
/// rewrite of those orbitals moves the entries to the new allocations ([`ImportTraitFacts::moved`]).
#[derive(Default)]
pub(crate) struct ImportTraitFacts {
    by_ptr: RefCell<HashMap<*const TraitDefinition, Rc<TraitFacts>>>,
    linked: RefCell<HashMap<(*const TraitDefinition, *const orbital_core_base::schema::TraitBinding), LinkedUse>>,
}

/// A shared use of an import with the trait it stands for; the use is held so its addresses stay its own.
type LinkedUse = (TraitReference, Arc<TraitDefinition>);

impl ImportTraitFacts {
    /// The trait a shared use of this import stands for, instantiated once however many importers read it.
    pub(crate) fn linked(&self, shared: &TraitReference) -> Result<Option<Arc<TraitDefinition>>, orbital_core_base::schema::instantiate::InstantiateError> {
        let TraitReference::Bound { body, binding } = shared else {
            return Ok(None);
        };
        let key = (Arc::as_ptr(body), Arc::as_ptr(binding));
        if let Some((_, linked)) = self.linked.borrow().get(&key) {
            return Ok(Some(Arc::clone(linked)));
        }
        let linked = orbital_core_eval::link::instantiate(body, binding)?;
        self.linked.borrow_mut().insert(key, (shared.clone(), Arc::clone(&linked)));
        Ok(Some(linked))
    }

    pub(crate) fn of(&self, td: &Arc<TraitDefinition>) -> Rc<TraitFacts> {
        let key = Arc::as_ptr(td);
        if let Some(facts) = self.by_ptr.borrow().get(&key) {
            return Rc::clone(facts);
        }
        let facts = Rc::new(TraitFacts::build_shared(td));
        self.by_ptr.borrow_mut().insert(key, Rc::clone(&facts));
        facts
    }

    /// A cache for orbitals rewritten in place of `old`, whose traits `old` and `new` list in the same order; lists of
    /// different lengths carry nothing over (each trait's facts are built again on first ask).
    pub(crate) fn moved(&self, old: &[*const TraitDefinition], new: &[*const TraitDefinition]) -> Self {
        if old.len() != new.len() {
            return Self::default();
        }
        let by_ptr = self.by_ptr.borrow();
        let moved = old
            .iter()
            .zip(new)
            .filter_map(|(old, new)| by_ptr.get(old).map(|facts| (*new, Rc::clone(facts))))
            .collect();
        Self { by_ptr: RefCell::new(moved), linked: RefCell::default() }
    }
}

/// Every inline trait of `orbitals`, by allocation, in order.
pub(crate) fn trait_ptrs(orbitals: &[Orbital]) -> Vec<*const TraitDefinition> {
    orbitals
        .iter()
        .flat_map(|orbital| &orbital.traits)
        .filter_map(|tref| match tref {
            TraitReference::Inline(td) => Some(Arc::as_ptr(td)),
            TraitReference::Bound { .. } | TraitReference::Reference { .. } => None,
        })
        .collect()
}
