/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::any::Any;
use std::sync::{Arc, LazyLock, Mutex};

use glib::BoolError;
use gstreamer;
use gstreamer::prelude::*;
use malloc_size_of_derive::MallocSizeOf;
use servo_media_streams::registry::{
    MediaStreamId, get_stream, register_stream, unregister_stream,
};
use servo_media_streams::{MediaOutput, MediaSocket, MediaStream, MediaStreamType};

use super::BACKEND_BASE_TIME;
use super::media_capture::CaptureTrack;

pub static RTP_CAPS_OPUS: LazyLock<gstreamer::Caps> = LazyLock::new(|| {
    gstreamer::Caps::builder("application/x-rtp")
        .field("media", "audio")
        .field("encoding-name", "OPUS")
        .build()
});

pub static RTP_CAPS_VP8: LazyLock<gstreamer::Caps> = LazyLock::new(|| {
    gstreamer::Caps::builder("application/x-rtp")
        .field("media", "video")
        .field("encoding-name", "VP8")
        .build()
});

pub struct GStreamerMediaStream {
    id: Option<MediaStreamId>,
    type_: MediaStreamType,
    elements: Vec<gstreamer::Element>,
    pipeline: Option<gstreamer::Pipeline>,
    capture: Option<CaptureTrack>,
    remote: bool,
}

impl MediaStream for GStreamerMediaStream {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_mut_any(&mut self) -> &mut dyn Any {
        self
    }

    fn set_id(&mut self, id: MediaStreamId) {
        self.id = Some(id);
    }

    fn clone_capture(&self) -> Option<MediaStreamId> {
        Some(Self::create_capture(
            self.type_,
            self.capture.as_ref()?.fork(),
        ))
    }

    fn capture_settings(&self) -> Option<servo_media_streams::capture::CaptureSettings> {
        self.capture.as_ref()?.settings()
    }

    fn on_capture_ended(&mut self, callback: Box<dyn FnOnce() + Send>) {
        if let Some(track) = &self.capture {
            track.on_ended(callback);
        }
    }

    fn set_enabled(&mut self, enabled: bool) {
        if let Some(track) = &self.capture {
            track.set_enabled(enabled);
        }
    }

    fn ended(&self) -> bool {
        self.capture.as_ref().is_some_and(CaptureTrack::ended)
    }

    fn ty(&self) -> MediaStreamType {
        self.type_
    }
}

impl GStreamerMediaStream {
    pub fn new(type_: MediaStreamType, elements: Vec<gstreamer::Element>) -> Self {
        Self {
            id: None,
            type_,
            elements,
            pipeline: None,
            capture: None,
            remote: false,
        }
    }

    pub(crate) fn create_capture(ty: MediaStreamType, track: CaptureTrack) -> MediaStreamId {
        let mut stream = Self::new(ty, vec![track.subscribe()]);
        stream.capture = Some(track);
        register_stream(Arc::new(Mutex::new(stream)))
    }

    pub fn caps(&self) -> &gstreamer::Caps {
        match self.type_ {
            MediaStreamType::Audio => &RTP_CAPS_OPUS,
            MediaStreamType::Video => &RTP_CAPS_VP8,
        }
    }

    pub fn caps_with_payload(&self, payload: i32) -> gstreamer::Caps {
        match self.type_ {
            MediaStreamType::Audio => gstreamer::Caps::builder("application/x-rtp")
                .field("media", "audio")
                .field("encoding-name", "OPUS")
                .field("payload", payload)
                .build(),
            MediaStreamType::Video => gstreamer::Caps::builder("application/x-rtp")
                .field("media", "video")
                .field("encoding-name", "VP8")
                .field("payload", payload)
                .build(),
        }
    }

    pub fn src_element(&self) -> gstreamer::Element {
        self.elements.last().unwrap().clone()
    }

    pub fn attach_to_pipeline(&mut self, pipeline: &gstreamer::Pipeline) {
        assert!(self.pipeline.is_none());
        let elements: Vec<_> = self.elements.iter().collect();
        pipeline.add_many(&elements[..]).unwrap();
        gstreamer::Element::link_many(&elements[..]).unwrap();
        for element in elements {
            element.sync_state_with_parent().unwrap();
        }
        self.pipeline = Some(pipeline.clone());
    }

    pub fn pipeline_or_new(&mut self) -> gstreamer::Pipeline {
        match self.pipeline {
            Some(ref pipeline) => pipeline.clone(),
            _ => {
                let pipeline =
                    gstreamer::Pipeline::with_name("gstreamermediastream fresh pipeline");
                let clock = gstreamer::SystemClock::obtain();
                pipeline.set_start_time(gstreamer::ClockTime::NONE);
                pipeline.set_base_time(*BACKEND_BASE_TIME);
                pipeline.use_clock(Some(&clock));
                self.attach_to_pipeline(&pipeline);
                pipeline
            },
        }
    }

    pub fn create_video() -> MediaStreamId {
        let videotestsrc = gstreamer::ElementFactory::make("videotestsrc")
            .property_from_str("pattern", "ball")
            .property("is-live", true)
            .build()
            .unwrap();
        Self::create_video_from(videotestsrc)
    }

    pub(crate) fn create_remote(ty: MediaStreamType, source: gstreamer::Element) -> MediaStreamId {
        let mut stream = Self::new(ty, vec![source]);
        stream.remote = true;
        register_stream(Arc::new(Mutex::new(stream)))
    }

    pub(crate) fn remote_audio(&self) -> bool {
        self.remote && self.type_ == MediaStreamType::Audio
    }

    /// Local previews get their own subscriber. Incoming WebRTC tracks
    /// already start with decoded samples and need no further codecs.
    pub(crate) fn playback_source(&self) -> Option<gstreamer::Element> {
        if let Some(track) = &self.capture {
            // The outer Servo source is live. GstPlay initially pauses it
            // until a first sample supplies metadata, so its *inner* appsrc
            // must allow preroll while PAUSED. WebRTC remains live.
            let source = track.subscribe();
            source.set_property("is-live", false);
            return Some(source);
        }
        self.elements
            .first()
            .filter(|source| source.parent().is_none())
            .cloned()
    }

    /// Local tracks fan out into their own consumer in every sending
    /// pipeline. A preview must not take ownership of the sender's source.
    pub fn encoded_for(
        &mut self,
        pipeline: &gstreamer::Pipeline,
    ) -> Result<gstreamer::Element, BoolError> {
        if let Some(track) = &self.capture {
            let source = track.subscribe();
            pipeline.add(&source)?;
            let encoded = self.encode(pipeline, &source)?;
            source.sync_state_with_parent()?;
            return Ok(encoded);
        }
        if self.pipeline.is_some() || self.elements.iter().any(|e| e.parent().is_some()) {
            return Err(glib::bool_error!("This media stream is already attached"));
        }
        self.attach_to_pipeline(pipeline);
        self.encoded()
    }

    /// Attaches encoding adapters to the stream, returning the source element when successful.
    pub fn encoded(&mut self) -> Result<gstreamer::Element, BoolError> {
        let pipeline = self
            .pipeline
            .as_ref()
            .expect("GStreamerMediaStream::encoded() should not be called without a pipeline");
        self.encode(pipeline, &self.src_element())
    }

    fn encode(
        &self,
        pipeline: &gstreamer::Pipeline,
        src: &gstreamer::Element,
    ) -> Result<gstreamer::Element, BoolError> {
        let capsfilter = gstreamer::ElementFactory::make("capsfilter")
            .property("caps", self.caps())
            .build()?;
        match self.type_ {
            MediaStreamType::Video => {
                let vp8enc = gstreamer::ElementFactory::make("vp8enc")
                    .property("deadline", 1i64)
                    .property_from_str("error-resilient", "default")
                    .property("cpu-used", -16i32)
                    .property("lag-in-frames", 0i32)
                    .build()?;

                let rtpvp8pay = gstreamer::ElementFactory::make("rtpvp8pay")
                    .property_from_str("picture-id-mode", "15-bit")
                    .property("mtu", 1200u32)
                    .build()?;
                let queue2 = gstreamer::ElementFactory::make("queue").build()?;

                pipeline.add_many([&vp8enc, &rtpvp8pay, &queue2, &capsfilter])?;
                gstreamer::Element::link_many([src, &vp8enc, &rtpvp8pay, &queue2, &capsfilter])?;
                vp8enc.sync_state_with_parent()?;
                rtpvp8pay.sync_state_with_parent()?;
                queue2.sync_state_with_parent()?;
                capsfilter.sync_state_with_parent()?;
                Ok(capsfilter)
            },
            MediaStreamType::Audio => {
                // A site may capture at 44.1 kHz, which Opus cannot encode.
                // Negotiate on the sender branch so the preview and Web Audio
                // still receive the rate reported by getSettings().
                let resample = gstreamer::ElementFactory::make("audioresample").build()?;
                let opusenc = gstreamer::ElementFactory::make("opusenc").build()?;
                let rtpopuspay = gstreamer::ElementFactory::make("rtpopuspay")
                    .property("mtu", 1200u32)
                    .build()?;
                let queue3 = gstreamer::ElementFactory::make("queue").build()?;
                let chain = [&resample, &opusenc, &rtpopuspay, &queue3, &capsfilter];
                pipeline.add_many(chain)?;
                gstreamer::Element::link_many(std::iter::once(src).chain(chain))?;
                for element in chain.into_iter().rev() {
                    element.sync_state_with_parent()?;
                }
                Ok(capsfilter)
            },
        }
    }

    pub fn create_video_from(source: gstreamer::Element) -> MediaStreamId {
        let videoconvert = gstreamer::ElementFactory::make("videoconvert")
            .build()
            .unwrap();
        let queue = gstreamer::ElementFactory::make("queue").build().unwrap();

        register_stream(Arc::new(Mutex::new(GStreamerMediaStream::new(
            MediaStreamType::Video,
            vec![source, videoconvert, queue],
        ))))
    }

    pub fn create_audio() -> MediaStreamId {
        let audiotestsrc = gstreamer::ElementFactory::make("audiotestsrc")
            .property_from_str("wave", "sine")
            .property("is-live", true)
            .build()
            .unwrap();

        Self::create_audio_from(audiotestsrc)
    }

    pub fn create_audio_from(source: gstreamer::Element) -> MediaStreamId {
        let queue = gstreamer::ElementFactory::make("queue").build().unwrap();
        let audioconvert = gstreamer::ElementFactory::make("audioconvert")
            .build()
            .unwrap();
        let audioresample = gstreamer::ElementFactory::make("audioresample")
            .build()
            .unwrap();
        let queue2 = gstreamer::ElementFactory::make("queue").build().unwrap();

        register_stream(Arc::new(Mutex::new(GStreamerMediaStream::new(
            MediaStreamType::Audio,
            vec![source, queue, audioconvert, audioresample, queue2],
        ))))
    }

    pub fn create_proxy(ty: MediaStreamType) -> (MediaStreamId, GstreamerMediaSocket) {
        let proxy_sink = gstreamer::ElementFactory::make("proxysink")
            .build()
            .unwrap();
        let proxy_src = gstreamer::ElementFactory::make("proxysrc")
            .property("proxysink", &proxy_sink)
            .build()
            .unwrap();
        let stream = match ty {
            MediaStreamType::Audio => Self::create_audio_from(proxy_src),
            MediaStreamType::Video => Self::create_video_from(proxy_src),
        };

        (stream, GstreamerMediaSocket { proxy_sink })
    }
}

impl Drop for GStreamerMediaStream {
    fn drop(&mut self) {
        if self.capture.is_some()
            && let Some(pipeline) = &self.pipeline
        {
            let _ = pipeline.set_state(gstreamer::State::Null);
        }
        if let Some(ref id) = self.id {
            unregister_stream(id);
        }
    }
}

#[derive(Default)]
pub struct MediaSink {
    streams: Vec<Arc<Mutex<dyn MediaStream>>>,
}

impl MediaOutput for MediaSink {
    fn add_stream(&mut self, stream: &MediaStreamId) {
        let Some(stream) = get_stream(stream) else {
            return;
        };
        {
            let mut stream = stream.lock().unwrap();
            let stream = stream
                .as_mut_any()
                .downcast_mut::<GStreamerMediaStream>()
                .unwrap();
            let pipeline = stream.pipeline_or_new();
            let last_element = stream.elements.last();
            let last_element = last_element.as_ref().unwrap();
            let sink = match stream.type_ {
                MediaStreamType::Audio => "autoaudiosink",
                MediaStreamType::Video => "autovideosink",
            };
            let sink = gstreamer::ElementFactory::make(sink).build().unwrap();
            pipeline.add(&sink).unwrap();
            gstreamer::Element::link_many(&[last_element, &sink][..]).unwrap();

            pipeline.set_state(gstreamer::State::Playing).unwrap();
            sink.sync_state_with_parent().unwrap();
        }
        self.streams.push(stream.clone());
    }
}

#[derive(MallocSizeOf)]
pub struct GstreamerMediaSocket {
    #[ignore_malloc_size_of = "External Type"]
    proxy_sink: gstreamer::Element,
}

impl GstreamerMediaSocket {
    pub fn proxy_sink(&self) -> &gstreamer::Element {
        &self.proxy_sink
    }
}

impl MediaSocket for GstreamerMediaSocket {
    fn as_any(&self) -> &dyn Any {
        self
    }
}
