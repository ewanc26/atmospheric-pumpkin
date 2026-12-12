//! Versioned custom-payload relay for the Fabric companion.
//!
//! The companion never talks to the worker and never holds a bridge token.
//! It sends compact JSON commands to this module over `atmospheric:play`;
//! the scheduler sends correlated JSON replies back to the same player UUID.
//! Capability URLs travel only in the narrowly scoped
//! `PlayerSessionAuthorize` reply and are never logged or broadcast.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use pumpkin_plugin_api::Server;
use pumpkin_plugin_api::uuid;
use serde_json::{Value, json};

use crate::bridge::{event_kind, field, field_str, field_u64};

pub const CHANNEL: &str = "atmospheric:play";

const MAGIC: [u8; 4] = *b"ATMP";
const VERSION: u8 = 1;
const KIND_CLIENT: u8 = 0;
const KIND_SERVER: u8 = 1;
const HEADER: usize = 16;

/// Leave room under Minecraft's 32767-byte custom-payload cap.
pub const MAX_CHUNK: usize = 28672;
pub const MAX_CHUNKS: u16 = 4096;
pub const MAX_MESSAGE: usize = 8 * 1024 * 1024;
const ASSEMBLY_TTL: Duration = Duration::from_secs(60);

struct Chunk {
    id: u32,
    total: u16,
    index: u16,
    json: Vec<u8>,
}

struct Assembly {
    total: u16,
    parts: Vec<Option<Vec<u8>>>,
    bytes: usize,
    expires: Instant,
}

static ASSEMBLIES: OnceLock<Mutex<HashMap<(String, u32), Assembly>>> = OnceLock::new();

fn assemblies() -> &'static Mutex<HashMap<(String, u32), Assembly>> {
    ASSEMBLIES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn expired(map: &mut HashMap<(String, u32), Assembly>) {
    let now = Instant::now();
    map.retain(|_, assembly| assembly.expires > now);
}

fn reset(map: &mut HashMap<(String, u32), Assembly>, key: &(String, u32)) {
    map.remove(key);
}

/// Decode one envelope and, when it completes a message, return its JSON.
/// Bad envelopes, duplicates and oversized messages reset that message id.
pub fn collect(player_uuid: &str, data: &[u8]) -> Result<Option<String>, String> {
    let chunk = decode_chunk(data)?;
    let key = (player_uuid.to_owned(), chunk.id);
    let mut map = assemblies().lock().expect("companion assembly lock");
    expired(&mut map);

    if chunk.total == 1 {
        reset(&mut map, &key);
        return String::from_utf8(chunk.json)
            .map(Some)
            .map_err(|_| "companion payload is not UTF-8".to_string());
    }

    let bytes = chunk.json.len();
    if bytes
        .checked_mul(usize::from(chunk.total))
        .is_none_or(|total| total > MAX_MESSAGE)
    {
        reset(&mut map, &key);
        return Err("companion message is too large".to_string());
    }

    let insert = || Assembly {
        total: chunk.total,
        parts: vec![None; usize::from(chunk.total)],
        bytes: 0,
        expires: Instant::now() + ASSEMBLY_TTL,
    };

    let complete = {
        let assembly = match map.entry(key.clone()) {
            std::collections::hash_map::Entry::Vacant(entry) => entry.insert(insert()),
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
        };
        if assembly.total != chunk.total
            || assembly.expires <= Instant::now()
            || assembly.parts[usize::from(chunk.index)].is_some()
            || assembly.bytes.saturating_add(bytes) > MAX_MESSAGE
        {
            reset(&mut map, &key);
            return Err("invalid or duplicate companion chunk".to_string());
        }
        assembly.bytes += bytes;
        assembly.parts[usize::from(chunk.index)] = Some(chunk.json.clone());
        assembly.expires = Instant::now() + ASSEMBLY_TTL;
        assembly.parts.iter().all(Option::is_some)
    };

    if !complete {
        return Ok(None);
    }
    let assembly = map.remove(&key).expect("checked above");
    let mut message = Vec::with_capacity(assembly.bytes);
    for part in assembly.parts {
        message.extend_from_slice(&part.expect("all parts are present"));
    }
    String::from_utf8(message)
        .map(Some)
        .map_err(|_| "companion payload is not UTF-8".to_string())
}

fn decode_chunk(data: &[u8]) -> Result<Chunk, String> {
    decode_envelope(data, KIND_CLIENT)
}

fn decode_envelope(data: &[u8], expected_kind: u8) -> Result<Chunk, String> {
    if data.len() < HEADER {
        return Err("companion envelope is too short".to_string());
    }
    if data.get(..4) != Some(&MAGIC[..]) {
        return Err("companion envelope has bad magic".to_string());
    }
    if data[4] != VERSION {
        return Err("companion envelope has an unsupported version".to_string());
    }
    if data[5] != expected_kind {
        return Err("companion envelope has the wrong kind".to_string());
    }
    let id = u32::from_le_bytes(data[6..10].try_into().expect("four bytes"));
    let total = u16::from_le_bytes(data[10..12].try_into().expect("two bytes"));
    let index = u16::from_le_bytes(data[12..14].try_into().expect("two bytes"));
    let length = u16::from_le_bytes(data[14..16].try_into().expect("two bytes")) as usize;
    if data.len() != HEADER.saturating_add(length) {
        return Err("companion envelope length does not match its header".to_string());
    }
    if length > MAX_CHUNK {
        return Err("companion chunk is too large".to_string());
    }
    if total == 0 || total > MAX_CHUNKS || index >= total {
        return Err("companion chunk indexes are invalid".to_string());
    }
    Ok(Chunk {
        id,
        total,
        index,
        json: data[HEADER..].to_vec(),
    })
}

/// Split one server JSON reply into envelopes the companion can reassemble.
fn chunks(id: u32, message: &str) -> Result<Vec<Vec<u8>>, String> {
    let bytes = message.as_bytes();
    if bytes.len() > MAX_MESSAGE {
        return Err("companion reply is too large".to_string());
    }
    let total = bytes.len().div_ceil(MAX_CHUNK).max(1);
    if total > usize::from(MAX_CHUNKS) {
        return Err("companion reply has too many chunks".to_string());
    }
    let mut out = Vec::with_capacity(total);
    for (index, part) in bytes.chunks(MAX_CHUNK).enumerate() {
        let mut envelope = Vec::with_capacity(HEADER + part.len());
        envelope.extend_from_slice(&MAGIC);
        envelope.push(VERSION);
        envelope.push(KIND_SERVER);
        envelope.extend_from_slice(&id.to_le_bytes());
        envelope.extend_from_slice(&(total as u16).to_le_bytes());
        envelope.extend_from_slice(&(index as u16).to_le_bytes());
        envelope.extend_from_slice(&(part.len() as u16).to_le_bytes());
        envelope.extend_from_slice(part);
        out.push(envelope);
    }
    Ok(out)
}

/// Send a JSON reply only to the requesting player's Java client.
pub async fn send_json(server: &Server, player_uuid: &str, id: u64, message: Value) {
    // The JSON request id is a u64; the envelope carries its low 32 bits,
    // exactly as the Fabric companion sends it.
    let id = id as u32;
    let Some(player_id) = uuid::parse(player_uuid) else {
        return;
    };
    let Some(player) = server.get_player_by_uuid(player_id) else {
        return;
    };
    let Some(java) = player.as_java() else {
        return;
    };
    let Ok(message) = serde_json::to_string(&message) else {
        return;
    };
    let Ok(envelopes) = chunks(id, &message) else {
        return;
    };
    for envelope in envelopes {
        java.send_custom_payload(CHANNEL.to_string(), envelope)
            .await;
    }
}

pub async fn send_status(server: &Server, player_uuid: &str, id: u64, text: &str) {
    send_json(
        server,
        player_uuid,
        id,
        json!({"v":1,"type":"status","id":id,"text":text}),
    )
    .await;
}

pub async fn send_failed(server: &Server, player_uuid: &str, id: u64, message: &str) {
    send_json(
        server,
        player_uuid,
        id,
        json!({"v":1,"type":"session.failed","id":id,"message":redact_urls(message)}),
    )
    .await;
}

/// Translate one worker event into the companion's compact JSON event shape.
/// Only the listed per-player variants are relayed; every one of them carries
/// a UUID and request id, so no operator or nearby player receives the reply.
pub async fn relay_event(server: &Server, event: &Value) {
    let Some(kind) = event_kind(event) else {
        return;
    };
    let reply = match kind {
        "PlayerSessionAuthorize" => Some(json!({
            "v":1,
            "type":"session.authorize",
            "id":field_u64(event, kind, "request_id").unwrap_or(0),
            "url":field_str(event, kind, "url").unwrap_or_default(),
        })),
        "PlayerSessionStatus" => Some(json!({
            "v":1,
            "type":"status",
            "id":field_u64(event, kind, "request_id").unwrap_or(0),
            "text":session_state_text(field(event, kind, "state").unwrap_or(&Value::Null)),
        })),
        "PlayerSessionReady" => Some(json!({
            "v":1,
            "type":"session.ready",
            "id":field_u64(event, kind, "request_id").unwrap_or(0),
            "did":field_str(event, kind, "did").unwrap_or_default(),
            "handle":field_str(event, kind, "handle").unwrap_or_default(),
        })),
        "PlayerSessionFailed" => Some(json!({
            "v":1,
            "type":"session.failed",
            "id":field_u64(event, kind, "request_id").unwrap_or(0),
            "message":redact_urls(field_str(event, kind, "message").unwrap_or_default()),
        })),
        "PlayerPosted" => Some(json!({
            "v":1,
            "type":"posted",
            "id":field_u64(event, kind, "request_id").unwrap_or(0),
            "uri":field_str(event, kind, "uri").unwrap_or_default(),
        })),
        "PlayerDataFetched" => Some(json!({
            "v":1,
            "type":"playerdata.restore",
            "id":field_u64(event, kind, "request_id").unwrap_or(0),
            "version":field(event, kind, "version").cloned().unwrap_or(Value::Null),
            "aspects":field(event, kind, "aspects").cloned().unwrap_or_else(|| json!([])),
        })),
        "PlayerSkinImage" => Some(json!({
            "v":1,
            "type":"skin.image",
            "id":field_u64(event, kind, "request_id").unwrap_or(0),
            "did":field_str(event, kind, "did").unwrap_or_default(),
            "png_base64":field_str(event, kind, "png_base64").unwrap_or_default(),
            "model":field_str(event, kind, "model").unwrap_or("classic"),
        })),
        "PlayerStatus" => Some(json!({
            "v":1,
            "type":"status",
            "id":field_u64(event, kind, "request_id").unwrap_or(0),
            "text":redact_urls(field_str(event, kind, "text").unwrap_or_default()),
        })),
        _ => None,
    };
    let Some(reply) = reply else {
        return;
    };
    let Some(uuid) = field_str(event, kind, "player_uuid") else {
        return;
    };
    send_json(
        server,
        uuid,
        field_u64(event, kind, "request_id").unwrap_or(0),
        reply,
    )
    .await;
}

fn session_state_text(state: &Value) -> String {
    let redact = |text: &str| redact_urls(text);
    match state {
        Value::String(text) => redact(text),
        Value::Object(map) => match map.iter().next() {
            Some((name, body)) if name == "LoggedIn" => format!(
                "ATProto: @{handle} ({did})",
                handle = body
                    .get("handle")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown"),
                did = body.get("did").and_then(Value::as_str).unwrap_or("none")
            ),
            Some((name, body)) if name == "Failed" => redact(
                body.get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("session failed"),
            ),
            Some((name, _)) => redact(name),
            None => "ATProto: unknown session state".to_string(),
        },
        _ => "ATProto: unknown session state".to_string(),
    }
}

/// Replace whitespace-delimited http(s) URLs before text can reach a HUD,
/// chat, a kick reason or the log. Capability URLs are relayed only by the
/// dedicated `session.authorize` event.
fn redact_urls(text: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope(id: u32, total: u16, index: u16, json: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&MAGIC);
        out.push(VERSION);
        out.push(KIND_CLIENT);
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&total.to_le_bytes());
        out.extend_from_slice(&index.to_le_bytes());
        out.extend_from_slice(&(json.len() as u16).to_le_bytes());
        out.extend_from_slice(json);
        out
    }

    #[test]
    fn a_single_chunk_message_is_returned() {
        let bytes = envelope(7, 1, 0, br#"{"v":1,"type":"session.status","id":7}"#);
        assert_eq!(
            collect("uuid-a", &bytes).unwrap(),
            Some(r#"{"v":1,"type":"session.status","id":7}"#.to_string())
        );
    }

    #[test]
    fn chunks_are_reassembled_in_index_order() {
        let first = envelope(8, 2, 0, b"abc");
        let second = envelope(8, 2, 1, b"def");
        assert_eq!(collect("uuid-a", &first).unwrap(), None);
        assert_eq!(collect("uuid-a", &second).unwrap(), Some("abcdef".into()));
    }

    #[test]
    fn duplicate_and_oversized_chunks_reset_the_message() {
        assert!(collect("uuid-a", &envelope(9, 2, 0, b"abc")).is_ok());
        assert!(collect("uuid-a", &envelope(9, 2, 0, b"xyz")).is_err());
        // The duplicate reset the assembly; the remaining chunk starts a new
        // one and can still be completed by a fresh index-zero chunk.
        assert_eq!(collect("uuid-a", &envelope(9, 2, 1, b"def")).unwrap(), None);
        assert_eq!(
            collect("uuid-a", &envelope(9, 2, 0, b"abc")).unwrap(),
            Some("abcdef".into())
        );
    }

    #[test]
    fn bad_headers_are_rejected() {
        let mut bytes = envelope(10, 1, 0, b"{}");
        bytes[0] = b'X';
        assert!(collect("uuid-a", &bytes).is_err());
        let mut bytes = envelope(10, 1, 0, b"{}");
        bytes[5] = KIND_SERVER;
        assert!(collect("uuid-a", &bytes).is_err());
        let mut bytes = envelope(10, 1, 0, b"{}");
        bytes[15] = 3;
        assert!(collect("uuid-a", &bytes).is_err());
    }

    #[test]
    fn replies_fit_the_custom_payload_limit_and_round_trip() {
        let text = "x".repeat(MAX_CHUNK * 2 + 5);
        let envelopes = chunks(11, &text).unwrap();
        assert_eq!(envelopes.len(), 3);
        for (index, envelope) in envelopes.iter().enumerate() {
            assert!(envelope.len() <= 32767);
            let decoded = decode_envelope(envelope, KIND_SERVER).unwrap();
            assert_eq!(decoded.id, 11);
            assert_eq!(decoded.total, 3);
            assert_eq!(decoded.index, index as u16);
        }
    }

    #[test]
    fn status_text_never_emits_a_url() {
        let state = json!({"Failed":{"message":"try http://127.0.0.1/link/secret"}});
        let text = session_state_text(&state);
        assert!(!text.contains("http://"));
        assert!(!text.contains("secret"));
    }
}
