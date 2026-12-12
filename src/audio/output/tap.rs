use crate::audio::output::engine::{Engine, Master};
use crate::audio::output::selector::Selector;
use crate::audio::output::{CHUNK, OutputKind};
use rodio::{ChannelCount, SampleRate, Source};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct Tap {
    pub(crate) master: Arc<Mutex<Master>>,
    pub(crate) selector: Selector,
    pub(crate) kind: OutputKind,
    pub(crate) sample_rate: SampleRate,
    pub(crate) buf: Vec<f32>,
    pub(crate) pos: usize,
}

impl Tap {
    fn refill(&mut self) {
        self.buf.clear();
        self.pos = 0;
        if self.selector.active() == self.kind {
            self.buf.extend(
                self.master
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .by_ref()
                    .take(CHUNK),
            );
        }
        self.buf.resize(CHUNK, 0.);
    }
}

impl Iterator for Tap {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if self.pos >= self.buf.len() {
            self.refill();
        }
        let s = self.buf[self.pos];
        self.pos += 1;
        Some(s)
    }
}

impl Source for Tap {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> ChannelCount {
        Engine::channels()
    }
    fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}
