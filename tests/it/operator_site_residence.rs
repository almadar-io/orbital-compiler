//! A program's `_metadata.operatorSites` places its custom operators: the residence checks read the same table the
//! kernel does.

use orbital_compiler::phases::validation::{validate_comprehensive_without_services, ErrorCode};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::OrbitalSchema;
use serde_json::json;

fn program(site: &str) -> OrbitalSchema {
    from_json_value(&json!({
        "name": "fixture", "version": "1.0.0",
        "_metadata": { "operatorSites": { "acme/ping": site } },
        "orbitals": [{
            "name": "Rows",
            "entity": { "name": "Row", "persistence": "persistent", "collection": "rows", "fields": [{ "name": "id", "type": "string", "required": true }] },
            "auxiliaryEntities": [{ "name": "Draft", "persistence": "persistent", "collection": "drafts", "browser": true, "fields": [{ "name": "id", "type": "string", "required": true }] }],
            "traits": [{
                "name": "Mixer", "linkedEntity": "Row",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [
                        ["persist", "create", "Draft", { "id": "d" }],
                        ["acme/ping"]
                    ] }]
                }
            }],
            "pages": []
        }]
    }))
    .expect("schema")
}

fn mixed(site: &str) -> bool {
    validate_comprehensive_without_services(&program(site)).errors.iter().any(|e| e.code == ErrorCode::DispatchMixedResidence)
}

#[test]
fn a_custom_operator_the_program_places_on_the_server_mixes_with_browser_rows() {
    assert!(mixed("server"));
}

#[test]
fn control_the_same_operator_placed_on_the_client_does_not_mix() {
    assert!(!mixed("client"));
}
