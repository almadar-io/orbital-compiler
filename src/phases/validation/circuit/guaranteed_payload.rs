//! The payload fields every producer of an event guarantees. Owned by `orbital_core_eval::type_scope::guaranteed_payload`.

#[cfg(test)]
pub(crate) use orbital_core_eval::type_scope::guaranteed_payload::guaranteed_payload_fields;
#[cfg(test)]
pub(crate) use orbital_core_eval::type_scope::guaranteed_payload::RUNS;

#[cfg(test)]
mod tests {
    use orbital_core_base::json_value::{from_json_str};
    use crate::phases::validation::ErrorCode;

    fn null_operands(read: &str, other_trait: &str) -> usize {
        let program: orbital_core_base::schema::OrbitalSchema = from_json_str(&format!(
            r#"{{ "name": "App", "version": "1.0.0", "orbitals": [{{ "name": "O",
              "entity": {{ "name": "Doc", "persistence": "persistent", "collection": "docs", "fields": [
                {{ "name": "id", "type": "string" }}, {{ "name": "title", "type": "string" }} ] }},
              "traits": [{{ "name": "T", "linkedEntity": "Doc", "stateMachine": {{
                "states": [{{ "name": "idle", "isInitial": true }}],
                "events": [{{ "key": "SAVE" }}, {{ "key": "SaveFailed", "payloadSchema": [
                  {{ "name": "error", "type": "string" }}, {{ "name": "code", "type": "string" }} ] }}],
                "transitions": [
                  {{ "from": "idle", "to": "idle", "event": "SAVE",
                    "effects": [["persist", "create", "Doc", {{ "title": "x" }}, {{ "emit": {{ "failure": "SaveFailed" }} }}]] }},
                  {{ "from": "idle", "to": "idle", "event": "SaveFailed",
                    "effects": [["set", "@entity.title", ["str/concat", "failed: ", "@payload.{read}"]]] }}
                ] }} }}{other_trait}],
              "pages": [{{ "name": "P", "path": "/p", "traits": [{{ "ref": "T" }}] }}] }}] }}"#
        ))
        .expect("program");
        crate::phases::validation::validate_comprehensive_without_services(&program)
            .errors
            .iter()
            .filter(|e| e.code == ErrorCode::OperatorNullOperand)
            .count()
    }

    fn emitter(payload: &str) -> String {
        format!(
            r#", {{ "name": "U", "linkedEntity": "Doc", "stateMachine": {{
              "states": [{{ "name": "idle", "isInitial": true }}],
              "events": [{{ "key": "GO" }}],
              "transitions": [{{ "from": "idle", "to": "idle", "event": "GO", "effects": [["emit", "SaveFailed", {payload}]] }}] }} }}"#
        )
    }

    #[test]
    fn a_field_every_failure_producer_guarantees_is_present() {
        assert_eq!(null_operands("error", ""), 0);
    }

    #[test]
    fn control_a_field_the_failure_contract_leaves_optional_stays_optional() {
        assert_eq!(null_operands("code", ""), 1);
    }

    #[test]
    fn control_an_explicit_emit_without_the_field_keeps_it_optional() {
        assert_eq!(null_operands("error", &emitter(r#"{ "code": "x" }"#)), 1);
    }

    #[test]
    fn an_explicit_emit_that_sets_the_field_keeps_the_guarantee() {
        assert_eq!(
            null_operands("error", &emitter(r#"{ "error": "boom" }"#)),
            0
        );
    }

    #[test]
    fn a_failure_event_published_as_external_keeps_the_guarantee() {
        // std-help-article: `HelpArticleViewCountFailed -> external { error : string }` in emits.
        let published = r#", { "name": "P", "linkedEntity": "Doc",
            "emits": [{ "event": "SaveFailed", "scope": "external", "payloadSchema": [{ "name": "error", "type": "string" }] }],
            "stateMachine": { "states": [{ "name": "idle", "isInitial": true }], "transitions": [] } }"#;
        assert_eq!(null_operands("error", published), 0);
    }

    #[test]
    fn an_explicit_emit_of_a_call_that_cannot_answer_null_keeps_the_guarantee() {
        // std-alummaalraqamia's over-cap failure: `(emit OverviewMigrationLoadFailed { error: (str/concat …) })`.
        assert_eq!(
            null_operands(
                "error",
                &emitter(r#"{ "error": ["str/concat", "over the cap: ", "100"] }"#)
            ),
            0
        );
        assert_eq!(
            null_operands(
                "error",
                &emitter(r#"{ "error": ["str/to-number", "100"] }"#)
            ),
            1,
            "control: a failable operator can answer null"
        );
    }

    fn routed(required: bool) -> usize {
        // std-wiki-page: `WikiAttachmentStorage.STORAGE_FAILED -> WikiAttachmentStorageFailed`, std-storage declaring
        // `STORAGE_FAILED -> external { message : string! }`.
        let program: orbital_core_base::schema::OrbitalSchema = from_json_str(&format!(
            r#"{{ "name": "App", "version": "1.0.0", "orbitals": [{{ "name": "O",
              "entity": {{ "name": "Doc", "fields": [ {{ "name": "id", "type": "string" }}, {{ "name": "title", "type": "string" }} ] }},
              "traits": [
                {{ "name": "Store", "linkedEntity": "Doc",
                  "emits": [{{ "event": "STORE_FAILED", "scope": "external", "payloadSchema": [
                    {{ "name": "message", "type": "string", "required": {required} }} ] }}],
                  "stateMachine": {{ "states": [{{ "name": "idle", "isInitial": true }}], "events": [{{ "key": "GO" }}],
                    "transitions": [{{ "from": "idle", "to": "idle", "event": "GO",
                      "effects": [["emit", "STORE_FAILED", {{ "message": "refused" }}]] }}] }} }},
                {{ "name": "Page", "linkedEntity": "Doc",
                  "listens": [{{ "event": "STORE_FAILED", "source": {{ "kind": "trait", "trait": "Store" }}, "triggers": "LocalFailed" }}],
                  "stateMachine": {{ "states": [{{ "name": "idle", "isInitial": true }}],
                    "events": [{{ "key": "LocalFailed", "payloadSchema": [{{ "name": "message", "type": "string" }}] }}],
                    "transitions": [{{ "from": "idle", "to": "idle", "event": "LocalFailed",
                      "effects": [["set", "@entity.title", ["str/concat", "failed: ", "@payload.message"]]] }}] }} }}
              ],
              "pages": [{{ "name": "P", "path": "/p", "traits": [{{ "ref": "Page" }}, {{ "ref": "Store" }}] }}] }}] }}"#
        ))
        .expect("program");
        crate::phases::validation::validate_comprehensive_without_services(&program)
            .errors
            .iter()
            .filter(|e| e.code == ErrorCode::OperatorNullOperand)
            .count()
    }

    fn forwarded(listen: &str, consumer_effects: &str, required: bool) -> usize {
        let program: orbital_core_base::schema::OrbitalSchema = from_json_str(&format!(
            r#"{{ "name": "App", "version": "1.0.0", "orbitals": [{{ "name": "O",
              "entity": {{ "name": "Doc", "fields": [ {{ "name": "id", "type": "string" }}, {{ "name": "title", "type": "string" }} ] }},
              "traits": [
                {{ "name": "Store", "linkedEntity": "Doc",
                  "emits": [{{ "event": "STORE_FAILED", "scope": "external", "payloadSchema": [
                    {{ "name": "message", "type": "string", "required": {required} }} ] }}],
                  "stateMachine": {{ "states": [{{ "name": "idle", "isInitial": true }}], "events": [{{ "key": "GO" }}],
                    "transitions": [{{ "from": "idle", "to": "idle", "event": "GO",
                      "effects": [["emit", "STORE_FAILED", {{ "message": "refused" }}]] }}] }} }},
                {{ "name": "Page", "linkedEntity": "Doc",
                  "listens": [{listen}],
                  "stateMachine": {{ "states": [{{ "name": "idle", "isInitial": true }}],
                    "events": [{{ "key": "LocalFailed", "payloadSchema": [{{ "name": "message", "type": "string" }}, {{ "name": "error", "type": "string" }}] }},
                               {{ "key": "LoadFailed", "payloadSchema": [{{ "name": "error", "type": "string" }}] }}],
                    "transitions": [{consumer_effects},
                      {{ "from": "idle", "to": "idle", "event": "LoadFailed",
                        "effects": [["set", "@entity.title", ["str/concat", "failed: ", "@payload.error"]]] }}] }} }}
              ],
              "pages": [{{ "name": "P", "path": "/p", "traits": [{{ "ref": "Page" }}, {{ "ref": "Store" }}] }}] }}] }}"#
        ))
        .expect("program");
        crate::phases::validation::validate_comprehensive_without_services(&program)
            .errors
            .iter()
            .filter(|e| e.code == ErrorCode::OperatorNullOperand)
            .count()
    }

    #[test]
    fn a_mapped_route_carries_a_field_copied_from_a_required_source_field() {
        // std-service-research-assistant: `BEARER_API_FAILED -> ResearchCustomBearerApiFailed with { error: ?message }`.
        let listen = r#"{ "event": "STORE_FAILED", "source": { "kind": "trait", "trait": "Store" }, "triggers": "LoadFailed", "payloadMapping": { "error": "@payload.message" } }"#;
        let none = r#"{ "from": "idle", "to": "idle", "event": "LocalFailed", "effects": [] }"#;
        assert_eq!(forwarded(listen, none, true), 0);
        assert_eq!(
            forwarded(listen, none, false),
            1,
            "control: the source field may be missing"
        );
    }

    #[test]
    fn an_emit_forwarding_a_guaranteed_payload_field_keeps_the_guarantee() {
        // std-wiki-page: `WikiAttachmentStorageFailed -> (emit WikiAttachmentLoadFailed { error: ?message })`.
        let listen = r#"{ "event": "STORE_FAILED", "source": { "kind": "trait", "trait": "Store" }, "triggers": "LocalFailed" }"#;
        let forward = r#"{ "from": "idle", "to": "idle", "event": "LocalFailed", "effects": [["emit", "LoadFailed", { "error": "@payload.message" }]] }"#;
        assert_eq!(forwarded(listen, forward, true), 0);
        assert_eq!(
            forwarded(listen, forward, false),
            1,
            "control: forwarding a field that may be missing guarantees nothing"
        );
    }

    #[test]
    fn a_routed_event_carries_the_fields_its_emitter_declares_required() {
        assert_eq!(routed(true), 0);
        assert_eq!(
            routed(false),
            1,
            "control: an emitter that leaves the field optional guarantees nothing"
        );
    }

    #[test]
    fn a_route_names_its_emitter_by_source_not_by_a_dotted_event() {
        // The composed program carries `event: "STORE_FAILED"` with `source: { trait: "Store" }`; a listen with no
        // source could come from any trait, so it guarantees nothing.
        let sourced = r#"{ "event": "STORE_FAILED", "source": { "kind": "trait", "trait": "Store" }, "triggers": "LoadFailed", "payloadMapping": { "error": "@payload.message" } }"#;
        let unsourced = r#"{ "event": "STORE_FAILED", "triggers": "LoadFailed", "payloadMapping": { "error": "@payload.message" } }"#;
        let none = r#"{ "from": "idle", "to": "idle", "event": "LocalFailed", "effects": [] }"#;
        assert_eq!(forwarded(sourced, none, true), 0);
        assert_eq!(
            forwarded(unsourced, none, true),
            1,
            "control: an unsourced listen has no known emitter"
        );
    }

    fn consumers(count: usize, optional: bool) -> orbital_core_base::schema::OrbitalSchema {
        let required = if optional { "false" } else { "true" };
        let pages: Vec<String> = (0..count)
            .map(|i| {
                format!(
                    r#"{{ "name": "Page{i}", "linkedEntity": "Doc",
                  "listens": [{{ "event": "STORE_FAILED", "source": {{ "kind": "trait", "trait": "Store" }}, "triggers": "LocalFailed" }}],
                  "stateMachine": {{ "states": [{{ "name": "idle", "isInitial": true }}],
                    "events": [{{ "key": "LocalFailed", "payloadSchema": [{{ "name": "message", "type": "string", "required": {required} }}] }}],
                    "transitions": [{{ "from": "idle", "to": "idle", "event": "LocalFailed",
                      "effects": [["set", "@entity.title", ["str/concat", "failed: ", "@payload.message"]]] }}] }} }}"#
                )
            })
            .collect();
        from_json_str(&format!(
            r#"{{ "name": "App", "version": "1.0.0", "orbitals": [{{ "name": "O",
              "entity": {{ "name": "Doc", "fields": [ {{ "name": "id", "type": "string" }}, {{ "name": "title", "type": "string" }} ] }},
              "traits": [
                {{ "name": "Store", "linkedEntity": "Doc",
                  "emits": [{{ "event": "STORE_FAILED", "scope": "external", "payloadSchema": [
                    {{ "name": "message", "type": "string", "required": true }} ] }}],
                  "stateMachine": {{ "states": [{{ "name": "idle", "isInitial": true }}], "events": [{{ "key": "GO" }}],
                    "transitions": [{{ "from": "idle", "to": "idle", "event": "GO",
                      "effects": [["emit", "STORE_FAILED", {{ "message": "refused" }}]] }}] }} }},
                {pages}
              ],
              "pages": [{{ "name": "P", "path": "/p", "traits": [{{ "ref": "Store" }}, {{ "ref": "Page0" }}] }}] }}] }}"#,
            pages = pages.join(",\n")
        ))
        .expect("program")
    }

    fn runs_while(f: impl FnOnce()) -> usize {
        super::RUNS.with(|r| r.set(0));
        f();
        super::RUNS.with(|r| r.get())
    }

    #[test]
    fn the_program_wide_analysis_runs_once_per_pass_not_once_per_trait() {
        let shapes = |count: usize| {
            let mut program = consumers(count, true);
            runs_while(|| {
                crate::phases::validation::effect::record_declared_shapes(&mut program)
                    .expect("shapes")
            })
        };
        assert_eq!(shapes(3), 0, "recording shapes reads no payloads");
        assert_eq!(shapes(6), 0, "recording shapes reads no payloads");
        let validate = |count: usize| {
            let program = consumers(count, true);
            runs_while(|| {
                crate::phases::validation::validate_comprehensive_without_services(&program);
            })
        };
        assert_eq!(
            validate(3),
            validate(6),
            "validation runs it a fixed number of times, whatever the trait count"
        );
    }

    #[test]
    fn control_a_program_without_optional_payload_fields_never_runs_it() {
        let mut program = consumers(6, false);
        assert_eq!(
            runs_while(
                || crate::phases::validation::effect::record_declared_shapes(&mut program)
                    .expect("shapes")
            ),
            0
        );
    }

    #[test]
    fn control_an_explicit_emit_of_a_binding_does_not_guarantee_the_field() {
        assert_eq!(
            null_operands("error", &emitter(r#"{ "error": "@entity.title" }"#)),
            1
        );
    }
}
