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
