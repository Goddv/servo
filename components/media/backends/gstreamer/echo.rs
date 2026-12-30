/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use sonora::{AudioProcessing, Config, StreamConfig};

pub(crate) const RATE: u32 = 48_000;
pub(crate) const SAMPLES: usize = RATE as usize / 100;
pub(crate) type Frame = [i16; SAMPLES];

/// One AEC3 instance per microphone, operating on paired 10 ms mono frames.
/// Only the capture thread owns the adaptive filter. Its render output is
/// discarded: the original far-end stream continues to the loudspeakers.
pub(crate) struct EchoCanceller(AudioProcessing);

impl EchoCanceller {
    pub(crate) fn new() -> Self {
        Self(
            AudioProcessing::builder()
                .config(Config {
                    echo_canceller: Some(sonora::config::EchoCanceller::default()),
                    ..Default::default()
                })
                .capture_config(StreamConfig::new(RATE, 1))
                .render_config(StreamConfig::new(RATE, 1))
                .build(),
        )
    }

    pub(crate) fn process(&mut self, render: &Frame, microphone: &mut Frame, delay_ms: i32) {
        let mut output = [0; SAMPLES];
        if self.0.process_render_i16(render, &mut output).is_ok()
            && self.0.set_stream_delay_ms(delay_ms.clamp(0, 500)).is_ok()
            && self.0.process_capture_i16(microphone, &mut output).is_ok()
        {
            *microphone = output;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn suppresses_delayed_far_end_without_clipping() {
        let mut aec = EchoCanceller::new();
        let mut seed = 42u32;
        let mut speaker = 0i32;
        let mut delay = [[0i16; SAMPLES]; 6];
        let (mut before, mut after, mut clipped) = (0., 0., 0);
        let start = Instant::now();
        for frame in 0..500 {
            let render: Frame = std::array::from_fn(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                speaker = (speaker * 7 + (seed as i32 >> 16)) / 8;
                speaker as i16
            });
            let echo = delay[frame % delay.len()].map(|s| s / 2);
            delay[frame % delay.len()] = render;
            let mut microphone = echo;
            aec.process(&render, &mut microphone, 60);
            for (input, output) in echo.into_iter().zip(microphone) {
                if frame >= 200 {
                    before += f64::from(input).powi(2);
                    after += f64::from(output).powi(2);
                }
                clipped += usize::from(matches!(output, i16::MIN | i16::MAX));
            }
        }
        let reduction = 10. * (before / after.max(1.)).log10();
        eprintln!(
            "5 s echo fixture: {reduction:.1} dB reduction after 2 s, {clipped} clipped, {:?} per frame",
            start.elapsed() / 500
        );
        assert!(reduction > 10.);
        assert_eq!(clipped, 0);
    }
}
