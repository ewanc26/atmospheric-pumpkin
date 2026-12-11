//! Shared plugin state for command, event and scheduler callbacks.
//!
//! Pumpkin re-enters the same WASM instance from several host calls. The
//! runtime is write-once and all mutable fields use atomics or short-lived
//! mutexes; no lock is held while a host call or a bridge request is in
//! flight. Game callbacks only enqueue [`Work`]; the scheduler owns every
//! socket read and write.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use pumpkin_plugin_api::Server;
use pumpkin_plugin_api::command::CommandSender;
use pumpkin_plugin_api::logging::{LogLevel, log};
use pumpkin_plugin_api::text::TextComponent;
use pumpkin_plugin_api::{Player, uuid};

use crate::bridge::Bridge;
use crate::config::settings::{ChatMirror, Loaded};
use crate::plugin::state::Config;

use super::{metadata, work::Request};

/// Write-once runtime installed by `on_load` before any callback is registered.
static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// How long a gate verdict is trusted before another check is requested. The
/// worker's browser links have their own expiry, so a cached URL is not kept
/// indefinitely.
const GATE_CACHE_TTL: Duration = Duration::from_secs(120);

/// One queued command and the player waiting for its formatted answer.
#[derive(Debug, Clone)]
pub struct Work {
    pub request: Request,
    pub target: Option<String>,
    /// The command was typed at the server console. Its result is logged
    /// only when `dev_console` is on.
    pub console: bool,
}

impl Work {
    pub fn fire_and_forget(request: Request) -> Self {
        Self {
            request,
            target: None,
            console: false,
        }
    }
}

/// Deliver a deferred result. A player target gets it in chat, unchanged, so
/// the player can use a link. A console command gets it in the log in dev
/// mode, with every URL withheld. Automatic work with neither is silent.
pub fn reply(server: &Server, target: Option<&str>, console: bool, text: impl AsRef<str>) {
    match target {
        Some(target) => tell_player(server, target, text),
        None if console => log(
            LogLevel::Info,
            &format!("[atmospheric] {}", redact_urls(text.as_ref())),
        ),
        None => {}
    }
}

/// Replace whitespace-delimited URLs before text can reach a log, kick or
/// action bar. Every one-time capability arrives as a URL, so this is
/// intentionally broad.
pub fn redact_urls(text: &str) -> String {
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

#[derive(Debug)]
struct Active {
    work: Work,
    since: Instant,
}

#[derive(Debug, Clone)]
struct GateVerdict {
    allowed: bool,
    message: String,
    expires: Instant,
}

pub fn install(config: &Config) {
    let _ = RUNTIME.set(Runtime::new(config));
}

pub fn runtime() -> &'static Runtime {
    RUNTIME
        .get()
        .expect("the atmospheric runtime was not installed")
}

pub struct Runtime {
    bridge: Option<Bridge>,
    chat_mirror: ChatMirror,
    dev_console: bool,
    operator_uuid: Option<String>,
    gate_required: bool,
    gate_enabled: Mutex<bool>,
    gate_sweep_seconds: Mutex<u64>,
    last_gate_sweep: Mutex<Instant>,
    labeler_sweep_seconds: u64,
    last_labeler_sweep: Mutex<Instant>,
    response_timeout: Duration,
    digest_seconds: u64,
    digest: Mutex<Option<String>>,
    last_refresh: Mutex<Instant>,
    last_digest: Mutex<Instant>,
    outbox: Mutex<VecDeque<Work>>,
    active: Mutex<Option<Active>>,
    gate_cache: Mutex<HashMap<String, GateVerdict>>,
    gate_requests: Mutex<HashMap<u64, String>>,
    seen_instance: Mutex<String>,
}

impl Runtime {
    fn new(config: &Config) -> Self {
        match config {
            Config::Ready(loaded) => Self::from_loaded(loaded),
            Config::Broken { gate_armed, .. } => Self {
                bridge: None,
                chat_mirror: ChatMirror::Off,
                dev_console: false,
                operator_uuid: None,
                gate_required: *gate_armed,
                // A broken file must refuse players immediately, before any
                // worker state can be read and cached.
                gate_enabled: Mutex::new(*gate_armed),
                gate_sweep_seconds: Mutex::new(0),
                last_gate_sweep: Mutex::new(Instant::now()),
                labeler_sweep_seconds: 0,
                last_labeler_sweep: Mutex::new(Instant::now()),
                response_timeout: Duration::from_secs(5),
                digest_seconds: 0,
                digest: Mutex::new(None),
                last_refresh: Mutex::new(Instant::now()),
                last_digest: Mutex::new(Instant::now()),
                outbox: Mutex::new(VecDeque::new()),
                active: Mutex::new(None),
                gate_cache: Mutex::new(HashMap::new()),
                gate_requests: Mutex::new(HashMap::new()),
                seen_instance: Mutex::new(String::new()),
            },
        }
    }

    fn from_loaded(loaded: &Loaded) -> Self {
        Self {
            bridge: Bridge::new(loaded).ok(),
            chat_mirror: loaded.settings.chat_mirror,
            dev_console: loaded.settings.dev_console,
            operator_uuid: loaded.settings.operator_uuid.clone(),
            gate_required: loaded.settings.join_gate,
            // Fail closed until `/state` confirms the worker's gate is off.
            gate_enabled: Mutex::new(loaded.settings.join_gate),
            gate_sweep_seconds: Mutex::new(0),
            last_gate_sweep: Mutex::new(Instant::now()),
            labeler_sweep_seconds: loaded.settings.labeler_sweep_seconds,
            last_labeler_sweep: Mutex::new(Instant::now()),
            response_timeout: Duration::from_millis(loaded.settings.response_timeout_ms),
            digest_seconds: loaded.settings.digest_seconds,
            digest: Mutex::new(None),
            last_refresh: Mutex::new(Instant::now()),
            last_digest: Mutex::new(Instant::now()),
            outbox: Mutex::new(VecDeque::new()),
            active: Mutex::new(None),
            gate_cache: Mutex::new(HashMap::new()),
            gate_requests: Mutex::new(HashMap::new()),
            seen_instance: Mutex::new(String::new()),
        }
    }

    /// The bridge, or a short error if the settings were broken or the client
    /// could not be constructed.
    pub fn bridge(&self) -> Result<&Bridge, String> {
        self.bridge
            .as_ref()
            .ok_or_else(|| "the atmospheric bridge is not configured".to_string())
    }

    pub fn response_timeout(&self) -> Duration {
        self.response_timeout
    }

    pub fn digest_seconds(&self) -> u64 {
        self.digest_seconds
    }

    pub fn chat_mirror(&self) -> ChatMirror {
        self.chat_mirror
    }

    pub fn gate_required(&self) -> bool {
        self.gate_required
    }

    pub fn gate_enabled(&self) -> bool {
        *self.gate_enabled.lock().expect("gate lock")
    }

    pub fn set_gate_enabled(&self, enabled: bool) {
        *self.gate_enabled.lock().expect("gate lock") = enabled;
    }

    pub fn set_gate_sweep_seconds(&self, seconds: u64) {
        *self.gate_sweep_seconds.lock().expect("gate sweep lock") = seconds;
    }

    /// Every write through the worker's one account needs the operator
    /// permission **and** the configured UUID. Without a UUID, no player can
    /// publish through that account, whatever their permission level.
    pub fn is_operator_player(&self, player: &Player) -> bool {
        operator_write_allowed(
            self.operator_uuid.as_deref(),
            &uuid::to_string(player.get_id()),
            player.has_permission(metadata::NODE_POST),
        )
    }

    /// A command sent by a player is checked against that player's UUID; the
    /// console has no player identity and keeps its existing operator access.
    /// Whether console-issued command results are logged (development only).
    pub fn dev_console(&self) -> bool {
        self.dev_console
    }

    pub fn may_write_as_operator(&self, sender: &CommandSender, server: &Server) -> bool {
        if !sender.has_permission(server, metadata::NODE_POST) {
            return false;
        }
        sender.as_player().is_none_or(|player| {
            operator_write_allowed(
                self.operator_uuid.as_deref(),
                &uuid::to_string(player.get_id()),
                player.has_permission(metadata::NODE_POST),
            )
        })
    }

    /// Which scheduler sweeps are due. Both clocks start at load, so a sweep
    /// runs once per configured period rather than on every scheduler tick.
    pub fn sweeps_due(&self) -> (bool, bool) {
        let gate_seconds = *self.gate_sweep_seconds.lock().expect("gate sweep lock");
        let gate = self.gate_enabled()
            && gate_seconds > 0
            && self
                .last_gate_sweep
                .lock()
                .expect("gate sweep clock")
                .elapsed()
                >= Duration::from_secs(gate_seconds);
        let labeler = self.labeler_sweep_seconds > 0
            && self
                .last_labeler_sweep
                .lock()
                .expect("labeler sweep clock")
                .elapsed()
                >= Duration::from_secs(self.labeler_sweep_seconds);
        (gate, labeler)
    }

    pub fn mark_sweeps(&self, gate: bool, labeler: bool) {
        if gate {
            *self.last_gate_sweep.lock().expect("gate sweep clock") = Instant::now();
        }
        if labeler {
            *self.last_labeler_sweep.lock().expect("labeler sweep clock") = Instant::now();
        }
    }

    pub fn set_digest(&self, text: String) {
        *self.digest.lock().expect("digest lock") = Some(text);
    }

    pub fn take_digest(&self) -> Option<String> {
        self.digest.lock().expect("digest lock").take()
    }

    /// Queue work from a game event handler. A full queue drops the oldest
    /// fire-and-forget notice, never a player's explicit command.
    pub fn queue(&self, work: Work) {
        let mut outbox = self.outbox.lock().expect("outbox lock");
        if outbox.len() >= 64 {
            outbox.pop_front();
        }
        outbox.push_back(work);
    }

    pub fn take_work(&self) -> Option<Work> {
        self.outbox.lock().expect("outbox lock").pop_front()
    }

    pub fn begin(&self, work: Work) -> bool {
        let mut active = self.active.lock().expect("active lock");
        if active.is_some() {
            return false;
        }
        *active = Some(Active {
            work,
            since: Instant::now(),
        });
        true
    }

    pub fn active(&self) -> Option<(Work, Instant)> {
        self.active
            .lock()
            .expect("active lock")
            .as_ref()
            .map(|active| (active.work.clone(), active.since))
    }

    /// Drop an answer that never arrived; the scheduler tells its player.
    pub fn expire_active(&self, timeout: Duration) -> Option<Work> {
        let mut active = self.active.lock().expect("active lock");
        let expired = active
            .as_ref()
            .is_some_and(|active| active.since.elapsed() >= timeout);
        if expired {
            active.take().map(|active| active.work)
        } else {
            None
        }
    }

    pub fn finish(&self) {
        *self.active.lock().expect("active lock") = None;
    }

    /// Drop cached state when the worker restarts. Old gate decisions must
    /// never admit a player under a new worker instance.
    pub fn sync_instance(&self) -> bool {
        let Some(bridge) = self.bridge.as_ref() else {
            return false;
        };
        let id = bridge.instance_id();
        if id.is_empty() {
            return false;
        }
        let mut seen = self.seen_instance.lock().expect("instance lock");
        if *seen == id {
            return false;
        }
        *seen = id;
        self.gate_cache.lock().expect("gate cache").clear();
        self.gate_requests.lock().expect("gate requests").clear();
        *self.active.lock().expect("active lock") = None;
        *self.last_gate_sweep.lock().expect("gate sweep clock") = Instant::now();
        *self.last_labeler_sweep.lock().expect("labeler sweep clock") = Instant::now();
        true
    }

    /// A trusted verdict for this UUID, if one has been cached recently.
    pub fn gate_verdict(&self, uuid: &str) -> Option<(bool, String)> {
        let mut cache = self.gate_cache.lock().expect("gate cache");
        let verdict = cache.get(uuid)?;
        if verdict.expires <= Instant::now() {
            cache.remove(uuid);
            return None;
        }
        Some((verdict.allowed, verdict.message.clone()))
    }

    pub fn cache_gate(&self, uuid: &str, allowed: bool, message: String) {
        self.gate_cache.lock().expect("gate cache").insert(
            uuid.to_string(),
            GateVerdict {
                allowed,
                message,
                expires: Instant::now() + GATE_CACHE_TTL,
            },
        );
    }

    pub fn note_gate_request(&self, request_id: u64, uuid: &str) {
        self.gate_requests
            .lock()
            .expect("gate requests")
            .insert(request_id, uuid.to_string());
    }

    pub fn take_gate_uuid(&self, request_id: u64) -> Option<String> {
        self.gate_requests
            .lock()
            .expect("gate requests")
            .remove(&request_id)
    }

    pub fn has_pending_gate(&self, uuid: &str) -> bool {
        self.gate_requests
            .lock()
            .expect("gate requests")
            .values()
            .any(|pending| pending == uuid)
    }

    /// True when the scheduler should ask the worker for fresh notifications.
    pub fn refresh_due(&self) -> bool {
        if self.digest_seconds == 0 {
            return false;
        }
        self.last_refresh.lock().expect("refresh lock").elapsed()
            >= Duration::from_secs(self.digest_seconds)
    }

    pub fn mark_refresh(&self) {
        *self.last_refresh.lock().expect("refresh lock") = Instant::now();
    }

    /// True when the cached digest should be shown again.
    pub fn digest_due(&self) -> bool {
        if self.digest_seconds == 0 {
            return false;
        }
        self.last_digest.lock().expect("digest lock").elapsed()
            >= Duration::from_secs(self.digest_seconds)
    }

    pub fn mark_digest(&self) {
        *self.last_digest.lock().expect("digest lock") = Instant::now();
    }

    /// True when the sender may use the worker's one account. Kept as an alias
    /// for callers that only have a `CommandSender`.
    pub fn is_operator(&self, sender: &CommandSender, server: &Server) -> bool {
        self.may_write_as_operator(sender, server)
    }
}

/// Send one chat line to a command sender.
pub fn tell(sender: &CommandSender, text: impl AsRef<str>) {
    sender.send_system_message(TextComponent::text(text.as_ref()));
}

/// Send a deferred result to the player who issued the request, if still
/// online. Capability URLs travel by this path only, never through the log.
pub fn tell_player(server: &Server, target: &str, text: impl AsRef<str>) {
    if let Some(player) = server.get_player_by_name(target) {
        player.send_system_message(TextComponent::text(text.as_ref()), false);
    }
}

/// Send one line to every online player that may use operator commands. Used
/// only for the notification digest; capability URLs and per-player results
/// are never broadcast.
pub fn tell_operators(server: &Server, text: impl AsRef<str>) {
    for player in server.get_all_players() {
        if player.has_permission(metadata::NODE_DIGEST) {
            player.show_actionbar(TextComponent::text(text.as_ref()));
        }
    }
}

/// The single decision behind every player-originated write through the
/// worker's one account. Both parts are required: a permission node alone is
/// not enough, and a UUID alone cannot bypass a revoked permission.
fn operator_write_allowed(operator_uuid: Option<&str>, player_uuid: &str, permitted: bool) -> bool {
    permitted && operator_uuid == Some(player_uuid)
}

#[cfg(test)]
mod tests {
    use super::operator_write_allowed;

    const OPERATOR: &str = "00000000-0000-4000-8000-000000000001";
    const OTHER: &str = "00000000-0000-4000-8000-000000000002";

    #[test]
    fn only_the_configured_operator_may_write() {
        assert!(operator_write_allowed(Some(OPERATOR), OPERATOR, true));
        assert!(!operator_write_allowed(Some(OPERATOR), OPERATOR, false));
        assert!(!operator_write_allowed(Some(OPERATOR), OTHER, true));
    }

    #[test]
    fn no_operator_uuid_disables_every_player_write() {
        assert!(!operator_write_allowed(None, OPERATOR, true));
        assert!(!operator_write_allowed(None, OTHER, true));
    }
}
