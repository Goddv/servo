/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use glib::subclass::prelude::*;
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;
use gstreamer_base::UniqueFlowCombiner;
use servo_media_player::PlayerError;
use servo_media_streams::{MediaStream, MediaStreamType};
use url::Url;

use crate::media_stream::GStreamerMediaStream;

// Implementation sub-module of the GObject
mod imp {

    use super::*;

    static AUDIO_SRC_PAD_TEMPLATE: LazyLock<gstreamer::PadTemplate> = LazyLock::new(|| {
        gstreamer::PadTemplate::new(
            "audio_src",
            gstreamer::PadDirection::Src,
            gstreamer::PadPresence::Sometimes,
            &gstreamer::Caps::builder("audio/x-raw").build(),
        )
        .expect("Could not create audio src pad template")
    });

    static VIDEO_SRC_PAD_TEMPLATE: LazyLock<gstreamer::PadTemplate> = LazyLock::new(|| {
        gstreamer::PadTemplate::new(
            "video_src",
            gstreamer::PadDirection::Src,
            gstreamer::PadPresence::Sometimes,
            &gstreamer::Caps::builder("video/x-raw").build(),
        )
        .expect("Could not create video src pad template")
    });

    pub struct ServoMediaStreamSrc {
        cat: gstreamer::DebugCategory,
        audio_srcpad: gstreamer::GhostPad,
        video_srcpad: gstreamer::GhostPad,
        flow_combiner: Arc<Mutex<UniqueFlowCombiner>>,
        has_audio_stream: Arc<AtomicBool>,
        has_video_stream: Arc<AtomicBool>,
    }

    impl ServoMediaStreamSrc {
        fn start_inputs(&self, bin: &gstreamer::Bin) -> Result<(), PlayerError> {
            bin.no_more_pads();
            for input in bin.children() {
                if input.is_locked_state() {
                    input.set_locked_state(false);
                }
            }
            bin.sync_state_with_parent()
                .and_then(|_| bin.sync_children_states())
                .map_err(|_| PlayerError::SetStreamFailed)
        }

        pub fn set_stream(
            &self,
            stream: &mut GStreamerMediaStream,
            src: &gstreamer::Element,
            only_stream: bool,
        ) -> Result<(), PlayerError> {
            // One active input per kind, even if a page supplies more
            // tracks. Reusing the same ghost pad twice would panic in Gst.
            let (src_pad, present, other) = match stream.ty() {
                MediaStreamType::Audio => (
                    &self.audio_srcpad,
                    &self.has_audio_stream,
                    &self.has_video_stream,
                ),
                MediaStreamType::Video => (
                    &self.video_srcpad,
                    &self.has_video_stream,
                    &self.has_audio_stream,
                ),
            };
            let bin = src
                .downcast_ref::<gstreamer::Bin>()
                .ok_or(PlayerError::SetStreamFailed)?;
            if present.load(Ordering::Acquire) {
                if only_stream {
                    self.start_inputs(bin)?;
                }
                return Ok(());
            }

            gstreamer::log!(self.cat, "Setting raw stream");
            let input = stream
                .playback_source()
                .ok_or(PlayerError::SetStreamFailed)?;
            let target = input
                .static_pad("src")
                .ok_or(PlayerError::SetStreamFailed)?;
            // A local preview can have both tracks already. Stop playbin
            // from prerolling just the first one while we add the other.
            input.set_locked_state(true);
            bin.add(&input).map_err(|_| PlayerError::SetStreamFailed)?;
            src_pad
                .set_target(Some(&target))
                .map_err(|_| PlayerError::SetStreamFailed)?;
            src_pad
                .set_active(true)
                .map_err(|_| PlayerError::SetStreamFailed)?;
            src.add_pad(src_pad)
                .map_err(|_| PlayerError::SetStreamFailed)?;
            src.set_element_flags(gstreamer::ElementFlags::SOURCE);
            let proxy_pad = src_pad.internal().ok_or(PlayerError::SetStreamFailed)?;
            self.flow_combiner.lock().unwrap().add_pad(&proxy_pad);
            present.store(true, Ordering::Release);
            if other.load(Ordering::Acquire) || only_stream {
                self.start_inputs(bin)?;
            }
            Ok(())
        }
    }

    // Basic declaration of our type for the GObject type system.
    #[glib::object_subclass]
    impl ObjectSubclass for ServoMediaStreamSrc {
        const NAME: &'static str = "ServoMediaStreamSrc";
        type Type = super::ServoMediaStreamSrc;
        type ParentType = gstreamer::Bin;
        type Interfaces = (gstreamer::URIHandler,);

        // Called once at the very beginning of instantiation of each instance and
        // creates the data structure that contains all our state
        fn with_class(_klass: &Self::Class) -> Self {
            let flow_combiner = Arc::new(Mutex::new(UniqueFlowCombiner::new()));

            fn create_ghost_pad_with_template(
                name: &str,
                pad_template: &gstreamer::PadTemplate,
                flow_combiner: Arc<Mutex<UniqueFlowCombiner>>,
            ) -> gstreamer::GhostPad {
                gstreamer::GhostPad::builder_from_template(pad_template)
                    .name(name)
                    .proxy_pad_chain_function({
                        move |pad, parent, buffer| {
                            let chain_result =
                                gstreamer::ProxyPad::chain_default(pad, parent, buffer);
                            let result = flow_combiner
                                .lock()
                                .unwrap()
                                .update_pad_flow(pad, chain_result);
                            if result == Err(gstreamer::FlowError::Flushing) {
                                return chain_result;
                            }
                            result
                        }
                    })
                    .build()
            }

            let audio_srcpad = create_ghost_pad_with_template(
                "audio_src",
                &AUDIO_SRC_PAD_TEMPLATE,
                flow_combiner.clone(),
            );

            let video_srcpad = create_ghost_pad_with_template(
                "video_src",
                &VIDEO_SRC_PAD_TEMPLATE,
                flow_combiner.clone(),
            );

            Self {
                cat: gstreamer::DebugCategory::new(
                    "servomediastreamsrc",
                    gstreamer::DebugColorFlags::empty(),
                    Some("Servo media stream source"),
                ),
                audio_srcpad,
                video_srcpad,
                flow_combiner,
                has_video_stream: Arc::new(AtomicBool::new(false)),
                has_audio_stream: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    // The ObjectImpl trait provides the setters/getters for GObject properties.
    // Here we need to provide the values that are internally stored back to the
    // caller, or store whatever new value the caller is providing.
    //
    // This maps between the GObject properties and our internal storage of the
    // corresponding values of the properties.
    impl ObjectImpl for ServoMediaStreamSrc {
        fn properties() -> &'static [glib::ParamSpec] {
            static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
                vec![
                    // Let playbin3 know we are a live source.
                    glib::ParamSpecBoolean::builder("is-live")
                        .nick("Is Live")
                        .blurb("Let playbin3 know we are a live source")
                        .default_value(true)
                        .readwrite()
                        .build(),
                ]
            });

            &PROPERTIES
        }

        fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
            match pspec.name() {
                "is-live" => true.to_value(),
                _ => unimplemented!(),
            }
        }
    }

    impl GstObjectImpl for ServoMediaStreamSrc {}

    // Implementation of gstreamer::Element virtual methods
    impl ElementImpl for ServoMediaStreamSrc {
        fn metadata() -> Option<&'static gstreamer::subclass::ElementMetadata> {
            static ELEMENT_METADATA: LazyLock<gstreamer::subclass::ElementMetadata> =
                LazyLock::new(|| {
                    gstreamer::subclass::ElementMetadata::new(
                        "Servo Media Stream Source",
                        "Source/Audio/Video",
                        "Feed player with media stream data",
                        "Servo developers",
                    )
                });

            Some(&*ELEMENT_METADATA)
        }

        fn pad_templates() -> &'static [gstreamer::PadTemplate] {
            static PAD_TEMPLATES: LazyLock<Vec<gstreamer::PadTemplate>> = LazyLock::new(|| {
                // Add pad templates for our audio and video source pads.
                // These are later used for actually creating the pads and beforehand
                // already provide information to GStreamer about all possible
                // pads that could exist for this type.
                vec![
                    AUDIO_SRC_PAD_TEMPLATE.clone(),
                    VIDEO_SRC_PAD_TEMPLATE.clone(),
                ]
            });

            PAD_TEMPLATES.as_ref()
        }
    }

    // Implementation of gstreamer::Bin virtual methods
    impl BinImpl for ServoMediaStreamSrc {}

    impl URIHandlerImpl for ServoMediaStreamSrc {
        const URI_TYPE: gstreamer::URIType = gstreamer::URIType::Src;

        fn protocols() -> &'static [&'static str] {
            &["mediastream"]
        }

        fn uri(&self) -> Option<String> {
            Some("mediastream://".to_string())
        }

        fn set_uri(&self, uri: &str) -> Result<(), glib::Error> {
            if let Ok(uri) = Url::parse(uri)
                && uri.scheme() == "mediastream"
            {
                return Ok(());
            }
            Err(glib::Error::new(
                gstreamer::URIError::BadUri,
                format!("Invalid URI '{:?}'", uri,).as_str(),
            ))
        }
    }
}

// Public part of the ServoMediaStreamSrc type. This behaves like a normal
// GObject binding
glib::wrapper! {
    pub struct ServoMediaStreamSrc(ObjectSubclass<imp::ServoMediaStreamSrc>)
        @extends gstreamer::Bin, gstreamer::Element, gstreamer::Object, @implements gstreamer::URIHandler;
}

unsafe impl Send for ServoMediaStreamSrc {}
unsafe impl Sync for ServoMediaStreamSrc {}

impl ServoMediaStreamSrc {
    pub fn set_stream(
        &self,
        stream: &mut GStreamerMediaStream,
        only_stream: bool,
    ) -> Result<(), PlayerError> {
        self.imp()
            .set_stream(stream, self.upcast_ref::<gstreamer::Element>(), only_stream)
    }
}

// Registers the type for our element, and then registers in GStreamer
// under the name "servomediastreamsrc" for being able to instantiate it via e.g.
// gstreamer::ElementFactory::make().
pub fn register_servo_media_stream_src() -> Result<(), glib::BoolError> {
    gstreamer::Element::register(
        None,
        "servomediastreamsrc",
        gstreamer::Rank::NONE,
        ServoMediaStreamSrc::static_type(),
    )
}
