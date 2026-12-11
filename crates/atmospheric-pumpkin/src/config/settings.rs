//! The plugin's settings file, `config.json` in its Pumpkin data folder.
//!
//! The file only tells the plugin where the loopback worker is and which
//! hooks to arm. Every AT Protocol credential stays with the worker; the only
//! secret here is the bearer token the bridge requires on every call.

use serde::{Deserialize, Serialize};

use super::endpoint::Endpoint;

/// The settings file name inside the plugin data folder.
pub const FILE_NAME: &str = "config.json";

/// The bridge's default loopback command endpoint.
pub const DEFAULT_WORKER_URL: &str = "http://127.0.0.1:8788/command";

/// What the chat hook mirrors to the worker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatMirror {
    /// No chat leaves the server (the default).
    #[default]
    Off,
    /// `ColibriNotice { text: "<name>: <message>" }`: the worker relays the
    /// line into the bridged Colibri channel as the server account, and
    /// ignores it when the bridge or server notices are off.
    Notice,
    /// `PostChat { automatic: true }`: the worker publishes an
    /// `at.atpcraft.player.chat` record **in its own logged-in account** for
    /// every player's message. Only sensible on a single-operator server.
    Record,
}

/// The parsed settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The worker's command endpoint; must be plain HTTP to loopback.
    pub worker_url: String,
    /// Required bearer token matching `ATMOSPHERIC_BRIDGE_TOKEN`.
    pub worker_token: Option<String>,
    /// Ask the worker for a join-gate decision on every login (fail closed).
    pub join_gate: bool,
    /// Canonical UUID of the single player allowed to write through the
    /// worker's one account. `None` disables every player-originated write to
    /// that account, including the chat mirror and death/achievement posts.
    pub operator_uuid: Option<String>,
    /// What the chat hook mirrors.
    pub chat_mirror: ChatMirror,
    /// How often the notification digest refreshes, in seconds; `0` is off.
    pub digest_seconds: u64,
    /// How often the scheduler re-evaluates online players' labeler triggers,
    /// in seconds; `0` is off. Joins and leaves still trigger immediately.
    pub labeler_sweep_seconds: u64,
    /// TCP connect timeout for each worker request, in milliseconds.
    pub connect_timeout_ms: u64,
    /// First-byte and between-bytes timeout for each worker response, in
    /// milliseconds. Bounds how long a login waits on a stuck worker.
    pub response_timeout_ms: u64,
    /// Development only. Send the result of a command typed at the server
    /// console to the server log, with capability URLs withheld. Off by
    /// default; players always receive their own results in chat.
    pub dev_console: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            worker_url: DEFAULT_WORKER_URL.into(),
            worker_token: None,
            join_gate: false,
            operator_uuid: None,
            chat_mirror: ChatMirror::Off,
            digest_seconds: 60,
            labeler_sweep_seconds: 60,
            connect_timeout_ms: 1_000,
            response_timeout_ms: 5_000,
            dev_console: false,
        }
    }
}

/// Settings that passed validation, with the worker URL already parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    pub settings: Settings,
    pub endpoint: Endpoint,
}

impl Settings {
    /// Parse the settings file text. Missing fields take their defaults.
    pub fn parse(text: &str) -> Result<Loaded, String> {
        let settings: Self =
            serde_json::from_str(text).map_err(|error| format!("{FILE_NAME}: {error}"))?;
        settings.validate()
    }

    /// Validate the URL and the timeouts.
    pub fn validate(mut self) -> Result<Loaded, String> {
        let endpoint = Endpoint::parse(&self.worker_url)?;
        if self.connect_timeout_ms == 0 || self.response_timeout_ms == 0 {
            return Err("connect_timeout_ms and response_timeout_ms must be positive".into());
        }
        let token = self
            .worker_token
            .as_deref()
            .ok_or_else(|| "worker_token is required by the bridge".to_string())?;
        if token.trim().is_empty() {
            return Err("worker_token must not be empty".into());
        }
        if token.bytes().any(|b| b.is_ascii_control()) {
            return Err("worker_token must not contain control characters".into());
        }
        if let Some(id) = self.operator_uuid.as_deref() {
            self.operator_uuid =
                Some(canonical_uuid(id).ok_or_else(|| {
                    "operator_uuid must be a canonical hyphenated UUID".to_string()
                })?);
        }
        Ok(Loaded {
            settings: self,
            endpoint,
        })
    }

    /// The default file written on first load.
    pub fn default_file() -> String {
        let mut text = serde_json::to_string_pretty(&Self::default()).unwrap_or_default();
        text.push('\n');
        text
    }

    /// Whether the join gate must stay armed although the file failed
    /// validation: when the JSON itself is unreadable (the plugin cannot tell
    /// whether the gate was wanted) or it asks for `"join_gate": true`. A
    /// broken file never silently opens a gated server.
    pub fn gate_armed_despite_error(text: &str) -> bool {
        serde_json::from_str::<serde_json::Value>(text).map_or(true, |value| {
            value.get("join_gate").and_then(serde_json::Value::as_bool) == Some(true)
        })
    }
}

/// Normalise a hyphenated UUID to the lowercase form Pumpkin's player API
/// returns, without calling a WIT import from the settings parser. A malformed
/// value is refused: it must never fall back to a permission-only operator
/// check.
fn canonical_uuid(text: &str) -> Option<String> {
    let text = text.trim();
    let parts: Vec<&str> = text.split('-').collect();
    let widths = [8, 4, 4, 4, 12];
    if parts.len() != widths.len()
        || parts.iter().zip(widths).any(|(part, width)| {
            part.len() != width || !part.bytes().all(|b| b.is_ascii_hexdigit())
        })
    {
        return None;
    }
    Some(text.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_console_is_off_by_default_and_opt_in() {
        assert!(!Settings::default().dev_console);
        let loaded =
            Settings::parse(r#"{"worker_token":"t","dev_console":true}"#).expect("valid settings");
        assert!(loaded.settings.dev_console);
    }

    #[test]
    fn default_file_asks_the_operator_for_a_token() {
        let error = Settings::parse(&Settings::default_file()).unwrap_err();
        assert!(error.contains("worker_token"), "{error}");
    }

    #[test]
    fn partial_file_takes_defaults() {
        let loaded = Settings::parse(
            r#"{"worker_url":"http://127.0.0.1:9000/v1/command","join_gate":true,"chat_mirror":"notice","worker_token":"abc"}"#,
        )
        .unwrap();
        assert!(loaded.settings.join_gate);
        assert_eq!(loaded.settings.chat_mirror, ChatMirror::Notice);
        assert_eq!(loaded.settings.worker_token.as_deref(), Some("abc"));
        assert_eq!(loaded.settings.operator_uuid, None);
        assert_eq!(loaded.settings.digest_seconds, 60);
        assert_eq!(loaded.settings.labeler_sweep_seconds, 60);
        assert_eq!(loaded.endpoint.base_path, "/v1");
    }

    #[test]
    fn operator_uuid_is_canonicalised_and_bad_values_are_refused() {
        let loaded = Settings::parse(
            r#"{"worker_token":"abc","operator_uuid":"00000000-0000-4000-8000-00000000000A"}"#,
        )
        .unwrap();
        assert_eq!(
            loaded.settings.operator_uuid.as_deref(),
            Some("00000000-0000-4000-8000-00000000000a")
        );
        for bad in [
            "0000000000004000800000000000000a",
            "not-a-uuid",
            "{00000000-0000-4000-8000-000000000000}",
        ] {
            let text = format!(r#"{{"worker_token":"abc","operator_uuid":"{bad}"}}"#);
            assert!(Settings::parse(&text).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_bad_files() {
        assert!(Settings::parse("not json").is_err());
        assert!(
            Settings::parse(r#"{"worker_token":"abc","worker_url":"http://example.com/command"}"#)
                .is_err()
        );
        assert!(Settings::parse(r#"{"worker_token":"abc","chat_mirror":"everything"}"#).is_err());
        assert!(Settings::parse(r#"{"worker_token":"abc","response_timeout_ms":0}"#).is_err());
        assert!(Settings::parse("{\"worker_token\":\"a\\nb\"}").is_err());
        assert!(Settings::parse(r#"{}"#).is_err());
    }

    #[test]
    fn broken_files_keep_the_gate_armed() {
        assert!(Settings::gate_armed_despite_error("not json"));
        assert!(Settings::gate_armed_despite_error(
            r#"{"join_gate":true,"worker_token":"abc","worker_url":"http://example.com/command"}"#
        ));
        assert!(!Settings::gate_armed_despite_error(
            r#"{"worker_token":"abc","worker_url":"http://example.com/command"}"#
        ));
        assert!(!Settings::gate_armed_despite_error(
            r#"{"join_gate":false,"worker_token":"abc","worker_url":"http://example.com/command"}"#
        ));
    }
}
