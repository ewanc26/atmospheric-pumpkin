//! Background worker thread: the only place network and disk I/O happens.
//!
//! The game side never awaits anything. It pushes [`Command`]s through one
//! channel and drains [`Event`]s from another once per tick; this thread owns
//! the tokio runtime, the AT Protocol agent, and the settings file under the
//! mod's own storage folder. Keeping that boundary is what makes the rest of
//! the crate testable without a game.

use crate::weather::intensity::Intensity;
use crate::{
    Command, Config, Event, ImagePostTarget, LabelerPlayer, LiveStatusEntry, PlayerAspect,
    PlayerSessionState, SweepPlayer, actions, card, chats,
    colibri::{self, ChannelRef, StreamEvent},
    error::AtmosphericError,
    graph, identity, interactions, labeler,
    notifications::{self, SeenCursor},
    oauth::{self, DpopState, SharedDpop},
    plc, poll,
    presence::{self, PlayerDigest},
    profiles, proof,
    records::{self, SnapshotRecord},
    rpg, servers,
    session::{self, Agent, SessionState, StoredSession},
    signing::{self, SigningKey},
    skins,
    social::triggers,
    tid::TidGen,
};
use base64::Engine as _;
use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::mpsc::{Receiver, Sender},
    time::{Duration, Instant},
};

/// The settings file's name inside the mod's storage folder.
pub const CONFIG_FILE: &str = "config.json";
/// The notification cursor's file, same folder.
pub const CURSOR_FILE: &str = "cursor.json";
/// The Ed25519 endorsement key for snapshot records, same folder (M6).
pub const SIGNING_KEY_FILE: &str = "signing-key.json";
/// The snapshot version counter, same folder (M6).
pub const SNAPSHOT_STATE_FILE: &str = "snapshot-state.json";
/// The persisted refresh token, same folder (session resume across restarts).
pub const SESSION_FILE: &str = "session.json";
/// The separate server account's persisted session (M25), same folder.
pub const SERVER_SESSION_FILE: &str = "server-session.json";
/// Per-player sessions for the Fabric companion, keyed by canonical UUID.
/// Kept apart from the original single-player files so existing installs are
/// unchanged.
pub const PLAYER_SESSIONS_FILE: &str = "player-sessions.json";
/// Local atpcraft-style name overrides, keyed by player UUID (`/atpcraft name`).
pub const NAME_OVERRIDES_FILE: &str = "name-overrides.json";
/// Where verified skin/cape blobs downloaded by M14 reads are saved.
pub const SKINS_DIR: &str = "skins";

/// How long the presence fallback waits for the game or a chat mod to emit a
/// join/leave line (M29), matching atpcraft's 3-second wait.
const COLIBRI_PRESENCE_WAIT: Duration = Duration::from_secs(3);

/// atpcraft's player message limit: at most this many player-authored writes
/// in a rolling window.
const COLIBRI_SEND_LIMIT: usize = 20;
/// The rolling window for [`COLIBRI_SEND_LIMIT`].
const COLIBRI_SEND_WINDOW: Duration = Duration::from_secs(60);
/// How far around the connection event the fallback looks for a handled line
/// (M29), matching atpcraft's 5-second window.
const COLIBRI_PRESENCE_WINDOW: Duration = Duration::from_secs(5);

/// How long the M38 login gate waits for the identity map and list read.
const JOIN_GATE_TIMEOUT: Duration = Duration::from_secs(5);
/// How many of the newest generic records the HUD shows (M44), matching the
/// M16 chat-history limit.
const RECORDS_HISTORY_LIMIT: usize = 5;

/// The aspect names M63 can restore, matching the atpcraft `Aspect` values
/// Horizon has full setters for.
const PLAYER_DATA_ASPECTS: [&str; 5] = [
    "inventory",
    "ender_chest",
    "equipment",
    "advancements",
    "stats",
];
/// A single aspect blob's cap, below the PDS upload limit and enough for a
/// real inventory/statistics JSON.
const MAX_ASPECT_BYTES: usize = 8 * 1024 * 1024;

/// How long the M42 online sweep waits for the list refresh and the per-player
/// link lookups. Longer than one login gate because it covers every online
/// player; a timeout kicks nobody.
const JOIN_GATE_SWEEP_TIMEOUT: Duration = Duration::from_secs(30);
const JOIN_GATE_NO_LIST: &str = "This server's Bluesky join gate has no whitelist list configured.";
const JOIN_GATE_UNLINKED: &str =
    "This server requires a linked Bluesky account. Contact the server operator.";
const JOIN_GATE_NOT_MEMBER: &str = "You are not on this server's Bluesky whitelist.";
const JOIN_GATE_UNAVAILABLE: &str =
    "Could not verify Bluesky whitelist membership. Try again shortly.";

/// The only allow is a linked DID on the configured list (M38).
enum JoinGateVerdict {
    Allowed,
    NotMember,
    Unlinked(String),
}

/// One player's atpcraft-style name overrides (`/atpcraft name`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
}

impl NameOverrides {
    fn is_empty(&self) -> bool {
        self.display.is_none() && self.profile.is_none()
    }
}

/// atpcraft's name rule: 1 to 16 ASCII letters, digits or underscores.
fn valid_minecraft_name(name: &str) -> bool {
    (1..=16).contains(&name.len()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Write a file that holds secrets (app password in `config.json`, the
/// session/refresh token and DPoP private key in `session.json`, the Ed25519
/// seed in `signing-key.json`) with owner-only permissions: 0600 on unix.
/// Other platforms have no portable mode API, so there the file is written
/// as-is (noted in the README's network-use section).
fn write_private(path: &std::path::Path, contents: impl AsRef<[u8]>) -> crate::error::Result<()> {
    std::fs::write(path, contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// What the worker needs besides the channels: where its files live.
#[derive(Debug, Clone)]
pub struct WorkerOptions {
    /// The mod's own storage folder (Horizon: `native_data_dir("atmospheric")`,
    /// i.e. `horizon-mods/.horizon-mod-data/atmospheric/`). Never a world save.
    pub storage_dir: PathBuf,
    /// Where handles and DIDs resolve for OAuth logins. The public services
    /// by default; tests point this at a stub.
    pub resolver: oauth::Resolver,
    /// Whether OAuth logins may spawn the system browser. Tests turn this
    /// off so `cargo test` never opens windows on the dev machine.
    pub launch_browser: bool,
    /// The public PLC directory the M60 labeler identity update reads. The
    /// default is `https://plc.directory`; tests point it at a stub.
    pub plc_directory: String,
}

impl WorkerOptions {
    pub fn new(storage_dir: impl Into<PathBuf>) -> Self {
        Self {
            storage_dir: storage_dir.into(),
            resolver: oauth::Resolver::default(),
            launch_browser: true,
            plc_directory: plc::PLC_DIRECTORY.into(),
        }
    }

    /// Do not spawn a browser for OAuth logins (tests, headless runs).
    pub fn no_browser(mut self) -> Self {
        self.launch_browser = false;
        self
    }
}

/// Spawn the worker thread.
///
/// `commands` is what the game sends us, `events` is what we report back, and
/// `options` says where the settings file lives. Dropping the command channel
/// (or sending [`Command::Shutdown`]) stops the thread cleanly.
pub fn spawn(
    commands: Receiver<Command>,
    events: Sender<Event>,
    options: WorkerOptions,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("atmospheric-worker".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build();
            let Ok(runtime) = runtime else {
                let _ = events.send(Event::Failed {
                    message: "could not start the worker runtime".into(),
                });
                return;
            };
            runtime.block_on(async move {
                // Bridge the blocking game-side channel into async land, so
                // the loop below can select on the notification timer (M4)
                // next to the commands. When the game side drops its sender,
                // this thread ends, `rx` yields `None`, and the loop exits.
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Command>();
                // Results of spawned OAuth logins (M8) come back here, so the
                // loop stays responsive while the browser is open.
                let (oauth_tx, mut oauth_rx) = tokio::sync::mpsc::unbounded_channel::<(
                    OAuthTarget,
                    crate::error::Result<oauth::OAuthLogin>,
                )>();
                let (colibri_tx, mut colibri_rx) =
                    tokio::sync::mpsc::unbounded_channel::<StreamEvent>();
                let bridge = std::thread::Builder::new()
                    .name("atmospheric-commands".into())
                    .spawn(move || {
                        while let Ok(command) = commands.recv() {
                            if tx.send(command).is_err() {
                                break;
                            }
                        }
                    });
                if let Err(error) = bridge {
                    let _ = events.send(Event::Failed {
                        message: format!("could not start the command bridge: {error}"),
                    });
                    return;
                }

                let mut worker = Worker::new(options, events, oauth_tx, colibri_tx);
                worker.emit(Event::Session(SessionState::LoggedOut));
                worker.emit_join_gate_state();
                // Relay Wind (#184): off unless `relay_wind_enabled`. The socket
                // runs in its own task on this runtime, and only band updates
                // come back to this loop.
                let (relay_tx, mut relay_rx) =
                    tokio::sync::mpsc::unbounded_channel::<crate::weather::intensity::Intensity>();
                let mut relay_armed = worker.start_relay(relay_tx);
                // M61: negate `online` labels left by an unclean game stop.
                // A no-op unless the labeler triggers are configured.
                worker.recover_labeler_online().await;
                // Resume persisted player and server sessions (refresh
                // tokens) if there are any.
                worker.try_resume().await;
                worker.try_resume_server().await;
                worker.try_resume_player_sessions().await;
                // The notification poll timer (M4): ticks at the configured
                // interval once logged in; before that the ticks are no-ops.
                let mut poll =
                    tokio::time::interval(Duration::from_secs(worker.poll_interval_secs));
                poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                // The server-account token refresh (M50): the first check runs
                // after one period, matching atpcraft's scheduled refresher.
                let refresh_period = server_token_refresh_period(worker.server_token_refresh_secs);
                let mut server_token_refresh = tokio::time::interval_at(
                    tokio::time::Instant::now() + refresh_period,
                    refresh_period,
                );
                server_token_refresh
                    .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tokio::select! {
                        command = rx.recv() => {
                            match command {
                                Some(Command::Shutdown) | None => break,
                                Some(command) => {
                                    let login = matches!(command, Command::Login);
                                    worker.handle(command).await;
                                    if login && worker.is_logged_in() {
                                        poll = tokio::time::interval(Duration::from_secs(
                                            worker.poll_interval_secs,
                                        ));
                                        poll.set_missed_tick_behavior(
                                            tokio::time::MissedTickBehavior::Delay,
                                        );
                                    }
                                }
                            }
                        }
                        result = oauth_rx.recv() => {
                            match result {
                                Some((target, Ok(login))) => {
                                    let is_server = matches!(target, OAuthTarget::Server);
                                    worker.finish_login_oauth(target, login).await;
                                    if worker.is_logged_in() {
                                        poll = tokio::time::interval(Duration::from_secs(
                                            worker.poll_interval_secs,
                                        ));
                                        poll.set_missed_tick_behavior(
                                            tokio::time::MissedTickBehavior::Delay,
                                        );
                                    }
                                    if is_server && worker.server_agent.is_some() {
                                        let period = server_token_refresh_period(
                                            worker.server_token_refresh_secs,
                                        );
                                        server_token_refresh = tokio::time::interval_at(
                                            tokio::time::Instant::now() + period,
                                            period,
                                        );
                                        server_token_refresh.set_missed_tick_behavior(
                                            tokio::time::MissedTickBehavior::Delay,
                                        );
                                    }
                                }
                                Some((target, Err(error))) => match target {
                                    OAuthTarget::Player => worker.emit(Event::Session(
                                        SessionState::Failed {
                                            message: error.to_string(),
                                        },
                                    )),
                                    OAuthTarget::Server => worker.emit_server_account(
                                        SessionState::Failed {
                                            message: error.to_string(),
                                        },
                                    ),
                                    OAuthTarget::PlayerSession {
                                        request_id,
                                        player_uuid,
                                        ..
                                    } => worker.emit(Event::PlayerSessionFailed {
                                        request_id,
                                        player_uuid,
                                        message: redact_capability_urls(&error.to_string()),
                                    }),
                                },
                                None => {}
                            }
                        }
                        update = colibri_rx.recv() => {
                            if let Some(update) = update {
                                worker.handle_colibri_update(update).await;
                            }
                        }
                        band = relay_rx.recv(), if relay_armed => {
                            match band {
                                Some(intensity) => worker.emit(Event::RelayWind { intensity }),
                                None => relay_armed = false,
                            }
                        }
                        _ = poll.tick() => {
                            worker.poll_notifications(false).await;
                        }
                        _ = server_token_refresh.tick() => {
                            worker.refresh_server_token().await;
                        }
                    }
                }
            });
        })
        .expect("spawn the atmospheric worker thread")
}

/// The persisted snapshot counter (see [`SNAPSHOT_STATE_FILE`]).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct SnapshotState {
    version: i64,
}

/// Which session a finished OAuth login belongs to (M25, per-player #P1).
#[derive(Debug, Clone, PartialEq, Eq)]
enum OAuthTarget {
    Player,
    Server,
    PlayerSession {
        request_id: u64,
        player_uuid: String,
        player_name: String,
    },
}

/// Persisted per-player sessions. The version field allows a future additive
/// migration without touching `session.json` or `server-session.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct StoredPlayerSessions {
    #[serde(default)]
    version: u8,
    #[serde(default)]
    sessions: HashMap<String, StoredSession>,
}

/// One live player session owned by the worker. The DPoP key and refresh
/// token never leave this process; the game plugin only sees status events.
struct PlayerSession {
    // `Option` only while one write is temporarily using this agent on the
    // worker's shared code path; between commands every live session has one.
    agent: Option<Agent>,
    did: String,
    handle: String,
    stored: StoredSession,
    dpop: SharedDpop,
}

/// A temporarily removed player session plus the worker's previous single
/// session fields. Restored after every player-scoped write so the original
/// operator session and server account are never lost.
struct SessionSwap {
    uuid: String,
    player: PlayerSession,
    agent: Option<Agent>,
    did: Option<String>,
    dpop: SharedDpop,
    stored_session: Option<StoredSession>,
    identifier: String,
}

/// Cached member DIDs for one list/AppView pair (M52).
/// An in-memory Counting Stones ballot box (#193). Kept only in the worker:
/// the game never sees a private ballot or the signing key, and receipts are
/// handed back one at a time to the linked DID that cast them.
struct PollState {
    question: String,
    options: Vec<String>,
    closes_at: String,
    ballots: Vec<poll::ballot::Ballot>,
    voters: HashSet<String>,
    receipts: Vec<poll::ballot::Receipt>,
    published_uri: Option<String>,
}

impl PollState {
    fn new(question: String, options: Vec<String>, closes_at: String) -> Self {
        Self {
            question,
            options,
            closes_at,
            ballots: Vec::new(),
            voters: HashSet::new(),
            receipts: Vec::new(),
            published_uri: None,
        }
    }
}

struct ListCache {
    appview: String,
    list: String,
    members: Vec<String>,
    fetched_at: Instant,
}

impl ListCache {
    /// A cache entry is fresh only for the same AppView and canonical list,
    /// and strictly inside the TTL. `0` therefore always refreshes.
    fn is_fresh(&self, appview: &str, list: &str, ttl_seconds: u64, now: Instant) -> bool {
        self.appview == appview
            && self.list == list
            && now.saturating_duration_since(self.fetched_at) < Duration::from_secs(ttl_seconds)
    }
}

/// The worker's state: the agent and DID once logged in, plus its files.
struct Worker {
    storage_dir: PathBuf,
    agent: Option<Agent>,
    did: Option<String>,
    cursor: SeenCursor,
    poll_interval_secs: u64,
    /// Seconds between proactive server-account token refreshes (M50).
    server_token_refresh_secs: u64,
    /// TID generator for record keys (chat records, later more).
    tid: TidGen,
    /// `post_chat_messages` from the settings file, refreshed at login.
    post_chat_messages: bool,
    /// `player_data_sync_enabled` from the settings file (M68): gates the
    /// automatic logout-capture and join-restore commands. Refreshed at login.
    player_data_sync_enabled: bool,
    /// `post_death_messages` from the settings file, refreshed at login.
    post_death_messages: bool,
    /// `post_achievement_messages` from the settings file, refreshed at login.
    post_achievement_messages: bool,
    /// `post_screenshots` from the settings file (#182): gates automatic F2
    /// screenshot posts. Refreshed at login.
    post_screenshots: bool,
    /// `image_post_target` from the settings file (#183): which network
    /// receives image posts. Refreshed at login.
    image_post_target: ImagePostTarget,
    /// `persist_session` from the settings file, refreshed at login.
    persist_session: bool,
    /// The persisted session, if any, for resuming across restarts.
    stored_session: Option<StoredSession>,
    /// The separate server account's agent, DID and handle (M25).
    server_agent: Option<Agent>,
    server_did: Option<String>,
    server_handle: Option<String>,
    /// The persisted server-account session, if any.
    server_stored_session: Option<StoredSession>,
    /// Live sessions for linked players, keyed by canonical UUID.
    player_sessions: HashMap<String, PlayerSession>,
    /// Persisted per-player sessions, loaded at startup and saved on change.
    stored_player_sessions: StoredPlayerSessions,
    /// DPoP state for the server account, separate from the player's.
    server_dpop: SharedDpop,
    /// `chat_server_id` from the settings file, refreshed at login.
    chat_server_id: String,
    /// The login identifier, kept so snapshots can default the username.
    identifier: String,
    /// The endorsement signing key, loaded/generated on first snapshot (M6).
    signing_key: Option<SigningKey>,
    /// The last published snapshot version (anti-rollback), persisted.
    snapshot_version: i64,
    /// Open/published Counting Stones polls (#193), keyed by the caller's id.
    polls: HashMap<String, PollState>,
    /// The shared DPoP state (OAuth mode): installed into every agent built
    /// here, and updated when the access token is refreshed.
    dpop: SharedDpop,
    /// The HTTP client for the raw OAuth calls (resolution, PAR, token).
    http: reqwest::Client,
    /// Cached list members for M52.
    list_cache: Option<ListCache>,
    /// Where handles/DIDs resolve for OAuth logins.
    resolver: oauth::Resolver,
    /// Whether OAuth logins may spawn the system browser.
    launch_browser: bool,
    /// Where the M60 labeler identity update reads the account's PLC operation.
    plc_directory: String,
    /// Where spawned OAuth logins report their result and target.
    oauth_tx:
        tokio::sync::mpsc::UnboundedSender<(OAuthTarget, crate::error::Result<oauth::OAuthLogin>)>,
    events: Sender<Event>,
    /// The socket loop reports connection and message events here.
    colibri_tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
    colibri_channel: Option<ChannelRef>,
    colibri_connected: bool,
    colibri_task: Option<tokio::task::JoinHandle<()>>,
    /// AT-URIs this worker wrote, so the stream echo does not repeat them.
    colibri_sent: VecDeque<String>,
    /// The last join, leave and blank/hidden lines used by the M29 presence
    /// fallback, with the same 5-second window semantics as atpcraft.
    colibri_last_join: Option<Instant>,
    colibri_last_leave: Option<Instant>,
    colibri_last_blank: Option<Instant>,
    /// When the current bridge generation started. A fallback scheduled before
    /// a restart must not write into the new channel.
    colibri_started_at: Option<Instant>,
    /// Whether the local player's Colibri profile was checked for this bridge
    /// session (M30).
    colibri_profile_checked: bool,
    /// Whether the local player's own Colibri membership was repaired for this
    /// bridge session (M32).
    colibri_player_membership_checked: bool,
    /// Player-authored Colibri messages inside the rolling send window (M31).
    colibri_send_times: VecDeque<Instant>,
    /// The DID the current `colibri_send_times` window belongs to.
    colibri_rate_did: Option<String>,
}

/// Whether a due connection-event fallback still needs a notice. Only the last
/// line of each kind matters; a blank line counts for both join and leave.
fn presence_notice_needed(
    last_join: Option<Instant>,
    last_leave: Option<Instant>,
    last_blank: Option<Instant>,
    kind: &str,
    at: Instant,
) -> bool {
    let last_kind = match kind {
        "join" => last_join,
        "leave" => last_leave,
        _ => return false,
    };
    let within = |time: Option<Instant>| {
        time.is_some_and(|time| {
            time <= at + COLIBRI_PRESENCE_WINDOW && at <= time + COLIBRI_PRESENCE_WINDOW
        })
    };
    !within(last_kind) && !within(last_blank)
}

/// Whether one more player-authored Colibri write fits in the rolling window.
/// Expired timestamps are dropped first, so a send at exactly 60 seconds is
/// allowed. This mirrors atpcraft's `ColibriRateLimiter`.
fn colibri_send_allowed(hits: &mut VecDeque<Instant>, now: Instant) -> bool {
    while hits
        .front()
        .is_some_and(|hit| now.duration_since(*hit) >= COLIBRI_SEND_WINDOW)
    {
        hits.pop_front();
    }
    if hits.len() >= COLIBRI_SEND_LIMIT {
        return false;
    }
    hits.push_back(now);
    true
}

/// The server profile's display name (M49): `server_name`, or atpcraft's
/// client-name fallback when it is blank.
fn server_profile_name(config: &Config) -> String {
    if config.server_name.is_empty() {
        config.client_name.clone()
    } else {
        config.server_name.clone()
    }
}

/// The pinned Horizon revision from the committed compatibility manifest
/// (M69). It is the single validated build target, so the card always names the
/// exact engine this worker was cut against. A malformed manifest yields no
/// revision rather than an unverifiable one.
fn pinned_engine_revision() -> Option<String> {
    const COMPAT: &str = include_str!("../../../../compatibility.json");
    let value: serde_json::Value = serde_json::from_str(COMPAT).ok()?;
    value
        .get("horizon_revision")?
        .as_str()
        .filter(|revision| {
            revision.len() == card::record::CARD_REVISION_LEN
                && revision
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
        .map(str::to_owned)
}

/// The server profile's capabilities (M49): an explicit override wins;
/// otherwise derive the features that are actually implemented. `skin-sync`
/// is always present (M9/M14); `join-gate` appears when the gate is armed;
/// `labeler` appears when the M59 declaration is enabled; `player-data-sync`
/// appears when the M35 identity service is configured for M63.
fn server_profile_capabilities(config: &Config) -> Vec<String> {
    if !config.server_capabilities.is_empty() {
        return config.server_capabilities.clone();
    }
    let mut capabilities = Vec::new();
    if config.join_gate_enabled {
        capabilities.push("join-gate".into());
    }
    capabilities.push("skin-sync".into());
    if !config.server_api_url.trim().is_empty() {
        capabilities.push("player-data-sync".into());
    }
    if config.labeler_enabled {
        capabilities.push("labeler".into());
    }
    capabilities
}

/// The M50 server-token refresh period, floored at one second like atpcraft.
fn server_token_refresh_period(seconds: u64) -> Duration {
    Duration::from_secs(seconds.max(1))
}

impl Worker {
    fn new(
        options: WorkerOptions,
        events: Sender<Event>,
        oauth_tx: tokio::sync::mpsc::UnboundedSender<(
            OAuthTarget,
            crate::error::Result<oauth::OAuthLogin>,
        )>,
        colibri_tx: tokio::sync::mpsc::UnboundedSender<StreamEvent>,
    ) -> Self {
        // The seen-cursor persists across restarts, so old notifications are
        // not re-shown; a missing file just means "everything is new".
        let cursor = std::fs::read_to_string(options.storage_dir.join(CURSOR_FILE))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        let snapshot_version =
            std::fs::read_to_string(options.storage_dir.join(SNAPSHOT_STATE_FILE))
                .ok()
                .and_then(|raw| serde_json::from_str::<SnapshotState>(&raw).ok())
                .map(|state| state.version)
                .unwrap_or(0);
        let stored_session = std::fs::read_to_string(options.storage_dir.join(SESSION_FILE))
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok());
        let server_stored_session =
            std::fs::read_to_string(options.storage_dir.join(SERVER_SESSION_FILE))
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok());
        let stored_player_sessions =
            std::fs::read_to_string(options.storage_dir.join(PLAYER_SESSIONS_FILE))
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default();
        Self {
            storage_dir: options.storage_dir,
            agent: None,
            did: None,
            cursor,
            poll_interval_secs: Config::default().poll_interval_secs,
            server_token_refresh_secs: Config::default()
                .server_account_token_refresh_seconds
                .max(1),
            tid: TidGen::new(),
            post_chat_messages: false,
            player_data_sync_enabled: false,
            post_death_messages: false,
            post_achievement_messages: false,
            post_screenshots: false,
            image_post_target: ImagePostTarget::Bluesky,
            persist_session: true,
            stored_session,
            server_agent: None,
            server_did: None,
            server_handle: None,
            server_stored_session,
            player_sessions: HashMap::new(),
            stored_player_sessions,
            server_dpop: oauth::new_shared_dpop(),
            chat_server_id: Config::default().chat_server_id,
            identifier: String::new(),
            signing_key: None,
            snapshot_version,
            polls: HashMap::new(),
            dpop: oauth::new_shared_dpop(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            list_cache: None,
            resolver: options.resolver.clone(),
            launch_browser: options.launch_browser,
            plc_directory: options.plc_directory.clone(),
            oauth_tx,
            events,
            colibri_tx,
            colibri_channel: None,
            colibri_connected: false,
            colibri_task: None,
            colibri_sent: VecDeque::new(),
            colibri_last_join: None,
            colibri_last_leave: None,
            colibri_last_blank: None,
            colibri_started_at: None,
            colibri_profile_checked: false,
            colibri_player_membership_checked: false,
            colibri_send_times: VecDeque::new(),
            colibri_rate_did: None,
        }
    }

    fn is_logged_in(&self) -> bool {
        self.agent.is_some() && self.did.is_some()
    }

    fn config_path(&self) -> PathBuf {
        self.storage_dir.join(CONFIG_FILE)
    }

    /// Starts Relay Wind (#184) when it is enabled and returns whether the band
    /// channel is live. Nothing starts, and no socket opens, when it is off. An
    /// invalid endpoint is reported to the game and nothing starts.
    fn start_relay(&self, bands: tokio::sync::mpsc::UnboundedSender<Intensity>) -> bool {
        let Ok(config) = self.load_config() else {
            return false;
        };
        match crate::relay::client::plan(&config) {
            Ok(Some(url)) => {
                tokio::spawn(crate::relay::client::run(url, bands));
                true
            }
            Ok(None) => false,
            Err(message) => {
                self.fail(message);
                false
            }
        }
    }

    /// Read the settings file. Only this module touches disk.
    fn load_config(&self) -> crate::error::Result<Config> {
        let raw = std::fs::read_to_string(self.config_path())?;
        Config::from_json(&raw)
    }

    /// Write the settings file, creating the mod's storage folder if needed.
    /// It holds the app password, so it is written owner-only (0600 on unix).
    fn save_config(&self, config: &Config) -> crate::error::Result<()> {
        std::fs::create_dir_all(&self.storage_dir)?;
        write_private(&self.config_path(), config.to_json()?)?;
        Ok(())
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn fail(&self, message: impl Into<String>) {
        self.emit(Event::Failed {
            message: message.into(),
        });
    }

    async fn handle(&mut self, command: Command) {
        match command {
            Command::Shutdown => {} // the loop breaks on this
            Command::SaveConfig { config } => {
                if let Err(error) = self.save_config(&config) {
                    self.fail(format!("could not save the settings file: {error}"));
                } else {
                    self.emit_join_gate_state();
                }
            }
            Command::Login => self.login().await,
            Command::LoginOAuth { handle } => self.start_login_oauth(handle),
            Command::LoginServerOAuth { handle } => self.start_server_login_oauth(handle),
            Command::ServerAccountStatus => self.emit_server_account_status(),
            Command::LogoutServerAccount => self.logout_server_account(),
            Command::LabelerIdentityStatus => self.emit_labeler_identity_status().await,
            Command::LabelerStatus { player_uuid } => self.emit_labeler_status(&player_uuid).await,
            Command::RequestLabelerPlcSignature => self.request_labeler_plc_signature().await,
            Command::SubmitLabelerPlcUpdate { token } => {
                match self.submit_labeler_plc_update(&token).await {
                    Ok(did) => self.emit(Event::Status(format!(
                        "atmospheric: PLC update submitted for {did}; the labeler is now discoverable through its DID document"
                    ))),
                    Err(error) => self.fail(format!("could not update the labeler identity: {error}")),
                }
            }
            Command::ColibriStart => self.start_colibri().await,
            Command::ColibriReconnect => self.reconnect_colibri().await,
            Command::ColibriStop => self.stop_colibri(true),
            Command::ColibriStatus => self.emit_colibri(None),
            Command::ColibriSend { text, automatic } => self.send_colibri(&text, automatic).await,
            Command::ColibriNotice { text } => self.send_colibri_notice(&text).await,
            Command::ColibriHandled { kind } => self.mark_colibri_handled(kind.as_deref()),
            Command::ColibriPresence { kind, text } => self.schedule_colibri_fallback(&kind, text),
            Command::ColibriPlayerJoined {
                player_uuid,
                player_name,
            } => {
                self.check_remote_colibri_profile(&player_uuid, &player_name)
                    .await
            }
            Command::CheckPlayerProfile {
                player_uuid,
                player_name,
            } => self.check_player_profile(&player_uuid, &player_name).await,
            Command::NameOverride {
                player_uuid,
                player_name,
                field,
                name,
            } => {
                self.name_override(&player_uuid, &player_name, &field, name)
                    .await
            }
            Command::NameInfo {
                player_uuid,
                player_name,
            } => self.name_info(&player_uuid, &player_name).await,
            Command::BlueskyStatus {
                player_uuid,
                player_name,
            } => {
                let state = self.player_session_state(&player_uuid, &player_name).await;
                self.emit(Event::BlueskyStatus {
                    player_uuid,
                    player_name,
                    state,
                });
            }
            Command::ClaimServerLink { code } => self.claim_server_link(&code).await,
            Command::StartBrowserLink {
                player_uuid,
                player_name,
            } => self.start_browser_link(&player_uuid, &player_name).await,
            Command::StartSkinUpload {
                player_uuid,
                player_name,
            } => self.start_skin_upload(&player_uuid, &player_name).await,
            Command::SetProfileField { field, value } => {
                self.ensure_oauth_fresh().await;
                match self.set_profile_field(&field, &value).await {
                    Ok(uri) => self.emit(Event::ProfileUpdated { field, uri }),
                    Err(error) => self.fail(format!("could not update the profile: {error}")),
                }
            }
            Command::SetProfileImage { field, path } => {
                self.ensure_oauth_fresh().await;
                match self.set_profile_image(&field, &path).await {
                    Ok(uri) => self.emit(Event::ProfileUpdated { field, uri }),
                    Err(error) => self.fail(format!("could not update the profile image: {error}")),
                }
            }
            Command::PostText { text } => {
                self.ensure_oauth_fresh().await;
                let result = match (&self.agent, &self.did) {
                    (Some(agent), Some(did)) => actions::post_text(agent, did, &text).await,
                    _ => Err(AtmosphericError::NotLoggedIn),
                };
                match result {
                    Ok(uri) => self.emit(Event::Posted { uri }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::PostImage {
                path,
                alt_text,
                text,
                automatic,
            } => {
                // Hook-originated screenshots only publish when the setting
                // says so; the manual keybind always does (#182).
                if automatic && !self.post_screenshots {
                    return;
                }
                self.ensure_oauth_fresh().await;
                match self.post_image(&path, &alt_text, text.as_deref()).await {
                    Ok(uri) => self.emit(Event::Posted { uri }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::RefreshNotifications => {
                self.ensure_oauth_fresh().await;
                self.poll_notifications(true).await;
            }
            Command::PostSnapshot { mut summary } => {
                self.ensure_oauth_fresh().await;
                let result = self.post_snapshot(&mut summary, Vec::new()).await;
                match result {
                    Ok(uri) => self.emit(Event::Posted { uri }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::PostPlayerData {
                player_uuid,
                player_name,
                mut summary,
                aspects,
                automatic,
            } => {
                // Logout hooks only publish when the settings say so; the
                // explicit /atmospheric player-data capture command always does.
                if automatic && !self.player_data_sync_enabled {
                    return;
                }
                self.ensure_oauth_fresh().await;
                let result = self
                    .post_player_data(&player_uuid, &player_name, &mut summary, aspects)
                    .await;
                match result {
                    Ok(uri) => self.emit(Event::Status(format!(
                        "atmospheric: captured {player_name}'s player data — {uri}"
                    ))),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::FetchPlayerData {
                player_uuid,
                player_name,
                automatic,
            } => {
                // Same gate for the join-hook restore.
                if automatic && !self.player_data_sync_enabled {
                    return;
                }
                match self.fetch_player_data(&player_uuid, &player_name).await {
                    Ok((version, aspects)) => self.emit(Event::PlayerDataRestore {
                        player_uuid,
                        player_name,
                        version,
                        aspects,
                    }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::PublishRpgItems {
                player_uuid,
                player_name,
                discoveries,
            } => {
                self.ensure_oauth_fresh().await;
                self.ensure_server_oauth_fresh().await;
                match self
                    .publish_rpg_items(&player_uuid, &player_name, discoveries)
                    .await
                {
                    Ok(count) => self.emit(Event::Status(format!(
                        "atmospheric: published {count} RPG item(s) for {player_name}"
                    ))),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::PostSkin {
                skin_path,
                cape_path,
                model,
            } => {
                self.ensure_oauth_fresh().await;
                let result = self
                    .post_skin(skin_path.as_deref(), cape_path.as_deref(), &model)
                    .await;
                match result {
                    Ok(uri) => self.emit(Event::Posted { uri }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::PostServerProfile => {
                self.ensure_oauth_fresh().await;
                match self.post_server_profile().await {
                    Ok(uri) => self.emit(Event::Posted { uri }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::PostServerProfileAsServer => {
                match self.post_server_profile_as_server().await {
                    Ok(uri) => self.emit(Event::Posted { uri }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::PublishServerCard {
                players_online,
                players_max,
            } => match self.publish_server_card(players_online, players_max).await {
                Ok(uri) => self.emit(Event::Posted { uri }),
                Err(error) => self.fail(error.to_string()),
            },
            Command::FetchList { reference } => {
                // Public AppView read: works logged out, no token refresh.
                match self.fetch_list(&reference).await {
                    Ok((list, members)) => self.emit(Event::ListMembers { list, members }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::CheckGate { list, subject } => {
                // Public AppView read: works logged out, no token refresh.
                // Fail-closed: an error is the deny-with-reason.
                match self.check_gate(&list, &subject).await {
                    Ok(outcome) => self.emit(Event::GateDecision {
                        list: outcome.list,
                        subject: outcome.subject,
                        allowed: outcome.allowed,
                    }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::JoinGateCheck {
                request_id,
                player_uuid,
                player_name,
            } => {
                self.check_join_gate(request_id, &player_uuid, &player_name)
                    .await;
            }
            Command::JoinGateSweep { players } => {
                self.join_gate_sweep(players).await;
            }
            Command::LiveSweep { players } => self.live_sweep(&players).await,
            Command::LabelerPlayerLeft { player_uuid } => {
                self.labeler_player_left(&player_uuid).await;
            }
            Command::LabelerSweep { players } => self.labeler_sweep(&players).await,
            Command::FetchChat { subject } => {
                // A public read against the subject's own PDS: works logged
                // out, no token refresh.
                match self.fetch_chat(&subject).await {
                    Ok((subject, via, total, items)) => self.emit(Event::ChatHistory {
                        subject,
                        via,
                        total,
                        items,
                    }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::FetchRecords {
                subject,
                collection,
            } => {
                // A public read against the subject's own PDS: works logged
                // out, no token refresh.
                match self.fetch_records(&subject, &collection).await {
                    Ok((subject, via, collection, total, items)) => {
                        self.emit(Event::RecordsHistory {
                            subject,
                            via,
                            collection,
                            total,
                            items,
                        })
                    }
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::FetchLabels { subject } => {
                // Public AppView read: works logged out, no token refresh.
                match self.fetch_labels(&subject).await {
                    Ok((subject, via, labels)) => self.emit(Event::Labels {
                        subject,
                        via,
                        labels,
                    }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::FetchLabelerLabels { labeler, subject } => {
                // Public labeler read: works logged out when a subject is
                // given; the default subject (own DID) needs a session.
                match self
                    .fetch_labeler_labels(&labeler, subject.as_deref())
                    .await
                {
                    Ok((subject, via, labels)) => self.emit(Event::Labels {
                        subject,
                        via,
                        labels,
                    }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::FetchPlayer { subject } => {
                // A public read against the subject's own PDS: works logged
                // out, no token refresh.
                match self.fetch_player(&subject).await {
                    Ok((subject, via, snapshot)) => self.emit(Event::PlayerSnapshot {
                        subject,
                        via,
                        snapshot: Box::new(snapshot),
                    }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::FetchProfile { subject } => {
                // Public AppView and PDS reads: works logged out, no token
                // refresh.
                match self.fetch_profile(&subject).await {
                    Ok((subject, via, profile)) => self.emit(Event::Profile {
                        subject,
                        via,
                        profile: Box::new(profile),
                    }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::FetchPlayerSkin { subject } => {
                // A public read against the subject's own PDS: works logged
                // out, no token refresh.
                match self.fetch_player_skin(&subject).await {
                    Ok((subject, via, skin)) => self.emit(Event::PlayerSkin {
                        subject,
                        via,
                        skin: Box::new(skin),
                    }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::FetchServerProfile { subject } => {
                // A public read against the subject's own PDS: works logged
                // out, no token refresh.
                match self.fetch_server_profile(&subject).await {
                    Ok((subject, via, profile)) => self.emit(Event::ServerProfile {
                        subject,
                        via,
                        profile: Box::new(profile),
                    }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::FetchServerCard { subject } => {
                // A public read against the subject's own PDS: works logged
                // out, no token refresh.
                match self.fetch_server_card(&subject).await {
                    Ok((subject, via, card)) => self.emit(Event::ServerCard {
                        subject,
                        via,
                        card: Box::new(card),
                    }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::FetchPoll { subject } => {
                // A public PDS read: works logged out, no token refresh.
                match self.fetch_poll(&subject).await {
                    Ok((subject, via, poll)) => self.emit(Event::PollResult {
                        subject,
                        via,
                        poll: Box::new(poll),
                    }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::FetchWarrants { subject } => {
                // A public PDS read of pinned issuers: works logged out.
                match self.fetch_warrants(&subject).await {
                    Ok((subject, via, warrants)) => self.emit(Event::WarrantResult {
                        subject,
                        via,
                        warrants,
                    }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::VerifyHandle { subject } => {
                // Needs an authenticated session: the nonce record is written
                // through the player's own PDS before the public verification.
                match self.verify_handle(&subject).await {
                    Ok(result) => self.emit(Event::HandleProofResult {
                        subject,
                        proof: Some(result),
                    }),
                    Err(error) => {
                        self.emit(Event::HandleProofResult {
                            subject,
                            proof: None,
                        });
                        self.fail(error.to_string());
                    }
                }
            }
            Command::OpenPoll {
                poll_id,
                question,
                options,
                closes_at,
            } => self.open_poll(&poll_id, question, options, &closes_at),
            Command::VotePoll {
                poll_id,
                player_uuid,
                player_name,
                choice,
            } => {
                if let Err(error) = self
                    .vote_poll(&poll_id, &player_uuid, &player_name, choice)
                    .await
                {
                    self.fail(error.to_string());
                }
            }
            Command::ClosePoll { poll_id } => {
                if let Err(error) = self.close_poll(&poll_id).await {
                    self.fail(error.to_string());
                }
            }
            Command::PollReceipt {
                poll_id,
                player_uuid,
                player_name,
            } => {
                if let Err(error) = self
                    .poll_receipt(&poll_id, &player_uuid, &player_name)
                    .await
                {
                    self.fail(error.to_string());
                }
            }
            Command::FetchGraph { kind, subject } => {
                // Public AppView read: works logged out, no token refresh.
                match self.fetch_graph(&kind, &subject).await {
                    Ok((kind, subject, via, members)) => self.emit(Event::SocialGraph {
                        kind,
                        subject,
                        via,
                        members,
                    }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::GraphWrite { action, subject } => {
                self.ensure_oauth_fresh().await;
                match self.graph_write(&action, &subject).await {
                    Ok((action, subject)) => self.emit(Event::GraphChanged { action, subject }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::Reply { uri, text } => {
                self.ensure_oauth_fresh().await;
                match self.reply(&uri, &text).await {
                    Ok(uri) => self.emit(Event::Posted { uri }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::Like { uri } => {
                self.ensure_oauth_fresh().await;
                match self.like(&uri).await {
                    Ok(uri) => self.emit(Event::Posted { uri }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::Repost { uri } => {
                self.ensure_oauth_fresh().await;
                match self.repost(&uri).await {
                    Ok(uri) => self.emit(Event::Posted { uri }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::PostDeathMessage { text } => {
                if !self.post_death_messages {
                    return;
                }
                self.ensure_oauth_fresh().await;
                let result = match (&self.agent, &self.did) {
                    (Some(agent), Some(did)) => {
                        actions::post_text(agent, did, &format!("☠ {text}")).await
                    }
                    _ => Err(AtmosphericError::NotLoggedIn),
                };
                match result {
                    Ok(uri) => self.emit(Event::Posted { uri }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::PostAchievement { text } => {
                if !self.post_achievement_messages {
                    return;
                }
                self.ensure_oauth_fresh().await;
                let result = match (&self.agent, &self.did) {
                    (Some(agent), Some(did)) => {
                        actions::post_text(agent, did, &format!("🏆 {text}")).await
                    }
                    _ => Err(AtmosphericError::NotLoggedIn),
                };
                match result {
                    Ok(uri) => self.emit(Event::Posted { uri }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::Logout => {
                self.agent = None;
                self.did = None;
                *self.dpop.lock().unwrap() = None;
                self.stored_session = None;
                self.colibri_profile_checked = false;
                self.colibri_player_membership_checked = false;
                let _ = std::fs::remove_file(self.storage_dir.join(SESSION_FILE));
                self.emit(Event::Session(SessionState::LoggedOut));
            }
            Command::PostChat { message, automatic } => {
                // Hook-originated messages only publish when the settings say
                // so; the explicit `/atmospheric chat` command always does.
                if automatic && !self.post_chat_messages {
                    return;
                }
                self.ensure_oauth_fresh().await;
                // Resolve the server id before borrowing the agent: with no
                // override this loads or creates the M6 signing key.
                let server_id = if self.is_logged_in() {
                    match self.chat_record_server_id() {
                        Ok(server_id) => server_id,
                        Err(error) => {
                            self.fail(error.to_string());
                            return;
                        }
                    }
                } else {
                    String::new()
                };
                let result = match (&self.agent, &self.did) {
                    (Some(agent), Some(did)) => {
                        actions::post_chat(agent, did, &server_id, &message, &mut self.tid).await
                    }
                    _ => Err(AtmosphericError::NotLoggedIn),
                };
                match result {
                    Ok(uri) => self.emit(Event::Posted { uri }),
                    Err(error) => self.fail(error.to_string()),
                }
            }
            Command::PlayerSessionStart {
                request_id,
                player_uuid,
                player_name,
                handle,
            } => self.start_player_session_oauth(request_id, &player_uuid, &player_name, handle),
            Command::PlayerSessionStatus {
                request_id,
                player_uuid,
                player_name,
            } => {
                self.emit_player_session_status(request_id, &player_uuid, &player_name)
                    .await
            }
            Command::PlayerSessionLogout {
                request_id,
                player_uuid,
            } => self.logout_player_session(request_id, &player_uuid),
            Command::PlayerPostText {
                request_id,
                player_uuid,
                player_name,
                text,
            } => {
                self.player_post_text(request_id, &player_uuid, &player_name, &text)
                    .await
            }
            Command::PlayerPostImage {
                request_id,
                player_uuid,
                player_name,
                png_base64,
                alt_text,
                text,
                automatic,
            } => {
                self.player_post_image(
                    request_id,
                    &player_uuid,
                    &player_name,
                    &png_base64,
                    &alt_text,
                    text.as_deref(),
                    automatic,
                )
                .await
            }
            Command::PlayerPostSnapshot {
                request_id,
                player_uuid,
                player_name,
            } => {
                self.player_post_snapshot(request_id, &player_uuid, &player_name)
                    .await
            }
            Command::PlayerFetchPlayerData {
                request_id,
                player_uuid,
                player_name,
            } => {
                self.player_fetch_data(request_id, &player_uuid, &player_name)
                    .await
            }
            Command::PlayerPublishSkin {
                request_id,
                player_uuid,
                player_name,
                png_base64,
                cape_base64,
                model,
            } => {
                self.player_publish_skin(
                    request_id,
                    &player_uuid,
                    &player_name,
                    &png_base64,
                    cape_base64.as_deref(),
                    &model,
                )
                .await
            }
        }
    }

    // --- Per-player companion session helpers. ---------------------------
    // All ATProto material stays in this process. The plugin sees only the
    // request-correlated events below, and every write is checked against the
    // identity service's UUID -> DID link before it runs.

    fn fail_player(&self, request_id: u64, player_uuid: &str, message: impl AsRef<str>) {
        self.emit(Event::PlayerSessionFailed {
            request_id,
            player_uuid: player_uuid.to_owned(),
            message: redact_capability_urls(message.as_ref()),
        });
    }

    async fn linked_did_for(
        &self,
        player_uuid: &str,
        player_name: &str,
    ) -> crate::error::Result<String> {
        let config = self.load_config()?;
        if config.server_api_url.trim().is_empty() {
            return Err(AtmosphericError::Message(
                "server_api_url is not configured; per-player sessions need the identity service"
                    .into(),
            ));
        }
        match identity::fetch_link(&self.http, &config.server_api_url, player_uuid).await? {
            Some(link) => Ok(link.did),
            None => Err(AtmosphericError::Message(format!(
                "{player_name} is not linked to a Bluesky account"
            ))),
        }
    }

    async fn verify_player_link(
        &self,
        player_uuid: &str,
        player_name: &str,
        session_did: &str,
    ) -> std::result::Result<(), String> {
        match self.linked_did_for(player_uuid, player_name).await {
            Ok(did) if did == session_did => Ok(()),
            Ok(did) => Err(format!(
                "{player_name} is linked to {did}, not the session account; re-link or log in again"
            )),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn emit_player_session_status(
        &mut self,
        request_id: u64,
        player_uuid: &str,
        player_name: &str,
    ) {
        let state = self.player_session_state(player_uuid, player_name).await;
        self.emit(Event::PlayerSessionStatus {
            request_id,
            player_uuid: player_uuid.to_owned(),
            player_name: player_name.to_owned(),
            state,
        });
    }

    /// The player's link and session, shared by the companion's status read and
    /// the chat `/bluesky status` read.
    async fn player_session_state(
        &mut self,
        player_uuid: &str,
        player_name: &str,
    ) -> PlayerSessionState {
        match self.linked_did_for(player_uuid, player_name).await {
            Ok(did) => match self.player_sessions.get(player_uuid) {
                None => PlayerSessionState::LoggedOut,
                Some(session) if did != session.did => PlayerSessionState::Failed {
                    message: "the linked DID changed; log in again".into(),
                },
                Some(session) => PlayerSessionState::LoggedIn {
                    did,
                    handle: session.handle.clone(),
                },
            },
            Err(error) => {
                let message = error.to_string();
                if message.contains("not linked") {
                    PlayerSessionState::NotLinked
                } else {
                    PlayerSessionState::Failed {
                        message: redact_capability_urls(&message),
                    }
                }
            }
        }
    }

    fn logout_player_session(&mut self, request_id: u64, player_uuid: &str) {
        self.player_sessions.remove(player_uuid);
        self.stored_player_sessions.sessions.remove(player_uuid);
        if let Err(error) = self.save_player_sessions() {
            self.fail_player(
                request_id,
                player_uuid,
                format!("could not save session files: {error}"),
            );
            return;
        }
        self.emit(Event::PlayerStatus {
            request_id,
            player_uuid: player_uuid.to_owned(),
            text: "ATProto session closed.".into(),
        });
    }

    /// Refresh one player's DPoP token when it is close to expiry.
    async fn ensure_player_oauth_fresh(&mut self, request_id: u64, player_uuid: &str) {
        let needs_refresh = self
            .player_sessions
            .get(player_uuid)
            .and_then(|session| session.dpop.lock().unwrap().clone())
            .is_some_and(|state| state.expires_within(60));
        if !needs_refresh {
            return;
        }
        let (state, oauth) = match self.player_sessions.get(player_uuid) {
            Some(session) => (
                session.dpop.lock().unwrap().clone(),
                session.stored.oauth.clone(),
            ),
            None => return,
        };
        let (Some(state), Some(oauth)) = (state, oauth) else {
            return;
        };
        match oauth::refresh(
            &self.http,
            &oauth.token_endpoint,
            &oauth.client_id,
            &state.refresh_token,
            &state.key,
        )
        .await
        {
            Ok(tokens) => {
                if let Some(session) = self.player_sessions.get_mut(player_uuid) {
                    *session.dpop.lock().unwrap() =
                        Some(DpopState::from_tokens(state.key, &tokens));
                    session.stored.refresh_jwt = tokens
                        .refresh_token
                        .clone()
                        .unwrap_or_else(|| session.stored.refresh_jwt.clone());
                    self.stored_player_sessions
                        .sessions
                        .insert(player_uuid.to_owned(), session.stored.clone());
                }
                if let Err(error) = self.save_player_sessions() {
                    self.fail_player(
                        request_id,
                        player_uuid,
                        format!("could not persist the refreshed session: {error}"),
                    );
                }
            }
            Err(error) => self.fail_player(request_id, player_uuid, error.to_string()),
        }
    }

    fn swap_in_player_session(&mut self, player_uuid: &str) -> Option<SessionSwap> {
        let mut player = self.player_sessions.remove(player_uuid)?;
        let agent = player.agent.take()?;
        let swap = SessionSwap {
            uuid: player_uuid.to_owned(),
            player,
            agent: self.agent.take(),
            did: self.did.take(),
            dpop: self.dpop.clone(),
            stored_session: self.stored_session.clone(),
            identifier: self.identifier.clone(),
        };
        self.agent = Some(agent);
        self.did = Some(swap.player.did.clone());
        self.dpop = swap.player.dpop.clone();
        self.stored_session = Some(swap.player.stored.clone());
        self.identifier = swap.player.handle.clone();
        Some(swap)
    }

    fn restore_player_session(&mut self, mut swap: SessionSwap) {
        if let Some(agent) = self.agent.take() {
            swap.player.agent = Some(agent);
        }
        if let Some(did) = self.did.take() {
            swap.player.did = did;
        }
        if let Some(stored) = self.stored_session.take() {
            swap.player.stored = stored;
        }
        swap.player.dpop = self.dpop.clone();
        self.agent = swap.agent.take();
        self.did = swap.did.take();
        self.dpop = swap.dpop.clone();
        self.stored_session = swap.stored_session.take();
        self.identifier = swap.identifier.clone();
        self.player_sessions.insert(swap.uuid.clone(), swap.player);
    }

    /// Prepare a player-scoped write: refresh, bind the session, and check the
    /// identity-service link. The caller must always call
    /// `restore_player_session` with the returned swap.
    async fn begin_player_write(
        &mut self,
        request_id: u64,
        player_uuid: &str,
        player_name: &str,
    ) -> Option<SessionSwap> {
        self.ensure_player_oauth_fresh(request_id, player_uuid)
            .await;
        let Some(swap) = self.swap_in_player_session(player_uuid) else {
            self.fail_player(
                request_id,
                player_uuid,
                "no ATProto session for this player; log in first",
            );
            return None;
        };
        let did = swap.player.did.clone();
        match self
            .verify_player_link(player_uuid, player_name, &did)
            .await
        {
            Ok(()) => Some(swap),
            Err(message) => {
                self.restore_player_session(swap);
                self.fail_player(request_id, player_uuid, message);
                None
            }
        }
    }

    async fn player_post_text(
        &mut self,
        request_id: u64,
        player_uuid: &str,
        player_name: &str,
        text: &str,
    ) {
        let Some(swap) = self
            .begin_player_write(request_id, player_uuid, player_name)
            .await
        else {
            return;
        };
        let result = match (self.agent.as_ref(), self.did.as_deref()) {
            (Some(agent), Some(did)) => actions::post_text(agent, did, text).await,
            _ => Err(AtmosphericError::NotLoggedIn),
        };
        self.restore_player_session(swap);
        match result {
            Ok(uri) => self.emit(Event::PlayerPosted {
                request_id,
                player_uuid: player_uuid.to_owned(),
                uri,
            }),
            Err(error) => self.fail_player(request_id, player_uuid, error.to_string()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn player_post_image(
        &mut self,
        request_id: u64,
        player_uuid: &str,
        player_name: &str,
        png_base64: &str,
        alt_text: &str,
        text: Option<&str>,
        automatic: bool,
    ) {
        if automatic && !self.post_screenshots {
            self.emit(Event::PlayerStatus {
                request_id,
                player_uuid: player_uuid.to_owned(),
                text: "Automatic screenshot posting is disabled.".into(),
            });
            return;
        }
        let bytes = match base64::engine::general_purpose::STANDARD.decode(png_base64) {
            Ok(bytes) => bytes,
            Err(_) => {
                self.fail_player(
                    request_id,
                    player_uuid,
                    "screenshot is not valid standard base64",
                );
                return;
            }
        };
        let limit = actions::image_size_limit(self.image_post_target);
        if bytes.len() > limit {
            self.fail_player(
                request_id,
                player_uuid,
                format!("screenshot is {} bytes; the limit is {limit}", bytes.len()),
            );
            return;
        }
        if actions::image_mime(&bytes).is_none() {
            self.fail_player(
                request_id,
                player_uuid,
                "screenshot is not a supported image",
            );
            return;
        }
        let path = self
            .storage_dir
            .join(format!("companion-{request_id}-{player_uuid}.png"));
        if let Err(error) = std::fs::write(&path, &bytes) {
            self.fail_player(
                request_id,
                player_uuid,
                format!("could not stage screenshot: {error}"),
            );
            return;
        }
        let Some(swap) = self
            .begin_player_write(request_id, player_uuid, player_name)
            .await
        else {
            let _ = std::fs::remove_file(&path);
            return;
        };
        let result = self
            .post_image(&path.to_string_lossy(), alt_text, text)
            .await;
        self.restore_player_session(swap);
        let _ = std::fs::remove_file(&path);
        match result {
            Ok(uri) => self.emit(Event::PlayerPosted {
                request_id,
                player_uuid: player_uuid.to_owned(),
                uri,
            }),
            Err(error) => self.fail_player(request_id, player_uuid, error.to_string()),
        }
    }

    async fn player_post_snapshot(
        &mut self,
        request_id: u64,
        player_uuid: &str,
        player_name: &str,
    ) {
        let Some(swap) = self
            .begin_player_write(request_id, player_uuid, player_name)
            .await
        else {
            return;
        };
        let mut summary = records::SnapshotSummary {
            username: swap.player.handle.clone(),
            dimension: "overworld".into(),
            position: records::Position { x: 0, y: 0, z: 0 },
            health: "20".into(),
            food: 20,
            xp_level: 0,
            game_mode: "survival".into(),
            team: None,
            scores: None,
        };
        let result = self.post_snapshot(&mut summary, Vec::new()).await;
        self.restore_player_session(swap);
        match result {
            Ok(uri) => self.emit(Event::PlayerPosted {
                request_id,
                player_uuid: player_uuid.to_owned(),
                uri,
            }),
            Err(error) => self.fail_player(request_id, player_uuid, error.to_string()),
        }
    }

    async fn player_fetch_data(&mut self, request_id: u64, player_uuid: &str, player_name: &str) {
        let Some(swap) = self
            .begin_player_write(request_id, player_uuid, player_name)
            .await
        else {
            return;
        };
        let result = self.fetch_player_data(player_uuid, player_name).await;
        self.restore_player_session(swap);
        match result {
            Ok((version, aspects)) => self.emit(Event::PlayerDataFetched {
                request_id,
                player_uuid: player_uuid.to_owned(),
                player_name: player_name.to_owned(),
                version,
                aspects,
            }),
            Err(error) => self.fail_player(request_id, player_uuid, error.to_string()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn player_publish_skin(
        &mut self,
        request_id: u64,
        player_uuid: &str,
        player_name: &str,
        png_base64: &str,
        cape_base64: Option<&str>,
        model: &str,
    ) {
        let decode = |value: &str| base64::engine::general_purpose::STANDARD.decode(value);
        let skin = match decode(png_base64) {
            Ok(bytes)
                if actions::image_mime(&bytes) == Some("image/png")
                    && bytes.len() <= records::MAX_SKIN_BYTES =>
            {
                bytes
            }
            Ok(bytes) if bytes.len() > records::MAX_SKIN_BYTES => {
                self.fail_player(
                    request_id,
                    player_uuid,
                    format!(
                        "skin is {} bytes; the limit is {}",
                        bytes.len(),
                        records::MAX_SKIN_BYTES
                    ),
                );
                return;
            }
            _ => {
                self.fail_player(
                    request_id,
                    player_uuid,
                    "skin must be a standard-base64 PNG",
                );
                return;
            }
        };
        let cape = match cape_base64.map(decode).transpose() {
            Ok(Some(bytes))
                if actions::image_mime(&bytes) == Some("image/png")
                    && bytes.len() <= records::MAX_SKIN_BYTES =>
            {
                Some(bytes)
            }
            Ok(Some(bytes)) if bytes.len() > records::MAX_SKIN_BYTES => {
                self.fail_player(
                    request_id,
                    player_uuid,
                    format!(
                        "cape is {} bytes; the limit is {}",
                        bytes.len(),
                        records::MAX_SKIN_BYTES
                    ),
                );
                return;
            }
            Ok(_) => None,
            Err(_) => {
                self.fail_player(request_id, player_uuid, "cape is not valid standard base64");
                return;
            }
        };
        let skin_path = self
            .storage_dir
            .join(format!("companion-{request_id}-{player_uuid}-skin.png"));
        let cape_path = self
            .storage_dir
            .join(format!("companion-{request_id}-{player_uuid}-cape.png"));
        if let Err(error) = std::fs::write(&skin_path, &skin) {
            self.fail_player(
                request_id,
                player_uuid,
                format!("could not stage skin: {error}"),
            );
            return;
        }
        if let Some(cape) = &cape
            && let Err(error) = std::fs::write(&cape_path, cape)
        {
            let _ = std::fs::remove_file(&skin_path);
            self.fail_player(
                request_id,
                player_uuid,
                format!("could not stage cape: {error}"),
            );
            return;
        }
        let normalized = records::SkinModel::from_key(model).unwrap_or(records::SkinModel::Default);
        let skin_path_text = skin_path.to_string_lossy().into_owned();
        let cape_path_text = cape_path.to_string_lossy().into_owned();
        let cape_path_arg = cape.as_ref().map(|_| cape_path_text.as_str());
        let Some(swap) = self
            .begin_player_write(request_id, player_uuid, player_name)
            .await
        else {
            let _ = std::fs::remove_file(&skin_path);
            let _ = std::fs::remove_file(&cape_path);
            return;
        };
        let result = self
            .post_skin(Some(&skin_path_text), cape_path_arg, normalized.key())
            .await;
        self.restore_player_session(swap);
        let _ = std::fs::remove_file(&skin_path);
        let _ = std::fs::remove_file(&cape_path);
        match result {
            Ok(uri) => {
                self.emit(Event::PlayerPosted {
                    request_id,
                    player_uuid: player_uuid.to_owned(),
                    uri,
                });
                self.emit(Event::PlayerSkinImage {
                    request_id,
                    player_uuid: player_uuid.to_owned(),
                    did: self
                        .player_sessions
                        .get(player_uuid)
                        .map(|session| session.did.clone())
                        .unwrap_or_default(),
                    png_base64: png_base64.to_owned(),
                    model: if normalized == records::SkinModel::Slim {
                        "slim".into()
                    } else {
                        "classic".into()
                    },
                });
            }
            Err(error) => self.fail_player(request_id, player_uuid, error.to_string()),
        }
    }

    /// Resume persisted per-player sessions without any credentials. Failures
    /// are silent: a stale refresh token simply leaves that player logged out.
    async fn try_resume_player_sessions(&mut self) {
        let stored = self.stored_player_sessions.sessions.clone();
        for (uuid, session) in stored {
            let Some(oauth) = session.oauth.clone() else {
                continue;
            };
            match session::resume_oauth(&self.http, &session, &oauth).await {
                Ok((agent, dpop, rotated)) => {
                    self.player_sessions.insert(
                        uuid.clone(),
                        PlayerSession {
                            agent: Some(agent),
                            did: rotated.did.clone(),
                            handle: rotated.handle.clone(),
                            stored: rotated.clone(),
                            dpop,
                        },
                    );
                    self.stored_player_sessions.sessions.insert(uuid, rotated);
                }
                Err(_) => {
                    self.stored_player_sessions.sessions.remove(&uuid);
                }
            }
        }
        if let Err(error) = self.save_player_sessions() {
            self.fail(format!("could not rewrite player sessions: {error}"));
        }
    }

    /// Persist all per-player sessions in one owner-only file.
    fn save_player_sessions(&self) -> crate::error::Result<()> {
        std::fs::create_dir_all(&self.storage_dir)?;
        write_private(
            &self.storage_dir.join(PLAYER_SESSIONS_FILE),
            serde_json::to_string_pretty(&self.stored_player_sessions)?,
        )?;
        Ok(())
    }

    /// Poll notifications (M4): on the timer (`explicit == false`) or on
    /// request. The cursor persists to disk so restarts do not re-show old
    /// notifications. Timer ticks while logged out are silent no-ops.
    async fn poll_notifications(&mut self, explicit: bool) {
        if !self.is_logged_in() {
            if explicit {
                self.fail(AtmosphericError::NotLoggedIn.to_string());
            }
            return;
        }
        let agent = self.agent.as_ref().expect("checked above");
        match notifications::poll(agent, &mut self.cursor).await {
            Ok(items) => {
                if !items.is_empty()
                    && let Err(error) = self.save_cursor()
                {
                    self.fail(format!("could not save the cursor file: {error}"));
                }
                self.emit(Event::Notifications { items });
            }
            Err(error) => {
                if explicit {
                    self.fail(error.to_string());
                }
            }
        }
    }

    /// Persist the seen-cursor (worker owns disk I/O).
    fn save_cursor(&self) -> crate::error::Result<()> {
        let raw = serde_json::to_string(&self.cursor)?;
        std::fs::write(self.storage_dir.join(CURSOR_FILE), raw)?;
        Ok(())
    }

    /// Post an image file: read it here (the worker owns disk I/O), check it
    /// is an image of a size the target's lexicon accepts, then upload + post
    /// it in that network's record shape.
    async fn post_image(
        &mut self,
        path: &str,
        alt_text: &str,
        text: Option<&str>,
    ) -> crate::error::Result<String> {
        let (Some(agent), Some(did)) = (&self.agent, &self.did) else {
            return Err(AtmosphericError::NotLoggedIn);
        };
        let target = self.image_post_target;
        let bytes = std::fs::read(path).map_err(|error| {
            AtmosphericError::Message(format!("could not read {path}: {error}"))
        })?;
        let limit = actions::image_size_limit(target);
        if bytes.len() > limit {
            return Err(AtmosphericError::Message(format!(
                "{path} is {} bytes; the {target:?} limit is {limit}",
                bytes.len()
            )));
        }
        // Sniffed to reject non-images early; the PDS re-detects on upload.
        if actions::image_mime(&bytes).is_none() {
            return Err(AtmosphericError::Message(format!(
                "{path} is not a PNG, JPEG, GIF or WebP image"
            )));
        }
        if target == ImagePostTarget::Grain && actions::png_dimensions(&bytes).is_none() {
            return Err(AtmosphericError::Message(format!(
                "{path} is not a PNG; Grain requires a PNG screenshot with readable dimensions for the photo's aspectRatio"
            )));
        }
        // Move the generator out so the action can use it while `agent`/`did`
        // are borrowed from `self`, then restore it (including on failure).
        let mut tid = std::mem::take(&mut self.tid);
        let result = actions::post_image(agent, did, bytes, alt_text, text, target, &mut tid).await;
        self.tid = tid;
        result
    }

    /// The logged-in DID, after checking that `player_uuid` is linked to it
    /// through the M35 identity service (M63). Player-data capture, restore
    /// and RPG records are self-service: without this check a server operator
    /// could write a guest's snapshot into their own repo, and an RPG item
    /// could be attributed to the wrong account.
    async fn linked_self(
        &self,
        player_uuid: &str,
        player_name: &str,
    ) -> crate::error::Result<String> {
        let Some(did) = self.did.as_deref() else {
            return Err(AtmosphericError::NotLoggedIn);
        };
        let config = self.load_config()?;
        if config.server_api_url.trim().is_empty() {
            return Err(AtmosphericError::Message(
                "server_api_url is not configured; player-data requires the identity service link map"
                    .into(),
            ));
        }
        let Some(link) =
            identity::fetch_link(&self.http, &config.server_api_url, player_uuid).await?
        else {
            return Err(AtmosphericError::Message(format!(
                "{player_name} is not linked to a Bluesky account; run /atmospheric link first"
            )));
        };
        if link.did != did {
            return Err(AtmosphericError::Message(format!(
                "{player_name} is linked to {}, not the logged-in account; player-data is self-service",
                link.did
            )));
        }
        Ok(did.to_string())
    }

    /// Upload the supported aspects and publish an endorsed snapshot (M63).
    async fn post_player_data(
        &mut self,
        player_uuid: &str,
        player_name: &str,
        summary: &mut records::SnapshotSummary,
        aspects: Vec<PlayerAspect>,
    ) -> crate::error::Result<String> {
        let _did = self.linked_self(player_uuid, player_name).await?;
        if aspects.is_empty() {
            return Err(AtmosphericError::Message(
                "no aspect was captured; nothing to publish".into(),
            ));
        }
        if aspects.len() > PLAYER_DATA_ASPECTS.len() {
            return Err(AtmosphericError::Message(
                "too many aspects for one snapshot".into(),
            ));
        }
        let Some(agent) = self.agent.as_ref() else {
            return Err(AtmosphericError::NotLoggedIn);
        };
        let mut uploaded = Vec::with_capacity(aspects.len());
        for aspect in aspects {
            if !PLAYER_DATA_ASPECTS.contains(&aspect.name.as_str()) {
                return Err(AtmosphericError::Message(format!(
                    "unsupported player-data aspect: {}",
                    aspect.name
                )));
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&aspect.data)
                .map_err(|_| {
                    AtmosphericError::Message(format!(
                        "aspect {} is not standard base64",
                        aspect.name
                    ))
                })?;
            if bytes.len() > MAX_ASPECT_BYTES {
                return Err(AtmosphericError::Message(format!(
                    "aspect {} is {} bytes; the limit is {MAX_ASPECT_BYTES}",
                    aspect.name,
                    bytes.len()
                )));
            }
            let blob = actions::upload_blob(agent, bytes).await?;
            uploaded.push(records::Aspect {
                name: aspect.name,
                blob,
            });
        }
        uploaded.sort_by(|left, right| left.name.cmp(&right.name));
        summary.username = player_name.to_string();
        self.post_snapshot(summary, uploaded).await
    }

    /// Update one text field of the logged-in account's profile (M65). The
    /// existing record is fetched and merged, so the avatar, banner, links,
    /// pinned post and any other field survive. An empty value clears the
    /// field. The write asks the PDS to validate the merged record.
    async fn set_profile_field(&self, field: &str, value: &str) -> crate::error::Result<String> {
        let (Some(agent), Some(did)) = (&self.agent, &self.did) else {
            return Err(AtmosphericError::NotLoggedIn);
        };
        if profiles::writable_field(field).is_none() {
            return Err(AtmosphericError::Message(format!(
                "unsupported profile field '{field}'; use name, description or pronouns"
            )));
        }
        let existing = self.existing_profile(agent, did).await?;
        let now = atrium_api::types::string::Datetime::now()
            .as_str()
            .to_string();
        let record = profiles::merge_field(existing, field, value, &now)?;
        self.write_profile(agent, did, record).await
    }

    /// Upload a local PNG/JPEG and merge its blob reference into the logged-in
    /// account's profile (M66). The profile lexicon accepts only PNG and JPEG
    /// blobs up to 1,000,000 bytes. The existing record is fetched before the
    /// upload so every other field survives the write.
    async fn set_profile_image(&self, field: &str, path: &str) -> crate::error::Result<String> {
        let (Some(agent), Some(did)) = (&self.agent, &self.did) else {
            return Err(AtmosphericError::NotLoggedIn);
        };
        if profiles::image_field(field).is_none() {
            return Err(AtmosphericError::Message(format!(
                "unsupported profile image field '{field}'; use avatar or banner"
            )));
        }
        let bytes = std::fs::read(path).map_err(|error| {
            AtmosphericError::Message(format!("could not read {path}: {error}"))
        })?;
        let Some(mime) = actions::image_mime(&bytes) else {
            return Err(AtmosphericError::Message(format!(
                "{path} is not a PNG or JPEG image"
            )));
        };
        if !matches!(mime, "image/png" | "image/jpeg") {
            return Err(AtmosphericError::Message(format!(
                "{path} is {mime}; profile images must be PNG or JPEG"
            )));
        }
        if bytes.len() > profiles::PROFILE_IMAGE_MAX_BYTES {
            return Err(AtmosphericError::Message(format!(
                "{path} is {} bytes; profile images are capped at {} bytes",
                bytes.len(),
                profiles::PROFILE_IMAGE_MAX_BYTES
            )));
        }
        let existing = self.existing_profile(agent, did).await?;
        let blob = actions::upload_blob(agent, bytes).await?;
        let blob = serde_json::to_value(&blob).map_err(|error| {
            AtmosphericError::Message(format!("could not encode the uploaded blob: {error}"))
        })?;
        let now = atrium_api::types::string::Datetime::now()
            .as_str()
            .to_string();
        let record = profiles::merge_image(existing, field, blob, &now)?;
        self.write_profile(agent, did, record).await
    }

    /// Read the logged-in account's profile record as JSON, if it exists.
    async fn existing_profile(
        &self,
        agent: &Agent,
        did: &str,
    ) -> crate::error::Result<Option<serde_json::Value>> {
        let existing = actions::get_record(
            agent,
            did,
            profiles::PROFILE_COLLECTION,
            profiles::PROFILE_RKEY,
        )
        .await?;
        existing
            .map(serde_json::to_value)
            .transpose()
            .map_err(|error| {
                AtmosphericError::Message(format!("could not read the profile record: {error}"))
            })
    }

    /// Upsert the merged profile record with PDS validation on.
    async fn write_profile(
        &self,
        agent: &Agent,
        did: &str,
        record: serde_json::Value,
    ) -> crate::error::Result<String> {
        let record: atrium_api::types::Unknown =
            serde_json::from_value(record).map_err(|error| {
                AtmosphericError::Message(format!("invalid profile record: {error}"))
            })?;
        actions::put_record_validated(
            agent,
            did,
            profiles::PROFILE_COLLECTION,
            profiles::PROFILE_RKEY,
            record,
        )
        .await
    }

    /// Fetch and verify the logged-in account's latest snapshot, then download
    /// the supported aspect blobs for the game to apply (M63). The endorsement
    /// must verify against the mod's own key or `trusted_server_keys`; no
    /// unverified aspect is ever applied.
    async fn fetch_player_data(
        &self,
        player_uuid: &str,
        player_name: &str,
    ) -> crate::error::Result<(i64, Vec<PlayerAspect>)> {
        let did = self.linked_self(player_uuid, player_name).await?;
        let config = self.load_config()?;
        let (_, pds) = presence::resolve_player(&self.http, &self.resolver, &did).await?;
        let records =
            presence::list_records(&self.http, &pds, &did, records::SNAPSHOT_COLLECTION).await?;
        let Some((_, value)) = presence::latest(&records) else {
            return Err(AtmosphericError::Message(format!(
                "no snapshot records for {player_name} yet; run /atmospheric player-data capture first"
            )));
        };
        let keys = self.verification_keys(&config);
        let verdict = presence::verify(&did, &value, &keys);
        if !matches!(verdict, records::EndorsementVerdict::Verified { .. }) {
            return Err(AtmosphericError::Message(format!(
                "the latest snapshot for {player_name} did not verify ({verdict:?})"
            )));
        }
        let version = value["version"].as_i64().unwrap_or_default();
        let mut aspects = Vec::new();
        for aspect in value["aspects"].as_array().into_iter().flatten() {
            let Some(name) = aspect["name"].as_str() else {
                continue;
            };
            if !PLAYER_DATA_ASPECTS.contains(&name) {
                continue;
            }
            let bytes = if let Some(cid) = aspect["blob"]["ref"]["$link"].as_str() {
                let url = format!(
                    "{}/xrpc/com.atproto.sync.getBlob?did={did}&cid={cid}",
                    pds.trim_end_matches('/')
                );
                let response = self
                    .http
                    .get(url)
                    .send()
                    .await
                    .map_err(AtmosphericError::protocol)?;
                if !response.status().is_success() {
                    return Err(AtmosphericError::Message(format!(
                        "could not download aspect {name}: HTTP {}",
                        response.status()
                    )));
                }
                response
                    .bytes()
                    .await
                    .map_err(AtmosphericError::protocol)?
                    .to_vec()
            } else if let Some(encoded) = aspect["inline"]["$bytes"].as_str() {
                records::decode_b64_flexible(encoded).ok_or_else(|| {
                    AtmosphericError::Message(format!("aspect {name} has invalid inline bytes"))
                })?
            } else {
                continue;
            };
            if bytes.len() > MAX_ASPECT_BYTES {
                return Err(AtmosphericError::Message(format!(
                    "aspect {name} is {} bytes; the limit is {MAX_ASPECT_BYTES}",
                    bytes.len()
                )));
            }
            aspects.push(PlayerAspect {
                name: name.to_string(),
                data: base64::engine::general_purpose::STANDARD.encode(bytes),
            });
        }
        if aspects.is_empty() {
            return Err(AtmosphericError::Message(format!(
                "the latest snapshot for {player_name} has no restorable aspects"
            )));
        }
        aspects.sort_by(|left, right| left.name.cmp(&right.name));
        Ok((version, aspects))
    }

    /// Write the RPG give/item pair for each new discovery (M63). The give
    /// record is the server account's attestation; the item record lives in
    /// the linked player's own repo. Both use deterministic keys, so a later
    /// scan upserts instead of duplicating.
    async fn publish_rpg_items(
        &self,
        player_uuid: &str,
        player_name: &str,
        discoveries: Vec<crate::RpgDiscovery>,
    ) -> crate::error::Result<usize> {
        let config = self.load_config()?;
        if !config.rpg_items_enabled {
            return Err(AtmosphericError::Message(
                "RPG item discovery is off; set rpg_items_enabled in config.json".into(),
            ));
        }
        let did = self.linked_self(player_uuid, player_name).await?;
        let Some(player_agent) = self.agent.as_ref() else {
            return Err(AtmosphericError::NotLoggedIn);
        };
        let (Some(server_agent), Some(provider)) =
            (self.server_agent.as_ref(), self.server_did.as_deref())
        else {
            return Err(AtmosphericError::Message(
                "the server account is not logged in; run /atmospheric server-account login <handle>"
                    .into(),
            ));
        };
        let context = format!("Discovered on {}", server_profile_name(&config));
        let limit = config.rpg_items_max_per_scan.max(1);
        let now = atrium_api::types::string::Datetime::now()
            .as_str()
            .to_string();
        let mut seen = HashSet::new();
        let mut written = 0;
        for discovery in discoveries {
            if written >= limit {
                break;
            }
            if rpg::items::canonical_key(&discovery).is_none()
                || !seen.insert(discovery.key.clone())
            {
                continue;
            }
            let rkey = rpg::items::give_rkey(&did, &discovery.key);
            let give = rpg::items::give_record(&did, &discovery, &now, Some(&context));
            let give_unknown: atrium_api::types::Unknown = serde_json::from_value(give)?;
            actions::put_record(
                server_agent,
                provider,
                rpg::items::GIVE_COLLECTION,
                &rkey,
                give_unknown,
            )
            .await?;
            let item = rpg::items::item_record(
                &discovery,
                &rpg::items::give_uri(provider, &rkey),
                provider,
                &now,
                Some(&context),
            );
            let item_unknown: atrium_api::types::Unknown = serde_json::from_value(item)?;
            actions::put_record(
                player_agent,
                &did,
                rpg::items::ITEM_COLLECTION,
                &discovery.key,
                item_unknown,
            )
            .await?;
            written += 1;
        }
        Ok(written)
    }

    /// Publish a player snapshot (M6): load or generate the endorsement key,
    /// build the record at the next version, sign the canonical payload, and
    /// write it under the key id as rkey. The version persists so a restart
    /// never rolls back. M63 passes the uploaded aspects here.
    async fn post_snapshot(
        &mut self,
        summary: &mut records::SnapshotSummary,
        aspects: Vec<records::Aspect>,
    ) -> crate::error::Result<String> {
        let (Some(agent), Some(did)) = (&self.agent, &self.did) else {
            return Err(AtmosphericError::NotLoggedIn);
        };
        if summary.username.is_empty() {
            summary.username = self.identifier.clone();
        }
        let key = match &self.signing_key {
            Some(key) => key.clone(),
            None => {
                let key = match self.load_or_create_signing_key() {
                    Ok(key) => key,
                    Err(error) => return Err(error),
                };
                self.signing_key = Some(key.clone());
                key
            }
        };
        let key_id = signing::key_id_of(&key.verifying_key());
        let mut record = SnapshotRecord {
            version: self.snapshot_version + 1,
            issued_at: atrium_api::types::string::Datetime::now(),
            summary: summary.clone(),
            aspects,
            endorsements: vec![],
        };
        let payload = record.signable_payload(did, &key_id);
        record.endorsements.push(records::Endorsement {
            server: key_id.clone(),
            alg: signing::ALG_ED25519.into(),
            sig: records::BytesB64 {
                value: signing::sign_b64(&key, &payload),
            },
        });
        let uri = actions::post_snapshot(agent, did, &record, &key_id).await?;
        self.snapshot_version = record.version;
        if let Err(error) = self.save_snapshot_state() {
            self.fail(format!("could not persist the snapshot version: {error}"));
        }
        Ok(uri)
    }

    /// Publish the player's skin/cape as an `at.atpcraft.player.skin` record
    /// (M9, atpcraft port): upload the PNGs as blobs, then upsert the record
    /// at the endorsing key id (`putRecord`) with a fresh Ed25519
    /// endorsement, keeping endorsements from other keys. `None` paths fall
    /// back to `skin_path`/`cape_path` in the settings file.
    async fn post_skin(
        &mut self,
        skin_path: Option<&str>,
        cape_path: Option<&str>,
        model: &str,
    ) -> crate::error::Result<String> {
        let (Some(agent), Some(did)) = (&self.agent, &self.did) else {
            return Err(AtmosphericError::NotLoggedIn);
        };
        let config = self.load_config().ok();
        let configured = |value: Option<&str>, fallback: &str| {
            value
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .or_else(|| (!fallback.is_empty()).then(|| fallback.to_owned()))
        };
        let skin_path = configured(
            skin_path,
            config.as_ref().map(|c| c.skin_path.as_str()).unwrap_or(""),
        );
        let cape_path = configured(
            cape_path,
            config.as_ref().map(|c| c.cape_path.as_str()).unwrap_or(""),
        );
        let model = records::SkinModel::from_key(model)
            .or_else(|| {
                config
                    .as_ref()
                    .and_then(|c| records::SkinModel::from_key(&c.skin_model))
            })
            .unwrap_or(records::SkinModel::Default);
        if skin_path.is_none() && cape_path.is_none() {
            return Err(AtmosphericError::Message(
                "no skin file: pass a path to /atmospheric skin or set skin_path in config.json"
                    .into(),
            ));
        }
        // The skin lexicon accepts image/png blobs of at most 1 MiB.
        let read_png = |path: &str| -> crate::error::Result<Vec<u8>> {
            let bytes = std::fs::read(path)?;
            if actions::image_mime(&bytes) != Some("image/png") {
                return Err(AtmosphericError::Message(format!(
                    "{path} is not a PNG (the skin lexicon accepts image/png only)"
                )));
            }
            if bytes.len() > records::MAX_SKIN_BYTES {
                return Err(AtmosphericError::Message(format!(
                    "{path} is {} bytes; the skin lexicon caps blobs at {} bytes",
                    bytes.len(),
                    records::MAX_SKIN_BYTES
                )));
            }
            Ok(bytes)
        };
        let skin = match &skin_path {
            Some(path) => Some(actions::upload_blob(agent, read_png(path)?).await?),
            None => None,
        };
        let cape = match &cape_path {
            Some(path) => Some(actions::upload_blob(agent, read_png(path)?).await?),
            None => None,
        };

        let key = match &self.signing_key {
            Some(key) => key.clone(),
            None => {
                let key = self.load_or_create_signing_key()?;
                self.signing_key = Some(key.clone());
                key
            }
        };
        let key_id = signing::key_id_of(&key.verifying_key());

        // Keep endorsements from other keys, like atpcraft's create(existing).
        let mut record = records::SkinRecord {
            skin,
            cape,
            model,
            timestamp: atrium_api::types::string::Datetime::now(),
            endorsements: Vec::new(),
        };
        if let Some(existing) =
            actions::get_record(agent, did, records::SKIN_COLLECTION, &key_id).await?
            && let Ok(existing) =
                serde_json::from_value::<records::SkinRecord>(serde_json::to_value(&existing)?)
        {
            record.endorsements = existing
                .endorsements
                .into_iter()
                .filter(|e| e.server != key_id)
                .collect();
        }
        let payload = record.signable_payload(did, &key_id);
        record.endorsements.push(records::Endorsement {
            server: key_id.clone(),
            alg: signing::ALG_ED25519.into(),
            sig: records::BytesB64 {
                value: signing::sign_b64(&key, &payload),
            },
        });

        actions::put_record(
            agent,
            did,
            records::SKIN_COLLECTION,
            &key_id,
            record.to_unknown()?,
        )
        .await
    }

    /// The Ed25519 endorsement key, loaded or created once for this worker.
    fn endorsement_key(&mut self) -> crate::error::Result<SigningKey> {
        match &self.signing_key {
            Some(key) => Ok(key.clone()),
            None => {
                let key = self.load_or_create_signing_key()?;
                self.signing_key = Some(key.clone());
                Ok(key)
            }
        }
    }

    /// The `server` value for chat records (M48): the configured override, or
    /// the persisted Ed25519 key id atpcraft uses. Loads or creates the key on
    /// first use, so a chat-only install does not need a snapshot first.
    fn chat_record_server_id(&mut self) -> crate::error::Result<String> {
        if !self.chat_server_id.trim().is_empty() {
            return Ok(self.chat_server_id.clone());
        }
        let key = self.endorsement_key()?;
        Ok(signing::key_id_of(&key.verifying_key()))
    }

    /// Publish/refresh the player account's server profile
    /// (`at.atpcraft.server.profile` at rkey `self`, M10, atpcraft port).
    async fn post_server_profile(&mut self) -> crate::error::Result<String> {
        let key = self.endorsement_key()?;
        let config = self.load_config().unwrap_or_default();
        let (Some(agent), Some(did)) = (&self.agent, &self.did) else {
            return Err(AtmosphericError::NotLoggedIn);
        };
        let handle = self.identifier.clone();
        Self::write_server_profile(agent, did, &handle, &key, &config).await
    }

    /// Publish/refresh the server profile from the separate server account
    /// (M25), as atpcraft's server owns its descriptor.
    async fn post_server_profile_as_server(&mut self) -> crate::error::Result<String> {
        self.ensure_server_oauth_fresh().await;
        let key = self.endorsement_key()?;
        let config = self.load_config().unwrap_or_default();
        let (Some(agent), Some(did), Some(handle)) =
            (&self.server_agent, &self.server_did, &self.server_handle)
        else {
            return Err(AtmosphericError::Message(
                "no server account is logged in — run /atmospheric server-account login <handle>"
                    .into(),
            ));
        };
        Self::write_server_profile(agent, did, handle, &key, &config).await
    }
    /// Publish/refresh the server card from the separate server account
    /// (#191, M69). Identity fields come from the settings file and the
    /// population counts from the game side; the record is validated before
    /// it is sent. The card lives at a fixed record key and every publish
    /// stamps a fresh `createdAt`, so a fresh write is the card's liveness.
    async fn publish_server_card(
        &mut self,
        players_online: u32,
        players_max: Option<u32>,
    ) -> crate::error::Result<String> {
        self.ensure_server_oauth_fresh().await;
        let (Some(agent), Some(did)) = (&self.server_agent, &self.server_did) else {
            return Err(AtmosphericError::Message(
                "no server account is logged in — run /atmospheric server-account login <handle>"
                    .into(),
            ));
        };
        let config = self.load_config().unwrap_or_default();
        // The pinned engine revision is a compile-time fact from
        // compatibility.json, so the card always advertises the exact Horizon
        // build this worker was cut against. Packs are declared by the game's
        // native mod list and need Horizon's signed-registry lookup (a later
        // slice); until then the card honestly declares none rather than
        // claiming unverified checksums.
        let record = card::record::CardRecord {
            server_name: server_profile_name(&config),
            address: config.server_address.clone(),
            players_online,
            players_max,
            game_version: config.game_version.clone(),
            engine: "horizon".into(),
            engine_revision: pinned_engine_revision(),
            packs: Vec::new(),
            conduct: (!config.server_website.trim().is_empty())
                .then(|| config.server_website.clone()),
            software: format!("atmospheric-horizon/{}", env!("CARGO_PKG_VERSION")),
        };
        if let Err(reason) = record.validate() {
            return Err(AtmosphericError::Message(format!(
                "the server card is not publishable: {reason}"
            )));
        }
        let now = atrium_api::types::string::Datetime::now();
        let now_str = serde_json::to_value(&now)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        let mut value = serde_json::to_value(&record)?;
        value["$type"] = serde_json::json!(card::record::CARD_COLLECTION);
        value["createdAt"] = serde_json::json!(now_str);
        let unknown: atrium_api::types::Unknown = serde_json::from_value(value)?;
        actions::put_record(
            agent,
            did,
            card::record::CARD_COLLECTION,
            card::record::CARD_RKEY,
            unknown,
        )
        .await
    }

    /// Re-publish the descriptor after a server-account login or a startup
    /// resume (M51), as atpcraft does. Best-effort: a failed write is reported
    /// but never undoes the session.
    async fn auto_publish_server_profile(&mut self) {
        if let Err(error) = self.post_server_profile_as_server().await {
            self.fail(format!("could not publish the server profile: {error}"));
        }
    }

    /// Republish the labeler declaration when `labeler_enabled` is on (M59),
    /// as atpcraft does after a server-account login or startup resume.
    /// Best-effort: the session remains usable when the write fails.
    async fn auto_publish_labeler_declaration(&mut self) {
        let enabled = self
            .load_config()
            .map(|config| config.labeler_enabled)
            .unwrap_or(false);
        if !enabled {
            return;
        }
        if let Err(error) = self.publish_labeler_declaration_as_server().await {
            self.fail(format!(
                "could not publish the labeler service declaration: {error}"
            ));
        }
    }

    /// Upsert `app.bsky.labeler.service` at rkey `self` as the server account,
    /// preserving an existing `createdAt`.
    async fn publish_labeler_declaration_as_server(&mut self) -> crate::error::Result<String> {
        self.ensure_server_oauth_fresh().await;
        let (Some(agent), Some(did)) = (&self.server_agent, &self.server_did) else {
            return Err(AtmosphericError::Message(
                "no server account is logged in — run /atmospheric server-account login <handle>"
                    .into(),
            ));
        };
        let existing = actions::get_record(
            agent,
            did,
            labeler::LABELER_SERVICE_COLLECTION,
            labeler::LABELER_SERVICE_RKEY,
        )
        .await?;
        let created_at = existing
            .and_then(|value| serde_json::to_value(value).ok())
            .and_then(|value| labeler::existing_created_at(&value))
            .unwrap_or_else(|| {
                serde_json::to_value(atrium_api::types::string::Datetime::now())
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default()
            });
        let record = labeler::LabelerServiceRecord::new(created_at);
        actions::put_record(
            agent,
            did,
            labeler::LABELER_SERVICE_COLLECTION,
            labeler::LABELER_SERVICE_RKEY,
            record.to_unknown()?,
        )
        .await
    }

    /// Shared server-profile writer. Identity fields and capabilities come
    /// from the settings file; the `signingKey` block is the mod's persisted
    /// Ed25519 key; `createdAt` is preserved from the existing record.
    async fn write_server_profile(
        agent: &Agent,
        did: &str,
        account_handle: &str,
        key: &SigningKey,
        config: &Config,
    ) -> crate::error::Result<String> {
        let key_id = signing::key_id_of(&key.verifying_key());
        // Preserve createdAt across re-publishes (atpcraft's writer does the
        // same via getRecord).
        let created_at = actions::get_record(
            agent,
            did,
            records::SERVER_PROFILE_COLLECTION,
            records::SERVER_PROFILE_RKEY,
        )
        .await?
        .and_then(|value| serde_json::to_value(&value).ok())
        .and_then(|value| serde_json::from_value::<records::ServerProfileRecord>(value).ok())
        .and_then(|existing| existing.created_at);
        let name = server_profile_name(config);
        // First publish stamps createdAt too (atpcraft: existing ?: now).
        let now = atrium_api::types::string::Datetime::now();
        let now_str = serde_json::to_value(&now)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        let created_at = created_at.or(Some(now_str));
        let record = records::ServerProfileRecord::new(
            name,
            config.server_description.clone(),
            config.server_address.clone(),
            config.game_version.clone(),
            format!("atmospheric-horizon {}", env!("CARGO_PKG_VERSION")),
            records::ProfileSigningKey {
                key_id,
                public_key: signing::public_key_spki_b64(&key.verifying_key()),
                alg: signing::ALG_ED25519.into(),
            },
            server_profile_capabilities(config),
            Some(records::ProfileOperator {
                did: did.to_string(),
                handle: account_handle.to_string(),
                website: config.server_website.clone(),
                contact: config.server_contact.clone(),
            }),
            created_at,
            now,
        );
        actions::put_record(
            agent,
            did,
            records::SERVER_PROFILE_COLLECTION,
            records::SERVER_PROFILE_RKEY,
            record.to_unknown()?,
        )
        .await
    }

    /// Fetch a public Bluesky list's member DIDs (M11, the join-gate read
    /// side of atpcraft's port). Works logged out: `getList` on the public
    /// AppView needs no auth. bsky.app URLs with a handle resolve the handle
    /// first (via the same directory service as OAuth login).
    async fn fetch_list(&mut self, reference: &str) -> crate::error::Result<(String, Vec<String>)> {
        let config = self.load_config().unwrap_or_default();
        let appview = if config.appview_url.is_empty() {
            crate::lists::DEFAULT_APPVIEW.to_string()
        } else {
            config.appview_url.clone()
        };
        let list =
            crate::lists::resolve_list_reference(&self.http, &self.resolver, reference).await?;
        let (members, _) = self
            .cached_list_members(&appview, &list, config.list_cache_seconds, false)
            .await?;
        Ok((list, members))
    }

    /// The join-gate decision (M15, atpcraft's `isMember`): public AppView
    /// read, so it works logged out. Fail-closed — errors propagate and the
    /// handler reports them as the deny reason.
    async fn check_gate(
        &mut self,
        list: &str,
        subject: &str,
    ) -> crate::error::Result<crate::lists::GateOutcome> {
        let config = self.load_config().unwrap_or_default();
        let appview = if config.appview_url.is_empty() {
            crate::lists::DEFAULT_APPVIEW.to_string()
        } else {
            config.appview_url.clone()
        };
        let gate = crate::lists::prepare_gate(&self.http, &self.resolver, list, subject).await?;
        let (members, fresh) = self
            .cached_list_members(&appview, &gate.list, config.list_cache_seconds, false)
            .await?;
        let allowed = if members.iter().any(|member| member == &gate.subject) {
            true
        } else if fresh {
            // atpcraft refreshes once on a fresh cache miss before rejecting.
            let (refreshed, _) = self
                .cached_list_members(&appview, &gate.list, config.list_cache_seconds, true)
                .await?;
            refreshed.iter().any(|member| member == &gate.subject)
        } else {
            false
        };
        Ok(crate::lists::GateOutcome {
            list: gate.list,
            subject: gate.subject,
            allowed,
        })
    }

    /// List members from the M52 cache. `fresh` is true only when the returned
    /// members came from a cache hit; a fetch always returns false. A failed
    /// fetch leaves the last successful cache untouched for the next attempt.
    async fn cached_list_members(
        &mut self,
        appview: &str,
        list: &str,
        ttl_seconds: u64,
        force: bool,
    ) -> crate::error::Result<(Vec<String>, bool)> {
        let now = Instant::now();
        let fresh = !force
            && self
                .list_cache
                .as_ref()
                .is_some_and(|cache| cache.is_fresh(appview, list, ttl_seconds, now));
        if fresh {
            let cache = self.list_cache.as_ref().expect("checked above");
            return Ok((cache.members.clone(), true));
        }
        let members = crate::lists::fetch_list_members(&self.http, appview, list).await?;
        self.list_cache = Some(ListCache {
            appview: appview.to_string(),
            list: list.to_string(),
            members: members.clone(),
            fetched_at: Instant::now(),
        });
        Ok((members, false))
    }

    /// Publish the current arm state to the runtime (M38). Called at startup
    /// and after a settings save, so a later login knows whether to ask. The
    /// sweep period rides along (M42) so the tick hook can throttle the online
    /// sweep; `0` disables it, and a positive value is floored at 60 seconds
    /// (atpcraft's list-cache floor).
    fn emit_join_gate_state(&self) {
        let config = self.load_config().unwrap_or_default();
        let sweep_seconds = if config.join_gate_sweep_seconds == 0 {
            0
        } else {
            config.join_gate_sweep_seconds.max(60)
        };
        self.emit(Event::JoinGateState {
            enabled: config.join_gate_enabled,
            list: config.join_gate_list,
            sweep_seconds,
        });
    }

    /// Enforce the gate for one joining player (M38). The runtime blocks the
    /// login for a bounded time; every failure is a refusal. A linked DID on
    /// the configured list is the only allow. An unlinked player is refused
    /// with a one-time browser link when the shared link token is configured
    /// (M40), so they can link without first being placed.
    async fn check_join_gate(&mut self, request_id: u64, player_uuid: &str, player_name: &str) {
        let config = self.load_config().unwrap_or_default();
        if !config.join_gate_enabled {
            self.emit(Event::JoinGateDecision {
                request_id,
                allowed: true,
                message: String::new(),
            });
            return;
        }
        if config.join_gate_list.trim().is_empty() {
            self.emit(Event::JoinGateDecision {
                request_id,
                allowed: false,
                message: JOIN_GATE_NO_LIST.into(),
            });
            return;
        }
        let verdict = tokio::time::timeout(
            JOIN_GATE_TIMEOUT,
            self.join_gate_verdict(&config, player_uuid, player_name),
        )
        .await;
        let (allowed, message) = match verdict {
            Ok(Ok(JoinGateVerdict::Allowed)) => (true, String::new()),
            Ok(Ok(JoinGateVerdict::NotMember)) => (false, JOIN_GATE_NOT_MEMBER.into()),
            Ok(Ok(JoinGateVerdict::Unlinked(message))) => (false, message),
            Ok(Err(_)) | Err(_) => (false, JOIN_GATE_UNAVAILABLE.into()),
        };
        self.emit(Event::JoinGateDecision {
            request_id,
            allowed,
            message,
        });
    }

    /// The gate verdict for one UUID. Any service or AppView error propagates
    /// so the caller refuses the join. The unlinked branch may create the
    /// browser link inside the same bounded gate read.
    async fn join_gate_verdict(
        &mut self,
        config: &Config,
        player_uuid: &str,
        player_name: &str,
    ) -> crate::error::Result<JoinGateVerdict> {
        if config.server_api_url.trim().is_empty() {
            return Err(AtmosphericError::Message(
                "server_api_url is not configured".into(),
            ));
        }
        let Some(link) =
            identity::fetch_link(&self.http, &config.server_api_url, player_uuid).await?
        else {
            return Ok(JoinGateVerdict::Unlinked(
                self.join_gate_unlinked_message(config, player_uuid, player_name)
                    .await,
            ));
        };
        let outcome = self.check_gate(&config.join_gate_list, &link.did).await?;
        Ok(if outcome.allowed {
            JoinGateVerdict::Allowed
        } else {
            JoinGateVerdict::NotMember
        })
    }

    /// The refusal for an unlinked player, including a freshly issued browser
    /// URL when the server has the shared link token. A failed link request is
    /// not fatal to the refusal; the player can still use an operator code.
    async fn join_gate_unlinked_message(
        &self,
        config: &Config,
        player_uuid: &str,
        player_name: &str,
    ) -> String {
        if config.server_link_token.trim().is_empty() {
            return JOIN_GATE_UNLINKED.into();
        }
        match identity::start_browser_link(
            &self.http,
            &config.server_api_url,
            &config.server_link_token,
            player_uuid,
            player_name,
            config.browser_link_ttl_seconds,
        )
        .await
        {
            Ok(link) => format!(
                "{JOIN_GATE_UNLINKED} Open {} within {} minutes to link, then reconnect.",
                link.url,
                config.browser_link_ttl_seconds.div_ceil(60)
            ),
            Err(_) => JOIN_GATE_UNLINKED.into(),
        }
    }

    /// Sweep the online players against the join gate (M42, atpcraft's
    /// `startWhitelistSweep` / `computeWhitelistKicks`). The runtime already
    /// throttled this to the configured period and supplied the online
    /// players. A failed list refresh — or a timeout — kicks nobody; the
    /// game side only disconnects the players reported here.
    async fn join_gate_sweep(&mut self, players: Vec<SweepPlayer>) {
        if players.is_empty() {
            return;
        }
        let config = self.load_config().unwrap_or_default();
        if !config.join_gate_enabled
            || config.join_gate_list.trim().is_empty()
            || config.server_api_url.trim().is_empty()
        {
            return;
        }
        match tokio::time::timeout(
            JOIN_GATE_SWEEP_TIMEOUT,
            self.join_gate_sweep_kicks(&config, &players),
        )
        .await
        {
            Ok(Ok(kicks)) if !kicks.is_empty() => {
                self.emit(Event::JoinGateKicks { players: kicks })
            }
            // A clean sweep, a failed refresh or a timeout: nothing to do.
            _ => {}
        }
    }

    /// The kick list for one sweep: the online players whose linked DID is not
    /// on a freshly read list. A failed list read propagates, so the caller
    /// kicks nobody. A per-player link lookup error — or an unlinked player —
    /// skips that player, matching atpcraft, which only kicks DIDs it can
    /// confirm are gone.
    async fn join_gate_sweep_kicks(
        &mut self,
        config: &Config,
        players: &[SweepPlayer],
    ) -> crate::error::Result<Vec<SweepPlayer>> {
        let (_, members) = self.fetch_list(&config.join_gate_list).await?;
        let members: HashSet<&str> = members.iter().map(String::as_str).collect();
        let mut kicks = Vec::new();
        for player in players {
            let Ok(Some(link)) =
                identity::fetch_link(&self.http, &config.server_api_url, &player.player_uuid).await
            else {
                continue;
            };
            if !members.contains(link.did.as_str()) {
                kicks.push(player.clone());
            }
        }
        Ok(kicks)
    }

    /// Read each online linked player's live status from their own PDS (M69).
    /// The read is public, so it works logged out. A player whose link or
    /// record cannot be read is left out of the event, so their membership is
    /// unchanged. Nothing is emitted when there is nobody to report.
    async fn live_sweep(&mut self, players: &[SweepPlayer]) {
        if players.is_empty() {
            return;
        }
        let config = self.load_config().unwrap_or_default();
        if config.server_api_url.trim().is_empty() {
            return;
        }
        let now = crate::social::triggers::now_unix();
        let mut entries = Vec::new();
        for player in players {
            let Ok(Some(link)) =
                identity::fetch_link(&self.http, &config.server_api_url, &player.player_uuid).await
            else {
                continue;
            };
            let Ok((did, pds)) =
                presence::resolve_player(&self.http, &self.resolver, &link.did).await
            else {
                continue;
            };
            let Ok(records) = presence::list_records(
                &self.http,
                &pds,
                &did,
                crate::social::live::LIVE_COLLECTION,
            )
            .await
            else {
                continue;
            };
            entries.push(LiveStatusEntry {
                player_uuid: player.player_uuid.clone(),
                live: crate::social::live::is_live(&records, now),
            });
        }
        if !entries.is_empty() {
            self.emit(Event::LiveStatus { players: entries });
        }
    }

    /// Read the labels the AppView attaches to a subject's view (M12, the
    /// labeler read side (a)). Works logged out: the public AppView serves the
    /// view endpoints. Handles resolve via the same directory service as
    /// OAuth login.
    async fn fetch_labels(
        &self,
        subject: &str,
    ) -> crate::error::Result<(String, String, Vec<crate::labels::LabelDigest>)> {
        let config = self.load_config().unwrap_or_default();
        let appview = if config.appview_url.is_empty() {
            crate::lists::DEFAULT_APPVIEW.to_string()
        } else {
            config.appview_url.clone()
        };
        let reference = crate::labels::parse_subject_reference(subject)?;
        let resolved =
            crate::labels::resolve_subject(&self.http, &self.resolver, &reference).await?;
        let labels = crate::labels::view_labels(&self.http, &appview, &resolved).await?;
        Ok((resolved.at_uri, appview, labels))
    }

    /// Query a labeler directly (M12, the labeler read side (b)): resolve the
    /// labeler DID's document, take its `#atproto_labeler` service endpoint,
    /// and page `com.atproto.label.queryLabels` for the subject (default: the
    /// logged-in account's own DID — the atpcraft case is a server labeler
    /// labeling player accounts).
    async fn fetch_labeler_labels(
        &self,
        labeler: &str,
        subject: Option<&str>,
    ) -> crate::error::Result<(String, String, Vec<crate::labels::LabelDigest>)> {
        // The default subject is the logged-in account's DID — fail before any
        // network call when there is no session.
        let pattern = match subject {
            Some(raw) => {
                let reference = crate::labels::parse_subject_reference(raw)?;
                crate::labels::resolve_subject(&self.http, &self.resolver, &reference)
                    .await?
                    .pattern
            }
            None => self.did.clone().ok_or(AtmosphericError::NotLoggedIn)?,
        };
        let labeler_did = if labeler.starts_with("did:") {
            labeler.to_string()
        } else {
            crate::oauth::resolve_handle(&self.http, &self.resolver, labeler).await?
        };
        let doc =
            crate::oauth::resolve_did_document(&self.http, &self.resolver, &labeler_did).await?;
        let endpoint = crate::labels::labeler_endpoint(&doc)?;
        let labels =
            crate::labels::query_labels(&self.http, &endpoint, std::slice::from_ref(&pattern))
                .await?;
        Ok((pattern, format!("{labeler_did} ({endpoint})"), labels))
    }

    /// Read a player's latest `at.atpcraft.player.snapshot` record from their
    /// own PDS and verify its endorsement (M13, the atpcraft presence read
    /// side). Unauthenticated: the subject's PDS serves `listRecords` for
    /// public repos, so this works logged out.
    async fn fetch_player(
        &self,
        subject: &str,
    ) -> crate::error::Result<(String, String, Option<PlayerDigest>)> {
        let config = self.load_config().unwrap_or_default();
        let (did, pds) = presence::resolve_player(&self.http, &self.resolver, subject).await?;
        let records =
            presence::list_records(&self.http, &pds, &did, records::SNAPSHOT_COLLECTION).await?;
        let keys = self.verification_keys(&config);
        let snapshot = presence::latest(&records)
            .map(|(rkey, value)| presence::digest(&did, &rkey, &value, &keys))
            .transpose()?;
        Ok((did, pds, snapshot))
    }

    /// Read an account's Bluesky profile (M24, atpcraft profile pronouns):
    /// the AppView's `getProfile` plus the direct `app.bsky.actor.profile`
    /// record from the account's own PDS, with atpcraft's precedence applied
    /// by [`profiles::fetch_profile`]. Both reads are unauthenticated, so this
    /// works logged out.
    async fn fetch_profile(
        &self,
        subject: &str,
    ) -> crate::error::Result<(String, String, profiles::ProfileDigest)> {
        let config = self.load_config().unwrap_or_default();
        let appview = if config.appview_url.is_empty() {
            crate::lists::DEFAULT_APPVIEW.to_string()
        } else {
            config.appview_url.clone()
        };
        profiles::fetch_profile(&self.http, &self.resolver, &appview, subject).await
    }

    /// Read a player's `at.atpcraft.player.chat` records from their own PDS
    /// (M16, the read side of the M5 chat mirror): unauthenticated
    /// listRecords, ordered by `sentAt`, reduced to the total plus the newest
    /// few. Chat records are unsigned by design — no endorsement to verify.
    async fn fetch_chat(
        &self,
        subject: &str,
    ) -> crate::error::Result<(String, String, usize, Vec<chats::ChatDigest>)> {
        let (did, pds) = presence::resolve_player(&self.http, &self.resolver, subject).await?;
        let records =
            presence::list_records(&self.http, &pds, &did, records::CHAT_COLLECTION).await?;
        let (total, items) = chats::history(&did, &records, chats::HISTORY_LIMIT);
        Ok((did, pds, total, items))
    }

    /// Read generic records from any collection in a subject's own PDS (M44):
    /// unauthenticated listRecords, reduced to the total plus the newest few
    /// records as compact JSON strings. The records are arbitrary lexicons, so
    /// nothing is parsed or verified.
    async fn fetch_records(
        &self,
        subject: &str,
        collection: &str,
    ) -> crate::error::Result<(String, String, String, usize, Vec<String>)> {
        let (did, pds) = presence::resolve_player(&self.http, &self.resolver, subject).await?;
        let records = presence::list_records(&self.http, &pds, &did, collection).await?;
        let total = records.len();
        // listRecords serves a collection newest-first; take the newest few and
        // reverse them into display order (oldest first).
        let items = records
            .iter()
            .take(RECORDS_HISTORY_LIMIT)
            .rev()
            .map(|(_, value)| value.to_string())
            .collect();
        Ok((did, pds, collection.to_string(), total, items))
    }

    /// Read a player's latest `at.atpcraft.player.skin` record from their own
    /// PDS, verify the endorsement, and — only when it verifies — download
    /// the skin/cape blobs into the storage folder (M14, the atpcraft
    /// skin-sync read side). The listRecords/getBlob calls are
    /// unauthenticated, so this works logged out.
    async fn fetch_player_skin(
        &self,
        subject: &str,
    ) -> crate::error::Result<(String, String, Option<skins::SkinDigest>)> {
        let config = self.load_config().unwrap_or_default();
        let (did, pds) = presence::resolve_player(&self.http, &self.resolver, subject).await?;
        let records =
            presence::list_records(&self.http, &pds, &did, records::SKIN_COLLECTION).await?;
        let keys = self.verification_keys(&config);
        let Some((rkey, value)) = skins::latest_skin(&records) else {
            return Ok((did, pds, None));
        };
        let mut digest = skins::digest(&did, &rkey, &value, &keys)?;
        // Only verified records have their blobs persisted — an unverified
        // record is reported (with its verdict) but nothing is downloaded.
        if matches!(digest.verdict, records::EndorsementVerdict::Verified { .. }) {
            for blob in [&mut digest.skin, &mut digest.cape].into_iter().flatten() {
                self.save_verified_blob(&pds, &did, blob).await?;
            }
        }
        Ok((did, pds, Some(digest)))
    }

    /// Read another account's `at.atpcraft.server.profile` record from their
    /// own PDS, verify its signing key against the trusted set (the mod's own
    /// signing key plus `trusted_server_keys`), and return the HUD digest
    /// (M19, the read side of M10). The listRecords call is unauthenticated,
    /// so this works logged out.
    async fn fetch_server_profile(
        &self,
        subject: &str,
    ) -> crate::error::Result<(String, String, Option<servers::ServerDigest>)> {
        let config = self.load_config().unwrap_or_default();
        let (did, pds) = servers::resolve_server(&self.http, &self.resolver, subject).await?;
        let records =
            servers::list_records(&self.http, &pds, &did, records::SERVER_PROFILE_COLLECTION)
                .await?;
        let keys = self.verification_keys(&config);
        let Some((rkey, value)) = servers::latest(&records) else {
            return Ok((did, pds, None));
        };
        let digest = servers::digest(&did, &rkey, &value, &keys)?;
        Ok((did, pds, Some(digest)))
    }
    /// Read a server's published card (#191, M69 read side): a public read
    /// against the subject's own PDS, so it works logged out. The liveness
    /// verdict compares the record's `createdAt` with the worker's clock.
    async fn fetch_server_card(
        &self,
        subject: &str,
    ) -> crate::error::Result<(String, String, Option<card::digest::CardDigest>)> {
        let now_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_secs() as i64)
            .unwrap_or_default();
        card::digest::fetch_card(&self.http, &self.resolver, subject, now_epoch).await
    }

    /// Read and verify a published Counting Stones tally (#193): a public
    /// read against the subject's own PDS, so it works logged out. The
    /// signature verdict is self-contained in the record's public key.
    async fn fetch_poll(
        &self,
        subject: &str,
    ) -> crate::error::Result<(String, String, Option<poll::digest::PollDigest>)> {
        poll::digest::fetch_poll(&self.http, &self.resolver, subject).await
    }

    /// Read a player's active cosmetic warrants (#192). The issuer allowlist
    /// comes from the worker's own settings file, never from the game process,
    /// so a caller cannot self-attest a rank by naming its own key.
    async fn fetch_warrants(
        &self,
        subject: &str,
    ) -> crate::error::Result<(
        String,
        String,
        Option<Vec<crate::warrant::digest::WarrantLine>>,
    )> {
        let config = self.load_config()?;
        if config.warrant_issuers.is_empty() {
            let (did, pds) =
                crate::social::servers::resolve_server(&self.http, &self.resolver, subject).await?;
            return Ok((did, pds, None));
        }
        let (did, pds, digest) = crate::warrant::digest::fetch_warrants(
            &self.http,
            &self.resolver,
            subject,
            &config.warrant_issuers,
        )
        .await?;
        Ok((did, pds, Some(digest.warrants)))
    }

    /// Verify a handle cryptographically (#185). The nonce is written as a
    /// throwaway record through the player's own authenticated session to
    /// force a fresh signed commit; the public verification then checks that
    /// commit against the PLC-anchored key and both handle directions. The
    /// subject must be the logged-in account — writing someone else's nonce
    /// would prove nothing about that subject.
    async fn verify_handle(&self, subject: &str) -> crate::error::Result<proof::HandleProof> {
        let (agent, did) = match (&self.agent, self.did.clone()) {
            (Some(agent), Some(did)) => (agent, did),
            _ => return Err(AtmosphericError::NotLoggedIn),
        };
        let (subject_did, _) =
            crate::social::servers::resolve_server(&self.http, &self.resolver, subject).await?;
        if subject_did != did {
            return Err(AtmosphericError::Message(format!(
                "subject {subject} resolves to {subject_did}, not the logged-in account {did}"
            )));
        }

        let challenge = proof::Challenge::fresh()?;
        let created_at = serde_json::to_value(atrium_api::types::string::Datetime::now())
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        let record = serde_json::json!({
            "$type": proof::NONCE_COLLECTION,
            "nonce": challenge.nonce,
            "createdAt": created_at,
        });
        actions::create_record_json(
            agent,
            &did,
            proof::NONCE_COLLECTION,
            Some(&challenge.nonce),
            record,
        )
        .await?;

        proof::verify_handle(&self.http, &self.resolver, subject, &challenge).await
    }

    /// Resolve a player's linked DID through the M35 identity service. Unlike
    /// `linked_self`, a poll accepts any linked DID — the voter does not have
    /// to be the account this worker is logged in as.
    async fn linked_did(
        &self,
        player_uuid: &str,
        player_name: &str,
    ) -> crate::error::Result<String> {
        let config = self.load_config()?;
        if config.server_api_url.trim().is_empty() {
            return Err(AtmosphericError::Message(
                "server_api_url is not configured; voting needs the identity service link map"
                    .into(),
            ));
        }
        let Some(link) =
            identity::fetch_link(&self.http, &config.server_api_url, player_uuid).await?
        else {
            return Err(AtmosphericError::Message(format!(
                "{player_name} is not linked to a Bluesky account; run /atmospheric link first"
            )));
        };
        Ok(link.did)
    }

    /// Open a Counting Stones ballot box (#193). Validation happens before
    /// any state is stored, so a malformed question or close time cannot open
    /// a poll that later fails at publication.
    fn open_poll(
        &mut self,
        poll_id: &str,
        question: String,
        options: Vec<String>,
        closes_at: &str,
    ) {
        if poll_id.is_empty()
            || poll_id.len() > 64
            || !poll_id
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~'))
        {
            self.fail("poll id must be 1–64 record-key characters (letters, digits, -_.~)");
            return;
        }
        if self.polls.contains_key(poll_id) {
            self.fail(format!("poll {poll_id} is already open or published"));
            return;
        }
        if let Err(reason) = crate::poll::record::validate_poll_spec(&question, &options, closes_at)
        {
            self.fail(format!("the poll is not valid: {reason}"));
            return;
        }
        let closes_epoch = card::digest::epoch_seconds(closes_at).unwrap_or_default();
        let now_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_secs() as i64)
            .unwrap_or_default();
        if closes_epoch <= now_epoch {
            self.fail("the poll must close in the future");
            return;
        }
        self.polls.insert(
            poll_id.to_string(),
            PollState::new(question.clone(), options.clone(), closes_at.to_string()),
        );
        self.emit(Event::PollOpened {
            poll_id: poll_id.to_string(),
            question,
            options,
            closes_at: closes_at.to_string(),
        });
    }

    /// Cast one vote in an open poll (#193). One linked DID gets one vote;
    /// the private salt is drawn here in the worker and never crosses to the
    /// game. The event names only the voter, never the choice.
    async fn vote_poll(
        &mut self,
        poll_id: &str,
        player_uuid: &str,
        player_name: &str,
        choice: u16,
    ) -> crate::error::Result<()> {
        let state = self
            .polls
            .get(poll_id)
            .ok_or_else(|| AtmosphericError::Message(format!("no poll named {poll_id}")))?;
        if state.published_uri.is_some() {
            return Err(AtmosphericError::Message(format!(
                "poll {poll_id} is already closed"
            )));
        }
        let closes_epoch = card::digest::epoch_seconds(&state.closes_at).unwrap_or_default();
        let now_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_secs() as i64)
            .unwrap_or_default();
        if closes_epoch <= now_epoch {
            return Err(AtmosphericError::Message(format!(
                "poll {poll_id} has closed"
            )));
        }
        if usize::from(choice) >= state.options.len() {
            return Err(AtmosphericError::Message(format!(
                "choice {choice} is outside the poll's {} options",
                state.options.len()
            )));
        }
        let did = self.linked_did(player_uuid, player_name).await?;
        let state = self
            .polls
            .get_mut(poll_id)
            .expect("the poll is still present");
        if !state.voters.insert(did.clone()) {
            return Err(AtmosphericError::Message(format!(
                "{player_name} has already voted in {poll_id}"
            )));
        }
        let ballot =
            poll::ballot::Ballot::new(poll_id, &did, choice, poll::ballot::Ballot::fresh_salt());
        state.ballots.push(ballot);
        self.emit(Event::PollVote {
            poll_id: poll_id.to_string(),
            did,
        });
        Ok(())
    }

    /// Close a poll and publish its signed tally in one record write (#193).
    /// The signing key is the worker's persisted endorsement key; the game
    /// never sees it. Receipts stay in the worker for per-voter retrieval.
    async fn close_poll(&mut self, poll_id: &str) -> crate::error::Result<()> {
        let state = self
            .polls
            .get(poll_id)
            .ok_or_else(|| AtmosphericError::Message(format!("no poll named {poll_id}")))?;
        if state.published_uri.is_some() {
            return Err(AtmosphericError::Message(format!(
                "poll {poll_id} is already published"
            )));
        }
        if state.ballots.is_empty() {
            return Err(AtmosphericError::Message(format!(
                "poll {poll_id} has no votes to publish"
            )));
        }
        if self.agent.is_none() || self.did.is_none() {
            return Err(AtmosphericError::NotLoggedIn);
        }
        // Clone the immutable inputs so the agent borrow ends before the
        // mutable borrow that stores the receipts.
        let state = self.polls.get(poll_id).expect("the poll is still present");
        let question = state.question.clone();
        let options = state.options.clone();
        let closes_at = state.closes_at.clone();
        let ballots = state.ballots.clone();
        let key = self.endorsement_key()?;
        let now = atrium_api::types::string::Datetime::now();
        let created_at = serde_json::to_value(&now)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        let (record, receipts) =
            poll::ballot::publish(question, options, closes_at, created_at, &ballots, &key)?;
        if let Err(reason) = record.validate_structure() {
            return Err(AtmosphericError::Message(format!(
                "the poll tally is not publishable: {reason}"
            )));
        }
        let (Some(agent), Some(account_did)) = (&self.agent, self.did.clone()) else {
            return Err(AtmosphericError::NotLoggedIn);
        };
        let mut value = serde_json::to_value(&record)?;
        value["$type"] = serde_json::json!(poll::record::POLL_COLLECTION);
        let uri = actions::create_record_json(
            agent,
            &account_did,
            poll::record::POLL_COLLECTION,
            Some(poll_id),
            value,
        )
        .await?;
        let state = self
            .polls
            .get_mut(poll_id)
            .expect("the poll is still present");
        state.receipts = receipts;
        state.published_uri = Some(uri.clone());
        self.emit(Event::PollPublished {
            poll_id: poll_id.to_string(),
            uri,
            record: Box::new(record),
        });
        Ok(())
    }

    /// Return only the requesting voter's private receipt (#193). A receipt
    /// carries their salted choice, so handing every receipt to every player
    /// would break ballot secrecy even though the PDS never sees one.
    async fn poll_receipt(
        &mut self,
        poll_id: &str,
        player_uuid: &str,
        player_name: &str,
    ) -> crate::error::Result<()> {
        let state = self
            .polls
            .get(poll_id)
            .ok_or_else(|| AtmosphericError::Message(format!("no poll named {poll_id}")))?;
        let published = state.published_uri.is_some();
        let did = self.linked_did(player_uuid, player_name).await?;
        if !published {
            return Err(AtmosphericError::Message(format!(
                "poll {poll_id} has not published a tally yet"
            )));
        }
        let state = self.polls.get(poll_id).expect("the poll is still present");
        let receipt = state
            .receipts
            .iter()
            .find(|receipt| receipt.did == did)
            .ok_or_else(|| {
                AtmosphericError::Message(format!("{player_name} did not vote in {poll_id}"))
            })?
            .clone();
        self.emit(Event::PollReceipt {
            poll_id: poll_id.to_string(),
            did,
            receipt: Box::new(receipt),
        });
        Ok(())
    }

    /// Read one of an account's public social graphs (M20): follows,
    /// followers, blocks or mutes via the AppView. The reads are
    /// unauthenticated, so this works logged out.
    async fn fetch_graph(
        &self,
        kind: &str,
        subject: &str,
    ) -> crate::error::Result<(String, String, String, Vec<graph::GraphMember>)> {
        let kind = graph::GraphKind::from_key(kind).ok_or_else(|| {
            AtmosphericError::Message(format!(
                "unknown graph kind {kind:?} (want follows, followers, blocks or mutes)"
            ))
        })?;
        let config = self.load_config().unwrap_or_default();
        let appview = if config.appview_url.is_empty() {
            crate::lists::DEFAULT_APPVIEW.to_string()
        } else {
            config.appview_url.clone()
        };
        let actor = graph::resolve_subject(&self.http, &self.resolver, subject).await?;
        let members = graph::fetch_graph(&self.http, &appview, kind, &actor).await?;
        Ok((kind.key().to_string(), actor, appview, members))
    }

    /// Write one relationship (M23): follow/block create a record in your
    /// repo, unfollow/unblock find and delete the matching record, and
    /// mute/unmute call the AppView's private mute procedures. The subject is
    /// resolved to a DID before anything is written, and self-actions are
    /// refused before any network call.
    async fn graph_write(
        &mut self,
        action: &str,
        subject: &str,
    ) -> crate::error::Result<(String, String)> {
        let action = graph::GraphAction::from_key(action).ok_or_else(|| {
            AtmosphericError::Message(format!(
                "unknown graph action {action:?} (want follow, unfollow, block, unblock, mute or unmute)"
            ))
        })?;
        let (Some(agent), Some(did)) = (&self.agent, &self.did) else {
            return Err(AtmosphericError::NotLoggedIn);
        };
        let target = graph::resolve_subject(&self.http, &self.resolver, subject).await?;
        if target == *did {
            return Err(AtmosphericError::Message(
                "you cannot follow, block or mute your own account".into(),
            ));
        }
        match action {
            graph::GraphAction::Follow => {
                let rkey = self.tid.next_tid();
                actions::create_record_json(
                    agent,
                    did,
                    graph::FOLLOW_COLLECTION,
                    Some(&rkey),
                    graph::follow_record(&target),
                )
                .await?;
            }
            graph::GraphAction::Block => {
                let rkey = self.tid.next_tid();
                actions::create_record_json(
                    agent,
                    did,
                    graph::BLOCK_COLLECTION,
                    Some(&rkey),
                    graph::block_record(&target),
                )
                .await?;
            }
            graph::GraphAction::Unfollow | graph::GraphAction::Unblock => {
                let collection = action.collection().expect("removals have a collection");
                let config = self.load_config().unwrap_or_default();
                let pds = if config.pds_url.is_empty() {
                    "https://bsky.social".to_string()
                } else {
                    config.pds_url
                };
                // Public repos serve listRecords unauthenticated, so the
                // worker reads its own repo the same way the M13/M14 reads do.
                let records = presence::list_records(&self.http, &pds, did, collection).await?;
                let rkeys = graph::rkeys_for_subject(&records, &target);
                if rkeys.is_empty() {
                    let verb = if action == graph::GraphAction::Unfollow {
                        "following"
                    } else {
                        "blocking"
                    };
                    return Err(AtmosphericError::Message(format!(
                        "you are not {verb} {target}"
                    )));
                }
                for rkey in rkeys {
                    actions::delete_record(agent, did, collection, &rkey).await?;
                }
            }
            graph::GraphAction::Mute => actions::mute_actor(agent, &target).await?,
            graph::GraphAction::Unmute => actions::unmute_actor(agent, &target).await?,
        }
        Ok((action.key().to_string(), target))
    }

    /// Reply to a post (M21): fetch the target's strong ref + thread root
    /// from the author's PDS, then publish an `app.bsky.feed.post` with
    /// `reply: { root, parent }` to your own repo.
    async fn reply(&self, uri: &str, text: &str) -> crate::error::Result<String> {
        if text.trim().is_empty() {
            return Err(AtmosphericError::Message("the reply text is empty".into()));
        }
        let (Some(agent), Some(did)) = (&self.agent, &self.did) else {
            return Err(AtmosphericError::NotLoggedIn);
        };
        let target = interactions::resolve_post(&self.http, &self.resolver, uri).await?;
        let (parent, value) = interactions::fetch_ref(&self.http, &target.pds, &target.uri).await?;
        let targets = interactions::reply_targets(parent, &value);
        let record = interactions::reply_record(text, &targets);
        actions::create_record_json(agent, did, interactions::POST_COLLECTION, None, record).await
    }

    /// Like a post (M21): fetch its strong ref and publish an
    /// `app.bsky.feed.like` record to your own repo.
    async fn like(&self, uri: &str) -> crate::error::Result<String> {
        let (Some(agent), Some(did)) = (&self.agent, &self.did) else {
            return Err(AtmosphericError::NotLoggedIn);
        };
        let target = interactions::resolve_post(&self.http, &self.resolver, uri).await?;
        let (parent, _) = interactions::fetch_ref(&self.http, &target.pds, &target.uri).await?;
        actions::create_record_json(
            agent,
            did,
            interactions::LIKE_COLLECTION,
            None,
            interactions::like_record(&parent),
        )
        .await
    }

    /// Repost a post (M21): fetch its strong ref and publish an
    /// `app.bsky.feed.repost` record to your own repo.
    async fn repost(&self, uri: &str) -> crate::error::Result<String> {
        let (Some(agent), Some(did)) = (&self.agent, &self.did) else {
            return Err(AtmosphericError::NotLoggedIn);
        };
        let target = interactions::resolve_post(&self.http, &self.resolver, uri).await?;
        let (parent, _) = interactions::fetch_ref(&self.http, &target.pds, &target.uri).await?;
        actions::create_record_json(
            agent,
            did,
            interactions::REPOST_COLLECTION,
            None,
            interactions::repost_record(&parent),
        )
        .await
    }

    /// Download one blob and save it under `<storage>/skins/<cid>.png`,
    /// rejecting non-PNG content and anything over the lexicon's 1 MiB cap
    /// before writing (the worker owns disk I/O).
    async fn save_verified_blob(
        &self,
        pds: &str,
        did: &str,
        blob: &mut skins::BlobDigest,
    ) -> crate::error::Result<()> {
        if blob.cid.is_empty() {
            return Ok(());
        }
        let (mime, bytes) = skins::get_blob(&self.http, pds, did, &blob.cid).await?;
        if crate::actions::image_mime(&bytes) != Some("image/png") {
            return Err(AtmosphericError::Message(format!(
                "blob {} is not a PNG (content-type {mime})",
                blob.cid
            )));
        }
        if bytes.len() > records::MAX_SKIN_BYTES {
            return Err(AtmosphericError::Message(format!(
                "blob {} is over the lexicon's 1 MiB cap ({} bytes)",
                blob.cid,
                bytes.len()
            )));
        }
        blob.mime_type = mime;
        blob.size = bytes.len() as u64;
        let dir = self.storage_dir.join(SKINS_DIR);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.png", blob.cid));
        std::fs::write(&path, &bytes)?;
        blob.path = Some(path.display().to_string());
        Ok(())
    }

    /// The endorsement verification keys for presence reads (M13): the mod's
    /// own signing key when one is persisted (not created just for a read),
    /// plus the `trusted_server_keys` from the settings file. Malformed
    /// entries are skipped, as atpcraft's `TrustedServerKeys` does — a skipped
    /// key simply shows up as an unknown endorser in the verdict.
    fn verification_keys(&self, config: &Config) -> HashMap<String, VerifyingKey> {
        let mut keys = HashMap::new();
        if let Ok(raw) = std::fs::read_to_string(self.storage_dir.join(SIGNING_KEY_FILE))
            && let Ok(file) = serde_json::from_str::<signing::SigningKeyFile>(&raw)
            && let Ok(key) = signing::from_key_file(&file)
        {
            keys.insert(file.key_id, key.verifying_key());
        }
        for entry in &config.trusted_server_keys {
            if let Ok(key) = signing::verifying_key_from_spki_b64(&entry.public_key) {
                let key_id = if entry.key_id.is_empty() {
                    signing::key_id_of(&key)
                } else {
                    entry.key_id.clone()
                };
                keys.insert(key_id, key);
            }
        }
        keys
    }

    /// Load the endorsement key from the storage folder, or generate and
    /// persist a fresh one (worker owns disk I/O).
    fn load_or_create_signing_key(&self) -> crate::error::Result<SigningKey> {
        let path = self.storage_dir.join(SIGNING_KEY_FILE);
        if let Ok(raw) = std::fs::read_to_string(&path) {
            let file: signing::SigningKeyFile = serde_json::from_str(&raw)?;
            return signing::from_key_file(&file);
        }
        let key = signing::generate();
        let file = signing::key_file_of(&key);
        std::fs::create_dir_all(&self.storage_dir)?;
        write_private(&path, serde_json::to_string_pretty(&file)?)?;
        Ok(key)
    }

    fn save_snapshot_state(&self) -> crate::error::Result<()> {
        let state = SnapshotState {
            version: self.snapshot_version,
        };
        std::fs::write(
            self.storage_dir.join(SNAPSHOT_STATE_FILE),
            serde_json::to_string(&state)?,
        )?;
        Ok(())
    }

    /// Claim a server identity pairing code as the logged-in player (M36).
    /// Nothing is sent unless the explicit command is used, and the request
    /// carries no session token or game data.
    async fn claim_server_link(&self, code: &str) {
        let Some(did) = self.did.as_deref() else {
            self.fail("not logged in: /atmospheric link needs a player account");
            return;
        };
        let config = match self.load_config() {
            Ok(config) => config,
            Err(error) => {
                self.fail(format!("could not read the settings file: {error}"));
                return;
            }
        };
        if config.server_api_url.trim().is_empty() {
            self.fail(
                "server_api_url is not configured: set the M35 identity service URL in config.json",
            );
            return;
        }
        let handle = self
            .stored_session
            .as_ref()
            .map(|session| session.handle.trim())
            .filter(|handle| !handle.is_empty());
        match identity::claim(&self.http, &config.server_api_url, code, did, handle).await {
            Ok(link) => self.emit(Event::Status(format!(
                "atmospheric: linked {} ({}) to {}",
                link.player_name, link.player_uuid, link.did
            ))),
            Err(error) => self.fail(error.to_string()),
        }
    }

    /// Start M39 browser linking for an online player. The worker asks the
    /// identity service for a one-time URL using the server-only link token.
    /// The player's UUID was supplied by the game hook; the browser never
    /// chooses it, so an OAuth login cannot claim another player's UUID.
    async fn start_browser_link(&self, player_uuid: &str, player_name: &str) {
        let config = match self.load_config() {
            Ok(config) => config,
            Err(error) => {
                self.fail(format!("could not read the settings file: {error}"));
                return;
            }
        };
        if config.server_api_url.trim().is_empty() {
            self.fail(
                "server_api_url is not configured: set the M35 identity service URL in config.json",
            );
            return;
        }
        if config.server_link_token.trim().is_empty() {
            self.fail(
                "server_link_token is not configured: copy the identity service's ATMOSPHERIC_SERVER_LINK_TOKEN into config.json",
            );
            return;
        }
        match identity::start_browser_link(
            &self.http,
            &config.server_api_url,
            &config.server_link_token,
            player_uuid,
            player_name,
            config.browser_link_ttl_seconds,
        )
        .await
        {
            Ok(link) => self.emit(Event::BrowserLink {
                player_uuid: player_uuid.to_owned(),
                url: link.url,
                expires_at: link.expires_at,
            }),
            Err(error) => self.fail(error.to_string()),
        }
    }

    /// Start M64 browser skin uploading for an online, already-linked player.
    async fn start_skin_upload(&self, player_uuid: &str, player_name: &str) {
        let config = match self.load_config() {
            Ok(config) => config,
            Err(error) => {
                self.fail(format!("could not read the settings file: {error}"));
                return;
            }
        };
        if config.server_api_url.trim().is_empty() {
            self.fail(
                "server_api_url is not configured: set the M35 identity service URL in config.json",
            );
            return;
        }
        if config.server_link_token.trim().is_empty() {
            self.fail(
                "server_link_token is not configured: copy the identity service's ATMOSPHERIC_SERVER_LINK_TOKEN into config.json",
            );
            return;
        }
        match identity::start_skin_upload(
            &self.http,
            &config.server_api_url,
            &config.server_link_token,
            player_uuid,
            player_name,
            config.browser_link_ttl_seconds,
        )
        .await
        {
            Ok(link) => self.emit(Event::SkinUploadLink {
                player_uuid: player_uuid.to_owned(),
                url: link.url,
                expires_at: link.expires_at,
            }),
            Err(error) => self.fail(error.to_string()),
        }
    }

    /// App-password login: read the settings file, log in, cache the agent
    /// and the DID from `get_session`.
    async fn login(&mut self) {
        self.emit(Event::Session(SessionState::LoggingIn));
        let config = match self.load_config() {
            Ok(config) => config,
            Err(error) => {
                self.emit(Event::Session(SessionState::Failed {
                    message: format!("could not read the settings file: {error}"),
                }));
                return;
            }
        };
        if !config.is_usable() {
            self.emit(Event::Session(SessionState::Failed {
                message: format!(
                    "not configured: set pds_url, identifier and app_password in {}",
                    self.config_path().display()
                ),
            }));
            return;
        }
        match session::login(&config, self.dpop.clone()).await {
            Ok((agent, stored)) => {
                // Session check after login, as the docs promise.
                if let Err(error) = agent.api.com.atproto.server.get_session().await {
                    self.emit(Event::Session(SessionState::Failed {
                        message: AtmosphericError::protocol(error).to_string(),
                    }));
                    return;
                }
                let did = stored.did.clone();
                self.agent = Some(agent);
                self.did = Some(did.clone());
                self.poll_interval_secs = config.poll_interval_secs.max(5);
                self.post_chat_messages = config.post_chat_messages;
                self.player_data_sync_enabled = config.player_data_sync_enabled;
                self.post_death_messages = config.post_death_messages;
                self.post_achievement_messages = config.post_achievement_messages;
                self.post_screenshots = config.post_screenshots;
                self.image_post_target = config.image_post_target;
                self.persist_session = config.persist_session;
                self.chat_server_id = config.chat_server_id.clone();
                self.identifier = config.identifier.clone();
                if config.persist_session {
                    self.stored_session = Some(stored.clone());
                    if let Err(error) = self.save_session(&stored) {
                        self.fail(format!("could not persist the session file: {error}"));
                    }
                }
                self.emit(Event::Session(SessionState::LoggedIn { did }));
                self.colibri_profile_checked = false;
                self.colibri_player_membership_checked = false;
                self.check_colibri_player_membership().await;
                self.check_colibri_profile().await;
            }
            Err(error) => self.emit(Event::Session(SessionState::Failed {
                message: AtmosphericError::protocol(error).to_string(),
            })),
        }
    }

    /// Start a localhost OAuth login for the player (M8).
    fn start_login_oauth(&mut self, handle: String) {
        self.start_oauth(handle, OAuthTarget::Player);
    }

    /// Start a per-player localhost OAuth login for the Fabric companion.
    fn start_player_session_oauth(
        &mut self,
        request_id: u64,
        player_uuid: &str,
        player_name: &str,
        handle: String,
    ) {
        self.start_oauth(
            handle,
            OAuthTarget::PlayerSession {
                request_id,
                player_uuid: player_uuid.to_owned(),
                player_name: player_name.to_owned(),
            },
        );
    }

    /// Start a localhost OAuth login for the separate server account (M25).
    fn start_server_login_oauth(&mut self, handle: String) {
        self.start_oauth(handle, OAuthTarget::Server);
    }

    /// Start a localhost OAuth login (M8/M25). The browser flow runs on a
    /// spawned task so the command loop stays responsive (Shutdown works while
    /// the browser is open); its result arrives on the oauth channel tagged
    /// with the target session.
    fn start_oauth(&mut self, handle: String, target: OAuthTarget) {
        match &target {
            OAuthTarget::Player => self.emit(Event::Session(SessionState::LoggingIn)),
            OAuthTarget::Server => {
                self.server_handle = Some(handle.clone());
                self.emit_server_account(SessionState::LoggingIn);
            }
            OAuthTarget::PlayerSession {
                request_id,
                player_uuid,
                player_name,
            } => self.emit(Event::PlayerSessionStatus {
                request_id: *request_id,
                player_uuid: player_uuid.clone(),
                player_name: player_name.clone(),
                state: PlayerSessionState::LoggingIn,
            }),
        }
        // The client_id comes from the settings file when set (hosted client
        // metadata URL); otherwise the loopback default. The scope is the
        // configured base (or the mod's default) plus the grants the features
        // need; the server account also asks for its descriptor grant and the
        // Colibri stream grant, because otherwise a narrow custom scope or a
        // bridged server fails its writes / service-auth mint.
        let config = self.load_config().ok();
        let scope = config
            .as_ref()
            .map(|config| match &target {
                OAuthTarget::Server => oauth::scope_for_server_rpg(
                    &config.oauth_scope,
                    config.colibri_bridge_enabled,
                    &config.colibri_appview_did,
                    config.labeler_enabled,
                    config.rpg_items_enabled,
                ),
                OAuthTarget::Player | OAuthTarget::PlayerSession { .. } => oauth::scope_for_player(
                    &config.oauth_scope,
                    config.colibri_bridge_enabled,
                    &config.colibri_appview_did,
                    config.rpg_items_enabled,
                    config.image_post_target,
                ),
            })
            .unwrap_or_else(|| oauth::DEFAULT_SCOPE.into());
        let client_id = config
            .as_ref()
            .map(|config| config.oauth_client_id(&scope))
            .unwrap_or_else(|| oauth::client_id(&scope));
        let http = self.http.clone();
        let events = self.events.clone();
        let oauth_tx = self.oauth_tx.clone();
        let resolver = self.resolver.clone();
        // A per-player link must open in the player's browser, not on the
        // worker host; the companion receives the URL in a scoped event.
        let authorize_target = match &target {
            OAuthTarget::PlayerSession {
                request_id,
                player_uuid,
                ..
            } => Some(oauth::AuthorizeTarget {
                request_id: *request_id,
                player_uuid: player_uuid.clone(),
            }),
            _ => None,
        };
        let launch_browser = self.launch_browser && authorize_target.is_none();
        tokio::spawn(async move {
            let result = oauth::run_login(oauth::LoginFlow {
                http: &http,
                resolver: &resolver,
                handle: &handle,
                client_id: &client_id,
                scope: &scope,
                redirect_timeout: oauth::REDIRECT_WAIT,
                launch_browser,
                events: &events,
                authorize_target,
            })
            .await;
            let _ = oauth_tx.send((target, result));
        });
    }

    /// Apply a finished OAuth login to the session it belongs to.
    async fn finish_login_oauth(&mut self, target: OAuthTarget, login: oauth::OAuthLogin) {
        match target {
            OAuthTarget::Player => self.finish_player_oauth(login).await,
            OAuthTarget::Server => self.finish_server_oauth(login).await,
            OAuthTarget::PlayerSession {
                request_id,
                player_uuid,
                player_name,
            } => {
                self.finish_player_session_oauth(request_id, &player_uuid, &player_name, login)
                    .await
            }
        }
    }

    /// Apply a finished player OAuth login: build the DPoP-signed agent,
    /// validate the session, persist the refresh token and DPoP key, report
    /// LoggedIn.
    async fn finish_player_oauth(&mut self, login: oauth::OAuthLogin) {
        let oauth::OAuthLogin {
            tokens,
            key,
            pds_url,
            did,
            handle,
            token_endpoint,
            issuer,
            client_id,
            scope,
        } = login;
        match session::agent_for_oauth(&pds_url, &did, &handle, &tokens, key.clone()).await {
            Ok((agent, dpop)) => {
                self.agent = Some(agent);
                self.did = Some(did.clone());
                self.dpop = dpop;
                self.identifier = handle.clone();
                // The settings file may carry newer flags/intervals.
                if let Ok(config) = self.load_config() {
                    self.poll_interval_secs = config.poll_interval_secs.max(5);
                    self.post_chat_messages = config.post_chat_messages;
                    self.player_data_sync_enabled = config.player_data_sync_enabled;
                    self.post_death_messages = config.post_death_messages;
                    self.post_achievement_messages = config.post_achievement_messages;
                    self.post_screenshots = config.post_screenshots;
                    self.image_post_target = config.image_post_target;
                    self.persist_session = config.persist_session;
                    self.chat_server_id = config.chat_server_id.clone();
                }
                let stored = StoredSession {
                    pds_url,
                    did: did.clone(),
                    handle: handle.clone(),
                    refresh_jwt: tokens.refresh_token.clone().unwrap_or_default(),
                    oauth: Some(session::StoredOAuth {
                        dpop_jwk: key.to_jwk_json(),
                        token_endpoint,
                        issuer,
                        client_id,
                        scope,
                    }),
                };
                self.stored_session = Some(stored.clone());
                if self.persist_session
                    && let Err(error) = self.save_session(&stored)
                {
                    self.fail(format!("could not persist the session file: {error}"));
                }
                self.emit(Event::Session(SessionState::LoggedIn { did }));
                self.colibri_profile_checked = false;
                self.colibri_player_membership_checked = false;
                self.check_colibri_player_membership().await;
                self.check_colibri_profile().await;
            }
            Err(error) => self.emit(Event::Session(SessionState::Failed {
                message: error.to_string(),
            })),
        }
    }

    /// Apply a finished per-player OAuth login. The account is only bound to
    /// the UUID when the identity service already links that UUID to the DID
    /// returned by the authorization server; without this check a player could
    /// bind someone else's account to their Minecraft identity.
    async fn finish_player_session_oauth(
        &mut self,
        request_id: u64,
        player_uuid: &str,
        player_name: &str,
        login: oauth::OAuthLogin,
    ) {
        let oauth::OAuthLogin {
            tokens,
            key,
            pds_url,
            did,
            handle,
            token_endpoint,
            issuer,
            client_id,
            scope,
        } = login;
        let linked = match self.load_config() {
            Ok(config) if !config.server_api_url.trim().is_empty() => {
                match identity::fetch_link(&self.http, &config.server_api_url, player_uuid).await {
                    Ok(Some(link)) if link.did == did => Ok(()),
                    Ok(Some(link)) => Err(format!(
                        "{player_name} is linked to {}, not the account that just logged in",
                        link.did
                    )),
                    Ok(None) => Err(format!(
                        "{player_name} has no identity-service link; link the account first"
                    )),
                    Err(error) => Err(format!("identity service lookup failed: {error}")),
                }
            }
            _ => Err(
                "server_api_url is not configured; per-player sessions need the identity service"
                    .into(),
            ),
        };
        if let Err(message) = linked {
            self.emit(Event::PlayerSessionFailed {
                request_id,
                player_uuid: player_uuid.to_owned(),
                message: redact_capability_urls(&message),
            });
            return;
        }
        match session::agent_for_oauth(&pds_url, &did, &handle, &tokens, key.clone()).await {
            Ok((agent, dpop)) => {
                let stored = StoredSession {
                    pds_url,
                    did: did.clone(),
                    handle: handle.clone(),
                    refresh_jwt: tokens.refresh_token.clone().unwrap_or_default(),
                    oauth: Some(session::StoredOAuth {
                        dpop_jwk: key.to_jwk_json(),
                        token_endpoint,
                        issuer,
                        client_id,
                        scope,
                    }),
                };
                self.player_sessions.insert(
                    player_uuid.to_owned(),
                    PlayerSession {
                        agent: Some(agent),
                        did: did.clone(),
                        handle: handle.clone(),
                        stored: stored.clone(),
                        dpop,
                    },
                );
                self.stored_player_sessions
                    .sessions
                    .insert(player_uuid.to_owned(), stored);
                if let Err(error) = self.save_player_sessions() {
                    self.emit(Event::PlayerSessionFailed {
                        request_id,
                        player_uuid: player_uuid.to_owned(),
                        message: format!("could not persist the player session: {error}"),
                    });
                    return;
                }
                self.emit(Event::PlayerSessionReady {
                    request_id,
                    player_uuid: player_uuid.to_owned(),
                    player_name: player_name.to_owned(),
                    did,
                    handle,
                });
            }
            Err(error) => self.emit(Event::PlayerSessionFailed {
                request_id,
                player_uuid: player_uuid.to_owned(),
                message: redact_capability_urls(&error.to_string()),
            }),
        }
    }

    /// Apply a finished server-account OAuth login (M25). The server session is
    /// independent of the player session and always persisted: its purpose is
    /// to act when no player is logged in.
    async fn finish_server_oauth(&mut self, login: oauth::OAuthLogin) {
        let oauth::OAuthLogin {
            tokens,
            key,
            pds_url,
            did,
            handle,
            token_endpoint,
            issuer,
            client_id,
            scope,
        } = login;
        match session::agent_for_oauth(&pds_url, &did, &handle, &tokens, key.clone()).await {
            Ok((agent, dpop)) => {
                self.server_agent = Some(agent);
                self.server_did = Some(did.clone());
                self.server_handle = Some(handle.clone());
                self.server_dpop = dpop;
                if let Ok(config) = self.load_config() {
                    self.server_token_refresh_secs =
                        config.server_account_token_refresh_seconds.max(1);
                }
                let stored = StoredSession {
                    pds_url,
                    did: did.clone(),
                    handle,
                    refresh_jwt: tokens.refresh_token.clone().unwrap_or_default(),
                    oauth: Some(session::StoredOAuth {
                        dpop_jwk: key.to_jwk_json(),
                        token_endpoint,
                        issuer,
                        client_id,
                        scope,
                    }),
                };
                self.server_stored_session = Some(stored.clone());
                if let Err(error) = self.save_server_session(&stored) {
                    self.fail(format!(
                        "could not persist the server-account session file: {error}"
                    ));
                }
                self.emit_server_account(SessionState::LoggedIn { did });
                self.maybe_start_colibri().await;
                self.auto_publish_server_profile().await;
                self.auto_publish_labeler_declaration().await;
            }
            Err(error) => self.emit_server_account(SessionState::Failed {
                message: error.to_string(),
            }),
        }
    }

    /// Report a server-account event with the handle and DID the worker knows.
    fn emit_server_account(&self, state: SessionState) {
        self.emit(Event::ServerAccount {
            state,
            handle: self.server_handle.clone(),
            did: self.server_did.clone(),
        });
    }

    /// Report the current server-account state on demand (M25).
    fn emit_server_account_status(&self) {
        let state = match &self.server_did {
            Some(did) => SessionState::LoggedIn { did: did.clone() },
            None => SessionState::LoggedOut,
        };
        self.emit_server_account(state);
    }

    /// Drop the server-account session and delete its persisted refresh token.
    fn logout_server_account(&mut self) {
        self.stop_colibri(true);
        self.server_agent = None;
        self.server_did = None;
        self.server_handle = None;
        self.server_stored_session = None;
        self.server_dpop = oauth::new_shared_dpop();
        let path = self.storage_dir.join(SERVER_SESSION_FILE);
        if let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            self.fail(format!(
                "could not delete the server-account session file: {error}"
            ));
            return;
        }
        self.emit_server_account(SessionState::LoggedOut);
    }

    /// Whether the M61 game triggers are configured: the labeler is enabled
    /// and both the identity service and its admin token are set.
    fn labeler_triggers(&self) -> Option<(String, String)> {
        let config = self.load_config().ok()?;
        if !config.labeler_enabled
            || config.server_api_url.trim().is_empty()
            || config.server_admin_token.trim().is_empty()
        {
            return None;
        }
        Some((
            config
                .server_api_url
                .trim()
                .trim_end_matches('/')
                .to_string(),
            config.server_admin_token,
        ))
    }

    /// Ensure the labels for these players' linked DIDs (M61/M62). The
    /// identity reads and label query happen before any write, so a failed
    /// lookup never produces a partial set. Best-effort, like every automatic
    /// trigger: an unreachable service or an unlinked player stays silent.
    async fn labeler_online(&mut self, players: &[LabelerPlayer]) {
        let Some((base, token)) = self.labeler_triggers() else {
            return;
        };
        let mut linked: Vec<(String, triggers::PlayerActivity)> = Vec::new();
        for player in players {
            let Ok(Some(link)) = identity::fetch_link(&self.http, &base, &player.player_uuid).await
            else {
                continue;
            };
            let activity = triggers::PlayerActivity {
                online: true,
                admin: player.admin,
                play_time_ticks: player.play_time_ticks,
                mob_kills: player.mob_kills,
                deaths: player.deaths,
                dragon_kills: player.dragon_kills,
            };
            match linked.iter_mut().find(|(did, _)| did == &link.did) {
                Some((_, existing)) => *existing = activity,
                None => linked.push((link.did, activity)),
            }
        }
        if linked.is_empty() {
            return;
        }
        let dids: Vec<String> = linked.iter().map(|(did, _)| did.clone()).collect();
        let Ok(labels) = triggers::fetch_active(&self.http, &base, &dids).await else {
            return;
        };
        let now = triggers::now_unix();
        for (did, activity) in &linked {
            let active =
                triggers::active_labels(labels.iter().filter(|label| label.uri == *did).cloned());
            for action in triggers::online_actions(&active, *activity, now) {
                let _ = triggers::emit(&self.http, &base, &token, did, &action).await;
            }
        }
    }

    /// A player disconnected (M61): negate their active `online` label. The
    /// rolling `player` badge deliberately survives.
    async fn labeler_player_left(&mut self, player_uuid: &str) {
        let Some((base, token)) = self.labeler_triggers() else {
            return;
        };
        let Ok(Some(link)) = identity::fetch_link(&self.http, &base, player_uuid).await else {
            return;
        };
        let Ok(labels) =
            triggers::fetch_active(&self.http, &base, std::slice::from_ref(&link.did)).await
        else {
            return;
        };
        let active = triggers::active_labels(labels);
        for action in triggers::logout_actions(&active) {
            let _ = triggers::emit(&self.http, &base, &token, &link.did, &action).await;
        }
    }

    /// Re-evaluate the online players (M61/M62). The tick hook throttles this
    /// to once a minute and forces one sweep after a join.
    async fn labeler_sweep(&mut self, players: &[LabelerPlayer]) {
        self.labeler_online(players).await;
    }

    /// Negate `online` labels left by an unclean game stop (M61). This runs
    /// once when the worker starts, before any player can join. A no-op when
    /// the triggers are not configured or the labeler is unreachable.
    async fn recover_labeler_online(&mut self) {
        let Some((base, token)) = self.labeler_triggers() else {
            return;
        };
        let patterns = ["*".to_string()];
        let Ok(labels) = triggers::fetch_active(&self.http, &base, &patterns).await else {
            return;
        };
        for did in triggers::online_subjects(&labels) {
            let _ = triggers::emit(
                &self.http,
                &base,
                &token,
                &did,
                &triggers::negate(triggers::ONLINE_LABEL),
            )
            .await;
        }
    }

    /// Read the labeler's public identity from the identity service, merge its
    /// key and endpoint into the server account's current PLC operation, and
    /// submit the signed operation (M60). Every existing rotation key, alias,
    /// verification method and service is preserved; the labeler entries are
    /// overwritten so a rotated key or changed URL refreshes the document.
    async fn submit_labeler_plc_update(&mut self, token: &str) -> crate::error::Result<String> {
        self.ensure_server_oauth_fresh().await;
        let config = self.load_config().unwrap_or_default();
        if config.server_api_url.trim().is_empty() {
            return Err(AtmosphericError::Message(
                "server_api_url is not configured: set the identity service URL in config.json"
                    .into(),
            ));
        }
        let (Some(agent), Some(did)) = (&self.server_agent, &self.server_did) else {
            return Err(AtmosphericError::Message(
                "no server account is logged in — run /atmospheric server-account login <handle>"
                    .into(),
            ));
        };
        plc::ensure_plc_did(did)?;
        let service = plc::fetch_labeler_service(&self.http, &config.server_api_url).await?;
        if service.did != *did {
            return Err(AtmosphericError::Message(format!(
                "the labeler service runs as {}, but the logged-in server account is {did}",
                service.did
            )));
        }
        let endpoint = service.endpoint.clone().ok_or_else(|| {
            AtmosphericError::Message(
                "the labeler service has no public URL: set ATMOSPHERIC_SERVER_PUBLIC_URL".into(),
            )
        })?;
        let data = plc::fetch_plc_data(&self.http, &self.plc_directory, did).await?;
        let mut operation = plc::PlcOperation::from_plc_data(&data)?;
        operation.token = Some(token.trim().to_owned()).filter(|token| !token.is_empty());
        let operation = operation.with_labeler(service.signing_key, endpoint);
        plc::sign_and_submit(agent, &operation).await?;
        Ok(did.clone())
    }

    /// Report whether the server account's DID document publishes the labeler
    /// key and endpoint, and whether they match the labeler service's current
    /// identity (M60). A public read: no token refresh and no write.
    /// Read the labeler's counts from the identity service with its admin
    /// token (`/atpcraft labeler status`). Nothing is written.
    async fn emit_labeler_status(&mut self, player_uuid: &str) {
        let config = self.load_config().unwrap_or_default();
        let base = config.server_api_url.trim().trim_end_matches('/');
        if base.is_empty() {
            self.fail(
                "server_api_url is not configured: set the identity service URL in config.json",
            );
            return;
        }
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            self.fail("server_api_url must start with http:// or https://");
            return;
        }
        if config.server_admin_token.trim().is_empty() {
            self.fail("server_admin_token is not configured: the labeler status needs the identity service's admin token");
            return;
        }
        let response = match self
            .http
            .get(format!("{base}/v1/labeler/status"))
            .bearer_auth(&config.server_admin_token)
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                self.fail(format!("could not reach the identity service: {error}"));
                return;
            }
        };
        if !response.status().is_success() {
            self.fail(format!(
                "the identity service refused the labeler status read ({})",
                response.status()
            ));
            return;
        }
        let body: serde_json::Value = match response.json().await {
            Ok(body) => body,
            Err(error) => {
                self.fail(format!("the labeler status was not JSON: {error}"));
                return;
            }
        };
        let count = |key: &str| {
            body.get(key)
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
        };
        self.emit(Event::LabelerStatus {
            player_uuid: player_uuid.to_string(),
            did: body
                .get("did")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            labels_emitted: count("labels_emitted"),
            active_labels: count("active_labels"),
            subscribers: count("subscribers"),
        });
    }

    async fn emit_labeler_identity_status(&mut self) {
        let config = self.load_config().unwrap_or_default();
        if config.server_api_url.trim().is_empty() {
            self.fail(
                "server_api_url is not configured: set the identity service URL in config.json",
            );
            return;
        }
        let Some(did) = self.server_did.clone() else {
            self.fail(
                "no server account is logged in — run /atmospheric server-account login <handle>",
            );
            return;
        };
        let service = match plc::fetch_labeler_service(&self.http, &config.server_api_url).await {
            Ok(service) => service,
            Err(error) => {
                self.fail(format!("could not read the labeler identity: {error}"));
                return;
            }
        };
        if service.did != did {
            self.fail(format!(
                "the labeler service runs as {}, but the logged-in server account is {did}",
                service.did
            ));
            return;
        }
        let data = match plc::fetch_plc_data(&self.http, &self.plc_directory, &did).await {
            Ok(data) => data,
            Err(error) => {
                self.fail(format!("could not read the PLC document: {error}"));
                return;
            }
        };
        let operation = match plc::PlcOperation::from_plc_data(&data) {
            Ok(operation) => operation,
            Err(error) => {
                self.fail(format!("could not read the PLC document: {error}"));
                return;
            }
        };
        let (has_key, has_service) = operation.has_labeler_entries();
        let (key_matches, endpoint_matches) = operation.matches_labeler(&service);
        let present = |value: bool| if value { "present" } else { "missing" };
        self.emit(Event::Status(format!(
            "atmospheric: labeler identity {did} — #atproto_label {}, #atproto_labeler {}; published values match: key {}, endpoint {}",
            present(has_key),
            present(has_service),
            present(key_matches),
            present(endpoint_matches)
        )));
    }

    /// Ask the PDS to email the one-time token a PLC operation signature needs
    /// (M60). Best-effort: the operator reads the token and runs
    /// `/atmospheric labeler-identity submit <token>`.
    async fn request_labeler_plc_signature(&mut self) {
        self.ensure_server_oauth_fresh().await;
        let Some(agent) = &self.server_agent else {
            self.fail(
                "no server account is logged in — run /atmospheric server-account login <handle>",
            );
            return;
        };
        match plc::request_signature(agent).await {
            Ok(()) => self.emit(Event::Status(
                "atmospheric: PLC signature requested — check the email linked to the server account, then run /atmospheric labeler-identity submit <token>".into(),
            )),
            Err(error) => self.fail(format!("could not request a PLC signature: {error}")),
        }
    }

    /// Refresh the OAuth access token when it is close to expiry. The agent's
    /// own ExpiredToken auto-refresh only knows the app-password
    /// `refreshSession` endpoint, which an OAuth session cannot use, so the
    /// worker refreshes proactively at the authorization server instead.
    async fn ensure_oauth_fresh(&mut self) {
        let needs_refresh = self
            .dpop
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|state| state.expires_within(60));
        if !needs_refresh {
            return;
        }
        let (Some(state), Some(mut stored)) = (
            self.dpop.lock().unwrap().clone(),
            self.stored_session.clone(),
        ) else {
            return;
        };
        let Some(oauth) = stored.oauth.clone() else {
            return;
        };
        match oauth::refresh(
            &self.http,
            &oauth.token_endpoint,
            &oauth.client_id,
            &state.refresh_token,
            &state.key,
        )
        .await
        {
            Ok(tokens) => {
                *self.dpop.lock().unwrap() = Some(DpopState::from_tokens(state.key, &tokens));
                stored.refresh_jwt = tokens.refresh_token.clone().unwrap_or(stored.refresh_jwt);
                self.stored_session = Some(stored.clone());
                if self.persist_session
                    && let Err(error) = self.save_session(&stored)
                {
                    self.fail(format!("could not persist the session file: {error}"));
                }
            }
            Err(error) => self.fail(format!("could not refresh the OAuth session: {error}")),
        }
    }

    /// Refresh the server account's DPoP-bound access token when it is close
    /// to expiry (M25), independently of the player session.
    async fn ensure_server_oauth_fresh(&mut self) {
        let needs_refresh = self
            .server_dpop
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|state| state.expires_within(60));
        if !needs_refresh {
            return;
        }
        let (Some(state), Some(mut stored)) = (
            self.server_dpop.lock().unwrap().clone(),
            self.server_stored_session.clone(),
        ) else {
            return;
        };
        let Some(oauth) = stored.oauth.clone() else {
            return;
        };
        match oauth::refresh(
            &self.http,
            &oauth.token_endpoint,
            &oauth.client_id,
            &state.refresh_token,
            &state.key,
        )
        .await
        {
            Ok(tokens) => {
                *self.server_dpop.lock().unwrap() =
                    Some(DpopState::from_tokens(state.key, &tokens));
                stored.refresh_jwt = tokens.refresh_token.clone().unwrap_or(stored.refresh_jwt);
                self.server_stored_session = Some(stored.clone());
                if let Err(error) = self.save_server_session(&stored) {
                    self.fail(format!(
                        "could not persist the server-account session file: {error}"
                    ));
                }
            }
            Err(error) => self.emit_server_account(SessionState::Failed {
                message: format!("could not refresh the server-account session: {error}"),
            }),
        }
    }

    /// Proactively refresh the server account's OAuth token (M50). The
    /// existing expiry check skips the network while the token is healthy.
    async fn refresh_server_token(&mut self) {
        if self.server_agent.is_none() || self.server_did.is_none() {
            return;
        }
        self.ensure_server_oauth_fresh().await;
    }

    /// Resume a persisted session (refresh token) without the app password.
    /// Runs once at startup; failure just leaves the worker logged out.
    async fn try_resume(&mut self) {
        let Some(stored) = self.stored_session.clone() else {
            return;
        };
        // An OAuth session resumes through the authorization server's token
        // endpoint (DPoP-bound refresh), not the PDS's refreshSession.
        if let Some(oauth) = &stored.oauth {
            match session::resume_oauth(&self.http, &stored, oauth).await {
                Ok((agent, dpop, rotated)) => {
                    let did = rotated.did.clone();
                    self.agent = Some(agent);
                    self.did = Some(did.clone());
                    self.dpop = dpop;
                    self.identifier = rotated.handle.clone();
                    self.stored_session = Some(rotated.clone());
                    if let Err(error) = self.save_session(&rotated) {
                        self.fail(format!("could not persist the session file: {error}"));
                    }
                    if let Ok(config) = self.load_config() {
                        self.poll_interval_secs = config.poll_interval_secs.max(5);
                        self.post_chat_messages = config.post_chat_messages;
                        self.player_data_sync_enabled = config.player_data_sync_enabled;
                        self.post_death_messages = config.post_death_messages;
                        self.post_achievement_messages = config.post_achievement_messages;
                        self.post_screenshots = config.post_screenshots;
                        self.image_post_target = config.image_post_target;
                        self.persist_session = config.persist_session;
                        self.chat_server_id = config.chat_server_id.clone();
                    }
                    self.emit(Event::Session(SessionState::LoggedIn { did }));
                }
                Err(error) => {
                    // Expired/revoked OAuth refresh token (or the
                    // authorization server unreachable): stay logged out,
                    // but say so instead of failing silently (#18).
                    self.stored_session = None;
                    self.emit(Event::Session(SessionState::Failed {
                        message: format!(
                            "could not resume the stored OAuth session ({error}) — log in again with /atmospheric login <handle>"
                        ),
                    }));
                }
            }
            return;
        }
        match session::resume(&stored, self.dpop.clone()).await {
            Ok((agent, stored)) => {
                let did = stored.did.clone();
                self.agent = Some(agent);
                self.did = Some(did.clone());
                self.stored_session = Some(stored.clone());
                if let Err(error) = self.save_session(&stored) {
                    self.fail(format!("could not persist the session file: {error}"));
                }
                // The settings file may carry newer flags/intervals.
                if let Ok(config) = self.load_config() {
                    self.poll_interval_secs = config.poll_interval_secs.max(5);
                    self.post_chat_messages = config.post_chat_messages;
                    self.player_data_sync_enabled = config.player_data_sync_enabled;
                    self.post_death_messages = config.post_death_messages;
                    self.post_achievement_messages = config.post_achievement_messages;
                    self.post_screenshots = config.post_screenshots;
                    self.image_post_target = config.image_post_target;
                    self.persist_session = config.persist_session;
                    self.chat_server_id = config.chat_server_id.clone();
                    self.identifier = config.identifier.clone();
                }
                self.emit(Event::Session(SessionState::LoggedIn { did }));
            }
            Err(error) => {
                // Expired/revoked refresh token (or the PDS unreachable):
                // stay logged out, but say so instead of failing silently
                // (#18). The persisted file stays, so a later restart with
                // network access retries the resume.
                self.stored_session = None;
                self.emit(Event::Session(SessionState::Failed {
                    message: format!(
                        "could not resume the stored session ({error}) — log in again with /atmospheric login"
                    ),
                }));
            }
        }
    }

    /// Resume the persisted server-account session (M25). The server session
    /// is OAuth-only, so it resumes through the authorization server's DPoP
    /// refresh grant, never the player session file.
    async fn try_resume_server(&mut self) {
        let Some(stored) = self.server_stored_session.clone() else {
            return;
        };
        let Some(oauth) = &stored.oauth else {
            return;
        };
        match session::resume_oauth(&self.http, &stored, oauth).await {
            Ok((agent, dpop, rotated)) => {
                let did = rotated.did.clone();
                self.server_agent = Some(agent);
                self.server_did = Some(did.clone());
                self.server_handle = Some(rotated.handle.clone());
                self.server_dpop = dpop;
                self.server_stored_session = Some(rotated.clone());
                if let Ok(config) = self.load_config() {
                    self.server_token_refresh_secs =
                        config.server_account_token_refresh_seconds.max(1);
                }
                if let Err(error) = self.save_server_session(&rotated) {
                    self.fail(format!(
                        "could not persist the server-account session file: {error}"
                    ));
                }
                self.emit_server_account(SessionState::LoggedIn { did });
                self.maybe_start_colibri().await;
                self.auto_publish_server_profile().await;
                self.auto_publish_labeler_declaration().await;
            }
            Err(error) => {
                self.server_stored_session = None;
                self.emit_server_account(SessionState::Failed {
                    message: format!(
                        "could not resume the server-account session ({error}) — log in again with /atmospheric server-account login <handle>"
                    ),
                });
            }
        }
    }

    /// Start the bridge when the settings file asks for it and the server
    /// account is available. Called after a login or a resumed session.
    async fn maybe_start_colibri(&mut self) {
        if self.colibri_channel.is_some() {
            return;
        }
        let Ok(config) = self.load_config() else {
            return;
        };
        if !config.colibri_bridge_enabled || config.colibri_channel_uri.trim().is_empty() {
            return;
        }
        self.start_colibri().await;
    }

    /// Arm the event stream. The server account mints the service-auth token;
    /// player messages are written separately by [`Self::send_colibri`].
    async fn start_colibri(&mut self) {
        let config = match self.load_config() {
            Ok(config) => config,
            Err(error) => {
                self.fail(format!("could not read the settings file: {error}"));
                return;
            }
        };
        let Some(channel) = ChannelRef::parse(&config.colibri_channel_uri) else {
            self.fail(format!(
                "Colibri channel is neither an AT-URI nor a Colibri link: '{}'",
                config.colibri_channel_uri
            ));
            return;
        };
        let Some(server_did) = self.server_did.clone() else {
            self.fail(
                "log in the server account first: /atmospheric server-account login <handle>",
            );
            return;
        };
        self.ensure_server_oauth_fresh().await;
        let Some(agent) = self.server_agent.as_ref() else {
            self.fail("the server account is not logged in");
            return;
        };
        let membership_rkey = self.tid.next_tid();
        let created = match colibri::ensure_membership(
            agent,
            &server_did,
            &channel,
            &membership_rkey,
        )
        .await
        {
            Ok(created) => created,
            Err(error) => {
                self.fail(format!("could not declare Colibri membership: {error}"));
                return;
            }
        };
        if created
            && colibri::requires_approval(&self.http, &self.resolver, &channel.community_did).await
                == Some(true)
        {
            self.emit(Event::Status(
                "Colibri membership is pending; a moderator must approve it before messages appear."
                    .into(),
            ));
        }
        let aud = colibri::appview_service_ref(&config.colibri_appview_did);
        let token = match colibri::service_auth(agent, &aud, colibri::SUBSCRIBE_EVENTS_LXM).await {
            Ok(token) => token,
            Err(error) => {
                self.fail(format!("could not mint the Colibri stream token: {error}"));
                return;
            }
        };
        self.stop_colibri(false);
        self.colibri_channel = Some(channel);
        self.colibri_connected = false;
        self.colibri_sent.clear();
        self.colibri_started_at = Some(Instant::now());
        self.spawn_colibri_stream(config.colibri_appview_url.clone(), token);
        self.emit_colibri(None);
        self.check_colibri_player_membership().await;
        self.check_colibri_profile().await;
    }

    /// Replace the stream task while keeping the bridge state. Used by both
    /// token rotation and the explicit reconnect command.
    fn spawn_colibri_stream(&mut self, appview: String, token: String) {
        if let Some(task) = self.colibri_task.take() {
            task.abort();
        }
        let tx = self.colibri_tx.clone();
        self.colibri_task = Some(tokio::spawn(async move {
            colibri::run_stream(appview, token, tx).await;
        }));
    }

    /// Reconnect only the event stream (M31), mirroring atpcraft's
    /// `/atpcraft colibri reconnect`: keep the channel, echo guard, presence
    /// generation and profile-check state, re-mint the service token as the
    /// server account, and open a new socket. Membership is not repaired and
    /// the profile is not checked again.
    async fn reconnect_colibri(&mut self) {
        if self.colibri_channel.is_none() {
            self.fail("the Colibri bridge is not running");
            return;
        }
        if self.server_agent.is_none() || self.server_did.is_none() {
            self.fail("the server account is not logged in");
            return;
        }
        let config = match self.load_config() {
            Ok(config) => config,
            Err(error) => {
                self.fail(format!("could not read the settings file: {error}"));
                return;
            }
        };
        self.ensure_server_oauth_fresh().await;
        let aud = colibri::appview_service_ref(&config.colibri_appview_did);
        let token = {
            let Some(agent) = self.server_agent.as_ref() else {
                self.fail("the server account is not logged in");
                return;
            };
            colibri::service_auth(agent, &aud, colibri::SUBSCRIBE_EVENTS_LXM).await
        };
        let token = match token {
            Ok(token) => token,
            Err(error) => {
                self.fail(format!("could not mint the Colibri stream token: {error}"));
                return;
            }
        };
        self.colibri_connected = false;
        self.spawn_colibri_stream(config.colibri_appview_url.clone(), token);
        self.emit_colibri(None);
    }

    /// Repair the local player's own Colibri community membership once per
    /// bridge session (M32). atpcraft writes this record when a player
    /// authorizes, so the AppView can index that player's messages. A failure
    /// is logged-only upstream and must never disturb the bridge, so this stays
    /// quiet and leaves the guard unset for a later login or rotation.
    async fn check_colibri_player_membership(&mut self) {
        if self.colibri_player_membership_checked || self.colibri_channel.is_none() {
            return;
        }
        let Some(channel) = self.colibri_channel.clone() else {
            return;
        };
        let Some(did) = self.did.clone() else {
            return;
        };
        self.ensure_oauth_fresh().await;
        let rkey = self.tid.next_tid();
        let result = {
            let Some(agent) = self.agent.as_ref() else {
                return;
            };
            colibri::ensure_membership(agent, &did, &channel, &rkey).await
        };
        if let Ok(created) = result {
            self.colibri_player_membership_checked = true;
            if created
                && colibri::requires_approval(&self.http, &self.resolver, &channel.community_did)
                    .await
                    == Some(true)
            {
                self.emit(Event::ColibriMembershipPending {
                    message: colibri::MEMBERSHIP_PENDING_MESSAGE.into(),
                });
            }
        }
    }

    /// Check the local player's Colibri actor profile once per bridge session
    /// (M30). atpcraft prompts every linked player on join; a client mod only
    /// knows the local player's session, so this checks that account. A
    /// missing record emits the setup prompt; a failed read stays quiet.
    async fn check_colibri_profile(&mut self) {
        if self.colibri_profile_checked || self.colibri_channel.is_none() {
            return;
        }
        let Some(did) = self.did.clone() else {
            return;
        };
        self.ensure_oauth_fresh().await;
        let exists = match self.agent.as_ref() {
            Some(agent) => colibri::profile_exists(agent, &did).await,
            None => return,
        };
        self.colibri_profile_checked = true;
        if matches!(exists, Ok(false)) {
            self.emit(Event::ColibriProfileMissing {
                url: colibri::PROFILE_URL.into(),
            });
        }
    }

    /// Check a linked joining player's Colibri profile (M37). atpcraft checks
    /// every linked player on join; the UUID comes from the server hook and the
    /// DID from the M35 map. Every failure is quiet, matching the M30 rule for
    /// an unavailable profile read.
    async fn check_remote_colibri_profile(&self, player_uuid: &str, player_name: &str) {
        if self.colibri_channel.is_none() {
            return;
        }
        let Ok(config) = self.load_config() else {
            return;
        };
        if config.server_api_url.trim().is_empty() {
            return;
        }
        let Ok(Some(link)) =
            identity::fetch_link(&self.http, &config.server_api_url, player_uuid).await
        else {
            return;
        };
        if self.did.as_deref() == Some(link.did.as_str()) {
            return; // M30 already checks the local player.
        }
        if matches!(
            colibri::remote_profile_exists(&self.http, &self.resolver, &link.did).await,
            Ok(false)
        ) {
            self.emit(Event::ColibriRemoteProfileMissing {
                player_uuid: player_uuid.to_string(),
                player_name: player_name.to_string(),
                url: colibri::PROFILE_URL.into(),
            });
        }
    }

    /// Apply a linked joining player's Bluesky display name and pronouns as
    /// their in-game name (M45). The join path calls this for every player;
    /// see [`Self::emit_player_profile`] for what is emitted.
    async fn check_player_profile(&self, player_uuid: &str, player_name: &str) {
        self.emit_player_profile(player_uuid, player_name, false)
            .await;
    }

    /// The composed Bluesky nickname for a linked player (M45/M47). Every
    /// failure is quiet: an unlinked player, an unreachable service or a
    /// profile with no usable name yields `None`.
    async fn compose_nickname(&self, player_uuid: &str, player_name: &str) -> Option<String> {
        let config = self.load_config().ok()?;
        if config.server_api_url.trim().is_empty() {
            return None;
        }
        let link = identity::fetch_link(&self.http, &config.server_api_url, player_uuid)
            .await
            .ok()??;
        let appview = if config.appview_url.is_empty() {
            crate::lists::DEFAULT_APPVIEW.to_string()
        } else {
            config.appview_url.clone()
        };
        let (_, _, profile) =
            profiles::fetch_profile(&self.http, &self.resolver, &appview, &link.did)
                .await
                .ok()?;
        profiles::nickname_for(player_name, &profile)
    }

    /// Emit the player's name state for the plugin to apply. It is emitted
    /// when the Bluesky nickname composes, when a local override is set, or
    /// when `force` is set (a reset, so the plugin can restore the Minecraft
    /// name). Otherwise nothing is emitted, as before M45-era joins.
    async fn emit_player_profile(&self, player_uuid: &str, player_name: &str, force: bool) {
        let overrides = self
            .load_name_overrides()
            .ok()
            .and_then(|mut map| map.remove(player_uuid))
            .unwrap_or_default();
        let nickname = self.compose_nickname(player_uuid, player_name).await;
        if nickname.is_none() && overrides.is_empty() && !force {
            return;
        }
        self.emit(Event::PlayerProfile {
            player_uuid: player_uuid.to_string(),
            player_name: player_name.to_string(),
            nickname: nickname.unwrap_or_else(|| player_name.to_string()),
            display_name: overrides.display,
            tab_name: overrides.profile,
        });
    }

    /// The player's identity link, when the identity service has one.
    async fn fetch_linked(&self, player_uuid: &str) -> Option<identity::ClaimedLink> {
        let config = self.load_config().ok()?;
        if config.server_api_url.trim().is_empty() {
            return None;
        }
        identity::fetch_link(&self.http, &config.server_api_url, player_uuid)
            .await
            .ok()?
    }

    fn load_name_overrides(&self) -> crate::error::Result<BTreeMap<String, NameOverrides>> {
        match std::fs::read_to_string(self.storage_dir.join(NAME_OVERRIDES_FILE)) {
            Ok(raw) => Ok(serde_json::from_str(&raw)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(error) => Err(error.into()),
        }
    }

    fn save_name_overrides(
        &self,
        overrides: &BTreeMap<String, NameOverrides>,
    ) -> crate::error::Result<()> {
        std::fs::create_dir_all(&self.storage_dir)?;
        write_private(
            &self.storage_dir.join(NAME_OVERRIDES_FILE),
            serde_json::to_string_pretty(overrides)?,
        )
    }

    /// Set or reset one or both name overrides (`/atpcraft name`). Display
    /// changes need a linked Bluesky account, as atpcraft's do.
    async fn name_override(
        &self,
        player_uuid: &str,
        player_name: &str,
        field: &str,
        name: Option<String>,
    ) {
        let refuse = |error: &str| {
            self.emit(Event::NameOverride {
                player_uuid: player_uuid.to_string(),
                player_name: player_name.to_string(),
                field: field.to_string(),
                name: None,
                error: Some(error.to_string()),
            });
        };
        if !matches!(field, "display" | "profile" | "all") {
            return refuse("unknown name field");
        }
        if name
            .as_deref()
            .is_some_and(|value| !valid_minecraft_name(value))
        {
            return refuse(
                "§cInvalid name. Only A-Z, a-z, 0-9, and underscores are allowed, max 16 characters.",
            );
        }
        if matches!(field, "display" | "all") && self.fetch_linked(player_uuid).await.is_none() {
            return refuse("§cPlayer does not have an active Bluesky session");
        }
        let mut overrides = match self.load_name_overrides() {
            Ok(map) => map,
            Err(error) => return self.fail(format!("could not read name overrides: {error}")),
        };
        let entry = overrides.entry(player_uuid.to_string()).or_default();
        if matches!(field, "display" | "all") {
            entry.display = name.clone();
        }
        if matches!(field, "profile" | "all") {
            entry.profile = name.clone();
        }
        if entry.is_empty() {
            overrides.remove(player_uuid);
        }
        if let Err(error) = self.save_name_overrides(&overrides) {
            return self.fail(format!("could not save name overrides: {error}"));
        }
        self.emit(Event::NameOverride {
            player_uuid: player_uuid.to_string(),
            player_name: player_name.to_string(),
            field: field.to_string(),
            name,
            error: None,
        });
        self.emit_player_profile(player_uuid, player_name, true)
            .await;
    }

    /// Read a player's name overrides and Bluesky handle (`/atpcraft name info`).
    async fn name_info(&self, player_uuid: &str, player_name: &str) {
        let overrides = self
            .load_name_overrides()
            .ok()
            .and_then(|mut map| map.remove(player_uuid))
            .unwrap_or_default();
        let handle = self
            .fetch_linked(player_uuid)
            .await
            .and_then(|link| link.handle);
        self.emit(Event::NameInfo {
            player_uuid: player_uuid.to_string(),
            player_name: player_name.to_string(),
            display: overrides.display,
            profile: overrides.profile,
            handle,
        });
    }

    /// Disarm the bridge and, unless called from a replace, report it.
    fn stop_colibri(&mut self, announce: bool) {
        if let Some(task) = self.colibri_task.take() {
            task.abort();
        }
        self.colibri_channel = None;
        self.colibri_connected = false;
        self.colibri_sent.clear();
        self.colibri_last_join = None;
        self.colibri_last_leave = None;
        self.colibri_last_blank = None;
        self.colibri_started_at = None;
        if announce {
            self.colibri_profile_checked = false;
            self.colibri_player_membership_checked = false;
            self.emit_colibri(None);
        }
    }

    fn emit_colibri(&self, error: Option<String>) {
        self.emit(Event::Colibri {
            active: self.colibri_channel.is_some(),
            connected: self.colibri_connected,
            channel: self
                .colibri_channel
                .as_ref()
                .map(|channel| channel.channel_uri.clone())
                .unwrap_or_default(),
            community: self
                .colibri_channel
                .as_ref()
                .map(ChannelRef::community_uri)
                .unwrap_or_default(),
            error,
        });
    }

    /// Handle one update from the socket loop. Only messages in the bridged
    /// channel are surfaced, and the worker's own writes are filtered out.
    async fn handle_colibri_update(&mut self, update: StreamEvent) {
        match update {
            StreamEvent::Connected => {
                self.colibri_connected = true;
                self.emit_colibri(None);
            }
            StreamEvent::Disconnected(error) => {
                self.colibri_connected = false;
                self.emit_colibri(Some(error));
            }
            StreamEvent::Rotate => self.start_colibri().await,
            StreamEvent::FallbackDue { kind, text, at } => {
                if self.colibri_presence_needed(&kind, at) {
                    self.send_colibri_notice(&text).await;
                }
            }
            StreamEvent::Message(message) => {
                let Some(channel) = &self.colibri_channel else {
                    return;
                };
                if message.channel != channel.channel_uri
                    || self.colibri_sent.iter().any(|uri| uri == &message.uri)
                {
                    return;
                }
                self.emit(Event::ColibriMessage {
                    handle: message.author_handle,
                    text: message.text,
                });
            }
        }
    }

    /// Publish one chat line as the player account. The explicit command
    /// reports failures; the chat hook mirror stays quiet when the bridge is
    /// off so ordinary chat never produces an error.
    async fn send_colibri(&mut self, text: &str, automatic: bool) {
        let Some(channel) = self.colibri_channel.clone() else {
            if !automatic {
                self.fail("the Colibri bridge is not running");
            }
            return;
        };
        let text = text.trim();
        if text.is_empty() {
            if !automatic {
                self.fail("the Colibri message is empty");
            }
            return;
        }
        if !self.allow_colibri_send() {
            if !automatic {
                self.fail("Colibri send rate limit reached (20 messages per minute)");
            }
            return;
        }
        self.ensure_oauth_fresh().await;
        let rkey = self.tid.next_tid();
        let record = colibri::message_record(text, &channel.channel_uri, &colibri::now());
        let result = match (&self.agent, &self.did) {
            (Some(agent), Some(did)) => {
                actions::create_record_json(
                    agent,
                    did,
                    colibri::MESSAGE_COLLECTION,
                    Some(&rkey),
                    record,
                )
                .await
            }
            _ => Err(AtmosphericError::NotLoggedIn),
        };
        match result {
            Ok(uri) => {
                self.remember_colibri_uri(uri.clone());
                if !automatic {
                    self.emit(Event::Posted { uri });
                }
            }
            Err(error) if !automatic => self.fail(error.to_string()),
            Err(_) => {}
        }
    }

    /// Count one player-authored send, resetting the window when the account
    /// changes. Server notices and stream messages do not pass through here.
    fn allow_colibri_send(&mut self) -> bool {
        let did = self.did.clone().unwrap_or_default();
        if self.colibri_rate_did.as_deref() != Some(did.as_str()) {
            self.colibri_rate_did = Some(did);
            self.colibri_send_times.clear();
        }
        colibri_send_allowed(&mut self.colibri_send_times, Instant::now())
    }

    /// Record a join/leave (or blank/hidden) line for the M29 fallback. This
    /// mirrors atpcraft's `ColibriPresenceFallback`: only the latest time per
    /// kind matters, and a blank line counts for both join and leave.
    fn mark_colibri_handled(&mut self, kind: Option<&str>) {
        if self.colibri_channel.is_none() {
            return;
        }
        let Ok(config) = self.load_config() else {
            return;
        };
        if !config.colibri_server_events_enabled {
            return;
        }
        let now = Instant::now();
        match kind {
            Some("join") => self.colibri_last_join = Some(now),
            Some("leave") => self.colibri_last_leave = Some(now),
            Some(_) => {}
            None => self.colibri_last_blank = Some(now),
        }
    }

    /// Schedule the presence fallback for a connection event (M29). The timer
    /// runs off-thread and comes back through the Colibri event channel, so the
    /// command loop stays responsive.
    fn schedule_colibri_fallback(&self, kind: &str, text: String) {
        if self.colibri_channel.is_none() || text.trim().is_empty() {
            return;
        }
        let Ok(config) = self.load_config() else {
            return;
        };
        if !config.colibri_server_events_enabled || !config.colibri_server_events_fallback_enabled {
            return;
        }
        let at = Instant::now();
        let tx = self.colibri_tx.clone();
        let kind = kind.to_string();
        tokio::spawn(async move {
            tokio::time::sleep(COLIBRI_PRESENCE_WAIT).await;
            let _ = tx.send(StreamEvent::FallbackDue { kind, text, at });
        });
    }

    /// Whether a due fallback still needs to write. The event must belong to
    /// the current bridge generation, both switches must still be on, and no
    /// join/leave or blank line may have arrived within the window.
    fn colibri_presence_needed(&self, kind: &str, at: Instant) -> bool {
        if self.colibri_channel.is_none() {
            return false;
        }
        if self.colibri_started_at.is_none_or(|started| at < started) {
            return false;
        }
        let Ok(config) = self.load_config() else {
            return false;
        };
        if !config.colibri_server_events_enabled || !config.colibri_server_events_fallback_enabled {
            return false;
        }
        presence_notice_needed(
            self.colibri_last_join,
            self.colibri_last_leave,
            self.colibri_last_blank,
            kind,
            at,
        )
    }

    /// Relay one classified server broadcast as the server account (M28).
    /// This is automatic: a missing bridge, disabled notices or a failed write
    /// stay silent rather than interrupting the game every time someone joins.
    async fn send_colibri_notice(&mut self, text: &str) {
        let Some(channel) = self.colibri_channel.clone() else {
            return;
        };
        let Ok(config) = self.load_config() else {
            return;
        };
        if !config.colibri_server_events_enabled {
            return;
        }
        let text: String = text
            .chars()
            .filter(|c| !c.is_control() && *c != '§')
            .take(colibri::MAX_TEXT_LENGTH)
            .collect();
        if text.trim().is_empty() {
            return;
        }
        self.ensure_server_oauth_fresh().await;
        let rkey = self.tid.next_tid();
        let record = colibri::message_record(&text, &channel.channel_uri, &colibri::now());
        let result = match (&self.server_agent, &self.server_did) {
            (Some(agent), Some(did)) => {
                actions::create_record_json(
                    agent,
                    did,
                    colibri::MESSAGE_COLLECTION,
                    Some(&rkey),
                    record,
                )
                .await
            }
            _ => Err(AtmosphericError::NotLoggedIn),
        };
        if let Ok(uri) = result {
            self.remember_colibri_uri(uri);
        }
    }

    fn remember_colibri_uri(&mut self, uri: String) {
        self.colibri_sent.push_back(uri);
        while self.colibri_sent.len() > 256 {
            self.colibri_sent.pop_front();
        }
    }

    /// Persist a session's refresh token (worker owns disk I/O). For OAuth
    /// sessions the file also holds the DPoP private key, so it is written
    /// owner-only (0600 on unix).
    fn save_session(&self, stored: &StoredSession) -> crate::error::Result<()> {
        std::fs::create_dir_all(&self.storage_dir)?;
        write_private(
            &self.storage_dir.join(SESSION_FILE),
            serde_json::to_string_pretty(stored)?,
        )?;
        Ok(())
    }

    /// Persist the server account's session separately from the player's
    /// (M25). It holds the DPoP private key, so it is owner-only.
    fn save_server_session(&self, stored: &StoredSession) -> crate::error::Result<()> {
        std::fs::create_dir_all(&self.storage_dir)?;
        write_private(
            &self.storage_dir.join(SERVER_SESSION_FILE),
            serde_json::to_string_pretty(stored)?,
        )?;
        Ok(())
    }
}

/// Replace whitespace-delimited http(s) URLs before an error can reach a HUD
/// or an event stream. Capability URLs must only travel in the narrowly
/// scoped `PlayerSessionAuthorize` event.
fn redact_capability_urls(text: &str) -> String {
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
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        time::Duration,
    };

    /// A unique temporary folder, without pulling in a tempdir crate.
    fn temp_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "atmospheric-worker-test-{}-{}-{tag}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_config(pds_url: String) -> Config {
        Config {
            pds_url,
            identifier: "stub.test".into(),
            app_password: "correct-horse".into(),
            poll_interval_secs: 60,
            list_cache_seconds: 300,
            server_account_token_refresh_seconds: 60,
            labeler_enabled: false,
            post_death_messages: false,
            post_achievement_messages: false,
            post_screenshots: false,
            image_post_target: ImagePostTarget::Bluesky,
            post_chat_messages: false,
            player_data_sync_enabled: false,
            chat_server_id: "test-server".into(),
            persist_session: true,
            oauth_client_id: String::new(),
            oauth_scope: String::new(),
            skin_path: String::new(),
            cape_path: String::new(),
            skin_model: "default".into(),
            client_name: "atmospheric-horizon".into(),
            server_name: String::new(),
            server_description: String::new(),
            server_address: String::new(),
            server_website: String::new(),
            server_contact: String::new(),
            server_capabilities: vec!["player-data-sync".into(), "skin-sync".into()],
            game_version: "26.3".into(),
            appview_url: "https://public.api.bsky.app".into(),
            server_api_url: String::new(),
            server_link_token: String::new(),
            server_admin_token: String::new(),
            browser_link_ttl_seconds: 600,
            join_gate_enabled: false,
            join_gate_list: String::new(),
            join_gate_sweep_seconds: 60,
            trusted_server_keys: Vec::new(),
            colibri_bridge_enabled: false,
            rpg_items_enabled: false,
            rpg_items_max_per_scan: 10,
            colibri_channel_uri: String::new(),
            colibri_appview_url: "https://api.colibri.social".into(),
            colibri_appview_did: "did:web:api.colibri.social".into(),
            colibri_server_events_enabled: true,
            colibri_server_events_fallback_enabled: true,
            warrant_issuers: Vec::new(),
            relay_wind_enabled: false,
            relay_wind_url: crate::relay::client::DEFAULT_URL.into(),
        }
    }

    fn write_config(dir: &std::path::Path, config: &Config) {
        std::fs::write(dir.join(CONFIG_FILE), config.to_json().unwrap()).unwrap();
    }

    /// One captured HTTP request: the path and the body (raw and as text).
    #[derive(Debug, Clone)]
    struct Captured {
        path: String,
        body: String,
        body_bytes: Vec<u8>,
        authorized: bool,
        admin_authorized: bool,
    }

    /// A stub PDS on loopback: createSession, getSession, createRecord,
    /// putRecord/getRecord (backed by a small in-memory store) and
    /// uploadBlob, with every request recorded for the assertions.
    struct StubPds {
        url: String,
        requests: Arc<Mutex<Vec<Captured>>>,
        records: Arc<Mutex<std::collections::HashMap<String, String>>>,
        shutdown: Arc<Mutex<bool>>,
    }

    impl StubPds {
        /// `accept_bad_password` makes createSession answer 401, to exercise
        /// the login failure path.
        fn start(accept_bad_password: bool) -> Self {
            Self::start_with(accept_bad_password, false)
        }

        /// `reject_seen_at` makes listNotifications answer 400 when a seenAt
        /// parameter is present, like some third-party PDSs do.
        fn start_with(accept_bad_password: bool, reject_seen_at: bool) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let records = Arc::new(Mutex::new(std::collections::HashMap::new()));
            let uploads = Arc::new(Mutex::new(0usize));
            let shutdown = Arc::new(Mutex::new(false));
            {
                let requests = Arc::clone(&requests);
                let records = Arc::clone(&records);
                let uploads = Arc::clone(&uploads);
                let shutdown = Arc::clone(&shutdown);
                let url = url.clone();
                std::thread::spawn(move || {
                    for stream in listener.incoming() {
                        if *shutdown.lock().unwrap() {
                            break;
                        }
                        let Ok(mut stream) = stream else { break };
                        let requests = Arc::clone(&requests);
                        let records = Arc::clone(&records);
                        let uploads = Arc::clone(&uploads);
                        let url = url.clone();
                        std::thread::spawn(move || {
                            handle_connection(
                                &mut stream,
                                &url,
                                &requests,
                                &records,
                                &uploads,
                                accept_bad_password,
                                reject_seen_at,
                            );
                        });
                    }
                });
            }
            Self {
                url,
                requests,
                records,
                shutdown,
            }
        }

        fn requests(&self) -> Vec<Captured> {
            self.requests.lock().unwrap().clone()
        }

        /// The captured requests minus the worker's own background
        /// notification poll. After a login the poll timer fires immediately
        /// (tokio's first `interval` tick) and then on its configured period,
        /// so a `listNotifications` request can land at any moment; the
        /// "no HTTP call" assertions must not be raced by it.
        fn non_poll_requests(&self) -> Vec<Captured> {
            self.requests()
                .into_iter()
                .filter(|r| {
                    !r.path
                        .starts_with("/xrpc/app.bsky.notification.listNotifications")
                })
                .collect()
        }

        /// Insert a record directly, as if a createRecord/putRecord had
        /// stored it (M13 presence-read tests seed foreign-endorsed records).
        fn seed_record(&self, collection: &str, rkey: &str, value: serde_json::Value) {
            self.records
                .lock()
                .unwrap()
                .insert(format!("{collection}/{rkey}"), value.to_string());
        }

        /// The stored putRecord bodies, keyed by `<collection>/<rkey>`.
        fn stored_records(&self) -> Vec<(String, String)> {
            let mut entries: Vec<_> = self
                .records
                .lock()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            entries.sort();
            entries
        }
    }

    impl Drop for StubPds {
        fn drop(&mut self) {
            *self.shutdown.lock().unwrap() = true;
        }
    }

    /// Read one HTTP request and answer it like a PDS would. The stub also
    /// doubles as the handle service, PLC directory, AppView and labeler for
    /// the M11/M12 read-side tests (`server_url` goes into the DID docs).
    fn handle_connection(
        stream: &mut std::net::TcpStream,
        server_url: &str,
        requests: &Arc<Mutex<Vec<Captured>>>,
        records: &Arc<Mutex<std::collections::HashMap<String, String>>>,
        uploads: &Arc<Mutex<usize>>,
        accept_bad_password: bool,
        reject_seen_at: bool,
    ) {
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                break pos;
            }
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
            if buf.len() > 1 << 20 {
                return;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut lines = headers.lines();
        let request_line = lines.next().unwrap_or_default().to_string();
        let mut content_length = 0usize;
        let mut authorized = false;
        let mut refresh_authorized = false;
        let mut admin_authorized = false;
        for line in lines {
            let lower = line.to_ascii_lowercase();
            if let Some(value) = lower.strip_prefix("content-length:") {
                content_length = value.trim().parse().unwrap_or(0);
            }
            if lower.starts_with("authorization:") {
                if lower.contains("bearer stub-access") {
                    authorized = true;
                }
                if lower.contains("bearer stub-refresh") {
                    refresh_authorized = true;
                }
                if lower.contains("bearer stub-admin") {
                    admin_authorized = true;
                }
            }
        }
        let mut body = buf[header_end + 4..].to_vec();
        while body.len() < content_length {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => body.extend_from_slice(&chunk[..n]),
            }
        }
        let path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string();
        let body_string = String::from_utf8_lossy(&body).to_string();
        requests.lock().unwrap().push(Captured {
            path: path.clone(),
            body: body_string.clone(),
            body_bytes: body.clone(),
            authorized,
            admin_authorized,
        });

        let (status, payload): (&str, String) = if path
            .starts_with("/xrpc/app.bsky.notification.listNotifications")
        {
            // First poll (no seenAt) returns two notifications; once the
            // client sends seenAt, the list is empty.
            if !authorized {
                (
                    "401 Unauthorized",
                    r#"{"error":"ExpiredToken","message":"no"}"#.to_string(),
                )
            } else if path.contains("seenAt=") && reject_seen_at {
                (
                    "400 Bad Request",
                    r#"{"error":"InvalidRequest","message":"The seenAt parameter is unsupported"}"#
                        .to_string(),
                )
            } else if path.contains("seenAt=") {
                (
                    "200 OK",
                    r#"{"seenAt":"2026-11-12T12:00:00.000Z","notifications":[]}"#.to_string(),
                )
            } else {
                (
                    "200 OK",
                    r#"{"cursor":"c2","seenAt":"2026-11-12T12:00:00.000Z","notifications":[{"uri":"at://did:plc:alice/app.bsky.feed.like/1","cid":"bafkreigh2akiscaildcqabsyg3dfr6chu3fgpregiymsck7e7aqa4s52zy","indexedAt":"2026-11-12T10:00:00.000Z","isRead":false,"reason":"like","record":{"$type":"app.bsky.feed.like"},"author":{"did":"did:plc:alice","handle":"alice.test"}},{"uri":"at://did:plc:bob/app.bsky.feed.post/2","cid":"bafkreigh2akiscaildcqabsyg3dfr6chu3fgpregiymsck7e7aqa4s52zy","indexedAt":"2026-11-12T11:00:00.000Z","isRead":false,"reason":"reply","record":{"$type":"app.bsky.feed.post","text":"nice post!"},"author":{"did":"did:plc:bob","handle":"bob.test"}}]}"#.to_string(),
                )
            }
        } else if path == "/v1/labeler/labels" {
            if admin_authorized {
                ("201 Created", r#"{"seq":1}"#.to_string())
            } else {
                (
                    "401 Unauthorized",
                    r#"{"error":"Unauthorized"}"#.to_string(),
                )
            }
        } else if path == "/v1/pairings/claim" {
            (
                "200 OK",
                r#"{"player_uuid":"00000000-0000-4000-8000-000000000001","player_name":"Alex","did":"did:plc:stubuser","handle":"stub.test","linked_at":1760000000}"#.to_string(),
            )
        } else if path == "/v1/browser/pairings" {
            (
                "201 Created",
                r#"{"url":"https://links.test/link/browser-token","expires_at":1760000600}"#
                    .to_string(),
            )
        } else if path == "/v1/links/00000000-0000-4000-8000-0000000000a1" {
            (
                "200 OK",
                r#"{"player_uuid":"00000000-0000-4000-8000-0000000000a1","player_name":"Remote","did":"did:plc:remote","handle":null,"linked_at":1760000000}"#.to_string(),
            )
        } else if path == "/v1/links/00000000-0000-4000-8000-0000000000a2" {
            (
                "404 Not Found",
                r#"{"error":"no link for player"}"#.to_string(),
            )
        } else if path == "/v1/links/00000000-0000-4000-8000-0000000000a3" {
            (
                "200 OK",
                r#"{"player_uuid":"00000000-0000-4000-8000-0000000000a3","player_name":"Alice","did":"did:plc:alice","handle":"alice.test","linked_at":1760000000}"#.to_string(),
            )
        } else if path == "/v1/links/00000000-0000-4000-8000-0000000000a4" {
            (
                "200 OK",
                r#"{"player_uuid":"00000000-0000-4000-8000-0000000000a4","player_name":"Carol","did":"did:plc:carol","handle":"carol.test","linked_at":1760000000}"#.to_string(),
            )
        } else {
            match path.split('?').next().unwrap_or(&path) {
                "/xrpc/com.atproto.server.createSession" => {
                    if accept_bad_password || !body_string.contains("correct-horse") {
                        (
                        "401 Unauthorized",
                        r#"{"error":"AuthenticationRequired","message":"Invalid identifier or password"}"#.to_string(),
                    )
                    } else {
                        (
                        "200 OK",
                        r#"{"did":"did:plc:stubuser","handle":"stub.test","accessJwt":"stub-access","refreshJwt":"stub-refresh","active":true}"#.to_string(),
                    )
                    }
                }
                "/xrpc/com.atproto.server.refreshSession" => {
                    if refresh_authorized {
                        (
                            "200 OK",
                            r#"{"did":"did:plc:stubuser","handle":"stub.test","accessJwt":"stub-access","refreshJwt":"stub-refresh-2","active":true}"#.to_string(),
                        )
                    } else {
                        (
                            "400 Bad Request",
                            r#"{"error":"ExpiredToken","message":"refresh token expired"}"#
                                .to_string(),
                        )
                    }
                }
                "/xrpc/com.atproto.server.getServiceAuth" => {
                    if authorized {
                        (
                            "200 OK",
                            r#"{"token":"stub-service-token"}"#.to_string(),
                        )
                    } else {
                        (
                            "401 Unauthorized",
                            r#"{"error":"ExpiredToken","message":"no"}"#.to_string(),
                        )
                    }
                }
                "/xrpc/com.atproto.server.getSession" => {
                    if authorized {
                        (
                            "200 OK",
                            r#"{"did":"did:plc:stubuser","handle":"stub.test","active":true}"#
                                .to_string(),
                        )
                    } else {
                        (
                            "401 Unauthorized",
                            r#"{"error":"ExpiredToken","message":"no"}"#.to_string(),
                        )
                    }
                }
                "/xrpc/com.atproto.repo.uploadBlob" => {
                    if authorized {
                        let size = body.len();
                        // A real CID per upload (alternating), so two uploads
                        // (skin + cape) get distinct, parseable $links.
                        let mut count = uploads.lock().unwrap();
                        let cid = STUB_CIDS[*count % STUB_CIDS.len()];
                        *count += 1;
                        drop(count);
                        let payload = serde_json::json!({
                            "blob": {
                                "$type": "blob",
                                "ref": {"$link": cid},
                                "mimeType": "image/png",
                                "size": size,
                            }
                        });
                        ("200 OK", payload.to_string())
                    } else {
                        (
                            "401 Unauthorized",
                            r#"{"error":"ExpiredToken","message":"no"}"#.to_string(),
                        )
                    }
                }
                "/xrpc/com.atproto.repo.putRecord" => {
                    if authorized {
                        let body_json: serde_json::Value =
                            serde_json::from_str(&body_string).unwrap_or_default();
                        let collection = body_json["collection"].as_str().unwrap_or("");
                        let rkey = body_json["rkey"].as_str().unwrap_or("");
                        records.lock().unwrap().insert(
                            format!("{collection}/{rkey}"),
                            body_json["record"].to_string(),
                        );
                        let payload = serde_json::json!({
                            "uri": format!("at://did:plc:stubuser/{collection}/{rkey}"),
                            "cid": STUB_CIDS[0],
                        });
                        ("200 OK", payload.to_string())
                    } else {
                        (
                            "401 Unauthorized",
                            r#"{"error":"ExpiredToken","message":"no"}"#.to_string(),
                        )
                    }
                }
                "/xrpc/com.atproto.repo.getRecord" => {
                    // getRecord passes repo/collection/rkey as query params.
                    let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
                    let param = |name: &str| {
                        query.split('&').find_map(|pair| {
                            let (k, v) = pair.split_once('=')?;
                            (k == name).then(|| v.to_string())
                        })
                    };
                    let key = format!(
                        "{}/{}",
                        param("collection").unwrap_or_default(),
                        param("rkey").unwrap_or_default()
                    );
                    // Public repos serve getRecord unauthenticated, which the
                    // M21 interaction reads rely on.
                    let repo = param("repo").unwrap_or_default().replace("%3A", ":");
                    if let Some(record) = records.lock().unwrap().get(&key).cloned() {
                        (
                            "200 OK",
                            format!(
                                r#"{{"uri":"at://{repo}/{key}","cid":"bafkreigh2akiscaildcqabsyg3dfr6chu3fgpregiymsck7e7aqa4s52zy","value":{record}}}"#
                            ),
                        )
                    } else {
                        (
                            "400 Bad Request",
                            r#"{"error":"RecordNotFound","message":"record not found"}"#
                                .to_string(),
                        )
                    }
                }
                "/v1/labeler/identity" => (
                    "200 OK",
                    r#"{"did":"did:plc:stubuser","signingKey":"did:key:zQ3shlabel","endpoint":"https://labels.example"}"#
                        .to_string(),
                ),
                "/did:plc:stubuser/data" => (
                    "200 OK",
                    r#"{"did":"did:plc:stubuser","rotationKeys":["did:key:zQ3shrotation"],"alsoKnownAs":["at://stub.test"],"verificationMethods":{"atproto_pds":"did:key:zQ3shpds"},"services":{"atproto_pds":{"type":"AtprotoPersonalDataServer","endpoint":"https://pds.example"}}}"#
                        .to_string(),
                ),
                "/xrpc/com.atproto.identity.signPlcOperation" => (
                    "200 OK",
                    r#"{"operation":{"type":"plc_operation","verificationMethods":{"atproto_label":"did:key:zQ3shlabel"},"services":{"atproto_labeler":{"type":"AtprotoLabeler","endpoint":"https://labels.example"}}}}"#
                        .to_string(),
                ),
                "/xrpc/app.bsky.graph.getFollows" => {
                    // Two pages: cursor "c2" on the first, none on the second.
                    if path.contains("cursor=c2") {
                        (
                            "200 OK",
                            r#"{"follows":[{"did":"did:plc:carol","handle":"carol.test","displayName":"Carol"}]}"#
                                .to_string(),
                        )
                    } else {
                        (
                            "200 OK",
                            r#"{"follows":[{"did":"did:plc:alice","handle":"alice.test","displayName":"Alice"},{"did":"did:plc:bob","handle":"bob.test"}],"cursor":"c2"}"#
                                .to_string(),
                        )
                    }
                }
                "/xrpc/app.bsky.graph.getFollowers" => (
                    "200 OK",
                    r#"{"followers":[{"did":"did:plc:dave","handle":"dave.test"}]}"#
                        .to_string(),
                ),
                "/xrpc/app.bsky.graph.getBlocks" => (
                    "200 OK",
                    r#"{"blocks":[{"did":"did:plc:mallory","handle":"mallory.test"}]}"#
                        .to_string(),
                ),
                "/xrpc/app.bsky.graph.getMutes" => (
                    "200 OK",
                    r#"{"mutes":[]}"#.to_string(),
                ),
                "/xrpc/app.bsky.graph.getList" => {
                    // Two pages: cursor "c2" on the first, none on the second.
                    // The first page's list view carries labels (M12).
                    if path.contains("cursor=c2") {
                        (
                            "200 OK",
                            r#"{"items":[{"subject":{"did":"did:plc:carol","handle":"carol.test"}}]}"#
                                .to_string(),
                        )
                    } else if path.contains("list=") {
                        (
                            "200 OK",
                            r#"{"list":{"uri":"at://did:plc:owner/app.bsky.graph.list/3abc","labels":[{"ver":1,"src":"did:plc:labeler","uri":"at://did:plc:owner/app.bsky.graph.list/3abc","val":"curated","cts":"2026-11-12T09:00:00.000Z"}]},"items":[{"subject":{"did":"did:plc:alice","handle":"alice.test"}},{"subject":{"did":"did:plc:bob","handle":"bob.test"}}],"cursor":"c2"}"#.to_string(),
                        )
                    } else {
                        (
                            "400 Bad Request",
                            r#"{"error":"InvalidRequest","message":"missing list"}"#.to_string(),
                        )
                    }
                }
                // The stub doubles as the handle service for M11/M12 reads.
                "/xrpc/com.atproto.identity.resolveHandle" => (
                    "200 OK",
                    r#"{"did":"did:plc:stubuser"}"#.to_string(),
                ),
                // The stub doubles as the PLC directory; the DID documents
                // advertise the stub itself as PDS and (for the labeler DIDs)
                // labeler service endpoint.
                "/did:plc:stubuser"
                | "/did:plc:labeler"
                | "/did:plc:community"
                | "/did:plc:remote" => {
                    let doc = serde_json::json!({
                        "@context": ["https://www.w3.org/ns/did/v1"],
                        "id": "did:plc:stubuser",
                        "service": [
                            {"id": "#atproto_pds", "type": "AtprotoPersonalDataServer", "serviceEndpoint": server_url},
                            {"id": "#atproto_labeler", "type": "AtprotoLabeler", "serviceEndpoint": server_url}
                        ],
                    });
                    ("200 OK", doc.to_string())
                }
                "/did:plc:nolabeler" => {
                    let doc = serde_json::json!({
                        "id": "did:plc:nolabeler",
                        "service": [
                            {"id": "#atproto_pds", "type": "AtprotoPersonalDataServer", "serviceEndpoint": server_url}
                        ],
                    });
                    ("200 OK", doc.to_string())
                }
                // The author of the M21 interaction targets.
                "/did:plc:target" => {
                    let doc = serde_json::json!({
                        "id": "did:plc:target",
                        "service": [
                            {"id": "#atproto_pds", "type": "AtprotoPersonalDataServer", "serviceEndpoint": server_url}
                        ],
                    });
                    ("200 OK", doc.to_string())
                }
                // A DID whose repo the M13 test leaves empty (no records).
                "/did:plc:empty" => {
                    let doc = serde_json::json!({
                        "id": "did:plc:empty",
                        "service": [
                            {"id": "#atproto_pds", "type": "AtprotoPersonalDataServer", "serviceEndpoint": server_url}
                        ],
                    });
                    ("200 OK", doc.to_string())
                }
                // The stub doubles as the AppView for the M12 view-label reads.
                "/xrpc/app.bsky.actor.getProfile" => (
                    "200 OK",
                    r#"{"did":"did:plc:stubuser","handle":"stub.test","displayName":"AppView Name","description":"AppView bio","pronouns":"she/her","labels":[{"ver":1,"src":"did:plc:labeler","uri":"did:plc:stubuser","val":"player","cts":"2026-11-12T10:00:00.000Z"}]}"#.to_string(),
                ),
                "/xrpc/app.bsky.feed.getPosts" => (
                    "200 OK",
                    r#"{"posts":[{"uri":"at://did:plc:stubuser/app.bsky.feed.post/3abc","labels":[{"ver":1,"src":"did:plc:labeler","uri":"at://did:plc:stubuser/app.bsky.feed.post/3abc","val":"spam","neg":true,"cts":"2026-11-12T11:00:00.000Z","exp":"2026-12-12T11:00:00.000Z"}]}]}"#.to_string(),
                ),
                // The stub doubles as a labeler for the M12 queryLabels read:
                // two pages, cursor "2" on the first.
                "/xrpc/com.atproto.label.queryLabels" => {
                    if path.contains("uriPatterns=*") || path.contains("uriPatterns=%2A") {
                        (
                            "200 OK",
                            r#"{"labels":[{"ver":1,"src":"did:plc:labeler","uri":"did:plc:alice","val":"online","cts":"2026-11-15T10:00:00.000Z"}]}"#.to_string(),
                        )
                    } else if path.contains("did%3Aplc%3Aremote") || path.contains("did:plc:remote") {
                        (
                            "200 OK",
                            r#"{"labels":[{"ver":1,"src":"did:plc:labeler","uri":"did:plc:remote","val":"player","cts":"2026-11-15T10:00:00.000Z","exp":"2999-01-01T00:00:00.000Z"}]}"#.to_string(),
                        )
                    } else if path.contains("did%3Aplc%3Aalice") || path.contains("did:plc:alice") {
                        (
                            "200 OK",
                            r#"{"labels":[{"ver":1,"src":"did:plc:labeler","uri":"did:plc:alice","val":"player","cts":"2026-11-15T10:00:00.000Z","exp":"2999-01-01T00:00:00.000Z"},{"ver":1,"src":"did:plc:labeler","uri":"did:plc:alice","val":"online","cts":"2026-11-15T10:00:00.000Z"}]}"#.to_string(),
                        )
                    } else if path.contains("did%3Aplc%3Acarol") || path.contains("did:plc:carol") {
                        (
                            "200 OK",
                            r#"{"labels":[{"ver":1,"src":"did:plc:labeler","uri":"did:plc:carol","val":"player","cts":"2026-11-15T10:00:00.000Z","exp":"2000-01-01T00:00:00.000Z"}]}"#.to_string(),
                        )
                    } else if !path.contains("uriPatterns=") {
                        (
                            "400 Bad Request",
                            r#"{"error":"InvalidRequest","message":"Parameter 'uriPatterns' is required"}"#.to_string(),
                        )
                    } else if path.contains("cursor=2") {
                        (
                            "200 OK",
                            r#"{"labels":[{"ver":1,"src":"did:plc:labeler","uri":"did:plc:stubuser","val":"online","cts":"2026-11-12T12:00:00.000Z"}]}"#.to_string(),
                        )
                    } else {
                        (
                            "200 OK",
                            r#"{"labels":[{"ver":1,"src":"did:plc:labeler","uri":"did:plc:stubuser","val":"player","cts":"2026-11-12T10:00:00.000Z"}],"cursor":"2"}"#.to_string(),
                        )
                    }
                }
                "/xrpc/com.atproto.repo.createRecord" => {
                    if authorized {
                        // Store the record like a real PDS, so listRecords
                        // (M13) can serve it back; posts get no rkey, so the
                        // stub picks the fixed one the older tests assert on.
                        let body_json: serde_json::Value =
                            serde_json::from_str(&body_string).unwrap_or_default();
                        let collection = body_json["collection"].as_str().unwrap_or("");
                        let rkey = body_json["rkey"].as_str().unwrap_or("3jub4stub").to_string();
                        records.lock().unwrap().insert(
                            format!("{collection}/{rkey}"),
                            body_json["record"].to_string(),
                        );
                        let payload = serde_json::json!({
                            "uri": format!("at://did:plc:stubuser/{collection}/{rkey}"),
                            "cid": STUB_CIDS[0],
                        });
                        ("200 OK", payload.to_string())
                    } else {
                        (
                            "401 Unauthorized",
                            r#"{"error":"ExpiredToken","message":"no"}"#.to_string(),
                        )
                    }
                }
                "/xrpc/com.atproto.repo.deleteRecord" => {
                    if authorized {
                        let body_json: serde_json::Value =
                            serde_json::from_str(&body_string).unwrap_or_default();
                        let collection = body_json["collection"].as_str().unwrap_or("");
                        let rkey = body_json["rkey"].as_str().unwrap_or("");
                        records
                            .lock()
                            .unwrap()
                            .remove(&format!("{collection}/{rkey}"));
                        ("200 OK", r#"{}"#.to_string())
                    } else {
                        (
                            "401 Unauthorized",
                            r#"{"error":"ExpiredToken","message":"no"}"#.to_string(),
                        )
                    }
                }
                "/xrpc/app.bsky.graph.muteActor" | "/xrpc/app.bsky.graph.unmuteActor" => {
                    if authorized {
                        // These procedures have no output schema; the real
                        // service answers with an empty body and no JSON
                        // content type, which the client maps to `()`.
                        ("200 OK", String::new())
                    } else {
                        (
                            "401 Unauthorized",
                            r#"{"error":"ExpiredToken","message":"no"}"#.to_string(),
                        )
                    }
                }
                // The stub serves listRecords unauthenticated (public repos
                // do), filtering the stored records by collection (M13).
                "/xrpc/com.atproto.repo.listRecords" => {
                    let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
                    let param = |name: &str| {
                        query.split('&').find_map(|pair| {
                            let (k, v) = pair.split_once('=')?;
                            (k == name).then(|| v.to_string())
                        })
                    };
                    let collection = param("collection").unwrap_or_default();
                    // Query values arrive percent-encoded; the repo DID's ':'
                    // comes as %3A.
                    let repo = param("repo").unwrap_or_default().replace("%3A", ":");
                    let prefix = format!("{collection}/");
                    // The stub hosts one real repo (did:plc:stubuser); other
                    // repos (e.g. did:plc:empty) have no stored records.
                    let mut items: Vec<serde_json::Value> = if repo == "did:plc:stubuser" {
                        records
                            .lock()
                            .unwrap()
                            .iter()
                            .filter_map(|(key, value)| {
                                key.strip_prefix(&prefix).map(|rkey| {
                                    serde_json::json!({
                                        "uri": format!("at://{repo}/{collection}/{rkey}"),
                                        "cid": STUB_CIDS[0],
                                        "value": serde_json::from_str::<serde_json::Value>(value)
                                            .unwrap_or_default(),
                                    })
                                })
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                    items.sort_by(|a, b| a["uri"].as_str().cmp(&b["uri"].as_str()));
                    (
                        "200 OK",
                        serde_json::json!({ "records": items }).to_string(),
                    )
                }
                _ => (
                    "404 Not Found",
                    r#"{"error":"UnknownEndpoint"}"#.to_string(),
                ),
            }
        };
        if path.starts_with("/xrpc/com.atproto.identity.submitPlcOperation")
            || path.starts_with("/xrpc/com.atproto.identity.requestPlcOperationSignature")
        {
            // No output schema and no JSON content type: atrium maps the
            // response to `()` but still parses its body, so send `null`.
            let response = "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnull";
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
            return;
        }
        // The mute procedures have no output schema: answer with an empty
        // body and no content type so the generated client sees a raw
        // response and maps it to `()`.
        if path.starts_with("/xrpc/app.bsky.graph.muteActor")
            || path.starts_with("/xrpc/app.bsky.graph.unmuteActor")
        {
            let response =
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
            return;
        }
        // getBlob answers with raw bytes and the blob's content type, not
        // JSON — the M14 read side downloads blobs through it.
        if path.starts_with("/xrpc/com.atproto.sync.getBlob") {
            let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
            let cid = query
                .split('&')
                .find_map(|pair| {
                    pair.split_once('=')
                        .filter(|(k, _)| *k == "cid")
                        .map(|(_, v)| v.to_string())
                })
                .unwrap_or_default();
            if STUB_CIDS.contains(&cid.as_str()) {
                let png = tiny_png();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    png.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&png);
            } else {
                let body = r#"{"error":"BlobNotFound","message":"no such blob"}"#;
                let response = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
            let _ = stream.flush();
            return;
        }
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    /// Real CIDs the stub hands out for uploads (a fake one would fail to
    /// parse as a CidLink on the client). Alternated so skin + cape differ.
    const STUB_CIDS: [&str; 2] = [
        "bafkreigh2akiscaildcqabsyg3dfr6chu3fgpregiymsck7e7aqa4s52zy",
        "bafkreibme22gw2h7y2h7tg2fhqotaqjucnbc24deqo72b6mkl2egezxhvy",
    ];

    fn spawn_worker(
        storage_dir: PathBuf,
    ) -> (
        mpsc::Sender<Command>,
        mpsc::Receiver<Event>,
        std::thread::JoinHandle<()>,
    ) {
        let (command_tx, command_rx) = mpsc::channel::<Command>();
        let (event_tx, event_rx) = mpsc::channel::<Event>();
        let handle = spawn(
            command_rx,
            event_tx,
            WorkerOptions::new(storage_dir).no_browser(),
        );
        (command_tx, event_rx, handle)
    }

    /// Spawn a worker whose handle/DID resolution points at a stub (M11/M12
    /// read-side tests).
    fn spawn_worker_with_resolver(
        storage_dir: PathBuf,
        resolver: crate::oauth::Resolver,
    ) -> (
        mpsc::Sender<Command>,
        mpsc::Receiver<Event>,
        std::thread::JoinHandle<()>,
    ) {
        let (command_tx, command_rx) = mpsc::channel::<Command>();
        let (event_tx, event_rx) = mpsc::channel::<Event>();
        let options = WorkerOptions {
            storage_dir,
            resolver,
            launch_browser: false,
            plc_directory: plc::PLC_DIRECTORY.into(),
        };
        let handle = spawn(command_rx, event_tx, options);
        (command_tx, event_rx, handle)
    }

    /// Wait for an event matching `pred`, collecting the rest.
    fn wait_for(event_rx: &mpsc::Receiver<Event>, pred: impl Fn(&Event) -> bool) -> Event {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for a worker event");
            match event_rx.recv_timeout(remaining) {
                Ok(event) if pred(&event) => return event,
                Ok(_) => continue,
                Err(error) => panic!("worker event channel failed: {error}"),
            }
        }
    }

    #[test]
    fn worker_shuts_down_on_command_and_on_channel_drop() {
        // Command::Shutdown stops the thread.
        let dir = temp_dir("shutdown");
        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        // Drain the startup events, then shut down.
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedOut))
        });
        let _ = wait_for(&event_rx, |e| matches!(e, Event::JoinGateState { .. }));
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
        // The thread is gone: no more events arrive.
        assert!(event_rx.recv_timeout(Duration::from_millis(200)).is_err());

        // Dropping the command channel stops the thread too.
        let dir = temp_dir("drop");
        let (command_tx, _event_rx, handle) = spawn_worker(dir);
        drop(command_tx);
        handle.join().unwrap();
    }

    #[test]
    fn login_fails_against_a_rejecting_pds() {
        let pds = StubPds::start(true);
        let dir = temp_dir("login-failure");
        write_config(&dir, &test_config(pds.url.clone()));

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();

        // The worker reports the attempt, then the failure.
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggingIn))
        });
        match wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::Failed { .. }))
        }) {
            Event::Session(SessionState::Failed { message }) => {
                assert!(!message.is_empty());
            }
            other => panic!("expected Session(Failed), got {other:?}"),
        }

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        // The PDS saw the login attempt.
        let requests = pds.requests();
        let paths: Vec<_> = requests.iter().map(|r| r.path.as_str()).collect();
        assert!(paths.contains(&"/xrpc/com.atproto.server.createSession"));
    }

    #[test]
    fn login_and_post_text_against_a_stub_pds() {
        let pds = StubPds::start(false);
        let dir = temp_dir("login-post");
        write_config(&dir, &test_config(pds.url.clone()));

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        match wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        }) {
            Event::Session(SessionState::LoggedIn { did }) => {
                assert_eq!(did, "did:plc:stubuser");
            }
            other => panic!("expected Session(LoggedIn), got {other:?}"),
        }

        command_tx
            .send(Command::PostText {
                text: "hello from the worker test".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Posted { .. })) {
            Event::Posted { uri } => {
                assert_eq!(uri, "at://did:plc:stubuser/app.bsky.feed.post/3jub4stub");
            }
            other => panic!("expected Posted, got {other:?}"),
        }

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        // The PDS saw an authorised session check and a well-formed record.
        let requests = pds.requests();
        let get_session = requests
            .iter()
            .find(|r| r.path == "/xrpc/com.atproto.server.getSession")
            .expect("getSession was called");
        assert!(
            get_session.authorized,
            "getSession carried the access token"
        );
        let create_record = requests
            .iter()
            .find(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .expect("createRecord was called");
        assert!(create_record.authorized);
        let body: serde_json::Value = serde_json::from_str(&create_record.body).unwrap();
        assert_eq!(body["collection"], "app.bsky.feed.post");
        assert_eq!(body["repo"], "did:plc:stubuser");
        assert_eq!(body["record"]["$type"], "app.bsky.feed.post");
        assert_eq!(body["record"]["text"], "hello from the worker test");
    }

    #[test]
    fn counting_stones_poll_publishes_a_signed_tally_and_private_receipts() {
        let pds = StubPds::start(false);
        let dir = temp_dir("counting-stones");
        let mut config = test_config(pds.url.clone());
        config.server_api_url = pds.url.clone();
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });

        command_tx
            .send(Command::OpenPoll {
                poll_id: "weekly".into(),
                question: "Where to next?".into(),
                options: vec!["Nether".into(), "End".into()],
                closes_at: "2099-01-01T00:00:00Z".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::PollOpened { .. })) {
            Event::PollOpened { poll_id, .. } => assert_eq!(poll_id, "weekly"),
            other => panic!("expected PollOpened, got {other:?}"),
        }

        // Two distinct linked DIDs vote; the third command is a duplicate.
        for (uuid, name, choice) in [
            ("00000000-0000-4000-8000-0000000000a1", "Remote", 0),
            ("00000000-0000-4000-8000-0000000000a3", "Alice", 1),
        ] {
            command_tx
                .send(Command::VotePoll {
                    poll_id: "weekly".into(),
                    player_uuid: uuid.into(),
                    player_name: name.into(),
                    choice,
                })
                .unwrap();
            match wait_for(&event_rx, |e| matches!(e, Event::PollVote { .. })) {
                Event::PollVote { poll_id, did } => {
                    assert_eq!(poll_id, "weekly");
                    assert!(did.starts_with("did:plc:"));
                }
                other => panic!("expected PollVote, got {other:?}"),
            }
        }
        command_tx
            .send(Command::VotePoll {
                poll_id: "weekly".into(),
                player_uuid: "00000000-0000-4000-8000-0000000000a1".into(),
                player_name: "Remote".into(),
                choice: 1,
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("already voted"), "{message}")
            }
            other => panic!("expected Failed on a duplicate vote, got {other:?}"),
        }

        command_tx
            .send(Command::ClosePoll {
                poll_id: "weekly".into(),
            })
            .unwrap();
        let record = match wait_for(&event_rx, |e| matches!(e, Event::PollPublished { .. })) {
            Event::PollPublished { uri, record, .. } => {
                assert!(uri.contains("click.croft.atmospheric.poll.result"), "{uri}");
                record.verify().unwrap();
                assert_eq!(record.tally, vec![1, 1]);
                assert_eq!(record.participants.len(), 2);
                *record
            }
            other => panic!("expected PollPublished, got {other:?}"),
        };

        // Receipts go only to the requesting voter; the published record has
        // no salt, choice index or nullifier that could pair a DID to a vote.
        command_tx
            .send(Command::PollReceipt {
                poll_id: "weekly".into(),
                player_uuid: "00000000-0000-4000-8000-0000000000a1".into(),
                player_name: "Remote".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::PollReceipt { .. })) {
            Event::PollReceipt { receipt, .. } => receipt.verify(&record).unwrap(),
            other => panic!("expected PollReceipt, got {other:?}"),
        }
        command_tx
            .send(Command::PollReceipt {
                poll_id: "weekly".into(),
                player_uuid: "00000000-0000-4000-8000-0000000000a2".into(),
                player_name: "Unlinked".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("not linked"), "{message}")
            }
            other => panic!("expected Failed for an unlinked voter, got {other:?}"),
        }

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let requests = pds.requests();
        let writes: Vec<&Captured> = requests
            .iter()
            .filter(|request| request.path == "/xrpc/com.atproto.repo.createRecord")
            .collect();
        assert_eq!(writes.len(), 1, "the tally is one record write");
        let body = &writes[0].body;
        assert!(body.contains(crate::poll::record::POLL_COLLECTION));
        for private in ["salt", "nullifier", "\"choice\"", "\"receipt\""] {
            assert!(
                !body.contains(private),
                "published a private field: {private}"
            );
        }
        let json: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            json["record"]["$type"],
            crate::poll::record::POLL_COLLECTION
        );
        assert_eq!(json["rkey"], "weekly");
    }

    #[test]
    fn post_without_login_fails_without_touching_the_network() {
        let pds = StubPds::start(false);
        let dir = temp_dir("not-logged-in");
        write_config(&dir, &test_config(pds.url.clone()));

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx
            .send(Command::PostText { text: "hi".into() })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => assert!(message.contains("not logged in")),
            other => panic!("expected Failed, got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(pds.requests().is_empty());
    }

    #[test]
    fn colibri_requires_approval_reads_the_community_record() {
        let pds = StubPds::start(false);
        pds.seed_record(
            colibri::COMMUNITY_COLLECTION,
            "self",
            serde_json::json!({
                "$type": colibri::COMMUNITY_COLLECTION,
                "requiresApprovalToJoin": true
            }),
        );
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = runtime.block_on(colibri::requires_approval(
            &reqwest::Client::new(),
            &stub_resolver(&pds.url),
            "did:plc:community",
        ));
        assert_eq!(result, Some(true));
        assert!(
            pds.requests()
                .iter()
                .any(|request| request.path.starts_with("/xrpc/com.atproto.repo.getRecord")),
            "the community record is read over getRecord"
        );
    }

    #[test]
    fn colibri_membership_is_created_once() {
        let pds = StubPds::start(false);
        let config = test_config(pds.url.clone());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (agent, _) = runtime
            .block_on(session::login(&config, oauth::new_shared_dpop()))
            .unwrap();
        let channel =
            ChannelRef::parse("at://did:plc:community/social.colibri.channel/3jchannel").unwrap();
        let first = runtime
            .block_on(colibri::ensure_membership(
                &agent,
                "did:plc:stubuser",
                &channel,
                "3jmembership",
            ))
            .unwrap();
        assert!(first, "the first call creates the membership record");
        let second = runtime
            .block_on(colibri::ensure_membership(
                &agent,
                "did:plc:stubuser",
                &channel,
                "3jmembership2",
            ))
            .unwrap();
        assert!(!second, "a second call reuses the existing record");
        let creates: Vec<_> = pds
            .requests()
            .into_iter()
            .filter(|request| {
                request.path == "/xrpc/com.atproto.repo.createRecord"
                    && request.body.contains(colibri::MEMBERSHIP_COLLECTION)
            })
            .collect();
        assert_eq!(creates.len(), 1, "exactly one membership record is written");
        let body: serde_json::Value = serde_json::from_str(&creates[0].body).unwrap();
        assert_eq!(body["record"]["community"], channel.community_uri());
    }

    #[test]
    fn colibri_player_membership_is_created_on_login_and_not_duplicated() {
        let pds = StubPds::start(false);
        pds.seed_record(
            colibri::COMMUNITY_COLLECTION,
            "self",
            serde_json::json!({
                "$type": colibri::COMMUNITY_COLLECTION,
                "requiresApprovalToJoin": true
            }),
        );
        let dir = temp_dir("colibri-player-membership");
        write_config(&dir, &test_config(pds.url.clone()));
        let (events, event_rx) = std::sync::mpsc::channel();
        let (oauth_tx, _oauth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (colibri_tx, _colibri_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker = Worker::new(WorkerOptions::new(dir), events, oauth_tx, colibri_tx);
        worker.resolver = stub_resolver(&pds.url);
        worker.colibri_channel = Some(
            ChannelRef::parse("at://did:plc:community/social.colibri.channel/3jchannel").unwrap(),
        );
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(worker.login());

        let mut pending = None;
        while let Ok(event) = event_rx.try_recv() {
            if let Event::ColibriMembershipPending { message } = event {
                pending = Some(message);
            }
        }
        assert_eq!(
            pending.as_deref(),
            Some(colibri::MEMBERSHIP_PENDING_MESSAGE)
        );
        let membership_creates = || {
            pds.requests()
                .into_iter()
                .filter(|request| {
                    request.path == "/xrpc/com.atproto.repo.createRecord"
                        && request.body.contains(colibri::MEMBERSHIP_COLLECTION)
                })
                .count()
        };
        assert_eq!(membership_creates(), 1);

        worker.colibri_player_membership_checked = false;
        runtime.block_on(worker.check_colibri_player_membership());
        assert!(
            event_rx.try_recv().is_err(),
            "an existing player membership emits nothing"
        );
        assert_eq!(membership_creates(), 1, "the membership is not duplicated");
    }

    #[test]
    fn colibri_profile_prompt_is_only_for_a_missing_record() {
        let pds = StubPds::start(false);
        let config = test_config(pds.url.clone());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (agent, _) = runtime
            .block_on(session::login(&config, oauth::new_shared_dpop()))
            .unwrap();
        let dir = temp_dir("colibri-profile");
        let (events, event_rx) = std::sync::mpsc::channel();
        let (oauth_tx, _oauth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (colibri_tx, _colibri_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker = Worker::new(
            WorkerOptions::new(dir.clone()),
            events,
            oauth_tx,
            colibri_tx,
        );
        worker.agent = Some(agent);
        worker.did = Some("did:plc:stubuser".into());
        worker.colibri_channel = Some(
            ChannelRef::parse("at://did:plc:community/social.colibri.channel/3jchannel").unwrap(),
        );

        runtime.block_on(worker.check_colibri_profile());
        match event_rx.try_recv() {
            Ok(Event::ColibriProfileMissing { url }) => assert_eq!(url, colibri::PROFILE_URL),
            other => panic!("expected the Colibri profile prompt, got {other:?}"),
        }
        assert!(
            pds.requests()
                .iter()
                .any(|request| request.path.contains(colibri::ACTOR_PROFILE_COLLECTION)),
            "the profile check reads the actor profile over getRecord"
        );

        pds.seed_record(
            colibri::ACTOR_PROFILE_COLLECTION,
            colibri::SELF_RKEY,
            serde_json::json!({"$type": colibri::ACTOR_PROFILE_COLLECTION}),
        );
        worker.colibri_profile_checked = false;
        runtime.block_on(worker.check_colibri_profile());
        assert!(
            event_rx.try_recv().is_err(),
            "an existing profile emits no prompt"
        );
    }

    #[test]
    fn join_gate_allows_only_a_linked_member_and_fails_closed() {
        let pds = StubPds::start(false);
        let dir = temp_dir("join-gate");
        let mut config = test_config(pds.url.clone());
        config.appview_url = pds.url.clone();
        config.server_api_url = pds.url.clone();
        config.server_link_token = "stub-link-token".into();
        config.join_gate_enabled = true;
        config.join_gate_list = "at://did:plc:owner/app.bsky.graph.list/3abc".into();
        write_config(&dir, &config);
        let (events, event_rx) = std::sync::mpsc::channel();
        let (oauth_tx, _oauth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (colibri_tx, _colibri_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker = Worker::new(
            WorkerOptions::new(dir.clone()),
            events,
            oauth_tx,
            colibri_tx,
        );
        worker.resolver = stub_resolver(&pds.url);
        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime.block_on(worker.check_join_gate(
            1,
            "00000000-0000-4000-8000-0000000000a3",
            "Alice",
        ));
        match event_rx.try_recv() {
            Ok(Event::JoinGateDecision {
                request_id,
                allowed,
                message,
            }) => {
                assert_eq!(request_id, 1);
                assert!(allowed, "alice is linked and on the list");
                assert!(message.is_empty());
            }
            other => panic!("expected an allowed JoinGateDecision, got {other:?}"),
        }

        runtime.block_on(worker.check_join_gate(
            2,
            "00000000-0000-4000-8000-0000000000a2",
            "Unlinked",
        ));
        match event_rx.try_recv() {
            Ok(Event::JoinGateDecision {
                request_id,
                allowed,
                message,
            }) => {
                assert_eq!(request_id, 2);
                assert!(!allowed);
                assert!(message.contains("linked Bluesky account"), "{message}");
                assert!(
                    message.contains("https://links.test/link/browser-token"),
                    "the gate refusal carries the browser link: {message}"
                );
                let requests = pds.requests();
                let browser_request = requests
                    .iter()
                    .find(|request| request.path == "/v1/browser/pairings")
                    .expect("the worker asks the identity service for a browser link");
                let link_body: serde_json::Value =
                    serde_json::from_str(&browser_request.body).unwrap();
                assert_eq!(link_body["ttl_seconds"], 600);
            }
            other => panic!("expected an unlinked refusal, got {other:?}"),
        }

        runtime.block_on(worker.check_join_gate(
            3,
            "00000000-0000-4000-8000-0000000000a1",
            "NotMember",
        ));
        match event_rx.try_recv() {
            Ok(Event::JoinGateDecision {
                request_id,
                allowed,
                message,
            }) => {
                assert_eq!(request_id, 3);
                assert!(!allowed);
                assert!(message.contains("not on this server"), "{message}");
            }
            other => panic!("expected a non-member refusal, got {other:?}"),
        }

        config.join_gate_list.clear();
        write_config(&dir, &config);
        runtime.block_on(worker.check_join_gate(
            4,
            "00000000-0000-4000-8000-0000000000a3",
            "Alice",
        ));
        match event_rx.try_recv() {
            Ok(Event::JoinGateDecision {
                request_id,
                allowed,
                message,
            }) => {
                assert_eq!(request_id, 4);
                assert!(!allowed);
                assert!(message.contains("no whitelist list"), "{message}");
            }
            other => panic!("expected a no-list refusal, got {other:?}"),
        }
    }

    #[test]
    fn labeler_triggers_assert_presence_and_negate_on_logout() {
        let pds = StubPds::start(false);
        let mut config = test_config(pds.url.clone());
        config.labeler_enabled = true;
        config.server_api_url = pds.url.clone();
        config.server_admin_token = "stub-admin".into();
        let dir = temp_dir("labeler-triggers");
        write_config(&dir, &config);
        let (events, _event_rx) = std::sync::mpsc::channel();
        let (oauth_tx, _oauth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (colibri_tx, _colibri_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker = Worker::new(WorkerOptions::new(dir), events, oauth_tx, colibri_tx);
        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime.block_on(worker.labeler_sweep(&[LabelerPlayer {
            player_uuid: "00000000-0000-4000-8000-0000000000a1".into(),
            player_name: "Remote".into(),
            admin: false,
            play_time_ticks: 0,
            mob_kills: 0,
            deaths: 0,
            dragon_kills: 0,
        }]));
        let emitted = emitted_labels(&pds);
        assert_eq!(
            emitted.len(),
            1,
            "a fresh badge only needs presence: {emitted:?}"
        );
        assert_eq!(emitted[0]["uri"], "did:plc:remote");
        assert_eq!(emitted[0]["val"], "online");
        assert_eq!(emitted[0]["neg"], false);
        assert!(emitted[0].get("exp").is_none());
        assert!(
            pds.requests()
                .iter()
                .find(|request| request.path == "/v1/labeler/labels")
                .unwrap()
                .admin_authorized,
            "emission must carry the admin token"
        );

        runtime.block_on(worker.labeler_player_left("00000000-0000-4000-8000-0000000000a3"));
        let emitted = emitted_labels(&pds);
        assert_eq!(emitted.len(), 2, "logout negates exactly one label");
        assert_eq!(emitted[1]["uri"], "did:plc:alice");
        assert_eq!(emitted[1]["val"], "online");
        assert_eq!(emitted[1]["neg"], true);
    }

    #[test]
    fn labeler_sweep_refreshes_a_stale_badge_and_recovery_negates_online() {
        let pds = StubPds::start(false);
        let mut config = test_config(pds.url.clone());
        config.labeler_enabled = true;
        config.server_api_url = pds.url.clone();
        config.server_admin_token = "stub-admin".into();
        let dir = temp_dir("labeler-sweep");
        write_config(&dir, &config);
        let (events, _event_rx) = std::sync::mpsc::channel();
        let (oauth_tx, _oauth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (colibri_tx, _colibri_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker = Worker::new(WorkerOptions::new(dir), events, oauth_tx, colibri_tx);
        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime.block_on(worker.labeler_sweep(&[LabelerPlayer {
            player_uuid: "00000000-0000-4000-8000-0000000000a4".into(),
            player_name: "Carol".into(),
            admin: false,
            play_time_ticks: 0,
            mob_kills: 0,
            deaths: 0,
            dragon_kills: 0,
        }]));
        let emitted = emitted_labels(&pds);
        assert_eq!(
            emitted.len(),
            2,
            "a stale badge is refreshed, then presence asserted"
        );
        assert_eq!(emitted[0]["uri"], "did:plc:carol");
        assert_eq!(emitted[0]["val"], "player");
        assert_eq!(emitted[0]["neg"], false);
        let expiry = emitted[0]["exp"].as_str().unwrap();
        assert!(
            expiry > triggers::format_utc(triggers::now_unix()).as_str(),
            "the refreshed expiry is in the future: {expiry}"
        );
        assert_eq!(emitted[1]["val"], "online");

        runtime.block_on(worker.recover_labeler_online());
        let emitted = emitted_labels(&pds);
        assert_eq!(emitted.len(), 3);
        assert_eq!(emitted[2]["uri"], "did:plc:alice");
        assert_eq!(emitted[2]["val"], "online");
        assert_eq!(emitted[2]["neg"], true);
    }

    #[test]
    fn labeler_sweep_emits_admin_and_milestone_labels() {
        let pds = StubPds::start(false);
        let mut config = test_config(pds.url.clone());
        config.labeler_enabled = true;
        config.server_api_url = pds.url.clone();
        config.server_admin_token = "stub-admin".into();
        let dir = temp_dir("labeler-stats");
        write_config(&dir, &config);
        let (events, _event_rx) = std::sync::mpsc::channel();
        let (oauth_tx, _oauth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (colibri_tx, _colibri_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker = Worker::new(WorkerOptions::new(dir), events, oauth_tx, colibri_tx);
        let runtime = tokio::runtime::Runtime::new().unwrap();

        runtime.block_on(worker.labeler_sweep(&[LabelerPlayer {
            player_uuid: "00000000-0000-4000-8000-0000000000a1".into(),
            player_name: "Remote".into(),
            admin: true,
            play_time_ticks: 1_000 * 72_000,
            mob_kills: 1_000,
            deaths: 100,
            dragon_kills: 1,
        }]));
        let emitted = emitted_labels(&pds);
        let values: Vec<&str> = emitted
            .iter()
            .filter(|label| label["neg"] == false)
            .map(|label| label["val"].as_str().unwrap())
            .collect();
        assert_eq!(
            values,
            vec![
                "online",
                "admin",
                "playtime-gold",
                "dragon-slayer",
                "monster-hunter",
                "death-defier",
            ]
        );
        assert!(
            emitted.iter().all(|label| label["uri"] == "did:plc:remote"),
            "captured state is resolved to the linked DID only"
        );
    }

    /// Every label body the stub's admin route accepted, oldest first.
    fn emitted_labels(pds: &StubPds) -> Vec<serde_json::Value> {
        pds.requests()
            .into_iter()
            .filter(|request| request.path == "/v1/labeler/labels")
            .map(|request| serde_json::from_str(&request.body).unwrap())
            .collect()
    }

    #[test]
    fn join_gate_sweep_kicks_only_linked_non_members() {
        let pds = StubPds::start(false);
        let dir = temp_dir("join-gate-sweep");
        let mut config = test_config(pds.url.clone());
        config.appview_url = pds.url.clone();
        config.server_api_url = pds.url.clone();
        config.join_gate_enabled = true;
        config.join_gate_list = "at://did:plc:owner/app.bsky.graph.list/3abc".into();
        write_config(&dir, &config);
        let (events, event_rx) = std::sync::mpsc::channel();
        let (oauth_tx, _oauth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (colibri_tx, _colibri_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker = Worker::new(
            WorkerOptions::new(dir.clone()),
            events,
            oauth_tx,
            colibri_tx,
        );
        worker.resolver = stub_resolver(&pds.url);
        let runtime = tokio::runtime::Runtime::new().unwrap();

        let alice = SweepPlayer {
            player_uuid: "00000000-0000-4000-8000-0000000000a3".into(),
            player_name: "Alice".into(),
        };
        let remote = SweepPlayer {
            player_uuid: "00000000-0000-4000-8000-0000000000a1".into(),
            player_name: "Remote".into(),
        };
        let unlinked = SweepPlayer {
            player_uuid: "00000000-0000-4000-8000-0000000000a2".into(),
            player_name: "Unlinked".into(),
        };

        // Alice is on the list, Remote is linked but off it, Unlinked has no
        // link. Only Remote is reported for a kick.
        runtime.block_on(worker.join_gate_sweep(vec![
            alice.clone(),
            remote.clone(),
            unlinked.clone(),
        ]));
        match event_rx.try_recv() {
            Ok(Event::JoinGateKicks { players }) => {
                assert_eq!(players, vec![remote.clone()]);
            }
            other => panic!("expected JoinGateKicks, got {other:?}"),
        }

        // A clean sweep (everyone a member or unlinked) is silent.
        runtime.block_on(worker.join_gate_sweep(vec![alice.clone(), unlinked.clone()]));
        assert!(event_rx.try_recv().is_err(), "a clean sweep is silent");

        // An empty player list never even reads the list.
        runtime.block_on(worker.join_gate_sweep(Vec::new()));
        assert!(event_rx.try_recv().is_err(), "an empty sweep is silent");

        // A failed list read kicks nobody: atpcraft's fail-safe.
        config.join_gate_list = "https://example.com/nope".into();
        write_config(&dir, &config);
        runtime.block_on(worker.join_gate_sweep(vec![remote.clone()]));
        assert!(
            event_rx.try_recv().is_err(),
            "a failed list refresh kicks nobody"
        );

        // A disabled gate is a no-op.
        config.join_gate_enabled = false;
        write_config(&dir, &config);
        runtime.block_on(worker.join_gate_sweep(vec![remote.clone()]));
        assert!(event_rx.try_recv().is_err(), "a disabled gate is silent");
    }

    #[test]
    fn join_gate_state_carries_the_floored_sweep_period() {
        let dir = temp_dir("join-gate-state");
        let mut config = test_config("https://pds.example".into());
        config.join_gate_enabled = true;
        config.join_gate_list = "at://did:plc:owner/app.bsky.graph.list/3abc".into();

        let (events, event_rx) = std::sync::mpsc::channel();
        let (oauth_tx, _oauth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (colibri_tx, _colibri_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker = Worker::new(
            WorkerOptions::new(dir.clone()),
            events,
            oauth_tx,
            colibri_tx,
        );

        // Off stays off.
        config.join_gate_sweep_seconds = 0;
        write_config(&dir, &config);
        worker.emit_join_gate_state();
        match event_rx.try_recv() {
            Ok(Event::JoinGateState { sweep_seconds, .. }) => assert_eq!(sweep_seconds, 0),
            other => panic!("expected JoinGateState, got {other:?}"),
        }

        // A positive value is floored at 60 seconds (atpcraft's floor).
        config.join_gate_sweep_seconds = 5;
        write_config(&dir, &config);
        worker.emit_join_gate_state();
        match event_rx.try_recv() {
            Ok(Event::JoinGateState { sweep_seconds, .. }) => assert_eq!(sweep_seconds, 60),
            other => panic!("expected JoinGateState, got {other:?}"),
        }

        // A larger value passes through.
        config.join_gate_sweep_seconds = 300;
        write_config(&dir, &config);
        worker.emit_join_gate_state();
        match event_rx.try_recv() {
            Ok(Event::JoinGateState { sweep_seconds, .. }) => assert_eq!(sweep_seconds, 300),
            other => panic!("expected JoinGateState, got {other:?}"),
        }
    }

    #[test]
    fn colibri_remote_profile_prompt_targets_the_linked_player() {
        let pds = StubPds::start(false);
        let dir = temp_dir("colibri-remote-profile");
        let mut config = test_config(pds.url.clone());
        config.server_api_url = pds.url.clone();
        write_config(&dir, &config);
        let (events, event_rx) = std::sync::mpsc::channel();
        let (oauth_tx, _oauth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (colibri_tx, _colibri_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker = Worker::new(WorkerOptions::new(dir), events, oauth_tx, colibri_tx);
        worker.resolver = stub_resolver(&pds.url);
        worker.did = Some("did:plc:stubuser".into());
        worker.colibri_channel = Some(
            ChannelRef::parse("at://did:plc:community/social.colibri.channel/3jchannel").unwrap(),
        );
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let uuid = "00000000-0000-4000-8000-0000000000a1";

        runtime.block_on(worker.check_remote_colibri_profile(uuid, "Alex"));
        match event_rx.try_recv() {
            Ok(Event::ColibriRemoteProfileMissing {
                player_uuid,
                player_name,
                url,
            }) => {
                assert_eq!(player_uuid, uuid);
                assert_eq!(player_name, "Alex");
                assert_eq!(url, colibri::PROFILE_URL);
            }
            other => panic!("expected the remote profile prompt, got {other:?}"),
        }
        let requests = pds.requests();
        assert!(
            requests
                .iter()
                .any(|request| request.path == format!("/v1/links/{uuid}")),
            "the worker resolves the join through the public link map"
        );
        assert!(
            requests.iter().any(|request| request
                .path
                .starts_with("/xrpc/com.atproto.repo.getRecord")
                && request.path.contains(colibri::ACTOR_PROFILE_COLLECTION)),
            "the linked player's actor profile is read over getRecord"
        );

        runtime.block_on(
            worker.check_remote_colibri_profile("00000000-0000-4000-8000-0000000000a2", "Unlinked"),
        );
        assert!(event_rx.try_recv().is_err(), "an unlinked player is quiet");
    }

    #[test]
    fn check_player_profile_composes_a_linked_players_nickname() {
        let pds = StubPds::start(false);
        let dir = temp_dir("player-profile");
        let mut config = test_config(pds.url.clone());
        config.server_api_url = pds.url.clone();
        config.appview_url = pds.url.clone();
        write_config(&dir, &config);
        let (events, event_rx) = std::sync::mpsc::channel();
        let (oauth_tx, _oauth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (colibri_tx, _colibri_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker = Worker::new(WorkerOptions::new(dir), events, oauth_tx, colibri_tx);
        worker.resolver = stub_resolver(&pds.url);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let uuid = "00000000-0000-4000-8000-0000000000a1";

        runtime.block_on(worker.check_player_profile(uuid, "Alex"));
        match event_rx.try_recv() {
            Ok(Event::PlayerProfile {
                player_uuid,
                player_name,
                nickname,
                display_name,
                tab_name,
            }) => {
                assert_eq!(player_uuid, uuid);
                assert_eq!(player_name, "Alex");
                assert_eq!(nickname, "AppView_Name (she/her)");
                assert_eq!(display_name, None);
                assert_eq!(tab_name, None);
            }
            other => panic!("expected PlayerProfile, got {other:?}"),
        }
        let requests = pds.requests();
        assert!(
            requests
                .iter()
                .any(|request| request.path == format!("/v1/links/{uuid}")),
            "the worker resolves the join through the public link map"
        );
        assert!(
            requests
                .iter()
                .any(|request| request.path.starts_with("/xrpc/app.bsky.actor.getProfile")),
            "the linked player's profile is read from the AppView"
        );

        runtime.block_on(
            worker.check_player_profile("00000000-0000-4000-8000-0000000000a2", "Unlinked"),
        );
        assert!(event_rx.try_recv().is_err(), "an unlinked player is quiet");
    }

    #[test]
    fn colibri_send_limit_allows_the_sixty_second_boundary() {
        let start = Instant::now();
        let mut hits = VecDeque::new();
        for offset in 0..COLIBRI_SEND_LIMIT {
            assert!(colibri_send_allowed(
                &mut hits,
                start + Duration::from_millis(offset as u64)
            ));
        }
        assert!(!colibri_send_allowed(
            &mut hits,
            start + Duration::from_secs(59)
        ));
        assert!(
            colibri_send_allowed(&mut hits, start + Duration::from_secs(60)),
            "the oldest hit expires at the 60-second boundary"
        );
        assert!(!colibri_send_allowed(
            &mut hits,
            start + Duration::from_secs(60)
        ));
    }

    #[test]
    fn colibri_explicit_send_reports_the_rate_limit() {
        let dir = temp_dir("colibri-rate-limit");
        let (events, event_rx) = std::sync::mpsc::channel();
        let (oauth_tx, _oauth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (colibri_tx, _colibri_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker = Worker::new(WorkerOptions::new(dir), events, oauth_tx, colibri_tx);
        worker.did = Some("did:plc:stubuser".into());
        worker.colibri_rate_did = worker.did.clone();
        worker.colibri_channel = Some(
            ChannelRef::parse("at://did:plc:community/social.colibri.channel/3jchannel").unwrap(),
        );
        for _ in 0..COLIBRI_SEND_LIMIT {
            worker.colibri_send_times.push_back(Instant::now());
        }
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(worker.send_colibri("blocked", false));
        match event_rx.try_recv() {
            Ok(Event::Failed { message }) => assert!(message.contains("rate limit"), "{message}"),
            other => panic!("expected the rate-limit failure, got {other:?}"),
        }
    }

    #[test]
    fn colibri_reconnect_without_a_bridge_fails_cleanly() {
        let dir = temp_dir("colibri-reconnect-off");
        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::ColibriReconnect).unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => assert!(message.contains("not running")),
            other => panic!("expected Failed, got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    // The tungstenite handshake callback owns its fixed Response error type;
    // boxing it is not possible without changing the server API.
    #[allow(clippy::result_large_err)]
    #[test]
    fn colibri_reconnect_remints_without_repairing_membership() {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::http::{HeaderValue, header::SEC_WEBSOCKET_PROTOCOL};

        let pds = StubPds::start(false);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let appview = runtime.spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_hdr_async(
                socket,
                |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 mut response: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    assert_eq!(
                        request
                            .headers()
                            .get(SEC_WEBSOCKET_PROTOCOL)
                            .and_then(|value| value.to_str().ok()),
                        Some("colibri.auth.bearer, stub-service-token")
                    );
                    response.headers_mut().insert(
                        SEC_WEBSOCKET_PROTOCOL,
                        HeaderValue::from_static("colibri.auth.bearer"),
                    );
                    Ok(response)
                },
            )
            .await
            .unwrap();
            let _ = socket.next().await;
        });

        let dir = temp_dir("colibri-reconnect");
        let mut config = test_config(pds.url.clone());
        config.colibri_appview_url = format!("http://{addr}");
        write_config(&dir, &config);
        let (agent, _) = runtime
            .block_on(session::login(&config, oauth::new_shared_dpop()))
            .unwrap();
        let (events, event_rx) = std::sync::mpsc::channel();
        let (oauth_tx, _oauth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (colibri_tx, mut colibri_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker = Worker::new(WorkerOptions::new(dir), events, oauth_tx, colibri_tx);
        worker.server_agent = Some(agent);
        worker.server_did = Some("did:plc:stubuser".into());
        worker.colibri_channel = Some(
            ChannelRef::parse("at://did:plc:community/social.colibri.channel/3jchannel").unwrap(),
        );
        worker.colibri_profile_checked = true;

        runtime.block_on(async {
            worker.reconnect_colibri().await;
            let connected = tokio::time::timeout(Duration::from_secs(5), colibri_rx.recv())
                .await
                .expect("the reconnected stream connects")
                .expect("a connection event");
            assert_eq!(connected, StreamEvent::Connected);
        });
        match event_rx.try_recv() {
            Ok(Event::Colibri {
                active: true,
                connected: false,
                channel,
                community,
                error: None,
            }) => {
                assert_eq!(
                    channel,
                    "at://did:plc:community/social.colibri.channel/3jchannel"
                );
                assert_eq!(
                    community,
                    "at://did:plc:community/social.colibri.community/self"
                );
            }
            other => panic!("expected the reconnected bridge status, got {other:?}"),
        }
        let requests = pds.requests();
        assert!(
            requests.iter().any(|request| request
                .path
                .starts_with("/xrpc/com.atproto.server.getServiceAuth")),
            "reconnect mints a fresh service-auth token"
        );
        assert!(
            !requests.iter().any(|request| {
                request.body.contains(colibri::MEMBERSHIP_COLLECTION)
                    || request.path.contains(colibri::MEMBERSHIP_COLLECTION)
            }),
            "reconnect does not repair membership"
        );
        worker.colibri_task.take().unwrap().abort();
        appview.abort();
    }

    #[test]
    fn colibri_start_requires_the_server_account() {
        let dir = temp_dir("colibri-no-server");
        let mut config = test_config("https://pds.example".into());
        config.colibri_channel_uri = "at://did:plc:abc/social.colibri.channel/3jtest".into();
        write_config(&dir, &config);
        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::ColibriStart).unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => assert!(message.contains("server account")),
            other => panic!("expected Failed, got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn colibri_explicit_send_without_a_bridge_fails_cleanly() {
        let dir = temp_dir("colibri-not-running");
        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx
            .send(Command::ColibriSend {
                text: "hello".into(),
                automatic: false,
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => assert!(message.contains("not running")),
            other => panic!("expected Failed, got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn save_config_persists_the_settings_file() {
        let dir = temp_dir("save-config");
        let (command_tx, _event_rx, handle) = spawn_worker(dir.clone());

        let config = Config {
            pds_url: "https://pds.example".into(),
            identifier: "someone.example".into(),
            app_password: "abcd-1234-efgh-5678".into(),
            poll_interval_secs: 30,
            list_cache_seconds: 300,
            server_account_token_refresh_seconds: 30,
            labeler_enabled: false,
            post_death_messages: true,
            post_achievement_messages: true,
            post_screenshots: true,
            image_post_target: ImagePostTarget::Grain,
            post_chat_messages: true,
            player_data_sync_enabled: true,
            chat_server_id: "my-server".into(),
            persist_session: true,
            oauth_client_id: String::new(),
            oauth_scope: String::new(),
            skin_path: String::new(),
            cape_path: String::new(),
            skin_model: "default".into(),
            client_name: "atmospheric-horizon".into(),
            server_name: String::new(),
            server_description: String::new(),
            server_address: String::new(),
            server_website: String::new(),
            server_contact: String::new(),
            server_capabilities: vec!["player-data-sync".into(), "skin-sync".into()],
            game_version: "26.3".into(),
            appview_url: "https://public.api.bsky.app".into(),
            server_api_url: String::new(),
            server_link_token: String::new(),
            server_admin_token: String::new(),
            browser_link_ttl_seconds: 900,
            join_gate_enabled: false,
            join_gate_list: String::new(),
            rpg_items_enabled: false,
            rpg_items_max_per_scan: 10,
            join_gate_sweep_seconds: 90,
            trusted_server_keys: Vec::new(),
            colibri_bridge_enabled: false,
            colibri_channel_uri: String::new(),
            colibri_appview_url: "https://api.colibri.social".into(),
            colibri_appview_did: "did:web:api.colibri.social".into(),
            colibri_server_events_enabled: true,
            colibri_server_events_fallback_enabled: true,
            warrant_issuers: Vec::new(),
            relay_wind_enabled: false,
            relay_wind_url: crate::relay::client::DEFAULT_URL.into(),
        };
        command_tx
            .send(Command::SaveConfig {
                config: Box::new(config.clone()),
            })
            .unwrap();
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let raw = std::fs::read_to_string(dir.join(CONFIG_FILE)).unwrap();
        let back = Config::from_json(&raw).unwrap();
        assert_eq!(back.pds_url, config.pds_url);
        assert_eq!(back.identifier, config.identifier);
        assert_eq!(back.app_password, config.app_password);
        assert_eq!(back.poll_interval_secs, 30);
        assert!(back.post_death_messages);
        assert!(back.post_achievement_messages);
        assert!(back.post_screenshots);
        assert!(back.post_chat_messages);
        assert_eq!(back.chat_server_id, "my-server");
        assert!(back.persist_session);
        assert_eq!(back.join_gate_sweep_seconds, 90);
        assert_eq!(back.browser_link_ttl_seconds, 900);
    }

    #[test]
    fn server_profile_name_falls_back_to_the_client_name() {
        let mut config = Config::default();
        assert_eq!(server_profile_name(&config), "atmospheric-horizon");
        config.client_name = "Custom Client".into();
        assert_eq!(server_profile_name(&config), "Custom Client");
        config.server_name = "My Server".into();
        assert_eq!(server_profile_name(&config), "My Server");
    }

    #[test]
    fn pinned_engine_revision_matches_the_compatibility_manifest() {
        let revision = pinned_engine_revision().expect("the committed manifest has a revision");
        assert_eq!(revision.len(), card::record::CARD_REVISION_LEN);
        assert!(
            revision
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );
        let manifest: serde_json::Value =
            serde_json::from_str(include_str!("../../../../compatibility.json")).unwrap();
        assert_eq!(revision, manifest["horizon_revision"].as_str().unwrap());
    }

    #[test]
    fn server_profile_capabilities_follow_atpcraft_feature_rules() {
        let mut config = Config::default();
        assert_eq!(server_profile_capabilities(&config), vec!["skin-sync"]);
        config.join_gate_enabled = true;
        assert_eq!(
            server_profile_capabilities(&config),
            vec!["join-gate", "skin-sync"]
        );
        config.labeler_enabled = true;
        assert_eq!(
            server_profile_capabilities(&config),
            vec!["join-gate", "skin-sync", "labeler"]
        );
        config.server_api_url = "https://links.example.com".into();
        assert_eq!(
            server_profile_capabilities(&config),
            vec!["join-gate", "skin-sync", "player-data-sync", "labeler"]
        );
        config.server_capabilities = vec!["labeler".into(), "skin-sync".into()];
        assert_eq!(
            server_profile_capabilities(&config),
            vec!["labeler", "skin-sync"]
        );
    }

    #[test]
    fn list_cache_freshness_honors_ttl_and_key() {
        let now = Instant::now();
        let cache = ListCache {
            appview: "https://appview.example".into(),
            list: "at://did:plc:owner/app.bsky.graph.list/3abc".into(),
            members: vec!["did:plc:alice".into()],
            fetched_at: now,
        };
        assert!(cache.is_fresh(
            "https://appview.example",
            "at://did:plc:owner/app.bsky.graph.list/3abc",
            300,
            now + Duration::from_secs(299)
        ));
        assert!(!cache.is_fresh(
            "https://appview.example",
            "at://did:plc:owner/app.bsky.graph.list/3abc",
            300,
            now + Duration::from_secs(300)
        ));
        assert!(!cache.is_fresh(
            "https://appview.example",
            "at://did:plc:owner/app.bsky.graph.list/3abc",
            0,
            now
        ));
        assert!(!cache.is_fresh(
            "https://other.example",
            "at://did:plc:owner/app.bsky.graph.list/3abc",
            300,
            now
        ));
        assert!(!cache.is_fresh(
            "https://appview.example",
            "at://did:plc:owner/app.bsky.graph.list/other",
            300,
            now
        ));
    }

    #[test]
    fn server_token_refresh_period_is_floored_at_one_second() {
        assert_eq!(server_token_refresh_period(0), Duration::from_secs(1));
        assert_eq!(server_token_refresh_period(1), Duration::from_secs(1));
        assert_eq!(server_token_refresh_period(60), Duration::from_secs(60));
    }

    /// A minimal PNG header (magic + IHDR with 2560x1440) for image tests.
    fn tiny_png() -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&2560u32.to_be_bytes());
        png.extend_from_slice(&1440u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]); // bit depth, colour type, …
        png
    }

    #[test]
    fn post_image_uploads_the_blob_and_posts_the_embed() {
        let pds = StubPds::start(false);
        let dir = temp_dir("post-image");
        write_config(&dir, &test_config(pds.url.clone()));
        let png = tiny_png();
        let shot = dir.join("shot.png");
        std::fs::write(&shot, &png).unwrap();

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        command_tx
            .send(Command::PostImage {
                path: shot.display().to_string(),
                alt_text: "test screenshot".into(),
                text: Some("with a caption".into()),
                automatic: false,
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Posted { .. })) {
            Event::Posted { uri } => {
                assert_eq!(uri, "at://did:plc:stubuser/app.bsky.feed.post/3jub4stub")
            }
            other => panic!("expected Posted, got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let requests = pds.requests();
        let upload = requests
            .iter()
            .find(|r| r.path == "/xrpc/com.atproto.repo.uploadBlob")
            .expect("uploadBlob was called");
        assert!(upload.authorized);
        assert_eq!(upload.body_bytes, png, "the raw image bytes were uploaded");
        let create_record = requests
            .iter()
            .find(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .expect("createRecord was called");
        let body: serde_json::Value = serde_json::from_str(&create_record.body).unwrap();
        assert_eq!(body["record"]["embed"]["$type"], "app.bsky.embed.images");
        assert_eq!(
            body["record"]["embed"]["images"][0]["alt"],
            "test screenshot"
        );
        assert_eq!(
            body["record"]["embed"]["images"][0]["image"]["$type"],
            "blob"
        );
        assert_eq!(
            body["record"]["embed"]["images"][0]["aspectRatio"]["width"],
            2560
        );
        assert_eq!(
            body["record"]["embed"]["images"][0]["aspectRatio"]["height"],
            1440
        );
        assert_eq!(body["record"]["text"], "with a caption");
    }

    #[test]
    fn post_image_to_spark_writes_a_spark_post_record() {
        let pds = StubPds::start(false);
        let dir = temp_dir("post-image-spark");
        let mut config = test_config(pds.url.clone());
        config.image_post_target = ImagePostTarget::Spark;
        write_config(&dir, &config);
        let png = tiny_png();
        let shot = dir.join("spark.png");
        std::fs::write(&shot, &png).unwrap();

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        command_tx
            .send(Command::PostImage {
                path: shot.display().to_string(),
                alt_text: "a spark screenshot".into(),
                text: Some("from Horizon".into()),
                automatic: false,
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Posted { .. })) {
            Event::Posted { uri } => {
                assert_eq!(uri, "at://did:plc:stubuser/so.sprk.feed.post/3jub4stub")
            }
            other => panic!("expected Posted, got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let requests = pds.requests();
        let upload = requests
            .iter()
            .find(|r| r.path == "/xrpc/com.atproto.repo.uploadBlob")
            .expect("uploadBlob was called");
        assert_eq!(upload.body_bytes, png, "the raw image bytes were uploaded");
        let creates: Vec<_> = requests
            .iter()
            .filter(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .collect();
        assert_eq!(creates.len(), 1, "Spark writes one post record");
        let body: serde_json::Value = serde_json::from_str(&creates[0].body).unwrap();
        assert_eq!(body["collection"], "so.sprk.feed.post");
        let record = &body["record"];
        assert_eq!(record["$type"], "so.sprk.feed.post");
        assert_eq!(record["caption"]["$type"], "so.sprk.feed.post#captionRef");
        assert_eq!(record["caption"]["text"], "from Horizon");
        assert_eq!(record["media"]["$type"], "so.sprk.media.images");
        assert_eq!(record["media"]["images"][0]["$type"], "so.sprk.media.image");
        assert_eq!(record["media"]["images"][0]["alt"], "a spark screenshot");
        assert_eq!(record["media"]["images"][0]["image"]["$type"], "blob");
        assert_eq!(
            record["media"]["images"][0]["aspectRatio"]["$type"],
            "so.sprk.media.defs#aspectRatio"
        );
        assert_eq!(record["media"]["images"][0]["aspectRatio"]["width"], 2560);
        assert_eq!(record["media"]["images"][0]["aspectRatio"]["height"], 1440);
        assert!(record["createdAt"].as_str().is_some());
    }

    #[test]
    fn post_image_to_grain_writes_linked_photo_gallery_and_item_records() {
        let pds = StubPds::start(false);
        let dir = temp_dir("post-image-grain");
        let mut config = test_config(pds.url.clone());
        config.image_post_target = ImagePostTarget::Grain;
        write_config(&dir, &config);
        let png = tiny_png();
        let shot = dir.join("grain.png");
        std::fs::write(&shot, &png).unwrap();

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        command_tx
            .send(Command::PostImage {
                path: shot.display().to_string(),
                alt_text: "a grain screenshot".into(),
                text: Some("grain title".into()),
                automatic: false,
            })
            .unwrap();
        let gallery_uri = match wait_for(&event_rx, |e| matches!(e, Event::Posted { .. })) {
            Event::Posted { uri } => uri,
            other => panic!("expected Posted, got {other:?}"),
        };
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let creates: Vec<_> = pds
            .requests()
            .into_iter()
            .filter(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .collect();
        assert_eq!(creates.len(), 3, "Grain writes a photo, gallery and item");
        let bodies: Vec<serde_json::Value> = creates
            .iter()
            .map(|request| serde_json::from_str(&request.body).unwrap())
            .collect();
        let collections: Vec<_> = bodies
            .iter()
            .map(|body| body["collection"].as_str().unwrap())
            .collect();
        assert_eq!(
            collections,
            vec![
                "social.grain.photo",
                "social.grain.gallery",
                "social.grain.gallery.item"
            ]
        );
        let rkeys: Vec<_> = bodies
            .iter()
            .map(|body| body["rkey"].as_str().unwrap())
            .collect();
        assert!(rkeys.iter().all(|key| key.len() == 13));
        assert!(rkeys.windows(2).all(|pair| pair[0] < pair[1]));
        let photo_uri = format!("at://did:plc:stubuser/social.grain.photo/{}", rkeys[0]);
        let expected_gallery_uri =
            format!("at://did:plc:stubuser/social.grain.gallery/{}", rkeys[1]);
        assert_eq!(gallery_uri, expected_gallery_uri);

        let photo = &bodies[0]["record"];
        assert_eq!(photo["$type"], "social.grain.photo");
        assert_eq!(photo["photo"]["$type"], "blob");
        assert_eq!(photo["alt"], "a grain screenshot");
        assert_eq!(photo["aspectRatio"]["width"], 2560);
        assert_eq!(photo["aspectRatio"]["height"], 1440);
        let created_at = photo["createdAt"].as_str().unwrap();

        let gallery = &bodies[1]["record"];
        assert_eq!(gallery["$type"], "social.grain.gallery");
        assert_eq!(gallery["title"], "grain title");
        assert_eq!(gallery["createdAt"], created_at);

        let item = &bodies[2]["record"];
        assert_eq!(item["$type"], "social.grain.gallery.item");
        assert_eq!(item["gallery"], gallery_uri);
        assert_eq!(item["item"], photo_uri);
        assert_eq!(item["position"], 0);
        assert_eq!(item["createdAt"], created_at);
    }

    #[test]
    fn grain_rejects_a_non_png_image_before_uploading() {
        let pds = StubPds::start(false);
        let dir = temp_dir("post-image-grain-jpeg");
        let mut config = test_config(pds.url.clone());
        config.image_post_target = ImagePostTarget::Grain;
        write_config(&dir, &config);
        let shot = dir.join("grain.jpg");
        std::fs::write(&shot, b"\xff\xd8\xff\xe0jpeg bytes").unwrap();

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        command_tx
            .send(Command::PostImage {
                path: shot.display().to_string(),
                alt_text: "not a png".into(),
                text: None,
                automatic: false,
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("Grain requires a PNG"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(
            !pds.requests()
                .iter()
                .any(|r| r.path == "/xrpc/com.atproto.repo.uploadBlob"),
            "nothing was uploaded for the rejected image"
        );
    }

    #[test]
    fn post_image_rejects_missing_and_non_image_files_without_uploading() {
        let pds = StubPds::start(false);
        let dir = temp_dir("post-image-bad");
        write_config(&dir, &test_config(pds.url.clone()));
        let not_image = dir.join("notes.txt");
        std::fs::write(&not_image, b"just text").unwrap();

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });

        command_tx
            .send(Command::PostImage {
                path: dir.join("missing.png").display().to_string(),
                alt_text: "x".into(),
                text: None,
                automatic: false,
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => assert!(message.contains("could not read")),
            other => panic!("expected Failed, got {other:?}"),
        }
        command_tx
            .send(Command::PostImage {
                path: not_image.display().to_string(),
                alt_text: "x".into(),
                text: None,
                automatic: false,
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => assert!(message.contains("not a PNG, JPEG, GIF or WebP")),
            other => panic!("expected Failed, got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        assert!(
            !pds.requests()
                .iter()
                .any(|r| r.path == "/xrpc/com.atproto.repo.uploadBlob"),
            "nothing was uploaded for the rejected files"
        );
    }

    #[test]
    fn notifications_poll_dedupes_with_the_persisted_cursor() {
        let pds = StubPds::start(false);
        let dir = temp_dir("notifications");
        let mut config = test_config(pds.url.clone());
        config.poll_interval_secs = 3600; // only the first (immediate) tick fires
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });

        // The timer's first tick polls right after login: two new items.
        match wait_for(
            &event_rx,
            |e| matches!(e, Event::Notifications { items } if items.len() == 2),
        ) {
            Event::Notifications { items } => {
                assert_eq!(items[0].author_handle, "alice.test");
                assert_eq!(items[0].reason, "like");
                assert_eq!(items[1].author_handle, "bob.test");
                assert_eq!(items[1].reason, "reply");
                assert_eq!(items[1].text_snippet, "nice post!");
            }
            other => panic!("expected Notifications(2), got {other:?}"),
        }

        // An explicit refresh now sees nothing new (the cursor advanced).
        command_tx.send(Command::RefreshNotifications).unwrap();
        match wait_for(
            &event_rx,
            |e| matches!(e, Event::Notifications { items } if items.is_empty()),
        ) {
            Event::Notifications { items } => assert!(items.is_empty()),
            other => panic!("expected Notifications(0), got {other:?}"),
        }

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        // The cursor was persisted, at the newest notification's timestamp.
        let raw = std::fs::read_to_string(dir.join(CURSOR_FILE)).unwrap();
        let cursor: notifications::SeenCursor = serde_json::from_str(&raw).unwrap();
        assert_eq!(cursor.seen_at.as_deref(), Some("2026-11-12T11:00:00.000Z"));
    }

    #[test]
    fn post_chat_writes_an_atpcraft_chat_record_keyed_by_a_tid() {
        let pds = StubPds::start(false);
        let dir = temp_dir("post-chat");
        let mut config = test_config(pds.url.clone());
        config.post_chat_messages = true;
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });

        command_tx
            .send(Command::PostChat {
                message: "hello from in-game chat".into(),
                automatic: true,
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Posted { .. })) {
            Event::Posted { uri } => {
                // The stub now answers createRecord with the real
                // collection/rkey, so the chat record's URI carries its TID.
                assert!(
                    uri.starts_with("at://did:plc:stubuser/at.atpcraft.player.chat/"),
                    "{uri}"
                );
            }
            other => panic!("expected Posted, got {other:?}"),
        }

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let requests = pds.requests();
        let create_record = requests
            .iter()
            .find(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .expect("createRecord was called");
        assert!(create_record.authorized);
        let body: serde_json::Value = serde_json::from_str(&create_record.body).unwrap();
        assert_eq!(body["collection"], "at.atpcraft.player.chat");
        assert_eq!(body["repo"], "did:plc:stubuser");
        // The rkey is a 13-char sortable TID.
        let rkey = body["rkey"].as_str().expect("rkey was sent");
        assert_eq!(rkey.len(), 13);
        assert!(crate::tid::decode(rkey).is_some());
        // The record carries the atpcraft $type and the configured server id.
        assert_eq!(body["record"]["$type"], "at.atpcraft.player.chat");
        assert_eq!(body["record"]["message"], "hello from in-game chat");
        assert_eq!(body["record"]["server"], "test-server");
        assert!(body["record"]["sentAt"].is_string());
    }

    #[test]
    fn post_chat_uses_the_signing_key_id_when_no_override_is_configured() {
        let pds = StubPds::start(false);
        let dir = temp_dir("post-chat-key-id");
        let mut config = test_config(pds.url.clone());
        config.post_chat_messages = true;
        config.chat_server_id = String::new();
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });

        command_tx
            .send(Command::PostChat {
                message: "chat with the server key".into(),
                automatic: false,
            })
            .unwrap();
        let _ = wait_for(&event_rx, |e| matches!(e, Event::Posted { .. }));
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let key_file: signing::SigningKeyFile =
            serde_json::from_str(&std::fs::read_to_string(dir.join(SIGNING_KEY_FILE)).unwrap())
                .unwrap();
        let requests = pds.requests();
        let create_record = requests
            .iter()
            .find(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .expect("createRecord was called");
        let body: serde_json::Value = serde_json::from_str(&create_record.body).unwrap();
        assert_eq!(body["record"]["server"], key_file.key_id);
    }

    #[test]
    fn automatic_chat_is_skipped_unless_enabled_but_the_command_always_posts() {
        let pds = StubPds::start(false);
        let dir = temp_dir("post-chat-flag");
        let mut config = test_config(pds.url.clone());
        config.post_chat_messages = false; // the default: off
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });

        // An automatic (chat-hook) message with the flag off: no network call.
        command_tx
            .send(Command::PostChat {
                message: "should not be published".into(),
                automatic: true,
            })
            .unwrap();
        // The explicit command always publishes, even with the flag off.
        command_tx
            .send(Command::PostChat {
                message: "explicitly published".into(),
                automatic: false,
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Posted { .. })) {
            Event::Posted { uri } => assert!(!uri.is_empty()),
            other => panic!("expected Posted, got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        // Exactly one createRecord went out, and it carried the explicit text.
        let requests = pds.requests();
        let create_records: Vec<_> = requests
            .iter()
            .filter(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .collect();
        assert_eq!(create_records.len(), 1, "only the explicit post went out");
        let body: serde_json::Value = serde_json::from_str(&create_records[0].body).unwrap();
        assert_eq!(body["record"]["message"], "explicitly published");
    }

    fn player_data_test_summary() -> records::SnapshotSummary {
        records::SnapshotSummary {
            username: "Steve".into(),
            dimension: "minecraft:overworld".into(),
            position: records::Position { x: 1, y: 64, z: -2 },
            health: "20".into(),
            food: 20,
            xp_level: 0,
            game_mode: "survival".into(),
            team: None,
            scores: None,
        }
    }

    #[test]
    fn automatic_player_data_is_a_no_op_until_sync_is_enabled() {
        let pds = StubPds::start(false);
        let dir = temp_dir("player-data-automatic-off");
        // The default is off: hook-originated capture/restore must be silent.
        write_config(&dir, &test_config(pds.url.clone()));

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });

        command_tx
            .send(Command::PostPlayerData {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Steve".into(),
                summary: player_data_test_summary(),
                aspects: vec![PlayerAspect {
                    name: "stats".into(),
                    data: "e30=".into(),
                }],
                automatic: true,
            })
            .unwrap();
        command_tx
            .send(Command::FetchPlayerData {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Steve".into(),
                automatic: true,
            })
            .unwrap();
        // A deterministic event acts as a barrier: everything the two gated
        // commands might have emitted must arrive before it.
        command_tx.send(Command::ServerAccountStatus).unwrap();
        let mut seen = Vec::new();
        loop {
            let event = wait_for(&event_rx, |_| true);
            let done = matches!(event, Event::ServerAccount { .. });
            seen.push(event);
            if done {
                break;
            }
        }
        assert!(
            !seen
                .iter()
                .any(|event| matches!(event, Event::Failed { .. })),
            "automatic commands must not fail loudly: {seen:?}"
        );
        assert!(
            !seen.iter().any(|event| matches!(
                event,
                Event::Status(message) if message.contains("player data")
            )),
            "automatic commands must not emit status: {seen:?}"
        );
        assert!(
            !seen
                .iter()
                .any(|event| matches!(event, Event::PlayerDataRestore { .. })),
            "automatic restore must not emit a restore: {seen:?}"
        );
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let requests = pds.requests();
        assert!(
            !requests.iter().any(|r| {
                r.path == "/xrpc/com.atproto.repo.uploadBlob"
                    || r.path == "/xrpc/com.atproto.repo.putRecord"
            }),
            "no snapshot may be published while automatic sync is off"
        );
    }

    #[test]
    fn automatic_player_data_runs_when_sync_is_enabled() {
        let pds = StubPds::start(false);
        let dir = temp_dir("player-data-automatic-on");
        let mut config = test_config(pds.url.clone());
        config.player_data_sync_enabled = true;
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });

        // With the gate open both commands reach the worker's normal path. The
        // test config has no link map, so each reports its link error instead
        // of being silently dropped — proving the flag actually let it through.
        command_tx
            .send(Command::PostPlayerData {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Steve".into(),
                summary: player_data_test_summary(),
                aspects: vec![PlayerAspect {
                    name: "stats".into(),
                    data: "e30=".into(),
                }],
                automatic: true,
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("server_api_url"), "{message}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        command_tx
            .send(Command::FetchPlayerData {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Steve".into(),
                automatic: true,
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("server_api_url"), "{message}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn notifications_fall_back_when_the_pds_rejects_seen_at() {
        // Some third-party PDSs answer 400 to the seenAt hint; the worker
        // retries without it and the persisted cursor still dedupes.
        let pds = StubPds::start_with(false, true);
        let dir = temp_dir("notifications-seenat-400");
        let mut config = test_config(pds.url.clone());
        config.poll_interval_secs = 3600; // only the first (immediate) tick fires
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });

        // First poll (no cursor yet): both notifications, via the fallback.
        match wait_for(
            &event_rx,
            |e| matches!(e, Event::Notifications { items } if items.len() == 2),
        ) {
            Event::Notifications { items } => assert_eq!(items.len(), 2),
            other => panic!("expected Notifications(2), got {other:?}"),
        }

        // The explicit refresh sends seenAt, gets the 400, retries without it,
        // and the local cursor hides the already-seen items: no failure event.
        command_tx.send(Command::RefreshNotifications).unwrap();
        match wait_for(
            &event_rx,
            |e| matches!(e, Event::Notifications { items } if items.is_empty()),
        ) {
            Event::Notifications { items } => assert!(items.is_empty()),
            other => panic!("expected Notifications(0), got {other:?}"),
        }

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        // The stub did see a seenAt request (which it rejected) and then a
        // retry without it.
        let polls: Vec<_> = pds
            .requests()
            .iter()
            .filter(|r| {
                r.path
                    .starts_with("/xrpc/app.bsky.notification.listNotifications")
            })
            .map(|r| r.path.clone())
            .collect();
        assert!(
            polls.iter().any(|p| p.contains("seenAt=")),
            "the seenAt hint was sent: {polls:?}"
        );
        assert!(
            polls.iter().any(|p| !p.contains("seenAt=")),
            "and retried without it: {polls:?}"
        );
    }

    /// The summary the snapshot test posts.
    fn test_summary() -> records::SnapshotSummary {
        records::SnapshotSummary {
            username: String::new(), // the worker fills it from the identifier
            dimension: "minecraft:overworld".into(),
            position: records::Position {
                x: -25,
                y: 67,
                z: -3,
            },
            health: "20".into(),
            food: 20,
            xp_level: 0,
            game_mode: "survival".into(),
            team: None,
            scores: None,
        }
    }

    #[test]
    fn post_snapshot_writes_a_signed_atpcraft_record_and_advances_the_version() {
        let pds = StubPds::start(false);
        let dir = temp_dir("post-snapshot");
        write_config(&dir, &test_config(pds.url.clone()));

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });

        // Two snapshots: versions 1 and 2, same key id as rkey.
        for expected_version in [1, 2] {
            command_tx
                .send(Command::PostSnapshot {
                    summary: test_summary(),
                })
                .unwrap();
            match wait_for(&event_rx, |e| matches!(e, Event::Posted { .. })) {
                Event::Posted { uri } => assert!(!uri.is_empty()),
                other => panic!("expected Posted, got {other:?}"),
            }
            let requests = pds.requests();
            let create_record = requests
                .iter()
                .rev()
                .find(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
                .expect("createRecord was called");
            let body: serde_json::Value = serde_json::from_str(&create_record.body).unwrap();
            assert_eq!(body["collection"], "at.atpcraft.player.snapshot");
            assert_eq!(body["record"]["$type"], "at.atpcraft.player.snapshot");
            assert_eq!(body["record"]["version"], expected_version);
            // The username defaulted to the configured identifier.
            assert_eq!(body["record"]["summary"]["username"], "stub.test");
            // rkey == endorsements[0].server == the persisted key id.
            let rkey = body["rkey"].as_str().unwrap();
            assert_eq!(rkey.len(), 16);
            let endorsement = &body["record"]["endorsements"][0];
            assert_eq!(endorsement["server"], rkey);
            assert_eq!(endorsement["alg"], "ed25519");
            let sig = base64::Engine::decode(
                &base64::engine::general_purpose::STANDARD_NO_PAD,
                endorsement["sig"]["$bytes"].as_str().unwrap(),
            )
            .unwrap();
            assert_eq!(sig.len(), 64, "an Ed25519 signature is 64 bytes");

            // The signature verifies against the persisted public key over the
            // canonical payload rebuilt from the record itself.
            let key_file: signing::SigningKeyFile =
                serde_json::from_str(&std::fs::read_to_string(dir.join(SIGNING_KEY_FILE)).unwrap())
                    .unwrap();
            assert_eq!(key_file.key_id, rkey);
            let key = signing::from_key_file(&key_file).unwrap();
            let payload = records::SnapshotRecord {
                version: body["record"]["version"].as_i64().unwrap(),
                issued_at: body["record"]["issuedAt"]
                    .as_str()
                    .unwrap()
                    .parse()
                    .unwrap(),
                summary: serde_json::from_value(body["record"]["summary"].clone()).unwrap(),
                aspects: vec![],
                endorsements: vec![],
            };
            // A verifier rebuilds the canonical payload from the record and
            // checks the signature against the persisted public key.
            let signable = payload.signable_payload("did:plc:stubuser", rkey);
            signing::verify_b64(
                &key.verifying_key(),
                &signable,
                endorsement["sig"]["$bytes"].as_str().unwrap(),
            )
            .unwrap();
        }

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        // The version persisted for the next run.
        let state: SnapshotState =
            serde_json::from_str(&std::fs::read_to_string(dir.join(SNAPSHOT_STATE_FILE)).unwrap())
                .unwrap();
        assert_eq!(state.version, 2);
    }

    #[test]
    fn post_skin_uploads_the_blob_and_upserts_an_endorsed_record() {
        let pds = StubPds::start(false);
        let dir = temp_dir("post-skin");
        write_config(&dir, &test_config(pds.url.clone()));
        let skin = dir.join("skin.png");
        std::fs::write(&skin, tiny_png()).unwrap();

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        command_tx
            .send(Command::PostSkin {
                skin_path: Some(skin.display().to_string()),
                cape_path: None,
                model: "slim".into(),
            })
            .unwrap();
        let rkey = match wait_for(&event_rx, |e| matches!(e, Event::Posted { .. })) {
            Event::Posted { uri } => {
                let rkey = uri.rsplit('/').next().unwrap().to_string();
                assert!(
                    uri.starts_with("at://did:plc:stubuser/at.atpcraft.player.skin/"),
                    "{uri}"
                );
                rkey
            }
            other => panic!("expected Posted, got {other:?}"),
        };
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        // The rkey is the persisted signing key's id.
        let key_file: signing::SigningKeyFile =
            serde_json::from_str(&std::fs::read_to_string(dir.join(SIGNING_KEY_FILE)).unwrap())
                .unwrap();
        assert_eq!(rkey, key_file.key_id);

        let requests = pds.requests();
        let upload = requests
            .iter()
            .find(|r| r.path == "/xrpc/com.atproto.repo.uploadBlob")
            .expect("the skin PNG was uploaded as a blob");
        assert_eq!(upload.body_bytes, tiny_png());
        let get = requests
            .iter()
            .find(|r| r.path.starts_with("/xrpc/com.atproto.repo.getRecord"))
            .expect("the existing record was fetched to keep foreign endorsements");
        assert!(get.path.contains("collection=at.atpcraft.player.skin"));
        assert!(get.path.contains(&format!("rkey={rkey}")));
        let put = requests
            .iter()
            .find(|r| r.path == "/xrpc/com.atproto.repo.putRecord")
            .expect("putRecord upserted the skin record");
        let body: serde_json::Value = serde_json::from_str(&put.body).unwrap();
        assert_eq!(body["collection"], "at.atpcraft.player.skin");
        assert_eq!(body["rkey"], rkey);
        assert_eq!(body["validate"], false);
        let record = &body["record"];
        assert_eq!(record["$type"], "at.atpcraft.player.skin");
        assert_eq!(record["model"], "slim");
        assert_eq!(record["skin"]["$type"], "blob");
        assert_eq!(record["skin"]["mimeType"], "image/png");
        assert!(record.get("cape").is_none(), "no cape was sent");
        assert_eq!(record["endorsements"].as_array().unwrap().len(), 1);
        assert_eq!(record["endorsements"][0]["server"], rkey);
        assert_eq!(record["endorsements"][0]["alg"], "ed25519");

        // The endorsement verifies against the persisted key over the
        // canonical payload (atpcraft's signablePayload shape).
        let key = signing::from_key_file(&key_file).unwrap();
        let stored: records::SkinRecord = serde_json::from_value(record.clone()).unwrap();
        let payload = stored.signable_payload("did:plc:stubuser", &rkey);
        signing::verify_b64(
            &key.verifying_key(),
            &payload,
            record["endorsements"][0]["sig"]["$bytes"].as_str().unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn profile_field_write_preserves_the_record_and_can_clear() {
        let pds = StubPds::start(false);
        pds.seed_record(
            profiles::PROFILE_COLLECTION,
            profiles::PROFILE_RKEY,
            serde_json::json!({
                "$type": profiles::PROFILE_COLLECTION,
                "displayName": "ewan",
                "pronouns": "he/him",
                "avatar": {
                    "$type": "blob",
                    "ref": {"$link": "bafyavatar"},
                    "mimeType": "image/png",
                    "size": 3
                },
                "createdAt": "2025-01-01T00:00:00.000Z"
            }),
        );
        let dir = temp_dir("profile-field");
        write_config(&dir, &test_config(pds.url.clone()));
        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });

        command_tx
            .send(Command::SetProfileField {
                field: "pronouns".into(),
                value: "they/them".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::ProfileUpdated { .. })) {
            Event::ProfileUpdated { field, uri } => {
                assert_eq!(field, "pronouns");
                assert!(uri.ends_with("/app.bsky.actor.profile/self"), "{uri}");
            }
            other => panic!("expected ProfileUpdated, got {other:?}"),
        }

        command_tx
            .send(Command::SetProfileField {
                field: "pronouns".into(),
                value: String::new(),
            })
            .unwrap();
        let _ = wait_for(&event_rx, |e| matches!(e, Event::ProfileUpdated { .. }));
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let puts: Vec<_> = pds
            .requests()
            .into_iter()
            .filter(|request| request.path == "/xrpc/com.atproto.repo.putRecord")
            .collect();
        assert_eq!(
            puts.len(),
            2,
            "one write for the update and one for the clear"
        );
        let first: serde_json::Value = serde_json::from_str(&puts[0].body).unwrap();
        assert_eq!(first["validate"], true);
        assert_eq!(first["record"]["pronouns"], "they/them");
        assert_eq!(first["record"]["displayName"], "ewan");
        assert_eq!(first["record"]["avatar"]["mimeType"], "image/png");
        assert_eq!(first["record"]["createdAt"], "2025-01-01T00:00:00.000Z");
        let second: serde_json::Value = serde_json::from_str(&puts[1].body).unwrap();
        assert!(second["record"].get("pronouns").is_none());
        assert_eq!(second["record"]["displayName"], "ewan");
        assert_eq!(second["record"]["avatar"]["$type"], "blob");
    }

    #[test]
    fn profile_image_write_uploads_and_preserves_the_record() {
        let pds = StubPds::start(false);
        pds.seed_record(
            profiles::PROFILE_COLLECTION,
            profiles::PROFILE_RKEY,
            serde_json::json!({
                "$type": profiles::PROFILE_COLLECTION,
                "displayName": "ewan",
                "pronouns": "he/him",
                "avatar": {
                    "$type": "blob",
                    "ref": {"$link": "bafyoldavatar"},
                    "mimeType": "image/png",
                    "size": 3
                },
                "banner": {
                    "$type": "blob",
                    "ref": {"$link": "bafyoldbanner"},
                    "mimeType": "image/png",
                    "size": 4
                },
                "pinnedPost": {"uri": "at://did:plc:stubuser/app.bsky.feed.post/1"},
                "createdAt": "2025-01-01T00:00:00.000Z"
            }),
        );
        let dir = temp_dir("profile-image");
        write_config(&dir, &test_config(pds.url.clone()));
        let avatar_path = dir.join("avatar.png");
        let avatar = tiny_png();
        std::fs::write(&avatar_path, &avatar).unwrap();
        let banner_path = dir.join("banner.png");
        let mut banner = tiny_png();
        banner.push(1);
        std::fs::write(&banner_path, &banner).unwrap();

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });

        command_tx
            .send(Command::SetProfileImage {
                field: "avatar".into(),
                path: avatar_path.display().to_string(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::ProfileUpdated { .. })) {
            Event::ProfileUpdated { field, uri } => {
                assert_eq!(field, "avatar");
                assert!(uri.ends_with("/app.bsky.actor.profile/self"), "{uri}");
            }
            other => panic!("expected ProfileUpdated, got {other:?}"),
        }

        command_tx
            .send(Command::SetProfileImage {
                field: "banner".into(),
                path: banner_path.display().to_string(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::ProfileUpdated { .. })) {
            Event::ProfileUpdated { field, .. } => assert_eq!(field, "banner"),
            other => panic!("expected ProfileUpdated, got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let uploads: Vec<_> = pds
            .requests()
            .into_iter()
            .filter(|request| request.path == "/xrpc/com.atproto.repo.uploadBlob")
            .collect();
        assert_eq!(uploads.len(), 2, "one upload for each image");
        assert_eq!(uploads[0].body_bytes, avatar);
        assert_eq!(uploads[1].body_bytes, banner);

        let puts: Vec<_> = pds
            .requests()
            .into_iter()
            .filter(|request| request.path == "/xrpc/com.atproto.repo.putRecord")
            .collect();
        assert_eq!(puts.len(), 2);
        let first: serde_json::Value = serde_json::from_str(&puts[0].body).unwrap();
        assert_eq!(first["validate"], true);
        assert_eq!(first["record"]["displayName"], "ewan");
        assert_eq!(first["record"]["pronouns"], "he/him");
        assert_eq!(first["record"]["avatar"]["$type"], "blob");
        assert_eq!(first["record"]["avatar"]["mimeType"], "image/png");
        assert_eq!(first["record"]["avatar"]["size"], avatar.len());
        assert_eq!(first["record"]["banner"]["ref"]["$link"], "bafyoldbanner");
        assert_eq!(
            first["record"]["pinnedPost"]["uri"],
            "at://did:plc:stubuser/app.bsky.feed.post/1"
        );
        assert_eq!(first["record"]["createdAt"], "2025-01-01T00:00:00.000Z");
        let first_avatar = first["record"]["avatar"]["ref"]["$link"].clone();

        let second: serde_json::Value = serde_json::from_str(&puts[1].body).unwrap();
        assert_eq!(second["validate"], true);
        assert_eq!(second["record"]["displayName"], "ewan");
        assert_eq!(second["record"]["avatar"]["ref"]["$link"], first_avatar);
        assert_eq!(second["record"]["banner"]["$type"], "blob");
        assert_eq!(second["record"]["banner"]["mimeType"], "image/png");
        assert_eq!(second["record"]["banner"]["size"], banner.len());
        assert_eq!(second["record"]["createdAt"], "2025-01-01T00:00:00.000Z");
    }

    #[test]
    fn post_skin_keeps_foreign_endorsements_on_republish() {
        let pds = StubPds::start(false);
        let dir = temp_dir("post-skin-foreign");
        write_config(&dir, &test_config(pds.url.clone()));
        let skin = dir.join("skin.png");
        std::fs::write(&skin, tiny_png()).unwrap();

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        command_tx
            .send(Command::PostSkin {
                skin_path: Some(skin.display().to_string()),
                cape_path: None,
                model: "default".into(),
            })
            .unwrap();
        let _ = wait_for(&event_rx, |e| matches!(e, Event::Posted { .. }));

        // Another "server" endorses the same record on the PDS.
        let key_file: signing::SigningKeyFile =
            serde_json::from_str(&std::fs::read_to_string(dir.join(SIGNING_KEY_FILE)).unwrap())
                .unwrap();
        let store_key = format!("at.atpcraft.player.skin/{}", key_file.key_id);
        {
            let mut records = pds.records.lock().unwrap();
            let mut record: serde_json::Value = serde_json::from_str(&records[&store_key]).unwrap();
            record["endorsements"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "server": "foreignserverkey1",
                    "alg": "ed25519",
                    "sig": {"$bytes": "Zm9yZWlnbg"}
                }));
            records.insert(store_key.clone(), record.to_string());
        }

        // Re-publish: the foreign endorsement survives, ours is replaced.
        command_tx
            .send(Command::PostSkin {
                skin_path: Some(skin.display().to_string()),
                cape_path: None,
                model: "default".into(),
            })
            .unwrap();
        let _ = wait_for(&event_rx, |e| matches!(e, Event::Posted { .. }));
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let stored = pds
            .stored_records()
            .into_iter()
            .find(|(k, _)| k == &store_key)
            .map(|(_, v)| v)
            .unwrap();
        let record: serde_json::Value = serde_json::from_str(&stored).unwrap();
        let servers: Vec<&str> = record["endorsements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["server"].as_str().unwrap())
            .collect();
        assert!(servers.contains(&"foreignserverkey1"), "{servers:?}");
        assert_eq!(
            servers.iter().filter(|s| **s == key_file.key_id).count(),
            1,
            "the local endorsement was replaced, not duplicated: {servers:?}"
        );
    }

    #[test]
    fn post_skin_rejects_non_png_and_missing_paths_without_uploading() {
        let pds = StubPds::start(false);
        let dir = temp_dir("post-skin-bad");
        write_config(&dir, &test_config(pds.url.clone()));
        let not_png = dir.join("notes.txt");
        std::fs::write(&not_png, b"just text").unwrap();

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        // No path argument and nothing configured: refused before any I/O.
        command_tx
            .send(Command::PostSkin {
                skin_path: None,
                cape_path: None,
                model: "default".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => assert!(message.contains("no skin file"), "{message}"),
            other => panic!("expected Failed, got {other:?}"),
        }
        // A non-PNG file is refused too.
        command_tx
            .send(Command::PostSkin {
                skin_path: Some(not_png.display().to_string()),
                cape_path: None,
                model: "default".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => assert!(message.contains("not a PNG"), "{message}"),
            other => panic!("expected Failed, got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        assert!(
            !pds.requests()
                .iter()
                .any(|r| r.path == "/xrpc/com.atproto.repo.uploadBlob"),
            "nothing was uploaded"
        );
    }

    #[test]
    fn post_server_profile_upserts_the_descriptor_at_self() {
        let pds = StubPds::start(false);
        let dir = temp_dir("server-profile");
        let mut config = test_config(pds.url.clone());
        config.server_name = "Test Server".into();
        config.server_address = "play.example.com:25565".into();
        config.server_capabilities =
            vec!["skin-sync".into(), "join-gate".into(), "skin-sync".into()];
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        command_tx.send(Command::PostServerProfile).unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Posted { .. })) {
            Event::Posted { uri } => {
                assert_eq!(uri, "at://did:plc:stubuser/at.atpcraft.server.profile/self");
            }
            other => panic!("expected Posted, got {other:?}"),
        }
        // Re-publish: createdAt is preserved, updatedAt moves on.
        command_tx.send(Command::PostServerProfile).unwrap();
        let _ = wait_for(&event_rx, |e| matches!(e, Event::Posted { .. }));
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let key_file: signing::SigningKeyFile =
            serde_json::from_str(&std::fs::read_to_string(dir.join(SIGNING_KEY_FILE)).unwrap())
                .unwrap();
        let requests = pds.requests();
        assert!(
            requests
                .iter()
                .any(|r| r.path.starts_with("/xrpc/com.atproto.repo.getRecord")
                    && r.path.contains("collection=at.atpcraft.server.profile")
                    && r.path.contains("rkey=self")),
            "the existing profile was fetched to preserve createdAt"
        );
        let puts: Vec<&Captured> = requests
            .iter()
            .filter(|r| r.path == "/xrpc/com.atproto.repo.putRecord")
            .collect();
        assert_eq!(puts.len(), 2, "two publishes = two upserts");
        let body: serde_json::Value = serde_json::from_str(&puts[1].body).unwrap();
        assert_eq!(body["collection"], "at.atpcraft.server.profile");
        assert_eq!(body["rkey"], "self");
        assert_eq!(body["validate"], false);
        let record = &body["record"];
        assert_eq!(record["$type"], "at.atpcraft.server.profile");
        assert_eq!(record["name"], "Test Server");
        assert_eq!(record["address"], "play.example.com:25565");
        assert_eq!(record["minecraftVersion"], "26.3");
        assert!(
            record["atpcraftVersion"]
                .as_str()
                .unwrap()
                .starts_with("atmospheric-horizon "),
            "{}",
            record["atpcraftVersion"]
        );
        // capabilities sorted + deduped (the lexicon requires it)
        assert_eq!(record["capabilities"][0], "join-gate");
        assert_eq!(record["capabilities"][1], "skin-sync");
        assert_eq!(record["capabilities"].as_array().unwrap().len(), 2);
        // signingKey block matches the persisted key
        assert_eq!(record["signingKey"]["keyId"], key_file.key_id);
        assert_eq!(record["signingKey"]["alg"], "ed25519");
        let key = signing::from_key_file(&key_file).unwrap();
        assert_eq!(
            record["signingKey"]["publicKey"].as_str().unwrap(),
            signing::public_key_spki_b64(&key.verifying_key())
        );
        // operator block
        assert_eq!(record["operator"]["did"], "did:plc:stubuser");
        assert_eq!(record["operator"]["handle"], "stub.test");
        // no per-record signature (repo-authenticated), createdAt preserved
        assert!(record.get("sig").is_none() && record.get("endorsements").is_none());
        let first: serde_json::Value = serde_json::from_str(
            &serde_json::from_str::<serde_json::Value>(&puts[0].body).unwrap()["record"]
                .to_string(),
        )
        .unwrap();
        assert_eq!(
            record["createdAt"].as_str().unwrap(),
            first["createdAt"].as_str().unwrap(),
            "createdAt survives re-publish"
        );
        assert!(!record["updatedAt"].as_str().unwrap().is_empty());
    }

    #[test]
    fn fetch_list_paginates_the_appview_and_reports_members() {
        let pds = StubPds::start(false);
        let dir = temp_dir("fetch-list");
        let mut config = test_config(pds.url.clone());
        config.appview_url = pds.url.clone(); // the stub doubles as the AppView
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        command_tx
            .send(Command::FetchList {
                reference: "at://did:plc:owner/app.bsky.graph.list/3abc".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::ListMembers { .. })) {
            Event::ListMembers { list, members } => {
                assert_eq!(list, "at://did:plc:owner/app.bsky.graph.list/3abc");
                assert_eq!(
                    members,
                    vec![
                        "did:plc:alice".to_string(),
                        "did:plc:bob".to_string(),
                        "did:plc:carol".to_string()
                    ]
                );
            }
            other => panic!("expected ListMembers, got {other:?}"),
        }
        // A fresh cache hit reuses the members without another request.
        command_tx
            .send(Command::FetchList {
                reference: "at://did:plc:owner/app.bsky.graph.list/3abc".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::ListMembers { .. })) {
            Event::ListMembers { members, .. } => assert_eq!(members.len(), 3),
            other => panic!("expected the cached ListMembers, got {other:?}"),
        }
        // A bad reference fails without any HTTP call.
        command_tx
            .send(Command::FetchList {
                reference: "https://example.com/nope".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("not a list reference"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let hits = pds
            .requests()
            .into_iter()
            .filter(|r| r.path.starts_with("/xrpc/app.bsky.graph.getList"))
            .collect::<Vec<_>>();
        assert_eq!(hits.len(), 2, "two pages fetched: {hits:?}");
        assert!(hits[0].path.contains("limit=100"));
        assert!(hits[1].path.contains("cursor=c2"));
    }

    #[test]
    fn check_gate_decides_membership_and_fails_closed() {
        let pds = StubPds::start(false);
        let dir = temp_dir("check-gate");
        let mut config = test_config(pds.url.clone());
        config.appview_url = pds.url.clone(); // the stub doubles as the AppView
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) =
            spawn_worker_with_resolver(dir.clone(), stub_resolver(&pds.url));
        // did:plc:alice is on the stub list (two pages: alice, bob, carol).
        command_tx
            .send(Command::CheckGate {
                list: "at://did:plc:owner/app.bsky.graph.list/3abc".into(),
                subject: "did:plc:alice".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::GateDecision { .. })) {
            Event::GateDecision {
                list,
                subject,
                allowed,
            } => {
                assert_eq!(list, "at://did:plc:owner/app.bsky.graph.list/3abc");
                assert_eq!(subject, "did:plc:alice");
                assert!(allowed);
            }
            other => panic!("expected GateDecision, got {other:?}"),
        }
        let get_list_hits = |pds: &StubPds| {
            pds.requests()
                .iter()
                .filter(|r| r.path.starts_with("/xrpc/app.bsky.graph.getList"))
                .count()
        };
        assert_eq!(get_list_hits(&pds), 2, "the first read fetched two pages");

        // A fresh cache miss refreshes once before the final reject, matching
        // atpcraft's `isMember`.
        command_tx
            .send(Command::CheckGate {
                list: "at://did:plc:owner/app.bsky.graph.list/3abc".into(),
                subject: "did:plc:mallory".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::GateDecision { .. })) {
            Event::GateDecision { allowed, .. } => assert!(!allowed),
            other => panic!("expected GateDecision, got {other:?}"),
        }
        assert_eq!(get_list_hits(&pds), 4, "the fresh miss refreshed two pages");

        // A bsky.app URL list (handle owner resolves via the stub to
        // did:plc:stubuser) and a handle subject (also did:plc:stubuser,
        // which is not on the list) → denied.
        command_tx
            .send(Command::CheckGate {
                list: "https://bsky.app/profile/owner.test/lists/3abc".into(),
                subject: "stub.test".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::GateDecision { .. })) {
            Event::GateDecision {
                list,
                subject,
                allowed,
            } => {
                assert_eq!(
                    list, "at://did:plc:stubuser/app.bsky.graph.list/3abc",
                    "the URL's handle owner was resolved"
                );
                assert_eq!(subject, "did:plc:stubuser");
                assert!(!allowed);
            }
            other => panic!("expected GateDecision, got {other:?}"),
        }
        assert_eq!(get_list_hits(&pds), 6, "the second list was fetched fresh");
        // The getList reads went out unauthenticated.
        assert!(
            pds.requests()
                .iter()
                .filter(|r| r.path.starts_with("/xrpc/app.bsky.graph.getList"))
                .all(|r| !r.authorized),
            "the gate read is unauthenticated"
        );

        // Fail closed: a record-URI subject or a bad list reference is an
        // error (the deny-with-reason), never a silent allow.
        command_tx
            .send(Command::CheckGate {
                list: "at://did:plc:owner/app.bsky.graph.list/3abc".into(),
                subject: "at://did:plc:alice/app.bsky.feed.post/1".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("want an account"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        command_tx
            .send(Command::CheckGate {
                list: "https://example.com/nope".into(),
                subject: "did:plc:alice".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("not a list reference"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn fetch_chat_reads_the_chat_history_unauthenticated() {
        let pds = StubPds::start(false);
        let dir = temp_dir("fetch-chat");
        write_config(&dir, &test_config(pds.url.clone()));
        // A chat record seeded directly, as if a previous session posted it.
        pds.seed_record(
            records::CHAT_COLLECTION,
            "3jub4stub0001",
            serde_json::json!({
                "$type": records::CHAT_COLLECTION,
                "sentAt": "2026-11-12T10:00:00.000Z",
                "message": "seeded earlier",
                "server": "test-server",
            }),
        );
        let (command_tx, event_rx, handle) =
            spawn_worker_with_resolver(dir.clone(), stub_resolver(&pds.url));

        // Logged out: the read is unauthenticated and finds the seeded record.
        command_tx
            .send(Command::FetchChat {
                subject: "did:plc:stubuser".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::ChatHistory { .. })) {
            Event::ChatHistory {
                subject,
                via,
                total,
                items,
            } => {
                assert_eq!(subject, "did:plc:stubuser");
                assert_eq!(via, pds.url);
                assert_eq!(total, 1);
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].message, "seeded earlier");
                assert_eq!(items[0].server, "test-server");
                assert_eq!(
                    items[0].at_uri,
                    "at://did:plc:stubuser/at.atpcraft.player.chat/3jub4stub0001"
                );
            }
            other => panic!("expected ChatHistory, got {other:?}"),
        }
        assert!(
            pds.requests()
                .iter()
                .filter(|r| r.path.starts_with("/xrpc/com.atproto.repo.listRecords"))
                .all(|r| !r.authorized),
            "the chat read is unauthenticated"
        );

        // Log in and post two chat records, then read the history back.
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        for message in ["hello", "world"] {
            command_tx
                .send(Command::PostChat {
                    message: message.into(),
                    automatic: false,
                })
                .unwrap();
            let _ = wait_for(&event_rx, |e| matches!(e, Event::Posted { .. }));
        }
        command_tx
            .send(Command::FetchChat {
                subject: "stub.test".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::ChatHistory { .. })) {
            Event::ChatHistory { total, items, .. } => {
                assert_eq!(total, 3);
                assert_eq!(items.len(), 3, "under the HUD limit all are shown");
                assert_eq!(items[0].message, "seeded earlier");
                assert_eq!(items[1].message, "hello");
                assert_eq!(items[2].message, "world", "ordered by sentAt");
                // TID rkeys order the same way as sentAt.
                assert!(items[0].rkey < items[1].rkey && items[1].rkey < items[2].rkey);
            }
            other => panic!("expected ChatHistory, got {other:?}"),
        }

        // A repo with no chat records reports zero; a record URI fails before
        // any network call.
        command_tx
            .send(Command::FetchChat {
                subject: "did:plc:empty".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::ChatHistory { .. })) {
            Event::ChatHistory { total, items, .. } => {
                assert_eq!(total, 0);
                assert!(items.is_empty());
            }
            other => panic!("expected ChatHistory, got {other:?}"),
        }
        let before = pds.non_poll_requests().len();
        command_tx
            .send(Command::FetchChat {
                subject: "at://did:plc:stubuser/app.bsky.feed.post/3abc".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("want a player account"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(
            pds.non_poll_requests().len(),
            before,
            "no HTTP call for a record URI"
        );

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn fetch_records_reads_any_collection_unauthenticated() {
        let pds = StubPds::start(false);
        let dir = temp_dir("fetch-records");
        write_config(&dir, &test_config(pds.url.clone()));
        // A record in a collection the mod does not otherwise know about.
        pds.seed_record(
            "app.bsky.feed.post",
            "3jub4stub0007",
            serde_json::json!({
                "$type": "app.bsky.feed.post",
                "text": "a generic record",
                "createdAt": "2026-11-12T10:00:00.000Z",
            }),
        );
        let (command_tx, event_rx, handle) =
            spawn_worker_with_resolver(dir.clone(), stub_resolver(&pds.url));

        // Logged out: the read is unauthenticated and finds the seeded record.
        command_tx
            .send(Command::FetchRecords {
                subject: "did:plc:stubuser".into(),
                collection: "app.bsky.feed.post".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::RecordsHistory { .. })) {
            Event::RecordsHistory {
                subject,
                via,
                collection,
                total,
                items,
            } => {
                assert_eq!(subject, "did:plc:stubuser");
                assert_eq!(via, pds.url);
                assert_eq!(collection, "app.bsky.feed.post");
                assert_eq!(total, 1);
                assert_eq!(items.len(), 1);
                assert!(items[0].contains("a generic record"), "{}", items[0]);
            }
            other => panic!("expected RecordsHistory, got {other:?}"),
        }
        assert!(
            pds.requests()
                .iter()
                .filter(|r| r.path.starts_with("/xrpc/com.atproto.repo.listRecords"))
                .all(|r| !r.authorized),
            "the generic record read is unauthenticated"
        );

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn fetch_labels_reads_view_labels_from_the_appview() {
        let pds = StubPds::start(false);
        let dir = temp_dir("fetch-labels");
        let mut config = test_config(pds.url.clone());
        config.appview_url = pds.url.clone(); // the stub doubles as the AppView
        write_config(&dir, &config);
        let resolver = crate::oauth::Resolver {
            handle_service: pds.url.clone(),
            plc_directory: pds.url.clone(),
        };
        let (command_tx, event_rx, handle) = spawn_worker_with_resolver(dir.clone(), resolver);

        // A post subject: the getPosts view carries the labels.
        command_tx
            .send(Command::FetchLabels {
                subject: "at://did:plc:stubuser/app.bsky.feed.post/3abc".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Labels { .. })) {
            Event::Labels {
                subject,
                via,
                labels,
            } => {
                assert_eq!(subject, "at://did:plc:stubuser/app.bsky.feed.post/3abc");
                assert_eq!(via, pds.url);
                assert_eq!(labels.len(), 1);
                assert_eq!(labels[0].val, "spam");
                assert!(labels[0].neg);
                assert_eq!(labels[0].src, "did:plc:labeler");
            }
            other => panic!("expected Labels, got {other:?}"),
        }

        // A handle account subject: resolveHandle first, then getProfile.
        command_tx
            .send(Command::FetchLabels {
                subject: "stub.test".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Labels { .. })) {
            Event::Labels {
                subject, labels, ..
            } => {
                assert_eq!(subject, "at://did:plc:stubuser");
                assert_eq!(labels.len(), 1);
                assert_eq!(labels[0].val, "player");
            }
            other => panic!("expected Labels, got {other:?}"),
        }

        // A list subject reads the labels off the list view (limit=1).
        command_tx
            .send(Command::FetchLabels {
                subject: "at://did:plc:owner/app.bsky.graph.list/3abc".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Labels { .. })) {
            Event::Labels { labels, .. } => {
                assert_eq!(labels.len(), 1);
                assert_eq!(labels[0].val, "curated");
            }
            other => panic!("expected Labels, got {other:?}"),
        }

        // A bad subject fails without any HTTP call.
        let before = pds.non_poll_requests().len();
        command_tx
            .send(Command::FetchLabels {
                subject: "https://example.com/nope".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("not a subject reference"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(
            pds.non_poll_requests().len(),
            before,
            "no HTTP call for a bad subject"
        );

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let hits = pds
            .requests()
            .into_iter()
            .map(|r| r.path)
            .collect::<Vec<_>>();
        assert!(
            hits.iter()
                .any(|p| p.starts_with("/xrpc/app.bsky.feed.getPosts?uris=")),
            "{hits:?}"
        );
        assert!(
            hits.iter()
                .any(|p| p == "/xrpc/com.atproto.identity.resolveHandle?handle=stub.test"),
            "{hits:?}"
        );
        assert!(
            hits.iter()
                .any(|p| p == "/xrpc/app.bsky.actor.getProfile?actor=did:plc:stubuser"),
            "{hits:?}"
        );
        assert!(
            hits.iter()
                .any(|p| p.starts_with("/xrpc/app.bsky.graph.getList?list=")
                    && p.contains("limit=1")),
            "{hits:?}"
        );
    }

    #[test]
    fn fetch_labeler_labels_resolves_the_did_doc_and_queries_the_labeler() {
        let pds = StubPds::start(false);
        let dir = temp_dir("fetch-labeler");
        write_config(&dir, &test_config(pds.url.clone()));
        let resolver = crate::oauth::Resolver {
            handle_service: pds.url.clone(),
            plc_directory: pds.url.clone(),
        };
        let (command_tx, event_rx, handle) = spawn_worker_with_resolver(dir.clone(), resolver);

        // A labeler DID with an explicit subject: DID doc → #atproto_labeler
        // endpoint → paged queryLabels.
        command_tx
            .send(Command::FetchLabelerLabels {
                labeler: "did:plc:labeler".into(),
                subject: Some("did:plc:stubuser".into()),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Labels { .. })) {
            Event::Labels {
                subject,
                via,
                labels,
            } => {
                assert_eq!(subject, "did:plc:stubuser");
                assert!(via.contains("did:plc:labeler"), "{via}");
                assert!(via.contains(&pds.url), "{via}");
                assert_eq!(labels.len(), 2);
                assert_eq!(labels[0].val, "player");
                assert_eq!(labels[1].val, "online");
            }
            other => panic!("expected Labels, got {other:?}"),
        }

        // A DID without a labeler service fails after the DID-doc read.
        command_tx
            .send(Command::FetchLabelerLabels {
                labeler: "did:plc:nolabeler".into(),
                subject: Some("did:plc:stubuser".into()),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("#atproto_labeler"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        // Logged out with no subject: fails as not logged in, before any
        // labeler HTTP call.
        let before = pds.non_poll_requests().len();
        command_tx
            .send(Command::FetchLabelerLabels {
                labeler: "did:plc:labeler".into(),
                subject: None,
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("not logged in"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(
            pds.non_poll_requests().len(),
            before,
            "no HTTP call when logged out"
        );

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let hits = pds
            .requests()
            .into_iter()
            .map(|r| r.path)
            .collect::<Vec<_>>();
        assert!(hits.iter().any(|p| p == "/did:plc:labeler"), "{hits:?}");
        assert!(hits.iter().any(|p| p == "/did:plc:nolabeler"), "{hits:?}");
        let queries: Vec<&String> = hits
            .iter()
            .filter(|p| p.starts_with("/xrpc/com.atproto.label.queryLabels"))
            .collect();
        assert_eq!(queries.len(), 2, "two pages queried: {queries:?}");
        assert!(queries[0].contains("uriPatterns=did%3Aplc%3Astubuser"));
        assert!(queries[0].contains("limit=100"));
        assert!(queries[1].contains("cursor=2"));
    }

    #[test]
    fn presence_fallback_uses_the_five_second_window() {
        let at = Instant::now();
        assert!(presence_notice_needed(None, None, None, "join", at));
        assert!(!presence_notice_needed(
            Some(at + COLIBRI_PRESENCE_WINDOW),
            None,
            None,
            "join",
            at
        ));
        assert!(presence_notice_needed(
            Some(at + COLIBRI_PRESENCE_WINDOW + Duration::from_nanos(1)),
            None,
            None,
            "join",
            at
        ));
        assert!(!presence_notice_needed(
            None,
            None,
            Some(at + Duration::from_secs(4)),
            "leave",
            at
        ));
        assert!(presence_notice_needed(None, Some(at), None, "join", at));
        assert!(!presence_notice_needed(None, None, None, "death", at));
    }

    /// A resolver pointing handle resolution and the PLC directory at the
    /// stub (the stub doubles as both, M11/M12/M13 read-side tests).
    fn stub_resolver(pds_url: &str) -> crate::oauth::Resolver {
        crate::oauth::Resolver {
            handle_service: pds_url.to_string(),
            plc_directory: pds_url.to_string(),
        }
    }

    #[test]
    fn fetch_warrants_shows_only_pinned_and_signed_lines() {
        let pds = StubPds::start(false);
        let dir = temp_dir("fetch-warrants");
        let mut config = test_config(pds.url.clone());
        let issuer_key = crate::signing::generate();
        let pin = crate::signing::public_key_spki_b64(&issuer_key.verifying_key());
        config.warrant_issuers = vec![crate::WarrantIssuer {
            did: "did:plc:issuer".into(),
            collection: crate::warrant::record::DEFAULT_WARRANT_COLLECTION.into(),
            public_key: pin,
        }];
        write_config(&dir, &config);

        // A valid warrant from the pinned issuer, plus a self-signed impostor
        // from an unpinned DID. Only the first may produce a line.
        let mut signed = crate::warrant::record::WarrantRecord {
            collection: crate::warrant::record::DEFAULT_WARRANT_COLLECTION.into(),
            issuer: "did:plc:issuer".into(),
            subject: "did:plc:stubuser".into(),
            title: "Community builder".into(),
            issued_at: "2026-01-01T00:00:00Z".into(),
            expires_at: None,
            signing_key: String::new(),
            signature: String::new(),
        };
        signed.sign(&issuer_key);
        let collection = crate::warrant::record::DEFAULT_WARRANT_COLLECTION;
        pds.seed_record(collection, "1", serde_json::to_value(&signed).unwrap());

        let mut impostor = crate::warrant::record::WarrantRecord {
            title: "Fake staff".into(),
            issuer: "did:plc:stranger".into(),
            signing_key: String::new(),
            signature: String::new(),
            ..signed.clone()
        };
        impostor.sign(&crate::signing::generate());
        pds.seed_record(collection, "2", serde_json::to_value(&impostor).unwrap());

        let (command_tx, event_rx, handle) =
            spawn_worker_with_resolver(dir.clone(), stub_resolver(&pds.url));
        command_tx
            .send(Command::FetchWarrants {
                subject: "stub.test".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::WarrantResult { .. })) {
            Event::WarrantResult {
                subject,
                via,
                warrants,
            } => {
                assert_eq!(subject, "did:plc:stubuser");
                assert_eq!(via, pds.url);
                let lines = warrants.expect("issuers are configured");
                assert_eq!(lines.len(), 1, "only the pinned signed line survives");
                assert_eq!(lines[0].title, "Community builder");
                assert_eq!(lines[0].issuer, "did:plc:issuer");
            }
            other => panic!("expected WarrantResult, got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn fetch_player_reads_and_verifies_the_latest_snapshot() {
        let pds = StubPds::start(false);
        let dir = temp_dir("fetch-player");
        write_config(&dir, &test_config(pds.url.clone()));

        let (command_tx, event_rx, handle) =
            spawn_worker_with_resolver(dir.clone(), stub_resolver(&pds.url));
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        // Publish a snapshot: the stub stores the createRecord body, so the
        // read below finds it.
        command_tx
            .send(Command::PostSnapshot {
                summary: test_summary(),
            })
            .unwrap();
        let _ = wait_for(&event_rx, |e| matches!(e, Event::Posted { .. }));

        // Read it back by handle (the stub doubles as the handle service).
        command_tx
            .send(Command::FetchPlayer {
                subject: "stub.test".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::PlayerSnapshot { .. })) {
            Event::PlayerSnapshot {
                subject,
                via,
                snapshot,
            } => {
                assert_eq!(subject, "did:plc:stubuser");
                assert_eq!(via, pds.url);
                let d = snapshot.expect("a snapshot record exists");
                assert_eq!(d.username, "stub.test", "filled from the identifier");
                assert_eq!(d.version, 1);
                assert_eq!(d.dimension, "minecraft:overworld");
                assert_eq!((d.x, d.y, d.z), (-25, 67, -3));
                // Verified by the mod's own persisted signing key.
                let key_file: signing::SigningKeyFile = serde_json::from_str(
                    &std::fs::read_to_string(dir.join(SIGNING_KEY_FILE)).unwrap(),
                )
                .unwrap();
                assert_eq!(d.rkey, key_file.key_id);
                assert_eq!(
                    d.verdict,
                    records::EndorsementVerdict::Verified {
                        endorser: key_file.key_id.clone()
                    }
                );
                assert_eq!(
                    d.at_uri,
                    format!(
                        "at://did:plc:stubuser/{}/{}",
                        records::SNAPSHOT_COLLECTION,
                        key_file.key_id
                    )
                );
            }
            other => panic!("expected PlayerSnapshot, got {other:?}"),
        }
        // The listRecords call went out unauthenticated against the
        // subject's own PDS.
        let list_hit = pds
            .requests()
            .into_iter()
            .find(|r| r.path.starts_with("/xrpc/com.atproto.repo.listRecords"))
            .expect("listRecords was called");
        assert!(!list_hit.authorized, "the read is unauthenticated");
        assert!(list_hit.path.contains("repo=did%3Aplc%3Astubuser"));
        assert!(
            list_hit
                .path
                .contains("collection=at.atpcraft.player.snapshot")
        );
        assert!(list_hit.path.contains("limit=100"));
        let hits: Vec<String> = pds.requests().into_iter().map(|r| r.path).collect();
        assert!(
            hits.iter()
                .any(|p| p.starts_with("/xrpc/com.atproto.identity.resolveHandle?handle=stub.test")),
            "{hits:?}"
        );
        assert!(hits.iter().any(|p| p == "/did:plc:stubuser"), "{hits:?}");

        // A record URI is not a player account: fails before any network call.
        let before = pds.non_poll_requests().len();
        command_tx
            .send(Command::FetchLabels {
                subject: "https://example.com/nope".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("not a subject reference"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(
            pds.non_poll_requests().len(),
            before,
            "no HTTP call for a bad subject"
        );

        // A repo with no snapshot records reports None.
        command_tx
            .send(Command::FetchPlayer {
                subject: "did:plc:empty".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::PlayerSnapshot { .. })) {
            Event::PlayerSnapshot {
                subject, snapshot, ..
            } => {
                assert_eq!(subject, "did:plc:empty");
                assert!(snapshot.is_none());
            }
            other => panic!("expected PlayerSnapshot, got {other:?}"),
        }

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn fetch_profile_applies_atpcraft_pronoun_precedence() {
        let pds = StubPds::start(false);
        let dir = temp_dir("fetch-profile");
        let mut config = test_config(pds.url.clone());
        config.appview_url = pds.url.clone();
        write_config(&dir, &config);
        let (command_tx, event_rx, handle) =
            spawn_worker_with_resolver(dir.clone(), stub_resolver(&pds.url));

        // With no direct record, the AppView profile is the fallback.
        command_tx
            .send(Command::FetchProfile {
                subject: "stub.test".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Profile { .. })) {
            Event::Profile {
                subject,
                via,
                profile,
            } => {
                assert_eq!(subject, "did:plc:stubuser");
                assert_eq!(via, pds.url);
                assert_eq!(profile.handle, "stub.test");
                assert_eq!(profile.display_name, "AppView Name");
                assert_eq!(profile.description, "AppView bio");
                assert_eq!(profile.pronouns.as_deref(), Some("she/her"));
            }
            other => panic!("expected Profile, got {other:?}"),
        }

        // A successful direct record wins for pronouns, even when it is not
        // the AppView value; the AppView display name still wins.
        pds.seed_record(
            profiles::PROFILE_COLLECTION,
            profiles::PROFILE_RKEY,
            serde_json::json!({
                "displayName": "Direct Name",
                "description": "Direct bio",
                "pronouns": "  they / them  ",
            }),
        );
        command_tx
            .send(Command::FetchProfile {
                subject: "did:plc:stubuser".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Profile { .. })) {
            Event::Profile { profile, .. } => {
                assert_eq!(profile.display_name, "AppView Name");
                assert_eq!(profile.pronouns.as_deref(), Some("they / them"));
            }
            other => panic!("expected Profile, got {other:?}"),
        }

        // A successful direct read without pronouns clears the AppView value.
        pds.seed_record(
            profiles::PROFILE_COLLECTION,
            profiles::PROFILE_RKEY,
            serde_json::json!({ "displayName": "Direct Name" }),
        );
        command_tx
            .send(Command::FetchProfile {
                subject: "did:plc:stubuser".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Profile { .. })) {
            Event::Profile { profile, .. } => {
                assert_eq!(profile.pronouns, None);
                assert_eq!(profile.display_name, "AppView Name");
            }
            other => panic!("expected Profile, got {other:?}"),
        }

        // Both reads went out unauthenticated.
        let hits: Vec<_> = pds
            .requests()
            .into_iter()
            .filter(|r| {
                r.path.starts_with("/xrpc/app.bsky.actor.getProfile")
                    || r.path
                        .starts_with("/xrpc/com.atproto.repo.getRecord?repo=did%3Aplc%3Astubuser")
            })
            .collect();
        assert!(
            hits.iter()
                .any(|r| { r.path.starts_with("/xrpc/app.bsky.actor.getProfile") })
        );
        assert!(
            hits.iter()
                .any(|r| { r.path.contains("collection=app.bsky.actor.profile") })
        );
        assert!(
            hits.iter().all(|r| !r.authorized),
            "profile reads are unauthenticated"
        );

        // A record URI is not an account: fails before any network call.
        let before = pds.non_poll_requests().len();
        command_tx
            .send(Command::FetchProfile {
                subject: "https://example.com/nope".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("not a subject reference"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(
            pds.non_poll_requests().len(),
            before,
            "no HTTP call for a bad subject"
        );

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn fetch_player_verifies_against_trusted_server_keys() {
        let pds = StubPds::start(false);
        let dir = temp_dir("fetch-player-trusted");
        // A foreign "server" key, trusted via the settings file; the key id
        // is blank in the entry, so the worker derives it from the key.
        let foreign = signing::generate();
        let foreign_id = signing::key_id_of(&foreign.verifying_key());
        let mut config = test_config(pds.url.clone());
        config.trusted_server_keys = vec![crate::config::TrustedServerKey {
            key_id: String::new(),
            public_key: signing::public_key_spki_b64(&foreign.verifying_key()),
        }];
        write_config(&dir, &config);

        // Build a snapshot record signed by `key` (tamper edits it after
        // signing); returns the record and the endorsing key id (the rkey).
        let signed_record = |version: i64, key: &signing::SigningKey, tamper: bool| {
            let key_id = signing::key_id_of(&key.verifying_key());
            let mut record = serde_json::json!({
                "$type": records::SNAPSHOT_COLLECTION,
                "version": version,
                "issuedAt": "2026-11-12T12:00:00.000Z",
                "summary": {
                    "username": "Foreign",
                    "dimension": "minecraft:the_nether",
                    "position": {"x": 1, "y": 2, "z": 3},
                    "health": "20",
                    "food": 20,
                    "xpLevel": 0,
                    "gameMode": "creative",
                },
                "aspects": [],
                "endorsements": [],
            });
            let payload = presence::snapshot_payload("did:plc:stubuser", &record, &key_id).unwrap();
            let sig = signing::sign_b64(key, &payload);
            if tamper {
                record["summary"]["food"] = serde_json::json!(0);
            }
            record["endorsements"] = serde_json::json!([{
                "server": key_id,
                "alg": "ed25519",
                "sig": {"$bytes": sig},
            }]);
            (record, key_id)
        };

        // Logged out: the read is unauthenticated. The trusted key verifies.
        pds.seed_record(
            records::SNAPSHOT_COLLECTION,
            &foreign_id,
            signed_record(3, &foreign, false).0,
        );
        let (command_tx, event_rx, handle) =
            spawn_worker_with_resolver(dir.clone(), stub_resolver(&pds.url));
        command_tx
            .send(Command::FetchPlayer {
                subject: "did:plc:stubuser".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::PlayerSnapshot { .. })) {
            Event::PlayerSnapshot {
                subject,
                via,
                snapshot,
            } => {
                assert_eq!(subject, "did:plc:stubuser");
                assert_eq!(via, pds.url);
                let d = snapshot.expect("a snapshot record exists");
                assert_eq!(d.version, 3);
                assert_eq!(d.username, "Foreign");
                assert_eq!(d.dimension, "minecraft:the_nether");
                assert_eq!((d.x, d.y, d.z), (1, 2, 3));
                assert_eq!(d.rkey, foreign_id);
                assert_eq!(
                    d.verdict,
                    records::EndorsementVerdict::Verified {
                        endorser: foreign_id.clone()
                    }
                );
            }
            other => panic!("expected PlayerSnapshot, got {other:?}"),
        }
        let list_hit = pds
            .requests()
            .into_iter()
            .find(|r| r.path.starts_with("/xrpc/com.atproto.repo.listRecords"))
            .expect("listRecords was called");
        assert!(!list_hit.authorized, "the read is unauthenticated");

        // The same record edited after signing: known key, bad signature.
        pds.seed_record(
            records::SNAPSHOT_COLLECTION,
            &foreign_id,
            signed_record(3, &foreign, true).0,
        );
        command_tx
            .send(Command::FetchPlayer {
                subject: "did:plc:stubuser".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::PlayerSnapshot { .. })) {
            Event::PlayerSnapshot { snapshot, .. } => assert_eq!(
                snapshot.unwrap().verdict,
                records::EndorsementVerdict::BadSignature
            ),
            other => panic!("expected PlayerSnapshot, got {other:?}"),
        }

        // A higher-version record endorsed by an untrusted key wins as the
        // latest and reports unknown endorser.
        let stranger = signing::generate();
        let (stranger_record, stranger_id) = signed_record(4, &stranger, false);
        pds.seed_record(records::SNAPSHOT_COLLECTION, &stranger_id, stranger_record);
        command_tx
            .send(Command::FetchPlayer {
                subject: "did:plc:stubuser".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::PlayerSnapshot { .. })) {
            Event::PlayerSnapshot { snapshot, .. } => {
                let d = snapshot.unwrap();
                assert_eq!(d.version, 4);
                assert_eq!(d.verdict, records::EndorsementVerdict::UnknownEndorser);
            }
            other => panic!("expected PlayerSnapshot, got {other:?}"),
        }

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn fetch_player_skin_reads_verifies_and_saves_the_blobs() {
        let pds = StubPds::start(false);
        let dir = temp_dir("fetch-skin");
        write_config(&dir, &test_config(pds.url.clone()));
        let (command_tx, event_rx, handle) =
            spawn_worker_with_resolver(dir.clone(), stub_resolver(&pds.url));
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        // Publish a skin: the stub stores the putRecord body and uploadBlob
        // answers with STUB_CIDS[0] as the skin blob's CID.
        let skin = dir.join("skin.png");
        std::fs::write(&skin, tiny_png()).unwrap();
        command_tx
            .send(Command::PostSkin {
                skin_path: Some(skin.display().to_string()),
                cape_path: None,
                model: "slim".into(),
            })
            .unwrap();
        let _ = wait_for(&event_rx, |e| matches!(e, Event::Posted { .. }));

        // Read it back by handle (the stub doubles as the handle service).
        command_tx
            .send(Command::FetchPlayerSkin {
                subject: "stub.test".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::PlayerSkin { .. })) {
            Event::PlayerSkin { subject, via, skin } => {
                assert_eq!(subject, "did:plc:stubuser");
                assert_eq!(via, pds.url);
                let d = skin.expect("a skin record exists");
                assert_eq!(d.model, "slim");
                let key_file: signing::SigningKeyFile = serde_json::from_str(
                    &std::fs::read_to_string(dir.join(SIGNING_KEY_FILE)).unwrap(),
                )
                .unwrap();
                assert_eq!(d.rkey, key_file.key_id);
                assert_eq!(
                    d.verdict,
                    records::EndorsementVerdict::Verified {
                        endorser: key_file.key_id.clone()
                    }
                );
                // The verified blob was downloaded and saved under skins/.
                let skin_blob = d.skin.as_ref().expect("a skin blob");
                assert_eq!(skin_blob.cid, STUB_CIDS[0]);
                assert_eq!(skin_blob.mime_type, "image/png");
                let path = skin_blob.path.as_ref().expect("verified blob is saved");
                assert!(path.contains(SKINS_DIR), "{path}");
                assert!(path.ends_with(&format!("{}.png", STUB_CIDS[0])), "{path}");
                assert_eq!(std::fs::read(path).unwrap(), tiny_png());
                assert!(d.cape.is_none());
            }
            other => panic!("expected PlayerSkin, got {other:?}"),
        }
        // The listRecords and getBlob calls went out unauthenticated.
        let requests = pds.requests();
        let list_hit = requests
            .iter()
            .find(|r| r.path.starts_with("/xrpc/com.atproto.repo.listRecords"))
            .expect("listRecords was called");
        assert!(!list_hit.authorized, "the read is unauthenticated");
        assert!(list_hit.path.contains("collection=at.atpcraft.player.skin"));
        let blob_hit = requests
            .iter()
            .find(|r| r.path.starts_with("/xrpc/com.atproto.sync.getBlob"))
            .expect("getBlob was called");
        assert!(!blob_hit.authorized, "the blob read is unauthenticated");
        assert!(blob_hit.path.contains(&format!("cid={}", STUB_CIDS[0])));

        // A record URI is not a player account: fails before any network call.
        let before = pds.non_poll_requests().len();
        command_tx
            .send(Command::FetchPlayer {
                subject: "at://did:plc:stubuser/app.bsky.feed.post/3abc".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("want a player account"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(
            pds.non_poll_requests().len(),
            before,
            "no HTTP call for a record URI"
        );

        // A repo with no skin records reports None.
        command_tx
            .send(Command::FetchPlayerSkin {
                subject: "did:plc:empty".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::PlayerSkin { .. })) {
            Event::PlayerSkin { subject, skin, .. } => {
                assert_eq!(subject, "did:plc:empty");
                assert!(skin.is_none());
            }
            other => panic!("expected PlayerSkin, got {other:?}"),
        }

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn fetch_player_skin_trusts_configured_keys_and_skips_unverified_blobs() {
        let pds = StubPds::start(false);
        let dir = temp_dir("fetch-skin-trusted");
        // A foreign "server" key, trusted via the settings file (blank key id
        // in the entry, so the worker derives it from the public key).
        let foreign = signing::generate();
        let foreign_id = signing::key_id_of(&foreign.verifying_key());
        let mut config = test_config(pds.url.clone());
        config.trusted_server_keys = vec![crate::config::TrustedServerKey {
            key_id: String::new(),
            public_key: signing::public_key_spki_b64(&foreign.verifying_key()),
        }];
        write_config(&dir, &config);

        // A skin record signed by `key`; `tamper` edits the model after
        // signing. Returns the record and the endorsing key id (the rkey).
        let signed_record = |key: &signing::SigningKey, tamper: bool| {
            let key_id = signing::key_id_of(&key.verifying_key());
            let mut record = serde_json::json!({
                "$type": records::SKIN_COLLECTION,
                "skin": {
                    "$type": "blob",
                    "ref": {"$link": STUB_CIDS[1]},
                    "mimeType": "image/png",
                    "size": 42,
                },
                "model": "default",
                "timestamp": "2026-11-12T12:00:00.000Z",
                "endorsements": [],
            });
            let payload = skins::skin_payload("did:plc:stubuser", &record, &key_id).unwrap();
            let sig = signing::sign_b64(key, &payload);
            if tamper {
                record["model"] = serde_json::json!("slim");
            }
            record["endorsements"] = serde_json::json!([{
                "server": key_id,
                "alg": "ed25519",
                "sig": {"$bytes": sig},
            }]);
            (record, key_id)
        };

        // Logged out: the reads are unauthenticated and the trusted key
        // verifies, so the blob is downloaded and saved.
        let (record, rkey) = signed_record(&foreign, false);
        pds.seed_record(records::SKIN_COLLECTION, &rkey, record);
        let (command_tx, event_rx, handle) =
            spawn_worker_with_resolver(dir.clone(), stub_resolver(&pds.url));
        command_tx
            .send(Command::FetchPlayerSkin {
                subject: "did:plc:stubuser".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::PlayerSkin { .. })) {
            Event::PlayerSkin { subject, via, skin } => {
                assert_eq!(subject, "did:plc:stubuser");
                assert_eq!(via, pds.url);
                let d = skin.expect("a skin record exists");
                assert_eq!(d.rkey, foreign_id);
                assert_eq!(d.model, "default");
                assert_eq!(
                    d.verdict,
                    records::EndorsementVerdict::Verified {
                        endorser: foreign_id.clone()
                    }
                );
                let skin_blob = d.skin.as_ref().expect("a skin blob");
                assert_eq!(skin_blob.cid, STUB_CIDS[1]);
                assert!(skin_blob.path.is_some(), "verified blob is saved");
            }
            other => panic!("expected PlayerSkin, got {other:?}"),
        }
        let blob_calls = || {
            pds.requests()
                .iter()
                .filter(|r| r.path.starts_with("/xrpc/com.atproto.sync.getBlob"))
                .count()
        };
        assert_eq!(blob_calls(), 1, "the verified blob was downloaded");

        // The same record edited after signing: known key, bad signature, and
        // no blob is downloaded for it.
        let (record, _) = signed_record(&foreign, true);
        pds.seed_record(records::SKIN_COLLECTION, &foreign_id, record);
        command_tx
            .send(Command::FetchPlayerSkin {
                subject: "did:plc:stubuser".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::PlayerSkin { .. })) {
            Event::PlayerSkin { skin, .. } => {
                let d = skin.expect("a skin record exists");
                assert_eq!(d.verdict, records::EndorsementVerdict::BadSignature);
                assert!(
                    d.skin.as_ref().map(|b| b.path.is_none()).unwrap_or(false),
                    "unverified blobs are not persisted"
                );
            }
            other => panic!("expected PlayerSkin, got {other:?}"),
        }
        assert_eq!(blob_calls(), 1, "no getBlob for an unverified record");

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn fetch_server_profile_reads_and_verifies_descriptor() {
        let pds = StubPds::start(false);
        let dir = temp_dir("fetch-server-profile");
        let foreign = signing::generate();
        let foreign_spki = signing::public_key_spki_b64(&foreign.verifying_key());
        let mut config = test_config(pds.url.clone());
        config.trusted_server_keys = vec![crate::config::TrustedServerKey {
            key_id: "trusted-srv".into(),
            public_key: foreign_spki.clone(),
        }];
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) =
            spawn_worker_with_resolver(dir.clone(), stub_resolver(&pds.url));

        // Empty repo reports none.
        command_tx
            .send(Command::FetchServerProfile {
                subject: "did:plc:empty".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::ServerProfile { .. })) {
            Event::ServerProfile {
                subject, profile, ..
            } => {
                assert_eq!(subject, "did:plc:empty");
                assert!(profile.is_none());
            }
            other => panic!("expected ServerProfile, got {other:?}"),
        }

        // Seed a valid server profile record at rkey "self".
        let record = serde_json::json!({
            "$type": records::SERVER_PROFILE_COLLECTION,
            "name": "Stub Server",
            "description": "A test server",
            "address": "stub.example:25565",
            "minecraftVersion": "26.3",
            "atpcraftVersion": "0.1.0",
            "signingKey": {
                "keyId": "trusted-srv",
                "publicKey": foreign_spki,
                "alg": "ed25519",
            },
            "capabilities": ["player-data-sync"],
            "operator": {
                "handle": "operator.test",
            },
            "updatedAt": "2026-11-13T00:00:00.000Z",
        });
        pds.seed_record(records::SERVER_PROFILE_COLLECTION, "self", record.clone());

        // Read it back by handle (works logged out).
        command_tx
            .send(Command::FetchServerProfile {
                subject: "stub.test".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::ServerProfile { .. })) {
            Event::ServerProfile {
                subject,
                via,
                profile,
            } => {
                assert_eq!(subject, "did:plc:stubuser");
                assert_eq!(via, pds.url);
                let d = profile.expect("a server profile exists");
                assert_eq!(d.name, "Stub Server");
                assert_eq!(d.address, "stub.example:25565");
                assert_eq!(d.minecraft_version, "26.3");
                assert_eq!(d.atpcraft_version, "0.1.0");
                assert_eq!(d.capabilities, vec!["player-data-sync"]);
                assert_eq!(d.operator_handle, "operator.test");
                assert_eq!(
                    d.verdict,
                    servers::ServerVerdict::Trusted {
                        key_id: "trusted-srv".into()
                    }
                );
            }
            other => panic!("expected ServerProfile, got {other:?}"),
        }

        // The listRecords call went out unauthenticated against the subject's PDS.
        let list_hit = pds
            .requests()
            .into_iter()
            .find(|r| {
                r.path.starts_with("/xrpc/com.atproto.repo.listRecords")
                    && r.path.contains("collection=at.atpcraft.server.profile")
            })
            .expect("listRecords was called for server profile");
        assert!(!list_hit.authorized, "the read is unauthenticated");

        // An unknown key reports Unknown verdict.
        let mut unknown_rec = record.clone();
        unknown_rec["signingKey"]["keyId"] = serde_json::json!("unknown-key");
        pds.seed_record(records::SERVER_PROFILE_COLLECTION, "self", unknown_rec);
        command_tx
            .send(Command::FetchServerProfile {
                subject: "did:plc:stubuser".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::ServerProfile { .. })) {
            Event::ServerProfile { profile, .. } => {
                let d = profile.expect("a server profile exists");
                assert_eq!(d.verdict, servers::ServerVerdict::Unknown);
            }
            other => panic!("expected ServerProfile, got {other:?}"),
        }

        // A mismatched public key reports KeyMismatch verdict.
        let other_key = signing::generate();
        let other_spki = signing::public_key_spki_b64(&other_key.verifying_key());
        let mut mismatch_rec = record.clone();
        mismatch_rec["signingKey"]["publicKey"] = serde_json::json!(other_spki);
        pds.seed_record(records::SERVER_PROFILE_COLLECTION, "self", mismatch_rec);
        command_tx
            .send(Command::FetchServerProfile {
                subject: "did:plc:stubuser".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::ServerProfile { .. })) {
            Event::ServerProfile { profile, .. } => {
                let d = profile.expect("a server profile exists");
                assert_eq!(
                    d.verdict,
                    servers::ServerVerdict::KeyMismatch {
                        key_id: "trusted-srv".into()
                    }
                );
            }
            other => panic!("expected ServerProfile, got {other:?}"),
        }

        // A record URI is not a server account reference: fails before any network call.
        let before = pds.non_poll_requests().len();
        command_tx
            .send(Command::FetchServerProfile {
                subject: "at://did:plc:stubuser/app.bsky.feed.post/1".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("want a server account"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(pds.non_poll_requests().len(), before);

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn claim_server_link_posts_the_logged_in_identity() {
        let pds = StubPds::start(false);
        let dir = temp_dir("claim-link");
        let mut config = test_config(pds.url.clone());
        config.server_api_url = pds.url.clone();
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        command_tx
            .send(Command::ClaimServerLink {
                code: "ABCD-efgh".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Status(_))) {
            Event::Status(message) => {
                assert!(message.contains("linked Alex"), "{message}");
                assert!(
                    message.contains("00000000-0000-4000-8000-000000000001"),
                    "{message}"
                );
            }
            other => panic!("expected Status, got {other:?}"),
        }

        let requests = pds.requests();
        let claim = requests
            .iter()
            .find(|request| request.path == "/v1/pairings/claim")
            .expect("the claim reached the configured identity service");
        let body: serde_json::Value = serde_json::from_str(&claim.body).unwrap();
        assert_eq!(body["code"], "ABCD-efgh");
        assert_eq!(body["did"], "did:plc:stubuser");
        assert_eq!(body["handle"], "stub.test");

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn startup_resumes_a_persisted_session_without_login() {
        let pds = StubPds::start(false);
        let dir = temp_dir("resume");
        write_config(&dir, &test_config(pds.url.clone()));
        // A session persisted by a previous run.
        let stored = session::StoredSession {
            pds_url: pds.url.clone(),
            did: "did:plc:stubuser".into(),
            handle: "stub.test".into(),
            refresh_jwt: "stub-refresh".into(),
            oauth: None,
        };
        std::fs::write(
            dir.join(SESSION_FILE),
            serde_json::to_string(&stored).unwrap(),
        )
        .unwrap();

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        // No Login command: the startup resume logs in on its own.
        match wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        }) {
            Event::Session(SessionState::LoggedIn { did }) => {
                assert_eq!(did, "did:plc:stubuser");
            }
            other => panic!("expected Session(LoggedIn), got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        // The PDS saw a refreshSession with the stored refresh token, and the
        // rotated token was persisted.
        let requests = pds.requests();
        assert!(
            requests
                .iter()
                .any(|r| r.path == "/xrpc/com.atproto.server.refreshSession")
        );
        assert!(
            !requests
                .iter()
                .any(|r| r.path == "/xrpc/com.atproto.server.createSession"),
            "no password login happened"
        );
        let saved: session::StoredSession =
            serde_json::from_str(&std::fs::read_to_string(dir.join(SESSION_FILE)).unwrap())
                .unwrap();
        assert_eq!(saved.refresh_jwt, "stub-refresh-2", "the rotated token");
    }

    #[test]
    fn startup_reports_a_failed_resume_instead_of_staying_silent() {
        let dir = temp_dir("resume-fails");
        // A persisted session whose PDS is unreachable (port 1 refuses).
        let stored = session::StoredSession {
            pds_url: "http://127.0.0.1:1".into(),
            did: "did:plc:stubuser".into(),
            handle: "stub.test".into(),
            refresh_jwt: "stub-refresh".into(),
            oauth: None,
        };
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(SESSION_FILE),
            serde_json::to_string(&stored).unwrap(),
        )
        .unwrap();

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        // #18: the resume failure surfaces as an event, not silence.
        match wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::Failed { .. }))
        }) {
            Event::Session(SessionState::Failed { message }) => {
                assert!(
                    message.contains("could not resume the stored session"),
                    "{message}"
                );
            }
            other => panic!("expected Session(Failed), got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
        // The persisted file is kept so a later start can retry.
        assert!(dir.join(SESSION_FILE).exists());
    }

    #[test]
    fn logout_clears_the_session_and_the_persisted_file() {
        let pds = StubPds::start(false);
        let dir = temp_dir("logout");
        write_config(&dir, &test_config(pds.url.clone()));

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        assert!(
            dir.join(SESSION_FILE).exists(),
            "login persisted the session"
        );

        command_tx.send(Command::Logout).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedOut))
        });
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(!dir.join(SESSION_FILE).exists(), "logout deleted the file");
    }

    #[test]
    fn death_message_posts_only_when_enabled() {
        let pds = StubPds::start(false);
        let dir = temp_dir("death-off");
        let mut config = test_config(pds.url.clone());
        config.post_death_messages = false;
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        command_tx
            .send(Command::PostDeathMessage {
                text: "Player was slain by Zombie".into(),
            })
            .unwrap();
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(
            !pds.requests()
                .iter()
                .any(|r| r.path == "/xrpc/com.atproto.repo.createRecord"),
            "flag off: nothing was posted"
        );

        // Flag on: the death message is posted as a text post.
        let pds = StubPds::start(false);
        let dir = temp_dir("death-on");
        let mut config = test_config(pds.url.clone());
        config.post_death_messages = true;
        write_config(&dir, &config);
        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        command_tx
            .send(Command::PostDeathMessage {
                text: "Player was slain by Zombie".into(),
            })
            .unwrap();
        let _ = wait_for(&event_rx, |e| matches!(e, Event::Posted { .. }));
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
        let requests = pds.requests();
        let create_record = requests
            .iter()
            .find(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .expect("the death message was posted");
        let body: serde_json::Value = serde_json::from_str(&create_record.body).unwrap();
        assert_eq!(body["collection"], "app.bsky.feed.post");
        assert_eq!(body["record"]["text"], "☠ Player was slain by Zombie");
    }

    #[test]
    fn achievement_posts_only_when_enabled() {
        let pds = StubPds::start(false);
        let dir = temp_dir("achievement-off");
        let mut config = test_config(pds.url.clone());
        config.post_achievement_messages = false;
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) = spawn_worker(dir.clone());
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        command_tx
            .send(Command::PostAchievement {
                text: "Player earned The End".into(),
            })
            .unwrap();
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(
            !pds.requests()
                .iter()
                .any(|r| r.path == "/xrpc/com.atproto.repo.createRecord"),
            "flag off: nothing was posted"
        );

        // Flag on: the announcement is posted as a text post with a trophy.
        let pds = StubPds::start(false);
        let dir = temp_dir("achievement-on");
        let mut config = test_config(pds.url.clone());
        config.post_achievement_messages = true;
        write_config(&dir, &config);
        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        command_tx
            .send(Command::PostAchievement {
                text: "Player earned The End".into(),
            })
            .unwrap();
        let _ = wait_for(&event_rx, |e| matches!(e, Event::Posted { .. }));
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
        let requests = pds.requests();
        let create_record = requests
            .iter()
            .find(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .expect("the achievement was posted");
        let body: serde_json::Value = serde_json::from_str(&create_record.body).unwrap();
        assert_eq!(body["collection"], "app.bsky.feed.post");
        assert_eq!(body["record"]["text"], "🏆 Player earned The End");
    }

    #[test]
    fn automatic_screenshot_posts_only_when_enabled() {
        let png = tiny_png();

        // Flag off: the hook's command is dropped before any file or network I/O.
        let pds = StubPds::start(false);
        let dir = temp_dir("shot-off");
        let mut config = test_config(pds.url.clone());
        config.post_screenshots = false;
        write_config(&dir, &config);
        let shot = dir.join("shot.png");
        std::fs::write(&shot, &png).unwrap();

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        command_tx
            .send(Command::PostImage {
                path: shot.display().to_string(),
                alt_text: "Screenshot from Horizon".into(),
                text: None,
                automatic: true,
            })
            .unwrap();
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(
            !pds.requests()
                .iter()
                .any(|r| r.path == "/xrpc/com.atproto.repo.createRecord"),
            "flag off: nothing was posted"
        );

        // Flag on: the same hook command uploads the blob and posts the embed.
        let pds = StubPds::start(false);
        let dir = temp_dir("shot-on");
        let mut config = test_config(pds.url.clone());
        config.post_screenshots = true;
        write_config(&dir, &config);
        let shot = dir.join("shot.png");
        std::fs::write(&shot, &png).unwrap();

        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });
        command_tx
            .send(Command::PostImage {
                path: shot.display().to_string(),
                alt_text: "Screenshot from Horizon".into(),
                text: None,
                automatic: true,
            })
            .unwrap();
        let _ = wait_for(&event_rx, |e| matches!(e, Event::Posted { .. }));
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let requests = pds.requests();
        assert!(
            requests
                .iter()
                .any(|r| r.path == "/xrpc/com.atproto.repo.uploadBlob"),
            "the screenshot blob was uploaded"
        );
        let create_record = requests
            .iter()
            .find(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .expect("the screenshot was posted");
        let body: serde_json::Value = serde_json::from_str(&create_record.body).unwrap();
        assert_eq!(body["collection"], "app.bsky.feed.post");
        assert_eq!(
            body["record"]["embed"]["images"][0]["alt"],
            "Screenshot from Horizon"
        );
    }

    #[test]
    fn login_without_a_settings_file_reports_not_configured() {
        let dir = temp_dir("no-config");
        let (command_tx, event_rx, handle) = spawn_worker(dir);
        command_tx.send(Command::Login).unwrap();
        match wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::Failed { .. }))
        }) {
            Event::Session(SessionState::Failed { message }) => {
                assert!(message.contains("could not read the settings file"));
            }
            other => panic!("expected Session(Failed), got {other:?}"),
        }
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    // -----------------------------------------------------------------------
    // M8: localhost OAuth login
    // -----------------------------------------------------------------------

    use crate::oauth::tests::{StubAuthServer, follow_authorize_redirect};

    /// Spawn a worker whose handle/DID resolution points at the stub.
    fn spawn_worker_at(
        storage_dir: PathBuf,
        stub: &StubAuthServer,
    ) -> (
        mpsc::Sender<Command>,
        mpsc::Receiver<Event>,
        std::thread::JoinHandle<()>,
    ) {
        let (command_tx, command_rx) = mpsc::channel::<Command>();
        let (event_tx, event_rx) = mpsc::channel::<Event>();
        let options = WorkerOptions {
            storage_dir,
            resolver: stub.resolver(),
            launch_browser: false,
            plc_directory: plc::PLC_DIRECTORY.into(),
        };
        let handle = spawn(command_rx, event_tx, options);
        (command_tx, event_rx, handle)
    }

    #[test]
    fn labeler_plc_update_merges_the_identity_into_the_account_document() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let pds = StubPds::start(false);
        let dir = temp_dir("labeler-plc");
        let mut config = test_config(pds.url.clone());
        config.server_api_url = pds.url.clone();
        write_config(&dir, &config);
        let (agent, _) = runtime
            .block_on(session::login(&config, oauth::new_shared_dpop()))
            .unwrap();
        let (events, event_rx) = std::sync::mpsc::channel();
        let (oauth_tx, _oauth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (colibri_tx, _colibri_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker = Worker::new(WorkerOptions::new(dir), events, oauth_tx, colibri_tx);
        worker.server_agent = Some(agent);
        worker.server_did = Some("did:plc:stubuser".into());
        worker.plc_directory = pds.url.clone();

        runtime.block_on(worker.handle(Command::SubmitLabelerPlcUpdate {
            token: "email-token".into(),
        }));

        match wait_for(&event_rx, |_| true) {
            Event::Status(message) => {
                assert!(message.contains("PLC update submitted"), "{message}")
            }
            other => panic!(
                "expected a status, got {other:?}; requests: {:?}",
                pds.requests()
                    .iter()
                    .map(|request| request.path.clone())
                    .collect::<Vec<_>>()
            ),
        }

        let requests = pds.non_poll_requests();
        let sign = requests
            .iter()
            .find(|request| request.path == "/xrpc/com.atproto.identity.signPlcOperation")
            .expect("the worker signs the merged operation");
        let body: serde_json::Value = serde_json::from_str(&sign.body).unwrap();
        assert_eq!(body["token"], "email-token");
        assert_eq!(body["rotationKeys"][0], "did:key:zQ3shrotation");
        assert_eq!(body["alsoKnownAs"][0], "at://stub.test");
        assert_eq!(
            body["verificationMethods"]["atproto_pds"],
            "did:key:zQ3shpds"
        );
        assert_eq!(
            body["verificationMethods"]["atproto_label"],
            "did:key:zQ3shlabel"
        );
        assert_eq!(
            body["services"]["atproto_pds"]["endpoint"],
            "https://pds.example"
        );
        assert_eq!(
            body["services"]["atproto_labeler"]["type"],
            "AtprotoLabeler"
        );
        assert_eq!(
            body["services"]["atproto_labeler"]["endpoint"],
            "https://labels.example"
        );

        let submit = requests
            .iter()
            .find(|request| request.path == "/xrpc/com.atproto.identity.submitPlcOperation")
            .expect("the worker submits the signed operation");
        let body: serde_json::Value = serde_json::from_str(&submit.body).unwrap();
        assert_eq!(body["operation"]["type"], "plc_operation");
    }

    #[test]
    fn labeler_plc_update_needs_a_logged_in_server_account() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = temp_dir("labeler-plc-no-account");
        let mut config = test_config("http://127.0.0.1:1".into());
        config.server_api_url = "http://127.0.0.1:1".into();
        write_config(&dir, &config);
        let (events, event_rx) = std::sync::mpsc::channel();
        let (oauth_tx, _oauth_rx) = tokio::sync::mpsc::unbounded_channel();
        let (colibri_tx, _colibri_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut worker = Worker::new(WorkerOptions::new(dir), events, oauth_tx, colibri_tx);

        runtime.block_on(worker.handle(Command::SubmitLabelerPlcUpdate {
            token: String::new(),
        }));

        match wait_for(&event_rx, |event| matches!(event, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("no server account"), "{message}")
            }
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    /// Drive the browser side of an OAuth login: the worker emitted the
    /// authorize URL; follow it and land on the loopback listener.
    fn simulate_browser(event_rx: &mpsc::Receiver<Event>) -> String {
        match wait_for(event_rx, |e| matches!(e, Event::OAuthAuthorize { .. })) {
            Event::OAuthAuthorize { url } => {
                let status = follow_authorize_redirect(&url);
                assert!(
                    status.contains("200"),
                    "the loopback page accepts the redirect: {status}"
                );
                url
            }
            other => panic!("expected OAuthAuthorize, got {other:?}"),
        }
    }

    #[test]
    fn login_oauth_full_flow_then_post_text_with_dpop() {
        let stub = StubAuthServer::start(false);
        let dir = temp_dir("oauth-login");
        let (command_tx, event_rx, handle) = spawn_worker_at(dir.clone(), &stub);

        command_tx
            .send(Command::LoginOAuth {
                handle: "stub.test".into(),
            })
            .unwrap();
        // LoggingIn first, then the authorize URL for the browser.
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggingIn))
        });
        let authorize_url = simulate_browser(&event_rx);
        assert!(
            authorize_url.starts_with(&format!("{}/authorize?", stub.url)),
            "the authorize URL points at the discovered authorization server"
        );
        match wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        }) {
            Event::Session(SessionState::LoggedIn { did }) => assert_eq!(did, "did:plc:stubuser"),
            other => panic!("expected Session(LoggedIn), got {other:?}"),
        }

        // A post goes out with `Authorization: DPoP …` and a proof (the stub
        // verifies both and would panic the connection thread otherwise).
        command_tx
            .send(Command::PostText {
                text: "hello over oauth".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Posted { .. })) {
            Event::Posted { uri } => {
                assert_eq!(uri, "at://did:plc:stubuser/app.bsky.feed.post/stubrec")
            }
            other => panic!("expected Posted, got {other:?}"),
        }

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let requests = stub.requests();
        let create_record = requests
            .iter()
            .find(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .expect("createRecord was called");
        assert_eq!(
            create_record.authorization.as_deref(),
            Some("DPoP stub-oauth-access-1")
        );
        assert!(create_record.dpop.is_some(), "a DPoP proof was sent");
        let body: serde_json::Value = serde_json::from_str(&create_record.body).unwrap();
        assert_eq!(body["record"]["text"], "hello over oauth");

        // The session file carries the OAuth block (DPoP key + token endpoint),
        // and never an app password.
        let raw = std::fs::read_to_string(dir.join(SESSION_FILE)).unwrap();
        let stored: session::StoredSession = serde_json::from_str(&raw).unwrap();
        let oauth = stored.oauth.expect("the OAuth block is persisted");
        assert_eq!(oauth.token_endpoint, format!("{}/token", stub.url));
        assert_eq!(stored.refresh_jwt, "stub-oauth-refresh-1");
        assert!(!raw.contains("password"));
        // The persisted DPoP key rebuilds.
        assert!(oauth::DpopKey::from_jwk_json(&oauth.dpop_jwk).is_ok());
        // session.json holds the DPoP private key: owner-only on unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(SESSION_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "session.json must be 0600");
        }
    }

    #[test]
    #[cfg(unix)]
    fn write_private_makes_the_file_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("private-perms");
        let path = dir.join("secret.json");
        write_private(&path, b"{}").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // Rewriting keeps the restrictive mode.
        write_private(&path, b"{\"a\":1}").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn server_account_oauth_is_separate_and_logs_out() {
        let stub = StubAuthServer::start(false);
        let dir = temp_dir("server-account");
        let (command_tx, event_rx, handle) = spawn_worker_at(dir.clone(), &stub);

        command_tx
            .send(Command::LoginServerOAuth {
                handle: "stub.test".into(),
            })
            .unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(
                e,
                Event::ServerAccount {
                    state: SessionState::LoggingIn,
                    ..
                }
            )
        });
        let authorize_url = simulate_browser(&event_rx);
        assert!(authorize_url.starts_with(&format!("{}/authorize?", stub.url)));
        match wait_for(&event_rx, |e| {
            matches!(
                e,
                Event::ServerAccount {
                    state: SessionState::LoggedIn { .. },
                    ..
                }
            )
        }) {
            Event::ServerAccount {
                state: SessionState::LoggedIn { did },
                handle,
                ..
            } => {
                assert_eq!(did, "did:plc:stubuser");
                assert_eq!(handle.as_deref(), Some("stub.test"));
            }
            other => panic!("expected ServerAccount(LoggedIn), got {other:?}"),
        }

        // The server session is persisted on its own; the player session is
        // untouched and no app password is written.
        assert!(dir.join(SERVER_SESSION_FILE).is_file());
        assert!(!dir.join(SESSION_FILE).exists());
        let raw = std::fs::read_to_string(dir.join(SERVER_SESSION_FILE)).unwrap();
        assert!(!raw.contains("password"));
        let stored: session::StoredSession = serde_json::from_str(&raw).unwrap();
        assert_eq!(stored.refresh_jwt, "stub-oauth-refresh-1");
        assert!(stored.oauth.is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(SERVER_SESSION_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "server-session.json must be 0600");
        }

        command_tx.send(Command::ServerAccountStatus).unwrap();
        assert!(matches!(
            wait_for(&event_rx, |e| matches!(e, Event::ServerAccount { .. })),
            Event::ServerAccount {
                state: SessionState::LoggedIn { .. },
                ..
            }
        ));

        // Login already auto-published the descriptor (M51); the manual
        // command refreshes it again through the shared writer.
        command_tx.send(Command::PostServerProfileAsServer).unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Posted { .. })) {
            Event::Posted { uri } => {
                assert_eq!(uri, "at://did:plc:stubuser/at.atpcraft.server.profile/self")
            }
            other => panic!("expected Posted, got {other:?}"),
        }
        let puts: Vec<_> = stub
            .requests()
            .into_iter()
            .filter(|r| r.path == "/xrpc/com.atproto.repo.putRecord")
            .collect();
        assert_eq!(
            puts.len(),
            2,
            "automatic and explicit server-profile upserts"
        );
        assert_eq!(
            puts[0].authorization.as_deref(),
            Some("DPoP stub-oauth-access-1")
        );
        let put: serde_json::Value = serde_json::from_str(&puts[0].body).unwrap();
        assert_eq!(put["collection"], "at.atpcraft.server.profile");
        assert_eq!(put["rkey"], "self");
        assert_eq!(put["record"]["$type"], "at.atpcraft.server.profile");

        command_tx.send(Command::LogoutServerAccount).unwrap();
        match wait_for(&event_rx, |e| {
            matches!(
                e,
                Event::ServerAccount {
                    state: SessionState::LoggedOut,
                    ..
                }
            )
        }) {
            Event::ServerAccount { did, handle, .. } => {
                assert!(did.is_none());
                assert!(handle.is_none());
            }
            other => panic!("expected ServerAccount(LoggedOut), got {other:?}"),
        }
        assert!(!dir.join(SERVER_SESSION_FILE).exists());

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn labeler_enabled_publishes_declaration_after_server_login() {
        let stub = StubAuthServer::start(false);
        let dir = temp_dir("labeler-declaration");
        let mut config = test_config(stub.url.clone());
        config.labeler_enabled = true;
        write_config(&dir, &config);
        let (command_tx, event_rx, handle) = spawn_worker_at(dir.clone(), &stub);

        command_tx
            .send(Command::LoginServerOAuth {
                handle: "stub.test".into(),
            })
            .unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(
                e,
                Event::ServerAccount {
                    state: SessionState::LoggingIn,
                    ..
                }
            )
        });
        let _ = simulate_browser(&event_rx);
        match wait_for(&event_rx, |e| {
            matches!(
                e,
                Event::ServerAccount {
                    state: SessionState::LoggedIn { .. },
                    ..
                }
            )
        }) {
            Event::ServerAccount {
                state: SessionState::LoggedIn { did },
                ..
            } => assert_eq!(did, "did:plc:stubuser"),
            other => panic!("expected ServerAccount(LoggedIn), got {other:?}"),
        }

        // The declaration write is automatic and best-effort, so wait for it.
        let deadline = Instant::now() + Duration::from_secs(5);
        let declaration = loop {
            let found = stub.requests().into_iter().find_map(|request| {
                if request.path != "/xrpc/com.atproto.repo.putRecord" {
                    return None;
                }
                let body: serde_json::Value = serde_json::from_str(&request.body).ok()?;
                (body["collection"] == labeler::LABELER_SERVICE_COLLECTION).then_some(body)
            });
            if let Some(declaration) = found {
                break declaration;
            }
            assert!(
                Instant::now() < deadline,
                "the labeler declaration was not published"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(declaration["rkey"], "self");
        assert_eq!(declaration["validate"], false);
        let record = &declaration["record"];
        assert_eq!(record["$type"], labeler::LABELER_SERVICE_COLLECTION);
        assert!(record["createdAt"].is_string());
        let labels = record["policies"]["labelValues"].as_array().unwrap();
        assert_eq!(labels.len(), 11);
        assert_eq!(labels[0], "player");
        assert_eq!(labels[10], "death-defier");
        assert_eq!(
            record["policies"]["labelValueDefinitions"]
                .as_array()
                .unwrap()
                .len(),
            11
        );

        // The descriptor is still published first; the declaration adds one
        // more write rather than replacing it.
        assert!(stub.requests().iter().any(|request| {
            request.path == "/xrpc/com.atproto.repo.putRecord"
                && serde_json::from_str::<serde_json::Value>(&request.body)
                    .is_ok_and(|body| body["collection"] == "at.atpcraft.server.profile")
        }));

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn startup_resumes_server_account_and_publishes_profile() {
        let stub = StubAuthServer::start(false);
        let dir = temp_dir("server-profile-resume");
        let key = oauth::DpopKey::generate();
        let stored = session::StoredSession {
            pds_url: stub.url.clone(),
            did: "did:plc:stubuser".into(),
            handle: "stub.test".into(),
            refresh_jwt: "stub-oauth-refresh-1".into(),
            oauth: Some(session::StoredOAuth {
                dpop_jwk: key.to_jwk_json(),
                token_endpoint: format!("{}/token", stub.url),
                issuer: stub.url.clone(),
                client_id: oauth::client_id(oauth::DEFAULT_SCOPE),
                scope: oauth::DEFAULT_SCOPE.into(),
            }),
        };
        std::fs::write(
            dir.join(SERVER_SESSION_FILE),
            serde_json::to_string(&stored).unwrap(),
        )
        .unwrap();

        let (command_tx, event_rx, handle) = spawn_worker_at(dir, &stub);
        match wait_for(&event_rx, |e| {
            matches!(
                e,
                Event::ServerAccount {
                    state: SessionState::LoggedIn { .. },
                    ..
                }
            )
        }) {
            Event::ServerAccount {
                state: SessionState::LoggedIn { did },
                ..
            } => assert_eq!(did, "did:plc:stubuser"),
            other => panic!("expected ServerAccount(LoggedIn), got {other:?}"),
        }

        // The automatic publish has no success event; wait for the PDS write.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && !stub
                .requests()
                .iter()
                .any(|r| r.path == "/xrpc/com.atproto.repo.putRecord")
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        let puts: Vec<_> = stub
            .requests()
            .into_iter()
            .filter(|r| r.path == "/xrpc/com.atproto.repo.putRecord")
            .collect();
        assert_eq!(puts.len(), 1, "startup auto-published once");
        assert_eq!(
            puts[0].authorization.as_deref(),
            Some("DPoP stub-oauth-access-2")
        );
        let put: serde_json::Value = serde_json::from_str(&puts[0].body).unwrap();
        assert_eq!(put["collection"], "at.atpcraft.server.profile");
        assert_eq!(put["rkey"], "self");
        assert_eq!(put["record"]["name"], "atmospheric-horizon");
        assert_eq!(
            put["record"]["capabilities"],
            serde_json::json!(["skin-sync"])
        );

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn startup_resumes_a_persisted_oauth_session_via_dpop_refresh() {
        let stub = StubAuthServer::start(false);
        let dir = temp_dir("oauth-resume");
        // A session.json as written by a previous OAuth login.
        let key = oauth::DpopKey::generate();
        let stored = session::StoredSession {
            pds_url: stub.url.clone(),
            did: "did:plc:stubuser".into(),
            handle: "stub.test".into(),
            refresh_jwt: "stub-oauth-refresh-1".into(),
            oauth: Some(session::StoredOAuth {
                dpop_jwk: key.to_jwk_json(),
                token_endpoint: format!("{}/token", stub.url),
                issuer: stub.url.clone(),
                client_id: oauth::client_id(oauth::DEFAULT_SCOPE),
                scope: oauth::DEFAULT_SCOPE.into(),
            }),
        };
        std::fs::write(
            dir.join(SESSION_FILE),
            serde_json::to_string(&stored).unwrap(),
        )
        .unwrap();

        let (command_tx, event_rx, handle) = spawn_worker_at(dir.clone(), &stub);
        // No Login command: the startup resume logs in on its own.
        match wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        }) {
            Event::Session(SessionState::LoggedIn { did }) => assert_eq!(did, "did:plc:stubuser"),
            other => panic!("expected Session(LoggedIn), got {other:?}"),
        }

        // Posting works straight away, with the refreshed token.
        command_tx
            .send(Command::PostText {
                text: "after resume".into(),
            })
            .unwrap();
        let _ = wait_for(&event_rx, |e| matches!(e, Event::Posted { .. }));
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();

        let requests = stub.requests();
        // The refresh grant went to the token endpoint with the stored
        // DPoP-bound refresh token…
        let token = requests
            .iter()
            .find(|r| r.path == "/token")
            .expect("the token endpoint was called");
        assert!(token.body.contains("grant_type=refresh_token"));
        assert!(token.body.contains("stub-oauth-refresh-1"));
        assert!(token.dpop.is_some(), "the refresh is DPoP-signed");
        // …no app-password createSession happened…
        assert!(
            !requests
                .iter()
                .any(|r| r.path == "/xrpc/com.atproto.server.createSession"),
            "no password login happened"
        );
        // …and the post used the rotated access token.
        let create_record = requests
            .iter()
            .find(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .unwrap();
        assert_eq!(
            create_record.authorization.as_deref(),
            Some("DPoP stub-oauth-access-2")
        );
        // The rotated refresh token was persisted.
        let saved: session::StoredSession =
            serde_json::from_str(&std::fs::read_to_string(dir.join(SESSION_FILE)).unwrap())
                .unwrap();
        assert_eq!(saved.refresh_jwt, "stub-oauth-refresh-2");
    }

    #[test]
    fn login_oauth_with_a_mismatched_redirect_state_fails() {
        let stub = StubAuthServer::start(true); // wrong_state
        let dir = temp_dir("oauth-bad-state");
        let (command_tx, event_rx, handle) = spawn_worker_at(dir.clone(), &stub);

        command_tx
            .send(Command::LoginOAuth {
                handle: "stub.test".into(),
            })
            .unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggingIn))
        });
        match wait_for(&event_rx, |e| matches!(e, Event::OAuthAuthorize { .. })) {
            Event::OAuthAuthorize { url } => {
                let status = follow_authorize_redirect(&url);
                assert!(
                    status.contains("400"),
                    "the bad state is rejected: {status}"
                );
            }
            other => panic!("expected OAuthAuthorize, got {other:?}"),
        }
        match wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::Failed { .. }))
        }) {
            Event::Session(SessionState::Failed { message }) => {
                assert!(message.contains("state"), "{message}")
            }
            other => panic!("expected Session(Failed), got {other:?}"),
        }
        // No session file was written for the failed login.
        assert!(!std::path::Path::new(&dir.join(SESSION_FILE)).exists());
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn shutdown_stays_responsive_while_an_oauth_login_waits_for_the_browser() {
        let stub = StubAuthServer::start(false);
        let dir = temp_dir("oauth-shutdown");
        let (command_tx, event_rx, handle) = spawn_worker_at(dir, &stub);

        command_tx
            .send(Command::LoginOAuth {
                handle: "stub.test".into(),
            })
            .unwrap();
        // The authorize URL arrives; nobody completes the redirect.
        let _ = wait_for(&event_rx, |e| matches!(e, Event::OAuthAuthorize { .. }));
        // Shutdown is honoured immediately even though the login task is
        // still waiting on the loopback listener.
        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
        assert!(event_rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn fetch_graph_reads_each_relation() {
        let pds = StubPds::start(false);
        let dir = temp_dir("fetch-graph");
        let mut config = test_config(pds.url.clone());
        config.appview_url = pds.url.clone(); // the stub doubles as the AppView
        write_config(&dir, &config);

        let (command_tx, event_rx, handle) =
            spawn_worker_with_resolver(dir.clone(), stub_resolver(&pds.url));

        for (kind, expected) in [
            ("follows", 3usize),
            ("followers", 1),
            ("blocks", 1),
            ("mutes", 0),
        ] {
            command_tx
                .send(Command::FetchGraph {
                    kind: kind.into(),
                    subject: "stub.test".into(),
                })
                .unwrap();
            match wait_for(&event_rx, |e| matches!(e, Event::SocialGraph { .. })) {
                Event::SocialGraph {
                    kind: got,
                    subject,
                    via,
                    members,
                } => {
                    assert_eq!(got, kind);
                    assert_eq!(subject, "did:plc:stubuser");
                    assert_eq!(via, pds.url);
                    assert_eq!(members.len(), expected, "{kind}: {members:?}");
                    if kind == "follows" {
                        assert_eq!(members[0].handle, "alice.test");
                        assert_eq!(members[0].display_name, "Alice");
                        assert_eq!(members[2].did, "did:plc:carol");
                    }
                }
                other => panic!("expected SocialGraph, got {other:?}"),
            }
        }

        // Every read went out unauthenticated (follows paged twice).
        let graph_hits: Vec<_> = pds
            .requests()
            .into_iter()
            .filter(|r| r.path.starts_with("/xrpc/app.bsky.graph.get"))
            .collect();
        assert_eq!(graph_hits.len(), 5, "follows paged twice, the rest once");
        assert!(graph_hits.iter().all(|r| !r.authorized));

        // An unknown kind fails before any HTTP call.
        let before = pds.requests().len();
        command_tx
            .send(Command::FetchGraph {
                kind: "likes".into(),
                subject: "did:plc:stubuser".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("unknown graph kind"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(
            pds.requests().len(),
            before,
            "no HTTP call for an unknown kind"
        );

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn graph_writes_create_delete_and_mute_relationships() {
        let pds = StubPds::start(false);
        let dir = temp_dir("graph-writes");
        write_config(&dir, &test_config(pds.url.clone()));
        let (command_tx, event_rx, handle) =
            spawn_worker_with_resolver(dir.clone(), stub_resolver(&pds.url));

        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });

        // Seed an existing follow and block, so unfollow/unblock have a
        // matching record to delete in addition to the one each create makes.
        let target = "did:plc:target";
        pds.seed_record(
            graph::FOLLOW_COLLECTION,
            "oldfollow",
            serde_json::json!({"$type": graph::FOLLOW_COLLECTION, "subject": target}),
        );
        pds.seed_record(
            graph::BLOCK_COLLECTION,
            "oldblock",
            serde_json::json!({"$type": graph::BLOCK_COLLECTION, "subject": target}),
        );

        for action in ["follow", "unfollow", "block", "unblock", "mute", "unmute"] {
            command_tx
                .send(Command::GraphWrite {
                    action: action.into(),
                    subject: target.into(),
                })
                .unwrap();
            match wait_for(&event_rx, |e| {
                matches!(e, Event::GraphChanged { .. } | Event::Failed { .. })
            }) {
                Event::GraphChanged {
                    action: got,
                    subject,
                } => {
                    assert_eq!(got, action);
                    assert_eq!(subject, target);
                }
                other => panic!("expected GraphChanged for {action}, got {other:?}"),
            }
        }

        let requests = pds.non_poll_requests();
        let creates: Vec<serde_json::Value> = requests
            .iter()
            .filter(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .map(|r| serde_json::from_str(&r.body).unwrap())
            .collect();
        let follow = creates
            .iter()
            .find(|body| body["collection"] == graph::FOLLOW_COLLECTION)
            .expect("a follow record was created");
        assert_eq!(follow["record"]["$type"], graph::FOLLOW_COLLECTION);
        assert_eq!(follow["record"]["subject"], target);
        assert!(follow["record"]["createdAt"].is_string());
        let block = creates
            .iter()
            .find(|body| body["collection"] == graph::BLOCK_COLLECTION)
            .expect("a block record was created");
        assert_eq!(block["record"]["$type"], graph::BLOCK_COLLECTION);
        assert_eq!(block["record"]["subject"], target);

        let deletes: Vec<serde_json::Value> = requests
            .iter()
            .filter(|r| r.path == "/xrpc/com.atproto.repo.deleteRecord")
            .map(|r| serde_json::from_str(&r.body).unwrap())
            .collect();
        assert_eq!(deletes.len(), 4, "two follows and two blocks: {deletes:?}");
        for rkey in ["oldfollow", "oldblock"] {
            assert!(
                deletes.iter().any(|body| body["rkey"] == rkey),
                "{rkey} was deleted: {deletes:?}"
            );
        }
        assert_eq!(
            deletes
                .iter()
                .filter(|body| body["collection"] == graph::FOLLOW_COLLECTION)
                .count(),
            2
        );
        assert_eq!(
            deletes
                .iter()
                .filter(|body| body["collection"] == graph::BLOCK_COLLECTION)
                .count(),
            2
        );

        let mutes: Vec<_> = requests
            .iter()
            .filter(|r| r.path.starts_with("/xrpc/app.bsky.graph."))
            .collect();
        assert_eq!(mutes.len(), 2, "muteActor + unmuteActor");
        assert!(mutes.iter().all(|r| r.authorized));
        assert!(
            mutes
                .iter()
                .any(|r| r.path == "/xrpc/app.bsky.graph.muteActor")
        );
        assert!(
            mutes
                .iter()
                .any(|r| r.path == "/xrpc/app.bsky.graph.unmuteActor")
        );

        // Undoing a relationship that is not there fails with the reason.
        command_tx
            .send(Command::GraphWrite {
                action: "unfollow".into(),
                subject: target.into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("not following"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        // A self-action is refused before any HTTP call.
        let before = pds.non_poll_requests().len();
        command_tx
            .send(Command::GraphWrite {
                action: "follow".into(),
                subject: "did:plc:stubuser".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => {
                assert!(message.contains("your own account"), "{message}")
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(
            pds.non_poll_requests().len(),
            before,
            "a self-action does not touch the network"
        );

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn interactions_resolve_the_target_and_publish_records() {
        let pds = StubPds::start(false);
        let dir = temp_dir("interactions");
        write_config(&dir, &test_config(pds.url.clone()));
        let (command_tx, event_rx, handle) =
            spawn_worker_with_resolver(dir.clone(), stub_resolver(&pds.url));

        command_tx.send(Command::Login).unwrap();
        let _ = wait_for(&event_rx, |e| {
            matches!(e, Event::Session(SessionState::LoggedIn { .. }))
        });

        // A target post that is itself a reply in a thread.
        pds.seed_record(
            interactions::POST_COLLECTION,
            "target1",
            serde_json::json!({
                "$type": interactions::POST_COLLECTION,
                "text": "parent post",
                "reply": {
                    "root": {"uri": "at://did:plc:root/app.bsky.feed.post/root1", "cid": STUB_CIDS[1]},
                    "parent": {"uri": "at://did:plc:root/app.bsky.feed.post/parent1", "cid": STUB_CIDS[1]},
                },
            }),
        );
        let target = "at://did:plc:target/app.bsky.feed.post/target1";

        for command in [
            Command::Like { uri: target.into() },
            Command::Repost { uri: target.into() },
        ] {
            command_tx.send(command).unwrap();
            match wait_for(&event_rx, |e| matches!(e, Event::Posted { .. })) {
                Event::Posted { uri } => assert!(uri.starts_with("at://did:plc:stubuser/")),
                other => panic!("expected Posted, got {other:?}"),
            }
        }
        command_tx
            .send(Command::Reply {
                uri: target.into(),
                text: "nice thread".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Posted { .. })) {
            Event::Posted { uri } => assert!(uri.contains(interactions::POST_COLLECTION)),
            other => panic!("expected Posted, got {other:?}"),
        }

        // A non-post target fails before any record is written.
        let creates_before = pds
            .requests()
            .iter()
            .filter(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .count();
        command_tx
            .send(Command::Like {
                uri: "at://did:plc:target/app.bsky.feed.like/1".into(),
            })
            .unwrap();
        match wait_for(&event_rx, |e| matches!(e, Event::Failed { .. })) {
            Event::Failed { message } => assert!(message.contains("want a post"), "{message}"),
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(
            pds.requests()
                .iter()
                .filter(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
                .count(),
            creates_before,
            "no record for a non-post target"
        );

        let creates: Vec<serde_json::Value> = pds
            .requests()
            .iter()
            .filter(|r| r.path == "/xrpc/com.atproto.repo.createRecord")
            .map(|r| serde_json::from_str(&r.body).unwrap())
            .collect();
        let by_collection = |collection: &str| {
            creates
                .iter()
                .find(|body| body["collection"] == collection)
                .unwrap_or_else(|| panic!("no createRecord for {collection}: {creates:?}"))
        };

        let like = by_collection(interactions::LIKE_COLLECTION);
        assert_eq!(like["record"]["$type"], interactions::LIKE_COLLECTION);
        assert_eq!(like["record"]["subject"]["uri"], target);
        assert_eq!(like["record"]["subject"]["cid"], STUB_CIDS[0]);

        let repost = by_collection(interactions::REPOST_COLLECTION);
        assert_eq!(repost["record"]["subject"]["uri"], target);

        let reply = by_collection(interactions::POST_COLLECTION);
        assert_eq!(reply["record"]["text"], "nice thread");
        assert_eq!(reply["record"]["reply"]["parent"]["uri"], target);
        assert_eq!(
            reply["record"]["reply"]["root"]["uri"],
            "at://did:plc:root/app.bsky.feed.post/root1"
        );

        // The target reads were unauthenticated.
        let reads: Vec<_> = pds
            .requests()
            .into_iter()
            .filter(|r| r.path.starts_with("/xrpc/com.atproto.repo.getRecord"))
            .collect();
        assert_eq!(reads.len(), 3, "one per interaction");
        assert!(reads.iter().all(|r| !r.authorized));

        command_tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
    }
}

#[cfg(test)]
mod name_override_tests {
    use super::{NameOverrides, valid_minecraft_name};

    #[test]
    fn name_rule_matches_atpcraft() {
        assert!(valid_minecraft_name("Alex_01"));
        assert!(valid_minecraft_name("abcdefghijklmnop"));
        assert!(!valid_minecraft_name(""));
        assert!(!valid_minecraft_name("abcdefghijklmnopq"));
        assert!(!valid_minecraft_name("no spaces"));
        assert!(!valid_minecraft_name("dash-name"));
        assert!(!valid_minecraft_name("émoji"));
    }

    #[test]
    fn overrides_round_trip_and_omit_unset_fields() {
        let set = NameOverrides {
            display: Some("Chat".into()),
            profile: None,
        };
        let raw = serde_json::to_string(&set).unwrap();
        assert_eq!(raw, r#"{"display":"Chat"}"#);
        let back: NameOverrides = serde_json::from_str(&raw).unwrap();
        assert_eq!(back, set);
        assert!(!back.is_empty());
        assert!(NameOverrides::default().is_empty());
    }
}
