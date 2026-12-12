use crate::states::filter_data::{FilterChain, FilterData, FilterKind};
use biquad::{Biquad, Coefficients, DirectForm1, Q_BUTTERWORTH_F32, ToHertz, Type};
use rodio::source::SeekError;
use rodio::{ChannelCount, SampleRate, Source};
use std::time::Duration;
use tracing::warn;

const MIN_CUTOFF_HZ: f32 = 10.0;
/// Biquads become unstable as the cutoff approaches Nyquist
/// (poles land on the unit circle at exactly `fs / 2`)
const MAX_CUTOFF_RATIO: f32 = 0.45;

/// Knob changes glide to the new cutoff instead of jumping otherwise sound cracks
const GLIDE: Duration = Duration::from_millis(15);
/// Frames between coefficient updates while a cutoff glides
const GLIDE_CONTROL_FRAMES: u32 = 8;
const MAX_CHANGE_PER_UPDATE: f32 = 0.01; //~1%, big coefficient would ring
const MIX_FADE_DURATION: Duration = Duration::from_millis(15);

fn clamp_cutoff(cutoff_hz: f32, sample_rate: f32) -> f32 {
    cutoff_hz.clamp(MIN_CUTOFF_HZ, sample_rate * MAX_CUTOFF_RATIO)
}

fn coefficients(
    kind: FilterKind,
    cutoff_hz: f32,
    sample_rate: f32,
) -> Result<Coefficients<f32>, biquad::Errors> {
    let filter_type = match kind {
        FilterKind::LowPass => Type::LowPass,
        FilterKind::HighPass => Type::HighPass,
        FilterKind::SoftLowPass => Type::SinglePoleLowPass,
    };
    Coefficients::<f32>::from_params(
        filter_type,
        sample_rate.hz(),
        clamp_cutoff(cutoff_hz, sample_rate).hz(),
        Q_BUTTERWORTH_F32,
    )
}

struct Stage {
    kind: FilterKind,
    per_channel: Vec<DirectForm1<f32>>,
    cutoff: f32,
    target: f32,
    /// Wet amount: ramps to 1 while `enabled`, to 0 otherwise.
    mix: f32,
    enabled: bool,
}

impl Stage {
    const fn new(kind: FilterKind) -> Self {
        Self {
            kind,
            per_channel: Vec::new(),
            cutoff: 0.,
            target: 0.,
            mix: 0.,
            enabled: false,
        }
    }

    const fn is_idle(&self) -> bool {
        !self.enabled && self.mix <= 0.
    }

    fn reset_state(&mut self) {
        self.per_channel.iter_mut().for_each(Biquad::reset_state);
    }

    /// Recomputes the coefficients for `self.cutoff`, keeping the filter memory.
    /// A stage whose coefficients can't be computed is switched off.
    fn retune(&mut self, rate: f32) {
        match coefficients(self.kind, self.cutoff, rate) {
            Ok(c) => self
                .per_channel
                .iter_mut()
                .for_each(|f| f.update_coefficients(c)),
            Err(e) => {
                warn!(
                    "Skipping {:?} filter at {} Hz ({rate} Hz audio): {e:?}",
                    self.kind, self.cutoff
                );
                self.enabled = false;
                self.mix = 0.;
            }
        }
    }

    fn aim(&mut self, wanted: Option<f32>, rate: f32, snap: bool) {
        let Some(hz) = wanted else {
            self.enabled = false;
            if snap {
                self.mix = 0.;
            }
            return;
        };
        self.target = clamp_cutoff(hz, rate);
        if snap || self.is_idle() {
            // Nothing audible to glide from: start at the target.
            self.cutoff = self.target;
            self.retune(rate);
            self.reset_state();
            if snap {
                self.mix = 1.;
            }
        }
        self.enabled = true;
    }

    fn glide(&mut self, rate: f32, alpha: f32) {
        if !(self.is_idle() || self.cutoff.to_bits() == self.target.to_bits()) {
            let distance = (self.target / self.cutoff).ln();
            self.cutoff = if distance.abs() < 1e-3 {
                self.target
            } else {
                self.cutoff
                    * (distance * alpha)
                        .clamp(-MAX_CHANGE_PER_UPDATE, MAX_CHANGE_PER_UPDATE)
                        .exp()
            };
            self.retune(rate);
        }
    }

    fn ramp_mix(&mut self, step: f32) {
        if self.enabled {
            self.mix = (self.mix + step).min(1.);
        } else if self.mix > 0. {
            self.mix = (self.mix - step).max(0.);
            if self.mix <= 0. {
                self.reset_state();
            }
        }
    }
}

pub struct FilteredSource<S> {
    source: S,
    data: FilterData,
    /// in processing order. All idle/empty means passthrough.
    stages: Vec<Stage>,
    channels: usize,
    channel: usize,
    sample_rate: u32,
    seen_version: u64,
    frames_until_next_glide_step: u32,
    glide_alpha: f32,
    mix_step: f32,
}

impl<S: Source<Item = f32>> FilteredSource<S> {
    pub fn new(source: S, data: FilterData) -> Self {
        Self {
            source,
            data,
            stages: FilterChain::KINDS.into_iter().map(Stage::new).collect(),
            // 0 forces a build on the first sample
            channels: 0,
            channel: 0,
            sample_rate: 0,
            seen_version: 0,
            frames_until_next_glide_step: 0,
            glide_alpha: 1.,
            mix_step: 1.,
        }
    }

    /// Reads the shared chain and points every stage at it.
    fn sync(&mut self, snap: bool) {
        self.seen_version = self.data.version();
        let chain: FilterChain = self.data.chain();
        let rate = self.sample_rate as f32;
        for stage in &mut self.stages {
            stage.aim(chain.cutoff(stage.kind), rate, snap);
        }
    }

    fn rebuild(&mut self) {
        let rate = f64::from(self.sample_rate);
        self.glide_alpha =
            (1. - (-f64::from(GLIDE_CONTROL_FRAMES) / (rate * GLIDE.as_secs_f64())).exp()) as f32;
        self.mix_step = (1. / (rate * MIX_FADE_DURATION.as_secs_f64()).max(1.)) as f32;
        self.frames_until_next_glide_step = 0;
        for stage in &mut self.stages {
            stage.per_channel = vec![
                DirectForm1::new(Coefficients {
                    a1: 0.,
                    a2: 0.,
                    b0: 1.,
                    b1: 0.,
                    b2: 0.,
                });
                self.channels
            ];
        }
        self.sync(true);
    }

    fn reset_state(&mut self) {
        self.stages.iter_mut().for_each(Stage::reset_state);
    }

    /// Per-frame | crossfades every frame, cutoff glides every block.
    fn control(&mut self) {
        if self.frames_until_next_glide_step == 0 {
            self.frames_until_next_glide_step = GLIDE_CONTROL_FRAMES;
            let rate = self.sample_rate as f32;
            for stage in &mut self.stages {
                stage.glide(rate, self.glide_alpha);
            }
        }
        self.frames_until_next_glide_step -= 1;
        for stage in &mut self.stages {
            stage.ramp_mix(self.mix_step);
        }
    }

    fn process(&mut self, sample: f32) -> f32 {
        let mut out = sample;
        for stage in &mut self.stages {
            if stage.is_idle() {
                continue;
            }
            if let Some(f) = stage.per_channel.get_mut(self.channel) {
                let wet = f.run(out);
                out = if stage.mix >= 1. {
                    wet
                } else {
                    stage.mix.mul_add(wet - out, out)
                };
            }
        }
        if out.is_finite() {
            out
        } else {
            // Never let a NaN/inf get stuck in the filter memory.
            self.reset_state();
            sample
        }
    }
}

impl<S: Source<Item = f32>> Iterator for FilteredSource<S> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let sample = self.source.next()?;

        // Query after pulling the sample so span changes are already visible.
        let channels = self.source.channels().get() as usize;
        let rate = self.source.sample_rate().get();
        if channels != self.channels || rate != self.sample_rate {
            self.channels = channels;
            self.sample_rate = rate;
            self.channel = 0;
            self.rebuild();
        } else if self.data.version() != self.seen_version {
            self.sync(false);
        }

        if self.channel == 0 {
            self.control();
        }
        let out = self.process(sample);
        self.channel += 1;
        if self.channel >= self.channels {
            self.channel = 0;
        }
        Some(out)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.source.size_hint()
    }
}

impl<S: Source<Item = f32>> Source for FilteredSource<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.source.current_span_len()
    }
    fn channels(&self) -> ChannelCount {
        self.source.channels()
    }
    fn sample_rate(&self) -> SampleRate {
        self.source.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.source.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.source.try_seek(pos)?;
        self.reset_state();
        self.channel = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;

    const RATE: u32 = 48_000;

    fn sine(hz: f32, millis: usize) -> SamplesBuffer {
        let n = RATE as usize * millis / 1_000;
        let data: Vec<f32> = (0..n)
            .map(|i| (std::f32::consts::TAU * hz * i as f32 / RATE as f32).sin() * 0.5)
            .collect();
        SamplesBuffer::new(
            ChannelCount::new(1).expect("non-zero"),
            SampleRate::new(RATE).expect("non-zero"),
            data,
        )
    }

    fn rms_tail(samples: &[f32]) -> f32 {
        let tail = &samples[samples.len() / 2..];
        (tail.iter().map(|s| s * s).sum::<f32>() / tail.len() as f32).sqrt()
    }

    fn run(hz: f32, chain: FilterChain) -> Vec<f32> {
        let data = FilterData::new();
        data.set(chain);
        FilteredSource::new(sine(hz, 200), data).collect()
    }

    #[test]
    fn bypassed_chain_is_bit_exact_passthrough() {
        let dry: Vec<f32> = sine(440.0, 200).collect();
        let wet = run(440.0, FilterChain::default());
        assert_eq!(dry, wet);
    }

    #[test]
    fn low_pass_cuts_highs_and_keeps_lows() {
        let chain = FilterChain {
            low_pass: Some(500.0),
            ..FilterChain::default()
        };
        let dry = rms_tail(&run(100.0, FilterChain::default()));
        assert!(rms_tail(&run(100.0, chain)) > dry * 0.9);
        assert!(rms_tail(&run(8_000.0, chain)) < dry * 0.05);
    }

    #[test]
    fn high_pass_cuts_lows() {
        let chain = FilterChain {
            high_pass: Some(2_000.0),
            ..FilterChain::default()
        };
        let dry = rms_tail(&run(100.0, FilterChain::default()));
        assert!(rms_tail(&run(100.0, chain)) < dry * 0.05);
    }

    #[test]
    fn extreme_cutoffs_stay_finite() {
        for hz in [0.0, 1.0, 23_999.0, 24_000.0, 1e9] {
            for chain in [
                FilterChain {
                    low_pass: Some(hz),
                    ..FilterChain::default()
                },
                FilterChain {
                    high_pass: Some(hz),
                    ..FilterChain::default()
                },
                FilterChain {
                    soft_low_pass: Some(hz),
                    ..FilterChain::default()
                },
            ] {
                assert!(
                    run(1_000.0, chain).iter().all(|s| s.is_finite()),
                    "{chain:?}"
                );
            }
        }
    }

    #[test]
    fn sweeping_while_playing_stays_finite_and_recovers() {
        let data = FilterData::new();
        let mut src = FilteredSource::new(sine(1_000.0, 1_000), data.clone());
        for step in 0..=200 {
            let v = step as f32 / 200.0;
            data.set(FilterChain {
                high_pass: FilterKind::HighPass.cutoff_hz(v),
                low_pass: FilterKind::LowPass.cutoff_hz(v),
                soft_low_pass: FilterKind::SoftLowPass.cutoff_hz(1.0 - v),
            });
            for _ in 0..100 {
                assert!(src.next().is_some_and(f32::is_finite));
            }
        }
        data.set(FilterChain::default());
        let fade = 1_000;
        let dry: Vec<f32> = sine(1_000.0, 1_000).skip(20_100 + fade).take(100).collect();
        let wet: Vec<f32> = src.by_ref().skip(fade).take(100).collect();
        assert_eq!(dry, wet);
    }

    fn max_jump(samples: &[f32]) -> f32 {
        samples
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0., f32::max)
    }

    fn switch(hz: f32, before: FilterChain, after: FilterChain, after_ms: usize) -> Vec<f32> {
        let data = FilterData::new();
        data.set(before);
        let mut src = FilteredSource::new(sine(hz, 1_000), data.clone());
        let mut out: Vec<f32> = src.by_ref().take(9_600).skip(7_200).collect();
        data.set(after);
        out.extend(src.by_ref().take(48 * after_ms));
        out
    }

    fn max_curvature(samples: &[f32]) -> f32 {
        samples
            .windows(3)
            .map(|w| (2.0f32.mul_add(-w[1], w[2]) + w[0]).abs())
            .fold(0., f32::max)
    }

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    #[test]
    fn adding_a_stage_leaves_the_others_running() {
        let lp = FilterChain {
            low_pass: Some(500.0),
            ..FilterChain::default()
        };
        let both = FilterChain {
            high_pass: Some(20.0),
            ..lp
        };
        // A 100 Hz sine at 0.5 moves at most ~0.0065 per sample.
        let out = switch(100.0, lp, both, 50);
        assert!(max_jump(&out) < 0.01, "jump {}", max_jump(&out));
    }

    #[test]
    fn switching_a_stage_off_crossfades() {
        let lp = FilterChain {
            low_pass: Some(50.0),
            ..FilterChain::default()
        };
        let out = switch(400.0, lp, FilterChain::default(), 50);
        assert!(max_jump(&out) < 0.035, "jump {}", max_jump(&out));
        assert!(rms_tail(&out) > 0.3, "did not open up");
    }

    #[test]
    fn cutoff_glides_instead_of_jumping() {
        let open = FilterChain {
            low_pass: Some(20_000.0),
            ..FilterChain::default()
        };
        let closed = FilterChain {
            low_pass: Some(200.0),
            ..FilterChain::default()
        };
        let out = switch(2_000.0, open, closed, 150);
        let (before, after) = out.split_at(2_400);
        assert!(rms(&after[..48]) > 0.25, "cutoff jumped");
        assert!(
            rms(&after[after.len() - 480..]) < 0.03,
            "rms {}",
            rms(&after[after.len() - 480..])
        );
        let (smooth, glide) = (max_curvature(before), max_curvature(&out[2_398..]));
        assert!(glide < smooth * 1.2, "curvature {glide} vs {smooth}");
    }
}
