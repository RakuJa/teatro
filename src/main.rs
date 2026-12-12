mod audio;
mod backend;
#[cfg(feature = "gui")]
mod gui;
mod os_explorer;
mod states;

use crate::audio::audio_controller::AudioController;
use crate::audio::deck::Deck;
use crate::audio::looping_source::LoopControl;
use crate::audio::output::Output;
use crate::audio::output::engine::Engine;
use crate::audio::playback_handler;
use crate::backend::audio::local::LocalBackend;
use crate::backend::listener_initializer::{prepare_midi_channels, run};
use crate::backend::pad_handler::PadHandler;
use crate::gui::initializer::gui_initializer;
use crate::states::audio_sinks::AudioSinks;
use crate::states::filter_data::FilterData;
use crate::states::music_state::MusicState;
use crate::states::settings_data::SettingsData;
use crate::states::sound_state::SoundState;
use crate::states::visualizer::RuntimeData;
use dotenvy::dotenv;
use egui_tracing::tracing::collector::EventCollector;
use egui_tracing::tracing_subscriber;
use egui_tracing::tracing_subscriber::filter::LevelFilter;
use egui_tracing::tracing_subscriber::layer::{Layer, SubscriberExt};
use egui_tracing::tracing_subscriber::util::SubscriberInitExt;
use flume::Sender;
use gui::comms::command::CommsCommand;
use ramidier::io::input::InputChannel;
use ramidier::io::output::ChannelOutput;
use rodio::MixerDeviceSink;
use std::env;
use std::sync::{Arc, Mutex, PoisonError};
use tracing::Level;
use tracing::{info, warn};

#[derive(Clone)]
pub struct MidiOutputChannels {
    pub midi_out: Arc<Mutex<ChannelOutput>>,
    pub keyboard_midi_out: Arc<Mutex<ChannelOutput>>,
}

pub struct MidiInputChannels {
    pub midi_in_keyboard: InputChannel,
    pub midi_in_pad: InputChannel,
}

const MAX_LOG_EVENTS: usize = 5_000;

fn init_tracing() -> EventCollector {
    let event_collector = EventCollector::default()
        .with_max_events(Some(MAX_LOG_EVENTS))
        .with_max_level(Level::INFO);
    tracing_subscriber::registry()
        .with(event_collector.clone().with_filter(LevelFilter::INFO))
        .init();
    event_collector
}

fn main() {
    dotenv().ok();

    let event_collector = init_tracing();

    let config_path = env::var("CONFIG_PATH").unwrap_or_else(|_| "config.yml".to_string());

    let settings_data = SettingsData::load_from_config(&config_path).unwrap_or_default();
    let pad_labels =
        PadHandler::get_pad_albums_list(&settings_data.music_folder).unwrap_or_else(|e| {
            warn!("Could not load pads, music path is not readable: {e}");
            vec![]
        });
    let settings = Arc::new(Mutex::new(settings_data));
    let _watchdog_settings = settings.clone();

    #[cfg(feature = "gui")]
    let watchdog_settings = settings.clone();

    let audio_settings = settings.clone();

    let backend_data = RuntimeData::builder()
        .settings_data(settings)
        .pad_labels(pad_labels)
        .build();

    let hw_data = Arc::new(Mutex::new(backend_data.clone()));
    let (tx_data, rx_data) = flume::unbounded::<RuntimeData>();
    let (gui_command_tx, gui_command_rx) = flume::unbounded::<CommsCommand>();
    let (watchgod_tx, watchdog_rx) = flume::unbounded::<CommsCommand>();

    // The device sink must stay alive for the whole run, otherwise audio stops.
    let (_stream_handle, states) = init_audio(&audio_settings, hw_data, &tx_data);

    cfg_if::cfg_if! {
        if #[cfg(all(feature = "midi", not(feature = "gui")))] {
            if let Ok(midi_channels) = prepare_midi_channels() {
                if let Err(err) = run(&states.0, &states.1, midi_channels.0, midi_channels.1) {
                    eprintln!("MIDI Error: {err}");
                };
            };
        } else if #[cfg(all(feature = "midi", feature = "gui"))]{
            let m_state = states.0.clone();
            let s_state = states.1.clone();
            let midi_out_channels = if let Ok((in_channels, out_channels)) = prepare_midi_channels() {
                let inner_out_channels = out_channels.clone();
                std::thread::spawn(move || {
                    if let Err(err) = run(&m_state, &s_state, in_channels, inner_out_channels) {
                        eprintln!("MIDI Error: {err}");
                    }
                });
                Some(out_channels)
            } else {
                warn!("Could not create midi channels, change ports or connect the midi keyboard");
                None
            };
        } else {
            let midi_out_channels = None;
        }
    }

    #[cfg(feature = "gui")]
    {
        use crate::gui::comms::to_backend_from_gui::handle_gui_command_and_relay_them_to_backend;
        use crate::gui::comms::watchdog_handler::handle_watchdog;

        let music_state = states.0;
        let sound_state = states.1;
        let m_state_watchdog = music_state.clone();

        let gui_tx_data = tx_data.clone();
        let watchdog_tx_data = tx_data;

        let sync_tx_command = gui_command_tx.clone();

        let gui_settings = watchdog_settings.clone();

        std::thread::spawn(move || {
            handle_gui_command_and_relay_them_to_backend(
                &gui_command_rx,
                &sync_tx_command,
                &gui_tx_data,
                &music_state,
                &sound_state,
                midi_out_channels.as_ref(),
            );
        });

        std::thread::spawn(move || {
            handle_watchdog(
                &watchdog_settings,
                &watchdog_rx,
                &watchdog_tx_data,
                &m_state_watchdog,
            );
        });

        gui_initializer(
            backend_data,
            gui_settings,
            gui_command_tx,
            rx_data,
            watchgod_tx,
            event_collector,
        )
        .expect("Application did not complete run correctly");
    }
}

/// Opens the audio device, installs the global `AudioController` and builds the audio states.
fn init_audio(
    settings: &Mutex<SettingsData>,
    hw_data: Arc<Mutex<RuntimeData>>,
    tx_data: &Sender<RuntimeData>,
) -> (MixerDeviceSink, (MusicState, SoundState)) {
    let stream_handle = rodio::DeviceSinkBuilder::open_default_sink()
        .expect("Audio stream should be writable and readable");

    let device_rate = stream_handle.config().sample_rate();
    info!(
        "Audio device opened at {device_rate} Hz, {} channels",
        stream_handle.config().channel_count()
    );
    let engine = Engine::with_rate(device_rate);

    let music_queue = Deck::connect(engine.mixer());
    let ambience_queue = Deck::connect(engine.mixer());
    let sound_effect_queue = Deck::connect(engine.mixer());
    if let Ok(data) = hw_data.lock() {
        for (deck, knob) in [
            (&music_queue, data.get_music_volume()),
            (&ambience_queue, data.get_ambience_volume()),
            (&sound_effect_queue, data.get_sound_effect_volume()),
        ] {
            if let Some(knob) = knob {
                playback_handler::change_volume(deck, knob);
            }
        }
    }

    let output = Output::new(&engine).with(LocalBackend::new(&engine, stream_handle.mixer()));
    let audio = AudioController::install(engine, output);
    audio.apply(&settings.lock().unwrap_or_else(PoisonError::into_inner));

    let states = prepare_audio_states(
        music_queue,
        ambience_queue,
        sound_effect_queue,
        hw_data,
        tx_data,
    );
    (stream_handle, states)
}

fn prepare_audio_states(
    music_queue: Deck,
    ambience_queue: Deck,
    sound_effect_queue: Deck,
    data: Arc<Mutex<RuntimeData>>,
    tx_data: &Sender<RuntimeData>,
) -> (MusicState, SoundState) {
    let audio_sinks = Arc::new(Mutex::new(AudioSinks {
        music_queue,
        music_loop: LoopControl::default(),
        ambience_queue,
        sound_effect_queue,
    }));

    let music_filter_data = Arc::new(Mutex::new(FilterData::new()));
    let ambience_filter = Arc::new(Mutex::new(FilterData::new()));
    let sound_effect_filter = Arc::new(Mutex::new(FilterData::new()));

    (
        MusicState {
            audio_sinks: audio_sinks.clone(),
            music_filter: music_filter_data,
            ambience_filter: ambience_filter.clone(),
            tx_data: tx_data.clone(),
            data: data.clone(),
            sound_effect_filter: sound_effect_filter.clone(),
        },
        SoundState {
            data,
            audio_sinks,
            ambience_filter,
            sound_effect_filter,
        },
    )
}
