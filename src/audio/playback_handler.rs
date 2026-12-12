use crate::FilterData;
use crate::audio::audio_controller::AudioController;
use crate::audio::audio_filter::FilteredSource;
use crate::audio::deck::Deck;
use crate::audio::looping_source::{LoopControl, LoopingSource};
use crate::audio::output::engine::Engine;
use crate::audio::resampler::Resampled;
use crate::backend::errors::PlaybackError;
use crate::states::playlist_data::Track;
use rodio::Source;
use std::time::Duration;
use tracing::warn;

/// How much margin before the end when seeking
const END_MARGIN: Duration = Duration::from_millis(250);

/// Seeks the current track to an absolute position. `track_length` is used to ensure that
/// We are not seeking after the song.
pub fn seek_to(
    sink: &Deck,
    position: Duration,
    track_length: Duration,
) -> Result<(), PlaybackError> {
    let target = position.min(track_length.saturating_sub(END_MARGIN));
    sink.try_seek(target).map_err(PlaybackError::Seek)
}

/// Seeks to a fraction (0.0..=1.0) representing a percentage of the track instead of an absolute position
pub fn seek_to_fraction(sink: &Deck, fraction: f32, total: Duration) -> Result<(), PlaybackError> {
    let fraction = if fraction.is_finite() {
        fraction.clamp(0., 1.)
    } else {
        0.
    };
    seek_to(sink, total.mul_f32(fraction), total)
}

/// Maps a volume knob position (`[0, 1]`) to a linear gain.
///
/// Loudness is perceived logarithmically, so a linear knob crams all the useful
/// range into its bottom fifth. A cubic curve (as used by `PulseAudio`'s sliders)
/// spreads it out: 50% is -18 dB, 25% is -36 dB, and 0 is true silence.
pub fn knob_to_gain(knob: f32) -> f32 {
    let k = if knob.is_finite() {
        knob.clamp(0., 1.)
    } else {
        0.
    };
    k * k * k
}

/// Inverse of [`knob_to_gain`].
pub fn gain_to_knob(gain: f32) -> f32 {
    if gain.is_finite() {
        gain.clamp(0., 1.).cbrt()
    } else {
        0.
    }
}

/// Sets the volume from a knob position, see [`knob_to_gain`].
pub fn change_volume(sink: &Deck, knob: f32) {
    sink.set_volume(knob_to_gain(knob));
}

/// Decodes `path` and appends it to the sink's queue.
///
/// the track is wrapped in a `FilteredSource`. if the
/// filter lock can't be taken, the track is queued unfiltered.
///
/// With `looping`, the track repeats while that control is enabled.
///
/// This does not start playback.
pub fn enqueue(
    sink: &Deck,
    path: &str,
    filter: Option<&FilterData>,
    looping: Option<&LoopControl>,
) -> Result<Track, PlaybackError> {
    let file = std::fs::File::open(path).map_err(|source| PlaybackError::Open {
        path: path.to_owned(),
        source,
    })?;
    let source = rodio::Decoder::try_from(file).map_err(|source| PlaybackError::Decode {
        path: path.to_owned(),
        source,
    })?;
    let track_length = source.total_duration();
    match looping {
        Some(control) => append_filtered(
            sink,
            LoopingSource::new(source, path.to_owned(), control.clone()),
            filter,
        ),
        None => append_filtered(sink, source, filter),
    }

    Ok(Track::builder()
        .maybe_track_length(track_length)
        .file_path(path)
        .build())
}

fn append_filtered<S>(sink: &Deck, source: S, filter: Option<&FilterData>)
where
    S: Source<Item = f32> + Send + 'static,
{
    match filter {
        Some(f) => append_resampled(sink, FilteredSource::new(source, f.clone())),
        None => append_resampled(sink, source),
    }
}

/// Without an installed controller the mix format is unknown and
/// the source is handed to rodio as is.
fn append_resampled<S>(sink: &Deck, source: S)
where
    S: Source<Item = f32> + Send + 'static,
{
    match AudioController::global() {
        Some(audio) => sink.append(Resampled::new(
            source,
            audio.engine().sample_rate(),
            Engine::channels(),
        )),
        None => sink.append(source),
    }
}

pub fn current_track_index(sink: &Deck, total: usize) -> usize {
    total.saturating_sub(remaining_tracks(sink))
}

/// Jumps to `target` in the playlist, forwards or backwards.
///
/// A `Deck` queue only moves forward, so this clears it and re-queues `tracks`.
pub fn go_to_track(
    sink: &Deck,
    tracks: &[Track],
    target_idx: usize,
    filter: Option<&FilterData>,
    looping: Option<&LoopControl>,
) -> Result<(), PlaybackError> {
    if target_idx >= tracks.len() {
        return Err(PlaybackError::TrackOutOfRange {
            index: target_idx,
            len: tracks.len(),
        });
    }

    let was_paused = sink.is_paused();
    sink.clear();

    for track in &tracks[target_idx..] {
        if let Err(e) = enqueue(sink, &track.file_path, filter, looping) {
            warn!("Skipping {}: {e}", track.file_path);
        }
    }

    if !was_paused {
        sink.play();
    }
    Ok(())
}

/// Stops several decks, fading them out together rather than one after another.
pub fn stop_tracks(sinks: &[&Deck]) {
    Deck::after_fade_out(sinks, rodio::Player::stop);
}

pub fn pause_track(sink: &Deck) {
    sink.pause();
}

/// Pauses several decks, fading them out together rather than one after another.
pub fn pause_tracks(sinks: &[&Deck]) {
    Deck::after_fade_out(sinks, rodio::Player::pause);
}

pub fn resume_track(sink: &Deck) {
    sink.play();
}

/// Number of sources still in the queue (including the one playing).
pub fn remaining_tracks(sink: &Deck) -> usize {
    sink.len()
}

pub fn track_elapsed_time(sink: &Deck, looped: Duration) -> Duration {
    sink.get_pos().saturating_sub(looped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db(gain: f32) -> f32 {
        20. * gain.log10()
    }

    #[test]
    fn volume_curve_is_perceptual() {
        assert_eq!(knob_to_gain(0.), 0.);
        assert!((knob_to_gain(1.) - 1.).abs() < 1e-6);
        assert!((db(knob_to_gain(0.5)) + 18.06).abs() < 0.05);
        assert!((db(knob_to_gain(0.25)) + 36.12).abs() < 0.05);
        // Out of range and NaN are safe.
        assert!((knob_to_gain(2.) - 1.).abs() < 1e-6);
        assert_eq!(knob_to_gain(-1.), 0.);
        assert_eq!(knob_to_gain(f32::NAN), 0.);
    }

    #[test]
    fn gain_to_knob_inverts_the_curve() {
        for knob in [0., 0.1, 0.465, 0.5, 0.9, 1.] {
            assert!(
                (gain_to_knob(knob_to_gain(knob)) - knob).abs() < 1e-5,
                "{knob}"
            );
        }
    }
}
