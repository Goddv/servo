/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::any::Any;
use std::ops::Range;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadyState {
    Closed,
    Open,
    Ended,
}

#[derive(Clone, Copy, Debug)]
pub enum EndOfStream {
    Normal,
    Network,
    Decode,
}

#[derive(Debug)]
pub enum MediaSourceError {
    InvalidState,
    InvalidType,
    NotSupported,
    NotFound,
    QuotaExceeded,
}

#[derive(Clone, Copy, Debug)]
pub enum SourceBufferEvent {
    UpdateStart,
    Update,
    UpdateEnd,
    Error,
    Abort,
}

pub type SourceBufferCallback = Box<dyn Fn(SourceBufferEvent) + Send + Sync>;

pub trait MediaSource: Any + Send + Sync {
    fn detach(&self);
    fn ready_state(&self) -> ReadyState;
    fn duration(&self) -> f64;
    fn set_duration(&self, seconds: f64) -> Result<(), MediaSourceError>;
    fn add_buffer(&self, media_type: &str) -> Result<Box<dyn SourceBuffer>, MediaSourceError>;
    fn remove_buffer(&self, buffer: &dyn SourceBuffer) -> Result<(), MediaSourceError>;
    fn buffer_is_active(&self, buffer: &dyn SourceBuffer) -> bool;
    fn end_of_stream(&self, reason: EndOfStream) -> Result<(), MediaSourceError>;
    fn set_live_seekable_range(&self, range: Range<f64>) -> Result<(), MediaSourceError>;
    fn clear_live_seekable_range(&self) -> Result<(), MediaSourceError>;
}

pub trait SourceBuffer: Any + Send + Sync {
    fn set_event_callback(&self, callback: SourceBufferCallback);
    fn updating(&self) -> bool;
    fn buffered(&self) -> Result<Vec<Range<f64>>, MediaSourceError>;
    fn append(&self, data: Vec<u8>) -> Result<(), MediaSourceError>;
    fn remove(&self, range: Range<f64>) -> Result<(), MediaSourceError>;
    fn abort(&self) -> Result<(), MediaSourceError>;
    fn change_type(&self, media_type: &str) -> Result<(), MediaSourceError>;
    fn sequence_mode(&self) -> bool;
    fn set_sequence_mode(&self, enabled: bool) -> Result<(), MediaSourceError>;
    fn timestamp_offset(&self) -> f64;
    fn set_timestamp_offset(&self, seconds: f64) -> Result<(), MediaSourceError>;
    fn append_window(&self) -> Range<f64>;
    fn set_append_window_start(&self, seconds: f64) -> Result<(), MediaSourceError>;
    fn set_append_window_end(&self, seconds: f64) -> Result<(), MediaSourceError>;
}
