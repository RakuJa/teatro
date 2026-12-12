use crate::audio::output::selector::Selector;
use crate::audio::output::tap::Tap;
use crate::audio::output::{CHUNK, DEFAULT_RATE, OUT_CHANNELS, OutputKind};
use rodio::mixer::{Mixer, MixerSource};
use rodio::source::{Limit, LimitSettings};
use rodio::{ChannelCount, SampleRate, Source};
use std::sync::{Arc, Mutex};

pub type Master = Limit<MixerSource>;

/// Owns the master mix that every `Deck` connects to.
#[derive(Clone)]
pub struct Engine {
    mixer: Mixer,
    master: Arc<Mutex<Master>>,
    selector: Selector,
    sample_rate: SampleRate,
}

impl Engine {
    pub fn new() -> Self {
        Self::with_rate(
            SampleRate::new(DEFAULT_RATE).expect("DEFAULT_RATE should be different from 0"),
        )
    }

    pub fn with_rate(sample_rate: SampleRate) -> Self {
        let (mixer, source) = rodio::mixer::mixer(Self::channels(), sample_rate);
        Self {
            mixer,
            master: Arc::new(Mutex::new(source.limit(LimitSettings::default()))),
            selector: Selector::new(),
            sample_rate,
        }
    }

    pub const fn mixer(&self) -> &Mixer {
        &self.mixer
    }
    pub fn selector(&self) -> Selector {
        self.selector.clone()
    }

    pub const fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }

    pub const fn channels() -> ChannelCount {
        ChannelCount::new(OUT_CHANNELS).expect("OUT_CHANNELS should be different from 0")
    }

    pub fn tap(&self, kind: OutputKind) -> Tap {
        Tap {
            master: Arc::clone(&self.master),
            selector: self.selector.clone(),
            kind,
            sample_rate: self.sample_rate,
            buf: Vec::with_capacity(CHUNK),
            pos: 0,
        }
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::source::SineWave;

    #[test]
    fn loud_decks_are_limited_instead_of_clipping() {
        let engine = Engine::new();
        // Two in-phase sines at 0.8 sum to 1.6 peak.
        for _ in 0..2 {
            engine.mixer().add(SineWave::new(440.).amplify(0.8));
        }
        let out: Vec<f32> = engine.tap(OutputKind::Local).take(48_000 * 2).collect();
        let peak = out[9_600..].iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!(peak < 1.0, "peak {peak}");
        assert!(peak > 0.7, "over-limited: peak {peak}");
    }
}
