//! One ref of an atom rebinds the atom's view entity (`ThingCreate -> Item`) while a sibling ref of the same
//! atom stays on it (`ThingRoster`, no rebind) and embeds a child bound to it. The stay-put view and the
//! child it pulls keep the view entity: the entity travels with them and the child's payload names it
//! (std-driver's `DriverRoster` beside `DriverCreateButton -> Driver`, 2026-12-15).

use orbital_compiler::phases::inline::{inline_schema, InlineConfig};
use orbital_compiler::phases::parse::parse_file;
use orbital_core_base::schema::{EntityRef, OrbitalSchema, TraitReference};

const ATOM: &str = r#"{
  "name": "test-thing-atom",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "ThingOrbital",
      "entity": {
        "name": "Thing",
        "persistence": "persistent",
        "fields": [ { "name": "id", "type": "string", "required": true } ]
      },
      "auxiliaryEntities": [
        {
          "name": "ThingView",
          "persistence": "runtime",
          "fields": [ { "name": "id", "type": "string", "required": true } ]
        }
      ],
      "traits": [
        {
          "name": "ThingCreate",
          "linkedEntity": "ThingView",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "INIT" } ],
            "transitions": [
              { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "stack", "children": [] }] ] }
            ]
          }
        },
        {
          "name": "ThingRoster",
          "linkedEntity": "ThingView",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "INIT" } ],
            "transitions": [
              { "from": "idle", "to": "idle", "event": "INIT",
                "effects": [ ["render-ui", "main", { "type": "stack", "children": [ "@trait.ThingRosterForm" ] }] ] }
            ]
          }
        },
        {
          "name": "ThingRosterForm",
          "linkedEntity": "ThingView",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "INIT" }, { "key": "LOADED", "payloadSchema": [ { "name": "data", "type": "object", "required": true, "entity": "ThingView" } ] } ],
            "transitions": [
              { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "stack", "children": [] }] ] }
            ]
          }
        }
      ],
      "pages": [
        { "name": "ThingPage", "path": "/things", "traits": [ { "ref": "ThingRoster" }, { "ref": "ThingCreate" } ] }
      ]
    }
  ]
}"#;

const CONSUMER: &str = r#"{
  "name": "test-thing-consumer",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "HostOrbital",
      "uses": [ { "from": "./atom.orb", "as": "Thing" } ],
      "entity": {
        "name": "Item",
        "persistence": "persistent",
        "fields": [ { "name": "id", "type": "string", "required": true } ]
      },
      "traits": [
        { "ref": "Thing.traits.ThingCreate", "name": "HostCreate", "linkedEntity": "Item" },
        { "ref": "Thing.traits.ThingRoster", "name": "HostRoster" }
      ],
      "pages": [
        { "name": "HostPage", "path": "/host", "traits": [ { "ref": "HostCreate" }, { "ref": "HostRoster" } ] }
      ]
    }
  ]
}"#;

fn inline_consumer() -> OrbitalSchema {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("atom.orb"), ATOM).expect("write atom");
    let consumer_path = dir.path().join("consumer.orb");
    std::fs::write(&consumer_path, CONSUMER).expect("write consumer");
    let mut schema = parse_file(&consumer_path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&consumer_path)).expect("inline succeeds");
    schema
}

fn trait_named<'a>(schema: &'a OrbitalSchema, name: &str) -> &'a orbital_core_base::schema::TraitDefinition {
    schema.orbitals[0]
        .traits
        .iter()
        .find_map(|t| match t {
            TraitReference::Inline(td) if td.name == name => Some(&**td),
            _ => None,
        })
        .unwrap_or_else(|| panic!("trait {name} is composed"))
}

#[test]
fn the_rebound_ref_follows_its_own_rebind() {
    let schema = inline_consumer();
    assert_eq!(trait_named(&schema, "HostCreate").linked_entity.as_deref(), Some("Item"));
}

#[test]
fn the_stay_put_view_keeps_the_view_entity() {
    let schema = inline_consumer();
    assert_eq!(trait_named(&schema, "HostRoster").linked_entity.as_deref(), Some("ThingView"));
}

#[test]
fn the_pulled_child_keeps_the_view_entity_and_its_payload_names_it() {
    let schema = inline_consumer();
    let child = trait_named(&schema, "ThingRosterForm");
    assert_eq!(child.linked_entity.as_deref(), Some("ThingView"));
    let payload_entity = child
        .state_machine
        .events
        .iter()
        .flatten()
        .find(|e| e.key == "LOADED")
        .and_then(|e| e.payload_schema.as_ref())
        .and_then(|p| p.iter().find(|f| f.name == "data").and_then(|f| f.entity.clone()));
    assert_eq!(payload_entity.as_deref(), Some("ThingView"));
}

#[test]
fn the_view_entity_travels_with_the_stay_put_view() {
    let schema = inline_consumer();
    let carried = schema.orbitals[0]
        .auxiliary_entities
        .iter()
        .flatten()
        .any(|e| matches!(e, EntityRef::Inline(def) if def.name == "ThingView"));
    assert!(carried, "ThingView must be an entity of the consumer orbital");
}
