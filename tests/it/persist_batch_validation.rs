//! `persist batch`: `["persist", "batch", <ops>, { emit }?]`. The validator reads
//! `batch` as the action (no entity argument), checks each statically-readable op
//! tuple with the single-op persist validator, and requires non-literal ops to be
//! array-typed.

use orbital_core_base::json_value::{from_json_value};
use orbital_compiler::phases::validation::{validate_comprehensive_without_services, ErrorCode, ValidationResult};
use orbital_core_base::schema::OrbitalSchema;
use serde_json::{json, Value};

fn row() -> Value {
    json!({
        "name": "Row", "persistence": "persistent", "collection": "rows",
        "fields": [
            { "name": "id", "type": "string", "required": true },
            { "name": "status", "type": "string" },
            { "name": "draftView", "type": "string", "intrinsic": true }
        ]
    })
}

fn draft() -> Value {
    json!({
        "name": "Draft", "persistence": "persistent", "collection": "drafts", "browser": true,
        "fields": [{ "name": "id", "type": "string", "required": true }, { "name": "body", "type": "string" }]
    })
}

fn saved_payload() -> Value {
    json!([
        { "name": "operations", "type": "array", "items": { "type": "object" } },
        { "name": "completedCount", "type": "number", "required": true },
        { "name": "totalCount", "type": "number", "required": true }
    ])
}

fn validate(effects: Value, saved: Value) -> ValidationResult {
    validate_with(effects, saved, json!([{ "name": "error", "type": "string", "required": true }]))
}

fn events_follow_emits(schema: &mut Value) {
    let Some(orbitals) = schema["orbitals"].as_array_mut() else { return };
    for orbital in orbitals {
        let Some(traits) = orbital["traits"].as_array_mut() else { continue };
        for tr in traits {
            let emits = tr["emits"].as_array().cloned().unwrap_or_default();
            let Some(events) = tr["stateMachine"]["events"].as_array_mut() else { continue };
            for emit in emits {
                let (Some(name), Some(payload)) = (emit["event"].as_str(), emit.get("payloadSchema")) else { continue };
                match events.iter_mut().find(|e| e["key"] == name) {
                    Some(existing) => existing["payloadSchema"] = payload.clone(),
                    None => events.push(json!({ "key": name, "payloadSchema": payload })),
                }
            }
        }
    }
}

fn validate_with(effects: Value, saved: Value, failed: Value) -> ValidationResult {
    let mut schema = json!({
        "name": "fixture", "version": "1.0.0",
        "orbitals": [{
            "name": "Rows",
            "entity": row(),
            "auxiliaryEntities": [draft()],
            "traits": [{
                "name": "Batcher", "linkedEntity": "Row", 
                "emits": [
                    { "event": "SAVED", "payloadSchema": saved },
                    { "event": "FAILED", "payloadSchema": failed }
                ],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": effects }]
                }
            }],
            "pages": []
        }]
    });
    events_follow_emits(&mut schema);
    let schema: OrbitalSchema = from_json_value(&schema).expect("schema");
    validate_comprehensive_without_services(&schema)
}

fn emit() -> Value {
    json!({ "emit": { "success": "SAVED", "failure": "FAILED" } })
}

fn batch(ops: Value) -> Value {
    json!([["persist", "batch", ops, emit()]])
}

fn codes(r: &ValidationResult) -> Vec<ErrorCode> {
    r.errors
        .iter()
        .chain(r.warnings.iter())
        .map(|e| e.code.clone())
        .collect()
}

fn has(r: &ValidationResult, code: ErrorCode) -> bool {
    codes(r).contains(&code)
}

fn batch_findings(r: &ValidationResult) -> Vec<String> {
    r.errors
        .iter()
        .chain(r.warnings.iter())
        .filter(|e| {
matches!(e.code, ErrorCode::PersistBatchOpsNotArray)
        })
        .map(|e| format!("{} {}", e.code.as_str(), e.message))
        .collect()
}

fn mapped(tuple: Value) -> Value {
    json!(["array/map", "@payload.rows", ["fn", "r", tuple]])
}

fn update_tuple() -> Value {
    json!(["update", "Row", ["object/get", "@r", "id"], { "status": "done" }])
}

#[test]
fn a_literal_ops_list_of_valid_tuples_is_accepted() {
    let ops = json!([
        ["create", "Row", { "id": "a", "status": "new" }],
        ["update", "Row", "a", { "status": "done" }],
        ["delete", "Row", "a"]
    ]);
    let r = validate(batch(ops), saved_payload());
    assert!(batch_findings(&r).is_empty(), "{:?}", batch_findings(&r));
}

#[test]
fn an_array_map_whose_lambda_builds_a_tuple_is_accepted() {
    let r = validate(batch(mapped(update_tuple())), saved_payload());
    assert!(batch_findings(&r).is_empty(), "{:?}", batch_findings(&r));
}

#[test]
fn an_opaque_array_expression_is_accepted() {
    for ops in [
        json!("@payload.ops"),
        json!(["array/filter", "@payload.ops", ["fn", "o", true]]),
    ] {
        let r = validate(batch(ops), saved_payload());
        assert!(batch_findings(&r).is_empty(), "{:?}", batch_findings(&r));
    }
}

#[test]
fn batch_is_not_read_as_an_entity_name() {
    let r = validate(batch(json!([["delete", "Row", "a"]])), saved_payload());
    assert!(
        !r.errors.iter().any(|e| e.message.contains("'batch'")),
        "{:?}",
        batch_findings(&r)
    );
}





#[test]
fn the_success_payload_is_the_declared_batch_summary() {
    let r = validate(batch(mapped(update_tuple())), saved_payload());
    let not_produced: Vec<_> = r
        .errors
        .iter()
        .filter(|e| e.code == ErrorCode::EmitPayloadNotProduced)
        .map(|e| e.message.clone())
        .collect();
    assert!(not_produced.is_empty(), "{not_produced:?}");
}

#[test]
fn a_success_event_reading_a_field_the_batch_does_not_produce_is_reported() {
    let saved = json!([{ "name": "rows", "type": "number" }]);
    let r = validate(batch(mapped(update_tuple())), saved);
    assert!(
        has(&r, ErrorCode::EmitPayloadNotProduced),
        "{:?}",
        codes(&r)
    );
}

#[test]
fn control_operations_is_an_array_so_declaring_it_a_number_is_a_type_mismatch() {
    let saved = json!([{ "name": "operations", "type": "number" }]);
    let r = validate(batch(mapped(update_tuple())), saved);
    assert!(
        has(&r, ErrorCode::EmitPayloadNotProduced),
        "{:?}",
        codes(&r)
    );
}

fn failed_with(fields: &[&str]) -> Value {
    Value::Array(fields.iter().map(|f| json!({ "name": f, "type": if matches!(*f, "index" | "completedCount") { "number" } else { "string" } })).collect())
}

#[test]
fn a_batch_failure_event_may_declare_the_failing_index_and_the_completed_count() {
    let ops = json!([["create", "Row", { "id": "a" }]]);
    let r = validate_with(batch(ops), saved_payload(), failed_with(&["error", "code", "index", "completedCount"]));
    assert!(!has(&r, ErrorCode::EmitPayloadNotProduced), "{:?}", codes(&r));
}

#[test]
fn control_a_batch_failure_event_cannot_declare_a_field_the_kernel_does_not_send() {
    let ops = json!([["create", "Row", { "id": "a" }]]);
    let r = validate_with(batch(ops), saved_payload(), failed_with(&["error", "totalCount"]));
    assert!(has(&r, ErrorCode::EmitPayloadNotProduced), "{:?}", codes(&r));
}

#[test]
fn control_a_single_persist_failure_has_no_index() {
    let single = json!([["persist", "create", "Row", { "id": "a" }, emit()]]);
    let r = validate_with(single, saved_payload(), failed_with(&["error", "index"]));
    assert!(has(&r, ErrorCode::EmitPayloadNotProduced), "{:?}", codes(&r));
}

fn hero() -> Value {
    json!({
        "name": "Hero", "persistence": "persistent", "collection": "heroes",
        "fields": [
            { "name": "id", "type": "string", "required": true },
            { "name": "fxKind", "type": "enum", "values": ["a", "b"] },
            { "name": "power", "type": "number" }
        ]
    })
}

fn validate_rows(fields: Value, types: Value, effects: Value) -> ValidationResult {
    let schema: OrbitalSchema = from_json_value(&json!({
        "name": "fixture", "version": "1.0.0",
        "orbitals": [{
            "name": "Rows",
            "entity": { "name": "Row", "persistence": "persistent", "collection": "rows", "fields": fields },
            "auxiliaryEntities": [hero()],
            "types": types,
            "traits": [{
                "name": "Writer", "linkedEntity": "Row", 
                "emits": [{ "event": "DONE" }],
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": effects }]
                }
            }],
            "pages": []
        }]
    }))
    .expect("schema");
    validate_comprehensive_without_services(&schema)
}

fn row_fields() -> Value {
    json!([
        { "name": "id", "type": "string", "required": true },
        { "name": "title", "type": "string", "required": true },
        { "name": "count", "type": "int" },
        { "name": "hero", "type": "relation", "relation": { "entity": "Hero", "cardinality": "one" } }
    ])
}

fn with_code(r: &ValidationResult, code: ErrorCode) -> Vec<String> {
    r.errors.iter().filter(|e| e.code == code).map(|e| e.message.clone()).collect()
}

fn persist_create(data: Value) -> Value {
    json!([["persist", "create", "Row", data]])
}





#[test]
fn a_computed_record_set_into_a_relation_field_is_checked_against_the_related_entity() {
    let set = |value: Value| json!([["set", "@entity.hero", value]]);
    let computed = |literal: Value| json!(["if", ["=", 1, 1], literal, {}]);
    let mismatches = |r: &ValidationResult| -> Vec<String> {
        r.errors.iter().filter(|e| e.code == ErrorCode::SetReturnTypeMismatch).map(|e| e.message.clone()).collect()
    };
    for (label, bad) in [
        ("wrong field type", json!({ "power": "high" })),
        ("unknown field", json!({ "bogus": 1 })),
        ("null into non-nullable", json!({ "power": null })),
    ] {
        let r = validate_rows(row_fields(), json!({}), set(computed(bad)));
        assert_eq!(mismatches(&r).len(), 1, "{label}: {:?} {:?}", codes(&r), mismatches(&r));
    }
    for ok in [json!({ "fxKind": "a", "power": 3 }), json!({}), json!({ "id": "h1" })] {
        let r = validate_rows(row_fields(), json!({}), set(computed(ok.clone())));
        assert!(mismatches(&r).is_empty(), "{ok}: {:?} {:?}", codes(&r), mismatches(&r));
    }
}

#[test]
fn a_relation_read_set_into_a_relation_field_of_the_same_entity_is_accepted() {
    let copy = json!([["set", "@entity.hero", ["object/get", "@entity", "hero"]]]);
    let mut fields = row_fields();
    fields[3]["required"] = json!(true);
    let r = validate_rows(fields, json!({}), copy.clone());
    assert!(with_code(&r, ErrorCode::SetReturnTypeMismatch).is_empty(), "{:?} {:?}", codes(&r), with_code(&r, ErrorCode::SetReturnTypeMismatch));
    let r = validate_rows(row_fields(), json!({}), copy);
    assert_eq!(with_code(&r, ErrorCode::SetReturnTypeMismatch).len(), 1, "control: a relation that may be absent reads as optional: {:?}", codes(&r));
}

#[test]
fn a_relation_read_of_another_entity_set_into_a_relation_field_is_rejected() {
    let mut fields = row_fields();
    fields.as_array_mut().expect("fields").push(json!({ "name": "parent", "type": "relation", "relation": { "entity": "Row", "cardinality": "one" } }));
    let r = validate_rows(fields, json!({}), json!([["set", "@entity.hero", ["object/get", "@entity", "parent"]]]));
    assert_eq!(with_code(&r, ErrorCode::SetReturnTypeMismatch).len(), 1, "{:?} {:?}", codes(&r), with_code(&r, ErrorCode::SetReturnTypeMismatch));
}

#[test]
fn a_literal_record_set_into_a_relation_field_is_left_to_the_std_lint() {
    for literal in [json!({ "power": "high" }), json!({ "bogus": 1 }), json!({ "power": null })] {
        let r = validate_rows(row_fields(), json!({}), json!([["set", "@entity.hero", literal.clone()]]));
        assert!(
            r.errors.iter().all(|e| e.code != ErrorCode::SetReturnTypeMismatch && e.code != ErrorCode::SetValueTypeMismatch),
            "{literal}: {:?}",
            codes(&r)
        );
    }
}

#[test]
fn json_parse_naming_no_declared_type_is_reported_in_effects_and_declared_types_pass() {
    let parse = |shape: &str| json!([["set", "@entity.title", ["object/get", ["json/parse", "{}", shape], "t", ""]]]);
    let types = json!({ "Point": [{ "name": "t", "type": "string" }] });
    let unknown = validate_rows(row_fields(), types.clone(), parse("Nope"));
    let found = with_code(&unknown, ErrorCode::OperatorArgTypeMismatch);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].contains("`Nope`"), "{found:?}");
    let declared = validate_rows(row_fields(), types, parse("Point"));
    assert!(with_code(&declared, ErrorCode::OperatorArgTypeMismatch).is_empty(), "{:?}", codes(&declared));
}

fn mixed(r: &ValidationResult) -> bool {
    r.errors.iter().any(|e| e.code == ErrorCode::DispatchMixedResidence)
}

#[test]
fn an_arm_persisting_a_browser_entity_and_a_server_entity_is_a_mixed_residence_error() {
    let effects = json!([
        ["persist", "batch", [["create", "Draft", { "id": "d" }]], emit()],
        ["persist", "create", "Row", { "id": "r" }]
    ]);
    assert!(mixed(&validate(effects, saved_payload())));
    let one_batch = batch(json!([["create", "Draft", { "id": "d" }], ["create", "Row", { "id": "r" }]]));
    assert!(mixed(&validate(one_batch, saved_payload())));
}

#[test]
fn control_an_all_browser_arm_an_all_server_arm_and_alternative_branches_are_clean() {
    let browser = json!([["persist", "create", "Draft", { "id": "d" }]]);
    let server = json!([["persist", "create", "Row", { "id": "r" }]]);
    let branches = json!([["if", "@payload.local",
        ["persist", "create", "Draft", { "id": "d" }],
        ["persist", "create", "Row", { "id": "r" }]]]);
    for effects in [browser, server, branches] {
        assert!(!mixed(&validate(effects, saved_payload())));
    }
}

fn validate_tick(dispatch: Option<&str>, background: bool) -> ValidationResult {
    let mut tr = json!({
        "name": "Ticker", "linkedEntity": "Row",
        "ticks": [{ "name": "beat", "interval": 1000, "runsInBackground": background, "effects": [["persist", "create", "Row", { "id": "r" }]] }],
        "stateMachine": {
            "states": [{ "name": "idle", "isInitial": true }],
            "events": [{ "key": "INIT" }],
            "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [] }]
        }
    });
    if let Some(d) = dispatch {
        tr["dispatch"] = json!(d);
    }
    let schema = json!({
        "name": "fixture", "version": "1.0.0",
        "orbitals": [{ "name": "Rows", "entity": row(), "auxiliaryEntities": [draft()], "traits": [tr], "pages": [] }]
    });
    let schema: OrbitalSchema = from_json_value(&schema).expect("schema");
    validate_comprehensive_without_services(&schema)
}

fn client_tick_refused(r: &ValidationResult) -> bool {
    r.errors.iter().any(|e| e.code == ErrorCode::ClientTickServerEffect)
}

#[test]
fn a_browser_run_tick_reaching_server_work_is_refused() {
    let r = validate_tick(Some("client"), false);
    assert!(client_tick_refused(&r), "{:?}", codes(&r));
}

#[test]
fn control_a_background_tick_reaching_server_work_is_not_refused() {
    let r = validate_tick(Some("client"), true);
    assert!(!client_tick_refused(&r), "{:?}", codes(&r));
}

#[test]
fn control_a_server_trait_tick_reaching_server_work_is_not_refused() {
    let r = validate_tick(None, false);
    assert!(!client_tick_refused(&r), "{:?}", codes(&r));
}
