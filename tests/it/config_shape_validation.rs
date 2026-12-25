//! Integration tests for `ORB_T_CONFIG_SHAPE_MISMATCH`.
//!
//! The shape validator runs on every trait's `config { ... }` block and
//! checks each declared field's `default` value against the typed
//! carriers populated by the lolo lowerer (`items` for `[T]` array
//! slots, `properties` for object slots, `values` for closed-string
//! enums). Bindings like `@entity.X` / `@config.X` are late-bound and
//! pass the static check.

use orbital_core_base::json_value::{from_json_value};
use orbital_compiler::phases::validation::{validate_comprehensive_without_services, ErrorCode};
use std::sync::Arc;
use orbital_core_base::schema::{
    ConfigField, EntityDefinition, EntityRef, FieldDefinition, FieldType, Orbital, OrbitalSchema,
    SExpression, StateDefinition, StateMachine, StringOrArray, TraitDefinition, TraitReference,
    TransitionDefinition,
};
use orbital_core_base::collections::IndexMap;

// ============================================================================
// Helpers
// ============================================================================

fn metric_spec_items() -> FieldDefinition {
    let mut props: orbital_core_base::collections::IndexMap<String, FieldDefinition> = orbital_core_base::collections::IndexMap::default();
    props.insert(
        "label".to_string(),
        FieldDefinition {
            nullable: None,
            additional_properties: None,
            mock: None,
            merged_from: None,
            name: Some("label".to_string()),
            field_type: FieldType::String,
            required: Some(true),
            primary_key: None,
            unique: None,
            default: None,
            values: None,
            relation: None,
            items: None,
            properties: None,
            intrinsic: None,
            description: None,
            synonyms: None,
            projected_from: None,
            record: None,
            derived: None,
            update: None,
        },
    );
    props.insert(
        "value".to_string(),
        FieldDefinition {
            nullable: None,
            additional_properties: None,
            mock: None,
            merged_from: None,
            name: Some("value".to_string()),
            field_type: FieldType::Number,
            required: None,
            primary_key: None,
            unique: None,
            default: None,
            values: None,
            relation: None,
            items: None,
            properties: None,
            intrinsic: None,
            description: None,
            synonyms: None,
            projected_from: None,
            record: None,
            derived: None,
            update: None,
        },
    );
    props.insert(
        "format".to_string(),
        FieldDefinition {
            nullable: None,
            additional_properties: None,
            mock: None,
            merged_from: None,
            name: Some("format".to_string()),
            field_type: FieldType::String,
            required: None,
            primary_key: None,
            unique: None,
            default: None,
            values: Some(vec![
                "number".to_string(),
                "currency".to_string(),
                "percent".to_string(),
            ]),
            relation: None,
            items: None,
            properties: None,
            intrinsic: None,
            description: None,
            synonyms: None,
            projected_from: None,
            record: None,
            derived: None,
            update: None,
        },
    );
    props.insert(
        "value".to_string(),
        FieldDefinition {
            nullable: None,
            additional_properties: None,
            mock: None,
            merged_from: None,
            name: Some("value".to_string()),
            field_type: FieldType::Number,
            required: None,
            primary_key: None,
            unique: None,
            default: None,
            values: None,
            relation: None,
            items: None,
            properties: None,
            intrinsic: None,
            description: None,
            synonyms: None,
            projected_from: None,
            record: None,
            derived: None,
            update: None,
        },
    );
    props.insert(
        "format".to_string(),
        FieldDefinition {
            nullable: None,
            additional_properties: None,
            mock: None,
            merged_from: None,
            name: Some("format".to_string()),
            field_type: FieldType::String,
            required: None,
            primary_key: None,
            unique: None,
            default: None,
            values: Some(vec![
                "number".to_string(),
                "currency".to_string(),
                "percent".to_string(),
            ]),
            relation: None,
            items: None,
            properties: None,
            intrinsic: None,
            description: None,
            synonyms: None,
            projected_from: None,
            record: None,
            derived: None,
            update: None,
        },
    );
    FieldDefinition {
        nullable: None,
        additional_properties: None,
        mock: None,
        merged_from: None,
        name: None,
        field_type: FieldType::Object,
        required: None,
        primary_key: None,
        unique: None,
        default: None,
        values: None,
        relation: None,
        items: None,
        properties: Some(props.into()),
        intrinsic: None,
        description: None,
        synonyms: None,
        projected_from: None,
        record: None,
        derived: None,
        update: None,
    }
}

fn schema_with_config(config: orbital_core_base::collections::IndexMap<String, ConfigField>) -> OrbitalSchema {
    let entity = EntityDefinition {
        timestamps: None,
        soft_delete: None,
        description: None,
        visual_prompt: None,
        asset_ref: None,
        store: None,
        shared: false,
        identity: false,
        browser: false,
        locale_instances: None,
        read_policy: None,
        create_policy: None,
        update_policy: None,
        delete_policy: None,
        access_waivers: None,
        name: "Dashboard".to_string(),
        collection: Some("dashboards".to_string()),
        persistence: None,
        fields: (vec![FieldDefinition {
            nullable: None,
            additional_properties: None,
            mock: None,
            merged_from: None,
            name: Some("id".to_string()),
            field_type: FieldType::String,
            required: Some(true),
            primary_key: Some(true),
            unique: None,
            default: None,
            values: None,
            relation: None,
            items: None,
            properties: None,
            intrinsic: None,
            description: None,
            synonyms: None,
            projected_from: None,
            record: None,
            derived: None,
            update: None,
        }]).into(),
        instances: None,
        id: None,
        invariants: None,
        indexes: None,
    };
    let trait_def = TraitDefinition { use_view: Default::default(), dropped_listens: None,
        dispatch: None,
        effect_row: None,
        type_params: None,
        type_args: None,
        name: "KpiStats".to_string(),
        entity_rebindable: None,
        entity_contract: None,
        linked_entity: Some("Dashboard".to_string()),
        description: None,
        state_machine: StateMachine {
            states: vec![StateDefinition {
                name: orbital_core_base::schema::NonEmptyText::lit("idle"),
                is_initial: Some(true),
                is_terminal: None,
                description: None,
                time_bound_ms: None,
                holds: None,
            }],
            events: Some(vec![]),
            transitions: vec![TransitionDefinition {
                event_id: None,
                from: StringOrArray::Single("idle".to_string()),
                to: "idle".to_string(),
                event: "INIT".to_string(),
                guard: None,
                effects: Some(vec![]),
                ensures: None,
                await_render: None,
            }],
        }.into(),
        emits: None,
        listens: None,
        ticks: None,
        config: Some(config),
        data_entities: None,
        source_declaration: None,
        source_behavior: None,
        source_entity_definition: None,
        id: None,
        linked_entity_id: None,
        entity_ref_ids: None,
        trait_embed_ids: None,
    };
    OrbitalSchema {
        type_contract_version: None,
        resolved: None,        types: None,
        store: None,
        theme_definitions: None,
        themes: None,
        site: None,
        public_dir: None,
        locales: None,
        format_locale: None,
        currency: None,
        sign_up: false,
        messages: None,
        lazy_pages: None,
        theme: None,
        name: "TestApp".to_string(),
        version: Some("0.1.0".to_string()),
        description: None,
        orbitals: vec![Orbital {
            spec: false,
            types: None,
            name: "TestOrbital".to_string(),
            uses: None,
            expects: None,
            theme: None,
            services: None,
            entity: EntityRef::Inline(entity),
            auxiliary_entities: None,
            traits: vec![TraitReference::Inline(Arc::new(trait_def))],
            pages: None,
            emits: None,
            listens: None,
            exposes: None,
            domain_context: None,
            os_grants: None,
            design: None,
            id: None,
            reference: None,
            config: None,
        }],
        metadata: None,
        ledger: None,
        dispatch_kernel: None,
        trace: None,
        schema_version: None,
        config: None,
    egress: None,
    inbound: None,
    hosts: None,
    os_grants: None,
    deployment: None,
    }
}

fn shape_errors(schema: &OrbitalSchema) -> Vec<String> {
    validate_comprehensive_without_services(schema)
        .errors
        .into_iter()
        .filter(|e| e.code == ErrorCode::TraitConfigShapeMismatch)
        .map(|e| format!("@ {}: {}", e.path, e.message))
        .collect()
}

// ============================================================================
// Tests
// ============================================================================

#[test]
fn good_array_of_metricspec_passes() {
    let mut config = IndexMap::default();
    let mut good_metric: orbital_core_base::schema::SObject = orbital_core_base::schema::SObject::new();
    good_metric.insert(
        "label".into(),
        SExpression::String(("Revenue".to_string()).into()),
    );
    good_metric.insert("value".into(), SExpression::Number(142000.0));
    good_metric.insert(
        "format".into(),
        SExpression::String(("currency".to_string()).into()),
    );
    config.insert(
        "metrics".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "[MetricSpec]".to_string(),
            default: Some(SExpression::Array(vec![SExpression::object(good_metric)].into())),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: Some(orbital_core_base::value::Shared::new(metric_spec_items())),
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    let schema = schema_with_config(config);
    let errs = shape_errors(&schema);
    assert!(errs.is_empty(), "expected no shape errors, got: {:?}", errs);
}

#[test]
fn string_value_where_number_expected_fails() {
    let mut config = IndexMap::default();
    let mut bad_metric: orbital_core_base::schema::SObject = orbital_core_base::schema::SObject::new();
    bad_metric.insert(
        "label".into(),
        SExpression::String(("Retention".to_string()).into()),
    );
    // LLM emitted "85%" as a string for a numeric value slot — the exact
    // bug pattern we saw in the workspace failure.
    bad_metric.insert("value".into(), SExpression::String(("85%".to_string()).into()));
    config.insert(
        "metrics".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "[MetricSpec]".to_string(),
            default: Some(SExpression::Array(vec![SExpression::object(bad_metric)].into())),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: Some(orbital_core_base::value::Shared::new(metric_spec_items())),
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    let schema = schema_with_config(config);
    let errs = shape_errors(&schema);
    assert_eq!(errs.len(), 1, "expected one shape error, got: {:?}", errs);
    assert!(
        errs[0].contains("expected number, got string"),
        "unexpected message: {}",
        errs[0]
    );
    assert!(
        errs[0].contains("metrics)[0].value"),
        "unexpected path: {}",
        errs[0]
    );
}

#[test]
fn bare_string_in_array_of_objects_fails() {
    // The DefaultExport workspace bug: LLM emitted `formats: ["csv", "pdf"]`
    // for a slot typed `[FormatOption]` (array of `{id, format, label}`
    // objects). Each bare string should fail the per-element shape check.
    let mut format_props: orbital_core_base::collections::IndexMap<String, FieldDefinition> = orbital_core_base::collections::IndexMap::default();
    for name in &["id", "format", "label"] {
        format_props.insert(
            (*name).to_string(),
            FieldDefinition {
                nullable: None,
                additional_properties: None,
                mock: None,
                merged_from: None,
                name: Some((*name).to_string()),
                field_type: FieldType::String,
                required: Some(true),
                primary_key: None,
                unique: None,
                default: None,
                values: None,
                relation: None,
                items: None,
                properties: None,
                intrinsic: None,
                description: None,
                synonyms: None,
                projected_from: None,
                record: None,
                derived: None,
                update: None,
            },
        );
    }
    let format_items = FieldDefinition {
        nullable: None,
        additional_properties: None,
        mock: None,
        merged_from: None,
        name: None,
        field_type: FieldType::Object,
        required: None,
        primary_key: None,
        unique: None,
        default: None,
        values: None,
        relation: None,
        items: None,
        properties: Some(format_props.into()),
        intrinsic: None,
        description: None,
        synonyms: None,
        projected_from: None,
        record: None,
        derived: None,
        update: None,
    };
    let mut config = IndexMap::default();
    config.insert(
        "formats".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "[FormatOption]".to_string(),
            default: Some(SExpression::Array(vec![
                SExpression::String(("csv".to_string()).into()),
                SExpression::String(("pdf".to_string()).into()),
            ].into())),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: Some(orbital_core_base::value::Shared::new(format_items)),
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    let schema = schema_with_config(config);
    let errs = shape_errors(&schema);
    assert_eq!(errs.len(), 2, "expected two shape errors, got: {:?}", errs);
    assert!(
        errs.iter().all(|e| e.contains("expected an object")),
        "messages: {:?}",
        errs
    );
}

#[test]
fn missing_required_field_fails() {
    let mut config = IndexMap::default();
    // `label` is required on MetricSpec; omit it.
    let mut no_label: orbital_core_base::schema::SObject = orbital_core_base::schema::SObject::new();
    no_label.insert("value".into(), SExpression::Number(10.0));
    config.insert(
        "metrics".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "[MetricSpec]".to_string(),
            default: Some(SExpression::Array(vec![SExpression::object(no_label)].into())),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: Some(orbital_core_base::value::Shared::new(metric_spec_items())),
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    let schema = schema_with_config(config);
    let errs = shape_errors(&schema);
    assert!(
        errs.iter()
            .any(|e| e.contains("required field 'label' missing")),
        "messages: {:?}",
        errs
    );
}

#[test]
fn enum_value_outside_allowed_set_fails() {
    let mut config = IndexMap::default();
    let mut bad_enum: orbital_core_base::schema::SObject = orbital_core_base::schema::SObject::new();
    bad_enum.insert(
        "label".into(),
        SExpression::String(("Revenue".to_string()).into()),
    );
    bad_enum.insert("value".into(), SExpression::Number(100.0));
    // `format` is closed to ["number","currency","percent"] — anything
    // else trips the enum membership check.
    bad_enum.insert(
        "format".into(),
        SExpression::String(("dollars".to_string()).into()),
    );
    config.insert(
        "metrics".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "[MetricSpec]".to_string(),
            default: Some(SExpression::Array(vec![SExpression::object(bad_enum)].into())),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: Some(orbital_core_base::value::Shared::new(metric_spec_items())),
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    let schema = schema_with_config(config);
    let errs = shape_errors(&schema);
    assert!(
        errs.iter().any(|e| e.contains("isn't a legal enum value")),
        "messages: {:?}",
        errs
    );
}

#[test]
fn binding_strings_pass_the_check() {
    // `@entity.X` / `@config.X` / `@payload.X` are late-bound; the static
    // checker can't adjudicate their concrete type, so they pass.
    let mut config = IndexMap::default();
    let mut binding_metric: orbital_core_base::schema::SObject = orbital_core_base::schema::SObject::new();
    binding_metric.insert(
        "label".into(),
        SExpression::String(("Revenue".to_string()).into()),
    );
    binding_metric.insert(
        "value".into(),
        SExpression::String(("@entity.revenue".to_string()).into()),
    );
    config.insert(
        "metrics".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "[MetricSpec]".to_string(),
            default: Some(SExpression::Array(vec![SExpression::object(
                binding_metric,
            )].into())),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: Some(orbital_core_base::value::Shared::new(metric_spec_items())),
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    let schema = schema_with_config(config);
    let errs = shape_errors(&schema);
    assert!(
        errs.is_empty(),
        "bindings should pass static shape check, got: {:?}",
        errs
    );
}

#[test]
fn computed_sexpr_call_for_array_items_defers() {
    // The drawable-layer idiom (std-iram / std-simple-rpg / std-kekec):
    // `items: (array/map @entity.tiles (fn [t] {...}))`. This lowers to
    // `SExpression::Array(["array/map", @entity.tiles, [fn, [t], {...}]])`
    // — the same `Array` variant as a literal list, but it's an operator
    // call whose shape only materializes at runtime. It must defer, not
    // be misread as a 3-element literal array of MetricSpec objects.
    let mut config = IndexMap::default();
    let call = SExpression::Array(vec![
        SExpression::String(("array/map".to_string()).into()),
        SExpression::String(("@entity.tiles".to_string()).into()),
        SExpression::Array(vec![
            SExpression::String(("fn".to_string()).into()),
            SExpression::Array(vec![SExpression::String(("t".to_string()).into())].into()),
            SExpression::object(orbital_core_base::schema::SObject::new()),
        ].into()),
    ].into());
    config.insert(
        "metrics".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "[MetricSpec]".to_string(),
            default: Some(call),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: Some(orbital_core_base::value::Shared::new(metric_spec_items())),
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    let schema = schema_with_config(config);
    let errs = shape_errors(&schema);
    assert!(
        errs.is_empty(),
        "computed SExpr call should defer, got: {:?}",
        errs
    );
}

#[test]
fn computed_sexpr_call_nested_in_object_property_defers() {
    // A per-property value can itself be a computed call, e.g.
    // `{ label: "Revenue", value: (sum @entity.rows) }`. The per-element
    // object check must defer that property instead of type-mismatching
    // it against the declared `number` leaf.
    let mut config = IndexMap::default();
    let mut metric: orbital_core_base::schema::SObject = orbital_core_base::schema::SObject::new();
    metric.insert(
        "label".into(),
        SExpression::String(("Revenue".to_string()).into()),
    );
    metric.insert(
        "value".into(),
        SExpression::Array(vec![
            SExpression::String(("array/sum".to_string()).into()),
            SExpression::String(("@entity.rows".to_string()).into()),
        ].into()),
    );
    config.insert(
        "metrics".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "[MetricSpec]".to_string(),
            default: Some(SExpression::Array(vec![SExpression::object(metric)].into())),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: Some(orbital_core_base::value::Shared::new(metric_spec_items())),
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    let schema = schema_with_config(config);
    let errs = shape_errors(&schema);
    assert!(
        errs.is_empty(),
        "computed SExpr call nested in an object property should defer, got: {:?}",
        errs
    );
}

#[test]
fn literal_wrong_shape_still_errors_alongside_computed_defer() {
    // A literal (non-call) array whose elements are bare strings, not
    // objects, must still fire — the deferral must not blanket-suppress
    // real literal mismatches. Reuses the same `[FormatOption]` shape as
    // `bare_string_in_array_of_objects_fails` to pin that the fix is
    // additive, not a broadening of what passes.
    let mut format_props: orbital_core_base::collections::IndexMap<String, FieldDefinition> = orbital_core_base::collections::IndexMap::default();
    format_props.insert(
        "id".to_string(),
        FieldDefinition {
            nullable: None,
            additional_properties: None,
            mock: None,
            merged_from: None,
            name: Some("id".to_string()),
            field_type: FieldType::String,
            required: Some(true),
            primary_key: None,
            unique: None,
            default: None,
            values: None,
            relation: None,
            items: None,
            properties: None,
            intrinsic: None,
            description: None,
            synonyms: None,
            projected_from: None,
            record: None,
            derived: None,
            update: None,
        },
    );
    let format_items = FieldDefinition {
        nullable: None,
        additional_properties: None,
        mock: None,
        merged_from: None,
        name: None,
        field_type: FieldType::Object,
        required: None,
        primary_key: None,
        unique: None,
        default: None,
        values: None,
        relation: None,
        items: None,
        properties: Some(format_props.into()),
        intrinsic: None,
        description: None,
        synonyms: None,
        projected_from: None,
        record: None,
        derived: None,
        update: None,
    };
    let mut config = IndexMap::default();
    config.insert(
        "formats".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "[FormatOption]".to_string(),
            default: Some(SExpression::Array(vec![SExpression::String(
                ("csv".to_string()).into(),
            )].into())),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: Some(orbital_core_base::value::Shared::new(format_items)),
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    let schema = schema_with_config(config);
    let errs = shape_errors(&schema);
    assert_eq!(errs.len(), 1, "expected one shape error, got: {:?}", errs);
    assert!(
        errs[0].contains("expected an object"),
        "message: {}",
        errs[0]
    );
}

#[test]
fn array_typed_slot_with_scalar_default_fails() {
    let mut config = IndexMap::default();
    config.insert(
        "metrics".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "[MetricSpec]".to_string(),
            default: Some(SExpression::String(("not an array".to_string()).into())),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: Some(orbital_core_base::value::Shared::new(metric_spec_items())),
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    let schema = schema_with_config(config);
    let errs = shape_errors(&schema);
    assert_eq!(errs.len(), 1, "expected one error, got: {:?}", errs);
    assert!(errs[0].contains("isn't an array"), "message: {}", errs[0]);
}

/// `icon`/`slot`/`pattern`/`component` are name-carrying scalar tags — a Lucide
/// icon name, a slot key, a pattern name — and are strings in every emitted
/// program. They used to fall through `check_primitive_shape`'s catch-all
/// (`_ => true`) and accept a number or a boolean silently, which is what made
/// skipping L1's check 3.4 in dev unsafe: L1 rejected these, L2 did not.
/// ~7k knobs across the corpus carry these tags.
#[test]
fn number_on_a_name_carrying_scalar_tag_fails() {
    for tag in ["icon", "slot", "pattern", "component"] {
        let mut config = IndexMap::default();
        config.insert(
            "knob".to_string(),
            ConfigField {
                nullable: None,
                additional_properties: None,
                field_type: tag.to_string(),
                default: Some(SExpression::Number(7.0)),
                label: None,
                description: None,
                synonyms: None,
                tier: None,
                values: None,
                union: None,
                items: None,
                properties: None,
                required: None,
                ref_id: None,
                forwarded_from: None,
                nested_forwarded_from: Vec::new(),
                forward_source: None,
                wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
            },
        );
        let schema = schema_with_config(config);
        let errs = shape_errors(&schema);
        assert_eq!(errs.len(), 1, "`{tag}` must reject a number, got: {errs:?}");
        assert!(
            errs[0].contains(&format!("expected {tag}, got number")),
            "unexpected message for `{tag}`: {}",
            errs[0]
        );
    }
}

fn point_in_time_knob_errors(tag: &str, default: SExpression) -> Vec<String> {
    let mut config = IndexMap::default();
    config.insert(
        "knob".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: tag.to_string(),
            default: Some(default),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: None,
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    shape_errors(&schema_with_config(config))
}

#[test]
fn an_iso_literal_default_fits_a_point_in_time_knob() {
    let s = |t: &str| SExpression::String(t.to_string().into());
    for (tag, text) in [
        ("date", "2026-10-28"),
        ("datetime", "2026-10-28T10:30:00Z"),
        ("datetime", "2026-10-28T10:30:00+02:00"),
        ("instant", "1970-01-01T00:00:00.000Z"),
    ] {
        let errs = point_in_time_knob_errors(tag, s(text));
        assert!(errs.is_empty(), "`{tag}` = {text}: {errs:?}");
    }
}

#[test]
fn a_literal_that_is_not_the_iso_shape_is_refused_on_a_point_in_time_knob() {
    let s = |t: &str| SExpression::String(t.to_string().into());
    for (tag, value) in [
        ("date", s("tomorrow")),
        ("date", s("2026-13-45")),
        ("date", s("2026-10-28T10:30:00Z")),
        ("date", SExpression::Number(0.0)),
        ("datetime", s("2026-10-28")),
        ("datetime", s("2026-10-28T10:30:00")),
        ("instant", s("2026-10-28")),
        ("instant", s("1970-01-01 00:00:00")),
        ("instant", SExpression::Number(0.0)),
    ] {
        let errs = point_in_time_knob_errors(tag, value.clone());
        assert_eq!(errs.len(), 1, "`{tag}` = {value:?} must be refused: {errs:?}");
        assert!(errs[0].contains(&format!("expected {tag}, got")), "{errs:?}");
    }
}

/// A string name is the legal form, and an explicitly-unset optional knob
/// (`null`) stays permitted — only L1 ever rejected null here.
#[test]
fn string_and_null_on_a_name_carrying_scalar_tag_pass() {
    for value in [SExpression::String(("circle".to_string()).into()), SExpression::Null] {
        let mut config = IndexMap::default();
        config.insert(
            "knob".to_string(),
            ConfigField {
                nullable: None,
                additional_properties: None,
                field_type: "icon".to_string(),
                default: Some(value.clone()),
                label: None,
                description: None,
                synonyms: None,
                tier: None,
                values: None,
                union: None,
                items: None,
                properties: None,
                required: None,
                ref_id: None,
                forwarded_from: None,
                nested_forwarded_from: Vec::new(),
                forward_source: None,
                wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
            },
        );
        let schema = schema_with_config(config);
        assert!(
            shape_errors(&schema).is_empty(),
            "`icon` must accept {value:?}"
        );
    }
}

/// `int`/`float` are numeric tags that also fell through the catch-all, so a
/// `float` knob silently accepted a string.
#[test]
fn non_number_on_int_or_float_fails() {
    for tag in ["int", "float"] {
        let mut config = IndexMap::default();
        config.insert(
            "knob".to_string(),
            ConfigField {
                nullable: None,
                additional_properties: None,
                field_type: tag.to_string(),
                default: Some(SExpression::String(("1.5".to_string()).into())),
                label: None,
                description: None,
                synonyms: None,
                tier: None,
                values: None,
                union: None,
                items: None,
                properties: None,
                required: None,
                ref_id: None,
                forwarded_from: None,
                nested_forwarded_from: Vec::new(),
                forward_source: None,
                wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
            },
        );
        let schema = schema_with_config(config);
        let errs = shape_errors(&schema);
        assert_eq!(errs.len(), 1, "`{tag}` must reject a string, got: {errs:?}");
        assert!(
            errs[0].contains(&format!("expected {tag}, got string")),
            "unexpected message for `{tag}`: {}",
            errs[0]
        );
    }
}

fn string_value_field() -> FieldDefinition {
    FieldDefinition {
        nullable: None,
        additional_properties: None,
        mock: None,
        merged_from: None,
        name: None,
        field_type: FieldType::String,
        required: None,
        primary_key: None,
        unique: None,
        default: None,
        values: None,
        relation: None,
        items: None,
        properties: None,
        intrinsic: None,
        description: None,
        synonyms: None,
        projected_from: None,
        record: None,
        derived: None,
        update: None,
    }
}

fn map_knob(default: SExpression) -> OrbitalSchema {
    let mut config = IndexMap::default();
    config.insert(
        "labels".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "Map<string,string>".to_string(),
            default: Some(default),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: Some(orbital_core_base::value::Shared::new(string_value_field())),
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    schema_with_config(config)
}

/// `Map K V` is the honest type for a genuine dynamic-key dictionary — the
/// replacement for `json` on those knobs. A conforming default must pass.
#[test]
fn map_with_conforming_values_passes() {
    let mut entries: orbital_core_base::schema::SObject = orbital_core_base::schema::SObject::new();
    entries.insert(
        "draft".into(),
        SExpression::String(("Draft".to_string()).into()),
    );
    entries.insert("sent".into(), SExpression::String(("Sent".to_string()).into()));
    let schema = map_knob(SExpression::object(entries));
    assert!(shape_errors(&schema).is_empty());
    assert!(
        shape_errors(&schema).is_empty(),
        "conforming map must not warn: {:?}",
        shape_errors(&schema)
    );
}

/// The hole this closes: `config_declared_kind` returned `None` for any tag
/// containing `<`, so a `Map<string,string>` knob fell through to
/// `check_primitive_shape`'s `_ => true` and accepted `{ a: 3 }`. Retyping
/// `json` into an UNCHECKED type would have been laundering, not typing.
#[test]
fn map_with_a_wrong_typed_value_is_reported() {
    let mut entries: orbital_core_base::schema::SObject = orbital_core_base::schema::SObject::new();
    entries.insert("draft".into(), SExpression::Number(3.0));
    let schema = map_knob(SExpression::object(entries));
    let warns = shape_errors(&schema);
    assert_eq!(
        warns.len(),
        1,
        "expected one map-value finding, got: {warns:?}"
    );
    assert!(
        warns[0].contains("expected string, got number")
            && warns[0].contains("config(labels).draft"),
        "finding must name the offending KEY and both types: {}",
        warns[0]
    );
}

/// A map whose default isn't an object at all.
#[test]
fn map_with_a_non_object_default_is_reported() {
    let schema = map_knob(SExpression::String(("not-a-map".to_string()).into()));
    let warns = shape_errors(&schema);
    assert_eq!(warns.len(), 1, "expected one finding, got: {warns:?}");
    assert!(
        warns[0].contains("isn't an object"),
        "unexpected: {}",
        warns[0]
    );
}

fn map_of_records_knob(default: SExpression) -> OrbitalSchema {
    let mut props: orbital_core_base::collections::IndexMap<String, FieldDefinition> = orbital_core_base::collections::IndexMap::default();
    let mut gap = string_value_field();
    gap.field_type = FieldType::Number;
    props.insert("gap".to_string(), gap);
    let mut record = string_value_field();
    record.field_type = FieldType::Object;
    record.properties = Some(props.into());
    let mut config = IndexMap::default();
    config.insert(
        "variants".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "Map<string,Shape>".to_string(),
            default: Some(default),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: Some(orbital_core_base::value::Shared::new(record)),
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    schema_with_config(config)
}

fn phone_variant(field: &str) -> SExpression {
    let mut inner: orbital_core_base::schema::SObject = orbital_core_base::schema::SObject::new();
    inner.insert(field.into(), SExpression::Number(1.0));
    let mut outer: orbital_core_base::schema::SObject = orbital_core_base::schema::SObject::new();
    outer.insert("phone".into(), SExpression::object(inner));
    SExpression::object(outer)
}

/// G-ORBITAL-CORE-239: a record in a `Map string <Record>` value naming a field the record does not declare is refused.
#[test]
fn map_value_record_with_an_undeclared_field_is_reported() {
    let warns = shape_errors(&map_of_records_knob(phone_variant("cols")));
    assert_eq!(warns.len(), 1, "expected one finding, got: {warns:?}");
    assert!(
        warns[0].contains("'cols' is not a field of this record") && warns[0].contains("config(variants).phone.cols"),
        "unexpected: {}",
        warns[0]
    );
}

#[test]
fn map_value_record_with_a_declared_field_passes() {
    let warns = shape_errors(&map_of_records_knob(phone_variant("gap")));
    assert!(warns.is_empty(), "unexpected: {warns:?}");
}

/// `[MapViewMarkersItem]` starts with the letters "Map" but is an ARRAY. The
/// guard is on the `Map<` prefix precisely so this stays on the array path.
#[test]
fn an_array_type_merely_starting_with_map_is_not_treated_as_a_map() {
    let mut config = IndexMap::default();
    config.insert(
        "markers".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "[MapViewMarkersItem]".to_string(),
            default: Some(SExpression::Array(vec![].into())),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: Some(orbital_core_base::value::Shared::new(string_value_field())),
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    let schema = schema_with_config(config);
    assert!(shape_errors(&schema).is_empty());
    assert!(shape_errors(&schema).is_empty());
}

// ============================================================================
// G-ORB-093: an `SExpr`-typed slot holds any S-expression — atoms included
// ============================================================================

fn sexpr_args_slot(item_type: FieldType, default: Vec<SExpression>) -> OrbitalSchema {
    let item = FieldDefinition {
        nullable: None,
        additional_properties: None,
        mock: None,
        merged_from: None,
        name: None,
        field_type: item_type,
        required: None,
        primary_key: None,
        unique: None,
        default: None,
        values: None,
        relation: None,
        items: None,
        properties: None,
        intrinsic: None,
        description: None,
        synonyms: None,
        projected_from: None,
        record: None,
        derived: None,
        update: None,
    };
    let mut config = IndexMap::default();
    config.insert(
        "args".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "[SExpr]".to_string(),
            default: Some(SExpression::Array(default.into())),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: Some(orbital_core_base::value::Shared::new(item)),
            properties: None,
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    schema_with_config(config)
}

fn persist_args() -> Vec<SExpression> {
    let mut opts = orbital_core_base::schema::SObject::new();
    opts.insert("emit".into(), SExpression::String(("SAVED".to_string()).into()));
    vec![
        SExpression::String(("update".to_string()).into()),
        SExpression::String(("Order".to_string()).into()),
        SExpression::String(("@entity".to_string()).into()),
        SExpression::Number(0.0),
        SExpression::Bool(true),
        SExpression::Null,
        SExpression::Array(vec![SExpression::String(("object/get".to_string()).into()), SExpression::String(("@entity".to_string()).into()), SExpression::String(("total".to_string()).into())].into()),
        SExpression::object(opts),
    ]
}

#[test]
fn sexpr_slot_accepts_atoms_lists_and_option_objects() {
    let errs = shape_errors(&sexpr_args_slot(FieldType::SExpr, persist_args()));
    assert!(errs.is_empty(), "every S-expression form is legal in an SExpr slot: {errs:?}");
}

#[test]
fn control_shapeless_object_slot_still_rejects_a_string() {
    let errs = shape_errors(&sexpr_args_slot(FieldType::Object, vec![SExpression::String(("update".to_string()).into())]));
    assert_eq!(errs.len(), 1, "an object slot still wants an object: {errs:?}");
}

#[test]
fn edge_empty_sexpr_list_is_legal() {
    assert!(shape_errors(&sexpr_args_slot(FieldType::SExpr, vec![])).is_empty());
}

// ============================================================================
// G-ORB-012: an `SExpr` struct member of a config literal admits every atom
// ============================================================================

fn sexpr_member_schema(member_type: FieldType, value: SExpression) -> OrbitalSchema {
    let member = FieldDefinition {
        nullable: None,
        additional_properties: None,
        mock: None,
        merged_from: None,
        name: Some("guard".to_string()),
        field_type: member_type,
        required: None,
        primary_key: None,
        unique: None,
        default: None,
        values: None,
        relation: None,
        items: None,
        properties: None,
        intrinsic: None,
        description: None,
        synonyms: None,
        projected_from: None,
        record: None,
        derived: None,
        update: None,
    };
    let mut props = IndexMap::default();
    props.insert("guard".to_string(), member);
    let record = FieldDefinition {
        nullable: None,
        additional_properties: None,
        mock: None,
        merged_from: None,
        name: None,
        field_type: FieldType::Object,
        required: None,
        primary_key: None,
        unique: None,
        default: None,
        values: None,
        relation: None,
        items: None,
        properties: Some(props.into()),
        intrinsic: None,
        description: None,
        synonyms: None,
        projected_from: None,
        record: None,
        derived: None,
        update: None,
    };
    let mut literal = orbital_core_base::schema::SObject::new();
    literal.insert("guard".into(), value);
    let mut config = IndexMap::default();
    config.insert(
        "rule".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "Rule".to_string(),
            default: Some(SExpression::object(literal)),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: None,
            properties: record.properties.clone(),
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    schema_with_config(config)
}

#[test]
fn sexpr_struct_member_accepts_null_string_number_and_list() {
    for value in [
        SExpression::Null,
        SExpression::String(("ok".to_string()).into()),
        SExpression::Number(1.0),
        SExpression::Bool(false),
        SExpression::Array(vec![SExpression::String(("=".to_string()).into()), SExpression::Number(1.0), SExpression::Number(1.0)].into()),
    ] {
        let errs = shape_errors(&sexpr_member_schema(FieldType::SExpr, value.clone()));
        assert!(errs.is_empty(), "{value:?}: {errs:?}");
    }
}

#[test]
fn control_a_string_member_still_rejects_a_list() {
    let errs = shape_errors(&sexpr_member_schema(
        FieldType::String,
        SExpression::Array(vec![SExpression::Number(1.0)].into()),
    ));
    assert_eq!(errs.len(), 1, "{errs:?}");
}

// ============================================================================
// G-ORB-543: a `field R T` knob names declared fields of a record alias R only
// ============================================================================

fn field_ref_alias_schema(name: &str, alias_in_orbital_types: bool) -> OrbitalSchema {
    let mut schema = sexpr_member_schema(FieldType::String, SExpression::Null);
    let orbital = &mut schema.orbitals[0];
    let TraitReference::Inline(trait_def) = &mut orbital.traits[0] else {
        unreachable!()
    };
    let trait_def = Arc::make_mut(trait_def);
    let mut config = IndexMap::default();
    let mut props = IndexMap::default();
    let member = |field_type: FieldType, member_name: &str| FieldDefinition {
        nullable: None,
        additional_properties: None,
        mock: None,
        merged_from: None,
        name: Some(member_name.to_string()),
        field_type,
        required: Some(true),
        primary_key: None,
        unique: None,
        default: None,
        values: None,
        relation: None,
        items: None,
        properties: None,
        intrinsic: None,
        description: None,
        synonyms: None,
        projected_from: None,
        record: None,
        derived: None,
        update: None,
    };
    props.insert("amount".to_string(), member(FieldType::Number, "amount"));
    config.insert(
        "column".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "field".to_string(),
            default: Some(SExpression::String((name.to_string()).into())),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: None,
            union: None,
            items: None,
            properties: if alias_in_orbital_types { None } else { Some(props.into()) },
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: Some("Credit".to_string()),
        },
    );
    trait_def.config = Some(config);
    if alias_in_orbital_types {
        orbital.types = Some(
            from_json_value(&serde_json::json!({
                "Credit": [{ "name": "amount", "type": "number", "required": true }]
            }))
            .expect("alias json"),
        );
    }
    schema
}

fn field_ref_codes(schema: &OrbitalSchema) -> Vec<ErrorCode> {
    validate_comprehensive_without_services(schema)
        .errors
        .into_iter()
        .map(|e| e.code)
        .filter(|c| matches!(c, ErrorCode::ConfigFieldRefUnknown | ErrorCode::ConfigFieldRefTypeMismatch))
        .collect()
}

#[test]
fn field_ref_to_a_record_alias_flags_an_undeclared_name() {
    assert_eq!(
        field_ref_codes(&field_ref_alias_schema("name", true)),
        vec![ErrorCode::ConfigFieldRefUnknown]
    );
}

#[test]
fn control_field_ref_to_a_record_alias_accepts_a_declared_name() {
    assert!(field_ref_codes(&field_ref_alias_schema("amount", true)).is_empty());
}

#[test]
fn field_ref_with_the_alias_shape_in_properties_flags_an_undeclared_name() {
    assert_eq!(
        field_ref_codes(&field_ref_alias_schema("name", false)),
        vec![ErrorCode::ConfigFieldRefUnknown]
    );
    assert!(field_ref_codes(&field_ref_alias_schema("amount", false)).is_empty());
}

// ============================================================================
// A knob declared with a union alias of primitives is checked against the union's members
// ============================================================================

fn alias_knob_schema(alias: serde_json::Value, props: serde_json::Value, default: SExpression) -> OrbitalSchema {
    let mut schema = sexpr_member_schema(FieldType::String, SExpression::Null);
    let orbital = &mut schema.orbitals[0];
    let TraitReference::Inline(trait_def) = &mut orbital.traits[0] else {
        unreachable!()
    };
    let trait_def = Arc::make_mut(trait_def);
    let mut field: ConfigField = from_json_value(&serde_json::json!({
        "type": "Knob",
        "properties": props,
    }))
    .expect("config field json");
    field.default = Some(default);
    let mut config = IndexMap::default();
    config.insert("width".to_string(), field);
    trait_def.config = Some(config);
    orbital.types = Some(from_json_value(&serde_json::json!({ "Knob": alias })).expect("alias json"));
    schema
}

fn string_or_number_knob(default: SExpression) -> OrbitalSchema {
    alias_knob_schema(
        serde_json::json!([{ "name": "", "type": "union", "properties": [
            { "name": "string", "type": "string" }, { "name": "number", "type": "number" }
        ]}]),
        serde_json::json!({ "string": { "name": "string", "type": "string" }, "number": { "name": "number", "type": "number" } }),
        default,
    )
}

#[test]
fn a_union_of_primitives_alias_accepts_each_members_literal_default() {
    assert_eq!(shape_errors(&string_or_number_knob(SExpression::Number(250.0))), Vec::<String>::new());
    assert_eq!(
        shape_errors(&string_or_number_knob(SExpression::String("15rem".to_string().into()))),
        Vec::<String>::new()
    );
}

#[test]
fn a_union_of_primitives_alias_refuses_a_literal_that_is_no_member() {
    let errs = shape_errors(&string_or_number_knob(SExpression::Bool(true)));
    assert_eq!(errs.len(), 1, "{errs:?}");
    let errs = shape_errors(&string_or_number_knob(SExpression::Array(vec![].into())));
    assert_eq!(errs.len(), 1, "{errs:?}");
}

fn point_knob(default: serde_json::Value) -> OrbitalSchema {
    alias_knob_schema(
        serde_json::json!([{ "name": "x", "type": "number", "required": true }]),
        serde_json::json!({ "x": { "name": "x", "type": "number", "required": true } }),
        from_json_value(&default).expect("default json"),
    )
}

#[test]
fn a_record_alias_still_checks_its_shape() {
    assert_eq!(shape_errors(&point_knob(serde_json::json!({ "x": 1 }))), Vec::<String>::new());
    assert_eq!(shape_errors(&point_knob(serde_json::json!({ "x": "a" }))).len(), 1);
    assert_eq!(shape_errors(&point_knob(serde_json::json!(3))).len(), 1);
}

fn arm(name: &str, field_type: FieldType) -> FieldDefinition {
    FieldDefinition {
        nullable: None,
        additional_properties: None,
        mock: None,
        merged_from: None,
        name: Some(name.to_string()),
        field_type,
        required: None,
        primary_key: None,
        unique: None,
        default: None,
        values: None,
        relation: None,
        items: None,
        properties: None,
        intrinsic: None,
        description: None,
        synonyms: None,
        projected_from: None,
        record: None,
        derived: None,
        update: None,
    }
}

fn union_knob_errors(arms: &[(&str, FieldType)], default: &str) -> Vec<String> {
    let mut props = IndexMap::default();
    for (name, ty) in arms {
        props.insert(name.to_string(), arm(name, ty.clone()));
    }
    let mut config = IndexMap::default();
    config.insert(
        "host".to_string(),
        ConfigField {
            nullable: None,
            additional_properties: None,
            field_type: "HostPart".to_string(),
            default: Some(SExpression::String(default.to_string().into())),
            label: None,
            description: None,
            synonyms: None,
            tier: None,
            values: Some(arms.iter().map(|(n, _)| n.to_string()).collect()),
            union: Some(true),
            items: None,
            properties: Some(props.into()),
            required: None,
            ref_id: None,
            forwarded_from: None,
            nested_forwarded_from: Vec::new(),
            forward_source: None,
            wired: false,
            payload_for: None,
            projected_from: None,
            record: None,
        },
    );
    shape_errors(&schema_with_config(config))
}

#[test]
fn a_string_default_fits_a_union_knob_with_a_string_arm() {
    let errs = union_knob_errors(&[("string", FieldType::String), ("Env", FieldType::Object)], "www.example.test");
    assert!(errs.is_empty(), "the union's arm names are not enum members: {errs:?}");
    let errs = union_knob_errors(&[("Env", FieldType::Object), ("Other", FieldType::Object)], "www.example.test");
    assert!(
        errs.iter().any(|e| e.contains("no arm of the union")),
        "control: a union with no string arm refuses a string default: {errs:?}"
    );
}

// ============================================================================
// A `<relation>.<field>` knob names the key the kernel hydrates an included relation under: the relation
// field's name without a trailing `Id` (`populate_relations`), so `projectId` reads as `project.name`.
// ============================================================================

fn relation_path_schema(relation_field: &str, include: Option<&str>, knob: &str) -> OrbitalSchema {
    let fetch = match include {
        Some(entry) => serde_json::json!(["fetch", "Job", { "include": [entry] }]),
        None => serde_json::json!(["fetch", "Job", {}]),
    };
    let render = serde_json::json!(["render-ui", "main", { "type": "gantt", "tasks": [], "groupField": "@config.groupField" }]);
    from_json_value(&serde_json::json!({
        "name": "mini",
        "version": "1.0.0",
        "orbitals": [{
            "name": "PlanOrbital",
            "entity": { "name": "Project", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string", "required": true },
                { "name": "name", "type": "string", "default": "" }
            ]},
            "auxiliaryEntities": [{ "name": "Job", "persistence": "runtime", "fields": [
                { "name": "id", "type": "string", "required": true },
                { "name": relation_field, "type": "relation", "relation": { "entity": "Project", "cardinality": "one", "display": "name" } }
            ]}],
            "traits": [{
                "name": "Plan",
                "linkedEntity": "Job",
                "stateMachine": {
                    "states": [{ "name": "idle", "isInitial": true }],
                    "events": [{ "key": "INIT", "name": "Initialize" }],
                    "transitions": [{ "from": "idle", "to": "idle", "event": "INIT", "effects": [fetch, render] }]
                },
                "config": { "groupField": { "record": "@entity", "type": "field", "default": knob, "items": { "type": "string" } } }
            }],
            "pages": [{ "name": "Plan", "path": "/plan", "traits": [{ "ref": "Plan" }] }]
        }]
    }))
    .expect("relation path schema json")
}

#[test]
fn a_relation_path_knob_names_the_hydrated_key_without_the_id_suffix() {
    assert!(field_ref_codes(&relation_path_schema("projectId", Some("projectId"), "project.name")).is_empty());
    assert!(field_ref_codes(&relation_path_schema("projectId", Some("project"), "project.name")).is_empty());
}

#[test]
fn a_relation_path_knob_through_the_id_field_name_reads_nothing_and_is_refused() {
    assert_eq!(
        field_ref_codes(&relation_path_schema("projectId", Some("projectId"), "projectId.name")),
        vec![ErrorCode::ConfigFieldRefUnknown]
    );
}

#[test]
fn control_a_relation_field_without_an_id_suffix_reads_under_its_own_name() {
    assert!(field_ref_codes(&relation_path_schema("project", Some("project"), "project.name")).is_empty());
}

#[test]
fn control_a_relation_path_knob_needs_the_fetch_to_include_it_and_a_real_tail() {
    assert_eq!(
        field_ref_codes(&relation_path_schema("projectId", None, "project.name")),
        vec![ErrorCode::ConfigFieldRefUnknown]
    );
    assert_eq!(
        field_ref_codes(&relation_path_schema("projectId", Some("projectId"), "project.title")),
        vec![ErrorCode::ConfigFieldRefUnknown]
    );
}

#[test]
fn an_env_value_is_a_string_where_a_string_knob_is_declared() {
    let knob = |default: SExpression| {
        let mut config = IndexMap::default();
        config.insert(
            "host".to_string(),
            ConfigField {
                nullable: None,
                additional_properties: None,
                field_type: "string".to_string(),
                default: Some(default),
                label: None,
                description: None,
                synonyms: None,
                tier: None,
                values: None,
                union: None,
                items: None,
                properties: None,
                required: None,
                ref_id: None,
                forwarded_from: None,
                nested_forwarded_from: Vec::new(),
                forward_source: None,
                wired: false,
                payload_for: None,
                projected_from: None,
                record: None,
            },
        );
        shape_errors(&schema_with_config(config))
    };
    let mut env = orbital_core_base::schema::SObject::new();
    env.insert("$env".into(), SExpression::String("HOST".to_string().into()));
    assert!(knob(SExpression::object(env)).is_empty());
    let mut other = orbital_core_base::schema::SObject::new();
    other.insert("x".into(), SExpression::String("HOST".to_string().into()));
    assert_eq!(knob(SExpression::object(other)).len(), 1);
}
