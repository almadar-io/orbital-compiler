//! Enrich Phase
//!
//! Adds derived information and defaults to the schema.

use orbital_core_base::schema::{
    EntityRef, Orbital, OrbitalSchema, PageRef, Persistence, TraitDefinition, TraitReference,
};
use std::sync::Arc;
use std::collections::HashMap;

/// Enrichment configuration
#[derive(Debug, Clone, Default)]
pub struct EnrichmentConfig {
    /// Add id field if missing
    pub add_id_field: bool,
    /// Add timestamp fields (createdAt, updatedAt)
    pub add_timestamps: bool,
    /// Infer initial state from first state
    pub infer_initial_state: bool,
}

impl EnrichmentConfig {
    /// Create config with all enrichments enabled
    pub fn all() -> Self {
        Self {
            add_id_field: true,
            add_timestamps: true,
            infer_initial_state: true,
        }
    }
}

/// Enrich context for tracking cross-references
#[derive(Debug, Default)]
pub struct EnrichmentContext {
    /// Entity usage: entity_name -> list of trait names that use it
    pub entity_used_by_traits: HashMap<String, Vec<String>>,
    /// Entity usage: entity_name -> list of page names that use it
    pub entity_used_by_pages: HashMap<String, Vec<String>>,
    /// Trait usage: trait_name -> list of page names that use it
    pub trait_used_by_pages: HashMap<String, Vec<String>>,
}

/// Enrich a schema with derived information
pub fn enrich_schema(schema: &mut OrbitalSchema, config: &EnrichmentConfig) {
    let mut ctx = EnrichmentContext::default();

    // First pass: enrich individual orbitals
    for orbital in &mut schema.orbitals {
        enrich_orbital(orbital, config);
    }

    orbital_core_eval::evaluator::bake_list_shapes(schema)
        .expect("an orbital serializes to JSON and back");

    // Second pass: build cross-references
    build_cross_references(schema, &mut ctx);
}

fn enrich_orbital(orbital: &mut Orbital, config: &EnrichmentConfig) {
    for entity in std::iter::once(&mut orbital.entity).chain(orbital.auxiliary_entities.iter_mut().flatten()) {
        if let EntityRef::Inline(def) = entity {
            def.persistence.get_or_insert_with(Persistence::default);
        }
    }
    orbital.pages.get_or_insert_with(Vec::new);
    // Enrich inline traits
    for trait_ref in &mut orbital.traits {
        if let TraitReference::Inline(trait_def) = trait_ref {
            let trait_def = Arc::make_mut(trait_def);
            enrich_trait(trait_def, config);
        }
    }
}

fn enrich_trait(trait_def: &mut TraitDefinition, config: &EnrichmentConfig) {
    // Infer initial state from first state if none is marked as initial
    if config.infer_initial_state && !trait_def.state_machine.states.is_empty() {
        let has_initial = trait_def
            .state_machine
            .states
            .iter()
            .any(|s| s.is_initial == Some(true));

        if !has_initial {
            // Mark the first state as initial
            if let Some(first_state) = trait_def.state_machine.states.first_mut() {
                first_state.is_initial = Some(true);
            }
        }
    }
}

fn build_cross_references(schema: &OrbitalSchema, ctx: &mut EnrichmentContext) {
    for orbital in &schema.orbitals {
        // Track trait -> entity references
        for trait_ref in &orbital.traits {
            match trait_ref {
                TraitReference::Inline(trait_def) => {
                    if let Some(linked) = &trait_def.linked_entity {
                        ctx.entity_used_by_traits
                            .entry(linked.clone())
                            .or_default()
                            .push(trait_def.name.clone());
                    }
                }
                TraitReference::Reference {
                    reference,
                    binding,
                    ..
                } => {
                    if let Some(linked) = &binding.linked_entity {
                        let trait_name = reference
                            .as_ref()
                            .or(binding.name.as_ref())
                            .cloned()
                            .unwrap_or_default();
                        ctx.entity_used_by_traits
                            .entry(linked.clone())
                            .or_default()
                            .push(trait_name);
                    }
                }
                TraitReference::Bound { .. } => {
                    if let (Some(linked), Some(name)) = (trait_ref.linked().and_then(|td| td.linked_entity.clone()), trait_ref.trait_name()) {
                        ctx.entity_used_by_traits.entry(linked).or_default().push(name.to_string());
                    }
                }
            }
        }

        // Track page -> trait and page -> entity references
        if let Some(pages) = &orbital.pages {
            for page_ref in pages {
                // Only process inline pages (not references)
                if let PageRef::Inline(page) = page_ref {
                    // Track page -> trait references
                    if let Some(traits) = &page.traits {
                        for trait_ref in traits {
                            if let Some(trait_name) = trait_ref.trait_name() {
                                ctx.trait_used_by_pages
                                    .entry(trait_name.to_string())
                                    .or_default()
                                    .push(page.name.clone());
                            }
                        }
                    }

                    // Track page -> entity references from sections
                    if let Some(sections) = &page.sections {
                        for section in sections {
                            // Check props for entity references
                            if let Some(props) = &section.props {
                                if let Some(orbital_core_base::schema::SExpression::String(entity)) =
                                    props.get("entity")
                                {
                                    ctx.entity_used_by_pages
                                        .entry(entity.clone().into_inner())
                                        .or_default()
                                        .push(page.name.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use orbital_core_base::json_value::{from_json_value};
    use super::*;

    fn schema_with_parse(shape: &str) -> OrbitalSchema {
        from_json_value(&serde_json::json!({
            "name": "app",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "persistence": "runtime", "fields": [] },
                "traits": [{
                    "name": "T",
                    "stateMachine": {
                        "states": [{ "name": "idle", "isInitial": true }],
                        "events": [{ "key": "GO" }],
                        "transitions": [{
                            "from": "idle", "to": "idle", "event": "GO",
                            "effects": [["set", "@entity.x", ["xml/parse", "@payload.body", shape]]]
                        }]
                    }
                }],
                "types": {
                    "Feed": [{ "name": "entry", "type": "[object]", "properties": [
                        { "name": "author", "type": "[object]", "properties": [{ "name": "name", "type": "string" }] },
                        { "name": "id", "type": "string" }
                    ] }],
                    "Row": [{ "name": "id", "type": "string" }]
                }
            }]
        }))
        .unwrap()
    }

    fn parse_call(schema: &OrbitalSchema) -> serde_json::Value {
        let tree = serde_json::to_value(schema).unwrap();
        tree["orbitals"][0]["traits"][0]["stateMachine"]["transitions"][0]["effects"][0][2].clone()
    }

    #[test]
    fn enrich_bakes_the_declared_list_paths_into_an_xml_parse_call() {
        let mut schema = schema_with_parse("Feed");
        enrich_schema(&mut schema, &EnrichmentConfig::all());
        assert_eq!(
            parse_call(&schema),
            serde_json::json!([
                "xml/parse",
                "@payload.body",
                "Feed",
                ["list", ["list", "entry"], ["list", "entry", "author"]]
            ])
        );
        enrich_schema(&mut schema, &EnrichmentConfig::all());
        assert_eq!(
            parse_call(&schema).as_array().unwrap().len(),
            4,
            "idempotent"
        );
    }

    #[test]
    fn enrich_leaves_a_shape_without_list_fields_bare() {
        let mut schema = schema_with_parse("Row");
        enrich_schema(&mut schema, &EnrichmentConfig::all());
        assert_eq!(
            parse_call(&schema),
            serde_json::json!(["xml/parse", "@payload.body", "Row"])
        );
    }

    fn persistence_and_pages(schema: &OrbitalSchema) -> (serde_json::Value, serde_json::Value) {
        let tree = serde_json::to_value(schema).unwrap();
        (tree["orbitals"][0]["entity"]["persistence"].clone(), tree["orbitals"][0]["pages"].clone())
    }

    #[test]
    fn enrich_writes_the_default_persistence_and_empty_pages() {
        let mut schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "app",
            "orbitals": [{ "name": "O", "entity": { "name": "E", "fields": [] }, "traits": [] }]
        }))
        .unwrap();
        enrich_schema(&mut schema, &EnrichmentConfig::all());
        let (persistence, pages) = persistence_and_pages(&schema);
        assert_eq!(persistence, serde_json::json!("persistent"));
        assert_eq!(pages, serde_json::json!([]));
    }

    #[test]
    fn enrich_keeps_a_declared_persistence_and_pages() {
        let mut schema: OrbitalSchema = from_json_value(&serde_json::json!({
            "name": "app",
            "orbitals": [{
                "name": "O",
                "entity": { "name": "E", "persistence": "runtime", "fields": [] },
                "traits": [],
                "pages": [{ "name": "P", "path": "/p", "traits": [] }]
            }]
        }))
        .unwrap();
        enrich_schema(&mut schema, &EnrichmentConfig::all());
        let (persistence, pages) = persistence_and_pages(&schema);
        assert_eq!(persistence, serde_json::json!("runtime"));
        assert_eq!(pages.as_array().unwrap().len(), 1);
    }
}
