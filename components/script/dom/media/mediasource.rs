/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::ops::Range;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::cformat;
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_media::ServoMedia;
use servo_media::player::Player;
use servo_media::player::media_source::{
    EndOfStream, MediaSource as Backend, MediaSourceError, ReadyState,
};
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::{
    EndOfStreamError, MediaSourceMethods, MediaSourceReadyState,
};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::sourcebuffer::SourceBuffer;
use crate::dom::sourcebufferlist::SourceBufferList;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct MediaSource {
    eventtarget: EventTarget,
    buffers: Dom<SourceBufferList>,
    active_buffers: Dom<SourceBufferList>,
    #[no_trace]
    #[ignore_malloc_size_of = "Allocated by the media backend"]
    backend: Box<dyn Backend>,
    #[no_trace]
    live_range: RefCell<Option<Range<f64>>>,
}

impl MediaSource {
    pub(crate) fn attach(&self, player: &dyn Player) -> Result<(), ()> {
        player.attach_media_source(&*self.backend).map_err(|_| ())?;
        self.queue_event(Atom::from("sourceopen"));
        Ok(())
    }

    pub(crate) fn detach(&self) {
        if self.backend.ready_state() == ReadyState::Closed {
            return;
        }
        self.backend.detach();
        for buffer in self.buffers.items() {
            self.active_buffers.remove(&buffer);
            self.buffers.remove(&buffer);
        }
        self.live_range.borrow_mut().take();
        self.queue_event(Atom::from("sourceclose"));
    }

    pub(crate) fn ready_state(&self) -> ReadyState {
        self.backend.ready_state()
    }

    pub(crate) fn update_after_buffer_operation(&self, old_state: ReadyState) {
        if old_state == ReadyState::Ended && self.ready_state() == ReadyState::Open {
            self.queue_event(Atom::from("sourceopen"));
        }
    }

    pub(crate) fn has_buffer(&self, buffer: &SourceBuffer) -> bool {
        self.buffers.contains(buffer)
    }

    pub(crate) fn refresh_active_buffers(&self) {
        for buffer in self.buffers.items() {
            let active = self.backend.buffer_is_active(buffer.backend());
            let listed = self.active_buffers.contains(&buffer);
            if active && !listed {
                self.active_buffers.push(&buffer);
            } else if listed && !active {
                self.active_buffers.remove(&buffer);
            }
        }
    }

    pub(crate) fn buffered(&self) -> Vec<Range<f64>> {
        self.refresh_active_buffers();
        let buffers = self.active_buffers.items();
        let mut ranges = buffers
            .iter()
            .map(|buffer| buffer.backend().buffered().unwrap_or_default());
        let Some(mut intersection) = ranges.next() else {
            return Vec::new();
        };
        for ranges in ranges {
            intersection = intersection
                .iter()
                .flat_map(|left| {
                    ranges.iter().filter_map(move |right| {
                        let start = left.start.max(right.start);
                        let end = left.end.min(right.end);
                        (start < end).then_some(start..end)
                    })
                })
                .collect();
        }
        intersection
    }

    pub(crate) fn seekable(&self) -> Vec<Range<f64>> {
        let duration = self.Duration();
        if duration.is_finite() {
            return vec![0.0..duration];
        }
        let ranges = self.buffered();
        let mut live = self.live_range.borrow().clone();
        if let (Some(first), Some(last)) = (ranges.first(), ranges.last()) {
            if let Some(live) = &mut live {
                live.start = live.start.min(first.start);
                live.end = live.end.max(last.end);
            } else {
                live = Some(0.0..last.end);
            }
        }
        live.into_iter().collect()
    }

    fn queue_event(&self, name: Atom) {
        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(media_source_event: move |cx| {
                this.root().upcast::<EventTarget>().fire_event(cx, name);
            }));
    }

    fn require_open(&self) -> ErrorResult {
        if self.ready_state() != ReadyState::Open {
            return Err(Error::InvalidState(None));
        }
        Ok(())
    }

    fn require_idle_buffers(&self) -> ErrorResult {
        if self
            .buffers
            .items()
            .iter()
            .any(|buffer| buffer.is_updating())
        {
            return Err(Error::InvalidState(None));
        }
        Ok(())
    }
}

impl MediaSourceMethods<crate::DomTypeHolder> for MediaSource {
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> Fallible<DomRoot<Self>> {
        let backend = ServoMedia::get()
            .create_media_source()
            .ok_or(Error::NotSupported(None))?;
        let buffers = SourceBufferList::new(cx, window);
        let active_buffers = SourceBufferList::new(cx, window);
        Ok(reflect_dom_object_with_proto(
            cx,
            Box::new(Self {
                eventtarget: EventTarget::new_inherited(),
                buffers: Dom::from_ref(&*buffers),
                active_buffers: Dom::from_ref(&*active_buffers),
                backend,
                live_range: RefCell::new(None),
            }),
            window,
            proto,
        ))
    }

    fn SourceBuffers(&self) -> DomRoot<SourceBufferList> {
        DomRoot::from_ref(&*self.buffers)
    }

    fn ActiveSourceBuffers(&self) -> DomRoot<SourceBufferList> {
        self.refresh_active_buffers();
        DomRoot::from_ref(&*self.active_buffers)
    }

    fn ReadyState(&self) -> MediaSourceReadyState {
        match self.ready_state() {
            ReadyState::Closed => MediaSourceReadyState::Closed,
            ReadyState::Open => MediaSourceReadyState::Open,
            ReadyState::Ended => MediaSourceReadyState::Ended,
        }
    }

    fn Duration(&self) -> f64 {
        if self.ready_state() == ReadyState::Closed {
            return f64::NAN;
        }
        self.backend.duration()
    }

    fn SetDuration(&self, duration: f64) -> ErrorResult {
        if duration.is_nan() || duration < 0. {
            return Err(Error::Type(cformat!("Invalid media duration")));
        }
        self.require_open()?;
        self.require_idle_buffers()?;
        self.backend.set_duration(duration).map_err(dom_error)
    }

    fn AddSourceBuffer(
        &self,
        cx: &mut JSContext,
        media_type: DOMString,
    ) -> Fallible<DomRoot<SourceBuffer>> {
        if media_type.is_empty() {
            return Err(Error::Type(cformat!(
                "A source buffer needs a content type"
            )));
        }
        if !ServoMedia::get().supports_media_source_type(&media_type.str()) {
            return Err(Error::NotSupported(None));
        }
        self.require_open()?;
        let backend = self
            .backend
            .add_buffer(&media_type.str())
            .map_err(dom_error)?;
        let buffer = SourceBuffer::new(cx, self, backend);
        self.buffers.push(&buffer);
        Ok(buffer)
    }

    fn RemoveSourceBuffer(&self, buffer: &SourceBuffer) -> ErrorResult {
        if !self.has_buffer(buffer) {
            return Err(Error::NotFound(None));
        }
        self.backend
            .remove_buffer(buffer.backend())
            .map_err(dom_error)?;
        self.active_buffers.remove(buffer);
        self.buffers.remove(buffer);
        Ok(())
    }

    fn EndOfStream(&self, reason: Option<EndOfStreamError>) -> ErrorResult {
        self.require_open()?;
        self.require_idle_buffers()?;
        let reason = match reason {
            None => EndOfStream::Normal,
            Some(EndOfStreamError::Network) => EndOfStream::Network,
            Some(EndOfStreamError::Decode) => EndOfStream::Decode,
        };
        self.backend.end_of_stream(reason).map_err(dom_error)?;
        self.queue_event(Atom::from("sourceended"));
        Ok(())
    }

    fn SetLiveSeekableRange(&self, start: Finite<f64>, end: Finite<f64>) -> ErrorResult {
        self.require_open()?;
        if *start < 0. || *end < *start {
            return Err(Error::Type(cformat!("Invalid live seekable range")));
        }
        let range = *start..*end;
        self.backend
            .set_live_seekable_range(range.clone())
            .map_err(dom_error)?;
        *self.live_range.borrow_mut() = Some(range);
        Ok(())
    }

    fn ClearLiveSeekableRange(&self) -> ErrorResult {
        self.require_open()?;
        self.backend
            .clear_live_seekable_range()
            .map_err(dom_error)?;
        self.live_range.borrow_mut().take();
        Ok(())
    }

    fn IsTypeSupported(_window: &Window, media_type: DOMString) -> bool {
        ServoMedia::get().supports_media_source_type(&media_type.str())
    }

    event_handler!(sourceopen, GetOnsourceopen, SetOnsourceopen);
    event_handler!(sourceended, GetOnsourceended, SetOnsourceended);
    event_handler!(sourceclose, GetOnsourceclose, SetOnsourceclose);
}

pub(super) fn dom_error(error: MediaSourceError) -> Error {
    match error {
        MediaSourceError::InvalidState => Error::InvalidState(None),
        MediaSourceError::InvalidType => Error::Type(cformat!("Invalid media source argument")),
        MediaSourceError::NotSupported => Error::NotSupported(None),
        MediaSourceError::NotFound => Error::NotFound(None),
        MediaSourceError::QuotaExceeded => Error::QuotaExceeded {
            quota: None,
            requested: None,
        },
    }
}
