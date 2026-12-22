//! A trait that names a type its own behavior declares is qualified once, in the import, so every use of it shares one
//! body: the qualifier is the declaring behavior's name, a fact of the import and not of the use.

use orbital_core_base::schema::{OrbitalSchema, TraitReference};
use orbital_core_eval::link::{link, linked};
use std::sync::Arc;

fn upstream(payload_type: &str) -> String {
    format!(
        r#"{{ "name": "up", "version": "1.0.0", "orbitals": [{{
  "name": "DocOrbital",
  "types": {{ "Badge": [{{ "name": "label", "type": "string" }}] }},
  "entity": {{ "name": "Doc", "persistence": "runtime", "fields": [{{ "name": "id", "type": "string", "required": true }}] }},
  "traits": [{{ "name": "DocView", "linkedEntity": "Doc",
    "stateMachine": {{ "states": [{{ "name": "idle", "isInitial": true }}],
      "events": [{{ "key": "OPEN", "payloadSchema": [{{ "name": "badge", "type": "{payload_type}" }}] }}],
      "transitions": [{{ "from": "idle", "to": "idle", "event": "OPEN" }}] }} }}],
  "pages": [{{ "name": "DocPage", "path": "/docs", "traits": [{{ "ref": "DocView" }}] }}] }}] }}"#
    )
}

fn compile(payload_type: &str) -> (OrbitalSchema, OrbitalSchema) {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("upstream.orb"), upstream(payload_type)).unwrap();
    let user = |name: &str, entity: &str| {
        format!(
            r#"{{ "name": "{name}", "uses": [{{ "from": "./upstream.orb", "as": "Up" }}],
      "entity": {{ "name": "{entity}", "persistence": "runtime", "fields": [{{ "name": "id", "type": "string", "required": true }}] }},
      "traits": [{{ "ref": "Up.traits.DocView", "name": "{entity}View", "linkedEntity": "{entity}" }}],
      "pages": [{{ "name": "{entity}Page", "path": "/{name}", "traits": [{{ "ref": "{entity}View" }}] }}] }}"#
        )
    };
    let mid = format!(r#"{{ "name": "mid", "version": "1.0.0", "orbitals": [{}, {}] }}"#, user("First", "Note"), user("Second", "Memo"));
    let path = dir.path().join("mid.orb");
    std::fs::write(&path, mid).unwrap();
    let mut schema = orbital_compiler::phases::parse::parse_file(&path).expect("parses");
    orbital_compiler::phases::inline_schema(&mut schema, &orbital_compiler::phases::InlineConfig::default(), Some(&path)).expect("inlines");
    let mut resolved = schema.clone();
    link(&mut resolved).expect("links");
    (schema, resolved)
}

fn bodies(schema: &OrbitalSchema) -> Vec<Arc<orbital_core_base::schema::TraitDefinition>> {
    schema
        .orbitals
        .iter()
        .flat_map(|o| &o.traits)
        .filter_map(|t| match t {
            TraitReference::Bound { body, .. } => Some(Arc::clone(body)),
            _ => None,
        })
        .collect()
}

fn linked_json(schema: &OrbitalSchema) -> Vec<String> {
    schema.orbitals.iter().flat_map(|o| &o.traits).filter_map(linked).map(|def| serde_json::to_string(&*def).expect("trait serializes")).collect()
}

#[test]
#[ignore = "G-ORBITAL-COMPILER-039, P-086 R18: qualify-once is backed out until every pass after the trait form reads a shared use like a copy"]
fn two_uses_of_a_trait_naming_a_local_type_share_one_qualified_body() {
    let (schema, resolved) = compile("Badge");
    let shared = bodies(&schema);
    assert_eq!(shared.len(), 2, "both uses stay bound: {:?} {:?}", kinds(&schema), orbital_core_eval::link::take_materialized());
    assert!(Arc::ptr_eq(&shared[0], &shared[1]), "the two uses hold one body");
    let traits = linked_json(&resolved);
    assert_eq!(traits.len(), 2);
    for json in traits {
        assert!(json.contains(r#""type":"up::Badge""#), "{json}");
    }
}

#[test]
#[ignore = "G-ORBITAL-COMPILER-039, P-086 R18: the alias type rename pass copies every shared use; deciding first changes kflow's stored program"]
fn control_two_uses_of_a_trait_naming_no_local_type_share_its_body() {
    let (schema, resolved) = compile("string");
    let shared = bodies(&schema);
    assert_eq!(shared.len(), 2, "{:?} {:?}", kinds(&schema), orbital_core_eval::link::take_materialized());
    assert!(Arc::ptr_eq(&shared[0], &shared[1]));
    for json in linked_json(&resolved) {
        assert!(json.contains(r#""type":"string""#) && !json.contains("up::"), "{json}");
    }
}

fn kinds(schema: &OrbitalSchema) -> Vec<String> {
    schema
        .orbitals
        .iter()
        .flat_map(|o| o.traits.iter().map(move |t| {
            let kind = match t {
                TraitReference::Bound { .. } => "bound",
                TraitReference::Inline(_) => "inline",
                TraitReference::Reference { .. } => "reference",
            };
            format!("{}.{}={kind}", o.name, t.trait_name().unwrap_or("?"))
        }))
        .collect()
}

fn compile_through(payload_type: &str) -> OrbitalSchema {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("upstream.orb"), upstream(payload_type)).unwrap();
    let mid = r#"{ "name": "mid", "version": "1.0.0", "orbitals": [{ "name": "First", "uses": [{ "from": "./upstream.orb", "as": "Up" }],
      "entity": { "name": "Note", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
      "traits": [{ "ref": "Up.traits.DocView", "name": "NoteView", "linkedEntity": "Note" }],
      "pages": [{ "name": "NotePage", "path": "/first", "traits": [{ "ref": "NoteView" }] }] }] }"#;
    std::fs::write(dir.path().join("mid.orb"), mid).unwrap();
    let top = r#"{ "name": "top", "version": "1.0.0", "orbitals": [{ "name": "Top", "uses": [{ "from": "./mid.orb", "as": "Mid" }],
      "entity": { "name": "Card", "persistence": "runtime", "fields": [{ "name": "id", "type": "string", "required": true }] },
      "traits": [{ "ref": "Mid.traits.NoteView", "name": "CardView", "linkedEntity": "Card" }],
      "pages": [{ "name": "CardPage", "path": "/top", "traits": [{ "ref": "CardView" }] }] }] }"#;
    let path = dir.path().join("top.orb");
    std::fs::write(&path, top).unwrap();
    let mut schema = orbital_compiler::phases::parse::parse_file(&path).expect("parses");
    orbital_compiler::phases::inline_schema(&mut schema, &orbital_compiler::phases::InlineConfig::default(), Some(&path)).expect("inlines");
    link(&mut schema).expect("links");
    schema
}

fn trait_names(schema: &OrbitalSchema) -> Vec<String> {
    schema.orbitals.iter().flat_map(|o| &o.traits).filter_map(|t| t.trait_name().map(str::to_string)).collect()
}

#[test]
#[ignore = "G-ORBITAL-COMPILER-042, P-086 R18: qualify-once is backed out until every pass after the trait form reads a shared use like a copy"]
fn a_use_of_an_imports_shared_use_keeps_its_own_name_and_entity() {
    let schema = compile_through("Badge");
    assert_eq!(trait_names(&schema), ["CardView"]);
    let json = linked_json(&schema).remove(0);
    assert!(json.contains(r#""linkedEntity":"Card""#) && json.contains(r#""type":"up::Badge""#), "{json}");
}

#[test]
#[ignore = "G-ORBITAL-COMPILER-042, P-086 R18: qualify-once is backed out until every pass after the trait form reads a shared use like a copy"]
fn control_a_use_of_an_imports_shared_use_naming_no_local_type_keeps_its_own_name() {
    let schema = compile_through("string");
    assert_eq!(trait_names(&schema), ["CardView"]);
    assert!(linked_json(&schema).remove(0).contains(r#""linkedEntity":"Card""#));
}
