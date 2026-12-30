/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use gstreamer::prelude::*;
use gstreamer::{Caps, ClockTime, Element, ElementFactory, Fraction, Pipeline, State};
use gstreamer_app::{AppSink, AppSinkCallbacks, AppSrc};
use servo_media_streams::MediaStreamType;
use servo_media_streams::capture::{CaptureSettings, Constrain, MediaTrackConstraintSet};
use servo_media_streams::registry::MediaStreamId;

use crate::BACKEND_BASE_TIME;
use crate::media_stream::GStreamerMediaStream;

fn select<T: Copy + PartialOrd>(
    constraint: Option<Constrain<T>>,
    default: T,
    low: T,
    high: T,
) -> Option<T> {
    let value = match constraint {
        None => default,
        Some(Constrain::Value(value)) => value,
        Some(Constrain::Range(range)) => {
            let min = range.min.filter(|v| *v > low).unwrap_or(low);
            let max = range.max.filter(|v| *v < high).unwrap_or(high);
            if min > max {
                return None;
            }
            let ideal = range.ideal.unwrap_or(default);
            if ideal > max {
                max
            } else if ideal < min {
                min
            } else {
                ideal
            }
        },
    };
    (low <= value && value <= high).then_some(value)
}

fn output_caps(ty: MediaStreamType, set: MediaTrackConstraintSet) -> Option<Caps> {
    // Limit JS-controlled allocations and negotiate fixed, encoder-friendly
    // raw caps. An aspectRatio describes the picture, not the shape of pixels.
    match ty {
        MediaStreamType::Video => {
            let ratio = select(set.aspect, 16.0 / 9.0, 0.1, 10.0)?;
            let width = select(set.width, 640, 2, 3840)?;
            let height = select(
                set.height,
                (f64::from(width) / ratio).round() as u32,
                2,
                2160,
            )?;
            let fps = select(set.frame_rate, 30., 1., 60.)?;
            Some(
                Caps::builder("video/x-raw")
                    .field("format", "I420")
                    .field("width", width as i32)
                    .field("height", height as i32)
                    .field("pixel-aspect-ratio", Fraction::new(1, 1))
                    .field("framerate", Fraction::approximate_f64(fps)?)
                    .build(),
            )
        },
        MediaStreamType::Audio => {
            let rate = select(set.sample_rate, 48_000, 8_000, 96_000)?;
            Some(
                Caps::builder("audio/x-raw")
                    .field("format", "S16LE")
                    .field("channels", 1i32)
                    .field("layout", "interleaved")
                    .field("rate", rate as i32)
                    .build(),
            )
        },
    }
}

fn input(ty: MediaStreamType, mock: bool) -> Option<Element> {
    use MediaStreamType::{Audio, Video};

    // Test sessions must never fall back to hardware, even when a test
    // plugin has accidentally been omitted from the bundle.
    if mock {
        let factory = match ty {
            Audio => ElementFactory::make("audiotestsrc").property("volume", 0.08f64),
            Video => ElementFactory::make("videotestsrc").property_from_str("pattern", "ball"),
        };
        return factory.property("is-live", true).build().ok();
    }
    // Prefer the platform's default source. In particular, picking the
    // first device advertised by a monitor can select an output monitor.
    let factories: &[&str] = match ty {
        Audio if cfg!(target_os = "macos") => &["osxaudiosrc"],
        Video if cfg!(target_os = "macos") => &["avfvideosrc"],
        Audio if cfg!(target_os = "windows") => &["wasapi2src", "wasapisrc"],
        Video if cfg!(target_os = "windows") => &["mfvideosrc", "ksvideosrc"],
        Audio => &["pulsesrc", "alsasrc"],
        Video => &["v4l2src"],
    };
    factories
        .iter()
        .find_map(|name| ElementFactory::make(name).build().ok())
}

type EndCallback = Mutex<Option<Box<dyn FnOnce() + Send>>>;

struct Consumer {
    source: glib::WeakRef<AppSrc>,
    enabled: Arc<AtomicBool>,
}

/// One hardware pipeline shared by all clones. Each preview and peer gets a
/// separate live appsrc: no element is parented by two different pipelines.
struct Device {
    pipeline: Pipeline,
    consumers: Arc<Mutex<Vec<Consumer>>>,
    listeners: Arc<Mutex<Vec<Weak<EndCallback>>>>,
    ended: Arc<AtomicBool>,
    caps: Caps,
    echo_cancellation: bool,
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(State::Null);
    }
}

pub(crate) struct CaptureTrack {
    device: Arc<Device>,
    enabled: Arc<AtomicBool>,
    on_ended: Arc<EndCallback>,
}

impl CaptureTrack {
    pub(crate) fn fork(&self) -> Self {
        Self {
            device: self.device.clone(),
            enabled: Arc::new(AtomicBool::new(self.enabled.load(Ordering::Acquire))),
            on_ended: Default::default(),
        }
    }

    pub(crate) fn settings(&self) -> Option<CaptureSettings> {
        let caps = self.device.caps.structure(0)?;
        if let Ok(rate) = caps.get::<i32>("rate") {
            return Some(CaptureSettings::Audio {
                rate: rate as u32,
                echo_cancellation: self.device.echo_cancellation,
            });
        }
        let fps = caps.get::<Fraction>("framerate").ok()?;
        Some(CaptureSettings::Video {
            width: caps.get::<i32>("width").ok()? as u32,
            height: caps.get::<i32>("height").ok()? as u32,
            fps: f64::from(fps.numer()) / f64::from(fps.denom()),
        })
    }

    pub(crate) fn on_ended(&self, callback: Box<dyn FnOnce() + Send>) {
        // An unplugged mic must also end a track that has no preview or
        // peer connection yet. The pipeline must not keep its owner alive.
        let mut listeners = self.device.listeners.lock().unwrap();
        if self.ended() {
            drop(listeners);
            callback();
        } else {
            *self.on_ended.lock().unwrap() = Some(callback);
            listeners.retain(|listener| listener.strong_count() != 0);
            listeners.push(Arc::downgrade(&self.on_ended));
        }
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
    }

    pub(crate) fn ended(&self) -> bool {
        self.device.ended.load(Ordering::Acquire)
    }

    pub(crate) fn subscribe(&self) -> Element {
        let source = AppSrc::builder()
            .caps(&self.device.caps)
            .format(gstreamer::Format::Time)
            .is_live(true)
            .block(false)
            .build();
        self.device.consumers.lock().unwrap().push(Consumer {
            source: source.downgrade(),
            enabled: self.enabled.clone(),
        });
        source.upcast()
    }
}

impl Drop for CaptureTrack {
    fn drop(&mut self) {
        self.device.consumers.lock().unwrap().retain(|consumer| {
            if !Arc::ptr_eq(&consumer.enabled, &self.enabled) {
                return true;
            }
            if let Some(source) = consumer.source.upgrade() {
                let _ = source.end_of_stream();
            }
            false
        });
    }
}

/// A disabled track must send silence or black frames, never a frozen
/// image from before the user turned off the camera.
fn blank(buffer: &gstreamer::BufferRef, luma_size: Option<usize>) -> Option<gstreamer::Buffer> {
    let mut copy = gstreamer::Buffer::with_size(buffer.size()).ok()?;
    let writable = copy.get_mut()?;
    writable.set_pts(buffer.pts());
    writable.set_duration(buffer.duration());
    {
        let mut map = writable.map_writable().ok()?;
        if let Some(luma) = luma_size {
            let (y, uv) = map.as_mut_slice().split_at_mut_checked(luma)?;
            y.fill(16);
            uv.fill(128);
        } else {
            map.as_mut_slice().fill(0);
        }
    }
    Some(copy)
}

fn capture_sink(device: &Device, ty: MediaStreamType) -> Option<AppSink> {
    let consumers = device.consumers.clone();
    let luma_size = match ty {
        MediaStreamType::Audio => None,
        MediaStreamType::Video => Some(
            gstreamer_video::VideoInfo::from_caps(&device.caps)
                .ok()?
                .offset()[1],
        ),
    };
    // A microphone may deliver two or three 10 ms chunks in a single
    // callback. Keep up to 40 ms of PCM, but never queue extra video frames.
    let queue_limit = if ty == MediaStreamType::Audio {
        let rate = device.caps.structure(0)?.get::<i32>("rate").ok()?;
        rate as u64 * 2 / 25
    } else {
        1
    };
    let callbacks = AppSinkCallbacks::builder()
        .new_sample(move |sink| {
            let sample = sink.pull_sample().map_err(|_| gstreamer::FlowError::Eos)?;
            let buffer = sample.buffer().ok_or(gstreamer::FlowError::Error)?;
            let mut muted = None;
            consumers.lock().unwrap().retain(|consumer| {
                let Some(source) = consumer.source.upgrade() else {
                    return false;
                };
                if source.current_state() < State::Paused
                    || source.current_level_bytes() >= queue_limit
                {
                    return true;
                }
                if consumer.enabled.load(Ordering::Acquire) {
                    let _ = source.push_buffer(buffer.to_owned());
                } else if let Some(black) = muted.get_or_insert_with(|| blank(buffer, luma_size)) {
                    let _ = source.push_buffer(black.clone());
                }
                true
            });
            Ok(gstreamer::FlowSuccess::Ok)
        })
        .build();
    Some(
        AppSink::builder()
            .caps(&device.caps)
            .max_buffers(1)
            .sync(false)
            .callbacks(callbacks)
            .build(),
    )
}

pub(crate) fn create_input_stream(
    ty: MediaStreamType,
    mut constraints: MediaTrackConstraintSet,
    mock: bool,
) -> Option<MediaStreamId> {
    let token = constraints.cancelled.take();
    let cancelled = || {
        token
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    };
    if cancelled() {
        return None;
    }
    let echo = constraints
        .client_context
        .filter(|_| ty == MediaStreamType::Audio && constraints.echo_cancellation.unwrap_or(true));
    let caps = output_caps(ty, constraints)?;
    let source = input(ty, mock)?;
    let device = Device {
        echo_cancellation: echo.is_some(),
        caps,
        pipeline: Pipeline::new(),
        consumers: Default::default(),
        listeners: Default::default(),
        ended: Arc::new(AtomicBool::new(false)),
    };
    let pipeline = &device.pipeline;
    pipeline.set_start_time(ClockTime::NONE);
    pipeline.set_base_time(*BACKEND_BASE_TIME);
    pipeline.use_clock(Some(&gstreamer::SystemClock::obtain()));

    let ended = device.ended.clone();
    let consumers = device.consumers.clone();
    let listeners = device.listeners.clone();
    pipeline.bus()?.set_sync_handler(move |_, message| {
        if matches!(
            message.view(),
            gstreamer::MessageView::Error(_) | gstreamer::MessageView::Eos(_)
        ) {
            ended.store(true, Ordering::Release);
            let pending = std::mem::take(&mut *listeners.lock().unwrap());
            for listener in pending {
                if let Some(listener) = listener.upgrade()
                    && let Some(callback) = listener.lock().unwrap().take()
                {
                    callback();
                }
            }
            for consumer in consumers.lock().unwrap().iter() {
                if let Some(source) = consumer.source.upgrade() {
                    let _ = source.end_of_stream();
                }
            }
        }
        gstreamer::BusSyncReply::Drop
    });

    let filters: &[&str] = match ty {
        MediaStreamType::Video => &["videoconvert", "videoscale", "videorate"],
        MediaStreamType::Audio => &["audioconvert", "audioresample"],
    };
    let mut elements = vec![source];
    for filter in filters {
        let element = ElementFactory::make(filter).build().ok()?;
        if *filter == "videorate" {
            element.set_property("skip-to-first", true);
        }
        elements.push(element);
    }
    if let Some((namespace, index)) = echo {
        let context = servo_media_traits::ClientContextId::build(namespace, index.get());
        crate::echo_io::add_filter(&mut elements, context)?;
    }
    elements.push(capture_sink(&device, ty)?.upcast());
    pipeline.add_many(&elements).ok()?;
    Element::link_many(&elements).ok()?;
    if cancelled() {
        return None;
    }
    pipeline.set_state(State::Playing).ok()?;
    // Stay responsive to navigation and the browser stop button while a
    // device negotiates its format. Returning drops Device, even on timeout.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
    loop {
        let (result, state, _) = pipeline.state(ClockTime::from_mseconds(100));
        if result.is_err() || cancelled() || device.ended.load(Ordering::Acquire) {
            return None;
        }
        if state == State::Playing {
            break;
        }
        if result != Ok(gstreamer::StateChangeSuccess::Async)
            || std::time::Instant::now() >= deadline
        {
            return None;
        }
    }
    Some(GStreamerMediaStream::create_capture(
        ty,
        CaptureTrack {
            device: Arc::new(device),
            enabled: Arc::new(AtomicBool::new(true)),
            on_ended: Default::default(),
        },
    ))
}
