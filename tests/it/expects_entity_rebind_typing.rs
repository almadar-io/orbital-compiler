//! A composed trait rebound onto an `expects entity` reads that entity's promised fields and its own intrinsic
//! machinery with their declared types, exactly as it does when rebound onto an entity the program owns.

use orbital_compiler::phases::inline::{inline_schema, InlineConfig};
use orbital_compiler::phases::parse::parse_file;
use orbital_compiler::phases::validation::validate_comprehensive_without_services;

const BASE: &str = r#"{
  "name": "test-detail-base",
  "version": "1.0.0",
  "orbitals": [{
    "name": "DetailBaseOrbital",
    "entity": {
      "name": "DetailItem",
      "persistence": "runtime",
      "fields": [
        { "name": "id", "type": "string", "required": true },
        { "name": "name", "type": "string", "required": true },
        { "name": "label", "type": "string", "intrinsic": true, "default": "" }
      ]
    },
    "traits": [{
      "name": "DetailView",
      "entityRebindable": true,
      "linkedEntity": "DetailItem",
      "stateMachine": {
        "states": [ { "name": "idle", "isInitial": true } ],
        "events": [ { "key": "SHOW" } ],
        "transitions": [{
          "from": "idle", "to": "idle", "event": "SHOW",
          "effects": [
            ["set", "@entity.label", ["str/concat", ["default", "@entity.name", ""], ["default", "@entity.label", ""]]]
          ]
        }]
      }
    }]
  }]
}"#;

fn consumer(person: &str) -> String {
    format!(
        r#"{{
  "name": "test-detail-consumer",
  "version": "1.0.0",
  "orbitals": [{{
    "name": "PeopleOrbital",
    "uses": [ {{ "from": "./base.orb", "as": "Base" }} ],
    {person}
    "traits": [ {{ "ref": "Base.traits.DetailView", "name": "PersonView", "linkedEntity": "Person" }} ],
    "pages": [ {{ "name": "PersonPage", "path": "/people/:id", "traits": [ {{ "ref": "PersonView" }} ] }} ]
  }}]
}}"#
    )
}

const EXPECTED_PERSON: &str = r#""entity": { "name": "Note", "persistence": "persistent", "fields": [ { "name": "id", "type": "string", "required": true } ] },
    "expects": [ { "kind": "entity", "name": "Person", "shape": [ { "name": "id", "type": "string", "required": true }, { "name": "name", "type": "string", "required": true } ] } ],"#;

const OWNED_PERSON: &str = r#""entity": { "name": "Person", "persistence": "persistent", "fields": [ { "name": "id", "type": "string", "required": true }, { "name": "name", "type": "string", "required": true } ] },"#;

fn undetermined(person: &str) -> Vec<String> {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("base.orb"), BASE).expect("write base");
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, consumer(person)).expect("write consumer");
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    validate_comprehensive_without_services(&schema)
        .errors
        .iter()
        .filter(|e| e.code.as_str() == "ORB_X_OPERATOR_ARG_UNDETERMINED")
        .map(|e| e.message.clone())
        .collect()
}

#[test]
fn trait_rebound_onto_expected_entity_reads_typed_fields() {
    assert_eq!(undetermined(EXPECTED_PERSON), Vec::<String>::new());
}

#[test]
fn control_trait_rebound_onto_owned_entity_reads_typed_fields() {
    assert_eq!(undetermined(OWNED_PERSON), Vec::<String>::new());
}
