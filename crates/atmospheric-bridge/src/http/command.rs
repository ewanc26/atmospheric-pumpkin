//! `POST /command`: queue one worker command.
//!
//! The body accepts either one stdio command line (serde externally tagged
//! [`atmospheric::Command`]) or an additive envelope:
//! `{"command": <Command>, "request_id": "<client-id>"}`. `requestId` is also
//! accepted. The envelope is bridge-only; the worker still receives only the
//! inner `Command`.
//!
//! Commands that replace settings, stop the worker or read a caller-supplied
//! path are refused with `403 command_denied`. Otherwise the reply is `202
//! Accepted` with the event cursor taken just before the command was queued,
//! the bridge `instance`, and a `request_id`. Read `/events?after=` that
//! cursor to see events caused around that command; matching journal entries
//! may include the same `request_id` as a best-effort correlation hint.

use atmospheric::Command;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use super::reply;
use super::router::AppState;
use crate::bridge::SendError;

#[derive(Debug, Serialize)]
struct AcceptedBody<'a> {
    accepted: bool,
    cursor: u64,
    instance: &'a str,
    request_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_request_id: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
struct CommandEnvelope {
    command: Command,
    #[serde(default, alias = "requestId")]
    request_id: Option<String>,
}

pub(super) async fn command(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Requiring application/json keeps browsers from sending a command as a
    // CORS "simple" request (text/plain or form bodies need no preflight).
    if !is_json(&headers) {
        return reply::error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type");
    }
    let (command, client_request_id) = match parse_command(&body) {
        Ok(parsed) => parsed,
        Err(error) => {
            return reply::error_with(StatusCode::BAD_REQUEST, "bad_command", error);
        }
    };
    if !is_allowed(&command) {
        return reply::error(StatusCode::FORBIDDEN, "command_denied");
    }
    match state.bridge.send(command, client_request_id.clone()) {
        Ok(accepted) => (
            StatusCode::ACCEPTED,
            Json(AcceptedBody {
                accepted: true,
                cursor: accepted.cursor,
                instance: state.bridge.instance(),
                request_id: &accepted.request_id,
                client_request_id: client_request_id.as_deref(),
            }),
        )
            .into_response(),
        Err(SendError::Stopped) => reply::error(StatusCode::SERVICE_UNAVAILABLE, "worker_stopped"),
    }
}

fn parse_command(body: &[u8]) -> Result<(Command, Option<String>), String> {
    if let Ok(command) = serde_json::from_slice::<Command>(body) {
        return Ok((command, None));
    }
    let envelope: CommandEnvelope =
        serde_json::from_slice(body).map_err(|error| error.to_string())?;
    Ok((
        envelope.command,
        normalize_client_request_id(envelope.request_id),
    ))
}

fn normalize_client_request_id(request_id: Option<String>) -> Option<String> {
    let request_id = request_id?;
    let trimmed = request_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(120).collect())
}

/// Commands a loopback client must never be able to drive. `SaveConfig` can
/// repoint the PDS and replace stored secrets, `Shutdown` belongs to the
/// supervisor's signal path, and the path commands read files from the worker
/// host rather than from the caller.
fn is_allowed(command: &Command) -> bool {
    !matches!(
        command,
        Command::SaveConfig { .. }
            | Command::Shutdown
            | Command::PostImage { .. }
            | Command::PostSkin { .. }
            | Command::SetProfileImage { .. }
    )
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denies_commands_that_can_replace_secrets_or_read_paths() {
        assert!(is_allowed(&Command::Login));
        assert!(is_allowed(&Command::ServerAccountStatus));
        assert!(is_allowed(&Command::PostText {
            text: "hello".into()
        }));
        assert!(!is_allowed(&Command::Shutdown));
        assert!(!is_allowed(&Command::PostImage {
            path: "/etc/passwd".into(),
            alt_text: String::new(),
            text: None,
            automatic: false,
        }));
        assert!(!is_allowed(&Command::PostSkin {
            skin_path: Some("/tmp/skin.png".into()),
            cape_path: None,
            model: "default".into(),
        }));
        assert!(!is_allowed(&Command::SetProfileImage {
            field: "avatar".into(),
            path: "/tmp/avatar.png".into(),
        }));
    }

    /// The per-player companion commands carry no caller-supplied file path:
    /// image and skin bytes arrive inline, so the path denylist must not
    /// swallow them. They use the same externally tagged wire as every other
    /// command (a serde-free game client writes this shape by hand).
    #[test]
    fn accepts_envelope_and_preserves_command_shape() {
        let body = br#"{"request_id":"client-1","command":"ServerAccountStatus"}"#;
        let (command, request_id) = parse_command(body).unwrap();
        assert!(matches!(command, Command::ServerAccountStatus));
        assert_eq!(request_id.as_deref(), Some("client-1"));

        let body = br#"{"requestId":"client-2","command":{"PostText":{"text":"hi"}}}"#;
        let (command, request_id) = parse_command(body).unwrap();
        assert!(matches!(command, Command::PostText { .. }));
        assert_eq!(request_id.as_deref(), Some("client-2"));
    }

    #[test]
    fn per_player_commands_are_allowed_and_keep_the_external_tag() {
        let uuid = "00000000-0000-4000-8000-000000000001";
        let commands = [
            Command::PlayerSessionStart {
                request_id: 1,
                player_uuid: uuid.into(),
                player_name: "Alex".into(),
                handle: "alex.test".into(),
            },
            Command::PlayerSessionStatus {
                request_id: 2,
                player_uuid: uuid.into(),
                player_name: "Alex".into(),
            },
            Command::PlayerSessionLogout {
                request_id: 3,
                player_uuid: uuid.into(),
            },
            Command::PlayerPostText {
                request_id: 4,
                player_uuid: uuid.into(),
                player_name: "Alex".into(),
                text: "hello".into(),
            },
            Command::PlayerPostImage {
                request_id: 5,
                player_uuid: uuid.into(),
                player_name: "Alex".into(),
                png_base64: "AA==".into(),
                alt_text: "screenshot".into(),
                text: None,
                automatic: false,
            },
            Command::PlayerPostSnapshot {
                request_id: 6,
                player_uuid: uuid.into(),
                player_name: "Alex".into(),
            },
            Command::PlayerFetchPlayerData {
                request_id: 7,
                player_uuid: uuid.into(),
                player_name: "Alex".into(),
            },
            Command::PlayerPublishSkin {
                request_id: 8,
                player_uuid: uuid.into(),
                player_name: "Alex".into(),
                png_base64: "AA==".into(),
                cape_base64: None,
                model: "default".into(),
            },
        ];
        for command in &commands {
            assert!(is_allowed(command), "{command:?}");
            let line = serde_json::to_string(&command).unwrap();
            assert!(!line.contains('\n'));
            let back: Command = serde_json::from_str(&line).unwrap();
            assert_eq!(format!("{back:?}"), format!("{command:?}"));
        }
        assert_eq!(
            serde_json::to_string(&commands[1]).unwrap(),
            r#"{"PlayerSessionStatus":{"request_id":2,"player_uuid":"00000000-0000-4000-8000-000000000001","player_name":"Alex"}}"#
        );
    }
}
