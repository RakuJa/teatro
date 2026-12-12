//! A `Player` that does not start, stop or change level abruptly.
//!
//! rodio applies pause, stop, clear, skip and seek instantly, and volume in 5 ms
//! steps. Cutting a waveform mid-cycle is heard as a click, and stepped volume
//! as "zipper" crackle while turning a knob. A [`Deck`] wraps every track in a
//! [`Gain`] stage that ramps per sample, and fades out before handing any of
//! those commands to the player.

use rodio::mixer::Mixer;
use rodio::source::SeekError;
use rodio::{ChannelCount, Player, SampleRate, Source};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// Short enough to feel instant
const FADE_OUT: Duration = Duration::from_millis(10);
/// Kept shorter so a resumed sound gets its punch back quickly.
const FADE_IN: Duration = Duration::from_millis(4);
/// Upper bound on how long a command waits for its fade-out.
const FADE_TIMEOUT: Duration = Duration::from_millis(150);

struct FadeControl {
    volume: AtomicU32,
    /// When closed the gain goes to silence regardless of `volume`.
    open: AtomicBool,
    /// Gain last applied on the audio thread, as f32 bits.
    gain: AtomicU32,
}

impl FadeControl {
    fn target(&self) -> f32 {
        if self.open.load(Ordering::Relaxed) {
            f32::from_bits(self.volume.load(Ordering::Relaxed))
        } else {
            0.
        }
    }

    fn is_silent(&self) -> bool {
        !self.open.load(Ordering::Relaxed) && self.gain.load(Ordering::Relaxed) == 0f32.to_bits()
    }
}

pub struct Gain<S> {
    inner: S,
    control: Arc<FadeControl>,
    /// `None` until the track starts: it then picks up the deck's current
    /// level, so consecutive tracks don't fade.
    gain: Option<f32>,
    step_up: f32,
    step_down: f32,
}

impl<S: Source> Gain<S> {
    fn new(inner: S, control: Arc<FadeControl>) -> Self {
        let samples_per_sec =
            f64::from(inner.sample_rate().get()) * f64::from(inner.channels().get());
        let step = |d: Duration| (1. / (samples_per_sec * d.as_secs_f64()).max(1.)) as f32;
        Self {
            inner,
            control,
            gain: None,
            step_up: step(FADE_IN),
            step_down: step(FADE_OUT),
        }
    }
}

impl<S: Source> Iterator for Gain<S> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        let sample = self.inner.next()?;
        let target = self.control.target();
        let gain = match self.gain {
            Some(g) if g.to_bits() == target.to_bits() => g,
            Some(g) if g < target => (g + self.step_up).min(target),
            Some(g) => (g - self.step_down).max(target),
            None => target,
        };
        if self.gain.is_none_or(|g| g.to_bits() != gain.to_bits()) {
            self.gain = Some(gain);
            self.control.gain.store(gain.to_bits(), Ordering::Relaxed);
        }
        Some(sample * gain)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl<S: Source> Source for Gain<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.inner.current_span_len()
    }
    fn channels(&self) -> ChannelCount {
        self.inner.channels()
    }
    fn sample_rate(&self) -> SampleRate {
        self.inner.sample_rate()
    }
    fn total_duration(&self) -> Option<Duration> {
        self.inner.total_duration()
    }
    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.inner.try_seek(pos)
    }
}

pub struct Deck {
    player: Player,
    control: Arc<FadeControl>,
}

impl Deck {
    /// Creates a deck playing into `mixer`.
    pub fn connect(mixer: &Mixer) -> Self {
        Self::with_player(Player::connect_new(mixer))
    }

    #[cfg(test)]
    pub fn new() -> (Self, rodio::queue::SourcesQueueOutput) {
        let (player, output) = Player::new();
        (Self::with_player(player), output)
    }

    fn with_player(player: Player) -> Self {
        Self {
            player,
            control: Arc::new(FadeControl {
                volume: AtomicU32::new(1f32.to_bits()),
                open: AtomicBool::new(true),
                gain: AtomicU32::new(1f32.to_bits()),
            }),
        }
    }

    fn open(&self) {
        self.control.open.store(true, Ordering::Relaxed);
    }

    fn has_sound_playing(&self) -> bool {
        !self.player.is_paused() && !self.player.empty()
    }

    /// Fades every deck in `decks` out together, then runs `action` on each.
    /// The decks stay faded out; callers reopen the ones that keep playing.
    pub fn after_fade_out(decks: &[&Self], mut action: impl FnMut(&Player)) {
        let mut waiting: Vec<&Self> = Vec::with_capacity(decks.len());
        for deck in decks {
            let sounding = deck.has_sound_playing();
            deck.control.open.store(false, Ordering::Relaxed);
            if sounding {
                waiting.push(deck);
            }
        }
        let deadline = Instant::now() + FADE_TIMEOUT;
        while !waiting.iter().all(|d| d.control.is_silent()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        for deck in decks {
            action(&deck.player);
        }
    }

    fn reopen_if_playing(&self) {
        if !self.player.is_paused() {
            self.open();
        }
    }

    pub fn append<S>(&self, source: S)
    where
        S: Source + Send + 'static,
    {
        self.player
            .append(Gain::new(source, Arc::clone(&self.control)));
        // After a `stop` the player keeps playing whatever comes next.
        self.reopen_if_playing();
    }

    pub fn play(&self) {
        self.player.play();
        self.open();
    }

    pub fn pause(&self) {
        Self::after_fade_out(&[self], Player::pause);
    }

    /// Empties the queue. Like [`Player::clear`] this leaves the deck paused.
    pub fn clear(&self) {
        Self::after_fade_out(&[self], Player::clear);
    }

    pub fn skip_one(&self) {
        Self::after_fade_out(&[self], Player::skip_one);
        self.reopen_if_playing();
    }

    pub fn try_seek(&self, pos: Duration) -> Result<(), SeekError> {
        let mut result = Ok(());
        Self::after_fade_out(&[self], |p| result = p.try_seek(pos));
        self.reopen_if_playing();
        result
    }

    pub fn set_volume(&self, value: f32) {
        self.control
            .volume
            .store(value.clamp(0., 1.).to_bits(), Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.player.is_paused()
    }

    pub fn get_pos(&self) -> Duration {
        self.player.get_pos()
    }

    /// Number of sources in the queue, including the one playing.
    pub fn len(&self) -> usize {
        self.player.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::queue::SourcesQueueOutput;
    use std::thread;

    const RATE: u32 = 48_000;
    const MAX_STEP: f32 = 5e-3;

    struct Dc(f32);
    impl Iterator for Dc {
        type Item = f32;
        fn next(&mut self) -> Option<f32> {
            Some(self.0)
        }
    }
    impl Source for Dc {
        fn current_span_len(&self) -> Option<usize> {
            None
        }
        fn channels(&self) -> ChannelCount {
            ChannelCount::new(2).expect("non-zero")
        }
        fn sample_rate(&self) -> SampleRate {
            SampleRate::new(RATE).expect("non-zero")
        }
        fn total_duration(&self) -> Option<Duration> {
            None
        }
    }

    fn deck() -> (Deck, SourcesQueueOutput) {
        let (deck, out) = Deck::new();
        deck.append(Dc(0.5));
        (deck, out)
    }

    fn max_jump(samples: &[f32]) -> f32 {
        samples
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0., f32::max)
    }

    fn render_during(
        deck: &Deck,
        out: SourcesQueueOutput,
        command: impl FnOnce(&Deck),
    ) -> Vec<f32> {
        let done = Arc::new(AtomicBool::new(false));
        let renderer = {
            let done = Arc::clone(&done);
            thread::spawn(move || {
                let mut out = out;
                let mut rendered = Vec::new();
                while !done.load(Ordering::Relaxed) {
                    rendered.extend(out.by_ref().take(256));
                    thread::sleep(Duration::from_micros(200));
                }
                rendered.extend(out.by_ref().take(4_800));
                rendered
            })
        };
        thread::sleep(Duration::from_millis(5));
        command(deck);
        done.store(true, Ordering::Relaxed);
        renderer.join().expect("renderer thread")
    }

    #[test]
    fn volume_changes_are_ramped() {
        let (deck, mut out) = deck();
        assert!(out.by_ref().take(100).all(|s| (s - 0.5).abs() < 1e-6));

        deck.set_volume(0.);
        let ramp: Vec<f32> = out.by_ref().take(2_000).collect();
        assert!(max_jump(&ramp) < MAX_STEP, "jump {}", max_jump(&ramp));
        assert_eq!(ramp.last().copied(), Some(0.));
        // 10 ms of stereo at 48 kHz.
        let fading = ramp.iter().take_while(|s| **s > 0.).count();
        assert!((900..=1_000).contains(&fading), "{fading}");
    }

    #[test]
    fn pause_and_resume_are_continuous() {
        let (deck, out) = deck();
        let rendered = render_during(&deck, out, |d| {
            d.pause();
            assert!(d.is_paused());
            thread::sleep(Duration::from_millis(5));
            d.play();
        });
        assert!(
            max_jump(&rendered) < MAX_STEP,
            "jump {}",
            max_jump(&rendered)
        );
        assert!(rendered.contains(&0.), "never went silent");
        assert_eq!(rendered.last().copied(), Some(0.5));
    }

    #[test]
    fn clear_fades_out() {
        let (deck, out) = deck();
        let rendered = render_during(&deck, out, Deck::clear);
        assert_eq!(deck.len(), 0);
        assert!(
            max_jump(&rendered) < MAX_STEP,
            "jump {}",
            max_jump(&rendered)
        );
        assert!(rendered.iter().rev().take(4_800).all(|s| *s == 0.));
    }

    #[test]
    fn next_track_starts_at_the_deck_level() {
        let (deck, mut out) = deck();
        deck.set_volume(0.5);
        let _ = out.by_ref().take(4_800).count();
        deck.skip_one();
        deck.append(Dc(0.5));
        // No fade at a track boundary: the new track starts at the current volume.
        assert!(
            out.by_ref()
                .skip(4_800)
                .take(100)
                .all(|s| (s - 0.25).abs() < 1e-6)
        );
    }

    #[test]
    fn commands_on_a_silent_deck_do_not_wait() {
        let (deck, _out) = Deck::new();
        // Nothing is rendering this deck, so a wait would hit the timeout.
        let start = Instant::now();
        deck.clear();
        deck.pause();
        Deck::after_fade_out(&[&deck], Player::stop);
        assert!(start.elapsed() < FADE_TIMEOUT / 2, "{:?}", start.elapsed());
    }
}
