//! Scheduler work items.
//!
//! A game callback never talks to the bridge. It describes what it wants here
//! and returns; the scheduler sends one command at a time and formats the
//! matching event later. This keeps the sequential WASM store free of network
//! waits, including when the bridge is slow or hung.

use serde::Serialize;
use serde_json::Value;

use crate::bridge::{command1, command2, event_kind, field, field_str, field_u64, unit_command};

use super::metadata;

/// One online player in an M42 gate sweep. The wire shape is the worker's
/// `SweepPlayer`; keeping a local copy avoids an AT Protocol dependency in the
/// WASM component.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SweepPlayer {
    pub player_uuid: String,
    pub player_name: String,
}

/// One online player in an M61/M62 labeler sweep. Only the resulting labels
/// leave the worker; these vanilla statistics stay inside the loopback link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LabelerPlayer {
    pub player_uuid: String,
    pub player_name: String,
    pub admin: bool,
    pub play_time_ticks: u64,
    pub mob_kills: u64,
    pub deaths: u64,
    pub dragon_kills: u64,
}

/// One deferred unit of work for the scheduler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Status,
    Login,
    Logout,
    Refresh,
    Profile(String),
    Post(String),
    Chat(String),
    Notifications,
    Link {
        player_uuid: String,
        player_name: String,
    },
    /// `/bluesky status`: the chat read of the player's link and session.
    BlueskyStatus {
        player_uuid: String,
        player_name: String,
    },
    SkinUpload {
        player_uuid: String,
        player_name: String,
    },
    /// A Colibri-only notice; no success event is expected.
    Notice(String),
    /// A chat record published by the worker's one account, without a waiting
    /// player. The `/atp chat` command uses `Chat` instead.
    PostChatAuto(String),
    ColibriStatus,
    ColibriStart,
    ColibriReconnect,
    ColibriStop,
    JoinGateCheck {
        request_id: u64,
        player_uuid: String,
        player_name: String,
    },
    // --- Stage-3 server-side hooks. All are fire-and-forget: the worker emits
    // its own events (profile, kicks) or silently honours its own config flags
    // (death and achievement posts), so no command result is correlated here.
    CheckPlayerProfile {
        player_uuid: String,
        player_name: String,
    },
    /// `/atpcraft labeler status`: the labeler's counts, answered to this player.
    LabelerStatus {
        player_uuid: String,
    },
    /// `/atpcraft name` set or reset: `field` is `display`, `profile` or `all`;
    /// `name` is `None` for a reset.
    NameOverride {
        player_uuid: String,
        player_name: String,
        field: String,
        name: Option<String>,
    },
    /// `/atpcraft name info`.
    NameInfo {
        player_uuid: String,
        player_name: String,
    },
    JoinGateSweep {
        players: Vec<SweepPlayer>,
    },
    LiveSweep {
        players: Vec<SweepPlayer>,
    },
    LabelerPlayerLeft {
        player_uuid: String,
    },
    LabelerSweep {
        players: Vec<LabelerPlayer>,
    },
    PostDeathMessage(String),
    PostAchievement(String),
    // --- Fabric companion commands. Each one is bound to the requesting
    // player's canonical UUID; the worker re-checks the identity link before
    // any write and never sends a capability URL back on the shared stream.
    PlayerSessionStart {
        request_id: u64,
        player_uuid: String,
        player_name: String,
        handle: String,
    },
    PlayerSessionStatus {
        request_id: u64,
        player_uuid: String,
        player_name: String,
    },
    PlayerSessionLogout {
        request_id: u64,
        player_uuid: String,
    },
    PlayerPostText {
        request_id: u64,
        player_uuid: String,
        player_name: String,
        text: String,
    },
    PlayerPostImage {
        request_id: u64,
        player_uuid: String,
        player_name: String,
        png_base64: String,
        alt_text: String,
        text: Option<String>,
        automatic: bool,
    },
    PlayerPostSnapshot {
        request_id: u64,
        player_uuid: String,
        player_name: String,
    },
    PlayerFetchPlayerData {
        request_id: u64,
        player_uuid: String,
        player_name: String,
    },
    PlayerPublishSkin {
        request_id: u64,
        player_uuid: String,
        player_name: String,
        png_base64: String,
        model: String,
    },
}

impl Request {
    /// The exact `atmospheric::Command` wire text.
    pub fn command(&self) -> String {
        match self {
            Self::Status => unit_command("ServerAccountStatus"),
            Self::Login => unit_command("Login"),
            Self::Logout => unit_command("Logout"),
            Self::Refresh => unit_command("RefreshNotifications"),
            Self::Profile(subject) => command1("FetchProfile", "subject", subject),
            Self::Post(text) => command1("PostText", "text", text),
            Self::Chat(text) => {
                serde_json::json!({ "PostChat": { "message": text, "automatic": false } })
                    .to_string()
            }
            Self::Notifications => unit_command("RefreshNotifications"),
            Self::LabelerStatus { player_uuid } => serde_json::json!({
                "LabelerStatus": {
                    "player_uuid": player_uuid,
                }
            })
            .to_string(),
            Self::BlueskyStatus {
                player_uuid,
                player_name,
            } => command2(
                "BlueskyStatus",
                ("player_uuid", player_uuid),
                ("player_name", player_name),
            ),
            Self::Link {
                player_uuid,
                player_name,
            } => command2(
                "StartBrowserLink",
                ("player_uuid", player_uuid),
                ("player_name", player_name),
            ),
            Self::SkinUpload {
                player_uuid,
                player_name,
            } => command2(
                "StartSkinUpload",
                ("player_uuid", player_uuid),
                ("player_name", player_name),
            ),
            Self::Notice(text) => command1("ColibriNotice", "text", text),
            Self::PostChatAuto(message) => {
                serde_json::json!({ "PostChat": { "message": message, "automatic": true } })
                    .to_string()
            }
            Self::ColibriStatus => unit_command("ColibriStatus"),
            Self::ColibriStart => unit_command("ColibriStart"),
            Self::ColibriReconnect => unit_command("ColibriReconnect"),
            Self::ColibriStop => unit_command("ColibriStop"),
            Self::JoinGateCheck {
                request_id,
                player_uuid,
                player_name,
            } => serde_json::json!({
                "JoinGateCheck": {
                    "request_id": request_id,
                    "player_uuid": player_uuid,
                    "player_name": player_name,
                }
            })
            .to_string(),
            Self::NameOverride {
                player_uuid,
                player_name,
                field,
                name,
            } => serde_json::json!({
                "NameOverride": {
                    "player_uuid": player_uuid,
                    "player_name": player_name,
                    "field": field,
                    "name": name,
                }
            })
            .to_string(),
            Self::NameInfo {
                player_uuid,
                player_name,
            } => serde_json::json!({
                "NameInfo": {
                    "player_uuid": player_uuid,
                    "player_name": player_name,
                }
            })
            .to_string(),
            Self::CheckPlayerProfile {
                player_uuid,
                player_name,
            } => serde_json::json!({
                "CheckPlayerProfile": {
                    "player_uuid": player_uuid,
                    "player_name": player_name,
                }
            })
            .to_string(),
            Self::JoinGateSweep { players } => serde_json::json!({
                "JoinGateSweep": { "players": players }
            })
            .to_string(),
            Self::LiveSweep { players } => serde_json::json!({
                "LiveSweep": { "players": players }
            })
            .to_string(),
            Self::LabelerPlayerLeft { player_uuid } => serde_json::json!({
                "LabelerPlayerLeft": { "player_uuid": player_uuid }
            })
            .to_string(),
            Self::LabelerSweep { players } => serde_json::json!({
                "LabelerSweep": { "players": players }
            })
            .to_string(),
            Self::PostDeathMessage(text) => command1("PostDeathMessage", "text", text),
            Self::PostAchievement(text) => command1("PostAchievement", "text", text),
            Self::PlayerSessionStart {
                request_id,
                player_uuid,
                player_name,
                handle,
            } => serde_json::json!({
                "PlayerSessionStart": {
                    "request_id": request_id,
                    "player_uuid": player_uuid,
                    "player_name": player_name,
                    "handle": handle,
                }
            })
            .to_string(),
            Self::PlayerSessionStatus {
                request_id,
                player_uuid,
                player_name,
            } => serde_json::json!({
                "PlayerSessionStatus": {
                    "request_id": request_id,
                    "player_uuid": player_uuid,
                    "player_name": player_name,
                }
            })
            .to_string(),
            Self::PlayerSessionLogout {
                request_id,
                player_uuid,
            } => serde_json::json!({
                "PlayerSessionLogout": {
                    "request_id": request_id,
                    "player_uuid": player_uuid,
                }
            })
            .to_string(),
            Self::PlayerPostText {
                request_id,
                player_uuid,
                player_name,
                text,
            } => serde_json::json!({
                "PlayerPostText": {
                    "request_id": request_id,
                    "player_uuid": player_uuid,
                    "player_name": player_name,
                    "text": text,
                }
            })
            .to_string(),
            Self::PlayerPostImage {
                request_id,
                player_uuid,
                player_name,
                png_base64,
                alt_text,
                text,
                automatic,
            } => serde_json::json!({
                "PlayerPostImage": {
                    "request_id": request_id,
                    "player_uuid": player_uuid,
                    "player_name": player_name,
                    "png_base64": png_base64,
                    "alt_text": alt_text,
                    "text": text,
                    "automatic": automatic,
                }
            })
            .to_string(),
            Self::PlayerPostSnapshot {
                request_id,
                player_uuid,
                player_name,
            } => serde_json::json!({
                "PlayerPostSnapshot": {
                    "request_id": request_id,
                    "player_uuid": player_uuid,
                    "player_name": player_name,
                }
            })
            .to_string(),
            Self::PlayerFetchPlayerData {
                request_id,
                player_uuid,
                player_name,
            } => serde_json::json!({
                "PlayerFetchPlayerData": {
                    "request_id": request_id,
                    "player_uuid": player_uuid,
                    "player_name": player_name,
                }
            })
            .to_string(),
            Self::PlayerPublishSkin {
                request_id,
                player_uuid,
                player_name,
                png_base64,
                model,
            } => serde_json::json!({
                "PlayerPublishSkin": {
                    "request_id": request_id,
                    "player_uuid": player_uuid,
                    "player_name": player_name,
                    "png_base64": png_base64,
                    "cape_base64": Option::<String>::None,
                    "model": model,
                }
            })
            .to_string(),
        }
    }

    /// The event that completes this request, if one is expected. Fire-and-
    /// forget commands have no active request and cannot misroute an answer.
    pub fn expects(&self) -> Option<&'static str> {
        match self {
            Self::Status => Some("ServerAccount"),
            Self::Login => Some("Session"),
            Self::Logout | Self::Notice(_) | Self::PostChatAuto(_) => None,
            Self::Refresh | Self::Notifications => Some("Notifications"),
            Self::Profile(_) => Some("Profile"),
            Self::Post(_) | Self::Chat(_) => Some("Posted"),
            Self::Link { .. } => Some("BrowserLink"),
            Self::LabelerStatus { .. } => Some("LabelerStatus"),
            Self::BlueskyStatus { .. } => Some("BlueskyStatus"),
            Self::SkinUpload { .. } => Some("SkinUploadLink"),
            Self::ColibriStatus
            | Self::ColibriStart
            | Self::ColibriReconnect
            | Self::ColibriStop => Some("Colibri"),
            Self::JoinGateCheck { .. } => Some("JoinGateDecision"),
            Self::NameOverride { .. } => Some("NameOverride"),
            Self::NameInfo { .. } => Some("NameInfo"),
            Self::CheckPlayerProfile { .. }
            | Self::JoinGateSweep { .. }
            | Self::LiveSweep { .. }
            | Self::LabelerPlayerLeft { .. }
            | Self::LabelerSweep { .. }
            | Self::PostDeathMessage(_)
            | Self::PostAchievement(_) => None,
            Self::PlayerSessionStart { .. } => Some("PlayerSessionReady"),
            Self::PlayerSessionStatus { .. } => Some("PlayerSessionStatus"),
            Self::PlayerSessionLogout { .. } => Some("PlayerStatus"),
            Self::PlayerPostText { .. }
            | Self::PlayerPostImage { .. }
            | Self::PlayerPostSnapshot { .. }
            | Self::PlayerPublishSkin { .. } => Some("PlayerPosted"),
            Self::PlayerFetchPlayerData { .. } => Some("PlayerDataFetched"),
        }
    }

    /// Whether this particular event answers this request. Correlation is by
    /// event kind plus the one field the worker echoes back, where it has one.
    pub fn matches(&self, event: &Value) -> bool {
        let Some(expected) = self.expects() else {
            return false;
        };
        let Some(actual) = event_kind(event) else {
            return false;
        };
        // A per-player failure can answer any companion request, but only
        // when both the request id and the player UUID agree.
        let failure = actual == "PlayerSessionFailed" && self.is_companion();
        if actual != expected && !failure {
            return false;
        }
        match self {
            Self::Link { player_uuid, .. }
            | Self::SkinUpload { player_uuid, .. }
            | Self::BlueskyStatus { player_uuid, .. }
            | Self::LabelerStatus { player_uuid, .. } => {
                field_str(event, expected, "player_uuid") == Some(player_uuid.as_str())
            }
            Self::NameOverride { player_uuid, .. } | Self::NameInfo { player_uuid, .. } => {
                field_str(event, expected, "player_uuid") == Some(player_uuid.as_str())
            }
            Self::JoinGateCheck { request_id, .. } => {
                field_u64(event, expected, "request_id") == Some(*request_id)
            }
            Self::PlayerSessionStart {
                request_id,
                player_uuid,
                ..
            }
            | Self::PlayerSessionStatus {
                request_id,
                player_uuid,
                ..
            }
            | Self::PlayerPostText {
                request_id,
                player_uuid,
                ..
            }
            | Self::PlayerPostImage {
                request_id,
                player_uuid,
                ..
            }
            | Self::PlayerPostSnapshot {
                request_id,
                player_uuid,
                ..
            }
            | Self::PlayerFetchPlayerData {
                request_id,
                player_uuid,
                ..
            }
            | Self::PlayerPublishSkin {
                request_id,
                player_uuid,
                ..
            } => {
                field_u64(event, actual, "request_id") == Some(*request_id)
                    && field_str(event, actual, "player_uuid") == Some(player_uuid.as_str())
            }
            Self::PlayerSessionLogout {
                request_id,
                player_uuid,
            } => {
                field_u64(event, actual, "request_id") == Some(*request_id)
                    && field_str(event, actual, "player_uuid") == Some(player_uuid.as_str())
            }
            _ => true,
        }
    }

    /// True for commands that came from the Fabric companion. Their replies
    /// go back over the custom-payload channel, never to chat or action bar.
    pub fn is_companion(&self) -> bool {
        matches!(
            self,
            Self::PlayerSessionStart { .. }
                | Self::PlayerSessionStatus { .. }
                | Self::PlayerSessionLogout { .. }
                | Self::PlayerPostText { .. }
                | Self::PlayerPostImage { .. }
                | Self::PlayerPostSnapshot { .. }
                | Self::PlayerFetchPlayerData { .. }
                | Self::PlayerPublishSkin { .. }
        )
    }

    /// The player UUID that must receive a companion reply.
    pub fn companion_uuid(&self) -> Option<&str> {
        match self {
            Self::PlayerSessionStart { player_uuid, .. }
            | Self::PlayerSessionStatus { player_uuid, .. }
            | Self::PlayerSessionLogout { player_uuid, .. }
            | Self::PlayerPostText { player_uuid, .. }
            | Self::PlayerPostImage { player_uuid, .. }
            | Self::PlayerPostSnapshot { player_uuid, .. }
            | Self::PlayerFetchPlayerData { player_uuid, .. }
            | Self::PlayerPublishSkin { player_uuid, .. } => Some(player_uuid),
            _ => None,
        }
    }

    pub fn request_id(&self) -> Option<u64> {
        match self {
            Self::JoinGateCheck { request_id, .. }
            | Self::PlayerSessionStart { request_id, .. }
            | Self::PlayerSessionStatus { request_id, .. }
            | Self::PlayerSessionLogout { request_id, .. }
            | Self::PlayerPostText { request_id, .. }
            | Self::PlayerPostImage { request_id, .. }
            | Self::PlayerPostSnapshot { request_id, .. }
            | Self::PlayerFetchPlayerData { request_id, .. }
            | Self::PlayerPublishSkin { request_id, .. } => Some(*request_id),
            _ => None,
        }
    }

    /// Parse one compact JSON command from a player's companion. The plugin
    /// never trusts a client-supplied DID; every command carries only the
    /// canonical UUID and name, which the worker validates against the
    /// identity service.
    pub fn from_companion_json(
        value: &Value,
        player_uuid: &str,
        player_name: &str,
    ) -> Result<Self, String> {
        let number = |key: &str| -> Result<u64, String> {
            value
                .get(key)
                .and_then(Value::as_u64)
                .ok_or_else(|| format!("missing numeric {key}"))
        };
        let text = |key: &str| -> Result<String, String> {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("missing text {key}"))
        };
        if value.get("v").and_then(Value::as_u64) != Some(1) {
            return Err("unsupported companion message version".into());
        }
        let id = number("id")?;
        let uuid = player_uuid.to_owned();
        let name = player_name.to_owned();
        match value.get("type").and_then(Value::as_str) {
            Some("session.start") => Ok(Self::PlayerSessionStart {
                request_id: id,
                player_uuid: uuid,
                player_name: name,
                handle: text("handle")?,
            }),
            Some("session.status") => Ok(Self::PlayerSessionStatus {
                request_id: id,
                player_uuid: uuid,
                player_name: name,
            }),
            Some("session.logout") => Ok(Self::PlayerSessionLogout {
                request_id: id,
                player_uuid: uuid,
            }),
            Some("post.text") => Ok(Self::PlayerPostText {
                request_id: id,
                player_uuid: uuid,
                player_name: name,
                text: text("text")?,
            }),
            Some("post.screenshot") => Ok(Self::PlayerPostImage {
                request_id: id,
                player_uuid: uuid,
                player_name: name,
                png_base64: text("png_base64")?,
                alt_text: text("alt_text")?,
                text: value.get("text").and_then(Value::as_str).map(str::to_owned),
                automatic: value
                    .get("automatic")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            }),
            Some("snapshot.post") => Ok(Self::PlayerPostSnapshot {
                request_id: id,
                player_uuid: uuid,
                player_name: name,
            }),
            Some("playerdata.fetch") => Ok(Self::PlayerFetchPlayerData {
                request_id: id,
                player_uuid: uuid,
                player_name: name,
            }),
            Some("skin.apply") => Ok(Self::PlayerPublishSkin {
                request_id: id,
                player_uuid: uuid,
                player_name: name,
                png_base64: text("png_base64")?,
                model: text("model")?,
            }),
            Some(other) => Err(format!("unknown companion command {other}")),
            None => Err("companion command has no type".into()),
        }
    }

    /// The player-facing result. This is only sent to the player recorded with
    /// the request, or used as the kick text for a gate denial; it is never
    /// written to the server log.
    pub fn format(&self, event: &Value) -> String {
        match self {
            Self::Status => {
                let state = value_text(field(event, "ServerAccount", "state"))
                    .unwrap_or_else(|| "unknown".into());
                let handle = field_str(event, "ServerAccount", "handle").unwrap_or("unlinked");
                let did = field_str(event, "ServerAccount", "did").unwrap_or("none");
                format!("ATProto account: {state} · {handle} · {did}")
            }
            Self::Login => format!(
                "ATProto login: {}",
                value_text(field(event, "Session", "state")).unwrap_or_else(|| "sent".into())
            ),
            Self::Logout => "ATProto logout requested.".into(),
            Self::Refresh | Self::Notifications => notifications_text(event),
            Self::Profile(_) => profile_text(event),
            Self::Post(_) | Self::Chat(_) => format!(
                "Posted: {}",
                field_str(event, "Posted", "uri").unwrap_or("ok")
            ),
            Self::BlueskyStatus { .. } => bluesky_status_text(event),
            Self::LabelerStatus { .. } => labeler_status_text(event),
            Self::Link { .. } => format!(
                "Link your ATProto account: {}",
                field_str(event, "BrowserLink", "url").unwrap_or_default()
            ),
            Self::SkinUpload { .. } => format!(
                "Upload your skin here: {}",
                field_str(event, "SkinUploadLink", "url").unwrap_or_default()
            ),
            Self::NameOverride { .. } => name_override_text(event),
            Self::NameInfo { .. } => name_info_text(event),
            Self::Notice(_) | Self::PostChatAuto(_) => String::new(),
            Self::ColibriStatus
            | Self::ColibriStart
            | Self::ColibriReconnect
            | Self::ColibriStop => {
                let active = crate::bridge::field_bool(event, "Colibri", "active").unwrap_or(false);
                let connected =
                    crate::bridge::field_bool(event, "Colibri", "connected").unwrap_or(false);
                let channel = field_str(event, "Colibri", "channel").unwrap_or("unknown");
                format!("Colibri: active={active}, connected={connected}, channel={channel}")
            }
            Self::JoinGateCheck { .. } => field_str(event, "JoinGateDecision", "message")
                .unwrap_or_default()
                .to_string(),
            Self::CheckPlayerProfile { .. }
            | Self::JoinGateSweep { .. }
            | Self::LiveSweep { .. }
            | Self::LabelerPlayerLeft { .. }
            | Self::LabelerSweep { .. }
            | Self::PostDeathMessage(_)
            | Self::PostAchievement(_) => String::new(),
            Self::PlayerSessionStart { .. } => "ATProto login requested.".into(),
            Self::PlayerSessionStatus { .. } => {
                let state = field(event, "PlayerSessionStatus", "state").unwrap_or(&Value::Null);
                match state {
                    Value::String(text) => redact_urls_for_companion(text),
                    Value::Object(map) => map
                        .keys()
                        .next()
                        .map(|name| redact_urls_for_companion(name))
                        .unwrap_or_else(|| "unknown session state".into()),
                    _ => "unknown session state".into(),
                }
            }
            Self::PlayerSessionLogout { .. } => field_str(event, "PlayerStatus", "text")
                .unwrap_or("ATProto logout requested.")
                .to_string(),
            Self::PlayerPostText { .. }
            | Self::PlayerPostImage { .. }
            | Self::PlayerPostSnapshot { .. }
            | Self::PlayerPublishSkin { .. } => format!(
                "Posted: {}",
                field_str(event, "PlayerPosted", "uri").unwrap_or("ok")
            ),
            Self::PlayerFetchPlayerData { .. } => {
                let version = field(event, "PlayerDataFetched", "version")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let count = field(event, "PlayerDataFetched", "aspects")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                format!("Player data version {version} with {count} aspects")
            }
        }
    }

    /// True when the request writes through the worker's single account.
    pub fn is_write(&self) -> bool {
        matches!(
            self,
            Self::Post(_)
                | Self::Chat(_)
                | Self::PostChatAuto(_)
                | Self::PostDeathMessage(_)
                | Self::PostAchievement(_)
                | Self::Login
                | Self::Logout
                | Self::Notifications
                | Self::ColibriStart
                | Self::ColibriReconnect
                | Self::ColibriStop
        )
    }

    /// The permission node required to use this request, if any.
    pub fn permission(&self) -> Option<&'static str> {
        if matches!(self, Self::NameOverride { .. } | Self::NameInfo { .. }) {
            return Some(metadata::NODE_NAME_ADMIN);
        }
        if matches!(self, Self::LabelerStatus { .. }) {
            return Some(metadata::NODE_LABELER_ADMIN);
        }
        if matches!(self, Self::Notifications | Self::Refresh) {
            Some(metadata::NODE_NOTIFICATIONS)
        } else if self.is_write() {
            Some(metadata::NODE_POST)
        } else {
            None
        }
    }
}

/// atpcraft's replies to `/atpcraft name` set and reset, with its exact wording.
fn name_override_text(event: &Value) -> String {
    if let Some(error) = field_str(event, "NameOverride", "error") {
        return error.to_string();
    }
    let player = field_str(event, "NameOverride", "player_name").unwrap_or_default();
    let name = field_str(event, "NameOverride", "name");
    let field = field_str(event, "NameOverride", "field").unwrap_or_default();
    match (field, name) {
        ("display", Some(name)) => format!("§aUpdated display name for {player} to: {name}"),
        ("display", None) => format!("§aReset display name for {player} to Bluesky default"),
        ("profile", Some(name)) => {
            format!("§aUpdated profile name for {player} to: {name} (will persist after relog)")
        }
        ("profile", None) => format!(
            "§aReset profile name for {player} to: {player} (will use Bluesky name after relog)"
        ),
        ("all", Some(name)) => {
            format!("§aUpdated all names for {player} to: {name} (will persist after relog)")
        }
        _ => format!("§aReset all names for {player} (will use Bluesky name after relog)"),
    }
}

/// `/atpcraft name info` as one chat line.
fn name_info_text(event: &Value) -> String {
    let player = field_str(event, "NameInfo", "player_name").unwrap_or_default();
    let shown = |key: &str| field_str(event, "NameInfo", key).unwrap_or("none");
    format!(
        "§7Name info for §b{player}§7: display override §b{}§7, profile override §b{}§7, Bluesky handle §b{}",
        shown("display"),
        shown("profile"),
        shown("handle")
    )
}

/// `/bluesky status` as atpcraft lays it out, minus the PDS-sync and last-push
/// lines, which this build does not track.
fn bluesky_status_text(event: &Value) -> String {
    let state = field(event, "BlueskyStatus", "state").unwrap_or(&Value::Null);
    let mut lines = vec!["§b§l═══ Bluesky Status ═══".to_string()];
    if let Some(login) = state.get("LoggedIn") {
        let handle = login
            .get("handle")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let did = login.get("did").and_then(Value::as_str).unwrap_or_default();
        lines.push(format!("§7Account: §b@{handle}"));
        lines.push(format!("§7DID: §f{did}"));
        lines.push("§7Session: §aSigned in".to_string());
    } else if let Some(failed) = state.get("Failed") {
        let message = failed
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        lines.push(format!("§7Session: §c{message}"));
    } else {
        match state.as_str() {
            Some("LoggedOut") => {
                lines.push("§7Account: §cnot signed in — run §b/bluesky".to_string())
            }
            Some("LoggingIn") => lines.push("§7Session: §eSigning in…".to_string()),
            _ => lines.push("§7Account: §cnot linked — run §b/bluesky".to_string()),
        }
    }
    lines.push("§b§l══════════════════".to_string());
    lines.join("\n")
}

/// `/atpcraft labeler status` as atpcraft lays it out, minus the preset and
/// active-player lines, which this labeler does not track.
fn labeler_status_text(event: &Value) -> String {
    let did = field_str(event, "LabelerStatus", "did").unwrap_or_default();
    let count = |key: &str| {
        field(event, "LabelerStatus", key)
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    [
        "§b§l=== Labeler Status ===".to_string(),
        "§aLabeler service: Enabled".to_string(),
        format!("§7Labeler DID: §b{did}"),
        format!("§7Total labels emitted: §b{}", count("labels_emitted")),
        format!("§7Total active labels: §b{}", count("active_labels")),
        format!("§7Live subscribers: §b{}", count("subscribers")),
    ]
    .join("\n")
}

fn value_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        Value::Object(map) => map
            .keys()
            .next()
            .cloned()
            .or_else(|| Some(value?.to_string())),
        other => Some(other.to_string()),
    }
}

fn profile_text(event: &Value) -> String {
    let Some(profile) = field(event, "Profile", "profile") else {
        return "No profile was returned.".into();
    };
    let text_field = |name: &str| profile.get(name).and_then(Value::as_str).unwrap_or("");
    let display = text_field("display_name");
    let handle = text_field("handle");
    let did = text_field("did");
    let pronouns = text_field("pronouns");
    let description = text_field("description");
    let mut text = format!("{display} (@{handle}) {did}");
    if !pronouns.is_empty() {
        text.push_str(&format!(" · {pronouns}"));
    }
    if !description.is_empty() {
        let short: String = description.chars().take(120).collect();
        text.push_str(&format!(" · {}", short.replace('\n', " ")));
    }
    text
}

fn redact_urls_for_companion(text: &str) -> String {
    text.split_whitespace()
        .map(|word| {
            if word.starts_with("http://") || word.starts_with("https://") {
                "[link withheld]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn notifications_text(event: &Value) -> String {
    let Some(items) = field(event, "Notifications", "items").and_then(Value::as_array) else {
        return "No notifications were returned.".into();
    };
    if items.is_empty() {
        return "No new notifications.".into();
    }
    let mut lines = Vec::new();
    for item in items.iter().take(8) {
        let reason = item
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("notice");
        let author = item
            .get("author_handle")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let snippet = item
            .get("text_snippet")
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace('\n', " ");
        let short: String = snippet.chars().take(80).collect();
        lines.push(format!("{reason} from @{author}: {short}"));
    }
    lines.join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_wire_text_matches_the_worker_enums() {
        let cases = [
            (
                Request::Status.command(),
                serde_json::to_string(&atmospheric::Command::ServerAccountStatus).unwrap(),
            ),
            (
                Request::Post("hello".into()).command(),
                serde_json::to_string(&atmospheric::Command::PostText {
                    text: "hello".into(),
                })
                .unwrap(),
            ),
            (
                Request::Chat("hello".into()).command(),
                serde_json::to_string(&atmospheric::Command::PostChat {
                    message: "hello".into(),
                    automatic: false,
                })
                .unwrap(),
            ),
            (
                Request::Notice("hello".into()).command(),
                serde_json::to_string(&atmospheric::Command::ColibriNotice {
                    text: "hello".into(),
                })
                .unwrap(),
            ),
            (
                Request::PostChatAuto("hello".into()).command(),
                serde_json::to_string(&atmospheric::Command::PostChat {
                    message: "hello".into(),
                    automatic: true,
                })
                .unwrap(),
            ),
        ];
        for (wire, expected) in cases {
            let wire: Value = serde_json::from_str(&wire).unwrap();
            let expected: Value = serde_json::from_str(&expected).unwrap();
            assert_eq!(wire, expected, "{wire}");
        }
    }

    #[test]
    fn stage3_commands_match_the_worker_enums() {
        let uuid = "00000000-0000-4000-8000-000000000001";
        let players = vec![SweepPlayer {
            player_uuid: uuid.into(),
            player_name: "Alex".into(),
        }];
        let labels = vec![LabelerPlayer {
            player_uuid: uuid.into(),
            player_name: "Alex".into(),
            admin: true,
            play_time_ticks: 72000000,
            mob_kills: 1000,
            deaths: 100,
            dragon_kills: 1,
        }];
        let cases = [
            (
                Request::CheckPlayerProfile {
                    player_uuid: uuid.into(),
                    player_name: "Alex".into(),
                }
                .command(),
                serde_json::to_string(&atmospheric::Command::CheckPlayerProfile {
                    player_uuid: uuid.into(),
                    player_name: "Alex".into(),
                })
                .unwrap(),
            ),
            (
                Request::JoinGateSweep {
                    players: players.clone(),
                }
                .command(),
                serde_json::to_string(&atmospheric::Command::JoinGateSweep {
                    players: vec![atmospheric::SweepPlayer {
                        player_uuid: uuid.into(),
                        player_name: "Alex".into(),
                    }],
                })
                .unwrap(),
            ),
            (
                Request::LabelerPlayerLeft {
                    player_uuid: uuid.into(),
                }
                .command(),
                serde_json::to_string(&atmospheric::Command::LabelerPlayerLeft {
                    player_uuid: uuid.into(),
                })
                .unwrap(),
            ),
            (
                Request::LabelerSweep {
                    players: labels.clone(),
                }
                .command(),
                serde_json::to_string(&atmospheric::Command::LabelerSweep {
                    players: vec![atmospheric::LabelerPlayer {
                        player_uuid: uuid.into(),
                        player_name: "Alex".into(),
                        admin: true,
                        play_time_ticks: 72000000,
                        mob_kills: 1000,
                        deaths: 100,
                        dragon_kills: 1,
                    }],
                })
                .unwrap(),
            ),
            (
                Request::PostDeathMessage("Alex fell".into()).command(),
                serde_json::to_string(&atmospheric::Command::PostDeathMessage {
                    text: "Alex fell".into(),
                })
                .unwrap(),
            ),
            (
                Request::PostAchievement("Alex earned it".into()).command(),
                serde_json::to_string(&atmospheric::Command::PostAchievement {
                    text: "Alex earned it".into(),
                })
                .unwrap(),
            ),
        ];
        for (wire, expected) in cases {
            let wire: Value = serde_json::from_str(&wire).unwrap();
            let expected: Value = serde_json::from_str(&expected).unwrap();
            assert_eq!(wire, expected, "{wire}");
        }
        assert!(
            Request::CheckPlayerProfile {
                player_uuid: uuid.into(),
                player_name: "Alex".into(),
            }
            .expects()
            .is_none()
        );
        assert!(Request::PostDeathMessage("x".into()).is_write());
        assert!(Request::PostAchievement("x".into()).is_write());
        assert!(Request::PostChatAuto("x".into()).is_write());
    }

    #[test]
    fn companion_commands_match_the_worker_enums() {
        let uuid = "00000000-0000-4000-8000-000000000001";
        let cases = [
            (
                Request::PlayerSessionStart {
                    request_id: 7,
                    player_uuid: uuid.into(),
                    player_name: "Alex".into(),
                    handle: "alex.test".into(),
                }
                .command(),
                serde_json::to_string(&atmospheric::Command::PlayerSessionStart {
                    request_id: 7,
                    player_uuid: uuid.into(),
                    player_name: "Alex".into(),
                    handle: "alex.test".into(),
                })
                .unwrap(),
            ),
            (
                Request::PlayerSessionStatus {
                    request_id: 8,
                    player_uuid: uuid.into(),
                    player_name: "Alex".into(),
                }
                .command(),
                serde_json::to_string(&atmospheric::Command::PlayerSessionStatus {
                    request_id: 8,
                    player_uuid: uuid.into(),
                    player_name: "Alex".into(),
                })
                .unwrap(),
            ),
            (
                Request::PlayerSessionLogout {
                    request_id: 9,
                    player_uuid: uuid.into(),
                }
                .command(),
                serde_json::to_string(&atmospheric::Command::PlayerSessionLogout {
                    request_id: 9,
                    player_uuid: uuid.into(),
                })
                .unwrap(),
            ),
            (
                Request::PlayerPostImage {
                    request_id: 10,
                    player_uuid: uuid.into(),
                    player_name: "Alex".into(),
                    png_base64: "AA==".into(),
                    alt_text: "screenshot".into(),
                    text: None,
                    automatic: false,
                }
                .command(),
                serde_json::to_string(&atmospheric::Command::PlayerPostImage {
                    request_id: 10,
                    player_uuid: uuid.into(),
                    player_name: "Alex".into(),
                    png_base64: "AA==".into(),
                    alt_text: "screenshot".into(),
                    text: None,
                    automatic: false,
                })
                .unwrap(),
            ),
            (
                Request::PlayerPublishSkin {
                    request_id: 11,
                    player_uuid: uuid.into(),
                    player_name: "Alex".into(),
                    png_base64: "AA==".into(),
                    model: "slim".into(),
                }
                .command(),
                serde_json::to_string(&atmospheric::Command::PlayerPublishSkin {
                    request_id: 11,
                    player_uuid: uuid.into(),
                    player_name: "Alex".into(),
                    png_base64: "AA==".into(),
                    cape_base64: None,
                    model: "slim".into(),
                })
                .unwrap(),
            ),
        ];
        for (wire, expected) in cases {
            let wire: Value = serde_json::from_str(&wire).unwrap();
            let expected: Value = serde_json::from_str(&expected).unwrap();
            assert_eq!(wire, expected, "{wire}");
        }
    }

    #[test]
    fn companion_json_uses_the_canonical_player_identity() {
        let value = json!({
            "v": 1,
            "type": "post.screenshot",
            "id": 42,
            "png_base64": "AA==",
            "alt_text": "cave",
            "text": null,
            "automatic": false
        });
        let request = Request::from_companion_json(&value, "uuid-canonical", "Alex").unwrap();
        assert_eq!(
            request,
            Request::PlayerPostImage {
                request_id: 42,
                player_uuid: "uuid-canonical".into(),
                player_name: "Alex".into(),
                png_base64: "AA==".into(),
                alt_text: "cave".into(),
                text: None,
                automatic: false,
            }
        );
        assert!(
            Request::from_companion_json(
                &json!({"v":1,"type":"session.start","id":1,"handle":"a"}),
                "uuid-canonical",
                "Alex"
            )
            .is_ok()
        );
        assert!(
            Request::from_companion_json(&json!({"v":2,"type":"session.status","id":1}), "u", "A")
                .is_err()
        );
    }

    #[test]
    fn companion_failures_are_correlated_by_id_and_uuid() {
        let request = Request::PlayerSessionStatus {
            request_id: 7,
            player_uuid: "uuid-a".into(),
            player_name: "A".into(),
        };
        let failure = json!({"PlayerSessionFailed":{
            "request_id":7,"player_uuid":"uuid-a","message":"http://secret"
        }});
        assert!(request.matches(&failure));
        let wrong = json!({"PlayerSessionFailed":{
            "request_id":7,"player_uuid":"uuid-b","message":"nope"
        }});
        assert!(!request.matches(&wrong));
    }

    #[test]
    fn name_requests_match_the_worker_and_reply_with_atpcraft_text() {
        let uuid = "00000000-0000-4000-8000-000000000001";
        let set = Request::NameOverride {
            player_uuid: uuid.into(),
            player_name: "Alex".into(),
            field: "display".into(),
            name: Some("Chat".into()),
        };
        let wire: Value = serde_json::from_str(&set.command()).unwrap();
        assert_eq!(
            wire,
            serde_json::to_value(atmospheric::Command::NameOverride {
                player_uuid: uuid.into(),
                player_name: "Alex".into(),
                field: "display".into(),
                name: Some("Chat".into()),
            })
            .unwrap()
        );
        assert_eq!(set.expects(), Some("NameOverride"));
        assert_eq!(set.permission(), Some(metadata::NODE_NAME_ADMIN));
        assert!(set.matches(
            &json!({"NameOverride":{"player_uuid":uuid,"field":"display","name":"Chat"}})
        ));
        assert!(!set.matches(&json!({"NameOverride":{"player_uuid":"other"}})));

        let event = json!({"NameOverride":{"player_name":"Alex","field":"display","name":"Chat","error":null}});
        assert_eq!(
            name_override_text(&event),
            "§aUpdated display name for Alex to: Chat"
        );
        let reset = json!({"NameOverride":{"player_name":"Alex","field":"profile","name":null,"error":null}});
        assert_eq!(
            name_override_text(&reset),
            "§aReset profile name for Alex to: Alex (will use Bluesky name after relog)"
        );
        let refused =
            json!({"NameOverride":{"error":"§cPlayer does not have an active Bluesky session"}});
        assert_eq!(
            name_override_text(&refused),
            "§cPlayer does not have an active Bluesky session"
        );

        let info = Request::NameInfo {
            player_uuid: uuid.into(),
            player_name: "Alex".into(),
        };
        assert_eq!(info.expects(), Some("NameInfo"));
        let shown = name_info_text(
            &json!({"NameInfo":{"player_name":"Alex","display":null,"profile":"Tab","handle":"alex.test"}}),
        );
        assert_eq!(
            shown,
            "§7Name info for §bAlex§7: display override §bnone§7, profile override §bTab§7, Bluesky handle §balex.test"
        );
    }

    #[test]
    fn bluesky_status_matches_the_worker_and_lays_out_atpcraft_lines() {
        let uuid = "00000000-0000-4000-8000-000000000001";
        let request = Request::BlueskyStatus {
            player_uuid: uuid.into(),
            player_name: "Alex".into(),
        };
        let wire: Value = serde_json::from_str(&request.command()).unwrap();
        assert_eq!(
            wire,
            serde_json::to_value(atmospheric::Command::BlueskyStatus {
                player_uuid: uuid.into(),
                player_name: "Alex".into(),
            })
            .unwrap()
        );
        assert_eq!(request.expects(), Some("BlueskyStatus"));
        assert!(
            request.matches(&json!({"BlueskyStatus":{"player_uuid":uuid,"state":"LoggedOut"}}))
        );
        assert!(
            !request.matches(&json!({"BlueskyStatus":{"player_uuid":"other","state":"LoggedOut"}}))
        );
        let signed_in = json!({"BlueskyStatus":{"state":{"LoggedIn":{"did":"did:plc:a","handle":"alex.test"}}}});
        assert_eq!(
            request.format(&signed_in),
            "§b§l═══ Bluesky Status ═══\n§7Account: §b@alex.test\n§7DID: §fdid:plc:a\n§7Session: §aSigned in\n§b§l══════════════════"
        );
        let not_linked = json!({"BlueskyStatus":{"state":"NotLinked"}});
        assert!(
            request
                .format(&not_linked)
                .contains("§7Account: §cnot linked — run §b/bluesky")
        );
        let failed = json!({"BlueskyStatus":{"state":{"Failed":{"message":"boom"}}}});
        assert!(request.format(&failed).contains("§7Session: §cboom"));
    }

    #[test]
    fn labeler_status_is_correlated_and_lists_the_counts() {
        let uuid = "00000000-0000-4000-8000-000000000001";
        let request = Request::LabelerStatus {
            player_uuid: uuid.into(),
        };
        let wire: Value = serde_json::from_str(&request.command()).unwrap();
        assert_eq!(
            wire,
            serde_json::to_value(atmospheric::Command::LabelerStatus {
                player_uuid: uuid.into(),
            })
            .unwrap()
        );
        assert_eq!(request.expects(), Some("LabelerStatus"));
        assert_eq!(request.permission(), Some(metadata::NODE_LABELER_ADMIN));
        assert!(request.matches(&json!({"LabelerStatus":{"player_uuid":uuid}})));
        assert!(!request.matches(&json!({"LabelerStatus":{"player_uuid":"other"}})));
        let event = json!({"LabelerStatus":{"did":"did:plc:labeler","labels_emitted":4,"active_labels":2,"subscribers":1}});
        assert_eq!(
            request.format(&event),
            "§b§l=== Labeler Status ===\n§aLabeler service: Enabled\n§7Labeler DID: §bdid:plc:labeler\n§7Total labels emitted: §b4\n§7Total active labels: §b2\n§7Live subscribers: §b1"
        );
    }

    #[test]
    fn link_and_gate_results_are_correlated() {
        let link = Request::Link {
            player_uuid: "uuid-a".into(),
            player_name: "A".into(),
        };
        assert!(link.matches(&json!({"BrowserLink":{"player_uuid":"uuid-a","url":"secret"}})));
        assert!(!link.matches(&json!({"BrowserLink":{"player_uuid":"uuid-b","url":"secret"}})));
        let skin = Request::SkinUpload {
            player_uuid: "uuid-a".into(),
            player_name: "A".into(),
        };
        assert!(skin.matches(&json!({"SkinUploadLink":{"player_uuid":"uuid-a","url":"secret"}})));
        assert!(!skin.matches(&json!({"SkinUploadLink":{"player_uuid":"uuid-b","url":"secret"}})));
        assert!(!skin.matches(&json!({"BrowserLink":{"player_uuid":"uuid-a","url":"secret"}})));
        let gate = Request::JoinGateCheck {
            request_id: 7,
            player_uuid: "uuid-a".into(),
            player_name: "A".into(),
        };
        assert!(gate.matches(&json!({"JoinGateDecision":{"request_id":7,"allowed":true}})));
        assert!(!gate.matches(&json!({"JoinGateDecision":{"request_id":8,"allowed":true}})));
    }

    #[test]
    fn notification_text_does_not_include_raw_json() {
        let event = json!({"Notifications":{"items":[{
            "reason":"mention","author_handle":"alice","text_snippet":"hello\nworld"
        }]}});
        assert!(
            Request::Notifications
                .format(&event)
                .contains("hello world")
        );
        assert!(!Request::Notifications.format(&event).contains('{'));
    }

    #[test]
    fn profile_text_reads_the_worker_profile_shape() {
        let event = json!({"Profile":{"subject":"bsky.app","profile":{
            "did":"did:plc:example","handle":"bsky.app","display_name":"Bluesky",
            "description":"official account\nline two","pronouns":null
        }}});
        let text = Request::Profile("bsky.app".into()).format(&event);
        assert!(
            text.contains("Bluesky (@bsky.app) did:plc:example"),
            "{text}"
        );
        assert!(text.contains("official account line two"), "{text}");
        assert!(!text.contains('\n'), "{text}");
    }
}
