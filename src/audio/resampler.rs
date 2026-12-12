use rodio::source::SeekError;
use rodio::{ChannelCount, SampleRate, Source};
use rubato::{FftFixedIn, Resampler};
use std::time::Duration;
use tracing::warn;

const CHUNK_FRAMES: usize = 1024;
const SUB_CHUNKS: usize = 2;

enum Pull {
    Frame,
    FormatChanged,
    End,
}

struct Input<S> {
    source: S,
    rate: u32,
    channels: usize,
    /// First sample of a new format, pulled before the change was noticed.
    carry: Option<f32>,
}

impl<S: Source> Input<S> {
    fn new(source: S) -> Self {
        let mut input = Self {
            source,
            rate: 0,
            channels: 0,
            carry: None,
        };
        input.adopt_format();
        input
    }

    fn adopt_format(&mut self) {
        self.rate = self.source.sample_rate().get();
        self.channels = self.source.channels().get() as usize;
    }

    /// Reads one frame, handing each sample to `push(channel, sample)`.
    /// Stops *before* the first frame whose format differs from the current one.
    fn pull(&mut self, mut push: impl FnMut(usize, f32)) -> Pull {
        let Some(first) = self.carry.take().or_else(|| self.source.next()) else {
            return Pull::End;
        };
        // Queried after pulling, so a span change is already visible.
        if self.source.sample_rate().get() != self.rate
            || self.source.channels().get() as usize != self.channels
        {
            self.carry = Some(first);
            return Pull::FormatChanged;
        }
        push(0, first);
        for ch in 1..self.channels {
            // Pad a truncated last frame instead of shifting the channels.
            push(ch, self.source.next().unwrap_or(0.));
        }
        Pull::Frame
    }
}

/// Resamples one run of input that has a constant format.
struct Fft {
    resampler: FftFixedIn<f32>,
    in_rate: u64,
    out_rate: u64,
    input: Vec<Vec<f32>>,
    output: Vec<Vec<f32>>,
    /// Valid frames in `output`, and the next one to hand out.
    out_len: usize,
    out_pos: usize,
    /// Leading output frames to drop
    skip: usize,
    frames_in: u64,
    frames_out: u64,
    /// Known once the input ran out: how many frames this run must yield.
    total_out: Option<u64>,
}

impl Fft {
    fn new(
        in_rate: u32,
        out_rate: u32,
        channels: usize,
    ) -> Result<Self, rubato::ResamplerConstructionError> {
        let resampler = FftFixedIn::new(
            in_rate as usize,
            out_rate as usize,
            CHUNK_FRAMES,
            SUB_CHUNKS,
            channels,
        )?;
        Ok(Self {
            skip: resampler.output_delay(),
            output: resampler.output_buffer_allocate(true),
            input: vec![Vec::with_capacity(CHUNK_FRAMES); channels],
            resampler,
            in_rate: u64::from(in_rate),
            out_rate: u64::from(out_rate),
            out_len: 0,
            out_pos: 0,
            frames_in: 0,
            frames_out: 0,
            total_out: None,
        })
    }

    fn reset(&mut self) {
        self.resampler.reset();
        self.input.iter_mut().for_each(Vec::clear);
        self.out_len = 0;
        self.out_pos = 0;
        self.skip = self.resampler.output_delay();
        self.frames_in = 0;
        self.frames_out = 0;
        self.total_out = None;
    }

    /// Writes the next output frame into `frame`; `false` once this run is over.
    fn next_frame<S: Source>(&mut self, input: &mut Input<S>, frame: &mut [f32]) -> bool {
        loop {
            if self.out_pos < self.out_len {
                for (sample, channel) in frame.iter_mut().zip(&self.output) {
                    *sample = channel[self.out_pos];
                }
                self.out_pos += 1;
                self.frames_out += 1;
                return true;
            }
            if self.total_out.is_some_and(|total| self.frames_out >= total) || !self.process(input)
            {
                return false;
            }
        }
    }

    fn process<S: Source>(&mut self, input: &mut Input<S>) -> bool {
        if self.total_out.is_none() {
            while self.input[0].len() < CHUNK_FRAMES {
                if matches!(input.pull(|ch, s| self.input[ch].push(s)), Pull::Frame) {
                    self.frames_in += 1;
                } else {
                    self.total_out = Some((self.frames_in * self.out_rate).div_ceil(self.in_rate));
                    break;
                }
            }
        }
        // Past the end of the input, zeros flush out what the resampler still holds.
        for channel in &mut self.input {
            channel.resize(CHUNK_FRAMES, 0.);
        }
        let produced = match self
            .resampler
            .process_into_buffer(&self.input, &mut self.output, None)
        {
            Ok((_, produced)) => produced,
            Err(e) => {
                warn!("Resampling failed, ending track: {e}");
                return false;
            }
        };
        self.input.iter_mut().for_each(Vec::clear);

        let skipped = produced.min(self.skip);
        self.skip -= skipped;
        self.out_pos = skipped;
        self.out_len = produced;
        if let Some(total) = self.total_out {
            let left = usize::try_from(total.saturating_sub(self.frames_out)).unwrap_or(usize::MAX);
            self.out_len = produced.min(skipped.saturating_add(left));
        }
        true
    }
}

enum Mode {
    /// The source already runs at the output rate.
    Passthrough,
    Resample(Box<Fft>),
    Failed,
}

pub struct Resampled<S> {
    input: Input<S>,
    out_rate: SampleRate,
    out_channels: ChannelCount,
    mode: Mode,
    curr_frame: Vec<f32>,
    /// Next output channel to emit; `out_channels` means a new frame is needed.
    channel: usize,
}

impl<S: Source> Resampled<S> {
    pub fn new(source: S, rate: SampleRate, channels: ChannelCount) -> Self {
        let mut this = Self {
            input: Input::new(source),
            out_rate: rate,
            out_channels: channels,
            mode: Mode::Passthrough,
            curr_frame: Vec::new(),
            channel: channels.get() as usize,
        };
        this.rebuild();
        this
    }

    fn rebuild(&mut self) {
        self.input.adopt_format();
        let (rate, channels) = (self.input.rate, self.input.channels);
        self.curr_frame.clear();
        self.curr_frame.resize(channels, 0.);
        self.mode = if rate == self.out_rate.get() {
            Mode::Passthrough
        } else {
            match Fft::new(rate, self.out_rate.get(), channels) {
                Ok(fft) => Mode::Resample(Box::new(fft)),
                Err(e) => {
                    warn!("Cannot resample {rate} Hz to {} Hz: {e}", self.out_rate);
                    Mode::Failed
                }
            }
        };
    }

    fn next_frame(&mut self) -> bool {
        loop {
            let frame = &mut self.curr_frame;
            let got = match &mut self.mode {
                Mode::Passthrough => {
                    matches!(self.input.pull(|ch, s| frame[ch] = s), Pull::Frame)
                }
                Mode::Resample(fft) => fft.next_frame(&mut self.input, frame),
                Mode::Failed => false,
            };
            if got {
                return true;
            }
            // A run ended: either the source is over or its format changed.
            if self.input.carry.is_none() {
                return false;
            }
            self.rebuild();
        }
    }
}

impl<S: Source> Iterator for Resampled<S> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.channel >= self.out_channels.get() as usize {
            if !self.next_frame() {
                return None;
            }
            self.channel = 0;
        }
        let sample = self.curr_frame[self.channel % self.curr_frame.len()];
        self.channel += 1;
        Some(sample)
    }
}

impl<S: Source> Source for Resampled<S> {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> ChannelCount {
        self.out_channels
    }
    fn sample_rate(&self) -> SampleRate {
        self.out_rate
    }
    fn total_duration(&self) -> Option<Duration> {
        self.input.source.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.input.source.try_seek(pos)?;
        self.input.carry = None;
        self.channel = self.out_channels.get() as usize;
        let same_format = self.input.source.sample_rate().get() == self.input.rate
            && self.input.source.channels().get() as usize == self.input.channels;
        match &mut self.mode {
            // Avoid re-planning the FFT on the audio thread for a plain seek.
            Mode::Resample(fft) if same_format => fft.reset(),
            Mode::Passthrough if same_format => {}
            _ => self.rebuild(),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::buffer::SamplesBuffer;
    use std::f32::consts::TAU;

    fn ch(n: u16) -> ChannelCount {
        ChannelCount::new(n).expect("non-zero")
    }
    fn hz(n: u32) -> SampleRate {
        SampleRate::new(n).expect("non-zero")
    }

    fn sine(freq: f32, rate: u32, channels: u16, frames: usize) -> SamplesBuffer {
        let data: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let s = (TAU * freq * i as f32 / rate as f32).sin() * 0.5;
                std::iter::repeat_n(s, channels as usize)
            })
            .collect();
        SamplesBuffer::new(ch(channels), hz(rate), data)
    }

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
    }

    #[test]
    fn matching_rate_is_bit_exact_passthrough() {
        let dry: Vec<f32> = sine(440., 48_000, 2, 4_800).collect();
        let wet: Vec<f32> =
            Resampled::new(sine(440., 48_000, 2, 4_800), hz(48_000), ch(2)).collect();
        assert_eq!(dry, wet);
    }

    #[test]
    fn output_length_matches_the_duration() {
        for (from, to) in [
            (44_100, 48_000),
            (48_000, 44_100),
            (8_000, 48_000),
            (22_050, 96_000),
        ] {
            let frames = from as usize * 3 / 2 + 17;
            let out = Resampled::new(sine(440., from, 2, frames), hz(to), ch(2)).count();
            let expected = (frames as u64 * u64::from(to)).div_ceil(u64::from(from)) as usize * 2;
            assert_eq!(out, expected, "{from} -> {to}");
        }
    }

    #[test]
    fn keeps_level_and_timing() {
        // 1 kHz at 44.1 kHz -> 48 kHz should still be a 0.5 amplitude 1 kHz sine,
        // in phase with the original (the resampler delay is compensated).
        let out: Vec<f32> =
            Resampled::new(sine(1_000., 44_100, 1, 44_100), hz(48_000), ch(1)).collect();
        let body = &out[4_800..43_200];
        let ideal: Vec<f32> = (4_800..43_200)
            .map(|i| (TAU * 1_000. * i as f32 / 48_000.).sin() * 0.5)
            .collect();
        let err: Vec<f32> = body.iter().zip(&ideal).map(|(a, b)| a - b).collect();
        assert!(
            (rms(body) - rms(&ideal)).abs() < 1e-3,
            "level {}",
            rms(body)
        );
        assert!(rms(&err) < 1e-3, "error {}", rms(&err));
    }

    #[test]
    fn no_aliasing_when_downsampling() {
        // 20 kHz can't exist at 32 kHz; it must be filtered out, not folded to 12 kHz.
        let out: Vec<f32> =
            Resampled::new(sine(20_000., 48_000, 1, 48_000), hz(32_000), ch(1)).collect();
        assert!(
            rms(&out[3_200..28_800]) < 1e-3,
            "rms {}",
            rms(&out[3_200..28_800])
        );
    }

    #[test]
    fn mono_is_duplicated_to_stereo() {
        let out: Vec<f32> =
            Resampled::new(sine(440., 44_100, 1, 4_410), hz(48_000), ch(2)).collect();
        assert!(out.chunks(2).all(|f| f[0].to_bits() == f[1].to_bits()));
        assert!(rms(&out) > 0.3);
    }

    #[test]
    fn seeking_restarts_cleanly() {
        let mut src = Resampled::new(sine(440., 44_100, 2, 44_100), hz(48_000), ch(2));
        assert_eq!(src.by_ref().take(10_001).count(), 10_001);
        src.try_seek(Duration::from_millis(500))
            .expect("buffer is seekable");
        let rest = src.count();
        assert_eq!(rest, 24_000 * 2);
    }
}
