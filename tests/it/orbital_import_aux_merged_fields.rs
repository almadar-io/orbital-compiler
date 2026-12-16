//! G-ORBITAL-COMPILER-031: the root program drops a merged field (`mergedFrom`)
//! no trait of the whole program references, here an auxiliary entity's field
//! only an omitted trait read; a field another orbital of the root reads stays.

use orbital_compiler::phases::inline::{inline_schema, InlineConfig};
use orbital_compiler::phases::parse::parse_file;
use orbital_core_base::schema::{EntityRef, OrbitalSchema};

const UPSTREAM: &str = r#"{
  "name": "test-aux-merged-upstream",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "ClassOrbital",
      "entity": {
        "name": "Klass",
        "persistence": "persistent",
        "fields": [ { "name": "id", "type": "string", "required": true } ]
      },
      "auxiliaryEntities": [
        {
          "name": "Session",
          "persistence": "persistent",
          "fields": [
            { "name": "id", "type": "string", "required": true },
            { "name": "title", "type": "string" },
            { "name": "formRow", "type": "string", "mergedFrom": "ModalRecord" },
            { "name": "keptNote", "type": "string", "mergedFrom": "SessionRules" }
          ]
        }
      ],
      "traits": [
        {
          "name": "KlassHome",
          "linkedEntity": "Klass",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "INIT" } ],
            "transitions": [ { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["fetch", "Klass"] ] } ]
          }
        },
        {
          "name": "SessionCreateModel",
          "linkedEntity": "Session",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "OPEN" } ],
            "transitions": [ { "from": "idle", "to": "idle", "event": "OPEN", "effects": [ ["set", "@entity.formRow", "x"] ] } ]
          }
        },
        {
          "name": "SessionRules",
          "linkedEntity": "Session",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "NOTE" } ],
            "transitions": [ { "from": "idle", "to": "idle", "event": "NOTE", "effects": [ ["set", "@entity.keptNote", "y"] ] } ]
          }
        }
      ],
      "pages": [
        { "name": "KlassPage", "path": "/classes", "traits": [ { "ref": "KlassHome" }, { "ref": "SessionCreateModel" }, { "ref": "SessionRules" } ] }
      ]
    }
  ]
}"#;

fn consumer(omit: &str) -> String {
    consumer_with(omit, "")
}

fn consumer_with(omit: &str, reader: &str) -> String {
    format!(
        r#"{{
  "name": "test-aux-merged-consumer",
  "version": "1.0.0",
  "orbitals": [
    {{
      "name": "Classes",
      "uses": [ {{ "from": "./upstream.orb", "as": "Up" }} ],
      "entity": "Up.orbitals.ClassOrbital.entity",
      "traits": [{reader}],
      "reference": {{
        "ref": "Up.orbitals.ClassOrbital",
        "entity": "Klass",
        "omit": [{omit}]
      }}
    }}
  ]
}}"#
    )
}

fn inline(omit: &str) -> OrbitalSchema {
    inline_with(omit, "")
}

fn inline_with(omit: &str, reader: &str) -> OrbitalSchema {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("upstream.orb"), UPSTREAM).expect("write upstream");
    let consumer_path = dir.path().join("consumer.orb");
    std::fs::write(&consumer_path, consumer_with(omit, reader)).expect("write consumer");
    let mut schema = parse_file(&consumer_path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&consumer_path))
        .expect("inline succeeds");
    schema
}

fn session_fields(schema: &OrbitalSchema) -> Vec<String> {
    let aux = schema.orbitals[0]
        .auxiliary_entities
        .as_ref()
        .expect("the import carries its auxiliary entity");
    aux.iter()
        .find_map(|e| match e {
            EntityRef::Inline(ed) if ed.name.ends_with("Session") => {
                Some(ed.fields.iter().filter_map(|f| f.name.clone()).collect())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("no Session auxiliary entity: {aux:?}"))
}

#[test]
fn g_orbital_compiler_031_an_auxiliary_entitys_merged_field_leaves_with_the_omitted_trait() {
    let fields = session_fields(&inline(r#""SessionCreateModel""#));
    assert!(!fields.contains(&"formRow".to_string()), "{fields:?}");
    assert!(fields.contains(&"keptNote".to_string()), "a merged field a kept trait writes stays: {fields:?}");
    assert!(fields.contains(&"title".to_string()), "an authored field is never dropped: {fields:?}");
}

#[test]
fn g_orbital_compiler_031_control_without_the_omit_the_auxiliary_merged_fields_stay() {
    let fields = session_fields(&inline(""));
    assert!(fields.contains(&"formRow".to_string()), "{fields:?}");
    assert!(fields.contains(&"keptNote".to_string()), "{fields:?}");
}

#[test]
fn g_orbital_compiler_031_a_merged_field_another_orbital_reads_stays() {
    let reader = r#"{ "name": "SessionReader", "linkedEntity": "ClassesSession",
        "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [ { "key": "READ" } ],
          "transitions": [ { "from": "idle", "to": "idle", "event": "READ", "effects": [ ["set", "@entity.formRow", "z"] ] } ] } }"#;
    let fields = session_fields(&inline_with(r#""SessionCreateModel""#, reader));
    assert!(fields.contains(&"formRow".to_string()), "{fields:?}");
}
