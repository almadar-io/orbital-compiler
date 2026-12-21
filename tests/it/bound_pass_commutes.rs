//! A pass over a program holding `Bound` uses of one shared body gives the program that `link` then reads the
//! same as `link` first and the pass after (P-086 R16: materialize only on change).

use orbital_compiler::phases::{compose_schema, enrich_schema, ComposeConfig, EnrichmentConfig};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::instantiate::link;
use orbital_core_base::schema::{OrbitalSchema, TraitReference};
use serde_json::json;

fn body() -> serde_json::Value {
    json!({
        "id": "trt_opener",
        "name": "Opener",
        "linkedEntity": "Thing",
        "stateMachine": {
            "states": [{ "name": "idle", "id": "st_idle" }],
            "events": [{ "key": "OPEN", "name": "Open", "id": "evt_open" }],
            "transitions": [{
                "from": "idle",
                "to": "idle",
                "event": "OPEN",
                "eventId": "evt_open",
                "effects": [["render-ui", "main", { "type": "stack", "children": [] }]]
            }]
        }
    })
}

fn bound_program() -> OrbitalSchema {
    let first: TraitReference = from_json_value(&json!({ "body": body(), "binding": { "name": "First" } }))
        .expect("first bound use");
    let mut second: TraitReference =
        from_json_value(&json!({ "body": body(), "binding": { "name": "Second", "events": { "OPEN": "ADD" } } }))
            .expect("second bound use");
    if let (TraitReference::Bound { body: shared, .. }, TraitReference::Bound { body: other, .. }) =
        (&first, &mut second)
    {
        *other = std::sync::Arc::clone(shared);
    } else {
        panic!("both uses are bound");
    }
    let mut schema: OrbitalSchema = from_json_value(&json!({
        "name": "probe",
        "orbitals": [{
            "name": "Host",
            "entity": { "name": "Thing", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string", "required": true }
            ] },
            "traits": [],
            "pages": []
        }]
    }))
    .expect("host program");
    schema.orbitals[0].traits.push(first);
    schema.orbitals[0].traits.push(second);
    schema
}

fn linked(mut schema: OrbitalSchema) -> serde_json::Value {
    link(&mut schema).expect("bound uses instantiate");
    serde_json::to_value(&schema).expect("program serializes")
}

fn commutes(pass: impl Fn(&mut OrbitalSchema)) {
    let mut bound_first = bound_program();
    pass(&mut bound_first);
    let mut linked_first = bound_program();
    link(&mut linked_first).expect("bound uses instantiate");
    pass(&mut linked_first);
    assert_eq!(linked(bound_first), serde_json::to_value(&linked_first).expect("program serializes"));
}

#[test]
fn compose_schema_commutes_with_link() {
    commutes(|schema| compose_schema(schema, &ComposeConfig::default()).expect("compose"));
}

#[test]
fn enrich_schema_commutes_with_link() {
    commutes(|schema| enrich_schema(schema, &EnrichmentConfig::all()));
}

#[test]
fn record_declared_shapes_commutes_with_link() {
    commutes(|schema| {
        orbital_compiler::phases::validation::effect::record_declared_shapes(schema).expect("shapes");
    });
}

#[test]
fn fold_literal_reflection_commutes_with_link() {
    commutes(|schema| {
        orbital_compiler::phases::reflect::fold_literal_reflection(schema, None).expect("reflection");
    });
}
