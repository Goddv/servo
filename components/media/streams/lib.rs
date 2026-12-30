/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

pub mod capture;
pub mod device_monitor;
pub mod registry;

use std::any::Any;

use malloc_size_of::MallocSizeOf;
use malloc_size_of_derive::MallocSizeOf;
pub use registry::*;

pub trait MediaStream: Any + Send {
    fn as_any(&self) -> &dyn Any;
    fn as_mut_any(&mut self) -> &mut dyn Any;
    fn set_id(&mut self, id: registry::MediaStreamId);
    fn ty(&self) -> MediaStreamType;

    /// A clone of a local capture track has an independent enable flag and
    /// lifetime, but shares the same camera or microphone.
    fn clone_capture(&self) -> Option<MediaStreamId> {
        None
    }

    fn capture_settings(&self) -> Option<capture::CaptureSettings> {
        None
    }

    /// Notify the owning document if the device disconnects. Explicit
    /// stop() does not fire a track-ended event.
    fn on_capture_ended(&mut self, _callback: Box<dyn FnOnce() + Send>) {}

    fn set_enabled(&mut self, _enabled: bool) {}

    fn ended(&self) -> bool {
        false
    }
}

/// A MediaSocket is a way for a backend to represent a
/// yet-to-be-connected source side of a MediaStream
pub trait MediaSocket: Any + Send + MallocSizeOf {
    fn as_any(&self) -> &dyn Any;
}

/// This isn't part of the webrtc spec; it's a leaky abstaction while media streams
/// are under development and example consumers need to be able to inspect them.
pub trait MediaOutput: Send {
    fn add_stream(&mut self, stream: &registry::MediaStreamId);
}

#[derive(Clone, Copy, Debug, MallocSizeOf, PartialEq)]
pub enum MediaStreamType {
    Video,
    Audio,
}
