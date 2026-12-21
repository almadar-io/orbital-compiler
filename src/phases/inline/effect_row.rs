//! Post-inline re-derivation of each trait's effect row.
//!
//! L1 stamps a row from the trait's own source, where a `@config.surface` slot
//! has no identity yet — one file cannot see a call site's config. Inline changes
//! that twice over: `apply_overrides_to_trait` merges the call site's config onto
//! the atom's defaults and `rewrite_config_bindings` substitutes the result into
//! the effect bodies, and every `TraitReference::Reference` becomes a full
//! `TraitReference::Inline` carrying the atom's own effects.
//!
//! So the row a consumer sees post-inline must be re-derived from the substituted
//! bodies, not inherited. Without this, two things break at once: a composed trait
//! (69% of the corpus) would report an empty row, and a config-bound slot would
//! stay forever unresolved — both of which make a resource check pass vacuously,
//! which is worse than not having the check.
//!
//! Re-derivation runs through the same `EffectRowBuilder` the lowerer uses, so the
//! two layers cannot disagree about what an effect row contains.

use super::InlineError;
use orbital_core_base::effect_row::{EffectRowBuilder, EffectSite};
use orbital_core_eval::link::{edit_linked, instantiate};
use std::collections::HashMap;
use orbital_core_base::schema::{Orbital, TraitDefinition, TraitReference};
use std::sync::Arc;

/// Re-derive the effect row of every linked trait on `orbital` from its
/// post-inline effects. Call once per orbital, after `inline_orbital`.
/// A shared body takes its row once, so its uses stay shared unless a use's own row differs.
pub(crate) fn recompute_effect_rows(orbital: &mut Orbital) -> Result<(), InlineError> {
    // The original body is held beside its rowed copy so its address is never reused while it keys the map.
    let mut rowed: HashMap<*const TraitDefinition, (Arc<TraitDefinition>, Arc<TraitDefinition>)> = HashMap::new();
    for trait_ref in orbital.traits.iter_mut() {
        if let TraitReference::Bound { body, binding } = trait_ref {
            let key = Arc::as_ptr(body);
            match rowed.get(&key) {
                Some((_, rowed_body)) => *body = Arc::clone(rowed_body),
                None => {
                    let original = Arc::clone(body);
                    set_effect_row(body);
                    rowed.insert(key, (original, Arc::clone(body)));
                }
            }
            let linked = instantiate(body, binding)?;
            if linked.effect_row == effect_row_of(&linked) {
                continue;
            }
        }
        match trait_ref {
            TraitReference::Inline(_) | TraitReference::Bound { .. } => edit_linked(trait_ref, set_effect_row)?,
            // A reference that survived inlining is an error other phases
            // report; deriving a row from a stub would invent a surface.
            TraitReference::Reference { .. } => {}
        }
    }
    Ok(())
}

fn set_effect_row(def: &mut Arc<TraitDefinition>) {
    let row = effect_row_of(def);
    if def.effect_row != row {
        Arc::make_mut(def).effect_row = row;
    }
}

fn effect_row_of(def: &TraitDefinition) -> Option<orbital_core_base::effect_row::EffectRow> {
    let mut builder = EffectRowBuilder::new();
    for transition in &def.state_machine.transitions {
        if let Some(effects) = &transition.effects {
            builder.add_effects(EffectSite::Transition, effects);
        }
    }
    if let Some(ticks) = &def.ticks {
        if !ticks.is_empty() {
            builder.declare_ticks();
        }
        for tick in ticks {
            builder.add_effects(EffectSite::Tick, &tick.effects);
        }
    }
    builder.finish()
}
