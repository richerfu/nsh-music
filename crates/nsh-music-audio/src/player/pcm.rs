use crate::output::OutputConfig;

/// One continuous PCM timeline. Packet boundaries must not change the output
/// samples or the number of frames. All scratch storage stays on the decoder thread.
#[derive(Default)]
pub(super) struct PcmConverter {
    formats: Option<(OutputConfig, OutputConfig)>,
    mapped: Vec<f32>,
    output: Vec<f32>,
    history: Vec<f32>,
    filter: Filter,
    // Numerator of the next input position, relative to the first pending
    // window. The denominator is the destination rate.
    phase: u64,
}

impl PcmConverter {
    pub(super) fn reset(&mut self) {
        self.history.clear();
        self.phase = 0;
    }

    pub(super) fn convert<'a>(
        &'a mut self,
        input: &'a mut [f32],
        src: OutputConfig,
        dst: OutputConfig,
    ) -> &'a mut [f32] {
        if self.formats != Some((src, dst)) {
            self.reset();
            self.formats = Some((src, dst));
            if src.sample_rate > 0 && dst.sample_rate > 0 && src.sample_rate != dst.sample_rate {
                self.filter.configure(src.sample_rate, dst.sample_rate);
            }
        }

        let sc = usize::from(src.channels.max(1));
        let dc = usize::from(dst.channels.max(1));
        let frames = input.len() / sc;
        let input = &mut input[..frames * sc];
        if sc != dc {
            self.mapped.clear();
            self.mapped.reserve(frames * dc);
            for frame in input.chunks_exact(sc) {
                match (sc, dc) {
                    (1, 2) => self.mapped.extend_from_slice(&[frame[0], frame[0]]),
                    (_, 1) => self.mapped.push(frame.iter().sum::<f32>() / sc as f32),
                    (_, 2) => self.mapped.extend_from_slice(&frame[..2]),
                    _ => self.mapped.extend((0..dc).map(|c| frame[c % sc])),
                }
            }
        }

        if frames == 0
            || src.sample_rate == dst.sample_rate
            || src.sample_rate == 0
            || dst.sample_rate == 0
        {
            return if sc == dc { input } else { &mut self.mapped };
        }
        let mapped = if sc == dc {
            &*input
        } else {
            self.mapped.as_slice()
        };
        if self.history.is_empty() {
            for _ in 1..self.filter.width / 2 {
                self.history.extend_from_slice(&mapped[..dc]);
            }
        }
        self.history.extend_from_slice(mapped);
        self.output.clear();
        self.render(src, dst);
        &mut self.output
    }

    fn render(&mut self, src: OutputConfig, dst: OutputConfig) {
        let channels = usize::from(dst.channels.max(1));
        let width = self.filter.width;
        let frames = (self.history.len() / channels).saturating_sub(width - 1);
        let step = u64::from(src.sample_rate);
        let unit = u64::from(dst.sample_rate);
        let end = frames as u64 * unit;
        let out = &mut self.output;
        out.reserve(end.div_ceil(step) as usize * channels);
        while self.phase < end {
            let start = (self.phase / unit) as usize * channels;
            let samples = &self.history[start..start + width * channels];
            let weights = self.filter.weights(self.phase % unit, unit);
            if channels == 2 {
                // Four independent stereo frames per iteration let LLVM
                // vectorize the filter without reassociating floating-point sums.
                let mut sums = [0.0; 8];
                for (w, frame) in weights
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(samples.as_chunks::<8>().0)
                {
                    for i in 0..8 {
                        sums[i] += w[i / 2] * frame[i];
                    }
                }
                out.push((sums[0] + sums[2]) + (sums[4] + sums[6]));
                out.push((sums[1] + sums[3]) + (sums[5] + sums[7]));
            } else {
                for channel in 0..channels {
                    out.push(
                        weights
                            .iter()
                            .zip(samples.chunks_exact(channels))
                            .map(|(&w, frame)| w * frame[channel])
                            .sum(),
                    );
                }
            }
            self.phase += step;
        }
        self.phase -= end;
        // Retain only the frames needed by windows spanning two packets.
        self.history.drain(..frames * channels);
    }

    /// Convert already buffered audio when an output stream changes format.
    pub(super) fn convert_buffer(
        &mut self,
        samples: &mut Vec<f32>,
        src: OutputConfig,
        dst: OutputConfig,
    ) {
        self.reset();
        if samples.is_empty() || src == dst {
            return;
        }
        self.convert(samples, src, dst);
        if self.history.is_empty() {
            if src.channels != dst.channels {
                std::mem::swap(samples, &mut self.mapped);
            }
        } else {
            self.flush_history();
            std::mem::swap(samples, &mut self.output);
        }
    }

    /// Hold the final frame only at EOF, so the last partial window is audible.
    fn flush_history(&mut self) {
        if let Some((src, dst)) = self.formats
            && !self.history.is_empty()
        {
            let last = self.history.len() - usize::from(dst.channels.max(1));
            let end = self.history.len();
            for _ in 0..self.filter.width / 2 {
                self.history.extend_from_within(last..end);
            }
            self.render(src, dst);
        }
        self.reset();
    }

    pub(super) fn finish(&mut self) -> &mut [f32] {
        self.output.clear();
        self.flush_history();
        &mut self.output
    }
}

/// Precompute the fractional-delay filters once per rate pair. Common audio
/// rates have a small repeating set of phases (147 for 48 kHz -> 44.1 kHz).
#[derive(Default)]
struct Filter {
    taps: Vec<f32>,
    width: usize,
    phases: u64,
}

impl Filter {
    fn configure(&mut self, src: u32, dst: u32) {
        use std::f64::consts::PI;
        let (mut a, mut b) = (src, dst);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        self.phases = u64::from((dst / a).min(512));
        let ratio = f64::from(src) / f64::from(dst);
        // Allow about 32 output frames on either side for the low-pass,
        // bounding storage even at unusually large conversion ratios.
        let radius = if src > dst {
            (32.0 * ratio).ceil().min(512.0) as usize
        } else {
            2
        };
        let radius = radius.next_multiple_of(2);
        self.width = radius * 2;
        self.taps.clear();
        self.taps.reserve((self.phases as usize + 1) * self.width);
        for row in 0..=self.phases {
            let t = row as f64 / self.phases as f64;
            if src < dst {
                // Catmull-Rom interpolation through four neighboring frames.
                let u = 1.0 - t;
                let left = -0.5 * t * u * u;
                let right = -0.5 * u * t * t;
                self.taps.extend(
                    [left, u - 2.0 * left + right, t + left - 2.0 * right, right].map(|w| w as f32),
                );
                continue;
            }

            // Blackman-windowed sinc, leaving a transition band just below
            // the output Nyquist frequency. Normalize each phase for unity DC.
            let cutoff = (11.0 / 12.0) / ratio;
            let start = self.taps.len();
            let mut sum = 0.0;
            for i in 0..self.width {
                let x = PI * (i as f64 + 1.0 - radius as f64 - t);
                let z = x / radius as f64;
                let window = 0.42 + 0.5 * z.cos() + 0.08 * (2.0 * z).cos();
                let sinc = if x == 0.0 {
                    cutoff
                } else {
                    (cutoff * x).sin() / x
                };
                let w = sinc * window;
                sum += w;
                self.taps.push(w as f32);
            }
            for w in &mut self.taps[start..] {
                *w *= sum.recip() as f32;
            }
        }
    }

    #[inline]
    fn weights(&self, fraction: u64, unit: u64) -> &[f32] {
        let row = (fraction * self.phases + unit / 2) / unit;
        let start = row as usize * self.width;
        &self.taps[start..start + self.width]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo(sample_rate: u32) -> OutputConfig {
        OutputConfig {
            sample_rate,
            channels: 2,
        }
    }

    #[test]
    fn packets_match_a_single_continuous_stream() {
        for (from, to) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (96_000, 32_000),
            (8_000, 48_000),
        ] {
            let (src, dst) = (stereo(from), stereo(to));
            let mut input: Vec<_> = (0..4410).flat_map(|i| [i as f32, -(i as f32)]).collect();
            let mut converter = PcmConverter::default();
            let mut whole = converter.convert(&mut input, src, dst).to_vec();
            whole.extend_from_slice(converter.finish());
            assert_eq!(
                whole.len(),
                (4410 * to as usize).div_ceil(from as usize) * 2
            );
            for (i, frame) in whole.as_chunks::<2>().0.iter().enumerate() {
                let expected = (i as f64 * from as f64 / to as f64).min(4409.0) as f32;
                if (128.0..4280.0).contains(&expected) {
                    assert!((frame[0] - expected).abs() < 0.005);
                }
                assert_eq!(frame[0], -frame[1]);
            }
            for packet in [1, 17, 1024, 1152] {
                let mut split = Vec::new();
                for chunk in input.chunks_mut(packet * 2) {
                    split.extend_from_slice(converter.convert(chunk, src, dst));
                }
                split.extend_from_slice(converter.finish());
                assert_eq!(whole, split, "{from} -> {to}, packet {packet}");
                assert!(converter.finish().is_empty());
            }
        }
    }

    #[test]
    fn long_playback_does_not_accumulate_packet_rounding_errors() {
        let mut converter = PcmConverter::default();
        let mut packet = [0.5; 1024 * 2];
        let mut samples = 0;
        for _ in 0..1470 {
            samples += converter
                .convert(&mut packet, stereo(44_100), stereo(48_000))
                .len();
        }
        samples += converter.finish().len();
        assert_eq!(samples, 1600 * 1024 * 2);
    }

    #[test]
    fn reset_and_format_change_drop_previous_interpolation_history() {
        let mut converter = PcmConverter::default();
        let (src, dst) = (stereo(44_100), stereo(48_000));
        converter.convert(&mut [1.0, -1.0], src, dst);
        converter.reset();
        assert_eq!(converter.convert(&mut [0.0; 6], src, dst), [0.0; 4]);
        let mono = OutputConfig { channels: 1, ..src };
        assert!(converter.convert(&mut [0.5], mono, dst).is_empty());
        let tail = converter.finish();
        assert_eq!(tail.len(), 4);
        for &sample in tail.iter() {
            assert!((sample - 0.5).abs() < 1e-6);
        }
    }

    #[test]
    fn downsampling_preserves_passband_and_rejects_aliases() {
        let rms = |hz: f32| {
            let mut input: Vec<_> = (0..9600)
                .map(|i| (std::f64::consts::TAU * f64::from(hz) * i as f64 / 96_000.0).sin() as f32)
                .collect();
            let mono = OutputConfig {
                channels: 1,
                ..stereo(96_000)
            };
            let mut converter = PcmConverter::default();
            converter.convert_buffer(&mut input, mono, stereo(48_000));
            assert_eq!(input.len(), 9600);
            let steady = &input[480..9120];
            (steady.iter().map(|s| s * s).sum::<f32>() / steady.len() as f32).sqrt()
        };
        assert!((rms(1000.0) - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.001);
        assert!(rms(30_000.0) < 0.001, "30 kHz must not fold into 18 kHz");
    }

    #[test]
    fn native_format_reuses_decoder_storage() {
        let mut converter = PcmConverter::default();
        let mut input = [0.25, -0.5, 0.75, -1.0];
        let ptr = input.as_ptr();
        let output = converter.convert(&mut input, stereo(44_100), stereo(44_100));
        assert_eq!(ptr, output.as_ptr());
        assert!(converter.mapped.is_empty());
        assert!(converter.output.is_empty());
    }
}
