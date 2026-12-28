/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The playback model of <https://drafts.csswg.org/web-animations-1/#animations>.
//!
//! Animations keep time, change state, settle their promises and fire their events as the spec
//! describes. Whenever something changes that their effect depends on, they tell the element that
//! the effect targets. See [`crate::dom::effectstack`] for how that ends up in its style.

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

use dom_struct::dom_struct;
use js::context::{JSContext, NoGC};
use js::rust::HandleObject;
use layout_api::QueryMsg;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::inheritance::Castable;
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::{Dom, DomRoot};
use script_bindings::str::DOMString;
use stylo_atoms::Atom;

use crate::dom::animationeffect::{AnimationEffect, Phase};
use crate::dom::animationplaybackevent::AnimationPlaybackEvent;
use crate::dom::bindings::codegen::Bindings::AnimationBinding::{
    AnimationMethods, AnimationPlayState, AnimationReplaceState,
};
use crate::dom::bindings::codegen::Bindings::AnimationPlaybackEventBinding::AnimationPlaybackEventInit;
use crate::dom::bindings::codegen::Bindings::CSSStyleDeclarationBinding::CSSStyleDeclarationMethods;
use crate::dom::bindings::codegen::Bindings::EventBinding::EventInit;
use crate::dom::bindings::codegen::Bindings::HTMLElementBinding::HTMLElementMethods;
use crate::dom::bindings::codegen::Bindings::SVGElementBinding::SVGElementMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::{Error, ErrorResult};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::css::cssstyledeclaration::CSSStyleDeclaration;
use crate::dom::effectstack::compute_effect_stack;
use crate::dom::event::Event;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::keyframeeffect::KeyframeEffect;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::promise::{Promise, RootedPromise, TracedPromise};
use crate::dom::svg::svgelement::SVGElement;
use crate::dom::types::AnimationTimeline;
use crate::dom::window::Window;
use crate::realms::enter_auto_realm;
use crate::runtime::job_queue::MicrotaskRunnable;

/// <https://drafts.csswg.org/web-animations-1/#pending-play-task> and
/// <https://drafts.csswg.org/web-animations-1/#pending-pause-task>
#[derive(Clone, Copy, Debug, JSTraceable, MallocSizeOf, PartialEq)]
enum PendingTask {
    Play,
    Pause,
}

/// <https://drafts.csswg.org/web-animations-1/#animation>
#[dom_struct]
pub(crate) struct Animation {
    event_target: EventTarget,

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    id: DomRefCell<DOMString>,

    /// <https://drafts.csswg.org/web-animations-1/#timeline>
    timeline: MutNullableDom<AnimationTimeline>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-associated-effect>
    associated_effect: MutNullableDom<AnimationEffect>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-start-time>, in milliseconds.
    start_time: Cell<Option<f64>>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-hold-time>, in milliseconds.
    hold_time: Cell<Option<f64>>,

    /// <https://drafts.csswg.org/web-animations-1/#previous-current-time>
    previous_current_time: Cell<Option<f64>>,

    /// <https://drafts.csswg.org/web-animations-1/#playback-rate>
    playback_rate: Cell<f64>,

    /// <https://drafts.csswg.org/web-animations-1/#pending-playback-rate>
    pending_playback_rate: Cell<Option<f64>>,

    /// The pending play or pause task, if there is one.
    pending_task: Cell<Option<PendingTask>>,

    /// <https://drafts.csswg.org/web-animations-1/#current-ready-promise>
    ready_promise: DomRefCell<TracedPromise>,

    /// <https://drafts.csswg.org/web-animations-1/#current-finished-promise>
    finished_promise: DomRefCell<TracedPromise>,

    /// Whether a microtask to run the finish notification steps is queued.
    finish_notification_queued: Cell<bool>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-replace-state>
    replace_state: Cell<AnimationReplaceState>,

    /// The position of this animation in the global animation list, which decides between
    /// animations of the same property.
    /// <https://drafts.csswg.org/web-animations-1/#animation-class>
    sequence_number: u64,

    /// Whether the document updates this animation on its animation frames.
    has_animation_frames: Cell<bool>,
}

impl Animation {
    fn new_inherited(ready_promise: TracedPromise, finished_promise: TracedPromise) -> Self {
        static NEXT_SEQUENCE_NUMBER: AtomicU64 = AtomicU64::new(0);

        Self {
            event_target: EventTarget::new_inherited(),
            id: Default::default(),
            timeline: Default::default(),
            associated_effect: Default::default(),
            start_time: Cell::new(None),
            hold_time: Cell::new(None),
            previous_current_time: Cell::new(None),
            playback_rate: Cell::new(1.0),
            pending_playback_rate: Cell::new(None),
            pending_task: Cell::new(None),
            ready_promise: DomRefCell::new(ready_promise),
            finished_promise: DomRefCell::new(finished_promise),
            finish_notification_queued: Cell::new(false),
            replace_state: Cell::new(AnimationReplaceState::Active),
            sequence_number: NEXT_SEQUENCE_NUMBER.fetch_add(1, Ordering::Relaxed),
            has_animation_frames: Cell::new(false),
        }
    }

    fn new_with_proto(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        // > The current ready promise is initially a resolved Promise created using the procedure
        // > to create a new resolved Promise with the animation itself as its value. The current
        // > finished promise is initially a new Promise.
        let ready_promise = Promise::new(cx, global);
        let finished_promise = Promise::new(cx, global);
        let animation = reflect_dom_object_with_proto(
            cx,
            Box::new(Self::new_inherited(
                ready_promise.to_traced(),
                finished_promise.to_traced(),
            )),
            global,
            proto,
        );
        ready_promise.resolve_native(cx, &animation);
        animation
    }

    fn window(&self) -> DomRoot<Window> {
        DomRoot::downcast::<Window>(self.global()).expect("Animations only exist in windows")
    }

    /// The current time of the associated timeline, in milliseconds.
    fn timeline_time(&self) -> Option<f64> {
        self.timeline
            .get()
            .map(|timeline| timeline.current_time_in_seconds() * 1000.0)
    }

    /// Whether this animation is associated with an active timeline. A document timeline is
    /// active as long as its document is.
    fn has_active_timeline(&self) -> bool {
        self.timeline_time().is_some()
    }

    pub(crate) fn playback_rate(&self) -> f64 {
        self.playback_rate.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#effective-playback-rate>
    fn effective_playback_rate(&self) -> f64 {
        self.pending_playback_rate
            .get()
            .unwrap_or(self.playback_rate.get())
    }

    /// <https://drafts.csswg.org/web-animations-1/#apply-any-pending-playback-rate>
    fn apply_any_pending_playback_rate(&self) {
        if let Some(rate) = self.pending_playback_rate.take() {
            self.playback_rate.set(rate);
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#associated-effect-end>
    fn associated_effect_end(&self) -> f64 {
        self.associated_effect
            .get()
            .map_or(0.0, |effect| effect.end_time())
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-current-time>, in milliseconds.
    pub(crate) fn current_time(&self) -> Option<f64> {
        self.current_time_with_hold_time(self.hold_time.get())
    }

    fn current_time_with_hold_time(&self, hold_time: Option<f64>) -> Option<f64> {
        if let Some(hold_time) = hold_time {
            return Some(hold_time);
        }
        let timeline_time = self.timeline_time()?;
        let start_time = self.start_time.get()?;
        Some((timeline_time - start_time) * self.playback_rate.get())
    }

    /// <https://drafts.csswg.org/web-animations-1/#play-states>
    fn play_state(&self) -> AnimationPlayState {
        let current_time = self.current_time();
        let pending_task = self.pending_task.get();
        if current_time.is_none() && self.start_time.get().is_none() && pending_task.is_none() {
            return AnimationPlayState::Idle;
        }
        if pending_task == Some(PendingTask::Pause) ||
            (self.start_time.get().is_none() && pending_task != Some(PendingTask::Play))
        {
            return AnimationPlayState::Paused;
        }
        if let Some(current_time) = current_time {
            let rate = self.effective_playback_rate();
            if (rate > 0.0 && current_time >= self.associated_effect_end()) ||
                (rate < 0.0 && current_time <= 0.0)
            {
                return AnimationPlayState::Finished;
            }
        }
        AnimationPlayState::Running
    }

    pub(crate) fn sequence_number(&self) -> u64 {
        self.sequence_number
    }

    pub(crate) fn keyframe_effect(&self) -> Option<DomRoot<KeyframeEffect>> {
        self.associated_effect
            .get()
            .and_then(DomRoot::downcast::<KeyframeEffect>)
    }

    /// <https://drafts.csswg.org/web-animations-1/#in-effect>
    pub(crate) fn is_in_effect(&self) -> bool {
        self.associated_effect
            .get()
            .is_some_and(|effect| effect.transformed_progress().is_some())
    }

    /// <https://drafts.csswg.org/web-animations-1/#current>
    fn is_current(&self) -> bool {
        let Some(effect) = self.associated_effect.get() else {
            return false;
        };
        match effect.phase() {
            Phase::Active => self.play_state() != AnimationPlayState::Finished,
            Phase::Before => self.playback_rate.get() > 0.0,
            Phase::After => self.playback_rate.get() < 0.0,
            Phase::Idle => false,
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#relevant-animations>
    pub(crate) fn is_relevant(&self) -> bool {
        self.replace_state.get() != AnimationReplaceState::Removed &&
            (self.is_in_effect() || self.is_current())
    }

    /// <https://drafts.csswg.org/web-animations-1/#replaceable-animation>
    pub(crate) fn is_replaceable(&self) -> bool {
        self.replace_state.get() != AnimationReplaceState::Removed &&
            self.play_state() == AnimationPlayState::Finished &&
            self.has_active_timeline() &&
            self.is_in_effect()
    }

    pub(crate) fn is_persisted(&self) -> bool {
        self.replace_state.get() == AnimationReplaceState::Persisted
    }

    /// The steps for one animation of
    /// <https://drafts.csswg.org/web-animations-1/#remove-replaced-animations>.
    pub(crate) fn remove_replaced(&self, no_gc: &NoGC) {
        // Step 1. Set animation's replace state to removed.
        self.replace_state.set(AnimationReplaceState::Removed);
        self.update_effect_stack(no_gc);

        // Step 2. Create an AnimationPlaybackEvent, removeEvent.
        // Step 3. Set removeEvent's type attribute to remove.
        // Step 4. Set removeEvent's currentTime attribute to the current time of animation.
        // Step 5. Set removeEvent's timelineTime attribute to the current time of the timeline
        // with which animation is associated.
        // Step 6. If animation has a document for timing, then append removeEvent to its document
        // for timing's pending animation event queue along with its target, animation.
        self.queue_playback_event(
            Atom::from("remove"),
            self.current_time(),
            self.timeline_time(),
        );
    }

    /// Tell the element that this animation's effect applies to about a change that may affect
    /// its style.
    fn update_effect_stack(&self, no_gc: &NoGC) {
        let Some(target) = self
            .keyframe_effect()
            .and_then(|effect| effect.styled_target())
        else {
            return;
        };
        if target.update_script_animation(no_gc, self, self.is_relevant()) {
            target
                .owner_document_unrooted(no_gc)
                .animation_manager()
                .note_script_animation_change(&target);
        }
    }

    /// The effect is about to be taken away or to get a different target, so the current target
    /// is no longer affected by this animation.
    pub(crate) fn leave_effect_stack(&self, no_gc: &NoGC) {
        let Some(target) = self
            .keyframe_effect()
            .and_then(|effect| effect.styled_target())
        else {
            return;
        };
        if target.update_script_animation(no_gc, self, false) {
            target
                .owner_document_unrooted(no_gc)
                .animation_manager()
                .note_script_animation_change(&target);
        }
    }

    /// Something other than the timing of the associated effect has changed.
    pub(crate) fn effect_changed(&self, no_gc: &NoGC) {
        self.update_effect_stack(no_gc);
        self.request_animation_frames();
    }

    /// The timing of the associated effect has changed.
    pub(crate) fn effect_timing_changed(&self, cx: &mut JSContext) {
        self.update_finished_state(cx, false, false);
        self.request_animation_frames();
    }

    /// Set whether the document updates this animation on its animation frames, and return
    /// whether it did before.
    pub(crate) fn set_has_animation_frames(&self, has_animation_frames: bool) -> bool {
        self.has_animation_frames.replace(has_animation_frames)
    }

    /// Whether this animation needs the document's animation frames: it has a task waiting for
    /// the next frame, it is running toward the end of its effect, or it runs forever and can be
    /// seen doing that.
    fn needs_animation_frames(&self) -> bool {
        if self.pending_task.get().is_some() {
            return true;
        }
        if self.playback_rate.get() == 0.0 || self.play_state() != AnimationPlayState::Running {
            return false;
        }
        self.associated_effect_end().is_finite() ||
            self.keyframe_effect()
                .is_some_and(|effect| effect.has_visible_target())
    }

    /// Ask the document to update this animation on its animation frames.
    pub(crate) fn request_animation_frames(&self) {
        if !self.has_animation_frames.get() && self.needs_animation_frames() {
            let window = self.window();
            window
                .Document()
                .animation_manager()
                .add_web_animation(&window, self);
        }
    }

    fn new_promise(&self, cx: &mut JSContext) -> TracedPromise {
        Promise::new(cx, &self.global()).to_traced()
    }

    fn resolve_ready_promise(&self, cx: &mut JSContext) {
        let promise = self.ready_promise.borrow().root(cx);
        if promise.is_pending() {
            promise.resolve_native(cx, &DomRoot::from_ref(self));
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#silently-set-the-current-time>
    fn silently_set_the_current_time(&self, seek_time: Option<f64>) -> ErrorResult {
        // Step 1. If seek time is an unresolved time value, then perform the following steps.
        let Some(seek_time) = seek_time else {
            // Step 1.1 If the current time is resolved, then throw a TypeError.
            if self.current_time().is_some() {
                return Err(Error::Type(
                    c"currentTime may not be set to null".to_owned(),
                ));
            }
            // Step 1.2 Abort these steps.
            return Ok(());
        };

        // Step 2. Update either animation's hold time or start time as follows:
        if self.hold_time.get().is_some() ||
            self.start_time.get().is_none() ||
            !self.has_active_timeline() ||
            self.playback_rate.get() == 0.0
        {
            // > Set animation's hold time to seek time.
            self.hold_time.set(Some(seek_time));
        } else {
            // > Set animation's start time to the result of evaluating
            // > timeline time - (seek time / playback rate).
            let timeline_time = self.timeline_time().unwrap_or_default();
            self.start_time
                .set(Some(timeline_time - seek_time / self.playback_rate.get()));
        }

        // Step 3. If animation has no associated timeline or the associated timeline is inactive,
        // make animation's start time unresolved.
        if !self.has_active_timeline() {
            self.start_time.set(None);
        }

        // Step 4. Make animation's previous current time unresolved.
        self.previous_current_time.set(None);
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#set-the-current-time>
    fn set_the_current_time(&self, cx: &mut JSContext, seek_time: Option<f64>) -> ErrorResult {
        // Step 1. Run the steps to silently set the current time of animation to seek time.
        self.silently_set_the_current_time(seek_time)?;

        // Step 2. If animation has a pending pause task, synchronously complete the pause
        // operation by performing the following steps:
        if self.pending_task.get() == Some(PendingTask::Pause) {
            // Step 2.1 Set animation's hold time to seek time.
            self.hold_time.set(seek_time);
            // Step 2.2 Apply any pending playback rate to animation.
            self.apply_any_pending_playback_rate();
            // Step 2.3 Make animation's start time unresolved.
            self.start_time.set(None);
            // Step 2.4 Cancel the pending pause task.
            self.pending_task.set(None);
            // Step 2.5 Resolve animation's current ready promise with animation.
            self.resolve_ready_promise(cx);
        }

        // Step 3. Run the procedure to update an animation's finished state for animation with
        // the did seek flag set to true, and the synchronously notify flag set to false.
        self.update_finished_state(cx, true, false);
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#set-the-start-time>
    fn set_the_start_time(&self, cx: &mut JSContext, new_start_time: Option<f64>) {
        // Step 1. Let timeline time be the current time value of the timeline that animation is
        // associated with.
        let timeline_time = self.timeline_time();

        // Step 2. If timeline time is unresolved and new start time is resolved, make animation's
        // hold time unresolved.
        if timeline_time.is_none() && new_start_time.is_some() {
            self.hold_time.set(None);
        }

        // Step 3. Let previous current time be animation's current time.
        let previous_current_time = self.current_time();

        // Step 4. Apply any pending playback rate on animation.
        self.apply_any_pending_playback_rate();

        // Step 5. Set animation's start time to new start time.
        self.start_time.set(new_start_time);

        // Step 6. Update animation's hold time based on the first matching condition from the
        // following,
        if new_start_time.is_some() {
            if self.playback_rate.get() != 0.0 {
                self.hold_time.set(None);
            }
        } else {
            self.hold_time.set(previous_current_time);
        }

        // Step 7. If animation has a pending play task or a pending pause task, cancel that task
        // and resolve animation's current ready promise with animation.
        if self.pending_task.take().is_some() {
            self.resolve_ready_promise(cx);
        }

        // Step 8. Run the procedure to update an animation's finished state for animation with the
        // did seek flag set to true, and the synchronously notify flag set to false.
        self.update_finished_state(cx, true, false);
    }

    /// <https://drafts.csswg.org/web-animations-1/#play-an-animation>
    pub(crate) fn play(&self, cx: &mut JSContext, auto_rewind: bool) -> ErrorResult {
        // Step 1. Let aborted pause be a boolean flag that is true if animation has a pending
        // pause task, and false otherwise.
        let aborted_pause = self.pending_task.get() == Some(PendingTask::Pause);

        // Step 2. Let has pending ready promise be a boolean flag that is initially false.
        let mut has_pending_ready_promise = false;

        // Step 3. Let seek time be a time value that is initially unresolved.
        let mut seek_time = None;

        // Step 4. If the auto-rewind flag is true, perform the steps corresponding to the first
        // matching condition from the following, if any:
        if auto_rewind {
            let rate = self.effective_playback_rate();
            let current_time = self.current_time();
            let end = self.associated_effect_end();
            if rate >= 0.0 && current_time.is_none_or(|time| time < 0.0 || time >= end) {
                seek_time = Some(0.0);
            } else if rate < 0.0 && current_time.is_none_or(|time| time <= 0.0 || time > end) {
                if end.is_infinite() {
                    return Err(Error::InvalidState(Some(
                        "Cannot play an endless animation in reverse".to_owned(),
                    )));
                }
                seek_time = Some(end);
            }
        }

        // Step 5. If the following three conditions are all satisfied, set seek time to zero:
        // seek time is unresolved, animation's start time is unresolved, and animation's current
        // time is unresolved.
        if seek_time.is_none() && self.start_time.get().is_none() && self.current_time().is_none() {
            seek_time = Some(0.0);
        }

        // Step 6. If seek time is resolved, set animation's hold time to seek time.
        if seek_time.is_some() {
            self.hold_time.set(seek_time);
        }

        // Step 7. If animation's hold time is resolved, let its start time be unresolved.
        if self.hold_time.get().is_some() {
            self.start_time.set(None);
        }

        // Step 8. If animation has a pending play task or a pending pause task, cancel that task
        // and set has pending ready promise to true.
        if self.pending_task.take().is_some() {
            has_pending_ready_promise = true;
        }

        // Step 9. If the following four conditions are all satisfied, abort this procedure:
        // animation's hold time is unresolved, seek time is unresolved, aborted pause is false,
        // and animation does not have a pending playback rate.
        if self.hold_time.get().is_none() &&
            seek_time.is_none() &&
            !aborted_pause &&
            self.pending_playback_rate.get().is_none()
        {
            return Ok(());
        }

        // Step 10. If has pending ready promise is false, let animation's current ready promise be
        // a new promise in the relevant Realm of animation.
        if !has_pending_ready_promise {
            let promise = self.new_promise(cx);
            *self.ready_promise.borrow_mut() = promise;
        }

        // Step 11. Schedule a task to run as soon as animation is ready.
        self.pending_task.set(Some(PendingTask::Play));

        // Step 12. Run the procedure to update an animation's finished state for animation with
        // the did seek flag set to false, and the synchronously notify flag set to false.
        self.update_finished_state(cx, false, false);
        self.request_animation_frames();
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#pause-an-animation>
    fn pause(&self, cx: &mut JSContext) -> ErrorResult {
        // Step 1. If animation has a pending pause task, abort these steps.
        if self.pending_task.get() == Some(PendingTask::Pause) {
            return Ok(());
        }

        // Step 2. If the play state of animation is paused, abort these steps.
        if self.play_state() == AnimationPlayState::Paused {
            return Ok(());
        }

        // Step 3. Let seek time be a time value that is initially unresolved.
        // Step 4. Let has finite timeline be true if animation has an associated timeline that is
        // not monotonically increasing. (Document timelines are monotonically increasing.)
        // Step 5. If the animation's current time is unresolved, perform the steps according to
        // the first matching condition from below:
        let mut seek_time = None;
        if self.current_time().is_none() {
            if self.playback_rate.get() >= 0.0 {
                seek_time = Some(0.0);
            } else {
                let end = self.associated_effect_end();
                if end.is_infinite() {
                    return Err(Error::InvalidState(Some(
                        "Cannot pause an endless animation in reverse".to_owned(),
                    )));
                }
                seek_time = Some(end);
            }
        }

        // Step 6. If seek time is resolved, set animation's hold time to seek time.
        if seek_time.is_some() {
            self.hold_time.set(seek_time);
        }

        // Step 7. Let has pending ready promise be a boolean flag that is initially false.
        // Step 8. If animation has a pending play task, cancel that task and let has pending
        // ready promise be true.
        let has_pending_ready_promise = self.pending_task.get() == Some(PendingTask::Play);
        if has_pending_ready_promise {
            self.pending_task.set(None);
        }

        // Step 9. If has pending ready promise is false, set animation's current ready promise to
        // a new promise in the relevant Realm of animation.
        if !has_pending_ready_promise {
            let promise = self.new_promise(cx);
            *self.ready_promise.borrow_mut() = promise;
        }

        // Step 10. Schedule a task to be executed at the first possible moment where both of the
        // following conditions are true: the user agent has performed any processing necessary to
        // suspend the playback of animation's associated effect, if any; the animation is
        // associated with a timeline that is not inactive.
        self.pending_task.set(Some(PendingTask::Pause));

        // Step 11. Run the procedure to update an animation's finished state for animation with
        // the did seek flag set to false, and the synchronously notify flag set to false.
        self.update_finished_state(cx, false, false);
        self.request_animation_frames();
        Ok(())
    }

    /// Run a pending play or pause task, as soon as the animation is ready. That is on the
    /// document's next animation frame.
    fn run_pending_task(&self, cx: &mut JSContext) {
        let Some(task) = self.pending_task.get() else {
            return;
        };
        let Some(ready_time) = self.timeline_time() else {
            return;
        };
        self.pending_task.set(None);
        match task {
            PendingTask::Play => self.run_pending_play_task(cx, ready_time),
            PendingTask::Pause => self.run_pending_pause_task(cx, ready_time),
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#pending-play-task>
    fn run_pending_play_task(&self, cx: &mut JSContext, ready_time: f64) {
        // Step 2. If animation's hold time is resolved,
        if let Some(hold_time) = self.hold_time.get() {
            // Step 2.1 Apply any pending playback rate on animation.
            self.apply_any_pending_playback_rate();
            // Step 2.2 Let new start time be the result of evaluating
            // ready time - hold time / playback rate for animation. If the playback rate is zero,
            // let new start time be simply ready time.
            let rate = self.playback_rate.get();
            let new_start_time = if rate == 0.0 {
                ready_time
            } else {
                ready_time - hold_time / rate
            };
            // Step 2.3 Set the start time of animation to new start time.
            self.start_time.set(Some(new_start_time));
            // Step 2.4 If animation's playback rate is not 0, make animation's hold time
            // unresolved.
            if rate != 0.0 {
                self.hold_time.set(None);
            }
        } else if let (Some(start_time), Some(_)) =
            (self.start_time.get(), self.pending_playback_rate.get())
        {
            // Step 3. If animation's start time is resolved and animation has a pending playback
            // rate,
            // Step 3.1 Let current time to match be the result of evaluating
            // (ready time - start time) × playback rate for animation.
            let current_time_to_match = (ready_time - start_time) * self.playback_rate.get();
            // Step 3.2 Apply any pending playback rate on animation.
            self.apply_any_pending_playback_rate();
            // Step 3.3 If animation's playback rate is zero, let animation's hold time be current
            // time to match.
            let rate = self.playback_rate.get();
            if rate == 0.0 {
                self.hold_time.set(Some(current_time_to_match));
            } else {
                // Step 3.4 Let new start time be the result of evaluating
                // ready time - current time to match / playback rate for animation.
                self.start_time
                    .set(Some(ready_time - current_time_to_match / rate));
            }
        }

        // Step 4. Resolve animation's current ready promise with animation.
        self.resolve_ready_promise(cx);

        // Step 5. Run the procedure to update an animation's finished state for animation with
        // the did seek flag set to false, and the synchronously notify flag set to false.
        self.update_finished_state(cx, false, false);
    }

    /// <https://drafts.csswg.org/web-animations-1/#pending-pause-task>
    fn run_pending_pause_task(&self, cx: &mut JSContext, ready_time: f64) {
        // Step 2. If animation's start time is resolved and its hold time is not resolved, let
        // animation's hold time be the result of evaluating
        // (ready time - start time) × playback rate.
        if let (Some(start_time), None) = (self.start_time.get(), self.hold_time.get()) {
            self.hold_time
                .set(Some((ready_time - start_time) * self.playback_rate.get()));
        }

        // Step 3. Apply any pending playback rate on animation.
        self.apply_any_pending_playback_rate();

        // Step 4. Make animation's start time unresolved.
        self.start_time.set(None);

        // Step 5. Resolve animation's current ready promise with animation.
        self.resolve_ready_promise(cx);

        // Step 6. Run the procedure to update an animation's finished state for animation with
        // the did seek flag set to false, and the synchronously notify flag set to false.
        self.update_finished_state(cx, false, false);
    }

    /// <https://drafts.csswg.org/web-animations-1/#update-an-animations-finished-state>
    fn update_finished_state(
        &self,
        cx: &mut JSContext,
        did_seek: bool,
        synchronously_notify: bool,
    ) {
        // Step 1. Let the unconstrained current time be the result of calculating the current
        // time substituting an unresolved time value for the hold time if did seek is false. If
        // did seek is true, the unconstrained current time is equal to the current time.
        let unconstrained_current_time = if did_seek {
            self.current_time()
        } else {
            self.current_time_with_hold_time(None)
        };

        // Step 2. If all three of the following conditions are true: the unconstrained current
        // time is resolved, animation's start time is resolved, and animation does not have a
        // pending play task or a pending pause task,
        if let (Some(unconstrained), Some(_), None) = (
            unconstrained_current_time,
            self.start_time.get(),
            self.pending_task.get(),
        ) {
            let rate = self.playback_rate.get();
            let end = self.associated_effect_end();
            if rate > 0.0 && unconstrained >= end {
                // > If did seek is true, let the hold time be the value of unconstrained current
                // > time. If did seek is false, let the hold time be the maximum value of previous
                // > current time and associated effect end. If the previous current time is
                // > unresolved, let the hold time be associated effect end.
                self.hold_time.set(Some(if did_seek {
                    unconstrained
                } else {
                    self.previous_current_time
                        .get()
                        .map_or(end, |previous| previous.max(end))
                }));
            } else if rate < 0.0 && unconstrained <= 0.0 {
                self.hold_time.set(Some(if did_seek {
                    unconstrained
                } else {
                    self.previous_current_time
                        .get()
                        .map_or(0.0, |previous| previous.min(0.0))
                }));
            } else if rate != 0.0 && self.has_active_timeline() {
                // > If did seek is true and the hold time is resolved, let animation's start time
                // > be equal to the result of evaluating timeline time - (hold time / playback
                // > rate) where timeline time is the current time value of timeline associated
                // > with animation. Let the hold time be unresolved.
                if did_seek {
                    if let Some(hold_time) = self.hold_time.get() {
                        let timeline_time = self.timeline_time().unwrap_or_default();
                        self.start_time.set(Some(timeline_time - hold_time / rate));
                    }
                }
                self.hold_time.set(None);
            }
        }

        // Step 3. Set the previous current time of animation be the result of calculating its
        // current time.
        self.previous_current_time.set(self.current_time());

        // Step 4. Let current finished state be true if the play state of animation is finished.
        // Otherwise, let it be false.
        let current_finished_state = self.play_state() == AnimationPlayState::Finished;

        // Step 5. If current finished state is true and the current finished promise is not yet
        // resolved, perform the following steps:
        let finished_promise_pending = self.finished_promise.borrow().is_pending();
        if current_finished_state && finished_promise_pending {
            if synchronously_notify {
                // Step 5.2 If synchronously notify is true, cancel any queued microtask to run
                // the finish notification steps for this animation, and run the finish
                // notification steps immediately.
                self.finish_notification_queued.set(false);
                self.finish_notification_steps(cx);
            } else if !self.finish_notification_queued.get() {
                // Otherwise, if synchronously notify is false, queue a microtask to run finish
                // notification steps for animation unless there is already a microtask queued to
                // run those steps for animation.
                self.finish_notification_queued.set(true);
                self.global().enqueue_microtask(
                    cx,
                    Box::new(FinishNotificationMicrotask {
                        animation: Dom::from_ref(self),
                    }),
                );
            }
        }

        // Step 6. If current finished state is false and animation's current finished promise is
        // already resolved, set animation's current finished promise to a new promise in the
        // relevant Realm of animation.
        let finished_promise_fulfilled = self.finished_promise.borrow().is_fulfilled();
        if !current_finished_state && finished_promise_fulfilled {
            let promise = self.new_promise(cx);
            *self.finished_promise.borrow_mut() = promise;
        }

        // Everything that changes the current time or the effect ends up here.
        self.update_effect_stack(cx.no_gc());
    }

    /// <https://drafts.csswg.org/web-animations-1/#finish-notification-steps>
    fn finish_notification_steps(&self, cx: &mut JSContext) {
        self.finish_notification_queued.set(false);

        // Step 1. If animation's play state is not equal to finished, abort these steps.
        if self.play_state() != AnimationPlayState::Finished {
            return;
        }

        // Step 2. Resolve animation's current finished promise object with animation.
        let promise = self.finished_promise.borrow().root(cx);
        if promise.is_pending() {
            promise.resolve_native(cx, &DomRoot::from_ref(self));
        }

        // Step 3. Create an AnimationPlaybackEvent, finishEvent.
        // Step 4. Set finishEvent's type attribute to finish.
        // Step 5. Set finishEvent's currentTime attribute to the current time of animation.
        // Step 6. Set finishEvent's timelineTime attribute to the current time of the timeline
        // with which animation is associated.
        // Step 7. If animation has a document for timing, then append finishEvent to its document
        // for timing's pending animation event queue along with its target, animation.
        //
        // > The scheduled event time is the result of converting animation's associated effect
        // > end to an origin-relative time.
        let timeline_time = self.timeline_time();
        let scheduled_time = self
            .start_time
            .get()
            .zip(timeline_time)
            .map(|(start_time, now)| {
                let effect_end = if self.playback_rate() < 0.0 {
                    0.0
                } else {
                    self.associated_effect_end()
                };
                (start_time + effect_end / self.playback_rate()).min(now)
            });
        self.queue_playback_event(Atom::from("finish"), self.current_time(), scheduled_time);
    }

    fn queue_playback_event(
        &self,
        type_: Atom,
        current_time: Option<f64>,
        scheduled_time: Option<f64>,
    ) {
        let window = self.window();
        window
            .Document()
            .animation_manager()
            .queue_web_animation_event(
                &window,
                self,
                type_,
                current_time,
                self.timeline_time(),
                scheduled_time,
            );
    }

    /// Dispatch an event that was queued for this animation.
    pub(crate) fn dispatch_playback_event(
        &self,
        cx: &mut JSContext,
        type_: Atom,
        current_time: Option<f64>,
        timeline_time: Option<f64>,
    ) {
        let init = AnimationPlaybackEventInit {
            parent: EventInit::empty(),
            currentTime: current_time.and_then(Finite::new),
            timelineTime: timeline_time.and_then(Finite::new),
        };
        let event = AnimationPlaybackEvent::new(cx, &self.window(), type_, &init);
        event.upcast::<Event>().fire(cx, self.upcast());
    }

    /// Update this animation on one of its document's animation frames: run a task that was
    /// waiting for the animation to be ready, and notice whether it has finished. Returns whether
    /// it still needs animation frames.
    pub(crate) fn update_on_animation_frame(&self, cx: &mut JSContext) -> bool {
        self.run_pending_task(cx);
        self.update_finished_state(cx, false, false);
        self.needs_animation_frames()
    }

    /// <https://drafts.csswg.org/web-animations-1/#reset-an-animations-pending-tasks>
    fn reset_pending_tasks(&self, cx: &mut JSContext) {
        // Step 1. If animation does not have a pending play task or a pending pause task, abort
        // this procedure.
        // Step 2. If animation has a pending play task, cancel that task.
        // Step 3. If animation has a pending pause task, cancel that task.
        if self.pending_task.take().is_none() {
            return;
        }

        // Step 4. Apply any pending playback rate on animation.
        self.apply_any_pending_playback_rate();

        // Step 5. Reject animation's current ready promise with a DOMException named
        // "AbortError".
        // Step 6. Set the [[PromiseIsHandled]] internal slot of animation's current ready promise
        // to true.
        let promise = self.ready_promise.borrow().root(cx);
        promise.reject_error(
            cx,
            Error::Abort(Some(
                "The animation's pending task was cancelled".to_owned(),
            )),
        );
        promise.set_promise_is_handled(cx);

        // Step 7. Let animation's current ready promise be the result of creating a new resolved
        // Promise object with value animation in the relevant Realm of animation.
        let promise = Promise::new(cx, &self.global());
        promise.resolve_native(cx, &DomRoot::from_ref(self));
        *self.ready_promise.borrow_mut() = promise.to_traced();
    }

    /// <https://drafts.csswg.org/web-animations-1/#cancel-an-animation>
    fn cancel(&self, cx: &mut JSContext) {
        // Step 1. If animation's play state is not idle, perform the following steps:
        if self.play_state() != AnimationPlayState::Idle {
            // Step 1.1 Run the procedure to reset an animation's pending tasks on animation.
            self.reset_pending_tasks(cx);

            // Step 1.2 Reject the current finished promise with a DOMException named
            // "AbortError".
            // Step 1.3 Set the [[PromiseIsHandled]] internal slot of the current finished promise
            // to true.
            let promise = self.finished_promise.borrow().root(cx);
            if promise.is_pending() {
                promise.reject_error(
                    cx,
                    Error::Abort(Some("The animation was cancelled".to_owned())),
                );
            }
            promise.set_promise_is_handled(cx);

            // Step 1.4 Let current finished promise be a new promise in the relevant Realm of
            // animation.
            let promise = self.new_promise(cx);
            *self.finished_promise.borrow_mut() = promise;

            // Step 1.5 Create an AnimationPlaybackEvent, cancelEvent, whose currentTime is null
            // and whose timelineTime is the current time of the timeline, and append it to the
            // document for timing's pending animation event queue.
            self.queue_playback_event(Atom::from("cancel"), None, self.timeline_time());
        }

        // Step 2. Make animation's hold time unresolved.
        self.hold_time.set(None);

        // Step 3. Make animation's start time unresolved.
        self.start_time.set(None);
        self.previous_current_time.set(None);
        self.update_effect_stack(cx.no_gc());
    }

    /// <https://drafts.csswg.org/web-animations-1/#finish-an-animation>
    fn finish(&self, cx: &mut JSContext) -> ErrorResult {
        // Step 1. If animation's effective playback rate is zero, or if animation's effective
        // playback rate > 0 and associated effect end is infinity, throw an "InvalidStateError"
        // DOMException and abort these steps.
        let rate = self.effective_playback_rate();
        if rate == 0.0 || (rate > 0.0 && self.associated_effect_end().is_infinite()) {
            return Err(Error::InvalidState(Some(
                "Cannot finish an animation that is stopped or endless".to_owned(),
            )));
        }

        // Step 2. Apply any pending playback rate to animation.
        self.apply_any_pending_playback_rate();

        // Step 3. Set limit as follows: if playback rate > 0, let limit be associated effect end.
        // Otherwise, let limit be zero.
        let limit = if self.playback_rate.get() > 0.0 {
            self.associated_effect_end()
        } else {
            0.0
        };

        // Step 4. Silently set the current time to limit.
        self.silently_set_the_current_time(Some(limit))?;

        // Step 5. If animation's start time is unresolved and animation has an associated active
        // timeline, let the start time be the result of evaluating
        // timeline time - (limit / playback rate) where timeline time is the current time value
        // of the associated timeline.
        if self.start_time.get().is_none() {
            if let Some(timeline_time) = self.timeline_time() {
                self.start_time
                    .set(Some(timeline_time - limit / self.playback_rate.get()));
            }
        }

        // Step 6. If there is a pending pause task and start time is resolved,
        if self.pending_task.get() == Some(PendingTask::Pause) && self.start_time.get().is_some() {
            // Step 6.1 Let the hold time be unresolved.
            self.hold_time.set(None);
            // Step 6.2 Cancel the pending pause task.
            self.pending_task.set(None);
            // Step 6.3 Resolve the current ready promise of animation with animation.
            self.resolve_ready_promise(cx);
        }

        // Step 7. If there is a pending play task and start time is resolved, cancel that task and
        // resolve the current ready promise of animation with animation.
        if self.pending_task.get() == Some(PendingTask::Play) && self.start_time.get().is_some() {
            self.pending_task.set(None);
            self.resolve_ready_promise(cx);
        }

        // Step 8. Run the procedure to update an animation's finished state for animation with
        // the did seek flag set to true, and the synchronously notify flag set to true.
        self.update_finished_state(cx, true, true);
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#set-the-playback-rate>
    fn set_the_playback_rate(&self, cx: &mut JSContext, new_playback_rate: f64) {
        // Step 1. Clear any pending playback rate on animation.
        self.pending_playback_rate.set(None);

        // Step 2. Let previous time be the value of the current time of animation before changing
        // the playback rate.
        let previous_time = self.current_time();

        // Step 3. Let previous playback rate be the current effective playback rate of animation.
        // Step 4. Set the playback rate to new playback rate.
        self.playback_rate.set(new_playback_rate);

        // Step 5. If previous time is resolved, set the current time of animation to previous
        // time.
        if previous_time.is_some() {
            let _ = self.set_the_current_time(cx, previous_time);
        }
        self.request_animation_frames();
    }

    /// <https://drafts.csswg.org/web-animations-1/#seamlessly-update-the-playback-rate>
    fn seamlessly_update_the_playback_rate(&self, cx: &mut JSContext, new_playback_rate: f64) {
        // Step 1. Let previous play state be animation's play state.
        let previous_play_state = self.play_state();

        // Step 2. Let animation's pending playback rate be new playback rate.
        self.pending_playback_rate.set(Some(new_playback_rate));

        // Step 3. Perform the steps corresponding to the first matching condition from below:
        // > If animation has a pending play task or a pending pause task, abort these steps.
        if self.pending_task.get().is_some() {
            return;
        }
        // > If previous play state is idle or paused, or animation's current time is unresolved,
        // > apply any pending playback rate on animation.
        if self.current_time().is_none() {
            self.apply_any_pending_playback_rate();
            return;
        }
        match previous_play_state {
            AnimationPlayState::Idle | AnimationPlayState::Paused => {
                self.apply_any_pending_playback_rate();
                // The direction of playback decides which phase a boundary belongs to.
                self.update_effect_stack(cx.no_gc());
            },
            AnimationPlayState::Finished => {
                let unconstrained_current_time = self.current_time_with_hold_time(None);
                let timeline_time = self.timeline_time();
                let start_time = match (timeline_time, unconstrained_current_time) {
                    _ if new_playback_rate == 0.0 => timeline_time,
                    (Some(timeline_time), Some(current_time)) => {
                        Some(timeline_time - current_time / new_playback_rate)
                    },
                    _ => None,
                };
                self.start_time.set(start_time);
                self.apply_any_pending_playback_rate();
                self.update_finished_state(cx, false, false);
            },
            AnimationPlayState::Running => {
                let _ = self.play(cx, false);
            },
        }
        self.request_animation_frames();
    }

    /// <https://drafts.csswg.org/web-animations-1/#reverse-an-animation>
    fn reverse(&self, cx: &mut JSContext) -> ErrorResult {
        // Step 1. If there is no timeline associated with animation, or the associated timeline
        // is inactive throw an "InvalidStateError" DOMException and abort these steps.
        if !self.has_active_timeline() {
            return Err(Error::InvalidState(Some(
                "Cannot reverse an animation without an active timeline".to_owned(),
            )));
        }

        // Step 2. Let original pending playback rate be animation's pending playback rate.
        let original_pending_playback_rate = self.pending_playback_rate.get();

        // Step 3. Let animation's pending playback rate be the additive inverse of its effective
        // playback rate.
        // Adding zero keeps the inverse of a zero rate at zero, rather than negative zero.
        self.pending_playback_rate
            .set(Some(-self.effective_playback_rate() + 0.0));

        // Step 4. Run the steps to play an animation for animation with the auto-rewind flag set
        // to true. If the steps to play an animation throw an exception, set animation's pending
        // playback rate to original pending playback rate and propagate the exception.
        if let Err(error) = self.play(cx, true) {
            self.pending_playback_rate
                .set(original_pending_playback_rate);
            return Err(error);
        }
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-timeline-of-an-animation>
    fn set_the_timeline(&self, cx: &mut JSContext, timeline: Option<&AnimationTimeline>) {
        // Step 1. Let old timeline be the current timeline of animation, if any.
        // Step 2. If new timeline is the same object as old timeline, abort this procedure.
        if self.timeline.get().as_deref() == timeline {
            return;
        }

        // Step 3. Let the timeline of animation be new timeline.
        self.timeline.set(timeline);

        // Step 4. If the start time of animation is resolved, make animation's hold time
        // unresolved.
        if self.start_time.get().is_some() {
            self.hold_time.set(None);
        }

        // Step 5. Run the procedure to update an animation's finished state for animation with the
        // did seek flag set to false, and the synchronously notify flag set to false.
        self.update_finished_state(cx, false, false);
        self.request_animation_frames();
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-associated-effect-of-an-animation>
    fn set_the_associated_effect(&self, cx: &mut JSContext, effect: Option<&AnimationEffect>) {
        // Step 1. Let old effect be the current associated effect of animation, if any.
        let old_effect = self.associated_effect.get();

        // Step 2. If new effect is the same object as old effect, abort this procedure.
        if old_effect.as_deref() == effect {
            return;
        }

        // Step 3. If animation has a pending pause task, reschedule that task to run as soon as
        // animation is ready.
        // Step 4. If animation has a pending play task, reschedule that task to run as soon as
        // animation is ready to play new effect.
        // (Pending tasks run on the next animation frame either way.)

        // Step 5. If new effect is not null and if new effect is the associated effect of another
        // animation, previous animation, run the procedure to set the associated effect of an
        // animation (this procedure) on previous animation passing null as new effect.
        if let Some(previous) = effect.and_then(|effect| effect.associated_animation()) {
            if &*previous != self {
                previous.set_the_associated_effect(cx, None);
            }
        }

        // Step 6. Let the associated effect of animation be new effect.
        self.leave_effect_stack(cx.no_gc());
        if let Some(old_effect) = old_effect {
            old_effect.set_associated_animation(None);
        }
        self.associated_effect.set(effect);
        if let Some(effect) = effect {
            effect.set_associated_animation(Some(self));
        }

        // Step 7. Run the procedure to update an animation's finished state for animation with the
        // did seek flag set to false, and the synchronously notify flag set to false.
        self.update_finished_state(cx, false, false);
        self.request_animation_frames();
    }
}

impl AnimationMethods<crate::DomTypeHolder> for Animation {
    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        effect: Option<&AnimationEffect>,
        timeline: Option<Option<&AnimationTimeline>>,
    ) -> DomRoot<Self> {
        // Step 1. Let animation be a new Animation object.
        let animation = Animation::new_with_proto(cx, window.upcast(), proto);

        // Step 2. Run the procedure to set the timeline of an animation on animation passing timeline
        // as the new timeline; or, if the timeline argument is missing, passing the default document
        // timeline of the Document associated with the Window that is the current global object.
        match timeline {
            Some(timeline) => animation.set_the_timeline(cx, timeline),
            None => {
                let timeline = window.document_unrooted(cx.no_gc()).Timeline();
                animation.set_the_timeline(cx, Some(timeline.upcast()));
            },
        }

        // Step 3. Run the procedure to set the associated effect of an animation on animation passing
        // source as the new effect.
        animation.set_the_associated_effect(cx, effect);

        animation
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    fn Id(&self) -> DOMString {
        self.id.borrow().clone()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    fn SetId(&self, id: DOMString) {
        *self.id.borrow_mut() = id;
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-effect>
    fn GetEffect(&self) -> Option<DomRoot<AnimationEffect>> {
        self.associated_effect.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-effect>
    fn SetEffect(&self, cx: &mut JSContext, effect: Option<&AnimationEffect>) {
        // > Setting this attribute updates the object’s associated effect using
        // > the procedure to set the associated effect of an animation.
        self.set_the_associated_effect(cx, effect);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-timeline>
    fn GetTimeline(&self) -> Option<DomRoot<AnimationTimeline>> {
        self.timeline.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-timeline>
    fn SetTimeline(&self, cx: &mut JSContext, timeline: Option<&AnimationTimeline>) {
        // > Setting this attribute updates the object’s timeline using the procedure
        // > to set the timeline of an animation.
        self.set_the_timeline(cx, timeline);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-starttime>
    fn GetStartTime(&self) -> Option<Finite<f64>> {
        self.start_time.get().and_then(Finite::new)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-starttime>
    fn SetStartTime(&self, cx: &mut JSContext, start_time: Option<Finite<f64>>) {
        self.set_the_start_time(cx, start_time.map(|time| *time));
        self.request_animation_frames();
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-currenttime>
    fn GetCurrentTime(&self) -> Option<Finite<f64>> {
        // Adding zero reports a time of negative zero, which a negative playback rate can
        // produce, as zero.
        self.current_time()
            .map(|time| time + 0.0)
            .and_then(Finite::new)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-currenttime>
    fn SetCurrentTime(&self, cx: &mut JSContext, current_time: Option<Finite<f64>>) -> ErrorResult {
        self.set_the_current_time(cx, current_time.map(|time| *time))?;
        self.request_animation_frames();
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playbackrate>
    fn PlaybackRate(&self) -> Finite<f64> {
        Finite::wrap(self.playback_rate.get())
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playbackrate>
    fn SetPlaybackRate(&self, cx: &mut JSContext, playback_rate: Finite<f64>) {
        self.set_the_playback_rate(cx, *playback_rate);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playstate>
    fn PlayState(&self) -> AnimationPlayState {
        self.play_state()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-replacestate>
    fn ReplaceState(&self) -> AnimationReplaceState {
        self.replace_state.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-pending>
    fn Pending(&self) -> bool {
        self.pending_task.get().is_some()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-ready>
    fn Ready(&self, cx: &JSContext) -> RootedPromise {
        self.ready_promise.borrow().root(cx)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-finished>
    fn Finished(&self, cx: &JSContext) -> RootedPromise {
        self.finished_promise.borrow().root(cx)
    }

    // <https://drafts.csswg.org/web-animations-1/#dom-animation-onfinish>
    event_handler!(finish, GetOnfinish, SetOnfinish);

    // <https://drafts.csswg.org/web-animations-1/#dom-animation-oncancel>
    event_handler!(cancel, GetOncancel, SetOncancel);

    // <https://drafts.csswg.org/web-animations-1/#dom-animation-onremove>
    event_handler!(remove, GetOnremove, SetOnremove);

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-cancel>
    fn Cancel(&self, cx: &mut JSContext) {
        self.cancel(cx);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-finish>
    fn Finish(&self, cx: &mut JSContext) -> ErrorResult {
        self.finish(cx)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-play>
    fn Play(&self, cx: &mut JSContext) -> ErrorResult {
        self.play(cx, true)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-pause>
    fn Pause(&self, cx: &mut JSContext) -> ErrorResult {
        self.pause(cx)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-updateplaybackrate>
    fn UpdatePlaybackRate(&self, cx: &mut JSContext, playback_rate: Finite<f64>) {
        self.seamlessly_update_the_playback_rate(cx, *playback_rate);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-reverse>
    fn Reverse(&self, cx: &mut JSContext) -> ErrorResult {
        self.reverse(cx)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-persist>
    fn Persist(&self, cx: &mut JSContext) {
        self.replace_state.set(AnimationReplaceState::Persisted);
        self.update_effect_stack(cx.no_gc());
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-commitstyles>
    fn CommitStyles(&self, cx: &mut JSContext) -> ErrorResult {
        // Step 1. Let targets be the set of all effect targets for animation effects associated
        // with animation.
        let Some(effect) = self.keyframe_effect() else {
            return Ok(());
        };
        let Some(target) = effect.target() else {
            return Ok(());
        };

        // Step 2.1 If target is not an element capable of having a style attribute (for example,
        // it is a pseudo-element or is an element in a document format for which style attributes
        // are not defined) throw a "NoModificationAllowedError" DOMException and abort these
        // steps.
        let style: Option<DomRoot<CSSStyleDeclaration>> = if effect.targets_pseudo_element() {
            None
        } else if let Some(element) = target.downcast::<HTMLElement>() {
            Some(DomRoot::upcast(element.Style(cx)))
        } else {
            target
                .downcast::<SVGElement>()
                .map(|element| DomRoot::upcast(element.Style(cx)))
        };
        let Some(style) = style else {
            return Err(Error::NoModificationAllowed(Some(
                "The effect's target has no style attribute".to_owned(),
            )));
        };

        // Step 2.2 If, after applying any pending style changes, target is not being rendered,
        // throw an "InvalidStateError" DOMException and abort these steps.
        let window = target.owner_window();
        window.layout_reflow(cx, QueryMsg::StyleQuery);
        if !target.upcast::<Node>().is_connected() || target.is_display_none() {
            return Err(Error::InvalidState(Some(
                "The effect's target is not being rendered".to_owned(),
            )));
        }

        // Step 2.4 For each property targeted by effects,
        // Step 2.4.1 Let partialEffectStack be a copy of the effect stack for property on target.
        // Step 2.4.2 If animation's replace state is removed, add all animation effects associated
        // with animation whose effect target is target and that include property as a target
        // property to partialEffectStack.
        // Step 2.4.3 Remove from partialEffectStack any animation effects whose associated
        // animation has a higher composite order than animation.
        let mut partial_effect_stack = target.script_animations();
        partial_effect_stack.retain(|animation| animation.sequence_number < self.sequence_number);
        partial_effect_stack.push(DomRoot::from_ref(self));

        // Step 2.4.4 Let effect value be the result of calculating the result of
        // partialEffectStack for property using target's computed style.
        let address = target.upcast::<Node>().to_trusted_node_address();
        let Some(base_style) = window
            .animation_base_styles_query(&[(address, None)])
            .pop()
            .flatten()
        else {
            return Ok(());
        };
        // The active interval includes its last instant here, so that the final value of an
        // animation that finished without a fill mode can be committed.
        let values = compute_effect_stack(
            cx.no_gc(),
            &target,
            &base_style,
            &partial_effect_stack,
            Some(self),
        );

        // Step 2.4.5 Set a CSS declaration of property for effect value in inline style.
        // Step 2.5 Update style attribute for inline style.
        for property in effect.animated_properties(base_style.style.writing_mode) {
            let Some(value) = values.get(&property) else {
                continue;
            };
            let mut css = String::new();
            if value.uncompute().to_css(&mut css).is_err() {
                continue;
            }
            style.SetProperty(
                cx,
                DOMString::from(property.as_borrowed().name()),
                DOMString::from(css),
                DOMString::new(),
            )?;
        }
        Ok(())
    }
}

/// A microtask that runs <https://drafts.csswg.org/web-animations-1/#finish-notification-steps>.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct FinishNotificationMicrotask {
    animation: Dom<Animation>,
}

impl MicrotaskRunnable for FinishNotificationMicrotask {
    fn handler(&self, cx: &mut JSContext) {
        if !self.animation.finish_notification_queued.get() {
            return;
        }
        let mut realm = enter_auto_realm(cx, &*self.animation);
        self.animation.finish_notification_steps(&mut realm);
    }
}
