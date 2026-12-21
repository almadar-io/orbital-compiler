//! R13 (G-ORB-468): a composed behavior's local types are `<Behavior>::<Type>` in the composing program.
//!
//! The behavior that declares a type is the one scope its name is written in, so crossing into a composing orbital
//! renames every type-reference position of what crosses (the pulled alias table, payload schemas, config, entity
//! fields, and the shape argument of an operator that names a type) in one pass.

use std::collections::{BTreeMap, BTreeSet};

use orbital_core_base::schema::{
    ConfigField, EntityDefinition, EntityRef, FieldDefinition, FieldProjection, Orbital, PayloadField,
    SExpression, TraitDefinition, TraitReference,
};
use orbital_core_base::type_compat::{
    qualified_type_name, rename_type_names, split_qualified_type_name,
};

use crate::type_infer::signature_of;

/// The types one behavior declares itself (a name another behavior it composes brought in is already qualified).
pub(crate) struct LocalTypes {
    behavior: String,
    names: BTreeSet<String>,
}

impl LocalTypes {
    pub(crate) fn declared_by(behavior: &str, types: &BTreeMap<String, Vec<PayloadField>>) -> Self {
        Self {
            behavior: behavior.to_string(),
            names: types
                .keys()
                .filter(|name| split_qualified_type_name(name).0.is_none())
                .cloned()
                .collect(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub(crate) fn qualify(&self, name: &str) -> Option<String> {
        self.names
            .contains(name)
            .then(|| qualified_type_name(&self.behavior, name))
    }

    pub(crate) fn rename_text(&self, text: &str) -> String {
        rename_type_names(text, &|name| self.qualify(name))
    }

    fn rename_declared(&self, text: &str) -> String {
        use orbital_core_base::ir::types::DeclaredShape;
        use orbital_core_base::ir::OirType;
        let Some(mut shape) = DeclaredShape::parse(text) else {
            return self.rename_text(text);
        };
        let replace = |ty: &OirType| match ty {
            OirType::TypeRef { name } => self.qualify(name).map(|name| OirType::TypeRef { name }),
            OirType::Reference { entity } => self.qualify(entity).map(|entity| OirType::Reference { entity }),
            _ => None,
        };
        shape.ty.rewrite(&replace);
        shape.name = shape.name.map(|name| self.qualify(&name).unwrap_or(name));
        shape.named = std::mem::take(&mut shape.named)
            .into_iter()
            .map(|(name, mut ty)| {
                ty.rewrite(&replace);
                (self.qualify(&name).unwrap_or(name), ty)
            })
            .collect();
        serde_json::to_string(&shape).expect("declared shape serializes")
    }

    fn rename_in_place(&self, text: &mut String) {
        let renamed = self.rename_text(text);
        if renamed != *text {
            *text = renamed;
        }
    }

    pub(crate) fn types(
        &self,
        types: &BTreeMap<String, Vec<PayloadField>>,
    ) -> BTreeMap<String, Vec<PayloadField>> {
        types
            .iter()
            .map(|(name, members)| {
                let mut members = members.clone();
                members
                    .iter_mut()
                    .for_each(|member| self.payload_field(member));
                (self.qualify(name).unwrap_or_else(|| name.clone()), members)
            })
            .collect()
    }

    pub(crate) fn payload_field(&self, field: &mut PayloadField) {
        self.rename_in_place(&mut field.field_type);
        self.projection(field.projected_from.as_deref_mut());
        field
            .properties
            .iter_mut()
            .flatten()
            .for_each(|member| self.payload_field(member));
        if let Some(items) = field.items.as_mut() {
            self.payload_field(items);
        }
        if let Some(additional) = field.additional_properties.as_mut() {
            self.payload_field(additional);
        }
    }

    fn projection(&self, projection: Option<&mut FieldProjection>) {
        if let Some(projection) = projection {
            self.rename_in_place(&mut projection.type_name);
        }
    }

    fn record(&self, record: &mut Option<String>) {
        if let Some(text) = record.as_mut() {
            self.rename_in_place(text);
        }
    }

    pub(crate) fn field_definition(&self, field: &mut FieldDefinition) {
        if let Some(name) = field.by_name_reference().and_then(|name| self.qualify(name)) {
            field.values = Some(vec![name]);
        }
        self.record(&mut field.record);
        self.projection(field.projected_from.as_deref_mut());
        if let Some(items) = field.items.as_mut() {
            self.field_definition(items);
        }
        if let Some(additional) = field.additional_properties.as_mut() {
            self.field_definition(additional);
        }
        field
            .properties
            .iter_mut()
            .flatten()
            .for_each(|(_, member)| self.field_definition(member));
    }

    fn config_field(&self, field: &mut ConfigField) {
        self.rename_in_place(&mut field.field_type);
        self.record(&mut field.record);
        if let Some(default) = field.default.as_mut() {
            self.shape_arguments(default);
        }
        if let Some(items) = field.items.as_mut() {
            self.field_definition(items);
        }
        if let Some(additional) = field.additional_properties.as_mut() {
            self.field_definition(additional);
        }
        field
            .properties
            .iter_mut()
            .flatten()
            .for_each(|(_, member)| self.field_definition(member));
    }

    pub(crate) fn entity(&self, entity: &mut EntityDefinition) {
        entity
            .fields
            .iter_mut()
            .for_each(|field| self.field_definition(field));
    }

    fn text_changes(&self, text: &str) -> bool {
        self.rename_text(text) != text
    }

    fn payload_field_changes(&self, field: &PayloadField) -> bool {
        self.text_changes(&field.field_type)
            || field
                .projected_from
                .as_deref()
                .is_some_and(|p| self.text_changes(&p.type_name))
            || field.properties.iter().flatten().any(|m| self.payload_field_changes(m))
            || field.items.as_deref().is_some_and(|m| self.payload_field_changes(m))
            || field
                .additional_properties
                .as_deref()
                .is_some_and(|m| self.payload_field_changes(m))
    }

    fn field_definition_changes(&self, field: &FieldDefinition) -> bool {
        field.by_name_reference().is_some_and(|name| self.qualify(name).is_some())
            || field.record.as_deref().is_some_and(|t| self.text_changes(t))
            || field
                .projected_from
                .as_deref()
                .is_some_and(|p| self.text_changes(&p.type_name))
            || field.items.as_deref().is_some_and(|m| self.field_definition_changes(m))
            || field
                .additional_properties
                .as_deref()
                .is_some_and(|m| self.field_definition_changes(m))
            || field
                .properties
                .iter()
                .flatten()
                .any(|(_, m)| self.field_definition_changes(m))
    }

    fn config_field_changes(&self, field: &ConfigField) -> bool {
        self.text_changes(&field.field_type)
            || field.record.as_deref().is_some_and(|t| self.text_changes(t))
            || field.default.as_ref().is_some_and(|d| self.shape_arguments_change(d))
            || field.items.as_deref().is_some_and(|m| self.field_definition_changes(m))
            || field
                .additional_properties
                .as_deref()
                .is_some_and(|m| self.field_definition_changes(m))
            || field
                .properties
                .iter()
                .flatten()
                .any(|(_, m)| self.field_definition_changes(m))
    }

    fn shape_arguments_change(&self, expr: &SExpression) -> bool {
        let SExpression::Array(items) = expr else {
            return match expr {
                SExpression::Object(fields) => fields.values().any(|v| self.shape_arguments_change(v)),
                _ => false,
            };
        };
        if matches!(items.first().and_then(SExpression::as_str), Some("quote" | "quasiquote")) {
            return false;
        }
        if items.first().and_then(SExpression::as_str) == Some("let") {
            if let Some(SExpression::Array(bindings)) = items.get(1) {
                for binding in bindings {
                    if let SExpression::Array(parts) = binding {
                        if let [_, _, SExpression::String(declared)] = parts.as_slice() {
                            if self.rename_declared(declared) != **declared {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        let at = items
            .first()
            .and_then(SExpression::as_str)
            .and_then(signature_of)
            .and_then(|signature| signature.shape_position());
        if let Some(SExpression::String(shape)) = at.and_then(|at| items.get(at + 1)) {
            if self.rename_declared(shape) != **shape {
                return true;
            }
        }
        items.iter().any(|item| self.shape_arguments_change(item))
    }

    /// Read-only twin of `trait_definition`: true when it would change a position.
    pub(crate) fn trait_needs_qualify(&self, definition: &TraitDefinition) -> bool {
        definition
            .source_entity_definition
            .as_ref()
            .is_some_and(|e| e.fields.iter().any(|f| self.field_definition_changes(f)))
            || definition
                .emits
                .iter()
                .flatten()
                .any(|e| e.payload_schema.iter().flatten().any(|f| self.payload_field_changes(f)))
            || definition.state_machine.events.iter().flatten().any(|event| {
                event.payload_schema.iter().flatten().any(|f| self.payload_field_changes(f))
            })
            || definition
                .config
                .iter()
                .flatten()
                .any(|(_, f)| self.config_field_changes(f))
            || definition
                .type_params
                .iter()
                .flatten()
                .any(|p| p.default.as_ref().is_some_and(|d| self.text_changes(d.as_str())))
            || definition
                .type_args
                .iter()
                .flatten()
                .any(|(_, value)| self.text_changes(value))
            || orbital_core_base::schema::instantiate::any_trait_expression(definition, |expr| {
                self.shape_arguments_change(expr)
            })
    }

    /// Every type-reference position of a trait cloned out of the behavior that declares the types.
    pub(crate) fn trait_definition(&self, definition: &mut TraitDefinition) {
        if let Some(source) = definition.source_entity_definition.as_mut() {
            self.entity(std::sync::Arc::make_mut(source));
        }
        for emit in definition.emits.iter_mut().flatten() {
            emit.payload_schema
                .iter_mut()
                .flatten()
                .for_each(|field| self.payload_field(field));
        }
        definition.state_machine.edit(|machine| {
            for event in machine.events.iter_mut().flatten() {
                event
                    .payload_schema
                    .iter_mut()
                    .flatten()
                    .for_each(|field| self.payload_field(field));
            }
        });
        definition
            .config
            .iter_mut()
            .flatten()
            .for_each(|(_, field)| self.config_field(field));
        definition
            .type_params
            .iter_mut()
            .flatten()
            .for_each(|param| {
                if let Some(default) = param.default.as_mut() {
                    let renamed = self.rename_text(default.as_str());
                    if renamed != default.as_str() {
                        if let Ok(renamed) = orbital_core_base::schema::NonEmptyText::new(renamed) {
                            *default = renamed;
                        }
                    }
                }
            });
        definition
            .type_args
            .iter_mut()
            .flatten()
            .for_each(|(_, value)| self.rename_in_place(value));
        orbital_core_base::schema::instantiate::rewrite_trait_expressions(definition, |_| true, &mut |expr| {
            self.shape_arguments(expr)
        });
    }

    fn shape_arguments(&self, expr: &mut SExpression) {
        use orbital_core_base::schema::RewriteVisit;
        let output: Result<_, std::convert::Infallible> = expr.try_rewrite(
            |node| {
                Ok(if matches!(node.operator(), Some("quote" | "quasiquote")) {
                    RewriteVisit::Keep
                } else {
                    RewriteVisit::Descend
                })
            },
            |mut node| {
                if let SExpression::Array(items) = &mut node {
                    if items.first().and_then(SExpression::as_str) == Some("let") {
                        if let Some(SExpression::Array(bindings)) = items.get_mut(1) {
                            for binding in bindings {
                                if let SExpression::Array(parts) = binding {
                                    if let [_, _, SExpression::String(declared)] = parts.as_mut_slice() {
                                        let renamed = self.rename_declared(declared);
                                        if renamed != **declared {
                                            *declared = renamed.into();
                                        }
                                    }
                                }
                            }
                        }
                    }
                    let at = items
                        .first()
                        .and_then(SExpression::as_str)
                        .and_then(signature_of)
                        .and_then(|signature| signature.shape_position());
                    if let Some(SExpression::String(shape)) =
                        at.and_then(|at| items.get_mut(at + 1))
                    {
                        let renamed = self.rename_declared(shape);
                        if renamed != **shape {
                            *shape = renamed.into();
                        }
                    }
                }
                Ok(node)
            },
        );
        match output {
            Ok(output) => *expr = output,
            Err(never) => match never {},
        }
    }
}

impl LocalTypes {
    /// An upstream orbital pulled whole by `uses X.orbitals.Y`: its types table, entities and traits.
    pub(crate) fn orbital(&self, orbital: &mut Orbital) -> Result<(), super::InlineError> {
        #[cfg(test)]
        super::QUALIFICATIONS.with(|c| c.set(c.get() + 1));
        if let Some(types) = orbital.types.as_mut() {
            *types = self.types(types);
        }
        if let EntityRef::Inline(entity) = &mut orbital.entity {
            self.entity(entity);
        }
        for entity in orbital.auxiliary_entities.iter_mut().flatten() {
            if let EntityRef::Inline(entity) = entity {
                self.entity(entity);
            }
        }
        for reference in orbital.traits.iter_mut() {
            match reference {
                TraitReference::Inline(_) | TraitReference::Bound { .. } => {
                    orbital_core_eval::link::edit_linked(reference, |definition| {
                        if self.trait_needs_qualify(definition) {
                            self.trait_definition(std::sync::Arc::make_mut(definition))
                        }
                    })?
                }
                TraitReference::Reference { .. } => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod sharing_tests {
    use super::*;
    use orbital_core_base::json_value::from_json_value;
    use serde_json::json;
    use std::sync::Arc;

    fn atom(payload_type: &str) -> Arc<TraitDefinition> {
        Arc::new(
            from_json_value(&json!({
                "name": "T", "linkedEntity": "Row",
                "stateMachine": {
                    "states": [{"name": "idle", "isInitial": true}],
                    "events": [{"key": "GO", "payloadSchema": [{"name": "v", "type": payload_type}]}],
                    "transitions": [{"from": "idle", "to": "idle", "event": "GO"}]
                }
            }))
            .expect("trait"),
        )
    }

    #[test]
    fn a_type_named_only_in_an_effect_shape_argument_is_qualified() {
        let types = BTreeMap::from([("Badge".to_string(), Vec::new())]);
        let local = LocalTypes::declared_by("Atom", &types);
        let definition: TraitDefinition = from_json_value(&json!({
            "name": "T", "linkedEntity": "Row",
            "stateMachine": {
                "states": [{"name": "idle", "isInitial": true}],
                "events": [{"key": "GO"}],
                "transitions": [{
                    "from": "idle", "to": "idle", "event": "GO",
                    "effects": [["let", [["x", 1, "Badge"]], ["set", "@entity.id", "x"]]]
                }]
            }
        }))
        .expect("trait");
        assert!(local.trait_needs_qualify(&definition));
        let mut qualified = definition.clone();
        local.trait_definition(&mut qualified);
        assert_ne!(serde_json::to_value(&qualified).expect("serializes"), serde_json::to_value(&definition).expect("serializes"));
    }

    #[test]
    fn a_trait_naming_no_local_type_keeps_its_arc() {
        let types = BTreeMap::from([("Badge".to_string(), Vec::new())]);
        let local = LocalTypes::declared_by("Atom", &types);
        let (plain, named) = (atom("string"), atom("Badge"));
        let held = (plain.clone(), named.clone());
        let mut orbital: Orbital = from_json_value(&json!({
            "name": "O",
            "entity": {"name": "Row", "persistence": "runtime", "fields": [{"name": "id", "type": "string", "required": true}]},
            "traits": []
        }))
        .expect("orbital");
        orbital.traits = vec![TraitReference::Inline(plain), TraitReference::Inline(named)];
        local.orbital(&mut orbital).expect("qualifies");
        let (TraitReference::Inline(a), TraitReference::Inline(b)) = (&orbital.traits[0], &orbital.traits[1]) else {
            panic!("inline")
        };
        assert!(Arc::ptr_eq(a, &held.0));
        assert!(!Arc::ptr_eq(b, &held.1));
    }
}
