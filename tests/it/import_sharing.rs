//! Two imports that specialize one atom's trait the same way hold its expressions as one allocation: an import's
//! inlined orbitals are interned before the program keeps them, so a program of many atoms over one shared input does
//! not hold a copy of that input per atom.

use orbital_compiler::phases::inline::{inline_schema, InlineConfig};
use orbital_compiler::phases::parse::parse_file;
use orbital_core_base::schema::{OrbitalSchema, SExpression, TraitReference};
use std::path::Path;

const BASE: &str = r#"{
  "name": "share-base",
  "version": "1.0.0",
  "orbitals": [{
    "name": "BaseOrbital",
    "entity": { "name": "Panel", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true }, { "name": "title", "type": "string" } ] },
    "traits": [{
      "name": "PanelView",
      "linkedEntity": "Panel",
      "config": { "heading": { "type": "string", "default": "A heading" } },
      "stateMachine": {
        "states": [ { "name": "idle", "isInitial": true } ],
        "events": [],
        "transitions": [{
          "from": "idle", "to": "idle", "event": "INIT",
          "effects": [
            ["render-ui", "main", { "type": "stack", "direction": "vertical", "gap": "md", "children": [
              { "type": "typography", "variant": "h2", "content": "@config.heading" },
              { "type": "typography", "variant": "caption", "content": "@entity.title" },
              { "type": "typography", "variant": "body", "content": "A panel body that every importer renders the same way" }
            ] }]
          ]
        }]
      }
    }]
  }]
}"#;

fn middle(name: &str, trait_name: &str) -> String {
    middle_heading(name, trait_name, "Every importer sets this heading")
}

fn middle_heading(name: &str, trait_name: &str, heading: &str) -> String {
    format!(
        r#"{{
  "name": "share-{name}",
  "version": "1.0.0",
  "orbitals": [{{
    "name": "{name}Orbital",
    "uses": [ {{ "from": "./base.orb", "as": "Base" }} ],
    "entity": {{ "name": "{name}Panel", "persistence": "runtime", "fields": [ {{ "name": "id", "type": "string", "required": true }}, {{ "name": "title", "type": "string" }} ] }},
    "traits": [ {{ "ref": "Base.traits.PanelView", "name": "{trait_name}", "linkedEntity": "{name}Panel", "config": {{ "heading": {{ "type": "string", "default": "{heading}" }} }} }} ]
  }}]
}}"#
    )
}

const CONSUMER: &str = r#"{
  "name": "share-consumer",
  "version": "1.0.0",
  "orbitals": [{
    "name": "ConsumerOrbital",
    "uses": [ { "from": "./left.orb", "as": "Left" }, { "from": "./right.orb", "as": "Right" } ],
    "entity": { "name": "Board", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true }, { "name": "title", "type": "string" } ] },
    "traits": [
      { "ref": "Left.traits.LeftView", "name": "LeftBoard", "linkedEntity": "Board" },
      { "ref": "Right.traits.RightView", "name": "RightBoard", "linkedEntity": "Board" }
    ]
  }]
}"#;

fn inlined(dir: &Path) -> OrbitalSchema {
    inlined_with(dir, middle("Right", "RightView"))
}

fn inlined_with(dir: &Path, right: String) -> OrbitalSchema {
    std::fs::write(dir.join("base.orb"), BASE).expect("write base");
    std::fs::write(dir.join("left.orb"), middle("Left", "LeftView")).expect("write left");
    std::fs::write(dir.join("right.orb"), right).expect("write right");
    let consumer = dir.join("consumer.orb");
    std::fs::write(&consumer, CONSUMER).expect("write consumer");
    let mut schema = parse_file(&consumer).expect("parse");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&consumer)).expect("inline");
    schema
}

fn render_tree(schema: &OrbitalSchema, trait_name: &str) -> SExpression {
    let td = schema.orbitals[0]
        .traits
        .iter()
        .find_map(|t| match t {
            TraitReference::Inline(td) if td.name == trait_name => Some(td),
            _ => None,
        })
        .unwrap_or_else(|| panic!("trait {trait_name}"));
    let effects = td.state_machine.transitions[0].effects.as_ref().expect("effects");
    let SExpression::Array(render) = &effects[0] else { panic!("render-ui") };
    render[2].clone()
}

#[test]
fn two_imports_specializing_one_trait_alike_hold_its_render_tree_once() {
    let dir = tempfile::tempdir().expect("tmp");
    let schema = inlined(dir.path());
    let (left, right) = (render_tree(&schema, "LeftBoard"), render_tree(&schema, "RightBoard"));
    assert_eq!(left, right, "control: the two imports render the same tree");
    let (SExpression::Object(left), SExpression::Object(right)) = (&left, &right) else { panic!("render trees") };
    assert!(orbital_core_base::value::Shared::ptr_eq(left, right), "one allocation for the two equal trees");
}


#[test]
fn control_imports_that_specialize_a_trait_differently_keep_their_own_trees() {
    let dir = tempfile::tempdir().expect("tmp");
    let schema = inlined_with(dir.path(), middle_heading("Right", "RightView", "Another heading"));
    let (left, right) = (render_tree(&schema, "LeftBoard"), render_tree(&schema, "RightBoard"));
    assert_ne!(left, right);
    let (SExpression::Object(lt), SExpression::Object(rt)) = (&left, &right) else { panic!("render trees") };
    assert!(!orbital_core_base::value::Shared::ptr_eq(lt, rt));
    let (Some(SExpression::Array(lc)), Some(SExpression::Array(rc))) = (lt.get("children"), rt.get("children")) else { panic!("children") };
    let (SExpression::Object(lb), SExpression::Object(rb)) = (&lc[2], &rc[2]) else { panic!("body") };
    assert!(orbital_core_base::value::Shared::ptr_eq(lb, rb), "the equal body line is still one allocation");
}

fn forwarding_importer(name: &str, orbital: &str, knob_default: &str) -> String {
    format!(
        r#"{{ "name": "{name}", "version": "1.0.0",
          "config": {{ "j": {{ "type": "string", "default": "{knob_default}" }} }},
          "orbitals": [{{
            "name": "{orbital}",
            "uses": [{{ "from": "./up.orb", "as": "Up", "config": {{ "label": {{ "type": "string", "default": "@config.j" }} }} }}],
            "entity": "Up.orbitals.DocOrbital.entity", "traits": [],
            "reference": {{ "ref": "Up.orbitals.DocOrbital" }}
          }}] }}"#
    )
}

#[test]
fn two_importers_forwarding_different_values_of_one_knob_each_keep_their_own() {
    let up = r#"{ "name": "up", "version": "1.0.0",
      "config": { "label": { "type": "string", "default": "base" } },
      "orbitals": [{
        "name": "DocOrbital",
        "entity": { "name": "Doc", "persistence": "persistent", "collection": "docs", "fields": [ { "name": "id", "type": "string", "required": true } ] },
        "traits": [{ "name": "DocView", "linkedEntity": "Doc",
          "config": { "title": { "type": "string", "default": "@config.label" } },
          "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ], "events": [ { "key": "OPEN" } ],
            "transitions": [ { "from": "idle", "to": "idle", "event": "OPEN", "effects": [ ["render-ui", "main", { "type": "stat-card", "label": "@config.title" }] ] } ] } }],
        "pages": [ { "name": "DocPage", "path": "/docs", "traits": [ { "ref": "DocView" } ] } ]
      }] }"#;
    let main = r#"{ "name": "main", "version": "1.0.0", "orbitals": [
      { "name": "AUser", "uses": [ { "from": "./a.orb", "as": "AF" } ], "entity": "AF.orbitals.AOrbital.entity", "traits": [], "reference": { "ref": "AF.orbitals.AOrbital" } },
      { "name": "BUser", "uses": [ { "from": "./b.orb", "as": "BF" } ], "entity": "BF.orbitals.BOrbital.entity", "traits": [], "reference": { "ref": "BF.orbitals.BOrbital" } }
    ] }"#;
    let dir = tempfile::tempdir().expect("tmp");
    std::fs::write(dir.path().join("up.orb"), up).unwrap();
    std::fs::write(dir.path().join("a.orb"), forwarding_importer("a", "AOrbital", "red")).unwrap();
    std::fs::write(dir.path().join("b.orb"), forwarding_importer("b", "BOrbital", "blue")).unwrap();
    let path = dir.path().join("main.orb");
    std::fs::write(&path, main).unwrap();
    let mut schema = parse_file(&path).expect("parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inlines");

    let label_of = |orbital: &str| {
        let orb = schema.orbitals.iter().find(|o| o.name == orbital).unwrap_or_else(|| panic!("orbital {orbital}"));
        let td = orb
            .traits
            .iter()
            .find_map(|t| match t {
                TraitReference::Inline(td) if td.name.contains("DocView") => Some(td),
                _ => None,
            })
            .unwrap_or_else(|| panic!("DocView in {orbital}"));
        let effects = td.state_machine.transitions[0].effects.as_ref().expect("effects");
        let SExpression::Array(render) = &effects[0] else { panic!("render-ui") };
        let SExpression::Object(tree) = &render[2] else { panic!("render tree") };
        tree.get("label").cloned()
    };
    assert_eq!(label_of("AUser"), Some(SExpression::String("red".to_string().into())));
    assert_eq!(label_of("BUser"), Some(SExpression::String("blue".to_string().into())));
}
