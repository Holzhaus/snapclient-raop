// Copyright (c) 2026 Jan Holthuis <jan.holthuis@rub.de>
//
// This program is free software: you can redistribute it and/or modify it under the terms of the
// GNU General Public License as published by the Free Software Foundation, version 3.
//
// This program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY;
// without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See
// the GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License along with this program. If
// not, see <https://www.gnu.org/licenses/>.
//
// SPDX-License-Identifier: GPL-3.0

//! Converting Snapcast audio into AirPlay packets (R-15).

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler};

/// Sample rate of the AirPlay stream.
pub const SAMPLE_RATE: u32 = 44_100;

/// Frames in one AirPlay packet.
pub const FRAMES_PER_PACKET: usize = 352;

/// Channels of the AirPlay stream.
const CHANNELS: usize = 2;

/// Input frames the resampler works on at a time.
const RESAMPLER_CHUNK: usize = 1024;

/// One packet of interleaved stereo samples in the 16-bit range.
pub type Packet = Vec<i32>;

/// Why a stream cannot be converted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unsupported {
    /// More than two channels.
    Channels(u16),
    /// A sample rate the resampler does not take.
    SampleRate(u32),
}

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Channels(n) => write!(f, "{n} channels are not supported, only mono and stereo"),
            Self::SampleRate(rate) => write!(f, "a sample rate of {rate} Hz is not supported"),
        }
    }
}

impl std::error::Error for Unsupported {}

/// Converts interleaved `f32` audio of one format into 44.1 kHz stereo packets.
pub struct Converter {
    channels: u16,
    resampler: Option<Fft<f32>>,
    /// Stereo input waiting for a full resampler chunk.
    input: Vec<f32>,
    /// Converted samples waiting for a full packet.
    output: Vec<i32>,
}

impl std::fmt::Debug for Converter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Converter")
            .field("channels", &self.channels)
            .field("resampling", &self.resampler.is_some())
            .finish_non_exhaustive()
    }
}

impl Converter {
    /// A converter for audio at `sample_rate` with `channels`.
    ///
    /// # Errors
    ///
    /// The format cannot be converted.
    pub fn new(sample_rate: u32, channels: u16) -> Result<Self, Unsupported> {
        if !(1..=2).contains(&channels) {
            return Err(Unsupported::Channels(channels));
        }
        let resampler = if sample_rate == SAMPLE_RATE {
            None
        } else {
            let rate =
                usize::try_from(sample_rate).map_err(|_| Unsupported::SampleRate(sample_rate))?;
            Some(
                Fft::new(
                    rate,
                    SAMPLE_RATE as usize,
                    RESAMPLER_CHUNK,
                    CHANNELS,
                    FixedSync::Input,
                )
                .map_err(|_| Unsupported::SampleRate(sample_rate))?,
            )
        };
        Ok(Self {
            channels,
            resampler,
            input: Vec::new(),
            output: Vec::new(),
        })
    }

    /// Frames, at 44.1 kHz, by which the output lags behind the input.
    #[must_use]
    pub fn delay_frames(&self) -> usize {
        self.resampler.as_ref().map_or(0, Resampler::output_delay)
    }

    /// Converts `samples` and returns the packets that are complete.
    pub fn push(&mut self, samples: &[f32]) -> Vec<Packet> {
        let stereo = samples
            .chunks_exact(usize::from(self.channels))
            .flat_map(|frame| {
                let left = frame[0];
                let right = *frame.get(1).unwrap_or(&left);
                [left, right]
            });
        match &mut self.resampler {
            None => self.output.extend(stereo.map(to_i16_range)),
            Some(resampler) => {
                self.input.extend(stereo);
                let mut start = 0;
                loop {
                    let frames = resampler.input_frames_next();
                    let available = (self.input.len() - start) / CHANNELS;
                    if available < frames {
                        break;
                    }
                    let chunk = &self.input[start..start + frames * CHANNELS];
                    let Ok(adapter) = InterleavedSlice::new(chunk, CHANNELS, frames) else {
                        break;
                    };
                    match resampler.process(&adapter, None) {
                        Ok(resampled) => self
                            .output
                            .extend(resampled.take_data().into_iter().map(to_i16_range)),
                        Err(err) => tracing::warn!("Resampling failed: {err}"),
                    }
                    start += frames * CHANNELS;
                }
                self.input.drain(..start);
            }
        }
        let complete = self.output.len() / (FRAMES_PER_PACKET * CHANNELS);
        let rest = self
            .output
            .split_off(complete * FRAMES_PER_PACKET * CHANNELS);
        std::mem::replace(&mut self.output, rest)
            .as_chunks::<{ FRAMES_PER_PACKET * CHANNELS }>()
            .0
            .iter()
            .map(|packet| packet.to_vec())
            .collect()
    }
}

/// A sample from −1.0..=1.0 in the 16-bit range.
#[allow(clippy::cast_possible_truncation)]
fn to_i16_range(sample: f32) -> i32 {
    // Clamped to the 16-bit range first, so the cast cannot truncate.
    (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, frequency: f32, frames: usize, channels: u16) -> Vec<f32> {
        (0..frames)
            .flat_map(|n| {
                #[allow(clippy::cast_precision_loss)]
                let t = n as f32 / rate as f32;
                let s = 0.5 * (2.0 * std::f32::consts::PI * frequency * t).sin();
                std::iter::repeat_n(s, usize::from(channels))
            })
            .collect()
    }

    /// Rising zero crossings of the left channel.
    fn crossings(packets: &[Packet]) -> usize {
        let left: Vec<i32> = packets.iter().flatten().step_by(2).copied().collect();
        left.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count()
    }

    #[test]
    fn stereo_at_44100_passes_through() {
        let mut converter = Converter::new(44_100, 2).unwrap();
        assert_eq!(converter.delay_frames(), 0);
        let packets = converter.push(&[0.5, -0.5].repeat(FRAMES_PER_PACKET + 10));
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].len(), FRAMES_PER_PACKET * 2);
        assert_eq!(&packets[0][..2], &[16_384, -16_384]);
        // The rest completes the next packet.
        let packets = converter.push(&[0.0, 0.0].repeat(FRAMES_PER_PACKET - 10));
        assert_eq!(packets.len(), 1);
        assert_eq!(&packets[0][..2], &[16_384, -16_384]);
    }

    #[test]
    fn samples_are_clipped() {
        let mut converter = Converter::new(44_100, 2).unwrap();
        let packets = converter.push(&[2.0, -2.0].repeat(FRAMES_PER_PACKET));
        assert_eq!(&packets[0][..2], &[32_767, -32_767]);
    }

    #[test]
    fn mono_is_duplicated() {
        let mut converter = Converter::new(44_100, 1).unwrap();
        let packets = converter.push(&[0.25].repeat(FRAMES_PER_PACKET));
        assert_eq!(&packets[0][..4], &[8_192, 8_192, 8_192, 8_192]);
    }

    #[test]
    fn more_than_two_channels_are_refused() {
        assert_eq!(
            Converter::new(48_000, 6).unwrap_err(),
            Unsupported::Channels(6)
        );
        assert_eq!(
            Converter::new(48_000, 0).unwrap_err(),
            Unsupported::Channels(0)
        );
    }

    #[test]
    fn other_rates_are_resampled_to_44100() {
        let mut converter = Converter::new(48_000, 2).unwrap();
        assert!(converter.delay_frames() > 0);
        let mut packets = Vec::new();
        // Two seconds of a 1 kHz tone, in chunks of uneven size, as they come from Snapcast.
        for chunk in sine(48_000, 1000.0, 96_000, 2).chunks(1_234 * 2) {
            packets.extend(converter.push(chunk));
        }
        let frames = packets.len() * FRAMES_PER_PACKET;
        // Two seconds at 44.1 kHz, less what is still in the resampler.
        assert!((86_000..=88_200).contains(&frames), "{frames} frames");
        // Still 1 kHz: about 2000 cycles in two seconds.
        let cycles = crossings(&packets);
        assert!((1_950..=2_001).contains(&cycles), "{cycles} cycles");
    }
}
