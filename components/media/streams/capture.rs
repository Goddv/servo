/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub enum CaptureSettings {
    Audio { rate: u32, echo_cancellation: bool },
    Video { width: u32, height: u32, fps: f64 },
}

pub struct ConstrainRange<T> {
    pub min: Option<T>,
    pub max: Option<T>,
    pub ideal: Option<T>,
}

pub enum ConstrainBool {
    Ideal(bool),
    Exact(bool),
}

#[derive(Default)]
pub struct MediaTrackConstraintSet {
    pub width: Option<Constrain<u32>>,
    pub height: Option<Constrain<u32>>,
    pub aspect: Option<Constrain<f64>>,
    pub frame_rate: Option<Constrain<f64>>,
    pub sample_rate: Option<Constrain<u32>>,
    pub echo_cancellation: Option<bool>,
    /// The requesting document's pipeline. Only playback belonging to the
    /// same document can be used as a reference by the echo canceller.
    pub client_context: Option<(u32, std::num::NonZeroU32)>,
    /// Navigation or an explicit browser stop can cancel a device that is
    /// still negotiating formats on its worker thread.
    pub cancelled: Option<Arc<AtomicBool>>,
}

pub enum Constrain<T> {
    Value(T),
    Range(ConstrainRange<T>),
}
