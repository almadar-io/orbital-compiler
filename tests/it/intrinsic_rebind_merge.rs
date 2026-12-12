//! Field-level rebindability end-to-end: intrinsic machinery travels with a
//! trait through a 3-level rebind chain (base → variation → consumer); a DATA
//! field absent on a rebind target with no remap is never auto-merged; a
//! `fields:` remap rewrites a renamed DATA read.
//!
//! Mirrors `relation_rebind_merge.rs` / `config_override_round_trip.rs` style.

use orbital_compiler::phases::inline::{inline_schema, InlineConfig};
use orbital_compiler::phases::parse::parse_file;
use orbital_core_base::schema::{EntityRef, OrbitalSchema};
use std::path::Path;

// ---------------------------------------------------------------------------
// Base widget atom: a self-contained widget whose `viewState` is INTRINSIC
// machinery (computed internally, read via @entity, not consumer-supplied) and
// `payload` is a DATA field the consumer must supply.
// ---------------------------------------------------------------------------
const BASE: &str = r#"{
  "name": "test-widget-base",
  "version": "1.0.0",
  "orbitals": [{
    "name": "WidgetBaseOrbital",
    "entity": {
      "name": "WidgetView",
      "persistence": "runtime",
      "fields": [
        { "name": "id", "type": "string", "required": true },
        { "name": "viewState", "type": "string", "intrinsic": true },
        { "name": "payload", "type": "string" }
      ]
    },
    "traits": [{
      "name": "WidgetReview",
      "entityRebindable": true,
      "entityContract": { "requires": ["payload"], "provides": ["viewState"] },
      "linkedEntity": "WidgetView",
      "stateMachine": {
        "states": [ { "name": "idle", "isInitial": true } ],
        "events": [],
        "transitions": [{
          "from": "idle", "to": "idle", "event": "RENDER",
          "effects": [
            ["set", "@entity.viewState", "computed"],
            ["render-ui", "main", { "type": "typography", "content": "@entity.payload", "state": "@entity.viewState" }]
          ]
        }]
      }
    }]
  }]
}"#;

// Variation atom: imports the base, rebinds the widget onto its OWN entity
// `VariationItem` (which declares `payload` as DATA). The intrinsic `viewState`
// must be carried here by the merge.
const VARIATION: &str = r#"{
  "name": "test-widget-variation",
  "version": "1.0.0",
  "orbitals": [{
    "name": "VariationOrbital",
    "uses": [ { "from": "./base.orb", "as": "Base" } ],
    "entity": {
      "name": "VariationItem",
      "persistence": "persistent",
      "fields": [
        { "name": "id", "type": "string", "required": true },
        { "name": "payload", "type": "string" }
      ]
    },
    "traits": [
      { "ref": "Base.traits.WidgetReview", "name": "VariationReview", "linkedEntity": "VariationItem" }
    ]
  }]
}"#;

// Consumer (organism): imports the variation, rebinds onto `DomainRecord`
// (declares `payload`). The intrinsic `viewState` must travel ALL THREE levels.
const CONSUMER_OK: &str = r#"{
  "name": "test-widget-consumer",
  "version": "1.0.0",
  "orbitals": [{
    "name": "ConsumerOrbital",
    "uses": [ { "from": "./variation.orb", "as": "Var" } ],
    "entity": {
      "name": "DomainRecord",
      "persistence": "persistent",
      "fields": [
        { "name": "id", "type": "string", "required": true },
        { "name": "payload", "type": "string" }
      ]
    },
    "traits": [
      { "ref": "Var.traits.VariationReview", "name": "ConsumerReview", "linkedEntity": "DomainRecord" }
    ]
  }]
}"#;

// Consumer that DOES NOT supply the DATA `payload` and provides no remap.
const CONSUMER_MISSING_DATA: &str = r#"{
  "name": "test-widget-consumer-missing",
  "version": "1.0.0",
  "orbitals": [{
    "name": "ConsumerMissingOrbital",
    "uses": [ { "from": "./base.orb", "as": "Base" } ],
    "entity": {
      "name": "BareRecord",
      "persistence": "persistent",
      "fields": [
        { "name": "id", "type": "string", "required": true }
      ]
    },
    "traits": [
      { "ref": "Base.traits.WidgetReview", "name": "BareReview", "linkedEntity": "BareRecord" }
    ]
  }]
}"#;

// Consumer that supplies the DATA field under a DIFFERENT name + a `fields:`
// remap (payload -> body). The remap rewrites the trait's @entity.payload read
// and the contract requirement so validation passes against `body`.
const CONSUMER_REMAP: &str = r#"{
  "name": "test-widget-consumer-remap",
  "version": "1.0.0",
  "orbitals": [{
    "name": "ConsumerRemapOrbital",
    "uses": [ { "from": "./base.orb", "as": "Base" } ],
    "entity": {
      "name": "RemapRecord",
      "persistence": "persistent",
      "fields": [
        { "name": "id", "type": "string", "required": true },
        { "name": "body", "type": "string" }
      ]
    },
    "traits": [
      { "ref": "Base.traits.WidgetReview", "name": "RemapReview", "linkedEntity": "RemapRecord", "fields": { "payload": "body" } }
    ]
  }]
}"#;

fn write_chain(dir: &Path) {
    std::fs::write(dir.join("base.orb"), BASE).expect("write base");
    std::fs::write(dir.join("variation.orb"), VARIATION).expect("write variation");
}

fn inline(path: &Path) -> OrbitalSchema {
    let mut schema = parse_file(path).expect("parse");
    inline_schema(&mut schema, &InlineConfig::default(), Some(path)).expect("inline");
    schema
}

fn primary_field_names(schema: &OrbitalSchema) -> Vec<String> {
    match &schema.orbitals[0].entity {
        EntityRef::Inline(e) => e.fields.iter().filter_map(|f| f.name.clone()).collect(),
        _ => panic!("expected inline entity"),
    }
}

/// (a) Intrinsic `viewState` carried through the 3-level chain onto DomainRecord.
#[test]
fn intrinsic_field_carried_through_three_level_rebind() {
    let dir = tempfile::TempDir::new().expect("temp");
    write_chain(dir.path());
    let consumer = dir.path().join("consumer.orb");
    std::fs::write(&consumer, CONSUMER_OK).expect("write consumer");

    let schema = inline(&consumer);
    let fields = primary_field_names(&schema);
    assert!(
        fields.contains(&"viewState".to_string()),
        "intrinsic `viewState` must travel base→variation→consumer onto DomainRecord, got {fields:?}"
    );
}

/// (b) DATA field `payload` missing on the target with no remap → never auto-merged.
#[test]
fn missing_data_field_with_no_remap_is_rejected() {
    let dir = tempfile::TempDir::new().expect("temp");
    write_chain(dir.path());
    let consumer = dir.path().join("consumer_missing.orb");
    std::fs::write(&consumer, CONSUMER_MISSING_DATA).expect("write");

    let schema = inline(&consumer);
    // The required DATA `payload` must NOT have been auto-merged onto BareRecord.
    let fields = primary_field_names(&schema);
    assert!(
        !fields.contains(&"payload".to_string()),
        "a required DATA field must not be silently merged onto the target, got {fields:?}"
    );
}

/// (c) `fields:` remap (payload -> body) satisfies the renamed DATA field.
#[test]
fn fields_remap_satisfies_renamed_data_field() {
    let dir = tempfile::TempDir::new().expect("temp");
    write_chain(dir.path());
    let consumer = dir.path().join("consumer_remap.orb");
    std::fs::write(&consumer, CONSUMER_REMAP).expect("write");

    let schema = inline(&consumer);

    // The trait's @entity.payload read must be rewritten to @entity.body.
    let body_referenced = match &schema.orbitals[0].traits[0] {
        orbital_core_base::schema::TraitReference::Inline(td) => {
            let s = serde_json::to_string(&td.state_machine).unwrap();
            s.contains("@entity.body") && !s.contains("@entity.payload")
        }
        _ => false,
    };
    assert!(
        body_referenced,
        "`fields` remap must rewrite @entity.payload reads to @entity.body"
    );
}

// G-ORB-537: std-coding-academy composes std-class-roster's `RosterEntryRoster` with no rebind over its own
// `RosterEntry`, an AUXILIARY of an orbital whose primary is `ClassSession`; the roster's `@intrinsic page`
// must land there as it does on a same-named primary. DATA (`payload`) still never carries.
fn no_rebind_consumer(primary: &str, aux: Option<&str>) -> String {
    let entity = |name: &str| serde_json::json!({
        "name": name, "persistence": "persistent",
        "fields": [ { "name": "id", "type": "string", "required": true } ]
    });
    serde_json::json!({
        "name": "test-widget-no-rebind", "version": "1.0.0",
        "orbitals": [{
            "name": "NoRebindOrbital",
            "uses": [ { "from": "./base.orb", "as": "Base" } ],
            "entity": entity(primary),
            "auxiliaryEntities": aux.map(|a| vec![entity(a)]).unwrap_or_default(),
            "traits": [ { "ref": "Base.traits.WidgetReview", "name": "OwnReview" } ]
        }]
    })
    .to_string()
}

fn entity_field_names(schema: &OrbitalSchema, name: &str) -> Vec<String> {
    let orbital = &schema.orbitals[0];
    std::iter::once(&orbital.entity)
        .chain(orbital.auxiliary_entities.iter().flatten())
        .find_map(|e| match e {
            EntityRef::Inline(def) if def.name == name => Some(def.fields.iter().filter_map(|f| f.name.clone()).collect()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{name} is declared"))
}

#[test]
fn intrinsic_field_carried_onto_a_same_named_auxiliary_without_a_rebind() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_chain(dir.path());
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, no_rebind_consumer("Session", Some("WidgetView"))).expect("write consumer");
    let fields = entity_field_names(&inline(&path), "WidgetView");
    assert!(fields.contains(&"viewState".to_string()), "fields: {fields:?}");
    assert!(!fields.contains(&"payload".to_string()), "DATA never carries without a rebind: {fields:?}");
}

#[test]
fn control_intrinsic_field_carried_onto_a_same_named_primary_and_never_onto_another_entity() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_chain(dir.path());
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, no_rebind_consumer("WidgetView", Some("Session"))).expect("write consumer");
    let schema = inline(&path);
    assert!(entity_field_names(&schema, "WidgetView").contains(&"viewState".to_string()));
    assert_eq!(entity_field_names(&schema, "Session"), vec!["id".to_string()]);
}

// G-CROSS-576: an entity two orbitals both carry (each pulls the same atom's record) is ONE entity; a trait
// rebound onto it in the second orbital must find its intrinsic machinery on the copy that orbital holds,
// not only on the first orbital's.
fn two_orbitals_sharing_record(rebind_in: usize) -> String {
    let record = serde_json::json!({
        "name": "Record", "persistence": "persistent",
        "fields": [ { "name": "id", "type": "string", "required": true }, { "name": "payload", "type": "string" } ]
    });
    let orbital = |i: usize| {
        let own = serde_json::json!({
            "name": format!("Own{i}"), "persistence": "runtime",
            "fields": [ { "name": "id", "type": "string", "required": true } ]
        });
        let traits = if i == rebind_in {
            serde_json::json!([ { "ref": "Base.traits.WidgetReview", "name": "RecordReview", "linkedEntity": "Record" } ])
        } else {
            serde_json::json!([])
        };
        serde_json::json!({
            "name": format!("Orbital{i}"),
            "uses": [ { "from": "./base.orb", "as": "Base" } ],
            "entity": own,
            "auxiliaryEntities": [ record.clone() ],
            "traits": traits
        })
    };
    serde_json::json!({ "name": "test-shared-record", "version": "1.0.0", "orbitals": [ orbital(0), orbital(1) ] }).to_string()
}

fn record_copies(schema: &OrbitalSchema) -> Vec<(String, Vec<String>)> {
    schema
        .orbitals
        .iter()
        .flat_map(|o| {
            std::iter::once(&o.entity).chain(o.auxiliary_entities.iter().flatten()).filter_map(move |e| match e {
                EntityRef::Inline(def) if def.name == "Record" => {
                    Some((o.name.clone(), def.fields.iter().filter_map(|f| f.name.clone()).collect()))
                }
                _ => None,
            })
        })
        .collect()
}

#[test]
fn intrinsic_lands_on_the_copy_the_rebinding_orbital_holds_when_two_orbitals_carry_the_entity() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_chain(dir.path());
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, two_orbitals_sharing_record(1)).expect("write consumer");
    let copies = record_copies(&inline(&path));
    assert!(!copies.is_empty(), "Record is declared");
    for (orbital, fields) in &copies {
        assert!(fields.contains(&"viewState".to_string()), "{orbital}'s Record lacks the intrinsic: {copies:?}");
    }
}

#[test]
fn control_intrinsic_lands_when_the_rebinding_orbital_is_the_first_to_carry_the_entity() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_chain(dir.path());
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, two_orbitals_sharing_record(0)).expect("write consumer");
    let copies = record_copies(&inline(&path));
    for (orbital, fields) in &copies {
        assert!(fields.contains(&"viewState".to_string()), "{orbital}'s Record lacks the intrinsic: {copies:?}");
    }
}

// A same-named composition with no rebind carries the intrinsic machinery the COMPOSED traits use, never the
// scratch of the atom's other traits (Friday's notification preferences pulled six fields of uncomposed traits).
fn two_trait_base() -> String {
    let mut base: serde_json::Value = serde_json::from_str(BASE).expect("base json");
    let orbital = &mut base["orbitals"][0];
    orbital["entity"]["fields"]
        .as_array_mut()
        .expect("fields")
        .push(serde_json::json!({ "name": "otherScratch", "type": "string", "intrinsic": true }));
    orbital["traits"].as_array_mut().expect("traits").push(serde_json::json!({
        "name": "WidgetOther",
        "linkedEntity": "WidgetView",
        "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [],
            "transitions": [{ "from": "idle", "to": "idle", "event": "TOUCH", "effects": [ ["set", "@entity.otherScratch", "x"] ] }]
        }
    }));
    base.to_string()
}

fn composing(traits: &[&str]) -> String {
    serde_json::json!({
        "name": "test-widget-composing", "version": "1.0.0",
        "orbitals": [{
            "name": "ComposingOrbital",
            "uses": [ { "from": "./base.orb", "as": "Base" } ],
            "entity": { "name": "WidgetView", "persistence": "persistent", "fields": [ { "name": "id", "type": "string", "required": true } ] },
            "traits": traits.iter().map(|t| serde_json::json!({ "ref": format!("Base.traits.{t}") })).collect::<Vec<_>>()
        }]
    })
    .to_string()
}

fn composed_fields(traits: &[&str]) -> Vec<String> {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("base.orb"), two_trait_base()).expect("write base");
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, composing(traits)).expect("write consumer");
    entity_field_names(&inline(&path), "WidgetView")
}

#[test]
fn intrinsic_of_an_uncomposed_trait_does_not_carry_without_a_rebind() {
    let fields = composed_fields(&["WidgetReview"]);
    assert!(fields.contains(&"viewState".to_string()), "fields: {fields:?}");
    assert!(!fields.contains(&"otherScratch".to_string()), "fields: {fields:?}");
}

#[test]
fn control_intrinsic_of_a_composed_trait_carries_without_a_rebind() {
    let fields = composed_fields(&["WidgetReview", "WidgetOther"]);
    assert!(fields.contains(&"viewState".to_string()), "fields: {fields:?}");
    assert!(fields.contains(&"otherScratch".to_string()), "fields: {fields:?}");
}

// Two orbitals each carry the same persistent entity; only the first composes a browse-style trait with no rebind.
// The intrinsic machinery lands on every copy by name, so the copies never differ.
fn two_orbitals_one_composes() -> String {
    let entity = || serde_json::json!({
        "name": "WidgetView", "persistence": "persistent",
        "fields": [ { "name": "id", "type": "string", "required": true } ]
    });
    let orbital = |i: usize| {
        let traits = if i == 0 {
            serde_json::json!([ { "ref": "Base.traits.WidgetReview", "name": "OwnReview" } ])
        } else {
            serde_json::json!([])
        };
        serde_json::json!({
            "name": format!("Orbital{i}"),
            "uses": [ { "from": "./base.orb", "as": "Base" } ],
            "entity": entity(),
            "traits": traits
        })
    };
    serde_json::json!({ "name": "test-shared-primary", "version": "1.0.0", "orbitals": [ orbital(0), orbital(1) ] }).to_string()
}

#[test]
fn no_rebind_intrinsic_lands_on_every_same_named_copy_in_other_orbitals() {
    let dir = tempfile::tempdir().expect("tempdir");
    write_chain(dir.path());
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, two_orbitals_one_composes()).expect("write consumer");
    let schema = inline(&path);
    for orbital in &schema.orbitals {
        match &orbital.entity {
            EntityRef::Inline(def) => {
                let fields: Vec<String> = def.fields.iter().filter_map(|f| f.name.clone()).collect();
                assert!(fields.contains(&"viewState".to_string()), "{}'s WidgetView lacks viewState: {fields:?}", orbital.name);
            }
            _ => panic!("expected inline entity"),
        }
    }
}
