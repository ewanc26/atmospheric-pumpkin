//! The Jetstream subscription behind Relay Wind (#184).
//!
//! This is the only relay code that opens a socket, and the worker is the only
//! caller. The subscription is receive-only: no application message is sent,
//! no cursor is stored or replayed, and a reconnect starts from the live tail.
//! Each completed one-minute window is reduced to a band and sent on the
//! channel. While the relay is silent or unreachable, empty windows still close,
//! so the band decays to calm instead of holding the last value.

use super::{event, reduce::Reducer, window::WindowCounter};
use crate::Config;
use crate::weather::intensity::Intensity;
use futures_util::{SinkExt, StreamExt};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::UnboundedSender;
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// The default Jetstream subscribe endpoint. Only this path is used.
pub const DEFAULT_URL: &str = "wss://jetstream2.us-east.bsky.network/subscribe";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MIN_BACKOFF: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
const TICK: Duration = Duration::from_secs(1);

/// Decides whether Relay Wind runs and, if so, which endpoint it uses. `None`
/// means no socket is ever opened. An enabled but malformed URL is an error.
pub fn plan(config: &Config) -> Result<Option<String>, String> {
    if !config.relay_wind_enabled {
        return Ok(None);
    }
    let url = config.relay_wind_url.trim();
    let scheme_ok = url.starts_with("wss://") || url.starts_with("ws://");
    let has_host = url
        .split_once("://")
        .is_some_and(|(_, rest)| !rest.is_empty() && !rest.starts_with('/'));
    if !scheme_ok || !has_host || url.chars().any(char::is_whitespace) {
        return Err("relay_wind_url must be a ws:// or wss:// URL".into());
    }
    Ok(Some(url.to_string()))
}

/// Counting and reduction state. It holds counts and the last raw band only.
#[derive(Default)]
struct Pulse {
    counter: WindowCounter,
    reducer: Reducer,
}

impl Pulse {
    /// Turns closed windows into bands and sends them. `false` once the
    /// worker has stopped listening.
    fn publish(
        &mut self,
        closed: Vec<crate::weather::activity::WindowActivity>,
        bands: &UnboundedSender<Intensity>,
    ) -> bool {
        closed
            .iter()
            .all(|window| bands.send(self.reducer.push(window)).is_ok())
    }
}

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_micros()).ok())
        .unwrap_or(0)
}

/// Runs until the worker drops its receiver. Connects, reads, and reconnects
/// with exponential backoff; while disconnected it keeps closing empty windows.
pub async fn run(url: String, bands: UnboundedSender<Intensity>) {
    let mut pulse = Pulse::default();
    let mut backoff = MIN_BACKOFF;
    loop {
        let connected = tokio::time::timeout(CONNECT_TIMEOUT, connect_async(&url)).await;
        if let Ok(Ok((mut socket, _))) = connected {
            backoff = MIN_BACKOFF;
            if !pump(&mut socket, &mut pulse, &bands).await {
                return;
            }
        }
        if !idle(&mut pulse, &bands, backoff).await {
            return;
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Reads one connection until it ends. Returns `false` when the worker is gone.
async fn pump<S>(socket: &mut S, pulse: &mut Pulse, bands: &UnboundedSender<Intensity>) -> bool
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error>
        + Unpin,
{
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            message = socket.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(classified) = event::classify(text.as_str()) {
                        let closed =
                            pulse.counter.record(classified.kind, classified.did, now_micros());
                        if !pulse.publish(closed, bands) {
                            return false;
                        }
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return true,
            },
            _ = tick.tick() => {
                let closed = pulse.counter.advance(now_micros());
                if !pulse.publish(closed, bands) {
                    return false;
                }
                // Flushes any queued pong so the relay does not time us out.
                if socket.flush().await.is_err() {
                    return true;
                }
            }
        }
    }
}

/// Waits out a backoff period while still closing empty windows. Returns
/// `false` when the worker is gone.
async fn idle(pulse: &mut Pulse, bands: &UnboundedSender<Intensity>, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        tokio::time::sleep(remaining.min(TICK)).await;
        let closed = pulse.counter.advance(now_micros());
        if !pulse.publish(closed, bands) {
            return false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_relay_plans_no_connection() {
        let config = Config {
            relay_wind_enabled: false,
            relay_wind_url: "not a url at all".into(),
            ..Config::default()
        };
        assert_eq!(plan(&config), Ok(None));
    }

    #[test]
    fn default_config_is_off_and_uses_the_subscribe_path() {
        let config = Config::default();
        assert!(!config.relay_wind_enabled);
        assert_eq!(config.relay_wind_url, DEFAULT_URL);
        assert_eq!(plan(&config), Ok(None));
    }

    #[test]
    fn enabled_relay_plans_the_configured_url() {
        let config = Config {
            relay_wind_enabled: true,
            ..Config::default()
        };
        assert_eq!(plan(&config), Ok(Some(DEFAULT_URL.to_string())));
    }

    #[test]
    fn enabled_relay_rejects_non_websocket_urls() {
        for url in [
            "",
            "https://example.test/subscribe",
            "wss://",
            "wss:///x",
            "wss://a b",
        ] {
            let config = Config {
                relay_wind_enabled: true,
                relay_wind_url: url.into(),
                ..Config::default()
            };
            assert!(plan(&config).is_err(), "accepted {url:?}");
        }
    }
}
