use crate::MusicState;
use crate::audio::deck::Deck;
use crate::audio::playback_handler;
use crate::backend::hw_handler::MidiHandler;
use crate::os_explorer::explorer::{list_albums, nth_album_files};
use crate::states::audio_sinks::AudioSinks;
use crate::states::button_states::ToggleStates;
use crate::states::filter_data::{
    AMBIENCE_FILTER_KNOBS, FilterChain, FilterData, MUSIC_FILTER_KNOBS, SOUND_EFFECT_FILTER_KNOBS,
};
use crate::states::knob_value_update::KnobValueUpdate;
use crate::states::visualizer::RuntimeData;
use flume::Sender;
use ramidier::enums::button::knob_ctrl::KnobCtrlKey;
use ramidier::enums::button::pads::PadKey;
use ramidier::enums::button::soft_keys::SoftKey;
use ramidier::enums::input_group::PadsAndKnobsInputGroup;
use ramidier::enums::led_light::color::LedColor;
use ramidier::enums::led_light::mode::LedMode;
use ramidier::io::input_data::MidiInputData;
use ramidier::io::output::ChannelOutput;
use std::sync::{Arc, Mutex};
use tracing::{debug, info, warn};

/// Knob position change for a single encoder tick (0.5%).
pub const KNOB_INCREMENT: f32 = 0.005;

impl ToggleStates {
    pub fn toggle_button<T: Into<u8> + Copy>(
        &mut self,
        button: Self,
        midi_out: Option<&mut ChannelOutput>,
        key: T,
        color: LedColor,
    ) {
        self.toggle(button);
        if let Some(out) = midi_out {
            change_button_status(out, self.contains(button), key.into(), color);
        }
    }
}

pub struct PadHandler;
impl MidiHandler for PadHandler {
    type Group = PadsAndKnobsInputGroup;
    type State = MusicState;

    fn refresh(
        old_data: &RuntimeData,
        tx_data: &Sender<RuntimeData>,
        audio_sinks: &AudioSinks,
    ) -> RuntimeData {
        let x = old_data.current_playlist.as_ref().map_or_else(
            || old_data.clone(),
            |playlist| RuntimeData {
                settings_data: old_data.settings_data.clone(),
                pad_labels: old_data.pad_labels.clone(),
                knob_values: old_data.knob_values.clone(),
                button_states: old_data.button_states,
                last_pad_pressed: old_data.last_pad_pressed,
                current_playlist: Some(Self::current_playlist_state(
                    playlist.clone(),
                    &audio_sinks.music_queue,
                    audio_sinks.music_loop.time_spent_in_loop(),
                )),
            },
        );
        Self::update_gui(tx_data, &x);
        x
    }
    fn listener(
        midi_out: Arc<Mutex<ChannelOutput>>,
        stamp: u64,
        msg: &MidiInputData<Self::Group>,
        state: &mut Self::State,
    ) {
        debug!("{stamp}: {msg:?}");
        if let Ok(mut out) = midi_out.lock() {
            if msg.value > 0 {
                Self::handle_input_pressed(Some(&mut *out), msg.input_group, msg.value, state);
            } else {
                Self::handle_input_released(Some(&mut *out), msg.input_group, msg.value, state);
            }
        }
        if let Ok(mut data) = state.data.lock()
            && let Ok(audio_sink) = state.audio_sinks.lock()
        {
            let x = Self::refresh(&data, &state.tx_data, &audio_sink);
            data.copy_data(x);
        }
    }
}

impl PadHandler {
    pub fn get_pad_albums_list(music_folder: &str) -> anyhow::Result<Vec<String>> {
        Ok(list_albums(music_folder)?
            .into_iter()
            .map(|album| album.label)
            .collect())
    }

    pub fn update_pad_albums_list(
        stale_data: &RuntimeData,
        tx_data: &Sender<RuntimeData>,
    ) -> anyhow::Result<RuntimeData> {
        let folder = stale_data
            .settings_data
            .lock()
            .map_or_else(|_| "music".to_string(), |x| x.music_folder.clone());
        let data = RuntimeData {
            settings_data: stale_data.settings_data.clone(),
            pad_labels: Self::get_pad_albums_list(&folder)?,
            knob_values: stale_data.knob_values.clone(),
            button_states: stale_data.button_states,
            last_pad_pressed: stale_data.last_pad_pressed,
            current_playlist: stale_data.current_playlist.clone(),
        };
        Self::update_gui(tx_data, &data);
        Ok(data)
    }

    fn toggle_state_button(
        state: &MusicState,
        midi_out: Option<&mut ChannelOutput>,
        toggle_state: ToggleStates,
        input_group: PadsAndKnobsInputGroup,
    ) {
        if let Ok(mut data) = state.data.lock() {
            data.button_states
                .toggle_button(toggle_state, midi_out, input_group, LedColor::Green);
        } else {
            warn!("Could not lock mutex for toggle button: {toggle_state:?}");
        }
    }

    pub fn handle_input_released(
        midi_out: Option<&mut ChannelOutput>,
        input_group: PadsAndKnobsInputGroup,
        _value: u8,
        _state: &MusicState,
    ) {
        match input_group {
            PadsAndKnobsInputGroup::Left
            | PadsAndKnobsInputGroup::Right
            | PadsAndKnobsInputGroup::Up
            | PadsAndKnobsInputGroup::Down => {
                if let Some(out) = midi_out {
                    change_button_status(out, false, input_group, LedColor::Green);
                }
            }
            _ => {}
        }
    }

    pub fn handle_input_pressed(
        midi_out: Option<&mut ChannelOutput>,
        input_group: PadsAndKnobsInputGroup,
        value: u8,
        state: &MusicState,
    ) {
        match input_group {
            PadsAndKnobsInputGroup::Pads(ref pad) => Self::handle_pad(*pad, state, midi_out),
            PadsAndKnobsInputGroup::Knob(index) => {
                Self::handle_knob(index, KnobValueUpdate::from(value).into(), state);
            }
            PadsAndKnobsInputGroup::ResumePause => Self::handle_resume_pause(state, midi_out),
            PadsAndKnobsInputGroup::SoftKeys(key) => Self::handle_soft_key(key, state, midi_out),
            PadsAndKnobsInputGroup::KnobCtrl(key) => {
                Self::handle_knob_ctrl(key, state, midi_out);
            }
            PadsAndKnobsInputGroup::StopAllClips => {
                Self::toggle_state_button(state, midi_out, ToggleStates::STOP_ALL, input_group);
                match state.audio_sinks.lock() {
                    Ok(audio_sinks) => {
                        if let Ok(d) = state.data.lock() {
                            if d.button_states.contains(ToggleStates::STOP_ALL) {
                                playback_handler::pause_tracks(&[
                                    &audio_sinks.music_queue,
                                    &audio_sinks.ambience_queue,
                                    &audio_sinks.sound_effect_queue,
                                ]);
                            } else {
                                if !d.button_states.contains(ToggleStates::CLIP_STOP) {
                                    playback_handler::resume_track(&audio_sinks.music_queue);
                                }
                                playback_handler::resume_track(&audio_sinks.ambience_queue);
                                playback_handler::resume_track(&audio_sinks.sound_effect_queue);
                            }
                        }
                    }

                    _ => {
                        warn!("Failed to get audio sink lock, cannot mute all songs");
                    }
                }
            }
            PadsAndKnobsInputGroup::Shift => {
                Self::toggle_state_button(state, midi_out, ToggleStates::SHIFT, input_group);
            }
            PadsAndKnobsInputGroup::Start => {
                Self::toggle_state_button(state, midi_out, ToggleStates::START, input_group);
            }
            PadsAndKnobsInputGroup::Left
            | PadsAndKnobsInputGroup::Up
            | PadsAndKnobsInputGroup::Down => {
                if let Some(out) = midi_out {
                    change_button_status(out, true, input_group, LedColor::Green);
                }
            }
            PadsAndKnobsInputGroup::Right => {
                if let Some(out) = midi_out {
                    change_button_status(out, true, input_group, LedColor::Green);
                }
                if let Ok(audio_sinks) = state.audio_sinks.lock() {
                    audio_sinks.music_queue.skip_one();
                } else {
                    warn!("Failed to get audio sink lock, cannot skip music");
                }
            }
        }
    }

    fn handle_pad(pad: PadKey, state: &MusicState, midi_out: Option<&mut ChannelOutput>) {
        let note = pad.get_index();

        let (old_pad, folder, shuffle, volume) = {
            let Ok(mut data) = state.data.lock() else {
                warn!("Failed to lock data; ignoring pad action");
                return;
            };
            let folder = data
                .settings_data
                .lock()
                .map_or_else(|_| "music".to_string(), |s| s.music_folder.clone());
            let old = data.last_pad_pressed.replace(note);
            (
                old,
                folder,
                data.button_states.contains(ToggleStates::SEND),
                if data.button_states.contains(ToggleStates::MUTE) {
                    Some(0.)
                } else {
                    data.get_music_volume()
                },
            )
        };

        let Ok((dir, paths)) = nth_album_files(&folder, note as usize) else {
            warn!("No folder associated with pad {note}");
            return;
        };
        info!("playing audio folder: {}", dir.display());
        let mut files: Vec<String> = paths
            .iter()
            .filter_map(|p| p.to_str().map(String::from))
            .collect();
        if shuffle {
            fastrand::shuffle(&mut files);
        }

        let playlist = if let Ok(sinks) = state.audio_sinks.lock() {
            let x = Self::add_playlist(
                &files,
                &sinks.music_queue,
                &state.music_filter,
                Some(&sinks.music_loop),
                volume,
            );
            sinks.music_queue.play();
            x
        } else {
            warn!("Failed to lock audio sinks; cannot play");
            return;
        };

        if let Ok(mut data) = state.data.lock() {
            data.current_playlist = playlist;
        }

        if let Some(out) = midi_out {
            let color = LedColor::try_from(note + 1).unwrap_or(LedColor::Green);
            if let Some(prev) = old_pad {
                let _ = out.set_pad_led(LedMode::On10Percent, prev, LedColor::Off);
            }
            if let Err(e) = out.set_pad_led(LedMode::On100Percent, note, color) {
                warn!("LED update failed: {e}");
            }
        }
    }

    pub fn turn_knob(index: u8, steps: i32, state: &MusicState) {
        if steps != 0 {
            Self::handle_knob(index, steps as f32, state);
        }
    }

    fn handle_knob(index: u8, delta: f32, state: &MusicState) {
        let Ok(mut data) = state.data.lock() else {
            warn!("Failed to get a lock on data. Will not handle knob action");
            return;
        };
        // While muted, knob 1 holds the volume to restore on unmute.
        if index == 1 && data.button_states.contains(ToggleStates::MUTE) {
            return;
        }

        let value = data.knob_values.entry(index).or_insert(0.0);
        *value = snap_to_tick(delta.mul_add(KNOB_INCREMENT, *value));
        let value = *value;

        match index {
            1 => set_queue_volume(state, |s| &s.music_queue, value),
            5 => set_queue_volume(state, |s| &s.ambience_queue, value),
            7 => set_queue_volume(state, |s| &s.sound_effect_queue, value),
            2..=4 => Self::apply_music_filter(state, &data),
            6 => apply_filter(
                &state.ambience_filter,
                FilterChain::from_knobs(&data.knob_values, AMBIENCE_FILTER_KNOBS),
            ),
            8 => apply_filter(
                &state.sound_effect_filter,
                FilterChain::from_knobs(&data.knob_values, SOUND_EFFECT_FILTER_KNOBS),
            ),
            _ => {}
        }
    }

    fn apply_music_filter(state: &MusicState, data: &RuntimeData) {
        let chain = FilterChain::from_knobs(&data.knob_values, MUSIC_FILTER_KNOBS);
        let chain = if data.button_states.contains(ToggleStates::FILTER) {
            chain.muffled()
        } else {
            chain
        };
        apply_filter(&state.music_filter, chain);
    }

    fn handle_resume_pause(state: &MusicState, midi_out: Option<&mut ChannelOutput>) {
        if let Ok(mut data) = state.data.lock() {
            data.button_states.toggle_button(
                ToggleStates::FILTER,
                midi_out,
                PadsAndKnobsInputGroup::ResumePause,
                LedColor::Green,
            );

            // Muffle toggle: forces a low-pass on top of the knob settings.
            Self::apply_music_filter(state, &data);
        }
    }

    fn toggle_loop(state: &MusicState, midi_out: Option<&mut ChannelOutput>) {
        let Ok(mut data) = state.data.lock() else {
            warn!("Failed to get data lock, cannot toggle loop");
            return;
        };
        data.button_states.toggle_button(
            ToggleStates::SELECT,
            midi_out,
            SoftKey::Select,
            LedColor::Green,
        );
        let enabled = data.button_states.contains(ToggleStates::SELECT);
        if let Ok(sinks) = state.audio_sinks.lock() {
            sinks.music_loop.set_enabled(enabled);
        } else {
            warn!("Failed to get audio sink lock, cannot toggle loop");
        }
    }

    fn handle_soft_key(key: SoftKey, state: &MusicState, midi_out: Option<&mut ChannelOutput>) {
        match key {
            SoftKey::Mute => {
                if let Ok(mut data) = state.data.lock() {
                    data.button_states.toggle_button(
                        ToggleStates::from(key),
                        midi_out,
                        key,
                        LedColor::Green,
                    );
                    match state.audio_sinks.lock() {
                        Ok(audio_sinks) => {
                            if data.button_states.contains(ToggleStates::MUTE) {
                                playback_handler::change_volume(&audio_sinks.music_queue, 0.);
                            } else {
                                playback_handler::change_volume(
                                    &audio_sinks.music_queue,
                                    *data.knob_values.get(&1u8).unwrap_or(&0f32),
                                );
                            }
                        }
                        _ => {
                            warn!("Failed to get audio sink lock, cannot mute song");
                        }
                    }
                } else {
                    warn!("Failed to get data lock, cannot handle mute press");
                }
            }
            SoftKey::ClipStop => {
                if let Ok(mut data) = state.data.lock() {
                    data.button_states.toggle_button(
                        ToggleStates::from(key),
                        midi_out,
                        key,
                        LedColor::Green,
                    );
                }
                if let Ok(audio_sinks) = state.audio_sinks.lock() {
                    if let Ok(d) = state.data.lock() {
                        if d.button_states.contains(ToggleStates::CLIP_STOP) {
                            playback_handler::pause_track(&audio_sinks.music_queue);
                        } else if !d.button_states.contains(ToggleStates::STOP_ALL) {
                            playback_handler::resume_track(&audio_sinks.music_queue);
                        }
                    }
                } else {
                    warn!("Failed to get audio sink lock, cannot mute song");
                }
            }
            SoftKey::Solo => {
                if let Ok(mut data) = state.data.lock() {
                    data.button_states.toggle_button(
                        ToggleStates::from(key),
                        midi_out,
                        key,
                        LedColor::Green,
                    );
                    match state.audio_sinks.lock() {
                        Ok(audio_sinks) => {
                            if data.button_states.is_toggled(ToggleStates::SOLO) {
                                playback_handler::stop_tracks(&[
                                    &audio_sinks.sound_effect_queue,
                                    &audio_sinks.ambience_queue,
                                ]);
                            } else {
                                playback_handler::resume_track(&audio_sinks.sound_effect_queue);
                                playback_handler::resume_track(&audio_sinks.ambience_queue);
                            }
                        }
                        _ => {
                            warn!("Failed to get audio sink lock, cannot mute song");
                        }
                    }
                } else {
                    warn!("Failed to get audio sink lock, cannot mute song");
                }
            }
            SoftKey::Select => Self::toggle_loop(state, midi_out),
            SoftKey::RecArm => {
                if let Ok(mut data) = state.data.lock() {
                    data.button_states.toggle_button(
                        ToggleStates::from(key),
                        midi_out,
                        key,
                        LedColor::Green,
                    );
                } else {
                    warn!("Failed to get data lock, cannot handle soft key press");
                }
            }
        }
    }

    fn handle_knob_ctrl(
        key: KnobCtrlKey,
        state: &MusicState,
        midi_out: Option<&mut ChannelOutput>,
    ) {
        if let Ok(mut data) = state.data.lock() {
            data.button_states.toggle_button(
                ToggleStates::from(key),
                midi_out,
                key,
                LedColor::Green,
            );
        }
    }
}

fn set_queue_volume(
    state: &MusicState,
    queue_selector: impl FnOnce(&AudioSinks) -> &Deck,
    knob: f32,
) {
    if let Ok(audio_sinks) = state.audio_sinks.lock() {
        playback_handler::change_volume(queue_selector(&audio_sinks), knob);
    } else {
        warn!("Failed to get audio sink lock, could not change volume");
    }
}

fn apply_filter(filter: &Arc<Mutex<FilterData>>, chain: FilterChain) {
    if let Ok(f) = filter.lock() {
        f.set(chain);
    } else {
        warn!("Failed to update filter: cannot acquire lock on filter");
    }
}

fn snap_to_tick(value: f32) -> f32 {
    (value.clamp(0.0, 1.0) / KNOB_INCREMENT).round() * KNOB_INCREMENT
}

fn change_button_status<T>(
    midi_out: &mut ChannelOutput,
    next_state: bool,
    button_index: T,
    color: LedColor,
) where
    T: Into<u8>,
{
    let _ = midi_out.set_pad_led(
        LedMode::On100Percent,
        button_index,
        if next_state { color } else { LedColor::Off },
    );
}
