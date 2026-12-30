/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::mpsc::{Receiver, sync_channel};

use byte_slice_cast::*;
use gstreamer::Fraction;
use gstreamer::prelude::*;
use gstreamer_audio::AUDIO_FORMAT_F32;
use servo_media_audio::AudioStreamReader;
use servo_media_audio::block::{Block, FRAMES_PER_BLOCK_USIZE};
use servo_media_streams::registry::{MediaStreamId, get_stream};

use crate::media_stream::GStreamerMediaStream;

pub struct GStreamerAudioStreamReader {
    rx: Receiver<Block>,
    pipeline: gstreamer::Pipeline,
}

impl GStreamerAudioStreamReader {
    pub fn new(stream: MediaStreamId, sample_rate: f32) -> Result<Self, String> {
        // Device callbacks arrive in bursts. Bound the backlog to 16 render
        // quanta (43 ms at 48 kHz), including while the context is suspended.
        let (tx, rx) = sync_channel(16);
        let stream = get_stream(&stream).ok_or("Media stream ended")?;
        let element = stream
            .lock()
            .unwrap()
            .as_any()
            .downcast_ref::<GStreamerMediaStream>()
            .and_then(GStreamerMediaStream::playback_source)
            .ok_or("Media stream unavailable")?;
        // Each reader owns its pipeline and mic subscription. Closing a
        // context must not stop another reader, the preview or an RTP sender.
        let pipeline = gstreamer::Pipeline::new();
        pipeline.set_start_time(gstreamer::ClockTime::NONE);
        pipeline.set_base_time(*super::BACKEND_BASE_TIME);
        pipeline.use_clock(Some(&gstreamer::SystemClock::obtain()));
        let time_per_block = Fraction::new(FRAMES_PER_BLOCK_USIZE as i32, sample_rate as i32);

        // XXXManishearth this is only necessary because of an upstream
        // gstreamer bug. https://github.com/servo/media/pull/362#issuecomment-647947034
        let resample = gstreamer::ElementFactory::make("audioresample")
            .build()
            .map_err(|error| format!("audioresample creation failed: {error:?}"))?;
        let caps = gstreamer_audio::AudioCapsBuilder::new()
            .rate(sample_rate as i32)
            .layout(gstreamer_audio::AudioLayout::Interleaved)
            .build();
        let capsfilter0 = gstreamer::ElementFactory::make("capsfilter")
            .property("caps", caps)
            .build()
            .map_err(|error| format!("capsfilter creation failed: {error:?}"))?;

        let split = gstreamer::ElementFactory::make("audiobuffersplit")
            .property("output-buffer-duration", time_per_block)
            .property("strict-buffer-size", true)
            .build()
            .map_err(|error| format!("audiobuffersplit creation failed: {error:?}"))?;
        let convert = gstreamer::ElementFactory::make("audioconvert")
            .build()
            .map_err(|error| format!("audioconvert creation failed: {error:?}"))?;
        let caps = gstreamer_audio::AudioCapsBuilder::new()
            .layout(gstreamer_audio::AudioLayout::NonInterleaved)
            .format(AUDIO_FORMAT_F32)
            .rate(sample_rate as i32)
            .build();
        let capsfilter = gstreamer::ElementFactory::make("capsfilter")
            .property("caps", caps)
            .build()
            .map_err(|error| format!("capsfilter creation failed: {error:?}"))?;
        let sink = gstreamer::ElementFactory::make("appsink")
            .property("sync", false)
            .build()
            .map_err(|error| format!("appsink creation failed: {error:?}"))?;

        let appsink = sink
            .clone()
            .dynamic_cast::<gstreamer_app::AppSink>()
            .unwrap();

        let elements = [
            &element,
            &resample,
            &capsfilter0,
            &split,
            &convert,
            &capsfilter,
            &sink,
        ];
        pipeline
            .add_many(elements)
            .map_err(|error| format!("pipeline adding failed: {error:?}"))?;
        gstreamer::Element::link_many(elements)
            .map_err(|error| format!("element linking failed: {error:?}"))?;
        for e in &elements {
            e.sync_state_with_parent().map_err(|e| e.to_string())?;
        }
        appsink.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |appsink| {
                    let sample = appsink
                        .pull_sample()
                        .map_err(|_| gstreamer::FlowError::Eos)?;
                    let buffer = sample.buffer_owned().ok_or(gstreamer::FlowError::Error)?;

                    let buffer = buffer
                        .into_mapped_buffer_readable()
                        .map_err(|_| gstreamer::FlowError::Error)?;
                    let floatref = buffer
                        .as_slice()
                        .as_slice_of::<f32>()
                        .map_err(|_| gstreamer::FlowError::Error)?;

                    let _ = tx.try_send(Block::for_vec(floatref.into()));
                    Ok(gstreamer::FlowSuccess::Ok)
                })
                .build(),
        );
        Ok(Self { rx, pipeline })
    }
}

impl AudioStreamReader for GStreamerAudioStreamReader {
    fn pull(&self) -> Block {
        // Ended tracks output silence. Never hold the render thread
        // (including context.close) waiting for a device callback.
        self.rx.try_recv().unwrap_or_default()
    }

    fn start(&self) {
        let _ = self.pipeline.set_state(gstreamer::State::Playing);
    }

    fn stop(&self) {
        let _ = self.pipeline.set_state(gstreamer::State::Null);
    }
}

impl Drop for GStreamerAudioStreamReader {
    fn drop(&mut self) {
        self.stop();
    }
}
