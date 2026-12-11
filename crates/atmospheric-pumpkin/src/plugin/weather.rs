//! Relay Wind in-world effects (#184).
//!
//! The worker turns community activity into a smoothed Calm/Breeze/Gale band
//! and emits it as `RelayWind`. This module is the game-side consumer: each
//! band sets the player's client weather and adds a bounded ambient burst.
//! Nothing here talks to the bridge or keeps state; a missing or unknown band
//! is ignored so an older worker cannot disrupt the game.

use pumpkin_plugin_api::logging::{LogLevel, log};
use pumpkin_plugin_api::particles::Particle;
use pumpkin_plugin_api::player::{ClientGameEvent, Sound, SoundCategory};
use pumpkin_plugin_api::{Player, Server};
use serde_json::Value;

use crate::bridge::field_str;

/// Drizzle shown for a `Breeze` band. The client fades toward this level, so
/// even a quiet network has a visible pulse.
const BREEZE_RAIN_LEVEL: f32 = 0.35;
/// Full rain shown for a `Gale` band.
const GALE_RAIN_LEVEL: f32 = 1.0;
/// Radius used for the ambient particle drift, in blocks.
const PARTICLE_OFFSET: f64 = 3.0;

/// One Relay Wind band. Kept local so the plugin does not depend on the
/// worker's AT Protocol types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Band {
    Calm,
    Breeze,
    Gale,
}

impl Band {
    /// Parse the worker's snake_case wire name. Unknown text is ignored.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "calm" => Some(Self::Calm),
            "breeze" => Some(Self::Breeze),
            "gale" => Some(Self::Gale),
            _ => None,
        }
    }
}

/// Apply a `RelayWind` event to every online player.
pub fn apply(event: &Value, server: &Server) {
    let Some(text) = field_str(event, "RelayWind", "intensity") else {
        return;
    };
    let Some(band) = Band::parse(text) else {
        return;
    };
    let players = server.get_all_players();
    let message = format!("Relay Wind: {text} -> {} player(s)", players.len());
    log(LogLevel::Info, &message);
    for player in &players {
        apply_to_player(player, band);
    }
}

fn apply_to_player(player: &Player, band: Band) {
    match band {
        Band::Calm => {
            if let Some(java) = player.as_java() {
                java.send_game_event(ClientGameEvent::EndRaining, 0.0);
                java.send_game_event(ClientGameEvent::RainLevelChange, 0.0);
            }
        }
        Band::Breeze => {
            if let Some(java) = player.as_java() {
                java.send_game_event(ClientGameEvent::BeginRaining, 0.0);
                java.send_game_event(ClientGameEvent::RainLevelChange, BREEZE_RAIN_LEVEL);
            }
            ambient(
                player,
                Particle::CherryLeaves,
                Sound::BlockAmethystBlockChime,
                0.35,
            );
        }
        Band::Gale => {
            if let Some(java) = player.as_java() {
                java.send_game_event(ClientGameEvent::BeginRaining, 0.0);
                java.send_game_event(ClientGameEvent::RainLevelChange, GALE_RAIN_LEVEL);
            }
            ambient(player, Particle::Rain, Sound::WeatherRain, 0.7);
        }
    }
}

fn ambient(player: &Player, particle: Particle, sound: Sound, volume: f32) {
    let (x, y, z) = player.get_position();
    player.spawn_particles(
        particle,
        (x, y + 1.0, z),
        10,
        (PARTICLE_OFFSET, 2.0, PARTICLE_OFFSET),
        0.05,
    );
    player.play_sound(sound, SoundCategory::Ambient, volume, 1.0);
}

#[cfg(test)]
mod tests {
    use super::Band;

    #[test]
    fn parses_the_worker_wire_names() {
        assert_eq!(Band::parse("calm"), Some(Band::Calm));
        assert_eq!(Band::parse("breeze"), Some(Band::Breeze));
        assert_eq!(Band::parse("gale"), Some(Band::Gale));
    }

    #[test]
    fn ignores_unknown_or_mis_cased_bands() {
        for text in ["", "Calm", "storm", "gale ", "\0"] {
            assert_eq!(Band::parse(text), None, "accepted {text:?}");
        }
    }
}
