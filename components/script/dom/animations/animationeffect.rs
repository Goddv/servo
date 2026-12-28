/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use cssparser::Parser;
use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::AnimationEffectBinding::{
    AnimationEffectMethods, ComputedEffectTiming, EffectTiming, FillMode, OptionalEffectTiming,
    PlaybackDirection,
};
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::error::{Error, Fallible};
use script_bindings::num::Finite;
use script_bindings::reflector::Reflector;
use script_bindings::root::{Dom, DomRoot};
use script_bindings::str::DOMString;
use style::parser::Parse;
use style::stylesheets::CssRuleType;
use style::values::generics::easing::{BeforeFlag, TimingKeyword};
use style::values::specified::TimingFunction;
use style_traits::{ParsingMode, ToCss};

use crate::css::css::parser_context_for_document;
use crate::dom::animation::Animation;
use crate::dom::bindings::codegen::UnionTypes::UnrestrictedDoubleOrString;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::{Document, Window};

/// <https://drafts.csswg.org/web-animations-1/#animationeffect>
#[dom_struct]
pub(crate) struct AnimationEffect {
    reflector: Reflector,

    /// The window that this `AnimationEffect` was constructed in.
    window: Dom<Window>,

    specified_timing_properties: DomRefCell<SpecifiedTimingProperties>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-effect-associated-animation>
    associated_animation: MutNullableDom<Animation>,
}

/// <https://drafts.csswg.org/web-animations-1/#animation-effect-phases-and-states>
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Phase {
    Before,
    Active,
    After,
    Idle,
}

/// How far an effect is through its keyframes.
#[derive(Clone, Copy)]
pub(crate) struct EffectProgress {
    /// <https://drafts.csswg.org/web-animations-1/#transformed-progress>
    pub(crate) value: f64,
    /// <https://drafts.csswg.org/css-easing/#before-flag>
    before_flag: bool,
}

impl EffectProgress {
    pub(crate) fn before_flag(&self) -> BeforeFlag {
        if self.before_flag {
            BeforeFlag::Set
        } else {
            BeforeFlag::Unset
        }
    }
}

#[derive(Clone, JSTraceable, MallocSizeOf)]
struct SpecifiedTimingProperties {
    /// <https://drafts.csswg.org/web-animations-1/#start-delay>
    start_delay: Finite<f64>,

    /// <https://drafts.csswg.org/web-animations-1/#end-delay>
    end_delay: Finite<f64>,

    /// <https://drafts.csswg.org/web-animations-1/#fill-mode>
    fill_mode: FillMode,

    /// <https://drafts.csswg.org/web-animations-1/#iteration-count>
    iteration_count: f64,

    /// <https://drafts.csswg.org/web-animations-1/#iteration-start>
    iteration_start: Finite<f64>,

    /// <https://drafts.csswg.org/web-animations-1/#iteration-duration>
    iteration_duration: IterationDurationOrAuto,

    /// <https://drafts.csswg.org/web-animations-1/#playback-direction>
    playback_direction: PlaybackDirection,

    /// <https://drafts.csswg.org/css-easing-2/#easing-function>
    #[no_trace]
    easing_function: TimingFunction,
}

impl AnimationEffect {
    pub(crate) fn new_inherited(window: &Window) -> Self {
        Self {
            reflector: Reflector::new(),
            window: Dom::from_ref(window),

            // These are the defaults of the EffectTiming dictionary, which apply to any timing
            // property that the constructor's options leave out.
            specified_timing_properties: DomRefCell::new(SpecifiedTimingProperties {
                start_delay: Default::default(),
                end_delay: Default::default(),
                fill_mode: FillMode::Auto,
                iteration_count: 1.0,
                iteration_start: Default::default(),
                iteration_duration: IterationDurationOrAuto::Auto,
                playback_direction: PlaybackDirection::Normal,
                easing_function: TimingFunction::Keyword(TimingKeyword::Linear),
            }),
            associated_animation: Default::default(),
        }
    }

    pub(crate) fn associated_animation(&self) -> Option<DomRoot<Animation>> {
        self.associated_animation.get()
    }

    pub(crate) fn set_associated_animation(&self, animation: Option<&Animation>) {
        self.associated_animation.set(animation);
    }

    /// <https://drafts.csswg.org/web-animations-1/#iteration-duration>, in milliseconds.
    fn iteration_duration(&self) -> f64 {
        self.specified_timing_properties
            .borrow()
            .iteration_duration
            .computed_value()
    }

    /// <https://drafts.csswg.org/web-animations-1/#active-duration>, in milliseconds.
    pub(crate) fn active_duration(&self) -> f64 {
        let iteration_count = self.specified_timing_properties.borrow().iteration_count;
        let iteration_duration = self.iteration_duration();
        // > If either the iteration duration or iteration count are zero, the active duration is
        // > zero. This clarification is needed since the result of infinity multiplied by zero is
        // > undefined according to IEEE 754-2008.
        if iteration_duration == 0.0 || iteration_count == 0.0 {
            return 0.0;
        }
        iteration_duration * iteration_count
    }

    /// <https://drafts.csswg.org/web-animations-1/#end-time>, in milliseconds.
    pub(crate) fn end_time(&self) -> f64 {
        let (start_delay, end_delay) = {
            let timing = self.specified_timing_properties.borrow();
            (*timing.start_delay, *timing.end_delay)
        };
        (start_delay + self.active_duration() + end_delay).max(0.0)
    }

    /// <https://drafts.csswg.org/web-animations-1/#local-time>, in milliseconds.
    pub(crate) fn local_time(&self) -> Option<f64> {
        // > If the animation effect is associated with an animation, the local time is the current
        // > time of the animation. Otherwise, the local time is unresolved.
        self.associated_animation
            .get()
            .and_then(|animation| animation.current_time())
    }

    fn computed_fill_mode(&self) -> FillMode {
        match self.specified_timing_properties.borrow().fill_mode {
            FillMode::Auto => FillMode::None,
            fill_mode => fill_mode,
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-effect-phases-and-states>
    pub(crate) fn phase(&self) -> Phase {
        self.phase_with_endpoint(false)
    }

    /// The animation effect phase. If `endpoint_inclusive` is true, the active interval includes
    /// the instant at which it ends (or starts, when playing backwards).
    fn phase_with_endpoint(&self, endpoint_inclusive: bool) -> Phase {
        let Some(local_time) = self.local_time() else {
            return Phase::Idle;
        };
        let start_delay = *self.specified_timing_properties.borrow().start_delay;
        let end_time = self.end_time();
        let active_duration = self.active_duration();
        let before_active_boundary_time = start_delay.min(end_time).max(0.0);
        let active_after_boundary_time = (start_delay + active_duration).min(end_time).max(0.0);
        let playback_rate = self
            .associated_animation
            .get()
            .map_or(1.0, |animation| animation.playback_rate());
        let animation_direction_backwards = playback_rate < 0.0;
        if local_time < before_active_boundary_time ||
            (animation_direction_backwards &&
                !endpoint_inclusive &&
                local_time == before_active_boundary_time)
        {
            return Phase::Before;
        }
        if local_time > active_after_boundary_time ||
            (!animation_direction_backwards &&
                !endpoint_inclusive &&
                local_time == active_after_boundary_time)
        {
            return Phase::After;
        }
        Phase::Active
    }

    /// <https://drafts.csswg.org/web-animations-1/#active-time>
    fn active_time(&self, phase: Phase) -> Option<f64> {
        let local_time = self.local_time()?;
        let start_delay = *self.specified_timing_properties.borrow().start_delay;
        let fill_mode = self.computed_fill_mode();
        match phase {
            Phase::Before => matches!(fill_mode, FillMode::Backwards | FillMode::Both)
                .then(|| (local_time - start_delay).max(0.0)),
            Phase::Active => Some(local_time - start_delay),
            Phase::After => matches!(fill_mode, FillMode::Forwards | FillMode::Both).then(|| {
                (local_time - start_delay)
                    .min(self.active_duration())
                    .max(0.0)
            }),
            Phase::Idle => None,
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#overall-progress>
    fn overall_progress(&self, phase: Phase) -> Option<f64> {
        let active_time = self.active_time(phase)?;
        let iteration_start = *self.specified_timing_properties.borrow().iteration_start;
        let iteration_duration = self.iteration_duration();
        let overall_progress = if iteration_duration == 0.0 {
            if phase == Phase::Before {
                0.0
            } else {
                self.specified_timing_properties.borrow().iteration_count
            }
        } else {
            active_time / iteration_duration
        };
        Some(overall_progress + iteration_start)
    }

    /// <https://drafts.csswg.org/web-animations-1/#simple-iteration-progress>
    fn simple_iteration_progress(&self, phase: Phase) -> Option<f64> {
        let overall_progress = self.overall_progress(phase)?;
        let (iteration_count, iteration_start) = {
            let timing = self.specified_timing_properties.borrow();
            (timing.iteration_count, *timing.iteration_start)
        };
        let mut progress = if overall_progress.is_infinite() {
            iteration_start % 1.0
        } else {
            overall_progress % 1.0
        };
        let active_time = self.active_time(phase)?;
        if progress == 0.0 &&
            matches!(phase, Phase::Active | Phase::After) &&
            active_time == self.active_duration() &&
            iteration_count != 0.0
        {
            progress = 1.0;
        }
        Some(progress)
    }

    /// <https://drafts.csswg.org/web-animations-1/#current-iteration>
    fn current_iteration(&self, phase: Phase) -> Option<f64> {
        // > If the active time is unresolved, return unresolved.
        self.active_time(phase)?;
        let iteration_count = self.specified_timing_properties.borrow().iteration_count;
        if phase == Phase::After && iteration_count.is_infinite() {
            return Some(f64::INFINITY);
        }
        let simple_iteration_progress = self.simple_iteration_progress(phase)?;
        let overall_progress = self.overall_progress(phase)?;
        if simple_iteration_progress == 1.0 {
            return Some(overall_progress.floor() - 1.0);
        }
        Some(overall_progress.floor())
    }

    /// <https://drafts.csswg.org/web-animations-1/#directed-progress>
    fn directed_progress(&self, phase: Phase) -> Option<f64> {
        let simple_iteration_progress = self.simple_iteration_progress(phase)?;
        Some(if self.directed_progress_is_forwards(phase) {
            simple_iteration_progress
        } else {
            1.0 - simple_iteration_progress
        })
    }

    /// <https://drafts.csswg.org/web-animations-1/#transformed-progress>
    pub(crate) fn transformed_progress(&self) -> Option<f64> {
        self.effect_progress(false).map(|progress| progress.value)
    }

    /// The transformed progress together with the side from which steps are approached.
    pub(crate) fn effect_progress(&self, endpoint_inclusive: bool) -> Option<EffectProgress> {
        let phase = self.phase_with_endpoint(endpoint_inclusive);
        let directed_progress = self.directed_progress(phase)?;
        let current_direction_forwards = self.directed_progress_is_forwards(phase);
        let mut progress = EffectProgress {
            value: directed_progress,
            before_flag: (phase == Phase::Before && current_direction_forwards) ||
                (phase == Phase::After && !current_direction_forwards),
        };
        let easing = self
            .specified_timing_properties
            .borrow()
            .easing_function
            .to_computed_value_without_context();
        progress.value = easing.calculate_output(directed_progress, progress.before_flag(), 1e-7);
        Some(progress)
    }

    /// Whether the <https://drafts.csswg.org/web-animations-1/#current-direction> is forwards.
    fn directed_progress_is_forwards(&self, phase: Phase) -> bool {
        match self.specified_timing_properties.borrow().playback_direction {
            PlaybackDirection::Normal => true,
            PlaybackDirection::Reverse => false,
            direction => {
                let mut d = self.current_iteration(phase).unwrap_or(0.0);
                if direction == PlaybackDirection::Alternate_reverse {
                    d += 1.0;
                }
                d.is_infinite() || d % 2.0 == 0.0
            },
        }
    }

    pub(crate) fn window(&self) -> &Window {
        &self.window
    }

    /// <https://drafts.csswg.org/web-animations-1/#update-the-timing-properties-of-an-animation-effect>
    pub(crate) fn update_the_timing_properties(
        &self,
        input: &OptionalEffectTiming,
    ) -> Fallible<()> {
        // Step 1. If the iterationStart member of input exists and is less than zero,
        // throw a TypeError and abort this procedure.
        if input
            .iterationStart
            .is_some_and(|iteration_start| *iteration_start < 0.0)
        {
            return Err(Error::Type(
                c"Negative values for iterationStart are not allowed".to_owned(),
            ));
        }

        // Step 2. If the iterations member of input exists, and is less than zero or is the value NaN,
        // throw a TypeError and abort this procedure.
        if input
            .iterations
            .is_some_and(|iterations| iterations < 0.0 || iterations.is_nan())
        {
            return Err(Error::Type(
                c"\"iterations\" must be a positive number".to_owned(),
            ));
        }

        // Step 3. If the duration member of input exists, and is less than zero, is the value NaN,
        // or is a string other than the lowercase auto, throw a TypeError and abort this procedure.
        let Ok(duration) = input
            .duration
            .as_ref()
            .map(|duration| match duration {
                UnrestrictedDoubleOrString::UnrestrictedDouble(double) => {
                    if *double < 0.0 || double.is_nan() {
                        Err(())
                    } else {
                        Ok(IterationDurationOrAuto::Duration(*double))
                    }
                },
                UnrestrictedDoubleOrString::String(string) => {
                    if string == "auto" {
                        Ok(IterationDurationOrAuto::Auto)
                    } else {
                        Err(())
                    }
                },
            })
            .transpose()
        else {
            return Err(Error::Type(
                c"\"duration\" must be a positive number".to_owned(),
            ));
        };

        // Step 4. If the easing member of input exists but cannot be parsed using the <easing-function> production [CSS-EASING-1],
        // throw a TypeError and abort this procedure.
        let Ok(easing) = input
            .easing
            .as_ref()
            .map(|easing| parse_easing_function(&self.window.Document(), &easing.str()).ok_or(()))
            .transpose()
        else {
            return Err(Error::Type(
                c"\"easing\" is not a valid timing function".to_owned(),
            ));
        };

        // Step 5. Assign each member that exists in input to the corresponding timing property of effect as follows:
        // delay → start delay
        let mut specified_timing_properties = self.specified_timing_properties.borrow_mut();
        if let Some(start_delay) = input.delay {
            specified_timing_properties.start_delay = start_delay;
        }

        // endDelay → end delay
        if let Some(end_delay) = input.endDelay {
            specified_timing_properties.end_delay = end_delay;
        }

        // fill → fill mode
        if let Some(fill) = input.fill {
            specified_timing_properties.fill_mode = fill;
        }

        // iterationStart → iteration start
        if let Some(iteration_start) = input.iterationStart {
            specified_timing_properties.iteration_start = iteration_start;
        }

        // iterations → iteration count
        if let Some(iterations) = input.iterations {
            specified_timing_properties.iteration_count = iterations;
        }

        // duration → iteration duration
        if let Some(duration) = duration {
            specified_timing_properties.iteration_duration = duration;
        }

        // direction → playback direction
        if let Some(direction) = input.direction {
            specified_timing_properties.playback_direction = direction;
        }

        // easing → easing function
        if let Some(easing) = easing {
            specified_timing_properties.easing_function = easing;
        }
        Ok(())
    }
}

impl AnimationEffectMethods<crate::DomTypeHolder> for AnimationEffect {
    /// <https://drafts.csswg.org/web-animations-1/#dom-animationeffect-gettiming>
    fn GetTiming(&self) -> EffectTiming {
        // > Returns the specified timing properties for this animation effect.
        let specified_timing_properties = self.specified_timing_properties.borrow();
        EffectTiming {
            delay: specified_timing_properties.start_delay,
            direction: specified_timing_properties.playback_direction,
            duration: specified_timing_properties.iteration_duration.into(),
            easing: specified_timing_properties
                .easing_function
                .to_css_string()
                .into(),
            endDelay: specified_timing_properties.end_delay,
            fill: specified_timing_properties.fill_mode,
            iterationStart: specified_timing_properties.iteration_start,
            iterations: specified_timing_properties.iteration_count,
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animationeffect-getcomputedtiming>
    fn GetComputedTiming(&self) -> ComputedEffectTiming {
        // > Returns the calculated timing properties for this animation effect.
        let specified_timing_properties = self.specified_timing_properties.borrow().clone();

        // > while getTiming() can return the string auto, getComputedTiming() must return a number
        // > corresponding to the calculated value of the iteration duration as defined in the description
        // > of the duration member of the EffectTiming interface.
        // > In this level of the specification, that simply means that an auto value is replaced by zero.
        let computed_duration = specified_timing_properties
            .iteration_duration
            .computed_value();

        // > likewise, while getTiming() can return the string auto, getComputedTiming() must return the
        // > specific FillMode used for timing calculations as defined in the description of the fill
        // > member of the EffectTiming interface.
        // > In this level of the specification, that simply means that an auto value is replaced by the none FillMode.
        let computed_fill_mode = if specified_timing_properties.fill_mode == FillMode::Auto {
            FillMode::None
        } else {
            specified_timing_properties.fill_mode
        };

        ComputedEffectTiming {
            parent: EffectTiming {
                delay: specified_timing_properties.start_delay,
                direction: specified_timing_properties.playback_direction,
                duration: UnrestrictedDoubleOrString::UnrestrictedDouble(computed_duration),
                easing: specified_timing_properties
                    .easing_function
                    .to_css_string()
                    .into(),
                endDelay: specified_timing_properties.end_delay,
                fill: computed_fill_mode,
                iterationStart: specified_timing_properties.iteration_start,
                iterations: specified_timing_properties.iteration_count,
            },
            endTime: Some(self.end_time()),
            activeDuration: Some(self.active_duration()),
            localTime: Some(self.local_time().and_then(Finite::new)),
            progress: Some(self.transformed_progress().and_then(Finite::new)),
            currentIteration: Some(self.current_iteration(self.phase())),
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animationeffect-updatetiming>
    fn UpdateTiming(&self, cx: &mut JSContext, timing: &OptionalEffectTiming) -> Fallible<()> {
        // > Updates the specified timing properties of this animation effect by performing the procedure
        // > to update the timing properties of an animation effect passing the timing parameter as input.
        self.update_the_timing_properties(timing)?;
        if let Some(animation) = self.associated_animation.get() {
            animation.effect_timing_changed(cx);
        }
        Ok(())
    }
}

/// Parse an `<easing-function>`, which has to be all of `input`.
pub(crate) fn parse_easing_function(document: &Document, input: &str) -> Option<TimingFunction> {
    // None of these values should matter
    let urlextradata = document.url().into_url().into();
    let parser_context = parser_context_for_document(
        document,
        CssRuleType::Style,
        ParsingMode::DEFAULT,
        &urlextradata,
    );
    Parser::new(input)
        .parse_entirely(|parser| TimingFunction::parse(&parser_context, parser))
        .ok()
}

#[derive(Clone, Copy, Debug, JSTraceable, MallocSizeOf)]
enum IterationDurationOrAuto {
    Duration(f64),
    Auto,
}

impl IterationDurationOrAuto {
    fn computed_value(&self) -> f64 {
        match self {
            IterationDurationOrAuto::Auto => 0.0,
            IterationDurationOrAuto::Duration(double) => *double,
        }
    }
}

impl From<IterationDurationOrAuto> for UnrestrictedDoubleOrString {
    fn from(value: IterationDurationOrAuto) -> Self {
        match value {
            IterationDurationOrAuto::Auto => {
                UnrestrictedDoubleOrString::String(DOMString::from_static("auto"))
            },
            IterationDurationOrAuto::Duration(double) => {
                UnrestrictedDoubleOrString::UnrestrictedDouble(double)
            },
        }
    }
}
