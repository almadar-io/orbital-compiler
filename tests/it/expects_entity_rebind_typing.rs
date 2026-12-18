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
        "events": [ { "key": "SHOW", "payloadSchema": [{ "name": "data", "type": "object", "entity": "DetailItem", "required": true, "properties": [{ "name": "id", "type": "string", "required": true }, { "name": "name", "type": "string", "required": true }, { "name": "count", "type": "number" }, { "name": "tags", "type": "[string]" }] }] } ],
        "transitions": [{
          "from": "idle", "to": "idle", "event": "SHOW",
          "effects": [
            ["set", "@entity.label", ["str/concat", ["default", "@entity.name", ""], ["default", ["object/get", "@payload.data", "@entity.label"], ""]]]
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

const EXPECTED_IDENTITY_PERSON: &str = r#""entity": { "name": "Note", "persistence": "persistent", "fields": [ { "name": "id", "type": "string", "required": true } ] },
    "expects": [ { "kind": "identity", "name": "Person", "shape": [ { "name": "id", "type": "string", "required": true }, { "name": "name", "type": "string", "required": true } ] } ],"#;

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
fn trait_rebound_onto_expected_identity_reads_typed_fields() {
    assert_eq!(undetermined(EXPECTED_IDENTITY_PERSON), Vec::<String>::new());
}

#[test]
fn control_trait_rebound_onto_owned_entity_reads_typed_fields() {
    assert_eq!(undetermined(OWNED_PERSON), Vec::<String>::new());
}

const SEARCH_BASE: &str = r#"{
  "name": "test-search-base",
  "version": "1.0.0",
  "orbitals": [{
    "name": "SearchBaseOrbital",
    "entity": {
      "name": "SearchItem",
      "persistence": "runtime",
      "fields": [ { "name": "id", "type": "string", "required": true } ]
    },
    "traits": [{
      "name": "SearchView",
      "entityRebindable": true,
      "linkedEntity": "SearchItem",
      "config": {
        "relatedEntity": { "type": "entity", "default": "SearchItem" },
        "searchRelation": { "type": "field", "record": "@entity", "nullable": true,
          "items": { "type": "relation", "relation": { "entity": "@entity(relatedEntity)" } } }
      },
      "stateMachine": {
        "states": [ { "name": "idle", "isInitial": true } ],
        "events": [ { "key": "SHOW" } ],
        "transitions": [ { "from": "idle", "to": "idle", "event": "SHOW", "effects": [] } ]
      }
    }]
  }]
}"#;

fn search_consumer(person: &str) -> String {
    format!(
        r#"{{
  "name": "test-search-consumer",
  "version": "1.0.0",
  "orbitals": [{{
    "name": "RatesOrbital",
    "uses": [ {{ "from": "./search-base.orb", "as": "Base" }} ],
    "entity": {{ "name": "Rate", "persistence": "persistent", "fields": [
      {{ "name": "id", "type": "string", "required": true }},
      {{ "name": "personId", "type": "relation", "relation": {{ "entity": "Person", "cardinality": "one" }} }} ] }},
    {person}
    "traits": [ {{ "ref": "Base.traits.SearchView", "name": "RateSearch", "linkedEntity": "Rate",
      "config": {{ "relatedEntity": {{ "type": "entity", "default": "Person" }}, "searchRelation": {{ "type": "field", "default": "personId" }} }} }} ],
    "pages": [ {{ "name": "RatesPage", "path": "/rates", "traits": [ {{ "ref": "RateSearch" }} ] }} ]
  }}]
}}"#
    )
}

fn field_ref_mismatches(person: &str) -> Vec<String> {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("search-base.orb"), SEARCH_BASE).expect("write base");
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, search_consumer(person)).expect("write consumer");
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    validate_comprehensive_without_services(&schema)
        .errors
        .iter()
        .filter(|e| e.code.as_str() == "ORB_CONFIG_FIELD_REF_TYPE_MISMATCH")
        .map(|e| e.message.clone())
        .collect()
}

const SEARCH_IDENTITY_PERSON: &str = r#""expects": [ { "kind": "identity", "name": "Person", "shape": [ { "name": "id", "type": "string", "required": true }, { "name": "name", "type": "string", "required": true } ] } ],"#;

const SEARCH_OWNED_PERSON: &str = r#""auxiliaryEntities": [ { "name": "Person", "persistence": "persistent", "fields": [ { "name": "id", "type": "string", "required": true }, { "name": "name", "type": "string", "required": true } ] } ],"#;

#[test]
fn relation_knob_names_an_expected_identity_entity() {
    assert_eq!(field_ref_mismatches(SEARCH_IDENTITY_PERSON), Vec::<String>::new());
}

#[test]
fn control_relation_knob_names_an_owned_entity() {
    assert_eq!(field_ref_mismatches(SEARCH_OWNED_PERSON), Vec::<String>::new());
}

const AUX_BASE: &str = r#"{
  "name": "test-aux-base",
  "version": "1.0.0",
  "orbitals": [{
    "name": "MeetOrbital",
    "entity": { "name": "Meet", "persistence": "persistent", "fields": [ { "name": "id", "type": "string", "required": true } ] },
    "auxiliaryEntities": [
      { "name": "MeetPerson", "persistence": "persistent", "fields": [
        { "name": "id", "type": "string", "required": true },
        { "name": "name", "type": "string", "required": true } ] }
    ],
    "traits": [{
      "name": "MeetList",
      "linkedEntity": "Meet",
      "stateMachine": {
        "states": [ { "name": "idle", "isInitial": true } ],
        "events": [ { "key": "LOAD" } ],
        "transitions": [ { "from": "idle", "to": "idle", "event": "LOAD", "effects": [ ["fetch", "MeetPerson", {}] ] } ]
      }
    }],
    "pages": [ { "name": "MeetPage", "path": "/meets", "traits": [ { "ref": "MeetList" } ] } ]
  }]
}"#;

fn aux_consumer(person: &str) -> String {
    format!(
        r#"{{
  "name": "test-aux-consumer",
  "version": "1.0.0",
  "orbitals": [{person}{{
    "name": "Meetings",
    "uses": [ {{ "from": "./aux-base.orb", "as": "Base" }} ],
    "entity": "Base.orbitals.MeetOrbital.entity",
    {expects}
    "traits": [],
    "reference": {{ "ref": "Base.orbitals.MeetOrbital", "entities": {{ "MeetPerson": "Person" }} }}
  }}]
}}"#,
        expects = if person.is_empty() {
            r#""expects": [ { "kind": "identity", "name": "Person", "shape": [ { "name": "id", "type": "string", "required": true }, { "name": "name", "type": "string", "required": true } ] } ],"#
        } else {
            ""
        }
    )
}

const AUX_OWNED_PERSON: &str = r#"{
    "name": "People",
    "entity": { "name": "Person", "persistence": "persistent", "identity": true, "fields": [
      { "name": "id", "type": "string", "required": true }, { "name": "name", "type": "string", "required": true } ] },
    "traits": []
  },"#;

fn inline_aux(person: &str) -> orbital_core_base::schema::OrbitalSchema {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("aux-base.orb"), AUX_BASE).expect("write base");
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, aux_consumer(person)).expect("write consumer");
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    schema
}

fn aux_names(schema: &orbital_core_base::schema::OrbitalSchema, orbital: &str) -> Vec<String> {
    schema
        .orbitals
        .iter()
        .filter(|o| o.name == orbital)
        .flat_map(|o| o.auxiliary_entities.iter().flatten())
        .filter_map(|e| match e {
            orbital_core_base::schema::EntityRef::Inline(def) => Some(def.name.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn an_aux_entity_remapped_onto_an_expected_identity_is_not_provided_here() {
    let schema = inline_aux("");
    assert!(!aux_names(&schema, "Meetings").contains(&"Person".to_string()), "{:?}", aux_names(&schema, "Meetings"));
    let codes: Vec<String> = validate_comprehensive_without_services(&schema)
        .errors
        .iter()
        .filter(|e| e.code.as_str().starts_with("ORB_S_EXPECT"))
        .map(|e| e.message.clone())
        .collect();
    assert_eq!(codes, Vec::<String>::new());
}

#[test]
fn control_an_aux_entity_remapped_onto_an_owned_entity_is_not_provided_here() {
    let schema = inline_aux(AUX_OWNED_PERSON);
    assert!(!aux_names(&schema, "Meetings").contains(&"Person".to_string()), "{:?}", aux_names(&schema, "Meetings"));
}

const STRICT_BASE: &str = r#"{
  "name": "test-strict-base",
  "version": "1.0.0",
  "orbitals": [{
    "name": "FileOrbital",
    "entity": { "name": "BaseFile", "persistence": "persistent", "fields": [
      { "name": "id", "type": "string", "required": true }, { "name": "name", "type": "string", "required": true } ] },
    "expects": [ { "kind": "entity", "name": "BaseFile", "strict": true, "shape": [ { "name": "name", "type": "string", "required": true } ] } ],
    "traits": [{
      "name": "FileList",
      "entityRebindable": true,
      "linkedEntity": "BaseFile",
      "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [ { "key": "LOAD" } ],
        "transitions": [ { "from": "idle", "to": "idle", "event": "LOAD", "effects": [ ["fetch", "BaseFile", {}] ] } ] }
    }],
    "pages": [ { "name": "FilePage", "path": "/files", "traits": [ { "ref": "FileList" } ] } ]
  }]
}"#;

fn strict_consumer(own_expects: bool) -> String {
    format!(
        r#"{{
  "name": "test-strict-consumer",
  "version": "1.0.0",
  "orbitals": [{{
    "name": "Atom",
    "uses": [ {{ "from": "./strict-base.orb", "as": "Base" }} ],
    "entity": {{ "name": "Note", "persistence": "runtime", "fields": [ {{ "name": "id", "type": "string", "required": true }} ] }},
    {expects}
    "traits": [ {{ "ref": "Base.traits.FileList", "name": "Files", "linkedEntity": "TaskFile" }} ],
    "pages": [ {{ "name": "AtomPage", "path": "/atom", "traits": [ {{ "ref": "Files" }} ] }} ]
  }}]
}}"#,
        expects = if own_expects {
            r#""expects": [ { "kind": "entity", "name": "TaskFile", "shape": [ { "name": "id", "type": "string", "required": true }, { "name": "name", "type": "string", "required": true } ] } ],"#
        } else {
            ""
        }
    )
}

fn task_file_strictness(own_expects: bool) -> Option<bool> {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("strict-base.orb"), STRICT_BASE).expect("write base");
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, strict_consumer(own_expects)).expect("write consumer");
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    schema.orbitals[0].expects.iter().flatten().find_map(|e| match e {
        orbital_core_base::schema::ExpectDeclaration::Entity { name, strict, .. } if name == "TaskFile" => Some(*strict),
        _ => None,
    })
}

#[test]
fn an_obligation_carried_onto_an_entity_the_consumer_expects_stays_deferred() {
    assert_eq!(task_file_strictness(true), Some(false));
}

#[test]
fn control_an_obligation_carried_onto_an_unexpected_entity_stays_strict() {
    assert_eq!(task_file_strictness(false), Some(true));
}

fn dotted_field_program(project_owned: bool) -> String {
    let project = if project_owned {
        r#""auxiliaryEntities": [ { "name": "Project", "persistence": "persistent", "fields": [
          { "name": "id", "type": "string", "required": true }, { "name": "name", "type": "string", "required": true } ] } ],"#
    } else {
        r#""expects": [ { "kind": "entity", "name": "Project", "shape": [
          { "name": "id", "type": "string", "required": true }, { "name": "name", "type": "string", "required": true } ] } ],"#
    };
    format!(
        r#"{{
  "name": "test-dotted-field",
  "version": "1.0.0",
  "orbitals": [{{
    "name": "Schedule",
    "entity": {{ "name": "Item", "persistence": "persistent", "fields": [
      {{ "name": "id", "type": "string", "required": true }},
      {{ "name": "projectId", "type": "relation", "relation": {{ "entity": "Project", "cardinality": "one" }} }} ] }},
    {project}
    "traits": [{{
      "name": "ItemView",
      "linkedEntity": "Item",
      "config": {{ "groupField": {{ "type": "field", "record": "@entity", "items": {{ "type": "string" }}, "default": "project.name" }} }},
      "stateMachine": {{
        "states": [ {{ "name": "idle", "isInitial": true }} ],
        "events": [ {{ "key": "LOAD" }} ],
        "transitions": [ {{ "from": "idle", "to": "idle", "event": "LOAD", "effects": [ ["fetch", "Item", {{ "include": ["projectId"] }}] ] }} ]
      }}
    }}],
    "pages": [ {{ "name": "SchedulePage", "path": "/schedule", "traits": [ {{ "ref": "ItemView" }} ] }} ]
  }}]
}}"#
    )
}

fn dotted_field_unknown(project_owned: bool) -> Vec<String> {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let path = dir.path().join("schedule.orb");
    std::fs::write(&path, dotted_field_program(project_owned)).expect("write program");
    let mut schema = parse_file(&path).expect("program parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    validate_comprehensive_without_services(&schema)
        .errors
        .iter()
        .filter(|e| e.code.as_str() == "ORB_CONFIG_FIELD_REF_UNKNOWN")
        .map(|e| e.message.clone())
        .collect()
}

#[test]
fn a_dotted_field_reads_through_a_relation_to_an_expected_entity() {
    assert_eq!(dotted_field_unknown(false), Vec::<String>::new());
}

#[test]
fn control_a_dotted_field_reads_through_a_relation_to_an_owned_entity() {
    assert_eq!(dotted_field_unknown(true), Vec::<String>::new());
}

const TRAVEL_BASE: &str = r#"{
  "name": "test-travel-base",
  "version": "1.0.0",
  "orbitals": [{
    "name": "FileOrbital",
    "entity": { "name": "BaseFile", "persistence": "persistent", "fields": [ { "name": "id", "type": "string", "required": true } ] },
    "auxiliaryEntities": [ { "name": "Task", "persistence": "persistent", "fields": [
      { "name": "id", "type": "string", "required": true }, { "name": "title", "type": "string", "required": true } ] } ],
    "traits": [{
      "name": "FileList",
      "entityRebindable": true,
      "linkedEntity": "BaseFile",
      "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [ { "key": "LOAD" } ],
        "transitions": [ { "from": "idle", "to": "idle", "event": "LOAD", "effects": [ ["fetch", "Task", {}] ] } ] }
    }],
    "pages": [ { "name": "FilePage", "path": "/files", "traits": [ { "ref": "FileList" } ] } ]
  }]
}"#;

fn travel_consumer(expects_task: bool) -> String {
    let task = if expects_task {
        r#", { "kind": "entity", "name": "Task", "shape": [ { "name": "id", "type": "string", "required": true }, { "name": "title", "type": "string", "required": true }, { "name": "clientReview", "type": "string" } ] }"#
    } else {
        ""
    };
    format!(
        r#"{{
  "name": "test-travel-consumer",
  "version": "1.0.0",
  "orbitals": [{{
    "name": "Atom",
    "uses": [ {{ "from": "./travel-base.orb", "as": "Base" }} ],
    "entity": {{ "name": "Note", "persistence": "runtime", "fields": [ {{ "name": "id", "type": "string", "required": true }} ] }},
    "expects": [ {{ "kind": "entity", "name": "TaskFile", "shape": [ {{ "name": "id", "type": "string", "required": true }} ] }}{task} ],
    "traits": [ {{ "ref": "Base.traits.FileList", "name": "Files", "linkedEntity": "TaskFile" }} ],
    "pages": [ {{ "name": "AtomPage", "path": "/atom", "traits": [ {{ "ref": "Files" }} ] }} ]
  }}]
}}"#
    )
}

fn travelled(expects_task: bool) -> Vec<String> {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("travel-base.orb"), TRAVEL_BASE).expect("write base");
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, travel_consumer(expects_task)).expect("write consumer");
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    aux_names(&schema, "Atom")
}

#[test]
fn a_source_entity_the_consumer_expects_does_not_travel() {
    assert!(!travelled(true).contains(&"Task".to_string()), "{:?}", travelled(true));
}

#[test]
fn control_a_source_entity_the_consumer_does_not_expect_travels() {
    assert!(travelled(false).contains(&"Task".to_string()), "{:?}", travelled(false));
}

const PULL_BASE: &str = r#"{
  "name": "test-pull-base",
  "version": "1.0.0",
  "orbitals": [{
    "name": "DetailOrbital",
    "entity": { "name": "Task", "persistence": "persistent", "fields": [
      { "name": "id", "type": "string", "required": true }, { "name": "title", "type": "string", "required": true } ] },
    "auxiliaryEntities": [ { "name": "Panel", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] } ],
    "traits": [
      {
        "name": "Detail",
        "entityRebindable": true,
        "linkedEntity": "Panel",
        "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [ { "key": "LOAD" } ],
          "transitions": [ { "from": "idle", "to": "idle", "event": "LOAD", "effects": [
            ["render-ui", "main", { "type": "stack", "children": ["@trait.Subtasks"] }] ] } ] }
      },
      {
        "name": "Subtasks",
        "linkedEntity": "Task",
        "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [ { "key": "LOAD" } ],
          "transitions": [ { "from": "idle", "to": "idle", "event": "LOAD", "effects": [ ["fetch", "Task", {}] ] } ] }
      }
    ],
    "pages": [ { "name": "DetailPage", "path": "/detail", "traits": [ { "ref": "Detail" } ] } ]
  }]
}"#;

fn pulled(expects_task: bool) -> Vec<String> {
    aux_names(&pulled_schema(expects_task), "Atom")
}

fn pulled_schema(expects_task: bool) -> orbital_core_base::schema::OrbitalSchema {
    let expects = if expects_task {
        r#""expects": [ { "kind": "entity", "name": "Task", "shape": [ { "name": "id", "type": "string", "required": true }, { "name": "title", "type": "string", "required": true } ] } ],"#
    } else {
        ""
    };
    let consumer = format!(
        r#"{{
  "name": "test-pull-consumer",
  "version": "1.0.0",
  "orbitals": [{{
    "name": "Atom",
    "uses": [ {{ "from": "./pull-base.orb", "as": "Base" }} ],
    "entity": {{ "name": "Note", "persistence": "runtime", "fields": [ {{ "name": "id", "type": "string", "required": true }} ] }},
    {expects}
    "traits": [ {{ "ref": "Base.traits.Detail", "name": "View" }} ],
    "pages": [ {{ "name": "AtomPage", "path": "/atom", "traits": [ {{ "ref": "View" }} ] }} ]
  }}]
}}"#
    );
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("pull-base.orb"), PULL_BASE).expect("write base");
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, consumer).expect("write consumer");
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    schema
}

fn task_ref_ids(expects_task: bool) -> Vec<String> {
    pulled_schema(expects_task).orbitals[0]
        .traits
        .iter()
        .filter_map(|t| match t {
            orbital_core_base::schema::TraitReference::Inline(td) => td.entity_ref_ids.as_ref()?.get("Task").map(|id| format!("{}={id}", td.name)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_trait_keeps_no_id_for_an_entity_its_orbital_expects() {
    assert_eq!(task_ref_ids(true), Vec::<String>::new());
}

#[test]
fn control_a_trait_keeps_the_id_of_an_entity_its_orbital_holds() {
    assert!(!task_ref_ids(false).is_empty());
}

#[test]
fn a_sibling_pulled_entity_the_consumer_expects_is_not_registered() {
    assert!(!pulled(true).contains(&"Task".to_string()), "{:?}", pulled(true));
}

#[test]
fn control_a_sibling_pulled_entity_the_consumer_does_not_expect_is_registered() {
    assert!(pulled(false).contains(&"Task".to_string()), "{:?}", pulled(false));
}

const RECORDS_SPEC: &str = r#"{
  "name": "test-records-spec",
  "version": "1.0.0",
  "orbitals": [{
    "name": "Records",
    "expects": [ { "kind": "entity", "name": "Task", "strict": true, "shape": [
      { "name": "id", "type": "string", "required": true },
      { "name": "title", "type": "string", "required": true },
      { "name": "clientReview", "type": "string" } ] } ],
    "spec": true,
    "entity": { "name": "Records", "fields": [] },
    "traits": []
  }]
}"#;

fn spec_task(borrows_task: bool) -> Option<(bool, Vec<String>)> {
    let own = if borrows_task {
        r#""expects": [ { "kind": "entity", "name": "Task", "shape": [ { "name": "id", "type": "string", "required": true } ] } ],"#
    } else {
        ""
    };
    let consumer = format!(
        r#"{{
  "name": "test-spec-consumer",
  "version": "1.0.0",
  "orbitals": [{{
    "name": "Atom",
    "uses": [ {{ "from": "./records.orb", "as": "Records" }} ],
    "entity": {{ "name": "Note", "persistence": "runtime", "fields": [ {{ "name": "id", "type": "string", "required": true }} ] }},
    {own}
    "traits": [],
    "pages": []
  }}]
}}"#
    );
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("records.orb"), RECORDS_SPEC).expect("write spec");
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, consumer).expect("write consumer");
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    schema.orbitals[0].expects.iter().flatten().find_map(|e| match e {
        orbital_core_base::schema::ExpectDeclaration::Entity { name, strict, shape, .. } if name == "Task" => Some((
            *strict,
            shape.iter().flatten().filter_map(|f| f.name.clone()).collect(),
        )),
        _ => None,
    })
}

#[test]
fn a_spec_shape_bound_onto_an_entity_the_orbital_borrows_stays_deferred() {
    assert_eq!(
        spec_task(true),
        Some((false, vec!["id".to_string(), "title".to_string(), "clientReview".to_string()]))
    );
}

#[test]
fn control_a_spec_obligation_the_orbital_does_not_borrow_stays_strict() {
    assert_eq!(spec_task(false).map(|(strict, _)| strict), Some(true));
}

fn member_identity_strictness(own_expects: bool) -> Option<bool> {
    let base = STRICT_BASE.replace(
        r#""expects": [ "#,
        r#""expects": [ { "kind": "identity", "name": "Member", "strict": true, "shape": [ { "name": "id", "type": "string", "required": true } ] }, "#,
    );
    let consumer = strict_consumer(false).replacen(
        r#""traits": [ {"#,
        if own_expects {
            r#""expects": [ { "kind": "identity", "name": "Member", "shape": [ { "name": "id", "type": "string", "required": true } ] } ],
    "traits": [ {"#
        } else {
            r#""traits": [ {"#
        },
        1,
    );
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("strict-base.orb"), base).expect("write base");
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, consumer).expect("write consumer");
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    schema.orbitals[0].expects.iter().flatten().find_map(|e| match e {
        orbital_core_base::schema::ExpectDeclaration::Identity { name: Some(name), strict, .. } if name == "Member" => {
            Some(*strict)
        }
        _ => None,
    })
}

#[test]
fn an_identity_obligation_carried_onto_an_identity_the_consumer_expects_stays_deferred() {
    assert_eq!(member_identity_strictness(true), Some(false));
}

#[test]
fn control_an_identity_obligation_the_consumer_does_not_expect_stays_strict() {
    assert_eq!(member_identity_strictness(false), Some(true));
}

const ROWS_ATOM: &str = r#"{
  "name": "rows-atom",
  "version": "1.0.0",
  "orbitals": [{
    "name": "RowsOrbital",
    "entity": { "name": "Item", "persistence": "runtime", "fields": [
      { "name": "id", "type": "string", "required": true },
      { "name": "name", "type": "string" } ] },
    "traits": [{
      "name": "Browse",
      "linkedEntity": "Item",
      "stateMachine": {
        "states": [ { "name": "idle", "isInitial": true } ],
        "events": [ { "key": "INIT" }, { "key": "Loaded", "payloadSchema": [
          { "name": "data", "type": "[Item]", "items": { "name": "", "type": "Item" } } ] } ],
        "transitions": [
          { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["fetch", "Item", { "emit": { "success": "Loaded" } }] ] },
          { "from": "idle", "to": "idle", "event": "Loaded", "effects": [] } ]
      }
    }],
    "pages": []
  }]
}"#;

/// The `Loaded` payload's row type (`type`, `items.type`) after `Browse` is rebound onto Task.
fn rebound_rows(borrows_task: bool) -> (String, Option<String>) {
    let task = if borrows_task {
        r#""expects": [ { "kind": "entity", "name": "Task", "shape": [ { "name": "id", "type": "string", "required": true }, { "name": "title", "type": "string" } ] } ],
    "entity": { "name": "Holder", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },"#
    } else {
        r#""entity": { "name": "Task", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true }, { "name": "title", "type": "string" } ] },"#
    };
    let consumer = format!(
        r#"{{
  "name": "rows-consumer",
  "version": "1.0.0",
  "orbitals": [{{
    "name": "Consumer",
    "uses": [ {{ "from": "./rows.orb", "as": "Rows" }} ],
    {task}
    "traits": [ {{ "ref": "Rows.traits.Browse", "name": "TaskRows", "linkedEntity": "Task" }} ],
    "pages": []
  }}]
}}"#
    );
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("rows.orb"), ROWS_ATOM).expect("write atom");
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, consumer).expect("write consumer");
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    let td = schema.orbitals[0]
        .traits
        .iter()
        .find_map(|t| match t {
            orbital_core_base::schema::TraitReference::Inline(td) if td.name == "TaskRows" => Some(td.clone()),
            _ => None,
        })
        .expect("TaskRows inlined");
    let field = td
        .state_machine
        .events
        .iter()
        .flatten()
        .find(|e| e.key == "Loaded")
        .and_then(|e| e.payload_schema.as_ref())
        .and_then(|s| s.iter().find(|f| f.name == "data"))
        .cloned()
        .expect("Loaded.data");
    (field.field_type.clone(), field.items.as_ref().map(|i| i.field_type.clone()))
}

#[test]
fn rows_rebound_onto_a_borrowed_record_name_that_record() {
    assert_eq!(rebound_rows(true), ("[Task]".to_string(), Some("Task".to_string())));
}

#[test]
fn control_rows_rebound_onto_an_owned_record_name_that_record() {
    assert_eq!(rebound_rows(false), ("[Task]".to_string(), Some("Task".to_string())));
}

/// The `Loaded` row fields after `Browse` is rebound onto Task, when the atom lowered its rows as `[object]` tagged
/// `Item` with Item's fields copied inline (the shape `.lolo` lowering gives a record-typed payload).
fn rebound_row_fields(borrows_task: bool) -> (Option<String>, Vec<String>) {
    let atom = ROWS_ATOM.replace(
        r#"{ "name": "data", "type": "[Item]", "items": { "name": "", "type": "Item" } }"#,
        r#"{ "name": "data", "type": "[object]", "entity": "Item", "properties": [ { "name": "id", "type": "string", "required": true }, { "name": "name", "type": "string" } ], "items": { "name": "", "type": "Item" } }"#,
    );
    assert_ne!(atom, ROWS_ATOM, "fixture payload replaced");
    let task = if borrows_task {
        r#""expects": [ { "kind": "entity", "name": "Task", "shape": [ { "name": "id", "type": "string", "required": true }, { "name": "title", "type": "string" } ] } ],
    "entity": { "name": "Holder", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },"#
    } else {
        r#""entity": { "name": "Task", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true }, { "name": "title", "type": "string" } ] },"#
    };
    let consumer = format!(
        r#"{{
  "name": "rows-consumer",
  "version": "1.0.0",
  "orbitals": [{{
    "name": "Consumer",
    "uses": [ {{ "from": "./rows.orb", "as": "Rows" }} ],
    {task}
    "traits": [ {{ "ref": "Rows.traits.Browse", "name": "TaskRows", "linkedEntity": "Task" }} ],
    "pages": []
  }}]
}}"#
    );
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("rows.orb"), atom).expect("write atom");
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, consumer).expect("write consumer");
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    let field = schema.orbitals[0]
        .traits
        .iter()
        .find_map(|t| match t {
            orbital_core_base::schema::TraitReference::Inline(td) if td.name == "TaskRows" => td
                .state_machine
                .events
                .iter()
                .flatten()
                .find(|e| e.key == "Loaded")
                .and_then(|e| e.payload_schema.as_ref())
                .and_then(|s| s.iter().find(|f| f.name == "data"))
                .cloned(),
            _ => None,
        })
        .expect("TaskRows.Loaded.data");
    (field.entity.as_ref().map(|e| e.to_string()), field.properties.iter().flatten().map(|p| p.name.clone()).collect())
}

#[test]
fn rows_rebound_onto_a_borrowed_record_carry_its_declared_fields() {
    assert_eq!(rebound_row_fields(true), (Some("Task".to_string()), vec!["id".to_string(), "title".to_string()]));
}

#[test]
fn control_rows_rebound_onto_an_owned_record_carry_its_fields() {
    assert_eq!(rebound_row_fields(false), (Some("Task".to_string()), vec!["id".to_string(), "title".to_string()]));
}
