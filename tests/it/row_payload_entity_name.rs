//! G-CROSS-1052: a list's row click sends `row: @entity`; a trait may type that
//! row by the name of an entity the program declares but does not inline in the
//! file (a bare `entity TimeEntry` import), and the check must accept it. The
//! name is resolved against the declared entities, never guessed from its form.

use orbital_compiler::phases::validation::{render_ui, ValidationContext};
use orbital_core_base::json_value::from_json_value;
use orbital_core_base::schema::OrbitalSchema;
use serde_json::{json, Value};

const MISMATCH: &str = "ORB_RUI_EVENT_BINDING_PAYLOAD_MISMATCH";

fn errors(row_type: &str, declared: &[&str]) -> Vec<String> {
    let schema: Value = json!({
        "name": "App",
        "orbitals": [{
            "name": "HoursOrbital",
            "entity": {
                "name": "HoursView",
                "persistence": "runtime",
                "fields": [{ "name": "id", "type": "string" }]
            },
            "traits": [{
                "name": "HoursGate",
                "linkedEntity": "HoursView",
                "emits": [{ "event": "HOURS_ROW_PICK", "payloadSchema": [
                    { "name": "id", "type": "string", "required": true },
                    { "name": "row", "type": row_type, "required": true }
                ] }],
                "stateMachine": {
                    "initial": "idle",
                    "states": [{ "name": "idle" }],
                    "transitions": [{
                        "from": "idle", "to": "idle", "event": "INIT",
                        "effects": [["render-ui", "main", {
                            "type": "table-view",
                            "entity": "@payload.data",
                            "columns": [{ "key": "hours", "header": "Hours" }],
                            "itemClickEvent": "HOURS_ROW_PICK"
                        }]]
                    }]
                }
            }],
            "pages": []
        }]
    });
    let schema: OrbitalSchema = from_json_value(&schema).expect("schema fixture must deserialize");
    let mut ctx = ValidationContext::new();
    ctx.entity_names.extend(declared.iter().map(|n| n.to_string()));
    render_ui::validate_all_render_ui(&schema, &mut ctx);
    ctx.result.errors.iter().map(|e| e.code.as_str().to_string()).collect()
}

#[test]
fn a_row_typed_by_an_imported_entity_name_passes() {
    let errs = errors("TimeEntry", &["TimeEntry"]);
    assert!(!errs.iter().any(|c| c == MISMATCH), "got {errs:?}");
}

#[test]
fn edge_a_required_entity_name_passes() {
    let errs = errors("TimeEntry!", &["TimeEntry"]);
    assert!(!errs.iter().any(|c| c == MISMATCH), "got {errs:?}");
}

#[test]
fn control_a_row_typed_as_a_number_is_rejected() {
    let errs = errors("number", &["TimeEntry"]);
    assert!(errs.iter().any(|c| c == MISMATCH), "got {errs:?}");
}

#[test]
fn control_an_undeclared_type_name_is_rejected() {
    let errs = errors("TimeEntry", &[]);
    assert!(errs.iter().any(|c| c == MISMATCH), "got {errs:?}");
}
