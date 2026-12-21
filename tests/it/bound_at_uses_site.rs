//! A deferred use is bound at the uses site, then links to the same trait the copy would: entity, field and event
//! renames all run through the one base rename routine.

use orbital_core_base::schema::{OrbitalSchema, TraitReference};
use orbital_core_eval::link::{link, linked};

fn upstream(trait_extra: &str, effect: &str) -> String {
    format!(
        r#"{{ "name": "up", "version": "1.0.0", "orbitals": [{{
  "name": "DocOrbital",
  "entity": {{ "name": "Doc", "persistence": "runtime", "fields": [{{ "name": "id", "type": "string", "required": true }}, {{ "name": "status", "type": "string" }}] }},
  "traits": [{{ "name": "DocView", "linkedEntity": "Doc" {trait_extra},
    "stateMachine": {{ "states": [{{ "name": "idle", "isInitial": true }}], "events": [{{ "key": "OPEN" }}, {{ "key": "PING" }}],
      "transitions": [{{ "from": "idle", "to": "idle", "event": "OPEN", "effects": [{effect}] }}] }} }}],
  "pages": [{{ "name": "DocPage", "path": "/docs", "traits": [{{ "ref": "DocView" }}] }}] }}] }}"#
    )
}

fn compile(upstream_orb: &str, ref_extra: &str, copies: usize) -> (OrbitalSchema, OrbitalSchema) {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("upstream.orb"), upstream_orb).unwrap();
    let mid = format!(
        r#"{{ "name": "mid", "version": "1.0.0", "orbitals": [{{ "name": "Mid", "uses": [{{ "from": "./upstream.orb", "as": "Up" }}],
      "entity": {{ "name": "Note", "persistence": "runtime", "fields": [{{ "name": "id", "type": "string", "required": true }}, {{ "name": "state", "type": "string" }}] }},
      "traits": [{{ "ref": "Up.traits.DocView", "name": "NoteView", "linkedEntity": "Note" {ref_extra} }}],
      "pages": [{{ "name": "NotePage", "path": "/notes", "traits": [{{ "ref": "NoteView" }}] }}] }}] }}"#
    );
    std::fs::write(dir.path().join("mid.orb"), mid).unwrap();
    let path = dir.path().join("consumer.orb");
    let consumer_import = |name: &str| {
        format!(
            r#"{{ "name": "{name}", "uses": [{{ "from": "./mid.orb", "as": "M" }}],
              "entity": "M.orbitals.Mid.entity", "traits": [],
              "reference": {{ "ref": "M.orbitals.Mid" }} }}"#
        )
    };
    let orbitals = (0..copies).map(|i| consumer_import(&format!("Use{i}"))).collect::<Vec<_>>().join(",");
    std::fs::write(&path, format!(r#"{{ "name": "c", "version": "1.0.0", "orbitals": [{orbitals}] }}"#)).unwrap();
    let mut schema = orbital_compiler::phases::parse::parse_file(&path).expect("parses");
    orbital_compiler::phases::inline_schema(&mut schema, &orbital_compiler::phases::InlineConfig::default(), Some(&path)).expect("inlines");
    let mut resolved = schema.clone();
    link(&mut resolved).expect("links");
    (schema, resolved)
}

fn bound_count(schema: &OrbitalSchema) -> usize {
    schema.orbitals.iter().flat_map(|o| &o.traits).filter(|t| matches!(t, TraitReference::Bound { .. })).count()
}

fn linked_traits_json(schema: &OrbitalSchema) -> Vec<String> {
    schema
        .orbitals
        .iter()
        .flat_map(|o| &o.traits)
        .filter_map(linked)
        .map(|def| serde_json::to_string(&*def).expect("trait serializes"))
        .collect()
}

const TYPOGRAPHY: &str = r#"["render-ui", "main", { "type": "typography", "content": "x" }]"#;

#[test]
fn a_field_rename_reaches_a_listen_guard() {
    let listens = r#", "listens": [{ "event": "PING", "triggers": "OPEN", "guard": ["=", "@entity.status", "open"] }]"#;
    let (_, resolved) = compile(&upstream(listens, TYPOGRAPHY), r#", "fields": { "status": "state" }"#, 1);
    let traits = linked_traits_json(&resolved);
    assert!(!traits.is_empty());
    for json in traits {
        assert!(json.contains("@entity.state") && !json.contains("@entity.status"), "{json}");
    }
}

