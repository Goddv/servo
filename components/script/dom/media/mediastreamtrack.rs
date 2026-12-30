/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;

use dom_struct::dom_struct;
use embedder_traits::{EmbedderMsg, ScriptToEmbedderChan};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_weak_referenceable_dom_object;
use servo_base::id::WebViewId;
use servo_media::streams::MediaStreamType;
use servo_media::streams::capture::CaptureSettings;
use servo_media::streams::registry::{MediaStreamId, get_stream, unregister_stream};

use crate::dom::bindings::codegen::Bindings::MediaStreamTrackBinding::{
    MediaStreamTrackMethods, MediaStreamTrackState, MediaTrackSettings,
};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;

/// Only input tracks own a registered hardware capture. Receivers and
/// Web Audio streams have their own owners and must not be unregistered here.
#[derive(MallocSizeOf)]
struct CaptureLease {
    id: MediaStreamId,
    webview: Option<WebViewId>,
    embedder: ScriptToEmbedderChan,
    camera: bool,
}

impl CaptureLease {
    fn notify(&self, active: bool) {
        if let Some(webview) = self.webview {
            let _ = self
                .embedder
                .send(EmbedderMsg::CaptureChanged(webview, self.camera, active));
        }
    }
}

impl Drop for CaptureLease {
    fn drop(&mut self) {
        unregister_stream(&self.id);
        self.notify(false);
    }
}

#[dom_struct]
pub(crate) struct MediaStreamTrack {
    eventtarget: EventTarget,
    #[no_trace]
    id: MediaStreamId,
    #[no_trace]
    track_id: MediaStreamId,
    #[no_trace]
    ty: MediaStreamType,
    #[no_trace]
    capture: DomRefCell<Option<CaptureLease>>,
    registered: bool,
    enabled: Cell<bool>,
    ended: Cell<bool>,
}

impl MediaStreamTrack {
    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        global: &GlobalScope,
        id: MediaStreamId,
        ty: MediaStreamType,
    ) -> DomRoot<MediaStreamTrack> {
        reflect_weak_referenceable_dom_object(
            cx,
            Rc::new(MediaStreamTrack {
                eventtarget: EventTarget::new_inherited(),
                id,
                track_id: MediaStreamId::new(),
                ty,
                capture: DomRefCell::new(None),
                registered: get_stream(&id).is_some(),
                enabled: Cell::new(true),
                ended: Cell::new(false),
            }),
            global,
        )
    }

    pub(crate) fn new_capture(
        cx: &mut js::context::JSContext,
        global: &GlobalScope,
        id: MediaStreamId,
        ty: MediaStreamType,
    ) -> DomRoot<MediaStreamTrack> {
        let track = Self::new(cx, global, id, ty);
        let lease = CaptureLease {
            id,
            webview: global.webview_id(),
            embedder: global.script_to_embedder_chan().clone(),
            camera: ty == MediaStreamType::Video,
        };
        lease.notify(true);
        *track.capture.borrow_mut() = Some(lease);
        global.as_window().track_capture(&track);
        // Keep only a weak reference to the track via its owning window.
        // Holding a Trusted track in this callback would keep capture alive
        // indefinitely after the page drops its last JS reference.
        if let Some(stream) = get_stream(&id) {
            let window = Trusted::new(global.as_window());
            let tasks = global
                .task_manager()
                .media_element_task_source()
                .to_sendable();
            stream.lock().unwrap().on_capture_ended(Box::new(move || {
                tasks.queue(task!(capture_disconnected: move |_cx| {
                    window.root().capture_ended(id);
                }));
            }));
        }
        track
    }

    pub(crate) fn id(&self) -> MediaStreamId {
        self.id
    }

    pub(crate) fn ty(&self) -> MediaStreamType {
        self.ty
    }

    pub(crate) fn is_ended(&self) -> bool {
        // Peer teardown unregisters remote streams. A canvas track, on
        // the other hand, may never have had a registered backend stream.
        self.ended.get()
            || get_stream(&self.id).map_or(self.registered, |s| s.lock().unwrap().ended())
    }

    pub(crate) fn end_by_browser(&self) {
        if self.ended.get() {
            return;
        }
        self.stop();
        let track = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(capture_ended: move |cx| {
                track.root().upcast::<EventTarget>().fire_event(cx, atom!("ended"));
            }));
    }

    pub(crate) fn stop(&self) {
        self.ended.set(true);
        drop(self.capture.borrow_mut().take());
    }
}

impl MediaStreamTrackMethods<crate::DomTypeHolder> for MediaStreamTrack {
    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-kind>
    fn Kind(&self) -> DOMString {
        match self.ty {
            MediaStreamType::Video => DOMString::from_static("video"),
            MediaStreamType::Audio => DOMString::from_static("audio"),
        }
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-id>
    fn Id(&self) -> DOMString {
        self.track_id.id().to_string().into()
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-label>
    fn Label(&self) -> DOMString {
        match self.ty {
            MediaStreamType::Video => DOMString::from_static("Video"),
            MediaStreamType::Audio => DOMString::from_static("Audio"),
        }
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-enabled>
    fn Enabled(&self) -> bool {
        self.enabled.get()
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-enabled>
    fn SetEnabled(&self, enabled: bool) {
        if self.enabled.replace(enabled) != enabled
            && !self.ended.get()
            && let Some(stream) = get_stream(&self.id)
        {
            stream.lock().unwrap().set_enabled(enabled);
        }
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-muted>
    fn Muted(&self) -> bool {
        false
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-readystate>
    fn ReadyState(&self) -> MediaStreamTrackState {
        if self.is_ended() {
            MediaStreamTrackState::Ended
        } else {
            MediaStreamTrackState::Live
        }
    }

    // <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-onended>
    event_handler!(ended, GetOnended, SetOnended);

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-getsettings>
    fn GetSettings(&self) -> MediaTrackSettings {
        let mut settings = MediaTrackSettings::empty();
        let Some(capture) =
            get_stream(&self.id).and_then(|stream| stream.lock().unwrap().capture_settings())
        else {
            return settings;
        };
        settings.deviceId = Some(DOMString::from_static("default"));
        match capture {
            CaptureSettings::Audio {
                rate,
                echo_cancellation,
            } => {
                settings.echoCancellation = Some(echo_cancellation);
                settings.sampleRate = Some(rate);
                settings.sampleSize = Some(16);
                settings.channelCount = Some(1);
            },
            CaptureSettings::Video { width, height, fps } => {
                settings.width = Some(width);
                settings.height = Some(height);
                settings.frameRate = Some(Finite::wrap(fps));
                settings.aspectRatio = Some(Finite::wrap(f64::from(width) / f64::from(height)));
            },
        }
        settings
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-stop>
    fn Stop(&self) {
        self.stop();
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediastreamtrack-clone>
    fn Clone(&self, cx: &mut js::context::JSContext) -> DomRoot<MediaStreamTrack> {
        let ended = self.is_ended();
        let global = self.global();
        let clone = if !ended
            && let Some(id) = get_stream(&self.id).and_then(|s| s.lock().unwrap().clone_capture())
        {
            Self::new_capture(cx, &global, id, self.ty)
        } else {
            Self::new(cx, &global, self.id, self.ty)
        };
        clone.ended.set(ended);
        clone.SetEnabled(self.Enabled());
        clone
    }
}
