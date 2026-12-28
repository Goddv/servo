/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Applies animations made from script to the style of their target elements.
//!
//! Each element keeps the animations that target it, which together are its
//! <https://drafts.csswg.org/web-animations-1/#effect-stack>. Before layout runs, the values of
//! that stack are computed here and kept with the element as a block of declarations. Layout
//! reads that block as part of the rules of the "Animations" cascade origin, where it goes on
//! top of CSS animations.

use js::context::{JSContext, NoGC};
use layout_api::AnimationBaseStyle;
use rustc_hash::FxHashMap;
use script_bindings::codegen::GenericBindings::KeyframeEffectBinding::{
    CompositeOperation, CompositeOperationOrAuto,
};
use script_bindings::inheritance::Castable;
use script_bindings::root::{Dom, DomRoot};
use servo_arc::Arc as ServoArc;
use style::logical_geometry::WritingMode;
use style::properties::animated_properties::{AnimationValue, AnimationValueMap};
use style::properties::{ComputedValues, OwnedPropertyDeclarationId, PropertyDeclarationBlock};
use style::shared_lock::Locked;
use style::values::animated::{Animate, Procedure};
use style::values::specified::TimingFunction;

use crate::dom::animation::Animation;
use crate::dom::animationeffect::EffectProgress;
use crate::dom::element::Element;
use crate::dom::node::{Node, NodeDamage, NodeFlags, NodeTraits};

/// The animations made from script that target an element, and what they currently do to it.
#[derive(Default, JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct ElementScriptAnimations {
    /// The relevant animations with a keyframe effect that targets the element, in
    /// <https://drafts.csswg.org/web-animations-1/#effect-stack-sorting-procedure> order.
    animations: Vec<Dom<Animation>>,

    /// The style that `values` was last computed from.
    #[no_trace]
    #[ignore_malloc_size_of = "Shared with style data"]
    base_style: Option<AnimationBaseStyle>,

    /// The result of the effect stack.
    #[no_trace]
    #[ignore_malloc_size_of = "Usually a handful of values"]
    values: AnimationValueMap,

    /// The declarations for `values`, which layout reads.
    #[no_trace]
    #[ignore_malloc_size_of = "Shared with the rule tree"]
    declarations: Option<ServoArc<Locked<PropertyDeclarationBlock>>>,
}

impl ElementScriptAnimations {
    /// Whether nothing would be lost by dropping this.
    fn is_empty(&self) -> bool {
        self.animations.is_empty() && self.declarations.is_none()
    }

    pub(crate) fn declarations(&self) -> Option<&ServoArc<Locked<PropertyDeclarationBlock>>> {
        self.declarations.as_ref()
    }
}

/// One of the values that an effect animates a property through.
struct PropertyKeyframe {
    offset: f64,
    easing: TimingFunction,
    composite: CompositeOperationOrAuto,
    value: AnimationValue,
}

/// The keyframes of an effect as they apply to one property.
struct AnimatedProperty {
    id: OwnedPropertyDeclarationId,
    keyframes: Vec<PropertyKeyframe>,
}

/// <https://drafts.csswg.org/web-animations-1/#computed-keyframes>, arranged by property.
pub(crate) struct ComputedKeyframes {
    /// The style that the values were computed with.
    base_style: ServoArc<ComputedValues>,
    properties: Vec<AnimatedProperty>,
}

/// What [`ComputedKeyframes`] needs to know about a keyframe.
pub(crate) struct KeyframeToCompute {
    pub(crate) offset: f64,
    pub(crate) easing: TimingFunction,
    pub(crate) composite: CompositeOperationOrAuto,
    pub(crate) declarations: PropertyDeclarationBlock,
}

impl ComputedKeyframes {
    pub(crate) fn new(
        target: &Element,
        base_style: &AnimationBaseStyle,
        keyframes: Vec<KeyframeToCompute>,
    ) -> Self {
        let writing_mode = base_style.style.writing_mode;
        let mut blocks = Vec::with_capacity(keyframes.len());
        let mut descriptions = Vec::with_capacity(keyframes.len());
        for keyframe in keyframes {
            // Logical properties animate the physical property that they stand for.
            let mut ids: Vec<OwnedPropertyDeclarationId> = Vec::new();
            for declaration in keyframe.declarations.declarations() {
                let id = declaration.id().to_physical(writing_mode);
                if id.is_animatable() && !ids.iter().any(|existing| existing.as_borrowed() == id) {
                    ids.push(id.to_owned());
                }
            }
            blocks.push(keyframe.declarations);
            descriptions.push((keyframe.offset, keyframe.easing, keyframe.composite, ids));
        }

        let styles = target.owner_window().animation_keyframe_styles_query(
            target.upcast(),
            base_style,
            blocks,
        );
        let mut properties: Vec<AnimatedProperty> = Vec::new();
        let mut indices: FxHashMap<OwnedPropertyDeclarationId, usize> = Default::default();
        for ((offset, easing, composite, ids), style) in descriptions.into_iter().zip(styles) {
            for id in ids {
                let Some(value) = AnimationValue::from_computed_values(id.as_borrowed(), &style)
                else {
                    continue;
                };
                let index = *indices.entry(id.clone()).or_insert_with(|| {
                    properties.push(AnimatedProperty {
                        id,
                        keyframes: Vec::new(),
                    });
                    properties.len() - 1
                });
                properties[index].keyframes.push(PropertyKeyframe {
                    offset,
                    easing: easing.clone(),
                    composite,
                    value,
                });
            }
        }
        Self {
            base_style: base_style.style.clone(),
            properties,
        }
    }

    /// Whether these are still the computed keyframes for a target with this style.
    pub(crate) fn is_for(&self, base_style: &AnimationBaseStyle) -> bool {
        ServoArc::ptr_eq(&self.base_style, &base_style.style)
    }

    /// Composite the effect value at `progress` onto the values of the effects below this one.
    fn composite_onto(
        &self,
        values: &mut AnimationValueMap,
        progress: EffectProgress,
        effect_composite: CompositeOperation,
    ) {
        for property in &self.properties {
            let underlying = values.get(&property.id).cloned().or_else(|| {
                AnimationValue::from_computed_values(property.id.as_borrowed(), &self.base_style)
            });
            let Some(underlying) = underlying else {
                continue;
            };
            let value = property.value_at(progress, &underlying, effect_composite);
            values.insert(property.id.clone(), value);
        }
    }
}

impl AnimatedProperty {
    /// <https://drafts.csswg.org/web-animations-1/#the-effect-value-of-a-keyframe-animation-effect>
    fn value_at(
        &self,
        progress: EffectProgress,
        underlying: &AnimationValue,
        effect_composite: CompositeOperation,
    ) -> AnimationValue {
        let before_flag = progress.before_flag();
        let progress = progress.value;
        let composited = |keyframe: &PropertyKeyframe| {
            let composite = match keyframe.composite {
                CompositeOperationOrAuto::Replace => CompositeOperation::Replace,
                CompositeOperationOrAuto::Add => CompositeOperation::Add,
                CompositeOperationOrAuto::Accumulate => CompositeOperation::Accumulate,
                CompositeOperationOrAuto::Auto => effect_composite,
            };
            let procedure = match composite {
                CompositeOperation::Replace => return keyframe.value.clone(),
                CompositeOperation::Add => Procedure::Add,
                CompositeOperation::Accumulate => Procedure::Accumulate { count: 1 },
            };
            // Values that cannot be added replace the underlying value.
            underlying
                .animate(&keyframe.value, procedure)
                .unwrap_or_else(|()| keyframe.value.clone())
        };

        let (Some(first), Some(last)) = (self.keyframes.first(), self.keyframes.last()) else {
            return underlying.clone();
        };

        // Several keyframes at the very start or end: only the outermost one applies beyond it.
        let count_at = |offset: f64| {
            self.keyframes
                .iter()
                .filter(|keyframe| keyframe.offset == offset)
                .count()
        };
        if progress < 0.0 && count_at(0.0) > 1 {
            return composited(first);
        }
        if progress >= 1.0 && count_at(1.0) > 1 {
            return composited(last);
        }

        // Find the keyframes on both sides of `progress`. A missing first or last keyframe stands
        // for the underlying value, and is `None` here.
        let start = self
            .keyframes
            .iter()
            .rposition(|keyframe| keyframe.offset <= progress && keyframe.offset < 1.0)
            .or_else(|| {
                self.keyframes
                    .iter()
                    .rposition(|keyframe| keyframe.offset == 0.0)
            });
        let end = start.map_or(0, |start| start + 1);
        let (start_offset, start_value, easing) = match start {
            Some(index) => {
                let keyframe = &self.keyframes[index];
                (
                    keyframe.offset,
                    composited(keyframe),
                    Some(&keyframe.easing),
                )
            },
            None => (0.0, underlying.clone(), None),
        };
        let (end_offset, end_value) = match self.keyframes.get(end) {
            Some(keyframe) => (keyframe.offset, composited(keyframe)),
            None => (1.0, underlying.clone()),
        };

        let distance = if end_offset == start_offset {
            1.0
        } else {
            (progress - start_offset) / (end_offset - start_offset)
        };
        let distance = easing.map_or(distance, |easing| {
            easing
                .to_computed_value_without_context()
                .calculate_output(distance, before_flag, 1e-7)
        });
        start_value
            .animate(&end_value, Procedure::Interpolate { progress: distance })
            .unwrap_or_else(|()| {
                if distance < 0.5 {
                    start_value
                } else {
                    end_value
                }
            })
    }
}

/// The current values of the given animations of `target`, which have to be in effect stack
/// order. The active interval of `endpoint_inclusive` includes the instant at which it ends.
pub(crate) fn compute_effect_stack(
    no_gc: &NoGC,
    target: &Element,
    base_style: &AnimationBaseStyle,
    animations: &[DomRoot<Animation>],
    endpoint_inclusive: Option<&Animation>,
) -> AnimationValueMap {
    let mut values = AnimationValueMap::default();
    for animation in animations {
        let Some(effect) = animation.keyframe_effect() else {
            continue;
        };
        let endpoint_inclusive = endpoint_inclusive.is_some_and(|other| other == &**animation);
        let Some(progress) = effect.effect_progress(endpoint_inclusive) else {
            continue;
        };
        effect
            .computed_keyframes(no_gc, target, base_style)
            .composite_onto(&mut values, progress, effect.composite());
    }
    values
}

impl Element {
    pub(crate) fn has_script_animations(&self) -> bool {
        self.rare_data()
            .as_ref()
            .is_some_and(|rare_data| rare_data.script_animations.is_some())
    }

    /// The relevant animations made from script that target this element, in effect stack order.
    pub(crate) fn script_animations(&self) -> Vec<DomRoot<Animation>> {
        self.rare_data()
            .as_ref()
            .and_then(|rare_data| rare_data.script_animations.as_ref())
            .map(|animations| {
                animations
                    .animations
                    .iter()
                    .map(|animation| DomRoot::from_ref(&**animation))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Add `animation` to this element's effect stack, or take it out if it is not relevant.
    /// Returns whether it was or is part of the effect stack.
    pub(crate) fn update_script_animation(
        &self,
        no_gc: &NoGC,
        animation: &Animation,
        is_relevant: bool,
    ) -> bool {
        if !is_relevant && !self.has_script_animations() {
            return false;
        }
        let mut rare_data = self.ensure_rare_data(no_gc);
        let animations = &mut rare_data
            .script_animations
            .get_or_insert_default()
            .animations;
        // Animations made from script are sorted by the order in which they were created.
        match (
            animations.binary_search_by_key(&animation.sequence_number(), |other| {
                other.sequence_number()
            }),
            is_relevant,
        ) {
            (Err(index), true) => animations.insert(index, Dom::from_ref(animation)),
            (Ok(index), false) => {
                animations.remove(index);
            },
            (Ok(_), true) => {},
            (Err(_), false) => return false,
        }
        true
    }

    pub(crate) fn script_animation_base_style(&self) -> Option<AnimationBaseStyle> {
        self.rare_data()
            .as_ref()?
            .script_animations
            .as_ref()?
            .base_style
            .clone()
    }

    pub(crate) fn set_script_animation_base_style(
        &self,
        no_gc: &NoGC,
        base_style: Option<AnimationBaseStyle>,
    ) {
        if !self.has_script_animations() {
            return;
        }
        if let Some(animations) = self.ensure_rare_data(no_gc).script_animations.as_mut() {
            animations.base_style = base_style;
        }
    }

    /// Use `values` as the result of this element's effect stack. Returns whether they are
    /// different from the previous ones.
    pub(crate) fn set_script_animation_values(
        &self,
        no_gc: &NoGC,
        values: AnimationValueMap,
    ) -> bool {
        let mut rare_data = self.ensure_rare_data(no_gc);
        let Some(animations) = rare_data.script_animations.as_mut() else {
            return false;
        };
        let changed = animations.values != values;
        if changed {
            animations.declarations = (!values.is_empty()).then(|| {
                let block = PropertyDeclarationBlock::from_animation_value_map(&values);
                let document = self.owner_document_unrooted(no_gc);
                ServoArc::new(document.style_shared_author_lock().wrap(block))
            });
            animations.values = values;
        }
        if animations.declarations.is_some() {
            // Layout only looks for animations on nodes with this flag.
            self.upcast::<Node>()
                .set_flag(NodeFlags::HAS_EVER_ANIMATED, true);
        }
        if animations.is_empty() {
            rare_data.script_animations = None;
        }
        changed
    }
}

/// Bring the effect stacks of `targets`, which all have to be in the same document, up to date.
/// Returns whether any of them needs to be restyled for that.
pub(crate) fn update_effect_stacks(
    cx: &mut JSContext,
    targets: &[DomRoot<Element>],
    base_styles_are_stale: bool,
) -> bool {
    let no_gc = cx.no_gc();
    let Some(first) = targets.first() else {
        return false;
    };

    let mut stacks = Vec::with_capacity(targets.len());
    for target in targets {
        let mut in_effect = Vec::new();
        for animation in target.script_animations() {
            if !animation.is_relevant() {
                target.update_script_animation(no_gc, &animation, false);
                continue;
            }
            // The animation could not run while its target was not rendered.
            animation.request_animation_frames();
            if animation.is_in_effect() {
                in_effect.push(animation);
            }
        }
        stacks.push(in_effect);
    }

    let queries: Vec<_> = targets
        .iter()
        .zip(&stacks)
        .filter(|(_, stack)| !stack.is_empty())
        .map(|(target, _)| {
            let previous = (!base_styles_are_stale)
                .then(|| target.script_animation_base_style())
                .flatten();
            (target.upcast::<Node>().to_trusted_node_address(), previous)
        })
        .collect();
    let mut new_base_styles = first
        .owner_window()
        .animation_base_styles_query(&queries)
        .into_iter();

    let mut needs_restyle = false;
    for (target, stack) in targets.iter().zip(&stacks) {
        let values = if stack.is_empty() {
            target.set_script_animation_base_style(no_gc, None);
            Default::default()
        } else {
            if let Some(new_base_style) = new_base_styles.next().flatten() {
                target.set_script_animation_base_style(no_gc, Some(new_base_style));
            }
            let Some(base_style) = target.script_animation_base_style() else {
                continue;
            };
            compute_effect_stack(no_gc, target, &base_style, stack, None)
        };
        let changed = target.set_script_animation_values(no_gc, values);
        // Styles of elements that are not rendered are resolved from scratch when needed.
        if changed && target.is_styled() {
            target.upcast::<Node>().dirty(no_gc, NodeDamage::Style);
            needs_restyle = true;
        }
    }
    needs_restyle
}

/// The animations of `target` that
/// <https://drafts.csswg.org/web-animations-1/#remove-replaced-animations> removes.
pub(crate) fn find_replaced_animations(target: &Element) -> Vec<DomRoot<Animation>> {
    let animations = target.script_animations();
    if animations.len() < 2 {
        return Vec::new();
    }
    let writing_mode = target
        .style_without_reflow()
        .map_or_else(WritingMode::empty, |style| style.writing_mode);
    let mut replaced = Vec::new();
    let mut properties_set_above: Vec<OwnedPropertyDeclarationId> = Vec::new();
    for animation in animations.into_iter().rev() {
        if !animation.is_replaceable() {
            continue;
        }
        let Some(effect) = animation.keyframe_effect() else {
            continue;
        };
        let properties = effect.animated_properties(writing_mode);
        if !animation.is_persisted() &&
            properties
                .iter()
                .all(|property| properties_set_above.contains(property))
        {
            replaced.push(animation);
            continue;
        }
        properties_set_above.extend(properties);
    }
    replaced
}
