//! The loopback bridge client.
//!
//! It hand-builds the worker's externally tagged JSON `Command` wire format
//! and reads its `Event` stream. No AT Protocol code lives here: the plugin
//! never imports `crates/atmospheric`, never holds a PDS credential, and never
//! sees a stored file outside its own `config.json`.
//!
//! The transport is HTTP/1.1 over `std::net::TcpStream` (WASI 0.3 sockets),
//! so Pumpkin's `network.loopback` permission is enforced by the host at
//! connect time. `http.outbound` is not requested.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::endpoint::Endpoint;
use crate::config::settings::Loaded;

/// The largest response accepted from the bridge, including event pages.
const MAX_RESPONSE: usize = 8 * 1024 * 1024;
/// The largest response header block accepted.
const MAX_HEADERS: usize = 64 * 1024;

/// A parsed HTTP response from the bridge.
#[derive(Debug, Clone)]
struct Reply {
    status: u16,
    body: Vec<u8>,
}

/// A hung bridge must never occupy Pumpkin's sequential WASM store long
/// enough to delay a tick. Every socket wait is capped here, independently of
/// the (longer) logical command deadline tracked by the scheduler.
const MAX_CONNECT_WAIT: Duration = Duration::from_millis(50);
const MAX_READ_WAIT: Duration = Duration::from_millis(20);

/// A minimal HTTP/1.1 client for the loopback bridge.
struct Http {
    endpoint: Endpoint,
    token: String,
    connect_timeout: Duration,
    poll_timeout: Duration,
}

impl Http {
    fn new(loaded: &Loaded) -> Self {
        Self {
            endpoint: loaded.endpoint.clone(),
            // `Settings::validate` has already checked this is a clean token.
            token: loaded.settings.worker_token.clone().unwrap_or_default(),
            connect_timeout: Duration::from_millis(loaded.settings.connect_timeout_ms)
                .min(MAX_CONNECT_WAIT),
            poll_timeout: MAX_READ_WAIT,
        }
    }

    fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, String> {
        let reply = self.send("GET", path, None, self.poll_timeout)?;
        decode_json(reply)
    }

    fn post_json_short<T: DeserializeOwned>(&self, path: &str, body: &str) -> Result<T, String> {
        let reply = self.send("POST", path, Some(body), self.poll_timeout)?;
        decode_json(reply)
    }

    fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        read_timeout: Duration,
    ) -> Result<Reply, String> {
        // The endpoint parser rejects CRLF and non-literal hosts; `path` is
        // built internally from numeric values and fixed route names.
        let body = body.unwrap_or("");
        let mut request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nAccept: application/json\r\nUser-Agent: atmospheric-pumpkin/0.13\r\nConnection: close\r\n",
            self.endpoint.authority, self.token
        );
        if body.is_empty() {
            request.push_str("Content-Length: 0\r\n");
        } else {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        request.push_str("\r\n");
        request.push_str(body);

        let mut stream =
            TcpStream::connect_timeout(&self.endpoint.address, self.connect_timeout)
                .map_err(|error| format!("cannot reach the atmospheric bridge: {error}"))?;
        stream
            .set_read_timeout(Some(read_timeout))
            .map_err(|error| format!("cannot set the bridge read timeout: {error}"))?;
        stream
            .set_write_timeout(Some(read_timeout))
            .map_err(|error| format!("cannot set the bridge write timeout: {error}"))?;
        stream
            .write_all(request.as_bytes())
            .map_err(|error| format!("cannot send the bridge request: {error}"))?;
        read_reply(&mut stream)
    }
}

fn decode_json<T: DeserializeOwned>(reply: Reply) -> Result<T, String> {
    if reply.status != 200 && reply.status != 202 {
        let text = String::from_utf8_lossy(&reply.body);
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let detail = body
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| body.get("error").and_then(Value::as_str))
            .unwrap_or(text.trim());
        if detail.is_empty() {
            return Err(format!("the atmospheric bridge returned {}", reply.status));
        }
        return Err(format!(
            "the atmospheric bridge returned {}: {}",
            reply.status, detail
        ));
    }
    serde_json::from_slice(&reply.body)
        .map_err(|error| format!("bad reply from the atmospheric bridge: {error}"))
}

fn read_reply(stream: &mut TcpStream) -> Result<Reply, String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        stream
            .read_exact(&mut byte)
            .map_err(|error| format!("bridge closed before its headers: {error}"))?;
        head.push(byte[0]);
        if head.len() > MAX_HEADERS {
            return Err("bridge response headers are too large".into());
        }
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| "bridge sent a malformed status line".to_string())?;
    let status: u16 = status_line
        .parse()
        .map_err(|_| "bridge sent a malformed status code".to_string())?;

    let mut length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse::<usize>().ok();
        } else if name.eq_ignore_ascii_case("transfer-encoding")
            && value.trim().eq_ignore_ascii_case("chunked")
        {
            chunked = true;
        }
    }

    let body = if chunked {
        read_chunks(stream)?
    } else if let Some(length) = length {
        if length > MAX_RESPONSE {
            return Err("bridge response is too large".into());
        }
        let mut body = vec![0u8; length];
        stream
            .read_exact(&mut body)
            .map_err(|error| format!("bridge closed before its body: {error}"))?;
        body
    } else {
        let mut body = Vec::new();
        stream
            .take((MAX_RESPONSE + 1) as u64)
            .read_to_end(&mut body)
            .map_err(|error| format!("cannot read the bridge body: {error}"))?;
        if body.len() > MAX_RESPONSE {
            return Err("bridge response is too large".into());
        }
        body
    };
    Ok(Reply { status, body })
}

fn read_chunks(stream: &mut TcpStream) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    loop {
        let line = read_line(stream)?;
        let size_text = line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| "bridge sent a malformed chunk size".to_string())?;
        if size == 0 {
            // Consume the trailer block.
            loop {
                if read_line(stream)?.is_empty() {
                    break;
                }
            }
            break;
        }
        if body.len().saturating_add(size) > MAX_RESPONSE {
            return Err("bridge response is too large".into());
        }
        let mut chunk = vec![0u8; size + 2];
        stream
            .read_exact(&mut chunk)
            .map_err(|error| format!("bridge closed during a chunk: {error}"))?;
        body.extend_from_slice(&chunk[..size]);
    }
    Ok(body)
}

fn read_line(stream: &mut TcpStream) -> Result<String, String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        stream
            .read_exact(&mut byte)
            .map_err(|error| format!("bridge closed during a chunk: {error}"))?;
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
        if line.len() > MAX_HEADERS {
            return Err("bridge chunk header is too large".into());
        }
    }
    Ok(String::from_utf8_lossy(&line)
        .trim_end_matches('\r')
        .to_string())
}

#[derive(Debug, Deserialize)]
struct Ack {
    accepted: bool,
    instance: String,
}

#[derive(Debug, Deserialize)]
struct Snapshot {
    instance: String,
    cursor: u64,
    #[serde(default)]
    join_gate: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct Entry {
    event: Value,
}

#[derive(Debug, Deserialize)]
struct Page {
    events: Vec<Entry>,
    next: u64,
    #[serde(default)]
    reset: bool,
    #[serde(default)]
    stopped: bool,
    instance: String,
}

/// The high-level bridge: command acknowledgement, the event cursor, state
/// replay, and request ids that never repeat across a plugin reload.
pub struct Bridge {
    http: Http,
    cursor: Mutex<u64>,
    instance: Mutex<String>,
    /// Events read by one waiter that belonged to another in-flight call.
    /// They are kept here so the scheduler can still process them.
    pending: Mutex<Vec<Value>>,
    /// Serialises fetches: two re-entrant WASM callbacks must not read the
    /// same cursor position and duplicate events into `pending`.
    fetch_lock: Mutex<()>,
    next_request_id: AtomicU64,
}

impl Bridge {
    pub fn new(loaded: &Loaded) -> Result<Self, String> {
        let http = Http::new(loaded);
        // A time-based seed avoids reusing a decision id after a hot reload,
        // even though cursor checks already reject stale events.
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |elapsed| elapsed.as_nanos() as u64)
            | 1;
        Ok(Self {
            http,
            cursor: Mutex::new(0),
            instance: Mutex::new(String::new()),
            pending: Mutex::new(Vec::new()),
            fetch_lock: Mutex::new(()),
            next_request_id: AtomicU64::new(seed),
        })
    }

    /// Read the latest worker state and seed the cursor after load or reload.
    pub fn seed(&self) -> Result<Option<Value>, String> {
        let snapshot: Snapshot = self.http.get_json(&self.http.endpoint.route("state"))?;
        self.adopt_instance(&snapshot.instance);
        *self.cursor() = snapshot.cursor;
        Ok(snapshot.join_gate)
    }

    /// Queue one command with the short socket timeout. Its result is observed
    /// by a later scheduler poll; no game callback waits on the worker.
    pub fn send_short(&self, command: &str) -> Result<(), String> {
        let ack: Ack = self
            .http
            .post_json_short(&self.http.endpoint.route("command"), command)?;
        if !ack.accepted {
            return Err("the bridge did not accept the command".into());
        }
        self.adopt_instance(&ack.instance);
        Ok(())
    }

    fn adopt_instance(&self, instance: &str) {
        let mut current = self.instance.lock().expect("instance lock");
        if *current != instance {
            // A new worker process restarts its event numbering.
            *current = instance.to_string();
            *self.cursor.lock().expect("cursor lock") = 0;
        }
    }

    fn cursor(&self) -> MutexGuard<'_, u64> {
        self.cursor.lock().expect("cursor lock")
    }

    /// Read up to 256 new events and advance the cursor. `wait_ms` is always
    /// zero: a WASM guest call must not park the server's store on a worker.
    /// Read new events into the pending queue. The queue exists because a
    /// pre-login gate check and a command can overlap: whichever caller polls
    /// first must not throw away the other's answer.
    fn fetch(&self) -> Result<(), String> {
        let _fetch = self.fetch_lock.lock().expect("fetch lock");
        let after = *self.cursor();
        let path = format!(
            "{}?after={after}&wait_ms=0&limit=256",
            self.http.endpoint.route("events")
        );
        let page: Page = self.http.get_json(&path)?;
        if *self.instance.lock().expect("instance lock") != page.instance {
            self.adopt_instance(&page.instance);
            self.pending.lock().expect("pending lock").clear();
            return Ok(());
        }
        if page.reset {
            *self.cursor() = 0;
            self.pending.lock().expect("pending lock").clear();
            return Ok(());
        }
        if page.stopped {
            // Keep the cursor where it is. If the worker restarts, its new
            // instance id resets numbering and the queue is rebuilt.
            self.pending.lock().expect("pending lock").clear();
            return Ok(());
        }
        *self.cursor() = page.next;
        let mut pending = self.pending.lock().expect("pending lock");
        for event in page.events.into_iter().map(|entry| entry.event) {
            if pending.len() == 256 {
                pending.remove(0);
            }
            pending.push(event);
        }
        Ok(())
    }

    /// Drain all pending events to the scheduler.
    pub fn poll(&self) -> Result<Vec<Value>, String> {
        self.fetch()?;
        Ok(std::mem::take(
            &mut *self.pending.lock().expect("pending lock"),
        ))
    }

    /// The current worker instance, so the scheduler can drop cached gate
    /// decisions when the bridge restarts.
    pub fn instance_id(&self) -> String {
        self.instance.lock().expect("instance lock").clone()
    }

    pub fn next_request_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }
}

pub fn event_kind(event: &Value) -> Option<&str> {
    event.as_object()?.keys().next().map(String::as_str)
}

pub fn field<'a>(event: &'a Value, kind: &str, name: &str) -> Option<&'a Value> {
    event.get(kind)?.get(name)
}

pub fn field_str<'a>(event: &'a Value, kind: &str, name: &str) -> Option<&'a str> {
    field(event, kind, name).and_then(Value::as_str)
}

pub fn field_bool(event: &Value, kind: &str, name: &str) -> Option<bool> {
    field(event, kind, name).and_then(Value::as_bool)
}

pub fn field_u64(event: &Value, kind: &str, name: &str) -> Option<u64> {
    field(event, kind, name).and_then(Value::as_u64)
}

/// Build a unit command such as `"Login"`.
pub fn unit_command(name: &str) -> String {
    json!(name).to_string()
}

/// Build a one-field command such as `{"PostText":{"text":"hi"}}`.
pub fn command1<T: Serialize>(name: &str, key: &str, value: &T) -> String {
    json!({ name: { key: value } }).to_string()
}

/// Build a two-field command such as `{"VotePoll":{…}}`.
pub fn command2<T: Serialize, U: Serialize>(
    name: &str,
    first: (&str, &T),
    second: (&str, &U),
) -> String {
    json!({ name: { first.0: first.1, second.0: second.1 } }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_helpers_match_the_worker_protocol() {
        assert_eq!(unit_command("Login"), r#""Login""#);
        assert_eq!(
            command1("PostText", "text", &"hi"),
            r#"{"PostText":{"text":"hi"}}"#
        );
        assert_eq!(
            command2(
                "JoinGateCheck",
                ("request_id", &7),
                ("player_uuid", &"uuid")
            ),
            r#"{"JoinGateCheck":{"player_uuid":"uuid","request_id":7}}"#
        );
    }

    #[test]
    fn event_helpers_read_only_the_named_variant() {
        let event = json!({"JoinGateDecision":{"request_id":7,"allowed":false,"message":"no"}});
        assert_eq!(event_kind(&event), Some("JoinGateDecision"));
        assert_eq!(field_u64(&event, "JoinGateDecision", "request_id"), Some(7));
        assert_eq!(
            field_bool(&event, "JoinGateDecision", "allowed"),
            Some(false)
        );
        assert_eq!(field_str(&event, "JoinGateDecision", "message"), Some("no"));
        assert_eq!(field_str(&event, "Other", "message"), None);
    }

    /// The plugin hand-builds JSON so no AT Protocol code enters the WASM
    /// component. Host tests compare every command the plugin sends with the
    /// worker's real `Command` serde shape.
    #[test]
    fn hand_built_commands_match_the_worker_enums() {
        let subject = "did:plc:example";
        let text = "hello";
        let cases = [
            (
                unit_command("ServerAccountStatus"),
                serde_json::to_string(&atmospheric::Command::ServerAccountStatus).unwrap(),
            ),
            (
                unit_command("Login"),
                serde_json::to_string(&atmospheric::Command::Login).unwrap(),
            ),
            (
                unit_command("Logout"),
                serde_json::to_string(&atmospheric::Command::Logout).unwrap(),
            ),
            (
                unit_command("RefreshNotifications"),
                serde_json::to_string(&atmospheric::Command::RefreshNotifications).unwrap(),
            ),
            (
                unit_command("ColibriStart"),
                serde_json::to_string(&atmospheric::Command::ColibriStart).unwrap(),
            ),
            (
                command1("FetchProfile", "subject", &subject),
                serde_json::to_string(&atmospheric::Command::FetchProfile {
                    subject: subject.into(),
                })
                .unwrap(),
            ),
            (
                command1("PostText", "text", &text),
                serde_json::to_string(&atmospheric::Command::PostText { text: text.into() })
                    .unwrap(),
            ),
            (
                command1("ColibriNotice", "text", &text),
                serde_json::to_string(&atmospheric::Command::ColibriNotice { text: text.into() })
                    .unwrap(),
            ),
            (
                json!({ "PostChat": { "message": text, "automatic": true } }).to_string(),
                serde_json::to_string(&atmospheric::Command::PostChat {
                    message: text.into(),
                    automatic: true,
                })
                .unwrap(),
            ),
            (
                json!({
                    "JoinGateCheck": {
                        "request_id": 7u64,
                        "player_uuid": "uuid",
                        "player_name": "name",
                    }
                })
                .to_string(),
                serde_json::to_string(&atmospheric::Command::JoinGateCheck {
                    request_id: 7,
                    player_uuid: "uuid".into(),
                    player_name: "name".into(),
                })
                .unwrap(),
            ),
            (
                json!({
                    "StartBrowserLink": {
                        "player_uuid": "uuid",
                        "player_name": "name",
                    }
                })
                .to_string(),
                serde_json::to_string(&atmospheric::Command::StartBrowserLink {
                    player_uuid: "uuid".into(),
                    player_name: "name".into(),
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
}
