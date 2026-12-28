/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, Ref};
use std::cmp::Reverse;
use std::ffi::{CStr, CString};
use std::ops::ControlFlow;
use std::ptr::NonNull;
use std::sync::LazyLock;

use cssparser::{Parser, ToCss as _};
use dom_struct::dom_struct;
use js::context::{JSContext, NoGC};
use js::conversions::{
    ConversionResult, FromJSValConvertible, ToJSValConvertible, jsstr_to_string,
};
use js::gc::{HandleValue, RootedVec};
use js::jsapi::{Heap, JS_GetPropertyById, JSITER_OWNONLY, JSObject};
use js::jsval::{ObjectValue, UndefinedValue};
use js::rust::{
    ForOfIterationFailure, HandleObject, IdVector, IntoHandle, IntoMutableHandle, for_of,
};
use layout_api::AnimationBaseStyle;
use rustc_hash::FxHashMap;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::KeyframeEffectBinding::{
    BaseKeyframe, CompositeOperation, CompositeOperationOrAuto,
};
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::codegen::GenericUnionTypes::UnrestrictedDoubleOrKeyframeEffectOptions;
use script_bindings::conversions::StringificationBehavior;
use script_bindings::error::{Error, ErrorResult, Fallible};
use script_bindings::inheritance::Castable;
use script_bindings::js::{
    GetPropertyKeys, JS_DefineProperty, JS_IdToValue, JS_NewObject, PropertyFlags,
};
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::DomRoot;
use script_bindings::str::DOMString;
use script_bindings::utils::get_dictionary_property;
use style::logical_geometry::WritingMode;
use style::parser::ParserContext;
use style::properties::generated::PropertyDeclaration;
use style::properties::{
    Importance, LonghandId, NonCustomPropertyId, OwnedPropertyDeclarationId,
    PropertyDeclarationBlock, PropertyId, SourcePropertyDeclaration,
};
use style::stylesheets::CssRuleType;
use style::values::generics::easing::TimingKeyword;
use style::values::specified::TimingFunction;
use style_traits::{CssWriter, ParsingMode, ToCss};

use crate::css::css::parser_context_for_document;
use crate::dom::Document;
use crate::dom::animationeffect::{AnimationEffect, EffectProgress, parse_easing_function};
use crate::dom::bindings::codegen::Bindings::AnimationEffectBinding::OptionalEffectTiming;
use crate::dom::bindings::codegen::Bindings::KeyframeEffectBinding::{
    BaseComputedKeyframe, KeyframeEffectMethods,
};
use crate::dom::bindings::codegen::UnionTypes::UnrestrictedDoubleOrString;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::effectstack::{ComputedKeyframes, KeyframeToCompute};
use crate::dom::element::Element;
use crate::dom::window::Window;

/// <https://drafts.csswg.org/web-animations-1/#keyframeeffect>
#[dom_struct]
pub(crate) struct KeyframeEffect {
    animationeffect: AnimationEffect,

    /// <https://drafts.csswg.org/web-animations-1/#effect-target-target-element>
    target_element: MutNullableDom<Element>,

    /// <https://drafts.csswg.org/web-animations-1/#effect-target-target-pseudo-selector>
    ///
    /// Effects that target a pseudo-element keep time, but nothing is drawn for them yet.
    target_pseudo_selector: DomRefCell<Option<DOMString>>,

    /// <https://drafts.csswg.org/web-animations-1/#effect-composite-operation>
    composite: Cell<CompositeOperation>,

    /// <https://drafts.csswg.org/web-animations-1/#keyframe>
    keyframes: DomRefCell<Vec<Keyframe>>,

    /// The values of `keyframes` for the current style of the target element.
    #[no_trace]
    #[ignore_malloc_size_of = "Shared with style data"]
    computed_keyframes: DomRefCell<Option<ComputedKeyframes>>,
}

impl KeyframeEffect {
    pub(crate) fn new_inherited(window: &Window) -> Self {
        Self {
            animationeffect: AnimationEffect::new_inherited(window),
            target_element: Default::default(),
            target_pseudo_selector: Default::default(),
            composite: Cell::new(CompositeOperation::Replace),
            keyframes: Default::default(),
            computed_keyframes: Default::default(),
        }
    }

    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto(cx, Box::new(Self::new_inherited(window)), window, proto)
    }

    /// <https://drafts.csswg.org/web-animations-1/#effect-target-target-element>
    pub(crate) fn target(&self) -> Option<DomRoot<Element>> {
        self.target_element.get()
    }

    /// The element whose style this effect changes. There is none when the effect targets one
    /// of the element's pseudo-elements.
    pub(crate) fn styled_target(&self) -> Option<DomRoot<Element>> {
        if self.targets_pseudo_element() {
            return None;
        }
        self.target_element.get()
    }

    pub(crate) fn targets_pseudo_element(&self) -> bool {
        self.target_pseudo_selector.borrow().is_some()
    }

    pub(crate) fn composite(&self) -> CompositeOperation {
        self.composite.get()
    }

    pub(crate) fn effect_progress(&self, endpoint_inclusive: bool) -> Option<EffectProgress> {
        self.upcast::<AnimationEffect>()
            .effect_progress(endpoint_inclusive)
    }

    /// The values of this effect's keyframes for `target`, which has to be its target element.
    pub(crate) fn computed_keyframes<'a: 'b, 'b>(
        &'a self,
        no_gc: &'b NoGC,
        target: &Element,
        base_style: &AnimationBaseStyle,
    ) -> Ref<'b, ComputedKeyframes> {
        let is_current = self
            .computed_keyframes
            .borrow()
            .as_ref()
            .is_some_and(|computed_keyframes| computed_keyframes.is_for(base_style));
        if !is_current {
            let keyframes = self
                .keyframes
                .borrow()
                .iter()
                .map(|keyframe| KeyframeToCompute {
                    offset: keyframe.computed_offset,
                    easing: keyframe.easing_function.clone(),
                    composite: keyframe.composite,
                    declarations: keyframe.combined_declarations(),
                })
                .collect();
            let computed_keyframes = ComputedKeyframes::new(target, base_style, keyframes);
            *self.computed_keyframes.safe_borrow_mut(no_gc) = Some(computed_keyframes);
        }
        Ref::map(self.computed_keyframes.borrow(), |computed_keyframes| {
            computed_keyframes.as_ref().expect("Was just computed")
        })
    }

    /// <https://drafts.csswg.org/web-animations-1/#target-property>, for a target element with the
    /// given writing mode.
    pub(crate) fn animated_properties(
        &self,
        writing_mode: WritingMode,
    ) -> Vec<OwnedPropertyDeclarationId> {
        let mut properties: Vec<OwnedPropertyDeclarationId> = Vec::new();
        for keyframe in self.keyframes.borrow().iter() {
            for property in &keyframe.declarations {
                for declaration in property.block.declarations() {
                    let id = declaration.id().to_physical(writing_mode);
                    if id.is_animatable() &&
                        !properties
                            .iter()
                            .any(|existing| existing.as_borrowed() == id)
                    {
                        properties.push(id.to_owned());
                    }
                }
            }
        }
        properties
    }

    /// Whether running this effect makes a visible difference.
    pub(crate) fn has_visible_target(&self) -> bool {
        self.styled_target().is_some_and(|target| {
            target.is_styled() &&
                (!target.is_display_none() ||
                    // The effect itself can be what hides or shows the element.
                    self.animated_properties(WritingMode::empty())
                        .contains(&OwnedPropertyDeclarationId::Longhand(LonghandId::Display)))
        })
    }

    /// Let the target element know that this effect has changed.
    fn changed(&self, no_gc: &NoGC) {
        if let Some(animation) = self.upcast::<AnimationEffect>().associated_animation() {
            animation.effect_changed(no_gc);
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-pseudoelement>
    fn set_target_pseudo_selector(&self, no_gc: &NoGC, selector: Option<DOMString>) -> ErrorResult {
        // > If the provided value is not null and is an invalid <pseudo-element-selector>, the user
        // > agent must throw a DOMException with error name SyntaxError.
        // > If one of the legacy Selectors Level 2 single-colon selectors is specified, the target
        // > pseudo-selector must be set to the equivalent two-colon selector.
        let selector = match selector {
            None => None,
            Some(selector) => {
                let window = self.upcast::<AnimationEffect>().window();
                let Some(pseudo_element) = window.parse_pseudo_element_selector(&selector.str())
                else {
                    return Err(Error::Syntax(Some(
                        "Not a valid pseudo-element selector".to_owned(),
                    )));
                };
                Some(DOMString::from(pseudo_element.to_css_string()))
            },
        };
        *self.target_pseudo_selector.safe_borrow_mut(no_gc) = selector;
        Ok(())
    }
}

impl KeyframeEffectMethods<crate::DomTypeHolder> for KeyframeEffect {
    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-keyframeeffect>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        target: Option<&Element>,
        keyframes: *mut JSObject,
        options: UnrestrictedDoubleOrKeyframeEffectOptions,
    ) -> Fallible<DomRoot<KeyframeEffect>> {
        // Step 1. Create a new KeyframeEffect object, effect.
        let effect = KeyframeEffect::new_with_proto(cx, window, proto);

        // Step 2. Set the target element of effect to target.
        effect.target_element.set(target);

        // Step 3. Set the target pseudo-selector to the result corresponding to
        // the first matching condition below:
        // > If options is a KeyframeEffectOptions object with a pseudoElement property, set the
        // > target pseudo-selector to the value of the pseudoElement property.
        // > Otherwise, set the target pseudo-selector to null.
        let mut composite = CompositeOperation::Replace;
        if let UnrestrictedDoubleOrKeyframeEffectOptions::KeyframeEffectOptions(options) = &options
        {
            composite = options.composite;
            let pseudo_element = options.pseudoElement.clone();
            effect.set_target_pseudo_selector(cx.no_gc(), pseudo_element)?;
        }

        // Step 4. Let timing input be the result corresponding to the first matching
        // condition below:
        let timing_input = match options {
            // > If options is a KeyframeEffectOptions object, let timing input be options.
            UnrestrictedDoubleOrKeyframeEffectOptions::KeyframeEffectOptions(options) => {
                let timing = &options.parent;
                OptionalEffectTiming {
                    delay: Some(timing.delay),
                    direction: Some(timing.direction),
                    duration: Some(match &timing.duration {
                        UnrestrictedDoubleOrString::UnrestrictedDouble(duration) => {
                            UnrestrictedDoubleOrString::UnrestrictedDouble(*duration)
                        },
                        UnrestrictedDoubleOrString::String(string) => {
                            UnrestrictedDoubleOrString::String(string.clone())
                        },
                    }),
                    easing: Some(timing.easing.clone()),
                    endDelay: Some(timing.endDelay),
                    fill: Some(timing.fill),
                    iterationStart: Some(timing.iterationStart),
                    iterations: Some(timing.iterations),
                }
            },
            // > Otherwise, if options is a double, let timing input be a new EffectTiming object
            // > with all members set to their default values and duration set to options.
            UnrestrictedDoubleOrKeyframeEffectOptions::UnrestrictedDouble(duration) => {
                OptionalEffectTiming {
                    duration: Some(UnrestrictedDoubleOrString::UnrestrictedDouble(duration)),
                    ..Default::default()
                }
            },
        };

        // Step 5. Call the procedure to update the timing properties of an animation effect of
        // effect from timing input.
        // If that procedure causes an exception to be thrown, propagate the exception and abort this procedure.
        effect
            .upcast::<AnimationEffect>()
            .update_the_timing_properties(&timing_input)?;

        // Step 6. If options is a KeyframeEffectOptions object, assign the composite property of effect
        // to the corresponding value from options.
        effect.composite.set(composite);

        // Step 7. Initialize the set of keyframes by performing the procedure defined for setKeyframes()
        // passing keyframes as the input.
        effect.SetKeyframes(cx, keyframes)?;

        Ok(effect)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-target>
    fn GetTarget(&self) -> Option<DomRoot<Element>> {
        self.target_element.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-target>
    fn SetTarget(&self, cx: &mut JSContext, target: Option<&Element>) {
        let animation = self.upcast::<AnimationEffect>().associated_animation();
        if let Some(animation) = &animation {
            animation.leave_effect_stack(cx.no_gc());
        }
        self.target_element.set(target);
        *self.computed_keyframes.safe_borrow_mut(cx.no_gc()) = None;
        self.changed(cx.no_gc());
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-pseudoelement>
    fn GetPseudoElement(&self) -> Option<DOMString> {
        self.target_pseudo_selector.borrow().clone()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-pseudoelement>
    fn SetPseudoElement(&self, cx: &mut JSContext, selector: Option<DOMString>) -> ErrorResult {
        let animation = self.upcast::<AnimationEffect>().associated_animation();
        if let Some(animation) = &animation {
            animation.leave_effect_stack(cx.no_gc());
        }
        let result = self.set_target_pseudo_selector(cx.no_gc(), selector);
        self.changed(cx.no_gc());
        result
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-composite>
    fn Composite(&self) -> CompositeOperation {
        self.composite.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-composite>
    fn SetComposite(&self, cx: &mut JSContext, composite: CompositeOperation) {
        self.composite.set(composite);
        self.changed(cx.no_gc());
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-getkeyframes>
    fn GetKeyframes(
        &self,
        cx: &mut JSContext,
        result: &mut RootedVec<'_, Box<Heap<*mut JSObject>>>,
    ) -> Fallible<()> {
        let window = self.upcast::<AnimationEffect>().window();

        // Step 1. Let result be an empty sequence of objects.
        debug_assert!(result.is_empty());

        // Step 2. Let keyframes be one of the following:
        // If this keyframe effect is associated with a CSSAnimation, and its keyframes have not been replaced
        // by a successful call to setKeyframes(),
        // the computed keyframes for this keyframe effect.
        // Otherwise,
        // the result of applying the procedure compute missing keyframe offsets to the keyframes for this keyframe effect.
        let keyframes = self.keyframes.borrow();

        // Step 3. For each keyframe in keyframes perform the following steps:
        for keyframe in keyframes.iter() {
            // Step 3.1 Initialize a dictionary object, output keyframe, using the following definition:
            // Step 3.2 Set the offset, computedOffset, easing, and composite members of output keyframe
            // to the respective keyframe offset, computed keyframe offset, keyframe-specific easing function,
            // and keyframe-specific composite operation values of keyframe.
            let base_keyframe = BaseComputedKeyframe {
                composite: keyframe.composite,
                offset: keyframe.offset,
                computedOffset: Finite::new(keyframe.computed_offset),
                easing: keyframe.easing_function.to_css_string().into(),
            };
            rooted!(&in(cx) let mut output_keyframe = JS_NewObject(cx, None));
            base_keyframe.to_jsobject(cx, output_keyframe.handle_mut());

            // Step 3.3 For each animation property-value pair declaration in keyframe, perform the following steps:
            for property_value_pair in &keyframe.declarations {
                debug_assert!(property_value_pair.property_id.is_animatable());

                // Step 3.3.1 Let property name be the result of applying the animation property name to IDL attribute
                // name algorithm to the property name of declaration.
                let property_name = match property_value_pair.property_id.non_custom_id() {
                    Some(id) => animation_property_name_to_idl_attribute_name(id.name()),
                    None => {
                        let mut property_name = String::new();
                        let mut writer = CssWriter::new(&mut property_name);
                        if property_value_pair.property_id.to_css(&mut writer).is_err() {
                            continue;
                        }
                        property_name
                    },
                };

                // Step 3.3.2 Let IDL value be the result of serializing the property value of declaration
                // by passing declaration to the algorithm to serialize a CSS value [CSSOM].
                let mut value_string = String::new();
                let is_single_value_value_to_css = {
                    let mut layout = window.layout_mut();
                    property_value_pair.block.single_value_to_css(
                        &property_value_pair.property_id,
                        &mut value_string,
                        None,
                        layout.stylist_mut(),
                    )
                };
                if is_single_value_value_to_css.is_err() {
                    continue;
                }

                // Step 3.3.3 Let value be the result of converting IDL value to an ECMAScript String value.
                rooted!(&in(cx) let mut value = UndefinedValue());
                value_string.to_jsval(cx, value.handle_mut());

                // Step 3.3.4 Call the [[DefineOwnProperty]] internal method on output keyframe with property
                // name property name, Property Descriptor { [[Writable]]: true, [[Enumerable]]: true, [[Configurable]]:
                // true, [[Value]]: value } and Boolean flag false.
                let Ok(property_name) = CString::new(property_name) else {
                    continue;
                };

                let success = JS_DefineProperty(
                    cx,
                    output_keyframe.handle(),
                    &property_name,
                    value.handle(),
                    PropertyFlags::ENUMERABLE |
                        PropertyFlags::WRITABLE |
                        PropertyFlags::CONFIGURABLE,
                );
                if !success {
                    if cfg!(debug_assertions) {
                        unreachable!("Setting a property on output_keyframe should never fail");
                    }
                    return Err(Error::Operation(None));
                }
            }

            // Step 3.4 Append output keyframe to result.
            result.push(Heap::boxed(output_keyframe.get()))
        }

        // Step 4. Return result.
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-setkeyframes>
    fn SetKeyframes(&self, cx: &mut JSContext, keyframes: *mut JSObject) -> ErrorResult {
        // > This effect’s set of keyframes is replaced with the result of performing the procedure to
        // > process a keyframes argument. If that procedure throws an exception, this effect’s
        // > keyframes are not modified.
        let document = self.upcast::<AnimationEffect>().window().Document();
        rooted!(&in(cx) let keyframes = keyframes);
        let keyframes = process_a_keyframes_argument(cx, &document, keyframes.handle())?;
        *self.keyframes.safe_borrow_mut(cx.no_gc()) = keyframes;
        *self.computed_keyframes.safe_borrow_mut(cx.no_gc()) = None;
        self.changed(cx.no_gc());
        Ok(())
    }
}

/// <https://drafts.csswg.org/web-animations-1/#process-a-keyframes-argument>
fn process_a_keyframes_argument(
    cx: &mut JSContext,
    document: &Document,
    object: HandleObject,
) -> Fallible<Vec<Keyframe>> {
    // Step 1. If object is null, return an empty sequence of keyframes.
    if object.is_null() {
        return Ok(Vec::new());
    }

    // Step 2. Let processed keyframes be an empty sequence of keyframes.
    let mut processed_keyframes: Vec<ProcessedKeyframe> = Vec::new();
    let mut unused_easings = Vec::new();

    // Step 3. Let method be the result of GetMethod(object, @@iterator).
    // Step 4. Check the completion record of method.
    // Step 5. Perform the steps corresponding to the first matching condition below:
    rooted!(&in(cx) let iterable = ObjectValue(object.get()));
    let result = for_of(cx, iterable.handle(), |cx, iterator_element| {
        // Step 5.3.4 Let nextItem be IteratorValue(next).
        // Step 5.3.5 Check the completion record of nextItem.
        // Note: This happens inside the "for_of" call.

        // Step 5.3.6 If Type(nextItem) is not Undefined, Null or Object, then throw a TypeError
        // and abort these steps.
        if !iterator_element.is_null_or_undefined() && !iterator_element.is_object() {
            return Err(ForOfIterationFailure::Other(Error::Type(
                c"Keyframe must be an object, null or undefined".to_owned(),
            )));
        }

        // Step 5.3.7 Append to processed keyframes the result of running the procedure to process a
        // keyframe-like object passing nextItem as the keyframe input with the allow lists flag set to false.
        let keyframe = process_a_keyframe_like_object(cx, iterator_element, AllowLists::No)?;
        processed_keyframes.push(ProcessedKeyframe {
            offset: keyframe.offsets.first().copied().flatten(),
            computed_offset: None,
            easing: keyframe.easings.into_iter().next(),
            composite: keyframe
                .composites
                .first()
                .copied()
                .unwrap_or(CompositeOperationOrAuto::Auto),
            property_values: keyframe
                .property_values
                .into_iter()
                .filter_map(|(property, values)| Some((property, values.into_iter().next()?)))
                .collect(),
        });

        Ok(ControlFlow::Continue(()))
    });
    match result {
        Ok(()) => compute_missing_keyframe_offsets(&mut processed_keyframes),
        Err(ForOfIterationFailure::ValueIsNotIterable) => {
            // Otherwise,
            // Step 5.1 Let property-indexed keyframe be the result of running the procedure to process a
            // keyframe-like object passing object as the keyframe input and with the allow lists flag set
            // to true.
            let keyframe = process_a_keyframe_like_object(cx, iterable.handle(), AllowLists::Yes)?;
            unused_easings = expand_property_indexed_keyframe(keyframe, &mut processed_keyframes);
        },
        Err(ForOfIterationFailure::JSFailed) => return Err(Error::JSFailed),
        Err(ForOfIterationFailure::Other(error)) => return Err(error),
    }

    // Step 6. If processed keyframes is not loosely sorted by offset, throw a TypeError and abort these steps.
    let mut offsets = processed_keyframes
        .iter()
        .filter_map(|keyframe| keyframe.offset.map(|offset| *offset));
    if !offsets.clone().is_sorted() {
        return Err(Error::Type(
            c"Keyframe offsets must be in ascending order".to_owned(),
        ));
    }

    // Step 7. If there exist any keyframe in processed keyframes whose keyframe offset is non-null and less
    // than zero or greater than one, throw a TypeError and abort these steps.
    if offsets.any(|offset| !(0.0..=1.0).contains(&offset)) {
        return Err(Error::Type(
            c"Keyframe offsets must be between 0 and 1".to_owned(),
        ));
    }

    // Step 8. For each frame in processed keyframes, perform the following steps:
    let urlextradata = document.url().into_url().into();
    let mut parser_context = parser_context_for_document(
        document,
        CssRuleType::Style,
        ParsingMode::DEFAULT,
        &urlextradata,
    );
    let invalid_easing = || Error::Type(c"\"easing\" is not a valid timing function".to_owned());
    let mut keyframes = Vec::with_capacity(processed_keyframes.len());
    for keyframe in processed_keyframes {
        // Step 8.1 For each property-value pair in frame, parse the property value using the syntax specified
        // for that property. If the property value is invalid according to the syntax for the property, discard
        // the property-value pair.
        let declarations = keyframe
            .property_values
            .into_iter()
            .filter_map(|(property, value)| {
                parse_single_property_declaration(property, &value.str(), &mut parser_context)
            })
            .collect();

        // Step 8.2 Let the timing function of frame be the result of parsing the “easing” property on frame
        // using the CSS syntax defined for the easing member of the EffectTiming dictionary. If parsing the
        // “easing” property fails, throw a TypeError and abort this procedure.
        let easing_function = match keyframe.easing {
            Some(easing) => {
                parse_easing_function(document, &easing.str()).ok_or_else(invalid_easing)?
            },
            None => TimingFunction::Keyword(TimingKeyword::Linear),
        };

        keyframes.push(Keyframe {
            offset: keyframe.offset,
            computed_offset: keyframe.computed_offset.unwrap_or(1.0),
            easing_function,
            composite: keyframe.composite,
            declarations,
        });
    }

    // Step 9. Parse each of the values in unused easings using the CSS syntax defined for easing member of the
    // EffectTiming interface, and if any of the values fail to parse, throw a TypeError and abort this procedure.
    for easing in unused_easings {
        parse_easing_function(document, &easing.str()).ok_or_else(invalid_easing)?;
    }

    Ok(keyframes)
}

/// Step 5, "Otherwise", of <https://drafts.csswg.org/web-animations-1/#process-a-keyframes-argument>, from
/// its second substep on. Returns the "unused easings".
fn expand_property_indexed_keyframe(
    keyframe: KeyframeLikeObject,
    processed_keyframes: &mut Vec<ProcessedKeyframe>,
) -> Vec<DOMString> {
    // Step 5.2 For each member, m, in property-indexed keyframe, perform the following steps:
    for (property, values) in keyframe.property_values {
        // Step 5.2.4 For each value, v, in property values perform the following steps:
        let mut property_keyframes: Vec<_> = values
            .into_iter()
            .map(|value| ProcessedKeyframe {
                offset: None,
                computed_offset: None,
                easing: None,
                composite: CompositeOperationOrAuto::Auto,
                property_values: vec![(property.clone(), value)],
            })
            .collect();
        // Step 5.2.5 Apply the procedure to compute missing keyframe offsets to property keyframes.
        compute_missing_keyframe_offsets(&mut property_keyframes);
        // Step 5.2.6 Add keyframes in property keyframes to processed keyframes.
        processed_keyframes.append(&mut property_keyframes);
    }

    // Step 5.3 Sort processed keyframes by the computed keyframe offset of each keyframe in increasing order.
    processed_keyframes.sort_by(|a, b| {
        let a = a.computed_offset.unwrap_or_default();
        a.total_cmp(&b.computed_offset.unwrap_or_default())
    });

    // Step 5.4 Merge adjacent keyframes in processed keyframes when they have equal computed keyframe offsets.
    processed_keyframes.dedup_by(|next, kept| {
        let merge = next.computed_offset == kept.computed_offset;
        if merge {
            kept.property_values.append(&mut next.property_values);
        }
        merge
    });

    // Step 5.5 - 5.7 Assign each offset in the list to the keyframe with corresponding position.
    for (keyframe, offset) in processed_keyframes.iter_mut().zip(&keyframe.offsets) {
        keyframe.offset = *offset;
    }
    if keyframe.offsets.iter().any(|offset| offset.is_some()) {
        compute_missing_keyframe_offsets(processed_keyframes);
    }

    // Step 5.8 - 5.10 Assign the easings, repeating the list as often as it takes.
    if !keyframe.easings.is_empty() {
        for (keyframe, easing) in processed_keyframes
            .iter_mut()
            .zip(keyframe.easings.iter().cycle())
        {
            keyframe.easing = Some(easing.clone());
        }
    }

    // Step 5.12 Assign the composite operations in the same way.
    if !keyframe.composites.is_empty() {
        for (keyframe, composite) in processed_keyframes
            .iter_mut()
            .zip(keyframe.composites.iter().cycle())
        {
            keyframe.composite = *composite;
        }
    }

    // Step 5.11 If easings has more items than processed keyframes, store the excess items in unused easings.
    keyframe
        .easings
        .into_iter()
        .skip(processed_keyframes.len())
        .collect()
}

/// <https://drafts.csswg.org/web-animations-1/#compute-missing-keyframe-offsets>
fn compute_missing_keyframe_offsets(keyframes: &mut [ProcessedKeyframe]) {
    // Step 1. For each keyframe, in keyframes, let the computed keyframe offset of the keyframe be equal to
    // its keyframe offset value.
    for keyframe in keyframes.iter_mut() {
        keyframe.computed_offset = keyframe.offset.map(|offset| *offset);
    }

    // Step 2. If keyframes contains more than one keyframe and the computed keyframe offset of the first
    // keyframe in keyframes is null, set the computed keyframe offset of the first keyframe to 0.
    if keyframes.len() > 1 {
        keyframes[0].computed_offset.get_or_insert(0.0);
    }

    // Step 3. If the computed keyframe offset of the last keyframe in keyframes is null, set its computed
    // keyframe offset to 1.
    if let Some(last) = keyframes.last_mut() {
        last.computed_offset.get_or_insert(1.0);
    }

    // Step 4. For each pair of keyframes A and B where A appears before B in keyframes, A and B have a
    // computed keyframe offset that is not null, and all keyframes between A and B have a null computed
    // keyframe offset, calculate the computed keyframe offset of each keyframe between A and B.
    let mut previous: Option<(usize, f64)> = None;
    for index in 0..keyframes.len() {
        let Some(offset) = keyframes[index].computed_offset else {
            continue;
        };
        if let Some((start, start_offset)) = previous {
            let count = (index - start) as f64;
            for between in start + 1..index {
                keyframes[between].computed_offset =
                    Some(start_offset + (offset - start_offset) * (between - start) as f64 / count);
            }
        }
        previous = Some((index, offset));
    }
}

/// A <https://drafts.csswg.org/web-animations-1/#keyframe> whose values are not parsed yet.
struct ProcessedKeyframe {
    offset: Option<Finite<f64>>,
    computed_offset: Option<f64>,
    easing: Option<DOMString>,
    composite: CompositeOperationOrAuto,
    property_values: Vec<(PropertyId, DOMString)>,
}

/// <https://drafts.csswg.org/web-animations-1/#keyframe>
#[derive(JSTraceable, MallocSizeOf)]
struct Keyframe {
    offset: Option<Finite<f64>>,
    /// <https://drafts.csswg.org/web-animations-1/#computed-keyframe-offset>
    computed_offset: f64,
    #[no_trace]
    easing_function: TimingFunction,
    composite: CompositeOperationOrAuto,
    declarations: Vec<KeyframePropertyDeclaration>,
}

impl Keyframe {
    /// All declarations of this keyframe in one block, which resolves conflicts between them as
    /// described in <https://drafts.csswg.org/web-animations-1/#calculating-computed-keyframes>.
    fn combined_declarations(&self) -> PropertyDeclarationBlock {
        let mut declarations: Vec<_> = self
            .declarations
            .iter()
            .map(|declaration| {
                let id = &declaration.property_id;
                // > Longhand properties take precedence over shorthand properties, shorthand
                // > properties with fewer longhand components over those with more, and physical
                // > longhand properties over logical longhand properties. Otherwise, the property
                // > whose IDL attribute name sorts first takes precedence.
                let precedence = match id.as_shorthand() {
                    Ok(shorthand) => (1 + shorthand.longhands().count(), false),
                    Err(longhand_or_custom) => (0, longhand_or_custom.is_logical()),
                };
                let name = id
                    .non_custom_id()
                    .map(|id| animation_property_name_to_idl_attribute_name(id.name()));
                (Reverse((precedence, name)), declaration)
            })
            .collect();
        declarations.sort_by(|(a, _), (b, _)| a.cmp(b));
        let mut block = PropertyDeclarationBlock::new();
        for (_, declaration) in declarations {
            for longhand in declaration.block.declarations() {
                block.push(longhand.clone(), Importance::Normal);
            }
        }
        block
    }
}

#[derive(JSTraceable, MallocSizeOf)]
struct KeyframePropertyDeclaration {
    #[no_trace]
    property_id: PropertyId,
    /// The block is known to only contain declarations for `property_id`. There might
    /// be more than one value if `property_id` is a shorthand.
    #[no_trace]
    block: PropertyDeclarationBlock,
}

/// The "allow lists" flag of <https://drafts.csswg.org/web-animations-1/#process-a-keyframe-like-object>.
#[derive(Clone, Copy, PartialEq)]
enum AllowLists {
    Yes,
    No,
}

/// The result of <https://drafts.csswg.org/web-animations-1/#process-a-keyframe-like-object>. Unless lists
/// were allowed, there is at most one item in each list.
struct KeyframeLikeObject {
    offsets: Vec<Option<Finite<f64>>>,
    easings: Vec<DOMString>,
    composites: Vec<CompositeOperationOrAuto>,
    property_values: Vec<(PropertyId, Vec<DOMString>)>,
}

/// <https://drafts.csswg.org/web-animations-1/#process-a-keyframe-like-object>
fn process_a_keyframe_like_object(
    cx: &mut JSContext,
    keyframe_input: HandleValue,
    allow_lists: AllowLists,
) -> Fallible<KeyframeLikeObject> {
    // Step 1. Run the procedure to convert an ECMAScript value to a dictionary type [WEBIDL] with keyframe input
    // as the ECMAScript value, and the dictionary type depending on the value of the allow lists flag as follows:
    // If allow lists is true,
    // Use the following dictionary type:
    //
    // dictionary BasePropertyIndexedKeyframe {
    //   (double? or sequence<double?>)                         offset = [];
    //   (DOMString or sequence<DOMString>)                     easing = [];
    //   (CompositeOperationOrAuto or sequence<CompositeOperationOrAuto>) composite = [];
    // };
    //
    // Otherwise,
    //     Use the following dictionary type:
    //
    //     dictionary BaseKeyframe {
    //       double?                  offset = null;
    //       DOMString                easing = "linear";
    //       CompositeOperationOrAuto composite = "auto";
    //     };
    //
    // Store the result of this procedure as keyframe output.
    let mut keyframe_output = if allow_lists == AllowLists::Yes {
        // The bindings generator cannot express the first dictionary type, so its members are read here, in
        // the order that Web IDL asks for.
        rooted!(&in(cx) let object = keyframe_input.to_object());
        KeyframeLikeObject {
            composites: get_single_or_sequence(cx, object.handle(), c"composite", convert)?,
            easings: get_single_or_sequence(cx, object.handle(), c"easing", convert_to_string)?,
            offsets: get_single_or_sequence(cx, object.handle(), c"offset", |cx, value| {
                if value.is_null_or_undefined() {
                    return Ok(None);
                }
                convert(cx, value).map(Some)
            })?,
            property_values: Vec::new(),
        }
    } else {
        match BaseKeyframe::from_jsval(cx, keyframe_input, ()) {
            Ok(ConversionResult::Success(keyframe)) => KeyframeLikeObject {
                offsets: vec![keyframe.offset],
                easings: vec![keyframe.easing],
                composites: vec![keyframe.composite],
                property_values: Vec::new(),
            },
            Ok(ConversionResult::Failure(message)) => {
                return Err(Error::Type(message.into_owned()));
            },
            Err(_) => return Err(Error::JSFailed),
        }
    };

    // Step 2. If keyframe input is null or undefined, return keyframe output.
    if keyframe_input.is_null_or_undefined() {
        return Ok(keyframe_output);
    }

    // Steps 3 - 6 are in get_property_values
    rooted!(&in(cx) let object = keyframe_input.to_object());
    keyframe_output.property_values = get_property_values(cx, object.handle(), allow_lists)?;

    // Step 7. Return keyframe output.
    Ok(keyframe_output)
}

/// Convert `value` to a type that does not need any options for that.
fn convert<T: FromJSValConvertible<Config = ()>>(
    cx: &mut JSContext,
    value: HandleValue,
) -> Fallible<T> {
    conversion_result(T::from_jsval(cx, value, ()))
}

fn convert_to_string(cx: &mut JSContext, value: HandleValue) -> Fallible<DOMString> {
    conversion_result(DOMString::from_jsval(
        cx,
        value,
        StringificationBehavior::Default,
    ))
}

fn conversion_result<T>(result: Result<ConversionResult<T>, ()>) -> Fallible<T> {
    match result {
        Ok(ConversionResult::Success(value)) => Ok(value),
        Ok(ConversionResult::Failure(message)) => Err(Error::Type(message.into_owned())),
        Err(()) => Err(Error::JSFailed),
    }
}

/// Convert `value` to the Web IDL type `(T or sequence<T>)`.
fn single_or_sequence<T>(
    cx: &mut JSContext,
    value: HandleValue,
    convert: impl Fn(&mut JSContext, HandleValue) -> Fallible<T>,
) -> Fallible<Vec<T>> {
    if value.is_object() {
        let mut items = Vec::new();
        let result = for_of(cx, value, |cx, item| {
            items.push(convert(cx, item)?);
            Ok(ControlFlow::Continue(()))
        });
        match result {
            Ok(()) => return Ok(items),
            Err(ForOfIterationFailure::ValueIsNotIterable) => {},
            Err(ForOfIterationFailure::JSFailed) => return Err(Error::JSFailed),
            Err(ForOfIterationFailure::Other(error)) => return Err(error),
        }
    }
    Ok(vec![convert(cx, value)?])
}

/// Read a dictionary member of the Web IDL type `(T or sequence<T>)` with a default value of `[]`.
fn get_single_or_sequence<T>(
    cx: &mut JSContext,
    object: HandleObject,
    name: &CStr,
    convert: impl Fn(&mut JSContext, HandleValue) -> Fallible<T>,
) -> Fallible<Vec<T>> {
    rooted!(&in(cx) let mut value = UndefinedValue());
    match get_dictionary_property(cx, object, name, value.handle_mut()) {
        Ok(true) if !value.is_undefined() => single_or_sequence(cx, value.handle(), convert),
        Ok(_) => Ok(Vec::new()),
        Err(()) => Err(Error::JSFailed),
    }
}

/// Implements Step 3-6 of <https://drafts.csswg.org/web-animations-1/#process-a-keyframe-like-object>.
#[expect(unsafe_code)]
fn get_property_values(
    cx: &mut JSContext,
    object: HandleObject,
    allow_lists: AllowLists,
) -> Fallible<Vec<(PropertyId, Vec<DOMString>)>> {
    // The spec tells us to iterate over all animatable properties and see if they're defined
    // on the object. Instead we can iterate over the own properties of the object and see
    // if they're animated properties, that's easier.
    let mut ids = IdVector::new(cx);
    if !GetPropertyKeys(cx, object, JSITER_OWNONLY, ids.handle_mut()) {
        return Err(Error::JSFailed);
    }

    let mut animation_properties = Vec::with_capacity(ids.len());
    for (index, id) in ids.iter().enumerate() {
        rooted!(&in(cx) let id = *id);

        // See if the id for the current property on the object represents a animatable CSS property.
        if !id.is_string() {
            continue;
        }
        rooted!(&in(cx) let mut key_value = UndefinedValue());
        if !JS_IdToValue(cx, id.handle().get(), key_value.handle_mut()) {
            continue;
        }
        rooted!(&in(cx) let js_string = key_value.to_string());
        let Some(js_string) = NonNull::new(js_string.get()) else {
            continue;
        };
        let property_name = unsafe { jsstr_to_string(cx, js_string) };

        let Some(property_id) = lookup_css_property_by_idl_attribute_name(&property_name) else {
            continue;
        };
        debug_assert!(property_id.is_animatable());
        animation_properties.push((property_name, property_id, index));
    }

    // Step 5. Sort animation properties in ascending order by the Unicode codepoints that define each
    // property name.
    animation_properties.sort_by(|(a, ..), (b, ..)| a.cmp(b));

    // Step 6. For each property name in animation properties,
    let mut property_values = Vec::with_capacity(animation_properties.len());
    for (_, property_id, index) in animation_properties {
        // Step 6.1 Let raw value be the result of calling the [[Get]] internal method on keyframe input,
        // with property name as the property key and keyframe input as the receiver.
        // Step 6.2 Check the completion record of raw value.
        rooted!(&in(cx) let id = ids[index]);
        rooted!(&in(cx) let mut raw_value = UndefinedValue());
        if !unsafe {
            JS_GetPropertyById(
                cx.raw_cx(),
                object.into_handle(),
                id.handle().into_handle(),
                raw_value.handle_mut().into_handle_mut(),
            )
        } {
            return Err(Error::JSFailed);
        }

        // Step 6.3 Convert raw value to a DOMString or to a sequence of DOMStrings property values as follows:
        // > If allow lists is true, let property values be the result of converting raw value to IDL type
        // > (DOMString or sequence<DOMString>). If property values is a single DOMString, replace property
        // > values with a sequence of DOMStrings with the original value of property values as the only element.
        // > Otherwise, let property values be the result of converting raw value to a DOMString.
        let values = match allow_lists {
            AllowLists::Yes => single_or_sequence(cx, raw_value.handle(), convert_to_string)?,
            AllowLists::No => vec![convert_to_string(cx, raw_value.handle())?],
        };

        // Step 6.4 Calculate the normalized property name as the result of applying the IDL attribute name
        // to animation property name algorithm to property name.
        // Note: Due to the way our implementation differs from the spec (refer to the comment at
        // the top of this function), we already have the normalized property name.

        // Step 6.5 Add a property to keyframe output with normalized property name as the property name,
        // and property values as the property value.
        property_values.push((property_id, values));
    }

    Ok(property_values)
}

/// Parses `input` as a value for `property`, returning `None` on failure.
fn parse_single_property_declaration(
    property: PropertyId,
    input: &str,
    parser_context: &mut ParserContext<'_>,
) -> Option<KeyframePropertyDeclaration> {
    let mut declaration = SourcePropertyDeclaration::default();
    let mut parser = Parser::new(input);

    // TODO: Consider reporting parse errors somewhere useful, like the devtools console.
    parser
        .parse_entirely(|parser| {
            PropertyDeclaration::parse_into(
                &mut declaration,
                property.clone(),
                parser_context,
                parser,
            )
        })
        .ok()?;

    let mut block = PropertyDeclarationBlock::new();
    block.extend(declaration.drain(), Importance::Normal);

    Some(KeyframePropertyDeclaration {
        property_id: property,
        block,
    })
}

/// This is the inverse of <https://drafts.csswg.org/web-animations-1/#animation-property-name-to-idl-attribute-name>.
fn lookup_css_property_by_idl_attribute_name(attribute_name: &str) -> Option<PropertyId> {
    // Step 1. If property follows the <custom-property-name> production, return property.
    if attribute_name.starts_with("--") {
        return PropertyId::parse_enabled_for_all_content(attribute_name).ok();
    }

    // Step 2. If property refers to the CSS float property, return the string "cssFloat".
    // Step 3. If property refers to the CSS offset property, return the string "cssOffset".
    // Step 4. Otherwise, return the result of applying the CSS property to IDL attribute algorithm
    // [CSSOM] to property.
    static IDL_ATTRIBUTE_TO_ANIMATED_PROPERTY_LOOKUP_TABLE: LazyLock<
        FxHashMap<String, NonCustomPropertyId>,
    > = LazyLock::new(|| {
        log::debug!("Initializing map from IDL attribute names to CSS properties");

        NonCustomPropertyId::iter()
            .filter(|non_custom_property| non_custom_property.is_animatable())
            .filter(|non_custom_property| {
                non_custom_property
                    .to_property_id()
                    .enabled_for_all_content()
            })
            .map(|non_custom_property| {
                let idl_attribute_name =
                    animation_property_name_to_idl_attribute_name(non_custom_property.name());
                (idl_attribute_name, non_custom_property)
            })
            .collect()
    });
    IDL_ATTRIBUTE_TO_ANIMATED_PROPERTY_LOOKUP_TABLE
        .get(attribute_name)
        .copied()
        .map(PropertyId::NonCustom)
}

/// <https://drafts.csswg.org/web-animations-1/#animation-property-name-to-idl-attribute-name>
///
/// # Panics
/// Panics when the property name is empty or consists only of `-` characters.
/// In general it is assumed that `property_name` is a CSS property.
fn animation_property_name_to_idl_attribute_name(property_name: &str) -> String {
    match property_name {
        "float" => return "cssFloat".to_owned(),
        "offset" => return "cssOffset".to_owned(),
        _ => {},
    }

    let mut idl_attribute_name = String::with_capacity(property_name.len());

    let mut chunks = property_name.split('-');
    let Some(first_chunk) = chunks.next() else {
        unreachable!("CSS property name should not consist only of dashes");
    };
    idl_attribute_name.push_str(first_chunk);
    for chunk in chunks {
        let mut characters = chunk.chars();
        let Some(to_capitalize) = characters.next() else {
            continue;
        };
        idl_attribute_name.push(to_capitalize.to_ascii_uppercase());
        idl_attribute_name.push_str(characters.as_str());
    }

    idl_attribute_name
}
