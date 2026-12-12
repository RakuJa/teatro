use crate::audio::deck::Deck;
use crate::audio::looping_source::LoopControl;

pub struct AudioSinks {
    pub music_queue: Deck,
    pub music_loop: LoopControl,
    pub ambience_queue: Deck,
    pub sound_effect_queue: Deck,
}
