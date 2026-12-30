/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Audio crossing the render/capture boundary. Each document may have
//! several remote players and several independent microphone requests.
//! Never feed another document's audio or local preview into an AEC.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};

use gstreamer::prelude::*;
use gstreamer::{Caps, Element, ElementFactory, EventView, Fraction, PadProbeReturn, PadProbeType};
use gstreamer_audio::{AudioFormat, AudioInfo, AudioLayout};
use servo_media_traits::ClientContextId;

use crate::echo::{EchoCanceller, Frame, RATE, SAMPLES};

// A half-second of far-end audio covers Sonora's maximum delay. Microphone
// input is never shared. The last capture dropping removes the entry.
type Reference = BTreeMap<u64, Frame>;
type Receivers = HashMap<ClientContextId, Vec<Weak<Mutex<Reference>>>>;
static RECEIVERS: LazyLock<Mutex<Receivers>> = LazyLock::new(Default::default);

struct Capture {
    context: ClientContextId,
    reference: Arc<Mutex<Reference>>,
    filter: Option<EchoCanceller>,
    silent_frames: u32,
}

impl Drop for Capture {
    fn drop(&mut self) {
        let mut receivers = RECEIVERS.lock().unwrap();
        if let Some(list) = receivers.get_mut(&self.context) {
            let this = Arc::downgrade(&self.reference);
            list.retain(|entry| !entry.ptr_eq(&this));
            if list.is_empty() {
                receivers.remove(&self.context);
            }
        }
    }
}

impl Capture {
    fn new(context: ClientContextId) -> Self {
        let reference = Arc::new(Mutex::new(Reference::default()));
        RECEIVERS
            .lock()
            .unwrap()
            .entry(context)
            .or_default()
            .push(Arc::downgrade(&reference));
        Self {
            context,
            reference,
            filter: None,
            silent_frames: 0,
        }
    }

    fn process(&mut self, buffer: &mut gstreamer::Buffer) {
        let Some(pts) = buffer.pts() else { return };
        let captured = pts.mseconds();
        // Both pipelines use BACKEND_BASE_TIME. The difference between the
        // predicted playout and capture timestamps accounts for the time
        // spent in both pipelines. Never run DSP while holding a queue lock.
        let next = {
            let mut queue = self.reference.lock().unwrap();
            while queue
                .first_key_value()
                .is_some_and(|(slot, _)| slot * 10 + 500 < captured)
            {
                queue.pop_first();
            }
            queue.pop_first()
        };
        let (render, delay) = if let Some((slot, render)) = next {
            self.silent_frames = 0;
            (render, (slot * 10).saturating_sub(captured).min(500) as i32)
        } else {
            // Cover the echo tail when a talker stops. Leave standalone
            // capture untouched and release DSP state during long silences.
            if self.filter.is_none() || self.silent_frames >= 50 {
                self.filter = None;
                return;
            }
            self.silent_frames += 1;
            ([0; SAMPLES], 0)
        };
        let Ok(mut map) = buffer.make_mut().map_writable() else {
            return;
        };
        if map.len() != SAMPLES * 2 {
            return;
        }
        let mut microphone =
            std::array::from_fn(|i| i16::from_le_bytes([map[2 * i], map[2 * i + 1]]));
        let filter = self.filter.get_or_insert_with(|| {
            log::debug!("Starting Sonora AEC with a remote playback reference");
            EchoCanceller::new()
        });
        filter.process(&render, &mut microphone, delay);
        for (pair, sample) in map.chunks_exact_mut(2).zip(microphone) {
            pair.copy_from_slice(&sample.to_le_bytes());
        }
    }
}

/// Process exactly 480 mono samples at 48 kHz regardless of hardware buffer
/// size. The last resampler honours the site's requested output rate.
pub(crate) fn add_filter(elements: &mut Vec<Element>, context: ClientContextId) -> Option<()> {
    let caps = Caps::builder("audio/x-raw")
        .field("format", "S16LE")
        .field("layout", "interleaved")
        .field("channels", 1i32)
        .field("rate", RATE as i32)
        .build();
    let split = ElementFactory::make("audiobuffersplit")
        .property("output-buffer-duration", Fraction::new(1, 100))
        .property("strict-buffer-size", true)
        .build()
        .ok()?;
    let capture = Mutex::new(Capture::new(context));
    split
        .static_pad("src")?
        .add_probe(PadProbeType::BUFFER, move |_, info| {
            if let Some(buffer) = info.buffer_mut() {
                capture.lock().unwrap().process(buffer);
            }
            PadProbeReturn::Ok
        })?;
    elements.push(
        ElementFactory::make("capsfilter")
            .property("caps", caps)
            .build()
            .ok()?,
    );
    elements.push(split);
    elements.push(ElementFactory::make("audioresample").build().ok()?);
    Some(())
}

/// A read-only probe on the outgoing stream after the tab volume filter.
/// GstPlay applies the media element's own volume and mute downstream.
pub(crate) struct RenderTap {
    pad: gstreamer::Pad,
    probe: Option<gstreamer::PadProbeId>,
    gain: Arc<AtomicU64>,
}

impl Drop for RenderTap {
    fn drop(&mut self) {
        if let Some(probe) = self.probe.take() {
            self.pad.remove_probe(probe);
        }
    }
}

impl RenderTap {
    pub(crate) fn set_gain(&self, gain: f64) {
        self.gain.store(gain.to_bits(), Ordering::Relaxed);
    }

    pub(crate) fn attach(playbin: &gstreamer::Pipeline, context: ClientContextId) -> Option<Self> {
        let volume = playbin.property::<Option<Element>>("audio-filter")?;
        let pad = volume.static_pad("src")?;
        let gain = Arc::new(AtomicU64::new(0));
        let level = gain.clone();
        let latency = AtomicU64::new(0);
        let probe = pad.add_probe(
            PadProbeType::BUFFER | PadProbeType::EVENT_UPSTREAM,
            move |pad, info| {
                if let Some(event) = info.event()
                    && let EventView::Latency(event) = event.view()
                {
                    latency.store(event.latency().mseconds(), Ordering::Relaxed);
                }
                let volume = f64::from_bits(level.load(Ordering::Relaxed));
                if volume > 0.
                    && let Some(buffer) = info.buffer()
                {
                    render(
                        context,
                        pad,
                        buffer,
                        volume,
                        latency.load(Ordering::Relaxed),
                    );
                }
                PadProbeReturn::Ok
            },
        )?;
        Some(Self {
            pad,
            probe: Some(probe),
            gain,
        })
    }
}

fn render(
    context: ClientContextId,
    pad: &gstreamer::Pad,
    buffer: &gstreamer::Buffer,
    gain: f64,
    latency: u64,
) -> Option<()> {
    let targets: Vec<_> = RECEIVERS
        .lock()
        .unwrap()
        .get(&context)?
        .iter()
        .filter_map(Weak::upgrade)
        .collect();
    let audio = AudioInfo::from_caps(pad.current_caps()?.as_ref()).ok()?;
    if audio.layout() != AudioLayout::Interleaved || audio.rate() == 0 {
        return None;
    }
    let bytes = buffer.map_readable().ok()?;
    let mut samples = mono_samples(&audio, &bytes, gain)?;
    let playout = buffer.pts()?.mseconds() + latency;
    // Remote Opus packets may span several 10 ms frames. Accumulate by
    // playout time so simultaneous participants share one mixed reference.
    let mut slot = playout / 10;
    let mut offset = (playout % 10) as usize * SAMPLES / 10;
    while samples.len() != 0 {
        let mut frame = [0; SAMPLES];
        for (out, sample) in frame[offset..].iter_mut().zip(&mut samples) {
            *out = sample;
        }
        for target in &targets {
            mix(&mut target.lock().unwrap(), slot, frame);
        }
        offset = 0;
        slot += 1;
    }
    Some(())
}

fn mix(queue: &mut Reference, slot: u64, frame: Frame) {
    queue
        .entry(slot)
        .and_modify(|existing| {
            for (out, input) in existing.iter_mut().zip(frame) {
                *out = out.saturating_add(input);
            }
        })
        .or_insert(frame);
    if queue.len() > 50 {
        queue.pop_first();
    }
}

/// Preserve actual playback format and channels, converting only the
/// reference to mono. Opus usually supplies 48 kHz directly. A downstream
/// sink can also negotiate another rate such as 44.1 kHz.
fn mono_samples<'a>(
    audio: &AudioInfo,
    bytes: &'a [u8],
    gain: f64,
) -> Option<impl ExactSizeIterator<Item = i16> + 'a> {
    let decode: fn(&[u8]) -> f64 = match audio.format() {
        AudioFormat::S16le => |s| f64::from(i16::from_le_bytes(s.try_into().unwrap())),
        AudioFormat::S32le => |s| f64::from(i32::from_le_bytes(s.try_into().unwrap())) / 65_536.,
        AudioFormat::F32le => |s| f64::from(f32::from_le_bytes(s.try_into().unwrap())) * 32_768.,
        AudioFormat::F64le => |s| f64::from_le_bytes(s.try_into().unwrap()) * 32_768.,
        _ => return None,
    };
    let channels = audio.channels() as usize;
    let width = audio.bps() as usize;
    let stride = channels * width;
    let frames = bytes.len().checked_div(stride)?;
    let mono = move |index: usize| {
        let start = index * stride;
        let sum: f64 = bytes[start..start + stride]
            .chunks_exact(width)
            .map(decode)
            .sum();
        gain * sum / channels as f64
    };
    let input_rate = audio.rate() as usize;
    let output_rate = RATE as usize;
    let count = frames.checked_mul(output_rate)?.div_ceil(input_rate);
    Some((0..count).map(move |i| {
        let position = i * input_rate;
        let index = position / output_rate;
        let fraction = position % output_rate;
        let a = mono(index);
        if fraction == 0 || index + 1 == frames {
            return a as i16;
        }
        let b = mono(index + 1);
        (a + (b - a) * fraction as f64 / output_rate as f64) as i16
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_mix_handles_concurrent_remote_tracks() {
        let mut queue = Reference::new();
        for slot in 0..100 {
            mix(&mut queue, slot, [12_000; SAMPLES]);
        }
        mix(&mut queue, 97, [11_000; SAMPLES]);
        mix(&mut queue, 98, [30_000; SAMPLES]);
        assert_eq!(queue.len(), 50);
        assert_eq!(queue.first_key_value().unwrap().0, &50);
        assert_eq!(queue[&97][0], 23_000);
        assert_eq!(queue[&98][0], i16::MAX);
    }

    #[test]
    fn downmixes_stereo_playback_without_modifying_it() {
        gstreamer::init().unwrap();
        let audio = AudioInfo::builder(AudioFormat::F32le, 44_100, 2)
            .build()
            .unwrap();
        let bytes: Vec<_> = [0.25f32, 0.75]
            .into_iter()
            .cycle()
            .take(2 * 441)
            .flat_map(f32::to_le_bytes)
            .collect();
        let samples = mono_samples(&audio, &bytes, 0.5).unwrap();
        assert_eq!(samples.len(), SAMPLES);
        assert!(samples.into_iter().all(|sample| sample == 8192));
    }
}

#[cfg(test)]
mod loopback {
    // Both paths terminate in appsink. Never access a physical device.
    use crate::echo::{Frame, SAMPLES};
    use crate::echo_io;
    use gstreamer::prelude::*;
    use gstreamer::{Buffer, Caps, ClockTime, ElementFactory, Pipeline, State};
    use gstreamer_app::{AppSink, AppSrc};
    use servo_media_traits::ClientContextId;

    struct SyntheticPath {
        pipeline: Pipeline,
        src: AppSrc,
        sink: AppSink,
    }
    impl SyntheticPath {
        fn new(mic: Option<ClientContextId>, volume: Option<gstreamer::Element>) -> Self {
            let caps = Caps::builder("audio/x-raw")
                .field("format", "S16LE")
                .field("channels", 1i32)
                .field("rate", 48_000i32)
                .field("layout", "interleaved")
                .build();
            let pipeline = Pipeline::new();
            let src = AppSrc::builder()
                .caps(&caps)
                .format(gstreamer::Format::Time)
                .build();
            let sink = AppSink::builder().sync(false).caps(&caps).build();
            let mut elements = vec![src.clone().upcast()];
            if let Some(context) = mic {
                echo_io::add_filter(&mut elements, context).unwrap();
            }
            elements.extend(volume);
            elements.push(sink.clone().upcast());
            pipeline.add_many(&elements).unwrap();
            gstreamer::Element::link_many(&elements).unwrap();
            pipeline.set_state(State::Playing).unwrap();
            Self {
                pipeline,
                src,
                sink,
            }
        }
        fn process(&self, frame: Frame, index: u64) -> Frame {
            let mut buffer = Buffer::from_mut_slice(
                frame
                    .into_iter()
                    .flat_map(i16::to_le_bytes)
                    .collect::<Vec<_>>(),
            );
            let pts = ClockTime::from_mseconds(index * 10);
            let b = buffer.get_mut().unwrap();
            b.set_pts(pts);
            b.set_duration(ClockTime::from_mseconds(10));
            self.src.push_buffer(buffer).unwrap();
            let sample = self
                .sink
                .try_pull_sample(ClockTime::from_seconds(1))
                .expect("stalled");
            let out = sample.buffer().unwrap();
            assert_eq!(out.pts(), Some(pts));
            let map = out.map_readable().unwrap();
            assert_eq!(map.len(), 960);
            std::array::from_fn(|i| i16::from_le_bytes([map[2 * i], map[2 * i + 1]]))
        }
    }
    impl Drop for SyntheticPath {
        fn drop(&mut self) {
            let _ = self.pipeline.set_state(State::Null);
        }
    }

    #[test]
    fn paired_microphone_and_speaker() {
        gstreamer::init().unwrap();
        let context = ClientContextId::build(1, 1);
        let unrelated = ClientContextId::build(1, 2);
        let volume = ElementFactory::make("volume").build().unwrap();
        let playbin = ElementFactory::make("playbin3")
            .property("audio-filter", &volume)
            .build()
            .unwrap()
            .dynamic_cast::<Pipeline>()
            .unwrap();
        let tap = echo_io::RenderTap::attach(&playbin, context).unwrap();
        let remote = SyntheticPath::new(None, Some(volume));
        let mic = SyntheticPath::new(Some(context), None);
        let isolated = SyntheticPath::new(Some(unrelated), None);
        let mut delay = [[0i16; SAMPLES]; 6];
        let mut state = 42u32;
        let mut speaker = 0i32;
        let (mut before, mut after, mut clipped) = (0., 0., 0);
        let start = std::time::Instant::now();
        for frame in 0..525usize {
            if frame == 25 {
                tap.set_gain(1.);
            }
            let render: Frame = std::array::from_fn(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                speaker = (speaker * 7 + (state as i32 >> 16)) / 8;
                speaker as i16
            });
            let echo = delay[frame % 6].map(|s| s / 2);
            delay[frame % 6] = render;
            assert_eq!(remote.process(render, frame as u64), render);
            let output = mic.process(echo, frame as u64);
            assert_eq!(
                isolated.process(echo, frame as u64),
                echo,
                "cross-document capture modified"
            );
            if frame < 25 {
                assert_eq!(output, echo, "muted render modified capture");
            }
            for (src, dst) in echo.into_iter().zip(output) {
                if frame >= 225 {
                    before += f64::from(src).powi(2);
                    after += f64::from(dst).powi(2);
                }
                clipped += usize::from(matches!(dst, i16::MIN | i16::MAX));
            }
        }
        let reduction = 10.0 * (before / after.max(1.)).log10();
        eprintln!(
            "synthetic Gst paired with 60 ms echo + isolated second mic: {reduction:.1} dB, {clipped} clipped, {:?} mean per 10 ms frame",
            start.elapsed() / 525
        );
        assert!(reduction > 10.);
        assert_eq!(clipped, 0);
    }
}
