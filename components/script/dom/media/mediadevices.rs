/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use dom_struct::dom_struct;
use embedder_traits::{AllowOrDeny, EmbedderMsg};
use js::context::JSContext;
use js::realm::CurrentRealm;
use js::rust::HandleObject;
use script_bindings::codegen::GenericBindings::PermissionStatusBinding::PermissionName;
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::interfaces::MediaDevicesHelpers;
use script_bindings::reflector::reflect_dom_object;
use servo_base::generic_channel::GenericCallback;
use servo_config::pref;
use servo_media::ServoMedia;
use servo_media::streams::MediaStreamType;
use servo_media::streams::capture::{Constrain, ConstrainRange, MediaTrackConstraintSet};
use servo_media::streams::device_monitor::MediaDeviceKind;
use servo_media::streams::registry::{MediaStreamId, unregister_stream};

use crate::conversions::Convert;
use crate::dom::bindings::codegen::Bindings::MediaDevicesBinding::{
    MediaDevicesMethods, MediaStreamConstraints, MediaTrackSupportedConstraints,
};
use crate::dom::bindings::codegen::UnionTypes::{
    BooleanOrConstrainBooleanParameters as ConstrainBoolean, BooleanOrMediaTrackConstraints,
    ClampedUnsignedLongOrConstrainULongRange as ConstrainULong,
    DoubleOrConstrainDoubleRange as ConstrainDouble,
};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::refcounted::{Trusted, TrustedPromise};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::document::LocalAncestorNavigablesIterator;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::media::mediadeviceinfo::MediaDeviceInfo;
use crate::dom::media::mediastream::MediaStream;
use crate::dom::media::mediastreamtrack::MediaStreamTrack;
use crate::dom::promise::{Promise, RootedPromise};

#[dom_struct]
pub(crate) struct MediaDevices {
    eventtarget: EventTarget,
}

impl MediaDevicesHelpers for MediaDevices {
    fn is_enabled(_: &mut JSContext, _: HandleObject) -> bool {
        pref!(dom_webrtc_enabled) && pref!(dom_media_devices_enabled)
    }
}

impl MediaDevices {
    pub(crate) fn new_inherited() -> MediaDevices {
        MediaDevices {
            eventtarget: EventTarget::new_inherited(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<MediaDevices> {
        reflect_dom_object(cx, Box::new(MediaDevices::new_inherited()), global)
    }
}

/// Keep device discovery and initialization off the script thread. A queued
/// task can be discarded during navigation, including after opening just one
/// of two devices, so the task owns the streams until it hands them to JS.
#[derive(Default)]
struct PendingCapture(Vec<(MediaStreamId, MediaStreamType)>);

impl Drop for PendingCapture {
    fn drop(&mut self) {
        for (id, _) in self.0.drain(..) {
            unregister_stream(&id);
        }
    }
}

struct CaptureRequest {
    audio: Option<MediaTrackConstraintSet>,
    video: Option<MediaTrackConstraintSet>,
    permissions: Vec<PermissionName>,
    cancelled: Arc<AtomicBool>,
}

impl CaptureRequest {
    fn open(self) -> Option<PendingCapture> {
        let media = ServoMedia::get();
        let mut streams = PendingCapture::default();
        if let Some(mut audio) = self.audio {
            audio.cancelled = Some(self.cancelled.clone());
            streams.0.push((
                media.create_audioinput_stream(audio)?,
                MediaStreamType::Audio,
            ));
        }
        if let Some(mut video) = self.video {
            video.cancelled = Some(self.cancelled.clone());
            streams.0.push((
                media.create_videoinput_stream(video)?,
                MediaStreamType::Video,
            ));
        }
        Some(streams)
    }

    fn advance(mut self, cx: &mut JSContext, devices: &MediaDevices, promise: &RootedPromise) {
        let global = devices.global();
        if self.cancelled.load(Ordering::Acquire) {
            promise.reject_error(cx, Error::Abort(None));
            return;
        }
        if let Err(error) = devices.check_document() {
            promise.reject_error(cx, error);
            return;
        }

        let this = Trusted::new(devices);
        let pending = TrustedPromise::new(promise);
        let tasks = global
            .task_manager()
            .media_element_task_source()
            .to_sendable();

        // Ask separately, in order, and do not open either device until both
        // grants arrive. The embedder owns saved decisions, including revocation
        // and private browsing. Do not retain a stale grant in the JS global.
        if let Some(name) = self.permissions.pop() {
            let Some(webview) = global.webview_id() else {
                promise.reject_error(cx, Error::NotAllowed(None));
                return;
            };
            if !global.as_window().Document().allowed_to_use_feature(name) {
                promise.reject_error(cx, Error::NotAllowed(None));
                return;
            }
            let mut request = Some((self, pending, this));
            let Ok(callback) = GenericCallback::new(move |response: Result<AllowOrDeny, _>| {
                let Some((request, pending, this)) = request.take() else {
                    return;
                };
                let allowed = matches!(response, Ok(AllowOrDeny::Allow));
                tasks.queue(task!(capture_permission: move |cx| {
                    let promise = pending.root(cx);
                    if allowed {
                        request.advance(cx, &this.root(), &promise);
                    } else {
                        promise.reject_error(cx, Error::NotAllowed(None));
                    }
                }));
            }) else {
                promise.reject_error(cx, Error::Abort(None));
                return;
            };
            global.send_to_embedder(EmbedderMsg::RequestPermission(
                webview,
                name.convert(),
                global
                    .origin()
                    .immutable()
                    .ascii_serialization()
                    .into_owned(),
                callback,
            ));
            return;
        }

        if let Some(audio) = self.audio.as_mut() {
            let pipeline = global.pipeline_id();
            audio.client_context = Some((pipeline.namespace_id.0, pipeline.index.0));
        }

        if thread::Builder::new()
            .name("MediaCapture".into())
            .spawn(move || {
                let cancelled = self.cancelled.clone();
                let streams = self.open();
                tasks.queue(task!(capture_ready: move |cx| {
                    let promise = pending.root(cx);
                    let devices = this.root();
                    if cancelled.load(Ordering::Acquire) {
                        promise.reject_error(cx, Error::Abort(None));
                        return;
                    }
                    if let Err(error) = devices.check_document() {
                        promise.reject_error(cx, error);
                        return;
                    }
                    let Some(mut streams) = streams else {
                        promise.reject_error(cx, Error::NotFound(None));
                        return;
                    };
                    let global = devices.global();
                    let stream = MediaStream::new(cx, &global);
                    for (id, ty) in streams.0.drain(..) {
                        let track = MediaStreamTrack::new_capture(cx, &global, id, ty);
                        stream.add_track(&track);
                    }
                    promise.resolve_native(cx, &stream);
                }));
            })
            .is_err()
        {
            promise.reject_error(cx, Error::Abort(None));
        }
    }
}

impl MediaDevices {
    fn check_document(&self) -> Fallible<()> {
        let global = self.global();
        let window = global.as_window();
        let document = window.Document();
        if !document.is_fully_active() {
            return Err(Error::InvalidState(None));
        }
        if !global.is_secure_context() || !global.origin().is_tuple() {
            return Err(Error::NotAllowed(None));
        }
        // Until Permissions Policy delegation is implemented, enforce its
        // default "self" across the whole chain, including non-local frames.
        let mut reached_top = window.is_top_level();
        for ancestor in LocalAncestorNavigablesIterator::new(document) {
            if !global.origin().same_origin(&ancestor.origin()) {
                return Err(Error::NotAllowed(None));
            }
            reached_top = ancestor.window().is_top_level();
        }
        if !reached_top {
            return Err(Error::NotAllowed(None));
        }
        Ok(())
    }
}

impl MediaDevicesMethods<crate::DomTypeHolder> for MediaDevices {
    /// <https://w3c.github.io/mediacapture-main/#dom-mediadevices-getusermedia>
    fn GetUserMedia(
        &self,
        cx: &mut CurrentRealm,
        constraints: &MediaStreamConstraints,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        let audio = convert_constraints(&constraints.audio);
        let video = convert_constraints(&constraints.video);
        let mut permissions = Vec::new();
        if video.is_some() {
            permissions.push(PermissionName::Camera);
        }
        if audio.is_some() {
            permissions.push(PermissionName::Microphone);
        }
        if permissions.is_empty() {
            promise.reject_error(cx, Error::Type(c"Request audio or video".to_owned()));
        } else {
            CaptureRequest {
                audio,
                video,
                permissions,
                cancelled: self.global().as_window().capture_cancellation(),
            }
            .advance(cx, self, &promise);
        }
        promise
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediadevices-getsupportedconstraints>
    fn GetSupportedConstraints(&self) -> MediaTrackSupportedConstraints {
        MediaTrackSupportedConstraints::default()
    }

    /// <https://w3c.github.io/mediacapture-main/#dom-mediadevices-enumeratedevices>
    fn EnumerateDevices(&self, cx: &mut JSContext) -> RootedPromise {
        let mut realm = CurrentRealm::assert(cx);
        let promise = Promise::new_in_realm(&mut realm);
        if let Err(error) = self.check_document() {
            promise.reject_error(cx, error);
            return promise;
        }

        // Device IDs on this backend are raw hardware names. Expose one
        // anonymous default per input, without probing hardware, and label
        // only input kinds currently captured by this document.
        let global = self.global();
        let (camera, microphone) = global.as_window().capture_devices();
        let inputs = [
            (microphone, MediaDeviceKind::AudioInput, "Microphone"),
            (camera, MediaDeviceKind::VideoInput, "Camera"),
        ];
        let list = inputs
            .into_iter()
            .map(|(active, kind, label)| {
                MediaDeviceInfo::new(
                    cx,
                    &global,
                    if active { "default" } else { "" },
                    kind.convert(),
                    if active { label } else { "" },
                    "",
                )
            })
            .collect::<Vec<_>>();
        promise.resolve_native(cx, &list);
        promise
    }
}

fn convert_constraints(js: &BooleanOrMediaTrackConstraints) -> Option<MediaTrackConstraintSet> {
    match js {
        BooleanOrMediaTrackConstraints::Boolean(false) => None,
        BooleanOrMediaTrackConstraints::Boolean(true) => Some(Default::default()),
        BooleanOrMediaTrackConstraints::MediaTrackConstraints(c) => {
            Some(MediaTrackConstraintSet {
                height: c.parent.height.as_ref().and_then(convert_culong),
                width: c.parent.width.as_ref().and_then(convert_culong),
                aspect: c.parent.aspectRatio.as_ref().and_then(convert_cdouble),
                frame_rate: c.parent.frameRate.as_ref().and_then(convert_cdouble),
                sample_rate: c.parent.sampleRate.as_ref().and_then(convert_culong),
                echo_cancellation: c.parent.echoCancellation.as_ref().and_then(
                    |value| match value {
                        ConstrainBoolean::Boolean(value) => Some(*value),
                        ConstrainBoolean::ConstrainBooleanParameters(range) => {
                            range.exact.or(range.ideal)
                        },
                    },
                ),
                ..Default::default()
            })
        },
    }
}

fn convert_culong(js: &ConstrainULong) -> Option<Constrain<u32>> {
    match js {
        ConstrainULong::ClampedUnsignedLong(val) => Some(Constrain::Range(ConstrainRange {
            min: None,
            max: None,
            ideal: Some(*val),
        })),
        ConstrainULong::ConstrainULongRange(range) => {
            if range.exact.is_none() {
                Some(Constrain::Range(ConstrainRange {
                    min: range.parent.min,
                    max: range.parent.max,
                    ideal: range.ideal,
                }))
            } else {
                range.exact.map(Constrain::Value)
            }
        },
    }
}

fn convert_cdouble(js: &ConstrainDouble) -> Option<Constrain<f64>> {
    match js {
        ConstrainDouble::Double(val) => Some(Constrain::Range(ConstrainRange {
            min: None,
            max: None,
            ideal: Some(**val),
        })),
        ConstrainDouble::ConstrainDoubleRange(range) => {
            if range.exact.is_none() {
                Some(Constrain::Range(ConstrainRange {
                    min: range.parent.min.map(|x| *x),
                    max: range.parent.max.map(|x| *x),
                    ideal: range.ideal.map(|x| *x),
                }))
            } else {
                range.exact.map(|exact| Constrain::Value(*exact))
            }
        },
    }
}
