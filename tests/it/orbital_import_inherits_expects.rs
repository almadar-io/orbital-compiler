//! An orbital import carries its upstream's `expects`: the imported traits still read what the
//! upstream declared it reads (`@user` under an access policy, a sibling entity), so whatever
//! composes the import owes the same.

use orbital_core_base::json_value::{from_json_str};
use orbital_compiler::phases::inline::{inline_schema, InlineConfig};
use orbital_compiler::phases::parse::parse_file;

fn upstream(expects: &str) -> String {
    format!(
        r#"{{
  "name": "test-expects-upstream",
  "version": "1.0.0",
  "orbitals": [
    {{
      "name": "ProductOrbital",
      {expects}
      "entity": {{
        "name": "Product",
        "persistence": "persistent",
        "create_policy": ["=", ["object/get", "@user", "role"], "manager"],
        "fields": [ {{ "name": "id", "type": "string", "required": true }}, {{ "name": "name", "type": "string" }} ]
      }},
      "traits": [
        {{
          "name": "ProductRules",
          "linkedEntity": "Product",
          "stateMachine": {{
            "states": [ {{ "name": "ready", "isInitial": true }} ],
            "events": [ {{ "key": "INIT" }} ],
            "transitions": [ {{ "from": "ready", "to": "ready", "event": "INIT", "effects": [ ["render-ui", "main", {{ "type": "stack" }}] ] }} ]
          }}
        }}
      ],
      "pages": [ {{ "name": "ProductPage", "path": "/products", "traits": [ {{ "ref": "ProductRules" }} ] }} ]
    }}
  ]
}}"#
    )
}

fn consumer(own_expects: &str) -> String {
    CONSUMER.replace(r#""traits": [],"#, &format!(r#"{own_expects} "traits": [],"#))
}

const CONSUMER: &str = r#"{
  "name": "test-expects-consumer",
  "version": "1.0.0",
  "orbitals": [
    {
      "name": "Shop",
      "uses": [ { "from": "./upstream.orb", "as": "Up" } ],
      "entity": "Up.orbitals.ProductOrbital.entity",
      "traits": [],
      "reference": { "ref": "Up.orbitals.ProductOrbital", "entity": "Product", "pages": { "/products": "/shop" } }
    }
  ]
}"#;

const NAMED_CUSTOMER: &str = r#""expects": [ { "kind": "identity", "name": "Customer", "shape": [ { "name": "role", "type": "string", "values": ["customer", "manager"] } ] } ],"#;

fn inlined_identities(expects: &str, own_expects: &str) -> Vec<(Option<String>, Vec<String>)> {
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("upstream.orb"), upstream(expects)).expect("write upstream");
    let consumer_path = dir.path().join("consumer.orb");
    std::fs::write(&consumer_path, consumer(own_expects)).expect("write consumer");
    let mut schema = parse_file(&consumer_path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&consumer_path))
        .expect("inline succeeds");
    schema.orbitals[0]
        .expects
        .iter()
        .flatten()
        .filter_map(|e| match e {
            orbital_core_base::schema::ExpectDeclaration::Identity { name, shape, .. } => Some((
                name.clone(),
                shape
                    .iter()
                    .flatten()
                    .filter_map(|f| f.name.clone())
                    .collect(),
            )),
            _ => None,
        })
        .collect()
}

#[test]
fn an_inherited_identity_merges_into_the_local_one() {
    let identities = inlined_identities(
        NAMED_CUSTOMER,
        r#""expects": [ { "kind": "identity", "name": "Customer", "shape": [ { "name": "name", "type": "string" } ] } ],"#,
    );
    assert_eq!(
        identities,
        vec![(Some("Customer".to_string()), vec!["name".to_string(), "role".to_string()])]
    );
}

#[test]
fn a_bare_local_identity_takes_the_inherited_name() {
    let identities = inlined_identities(NAMED_CUSTOMER, r#""expects": [ { "kind": "identity" } ],"#);
    assert_eq!(identities, vec![(Some("Customer".to_string()), vec!["role".to_string()])]);
}

#[test]
fn control_a_local_name_is_never_replaced_by_the_upstream_one() {
    let identities = inlined_identities(
        NAMED_CUSTOMER,
        r#""expects": [ { "kind": "identity", "name": "Member" } ],"#,
    );
    assert_eq!(identities, vec![(Some("Member".to_string()), vec!["role".to_string()])]);
}

fn inherited_role_values(role_values: &str, roles: &str) -> Vec<String> {
    let expects = format!(
        r#""expects": [ {{ "kind": "identity", "name": "Customer", "shape": [ {{ "name": "role", "type": "string", "values": [{role_values}] }} ] }} ],"#
    );
    let dir = tempfile::TempDir::new().expect("temp dir");
    std::fs::write(dir.path().join("upstream.orb"), upstream(&expects)).expect("write upstream");
    let consumer_path = dir.path().join("consumer.orb");
    let consumer = CONSUMER.replace(
        r#""pages": { "/products": "/shop" } }"#,
        &format!(r#""pages": {{ "/products": "/shop" }}{roles} }}"#),
    );
    std::fs::write(&consumer_path, consumer).expect("write consumer");
    let mut schema = parse_file(&consumer_path).expect("consumer parses");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&consumer_path))
        .expect("inline succeeds");
    schema.orbitals[0]
        .expects
        .iter()
        .flatten()
        .find_map(|e| match e {
            orbital_core_base::schema::ExpectDeclaration::Identity { shape, .. } => shape
                .iter()
                .flatten()
                .find(|f| f.name.as_deref() == Some("role"))
                .and_then(|f| f.values.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

#[test]
fn an_inherited_role_vocabulary_follows_the_import_role_remap() {
    let values = inherited_role_values(
        r#""customer", "manager""#,
        r#", "roles": { "manager": ["owner", "project_manager"], "customer": ["client"] }"#,
    );
    assert_eq!(values, vec!["client", "owner", "project_manager"]);
}

#[test]
fn an_unmapped_role_literal_is_kept() {
    let values = inherited_role_values(
        r#""customer", "manager", "director""#,
        r#", "roles": { "manager": ["owner"] }"#,
    );
    assert_eq!(values, vec!["customer", "owner", "director"]);
}

#[test]
fn control_without_a_role_remap_the_vocabulary_is_inherited_as_is() {
    let values = inherited_role_values(r#""customer", "manager""#, "");
    assert_eq!(values, vec!["customer", "manager"]);
}

fn reconciled_consumer() -> serde_json::Value {
    serde_json::json!({
        "name": "Reconciled", "version": "1.0.0",
        "orbitals": [{
            "name": "Shop", "uses": [{"from": "./upstream.orb", "as": "Up"}],
            "entity": {"name": "Product", "collection": "products", "persistence": "persistent", "fields": [{"name": "id", "type": "string"}]},
            "expects": [
                {"kind": "entity", "name": "Customer", "shape": [{"name": "email", "type": "email"}]},
                {"kind": "identity", "name": "OnlineUser", "shape": [
                    {"name": "role", "type": "string", "values": ["customer", "manager"]},
                    {"name": "name", "type": "string"}
                ]}
            ],
            "traits": [{"ref": "Up.traits.ProductRules"}], "pages": [{"name":"ShopPage","path":"/shop","traits":[{"ref":"ProductRules"}]}]
        }, {
            "name": "Customers", "entity": {"name": "Customer", "collection": "customers", "persistence": "persistent", "fields": [{"name": "id", "type": "string"}, {"name": "email", "type": "email"}]},
            "traits": [], "pages": [{"name":"CustomersPage","path":"/customers","traits":[]}]
        }, {
            "name": "Viewers", "entity": {"name": "OnlineUser", "collection": "users", "identity": true, "persistence": "persistent", "fields": [
                {"name": "id", "type": "string"},
                {"name": "role", "type": "string", "values": ["customer", "manager", "moderator"]},
                {"name": "name", "type": "string", "required": true}
             ]}, "traits": [], "pages": [{"name":"ViewersPage","path":"/viewers","traits":[]}]
        }]
    })
}

fn inline_reconciled_consumer(
    mut input: serde_json::Value,
    whole_orbital: bool,
) -> orbital_core_base::schema::OrbitalSchema {
    if whole_orbital {
        input["orbitals"][0]["traits"] = serde_json::json!([]);
        input["orbitals"][0]["reference"] =
            serde_json::json!({"ref": "Up.orbitals.ProductOrbital", "entity": "Product"});
    }
    let dir = tempfile::TempDir::new().expect("temp dir");
    let expectations = r#""expects": [{"kind":"identity","name":"Customer","shape":[{"name":"role","type":"string","values":["customer","manager"]},{"name":"name","type":"string","required":true}]}],"#;
    let mut source: serde_json::Value =
        from_json_str(&upstream(expectations)).expect("upstream JSON");
    source["orbitals"][0]["entity"]["collection"] = serde_json::json!("products");
    std::fs::write(dir.path().join("upstream.orb"), source.to_string()).expect("write upstream");
    let path = dir.path().join("consumer.orb");
    std::fs::write(&path, input.to_string()).expect("write consumer");
    let mut schema = parse_file(&path).expect("parse");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    schema
}

const NODE_PROVIDER: &str = r#"{
  "name": "node-provider",
  "version": "1.0.0",
  "orbitals": [{
    "name": "NodeStoreOrbital",
    "entity": { "name": "Node", "persistence": "persistent", "collection": "nodes",
      "fields": [ { "name": "id", "type": "string", "required": true } ] },
    "traits": [],
    "pages": []
  }]
}"#;

const NODE_READER: &str = r#"{
  "name": "node-reader",
  "version": "1.0.0",
  "orbitals": [{
    "name": "NodeReaderOrbital",
    "expects": [ { "kind": "entity", "name": "Node" } ],
    "entity": { "name": "Report", "persistence": "runtime",
      "fields": [ { "name": "id", "type": "string", "required": true } ] },
    "traits": [{
      "name": "NodeReader",
      "linkedEntity": "Report",
      "stateMachine": {
        "states": [ { "name": "idle", "isInitial": true } ],
        "events": [ { "key": "INIT" } ],
        "transitions": [ { "from": "idle", "to": "idle", "event": "INIT",
          "effects": [ ["fetch", "Node", {}] ] } ]
      }
    }],
    "pages": [ { "name": "ReaderPage", "path": "/nodes", "traits": [ { "ref": "NodeReader" } ] } ]
  }]
}"#;

fn graph_import(name: &str) -> String {
    format!(
        r#"{{ "name": "{name}", "uses": [ {{ "from": "./provider.orb", "as": "Store" }} ],
      "entity": "Store.orbitals.NodeStoreOrbital.entity", "traits": [],
      "reference": {{ "ref": "Store.orbitals.NodeStoreOrbital" }} }}"#
    )
}

const READER_IMPORT: &str = r#"{ "name": "Reader", "uses": [ { "from": "./reader.orb", "as": "Rd" } ],
      "entity": "Rd.orbitals.NodeReaderOrbital.entity", "traits": [],
      "reference": { "ref": "Rd.orbitals.NodeReaderOrbital", "pages": { "/nodes": "/reader-nodes" } } }"#;

fn reader_expected_entity(schema: &orbital_core_base::schema::OrbitalSchema) -> String {
    let reader = schema.orbitals.iter().find(|o| o.name == "Reader").expect("Reader orbital");
    reader
        .expects
        .iter()
        .flatten()
        .find_map(|e| match e {
            orbital_core_base::schema::ExpectDeclaration::Entity { name, .. } => Some(name.clone()),
            _ => None,
        })
        .expect("an entity expectation")
}

fn reader_fetches(schema: &orbital_core_base::schema::OrbitalSchema) -> Vec<String> {
    let reader = schema.orbitals.iter().find(|o| o.name == "Reader").expect("Reader orbital");
    let text = serde_json::to_string(&reader.traits).expect("traits serialize");
    ["GraphNode", "Graph2Node", "Node"]
        .iter()
        .filter(|name| text.contains(&format!(r#"["fetch","{name}""#)))
        .map(|name| name.to_string())
        .collect()
}

const PICKER_BASE: &str = r#"{
  "name": "picker-base",
  "version": "1.0.0",
  "orbitals": [{
    "name": "PickerOrbital",
    "expects": [ { "kind": "entity", "name": "WorkProject" } ],
    "entity": { "name": "Draft", "persistence": "runtime",
      "fields": [ { "name": "id", "type": "string", "required": true } ] },
    "traits": [{
      "name": "Picker",
      "linkedEntity": "Draft",
      "stateMachine": {
        "states": [ { "name": "idle", "isInitial": true } ],
        "events": [ { "key": "INIT" } ],
        "transitions": [ { "from": "idle", "to": "idle", "event": "INIT",
          "effects": [ ["fetch", "WorkProject", {}], ["render-ui", "main", { "type": "stack", "children": ["@trait.Chip"] }] ] } ]
      }
    }, {
      "name": "Chip",
      "linkedEntity": "Draft",
      "stateMachine": {
        "states": [ { "name": "idle", "isInitial": true } ],
        "events": [ { "key": "INIT" } ],
        "transitions": [ { "from": "idle", "to": "idle", "event": "INIT",
          "effects": [ ["fetch", "WorkProject", {}] ] } ]
      }
    }]
  }]
}"#;

const PICKER_EXPECTS: &str = r#""expects": [ { "kind": "entity", "name": "Project" } ],"#;
const PICKER_STORE: &str = r#"{ "name": "StoreOrbital", "traits": [],
      "entity": { "id": "ent_PROJECTPROJECTID000000000", "name": "Project", "persistence": "persistent",
        "fields": [ { "name": "id", "type": "string", "required": true } ] } },"#;
const PICKER_BINDING: &str = r#", "entities": { "WorkProject": "Project" }"#;

/// What each composed trait of the host fetches.
fn picker_fetches(traits: &str, entities: &str, sibling: &str, expects: &str) -> Vec<&'static str> {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let bound = format!(
        r#"{{ "name": "picker-bound", "version": "1.0.0", "orbitals": [{sibling} {{
      "name": "BoundOrbital", "uses": [ {{ "from": "./base.orb", "as": "Base" }} ], {expects}
      "entity": "Base.orbitals.PickerOrbital.entity", "traits": {traits},
      "reference": {{ "ref": "Base.orbitals.PickerOrbital"{entities} }} }}] }}"#
    );
    // A kept trait of an orbital reference carries the local orbital's name; a redeclared one keeps its own.
    let pulled = if traits == "[]" { "BoundOrbitalPicker" } else { "Picker" };
    let host = r#"{ "name": "picker-host", "version": "1.0.0", "orbitals": [{
      "name": "Host", "uses": [ { "from": "./bound.orb", "as": "Bound" } ],
      "entity": { "name": "Project", "persistence": "persistent", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [ { "ref": "Bound.traits.PULLED" } ] }] }"#
        .replace("PULLED", pulled);
    std::fs::write(dir.path().join("base.orb"), PICKER_BASE).expect("write base");
    std::fs::write(dir.path().join("bound.orb"), bound).expect("write bound");
    let path = dir.path().join("host.orb");
    std::fs::write(&path, host).expect("write host");
    let mut schema = parse_file(&path).expect("parse");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    schema.orbitals[0]
        .traits
        .iter()
        .filter_map(|tr| {
            // A shared use serializes as its unrewritten body plus the binding, so read the linked trait.
            let td = orbital_core_eval::link::linked(tr).expect("trait links");
            let text = serde_json::to_string(&*td).expect("trait serializes");
            ["WorkProject", "Project"]
                .into_iter()
                .find(|name| text.contains(&format!(r#"["fetch","{name}""#)))
        })
        .collect()
}

#[test]
fn a_composed_trait_keeps_the_entity_binding_of_the_orbital_it_comes_from() {
    let redeclared = r#"[ { "ref": "Base.traits.Picker" } ]"#;
    let bound = vec!["Project", "Project"];
    assert_eq!(picker_fetches("[]", PICKER_BINDING, "", PICKER_EXPECTS), bound, "kept traits");
    assert_eq!(picker_fetches(redeclared, PICKER_BINDING, "", PICKER_EXPECTS), bound, "redeclared trait and its sibling");
    assert_eq!(picker_fetches("[]", PICKER_BINDING, PICKER_STORE, ""), bound, "target declared beside, not expected");
    assert_eq!(picker_fetches("[]", "", "", PICKER_EXPECTS), vec!["WorkProject", "WorkProject"], "control: no binding");
}

/// The entity expectations of an orbital that reference-imports PickerOrbital and redeclares one of its traits.
fn redeclared_expects(entities: &str, strict: bool) -> Vec<(String, bool)> {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let base = if strict {
        PICKER_BASE.replace(r#""name": "WorkProject" } ]"#, r#""name": "WorkProject", "strict": true } ]"#)
    } else {
        PICKER_BASE.to_string()
    };
    let bound = format!(
        r#"{{ "name": "picker-bound", "version": "1.0.0", "orbitals": [{{
      "name": "BoundOrbital", "uses": [ {{ "from": "./base.orb", "as": "Base" }} ], {PICKER_EXPECTS}
      "entity": "Base.orbitals.PickerOrbital.entity", "traits": [ {{ "ref": "Base.traits.Picker" }} ],
      "reference": {{ "ref": "Base.orbitals.PickerOrbital"{entities} }} }}] }}"#
    );
    std::fs::write(dir.path().join("base.orb"), base).expect("write base");
    let path = dir.path().join("bound.orb");
    std::fs::write(&path, bound).expect("write bound");
    let mut schema = parse_file(&path).expect("parse");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    let mut out: Vec<(String, bool)> = schema.orbitals[0]
        .expects
        .iter()
        .flatten()
        .filter_map(|e| match e {
            orbital_core_base::schema::ExpectDeclaration::Entity { name, strict, .. } => Some((name.clone(), *strict)),
            _ => None,
        })
        .collect();
    out.sort();
    out
}

#[test]
fn a_redeclared_trait_carries_its_obligation_under_the_mapped_name_once() {
    assert_eq!(redeclared_expects(PICKER_BINDING, false), vec![("Project".to_string(), false)]);
}

#[test]
fn control_an_unmapped_obligation_is_still_carried_lax_or_strict() {
    for strict in [false, true] {
        let carried = redeclared_expects("", strict);
        assert!(carried.contains(&("WorkProject".to_string(), strict)), "{carried:?}");
    }
}

/// The relation targets of the record `Scratch` that travelled with the redeclared trait.
fn redeclared_record_targets(entities: &str) -> Vec<String> {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let base = PICKER_BASE.replace(r#""linkedEntity": "Draft""#, r#""linkedEntity": "Scratch""#).replace(
        r#""traits": [{"#,
        r#""auxiliaryEntities": [ { "name": "Scratch", "persistence": "runtime", "fields": [
          { "name": "id", "type": "string", "required": true },
          { "name": "project", "type": "relation", "relation": { "entity": "WorkProject", "cardinality": "one" } } ] } ],
        "traits": [{"#,
    );
    let bound = format!(
        r#"{{ "name": "picker-bound", "version": "1.0.0", "orbitals": [{{
      "name": "BoundOrbital", "uses": [ {{ "from": "./base.orb", "as": "Base" }} ], {PICKER_EXPECTS}
      "entity": "Base.orbitals.PickerOrbital.entity", "traits": [ {{ "ref": "Base.traits.Picker" }} ],
      "reference": {{ "ref": "Base.orbitals.PickerOrbital"{entities} }} }}] }}"#
    );
    let host = r#"{ "name": "picker-host", "version": "1.0.0", "orbitals": [{
      "name": "Host", "uses": [ { "from": "./bound.orb", "as": "Bound" } ],
      "entity": { "name": "Project", "persistence": "persistent", "fields": [ { "name": "id", "type": "string", "required": true } ] },
      "traits": [ { "ref": "Bound.traits.Picker" } ] }] }"#;
    std::fs::write(dir.path().join("base.orb"), base).expect("write base");
    std::fs::write(dir.path().join("bound.orb"), bound).expect("write bound");
    let path = dir.path().join("host.orb");
    std::fs::write(&path, host).expect("write host");
    let mut schema = parse_file(&path).expect("parse");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    schema.orbitals[0]
        .entity_refs()
        .filter_map(|e| match e {
            orbital_core_base::schema::EntityRef::Inline(def) if def.name == "Scratch" => Some(def),
            _ => None,
        })
        .flat_map(|def| def.fields.iter().filter_map(|f| f.relation.as_ref().map(|rel| rel.entity.to_string())))
        .collect()
}

#[test]
fn a_record_that_travels_with_a_redeclared_trait_points_at_the_mapped_name() {
    assert_eq!(redeclared_record_targets(PICKER_BINDING), vec!["Project".to_string()]);
}

#[test]
fn control_an_unmapped_record_keeps_its_target() {
    assert_eq!(redeclared_record_targets(""), vec!["WorkProject".to_string()]);
}

const FILM_BASE: &str = r#"{ "name": "film-base", "version": "1.0.0", "orbitals": [{
  "name": "FilmOrbital",
  "expects": [ { "kind": "entity", "name": "Dispatch" }, { "kind": "entity", "name": "Unread" } ],
  "entity": { "name": "Cue", "persistence": "runtime", "fields": [ { "name": "id", "type": "string", "required": true } ] },
  "traits": [
    { "name": "Cues", "linkedEntity": "Cue", "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ],
      "events": [ { "key": "INIT", "name": "Init" } ],
      "transitions": [ { "from": "idle", "to": "idle", "event": "INIT" } ] } },
    { "name": "Reader", "linkedEntity": "Cue", "stateMachine": { "states": [ { "name": "idle", "isInitial": true } ],
      "events": [ { "key": "INIT", "name": "Init" } ],
      "transitions": [ { "from": "idle", "to": "idle", "event": "INIT", "effects": [ ["fetch", "Dispatch", {}] ] } ] } }
  ] }] }"#;

/// The entity expectations an orbital owes for one trait it imports from FilmOrbital.
fn owed_for(imported: &str) -> Vec<String> {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let host = format!(
        r#"{{ "name": "film-host", "version": "1.0.0", "orbitals": [{{
      "name": "Host", "uses": [ {{ "from": "./film.orb", "as": "Film" }} ],
      "entity": {{ "name": "Page", "persistence": "runtime", "fields": [ {{ "name": "id", "type": "string", "required": true }} ] }},
      "traits": [ {{ "ref": "Film.traits.{imported}" }} ] }}] }}"#
    );
    std::fs::write(dir.path().join("film.orb"), FILM_BASE).expect("write base");
    let path = dir.path().join("host.orb");
    std::fs::write(&path, host).expect("write host");
    let mut schema = parse_file(&path).expect("parse");
    inline_schema(&mut schema, &InlineConfig::default(), Some(&path)).expect("inline");
    let mut out: Vec<String> = schema.orbitals[0]
        .expects
        .iter()
        .flatten()
        .filter_map(|e| match e {
            orbital_core_base::schema::ExpectDeclaration::Entity { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    out.sort();
    out
}

#[test]
fn an_imported_trait_owes_no_entity_only_another_trait_of_its_source_reads() {
    assert_eq!(owed_for("Cues"), vec!["Unread".to_string()]);
}

#[test]
fn control_an_imported_trait_owes_the_entity_it_reads() {
    assert_eq!(owed_for("Reader"), vec!["Dispatch".to_string(), "Unread".to_string()]);
}
