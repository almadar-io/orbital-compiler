//! An atom split into a model bound to its domain entity and a view bound to
//! its own view entity: the view entity's scene names the domain entity. A
//! consumer that rebinds the model (`TimeOffModel -> LeaveRequest`) and
//! composes the view with no rebind must carry the view entity with its
//! relation retargeted to the rebound entity; otherwise it names an entity the
//! program never declares (Project Friday's std-time-off-person, 2026-12-14).

use orbital_compiler::phases::inline::{inline_schema, InlineConfig};
use orbital_compiler::phases::parse::parse_file;
use orbital_core_base::schema::{EntityRef, OrbitalSchema};

const ATOM: &str = r#"{
  "name": "test-time-off-atom",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "TimeOffOrbital",
      "types": { "TimeOffScene": [ { "name": "rows", "type": "[TimeOff]", "required": true, "items": { "name": "", "type": "TimeOff", "projectedFrom": { "type": "TimeOff" } } } ] },
      "entity": {
        "name": "TimeOff",
        "persistence": "persistent",
        "fields": [ { "name": "id", "type": "string", "required": true }, { "name": "kind", "type": "string" }, { "name": "data", "type": "array", "items": { "name": "row", "type": "relation", "relation": { "entity": "TimeOff", "cardinality": "many" } } } ]
      },
      "auxiliaryEntities": [
        {
          "name": "TimeOffView",
          "persistence": "runtime",
          "fields": [
            { "name": "id", "type": "string", "required": true },
            { "name": "scene", "type": "object", "properties": {
              "rows": { "name": "rows", "type": "array", "items": { "name": "row", "type": "relation", "relation": { "entity": "TimeOff", "cardinality": "many" } } }
            } }
          ]
        }
      ],
      "traits": [
        {
          "name": "TimeOffModel",
          "linkedEntity": "TimeOff",
          "entityRebindable": true,
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "INIT" } ],
            "transitions": [
              { "from": "idle", "to": "idle", "event": "INIT",
                "effects": [ ["fetch", "TimeOff", { "emit": { "success": "INIT" } }], ["set", "@entity.data", []] ] }
            ]
          }
        },
        {
          "name": "TimeOffTab",
          "linkedEntity": "TimeOffView",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "INIT" }, { "key": "SCENE_SET", "payloadSchema": [ { "name": "scene", "type": "TimeOffScene", "required": true } ] }, { "key": "SCENE_EXPANDED", "payloadSchema": [ { "name": "scene", "type": "object", "required": true, "projectedFrom": { "type": "TimeOffScene" }, "properties": [ { "name": "rows", "type": "[TimeOff]", "required": true, "items": { "name": "", "type": "TimeOff" } } ] } ] } ],
            "transitions": [
              { "from": "idle", "to": "idle", "event": "INIT",
                "effects": [ ["render-ui", "main", { "type": "stack", "children": [] }], ["fetch", "TimeOff", { "emit": { "success": "INIT" } }] ] }
            ]
          }
        }
      ],
      "pages": [
        { "name": "TimeOffPage", "path": "/time-off", "traits": [ { "ref": "TimeOffModel" }, { "ref": "TimeOffTab" } ] }
      ]
    }
  ]
}"#;

fn consumer(model_rebind: Option<&str>) -> String {
    let rebind = model_rebind
        .map(|e| format!(r#", "linkedEntity": "{e}""#))
        .unwrap_or_default();
    format!(
        r#"{{
  "name": "test-time-off-consumer",
  "version": "1.0.0",
  "orbitals": [
    {{
      "name": "ProfileOrbital",
      "uses": [ {{ "from": "./atom.orb", "as": "TimeOffPerson" }} ],
      "entity": {{
        "name": "LeaveRequest",
        "persistence": "persistent",
        "fields": [ {{ "name": "id", "type": "string", "required": true }}, {{ "name": "kind", "type": "string" }} ]
      }},
      "traits": [
        {{ "ref": "TimeOffPerson.traits.TimeOffModel", "name": "PersonTimeOffModel"{rebind} }},
        {{ "ref": "TimeOffPerson.traits.TimeOffTab", "name": "PersonTimeOff" }}
      ],
      "pages": [
        {{ "name": "ProfilePage", "path": "/profile", "traits": [ {{ "ref": "PersonTimeOffModel" }}, {{ "ref": "PersonTimeOff" }} ] }}
      ]
    }}
  ]
}}"#
    )
}

fn inline_consumer(source: &str) -> OrbitalSchema {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("atom.orb"), ATOM).expect("write atom");
    let consumer_path = dir.path().join("consumer.orb");
    std::fs::write(&consumer_path, source).expect("write consumer");
    let mut schema = parse_file(&consumer_path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&consumer_path)).expect("inline succeeds");
    schema
}

fn view_rows_target(schema: &OrbitalSchema) -> Option<String> {
    let view = schema.orbitals[0]
        .auxiliary_entities
        .iter()
        .flatten()
        .find_map(|e| match e {
            EntityRef::Inline(def) if def.name == "TimeOffView" => Some(def),
            _ => None,
        })?;
    let scene = view.fields.iter().find(|f| f.name.as_deref() == Some("scene"))?;
    let rows = scene.properties.as_ref()?.get("rows")?;
    let row = rows.items.as_ref()?;
    row.relation.as_ref().map(|r| r.entity.clone())
}

#[test]
fn view_entity_relation_follows_the_alias_rebind_of_its_model() {
    let schema = inline_consumer(&consumer(Some("LeaveRequest")));
    assert_eq!(view_rows_target(&schema).as_deref(), Some("LeaveRequest"));
}

#[test]
fn control_view_entity_relation_keeps_the_atom_entity_with_no_rebind() {
    let schema = inline_consumer(&consumer(None));
    assert_eq!(view_rows_target(&schema).as_deref(), Some("TimeOff"));
}



/// The type the view's `SCENE_SET { scene }` payload names, and that type's `rows` type.
fn scene_payload_type(schema: &OrbitalSchema) -> Option<(String, String)> {
    let payload_type = schema.orbitals[0].traits.iter().find_map(|t| match t {
        orbital_core_base::schema::TraitReference::Inline(td) if td.name == "PersonTimeOff" => td
            .state_machine
            .events
            .iter()
            .flatten()
            .find(|e| e.key == "SCENE_SET")
            .and_then(|e| e.payload_schema.as_ref())
            .and_then(|p| p.iter().find(|f| f.name == "scene").map(|f| f.field_type.clone())),
        _ => None,
    })?;
    let alias = schema.orbitals[0].types.as_ref()?.get(&payload_type)?;
    let rows = alias.iter().find(|f| f.name == "rows")?;
    Some((payload_type, rows.field_type.clone()))
}

#[test]
fn view_payload_alias_follows_the_alias_rebind_under_its_own_name() {
    let schema = inline_consumer(&consumer(Some("LeaveRequest")));
    let (name, rows) = scene_payload_type(&schema).expect("the payload names a declared alias");
    assert_ne!(name, "test-time-off-atom::TimeOffScene");
    assert_eq!(rows, "[LeaveRequest]");
}

#[test]
fn control_view_payload_alias_is_the_atom_alias_with_no_rebind() {
    let schema = inline_consumer(&consumer(None));
    assert_eq!(
        scene_payload_type(&schema),
        Some(("test-time-off-atom::TimeOffScene".to_string(), "[TimeOff]".to_string()))
    );
}

/// The `rows` type inside the view's `SCENE_EXPANDED { scene }` payload, which carries the alias expanded.
fn expanded_scene_rows(schema: &OrbitalSchema) -> Option<String> {
    schema.orbitals[0].traits.iter().find_map(|t| match t {
        orbital_core_base::schema::TraitReference::Inline(td) if td.name == "PersonTimeOff" => td
            .state_machine
            .events
            .iter()
            .flatten()
            .find(|e| e.key == "SCENE_EXPANDED")
            .and_then(|e| e.payload_schema.as_ref())
            .and_then(|p| p.iter().find(|f| f.name == "scene").cloned())
            .and_then(|scene| scene.properties.as_ref().and_then(|ps| ps.iter().find(|f| f.name == "rows").map(|f| f.field_type.clone()))),
        _ => None,
    })
}

#[test]
fn an_expanded_scene_payload_follows_the_alias_rebind() {
    let schema = inline_consumer(&consumer(Some("LeaveRequest")));
    assert_eq!(expanded_scene_rows(&schema).as_deref(), Some("[LeaveRequest]"));
}

#[test]
fn control_an_expanded_scene_payload_keeps_the_atom_entity_with_no_rebind() {
    let schema = inline_consumer(&consumer(None));
    assert_eq!(expanded_scene_rows(&schema).as_deref(), Some("[TimeOff]"));
}

fn aux_names(schema: &OrbitalSchema) -> Vec<String> {
    schema.orbitals[0]
        .auxiliary_entities
        .iter()
        .flatten()
        .filter_map(|e| match e {
            EntityRef::Inline(def) => Some(def.name.clone()),
            _ => None,
        })
        .collect()
}

/// A sibling's rebind renames the atom's domain entity in every trait body of that alias, so the domain entity itself
/// must not travel beside its rebind target (trading's `Portfolio` riding into a `ManagedPortfolio` orbital, 2026-12-15).
#[test]
fn the_atom_entity_a_sibling_rebinds_does_not_travel_as_an_auxiliary() {
    let schema = inline_consumer(&consumer(Some("LeaveRequest")));
    assert!(!aux_names(&schema).iter().any(|n| n == "TimeOff"), "{:?}", aux_names(&schema));
}

#[test]
fn control_the_atom_entity_travels_when_no_sibling_rebinds_it() {
    let schema = inline_consumer(&consumer(None));
    assert!(aux_names(&schema).iter().any(|n| n == "TimeOff"), "{:?}", aux_names(&schema));
}

/// The relation target of the consumer's merged `data` field: the atom's self-relation (`data : [TimeOff]`).
fn merged_data_target(schema: &OrbitalSchema) -> Option<String> {
    let EntityRef::Inline(primary) = &schema.orbitals[0].entity else { return None };
    let data = primary.fields.iter().find(|f| f.name.as_deref() == Some("data"))?;
    data.items.as_ref()?.relation.as_ref().map(|r| r.entity.clone())
}

/// An atom entity that relates to itself (`data : [Portfolio]`): merged into the rebind target, the self-relation names
/// the target, so the atom entity is never pulled in beside it (trading's `ManagedPortfolio`, 2026-12-15).
#[test]
fn a_merged_self_relation_names_the_rebind_target() {
    let schema = inline_consumer(&consumer(Some("LeaveRequest")));
    assert_eq!(merged_data_target(&schema).as_deref(), Some("LeaveRequest"));
    assert!(!aux_names(&schema).iter().any(|n| n == "TimeOff"), "{:?}", aux_names(&schema));
}
