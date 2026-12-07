//! G-ORBITAL-COMPILER-020: a `retype` of an inherited field keeps the upstream default unless it states one.

use orbital_compiler::phases::inline::{inline_schema, InlineConfig};
use orbital_compiler::phases::parse::parse_file;
use orbital_core_base::schema::{EntityRef, OrbitalSchema, SExpression};

const UPSTREAM: &str = r#"{
  "name": "test-retype-default-upstream",
  "version": "1.0.0",
  "orbitals": [{
    "name": "NoteOrbital",
    "entity": {
      "name": "Note",
      "persistence": "persistent",
      "fields": [
        { "name": "id", "type": "string", "required": true },
        { "name": "senderName", "type": "string", "default": "" }
      ]
    },
    "traits": [{
      "name": "NoteView",
      "linkedEntity": "Note",
      "stateMachine": {
        "states": [ { "name": "idle", "isInitial": true } ],
        "events": [ { "key": "INIT" } ],
        "transitions": [
          { "from": "idle", "to": "idle", "event": "INIT",
            "effects": [ ["render-ui", "main", { "type": "typography", "content": "@entity.senderName" }] ] }
        ]
      }
    }],
    "pages": [ { "name": "NotePage", "path": "/notes", "traits": [ { "ref": "NoteView" } ] } ]
  }]
}"#;

fn consumer(retype: &str) -> String {
    format!(
        r#"{{
  "name": "test-retype-default-consumer",
  "version": "1.0.0",
  "orbitals": [{{
    "name": "Notes",
    "uses": [ {{ "from": "./upstream.orb", "as": "Up" }} ],
    "entity": "Up.orbitals.NoteOrbital.entity",
    "traits": [],
    "pages": [],
    "reference": {{ "ref": "Up.orbitals.NoteOrbital", "entity": "Note", "entities": {{}}, "retype": [ {retype} ] }}
  }}]
}}"#
    )
}

fn inline(retype: &str) -> OrbitalSchema {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("upstream.orb"), UPSTREAM).expect("write upstream");
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, consumer(retype)).expect("write consumer");
    let mut schema = parse_file(&path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline succeeds");
    schema
}

fn default_of(schema: &OrbitalSchema, field: &str) -> Option<SExpression> {
    let EntityRef::Inline(entity) = &schema.orbitals[0].entity else {
        panic!("expected an inline entity");
    };
    entity
        .fields
        .iter()
        .find(|f| f.name.as_deref() == Some(field))
        .unwrap_or_else(|| panic!("field {field} missing"))
        .default
        .clone()
}

fn text(default: Option<SExpression>) -> String {
    match default {
        Some(SExpression::String(s)) => s.clone().into_inner(),
        other => panic!("expected a string default, got {other:?}"),
    }
}

#[test]
fn a_retype_that_states_no_default_keeps_the_upstream_one() {
    let schema = inline(r#"{ "name": "senderName", "type": "string", "mock": "Ana" }"#);
    assert_eq!(text(default_of(&schema, "senderName")), "");
}

#[test]
fn control_a_retype_that_states_a_default_replaces_it() {
    let schema = inline(r#"{ "name": "senderName", "type": "string", "default": "anon" }"#);
    assert_eq!(text(default_of(&schema, "senderName")), "anon");
}
