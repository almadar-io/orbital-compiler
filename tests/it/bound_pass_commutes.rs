//! A pass over a program holding `Bound` uses of one shared body gives the program that `link` then reads the
//! same as `link` first and the pass after (P-086 R16: materialize only on change).

use orbital_compiler::phases::{compose_schema, enrich_schema, ComposeConfig, EnrichmentConfig};
use orbital_core_base::json_value::from_json_value;
use orbital_core_eval::link::link;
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

const UPSTREAM: &str = r#"{ "name": "up", "version": "1.0.0", "orbitals": [{
  "name": "DocOrbital",
  "entity": { "name": "Doc", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
  "traits": [{ "name": "DocView", "linkedEntity": "Doc",
    "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "events": [{ "key": "OPEN" }],
      "transitions": [{ "from": "idle", "to": "idle", "event": "OPEN", "effects": [["render-ui", "main", { "type": "typography", "content": "x" }]] }] } }],
  "pages": [{ "name": "DocPage", "path": "/docs", "traits": [{ "ref": "DocView" }] }] }] }"#;

fn importer(name: &str) -> String {
    format!(
        r#"{{ "name": "{name}", "uses": [{{ "from": "./upstream.orb", "as": "Up" }}],
          "entity": "Up.orbitals.DocOrbital.entity", "traits": [],
          "reference": {{ "ref": "Up.orbitals.DocOrbital" }} }}"#
    )
}

/// P-086 R16 stage 1: two orbitals importing one atom resolve to two uses of one shared body.
#[test]
fn two_imports_of_one_atom_resolve_to_uses_of_one_shared_body() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("upstream.orb"), UPSTREAM).unwrap();
    let path = dir.path().join("consumer.orb");
    let orbitals = [importer("First"), importer("Second")].join(",");
    std::fs::write(&path, format!(r#"{{ "name": "c", "version": "1.0.0", "orbitals": [{orbitals}] }}"#)).unwrap();
    let schema = orbital_compiler::phases::parse::parse_file(&path).expect("parses");
    let resolved = orbital_compiler::phases::resolve_schema_with_path(schema, &orbital_compiler::phases::CompilerOptions::default(), Some(&path))
        .expect("resolves");
    let bodies: Vec<std::sync::Arc<orbital_core_base::schema::TraitDefinition>> = resolved
        .orbitals
        .iter()
        .flat_map(|o| &o.traits)
        .filter_map(|t| match t {
            TraitReference::Bound { body, .. } => Some(std::sync::Arc::clone(body)),
            TraitReference::Inline(_) | TraitReference::Reference { .. } => None,
        })
        .collect();
    assert_eq!(bodies.len(), 2, "{}", serde_json::to_string(&resolved).unwrap());
    assert!(std::sync::Arc::ptr_eq(&bodies[0], &bodies[1]));
    let mut linked = resolved.clone();
    link(&mut linked).expect("links");
    let names: Vec<_> = linked.orbitals.iter().flat_map(|o| &o.traits).filter_map(TraitReference::trait_name).map(str::to_string).collect();
    assert_eq!(names.len(), 2);
    assert_ne!(names[0], names[1]);
}

/// P-086 R16: the trait form binds a deferred use at the uses site; `inline_schema` runs no `share_uses`, so a Bound here came from the direct path.
#[test]
fn an_imported_atom_used_twice_is_bound_at_the_uses_site_before_sharing() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("upstream.orb"), UPSTREAM).unwrap();
    let mid = r#"{ "name": "mid", "version": "1.0.0", "orbitals": [{ "name": "Mid", "uses": [{ "from": "./upstream.orb", "as": "Up" }],
      "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
      "traits": [{ "ref": "Up.traits.DocView", "name": "NoteView" }],
      "pages": [{ "name": "NotePage", "path": "/notes", "traits": [{ "ref": "NoteView" }] }] }] }"#;
    std::fs::write(dir.path().join("mid.orb"), mid).unwrap();
    let path = dir.path().join("consumer.orb");
    let consumer_import = |name: &str| {
        format!(
            r#"{{ "name": "{name}", "uses": [{{ "from": "./mid.orb", "as": "M" }}],
              "entity": "M.orbitals.Mid.entity", "traits": [],
              "reference": {{ "ref": "M.orbitals.Mid" }} }}"#
        )
    };
    let orbitals = [consumer_import("First"), consumer_import("Second")].join(",");
    std::fs::write(&path, format!(r#"{{ "name": "c", "version": "1.0.0", "orbitals": [{orbitals}] }}"#)).unwrap();
    let mut schema = orbital_compiler::phases::parse::parse_file(&path).expect("parses");
    orbital_compiler::phases::inline_schema(&mut schema, &orbital_compiler::phases::InlineConfig::default(), Some(&path)).expect("inlines");
    let bound = schema.orbitals.iter().flat_map(|o| &o.traits).filter(|t| matches!(t, TraitReference::Bound { .. })).count();
    assert!(bound >= 1, "{}", serde_json::to_string(&schema).unwrap());
    let mut linked = schema.clone();
    link(&mut linked).expect("links");
    let names: Vec<_> = linked.orbitals.iter().flat_map(|o| &o.traits).filter_map(TraitReference::trait_name).collect();
    assert!(names.iter().all(|n| n.contains("NoteView")), "{names:?}");
}

#[test]
fn inline_schema_commutes_with_link() {
    let config = orbital_compiler::phases::InlineConfig::default();
    commutes(|schema| orbital_compiler::phases::inline_schema(schema, &config, None).expect("inlines"));
}
