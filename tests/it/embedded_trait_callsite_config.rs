//! A trait that another trait embeds (`@trait.Child`) is the composed trait, carrying the call-site
//! config its composer gave it: one declared trait has one config, an embed never renders a second
//! copy with the library defaults.

use orbital_compiler::phases::inline::{inline_schema, InlineConfig};
use orbital_compiler::phases::parse::parse_file;
use orbital_core_base::schema::{SExpression, TraitReference};

const ATOM: &str = r#"{
  "name": "embed-atom",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "EmbedAtomOrbital",
      "entity": { "name": "EmbedRecord", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [
        {
          "name": "EmbedHost",
          "linkedEntity": "EmbedRecord",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "INIT", "name": "Init" } ],
            "transitions": [
              { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", "@trait.EmbedChild"] ] }
            ]
          }
        },
        {
          "name": "EmbedChild",
          "linkedEntity": "EmbedRecord",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "INIT", "name": "Init" } ],
            "transitions": [
              { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "section", "label": "@config.label" }] ] }
            ]
          }
        }
      ]
    }
  ]
}"#;

const COMPOSER: &str = r#"{
  "name": "embed-composer",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "EmbedComposerOrbital",
      "uses": [ { "from": "./atom.orb", "as": "AtomAlias" } ],
      "entity": { "name": "ComposerRecord", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [
        { "ref": "AtomAlias.traits.EmbedHost", "linkedEntity": "ComposerRecord" },
        {
          "ref": "AtomAlias.traits.EmbedChild",
          "linkedEntity": "ComposerRecord",
          "config": { "label": { "type": "unknown", "default": "from the call site" } }
        }
      ]
    }
  ]
}"#;

#[test]
fn an_embed_of_a_composed_trait_is_that_trait_with_its_call_site_config() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("atom.orb"), ATOM).expect("write atom");
    let composer_path = dir.path().join("composer.orb");
    std::fs::write(&composer_path, COMPOSER).expect("write composer");

    let mut schema = parse_file(&composer_path).expect("composer must parse");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&composer_path)).expect("inline must succeed");

    let inlined: Vec<_> = schema.orbitals[0]
        .traits
        .iter()
        .filter_map(|t| match t {
            TraitReference::Inline(def) => Some(def),
            _ => None,
        })
        .collect();

    let children: Vec<_> = inlined.iter().filter(|def| def.name.contains("EmbedChild")).collect();
    assert_eq!(children.len(), 1, "the embed must not add a second copy of the child: {:?}", children.iter().map(|d| &d.name).collect::<Vec<_>>());
    let child = children[0];

    let host = inlined.iter().find(|def| def.name == "EmbedHost").expect("host trait inlined");
    let host_effect = &host.state_machine.transitions[0].effects.as_ref().expect("host effects")[0];
    let SExpression::Array(items) = host_effect else { panic!("host effect must be an array") };
    assert_eq!(
        items[2],
        SExpression::String(format!("@trait.{}", child.name).into()),
        "the host's embed must name the one composed child"
    );

    let child_effect = &child.state_machine.transitions[0].effects.as_ref().expect("child effects")[0];
    let SExpression::Array(items) = child_effect else { panic!("child effect must be an array") };
    let SExpression::Object(payload) = &items[2] else { panic!("child render payload must be an object") };
    assert_eq!(
        payload.get("label"),
        Some(&SExpression::String("from the call site".to_string().into())),
        "the embedded child carries the call-site config"
    );
}

const SLOT_ATOM: &str = r#"{
  "name": "slot-atom",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "SlotAtomOrbital",
      "entity": { "name": "SlotRecord", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [
        {
          "name": "SlotHost",
          "linkedEntity": "SlotRecord",
          "config": { "idle": { "type": "trait", "default": "@trait.SlotDefault" } },
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "INIT", "name": "Init" } ],
            "transitions": [
              { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", "@config.idle"] ] }
            ]
          }
        },
        {
          "name": "SlotDefault",
          "linkedEntity": "SlotRecord",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "INIT", "name": "Init" } ],
            "transitions": [
              { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "section" }] ] }
            ]
          }
        },
        {
          "name": "SlotChosen",
          "linkedEntity": "SlotRecord",
          "stateMachine": {
            "states": [ { "name": "idle", "isInitial": true } ],
            "events": [ { "key": "INIT", "name": "Init" } ],
            "transitions": [
              { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["render-ui", "main", { "type": "section" }] ] }
            ]
          }
        }
      ]
    }
  ]
}"#;

const SLOT_COMPOSER: &str = r#"{
  "name": "slot-composer",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "SlotComposerOrbital",
      "uses": [ { "from": "./atom.orb", "as": "AtomAlias" } ],
      "entity": { "name": "ComposerRecord", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [
        {
          "ref": "AtomAlias.traits.SlotHost",
          "linkedEntity": "ComposerRecord",
          "config": { "idle": { "type": "trait", "default": "@trait.SlotChosen" } }
        },
        { "ref": "AtomAlias.traits.SlotChosen", "linkedEntity": "ComposerRecord" }
      ]
    }
  ]
}"#;

#[test]
fn the_stamped_embed_map_follows_a_call_site_overridden_embed() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("atom.orb"), SLOT_ATOM).expect("write atom");
    let composer_path = dir.path().join("composer.orb");
    std::fs::write(&composer_path, SLOT_COMPOSER).expect("write composer");

    let mut schema = parse_file(&composer_path).expect("composer must parse");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&composer_path)).expect("inline must succeed");

    let inlined: Vec<_> = schema.orbitals[0]
        .traits
        .iter()
        .filter_map(|t| match t {
            TraitReference::Inline(def) => Some(def),
            _ => None,
        })
        .collect();
    let host = inlined.iter().find(|def| def.name == "SlotHost").expect("host inlined");
    let chosen = inlined.iter().find(|def| def.name == "SlotChosen").expect("chosen inlined");
    let embeds = host.trait_embed_ids.as_ref().expect("host lists its embeds");
    assert_eq!(embeds.get("SlotChosen"), chosen.id.as_ref(), "the map lists the overriding embed by its id");
    assert!(!embeds.contains_key("SlotDefault"), "the replaced library default is not listed: {embeds:?}");
}

const SLOT_UNLISTED_COMPOSER: &str = r#"{
  "name": "slot-unlisted-composer",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "SlotUnlistedOrbital",
      "uses": [ { "from": "./atom.orb", "as": "AtomAlias" } ],
      "entity": { "name": "ComposerRecord", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [
        {
          "ref": "AtomAlias.traits.SlotHost",
          "linkedEntity": "ComposerRecord",
          "config": { "idle": { "type": "trait", "default": "@trait.SlotChosen" } }
        }
      ]
    }
  ]
}"#;

#[test]
fn an_embed_only_the_replaced_default_names_is_not_pulled_in() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("atom.orb"), SLOT_ATOM).expect("write atom");
    let composer_path = dir.path().join("composer.orb");
    std::fs::write(&composer_path, SLOT_UNLISTED_COMPOSER).expect("write composer");

    let mut schema = parse_file(&composer_path).expect("composer must parse");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&composer_path)).expect("inline must succeed");

    let names: Vec<String> = schema.orbitals[0].traits.iter().filter_map(|t| t.trait_name().map(str::to_string)).collect();
    assert!(names.iter().any(|n| n == "SlotChosen"), "the overriding embed is pulled: {names:?}");
    assert!(!names.iter().any(|n| n == "SlotDefault"), "the replaced default's embed is not pulled: {names:?}");
}

#[test]
fn an_embed_only_the_replaced_default_names_is_not_pulled_in_when_substitution_is_deferred() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("atom.orb"), SLOT_ATOM).expect("write atom");
    let composer_path = dir.path().join("composer.orb");
    std::fs::write(&composer_path, SLOT_UNLISTED_COMPOSER).expect("write composer");

    let session = orbital_compiler::phases::inline::InlineSession::default();
    session.keep_config_reads();
    let config = InlineConfig { session: Some(session), ..InlineConfig::default() };
    let mut schema = parse_file(&composer_path).expect("composer must parse");
    inline_schema(&mut schema, &config, Some(&composer_path)).expect("inline must succeed");

    let names: Vec<String> = schema.orbitals[0].traits.iter().filter_map(|t| t.trait_name().map(str::to_string)).collect();
    assert!(names.iter().any(|n| n == "SlotChosen"), "the overriding embed is pulled: {names:?}");
    assert!(!names.iter().any(|n| n == "SlotDefault"), "the replaced default's embed is not pulled: {names:?}");
}
