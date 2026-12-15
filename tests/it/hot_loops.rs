//! `[hot]` (P-039): the loops under a hot transition or tick, each compiled to an island or refused with why, and
//! written into the resolved output the lint input reads.

use super::step_typing::force_sim_schema;
use orbital_compiler::island::{hot_loops_of, HotLoop};
use orbital_core_base::schema::OrbitalSchema;

const UNIT: &str = "orbitals[0].traits[0].stateMachine.transitions[1]";

fn edited(edit: impl Fn(&mut serde_json::Value)) -> OrbitalSchema {
    let mut json = serde_json::to_value(force_sim_schema()).expect("writes");
    edit(&mut json);
    serde_json::from_value(json).expect("a schema")
}

fn request(json: &mut serde_json::Value) -> &mut serde_json::Value {
    json["orbitals"][0]["traits"][0]["stateMachine"]["transitions"]
        .as_array_mut()
        .expect("transitions")
        .iter_mut()
        .find(|t| t["event"] == "FORCE_SIM_REQUEST")
        .expect("FORCE_SIM_REQUEST")
}

fn hot() -> OrbitalSchema {
    edited(|json| request(json)["hot"] = serde_json::Value::Bool(true))
}

fn loops(schema: &OrbitalSchema) -> Vec<HotLoop> {
    let all = hot_loops_of(schema);
    assert_eq!(all.keys().collect::<Vec<_>>(), vec![UNIT], "{all:?}");
    all[UNIT].clone()
}

#[test]
fn a_hot_transition_reports_its_settle_loop_compiled() {
    let loops = loops(&hot());
    assert!(
        loops
            .iter()
            .any(|l| l.operator == "array/reduce" && l.compiled && l.reason.is_empty()),
        "{loops:#?}"
    );
}

#[test]
fn control_an_unmarked_program_reports_nothing() {
    assert!(hot_loops_of(&force_sim_schema()).is_empty());
}

#[test]
fn a_hot_loop_that_cannot_compile_names_why() {
    let schema = edited(|json| {
        let t = request(json);
        t["hot"] = serde_json::Value::Bool(true);
        t["effects"] = serde_json::json!([["let", [["names", ["array/map", "@payload.bodies", ["fn", "b", ["str/concat", "@b.id", "!"]]]]], ["emit", "FORCE_SIM_DONE", { "key": "@payload.key", "bodies": [] }]]]);
    });
    let loops = loops(&schema);
    assert_eq!(loops.len(), 1, "{loops:#?}");
    assert!(
        !loops[0].compiled && loops[0].reason.starts_with("it reads a String value"),
        "{loops:#?}"
    );
    assert_eq!(
        (loops[0].at.as_str(), loops[0].operator.as_str()),
        ("effects[0]", "array/map")
    );
}

#[test]
fn a_loop_no_let_binds_is_reported_as_not_bound() {
    let schema = edited(|json| {
        let t = request(json);
        t["hot"] = serde_json::Value::Bool(true);
        t["effects"] = serde_json::json!([["emit", "FORCE_SIM_DONE", { "key": "@payload.key", "bodies": ["array/map", "@payload.bodies", ["fn", "b", { "id": "@b.id", "x": "@b.x", "y": "@b.y" }]] }]]);
    });
    let loops = loops(&schema);
    assert_eq!(loops.len(), 1, "{loops:#?}");
    assert!(
        !loops[0].compiled && loops[0].reason.contains("`let`"),
        "{loops:#?}"
    );
}

#[test]
fn a_hot_line_with_no_loop_is_listed_empty() {
    let schema = edited(|json| {
        let t = request(json);
        t["hot"] = serde_json::Value::Bool(true);
        t["effects"] = serde_json::json!([["emit", "FORCE_SIM_DONE", { "key": "@payload.key", "bodies": [] }]]);
    });
    assert!(loops(&schema).is_empty());
}

#[test]
fn the_resolved_output_carries_hot_loops_on_the_hot_transition_only() {
    let value = orbital_compiler::phases::lazy::resolved_value(&hot()).expect("serializes");
    let json = serde_json::to_value(&value).expect("json");
    let transitions = json["orbitals"][0]["traits"][0]["stateMachine"]["transitions"]
        .as_array()
        .expect("transitions");
    for t in transitions {
        assert_eq!(
            t.get("hotLoops").is_some(),
            t["event"] == "FORCE_SIM_REQUEST",
            "{t}"
        );
    }
}
