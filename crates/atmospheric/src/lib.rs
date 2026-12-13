//! AT Protocol client logic for the atmospheric Horizon mod.
//!
//! Everything in this crate builds and tests without a game: no Horizon
//! imports, no mixin declarations, only the protocol side. The game side (the
//! injected `runtime` module, kept std-only) talks to this crate through the
//! command/event channels owned by [`worker`], which is the only place that
//! performs network or disk I/O.

mod account;
pub mod almanac;
mod base;
mod card;
pub mod colibri;
pub mod decision;
pub mod deed;
pub mod poll;
pub mod relay;
mod rpg;
mod social;
pub mod standin;
pub mod warrant;
pub mod waymark;
pub mod weather;
pub mod worker;

pub use account::{identity, oauth, plc, proof, session};
pub use base::{config, error, records, signing, tid};
pub use card::{digest, record};
pub use social::{
    actions, chats, graph, interactions, labeler, labels, lists, notifications, presence, profiles,
    servers, skins, triggers,
};

pub use config::{Config, ImagePostTarget, WarrantIssuer};
pub use error::AtmosphericError;
use serde::{Deserialize, Serialize};

/// One online player in an M42 whitelist sweep: the canonical UUID the
/// identity service resolves to a DID, and the name shown on a kick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SweepPlayer {
    pub player_uuid: String,
    pub player_name: String,
}

/// One player's live status, as read by a live sweep (M69).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveStatusEntry {
    pub player_uuid: String,
    pub live: bool,
}

/// One online player in an M61/M62 label sweep: the UUID and name the identity
/// service resolves, plus the op level and vanilla statistics captured locally
/// by the game tick. None of these fields is sent to the labeler; only the
/// resulting label values are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelerPlayer {
    pub player_uuid: String,
    pub player_name: String,
    pub admin: bool,
    pub play_time_ticks: u64,
    pub mob_kills: u64,
    pub deaths: u64,
    pub dragon_kills: u64,
}

/// One opaque player-data aspect carried between the game and the worker
/// (M63). `data` is standard base64; the worker uploads the decoded bytes as
/// an atpcraft aspect blob (`inventory`, `ender_chest`, `equipment`,
/// `advancements` or `stats`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerAspect {
    pub name: String,
    pub data: String,
}

/// One item discovery the server can publish as an `equipment.rpg.give`
/// attestation and, for the linked local account, an `equipment.rpg.item`
/// record (M63). The game computes the key exactly as atpcraft's
/// `DiscoveryKey` does, so repeated scans replace the same records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpgDiscovery {
    /// Stable key and player record key (at most 50 characters).
    pub key: String,
    /// Registry id, e.g. `minecraft:diamond_sword`.
    pub item_id: String,
    /// Display name (`title`).
    pub title: String,
    /// True when the discovery came from a custom-named stack.
    pub renamed: bool,
}

/// The state of one player's linked ATProto session, as reported to the
/// requesting player's client companion. It deliberately carries no token,
/// DPoP key or capability URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlayerSessionState {
    /// The UUID has no link in the identity service.
    NotLinked,
    /// The player has no session yet.
    LoggedOut,
    /// An OAuth flow is in progress for this player.
    LoggingIn,
    /// The player's linked DID is authenticated.
    LoggedIn { did: String, handle: String },
    /// Login or a write failed. The message is HUD-safe and URL-redacted.
    Failed { message: String },
}

/// What the game side asks the worker thread to do.
// Serde: the sidecar worker binary (M17) reads/writes these as newline-
// delimited JSON over stdio, externally tagged (the serde default):
// `"Login"`, `{"PostText":{"text":"…"}}` — the game-side module hand-rolls
// exactly this shape without serde.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Command {
    /// Log in with the configured credentials (app-password flow).
    Login,
    /// Log in with localhost OAuth (M8): resolve the handle, open the browser
    /// at the authorization server, and exchange the loopback redirect.
    LoginOAuth { handle: String },
    /// Log in a separate server account with localhost OAuth (M25): the
    /// account atpcraft uses for its labeler, Colibri service auth, RPG
    /// attestations and server-side gate. Its session is persisted apart from
    /// the player session.
    LoginServerOAuth { handle: String },
    /// Report the server account's session state (M25).
    ServerAccountStatus,
    /// Report whether the server account's DID document publishes the labeler
    /// key (`#atproto_label`) and endpoint (`#atproto_labeler`), and whether
    /// they match the labeler service's announced identity (M60).
    LabelerIdentityStatus,
    /// Read the labeler's counts (`/atpcraft labeler status`) through the
    /// identity service's admin token: labels emitted, labels active now and
    /// live subscribers.
    LabelerStatus { player_uuid: String },
    /// Ask the server account's PDS to email a one-time PLC operation token
    /// (`com.atproto.identity.requestPlcOperationSignature`, M60).
    RequestLabelerPlcSignature,
    /// Sign and submit the PLC operation that publishes the labeler identity
    /// in the server account's DID document (M60). `token` is the one-time
    /// token from the account's email; it may be empty when the PDS does not
    /// require one.
    SubmitLabelerPlcUpdate { token: String },
    /// Drop the server account session and delete its persisted refresh token
    /// (M25).
    LogoutServerAccount,
    /// Replace the settings file with these settings.
    SaveConfig { config: Box<Config> },
    /// Post plain text to Bluesky.
    PostText { text: String },
    /// Upload an image file and post it as an embedded image. `automatic`
    /// marks screenshot-hook posts, which the worker only publishes when
    /// `post_screenshots` is enabled; the manual keybind sends false (#182).
    PostImage {
        path: String,
        alt_text: String,
        text: Option<String>,
        automatic: bool,
    },
    /// Poll notifications now (the worker also does this on a timer).
    RefreshNotifications,
    /// Publish a chat message as an `at.atpcraft.player.chat` record
    /// (atpcraft port). `automatic` marks hook-originated messages, which the
    /// worker only publishes when `post_chat_messages` is enabled; explicit
    /// ones (the `/atmospheric chat` command) always publish.
    PostChat { message: String, automatic: bool },
    /// Start the Colibri bridge (M26) as the server account.
    ColibriStart,
    /// Reconnect the Colibri event stream while keeping the bridge active
    /// (M31). The worker re-mints the service-auth token; membership and
    /// profile state are unchanged.
    ColibriReconnect,
    /// Stop the Colibri bridge and drop its stream.
    ColibriStop,
    /// Report whether the bridge is active and connected.
    ColibriStatus,
    /// Publish one message into the bridged channel as the player (M26).
    /// `automatic` marks the chat-hook mirror; a missing bridge is silent for
    /// those, while the explicit command reports the failure.
    ColibriSend { text: String, automatic: bool },
    /// Relay one server broadcast line into the bridged channel as the server
    /// account (M28). The hook has already classified it; the worker silently
    /// ignores it when the bridge or server notices are off.
    ColibriNotice { text: String },
    /// Mark a server line as handled by the Colibri presence fallback (M29):
    /// `kind` is `join` or `leave`, or `None` for a blank/hidden line.
    ColibriHandled { kind: Option<String> },
    /// A join or leave connection event for the presence fallback (M29). The
    /// game side has already localized `text`; the worker waits 3 seconds and
    /// writes it only when no matching broadcast line arrived.
    ColibriPresence { kind: String, text: String },
    /// A player joined the server (M37). While the bridge is active, the
    /// worker resolves the UUID through the optional identity service and
    /// checks the linked account's Colibri actor profile.
    ColibriPlayerJoined {
        player_uuid: String,
        player_name: String,
    },
    /// Claim a server-side identity pairing code as the logged-in player
    /// (M36). The worker posts only the code, its DID and optional handle to
    /// `server_api_url`; success is reported as a status line.
    ClaimServerLink { code: String },
    /// Start M39 browser linking for an online player. The worker asks the
    /// identity service for a one-time URL using the authenticated
    /// `server_link_token`; the browser OAuth result binds this UUID.
    StartBrowserLink {
        player_uuid: String,
        player_name: String,
    },
    /// Start M64 browser skin uploading for an online, already-linked player.
    /// The worker asks the identity service for a one-time URL; the browser
    /// OAuth result is bound to this UUID and checked against the link.
    StartSkinUpload {
        player_uuid: String,
        player_name: String,
    },
    /// Publish the player's state as an `at.atpcraft.player.snapshot` record,
    /// endorsed with the mod's own Ed25519 key (atpcraft port, M6). An empty
    /// `summary.username` is filled from the configured identifier.
    PostSnapshot { summary: records::SnapshotSummary },
    /// Publish a player-data snapshot with opaque aspect blobs (M63). The
    /// worker checks that `player_uuid` is linked to the logged-in DID, so a
    /// player can only publish their own state, then uploads each aspect and
    /// signs the snapshot. `data` is standard base64. `automatic` marks a
    /// logout-hook capture (M68): the worker ignores it silently when automatic
    /// sync is off, while an explicit command always runs.
    PostPlayerData {
        player_uuid: String,
        player_name: String,
        summary: records::SnapshotSummary,
        aspects: Vec<PlayerAspect>,
        automatic: bool,
    },
    /// Fetch the logged-in account's latest verified snapshot and download its
    /// supported aspect blobs for `player_uuid` (M63). The link must point at
    /// the worker's own DID; this is the self-service restore half. `automatic`
    /// marks a join-hook restore (M68), gated the same way as `PostPlayerData`.
    FetchPlayerData {
        player_uuid: String,
        player_name: String,
        automatic: bool,
    },
    /// Publish RPG item discoveries (M63). The worker checks the UUID-to-DID
    /// link, writes each `equipment.rpg.give` attestation from the server
    /// account and each `equipment.rpg.item` record from the player's own
    /// account, up to `rpg_items_max_per_scan` new keys.
    PublishRpgItems {
        player_uuid: String,
        player_name: String,
        discoveries: Vec<RpgDiscovery>,
    },
    /// Publish the player's skin (and optional cape) as an
    /// `at.atpcraft.player.skin` record, endorsed with the mod's own Ed25519
    /// key and upserted at the key id (atpcraft port, M9). `None` paths fall
    /// back to the configured `skin_path`/`cape_path`; `model` is
    /// "default" or "slim".
    PostSkin {
        skin_path: Option<String>,
        cape_path: Option<String>,
        model: String,
    },
    /// Publish/refresh the account's server profile
    /// (`at.atpcraft.server.profile` at rkey `self`, atpcraft port, M10).
    /// Identity fields come from the settings file; the signing key block is
    /// the mod's persisted Ed25519 key.
    PostServerProfile,
    /// Publish/refresh the server profile from the separate server account
    /// (M25), the atpcraft ownership model, instead of the player account.
    PostServerProfileAsServer,
    /// Publish/refresh the server card (#191, M69): the typed, liveness-
    /// checked manifest from the new card scope, written by the server account
    /// at a fixed record key so the commit recency doubles as the liveness.
    /// Identity fields come from the settings file; the population counts are
    /// reported by the game side; the record is validated before it is sent.
    PublishServerCard {
        players_online: u32,
        players_max: Option<u32>,
    },
    /// Fetch the member DIDs of a public Bluesky list — the read side of
    /// atpcraft's join gate (M11). The reference is an
    /// `at://…/app.bsky.graph.list/<rkey>` URI or a bsky.app list URL.
    FetchList { reference: String },
    /// The join-gate decision (M15): is `subject` (a DID or handle) on the
    /// list `list` (an AT-URI or bsky.app list URL)? Fail-closed like
    /// atpcraft's gate: any error is reported as a deny-with-reason.
    /// Unauthenticated AppView read — works logged out.
    CheckGate { list: String, subject: String },
    /// Decide one joining player's gate admission (M38): resolve the UUID
    /// through the identity service and check the linked DID against the
    /// configured list. The runtime waits for the matching decision at login.
    /// An unlinked player also gets a one-time browser link URL when the
    /// server has `server_link_token` configured (M40).
    JoinGateCheck {
        request_id: u64,
        player_uuid: String,
        player_name: String,
    },
    /// Sweep the online players against the join gate (M42). The worker
    /// re-reads the configured list once and resolves each player's UUID
    /// through the identity service, then reports the linked players whose DID
    /// has left the list. The game side throttles this to
    /// `join_gate_sweep_seconds`.
    JoinGateSweep { players: Vec<SweepPlayer> },
    /// Read each online linked player's live status (M69). The game side
    /// throttles this to every 30 seconds, as atpcraft does.
    LiveSweep { players: Vec<SweepPlayer> },
    /// A player disconnected (M61): negate their `online` label.
    LabelerPlayerLeft { player_uuid: String },
    /// Re-evaluate the online players' labels (M61/M62). A join or the
    /// once-a-minute tick sweep sends this with the op level and vanilla
    /// statistics captured locally. The worker refreshes stale `player` badges,
    /// asserts the status and milestone labels the state justifies, and negates
    /// the ones it does not. `vip` and `donor` are never touched.
    LabelerSweep { players: Vec<LabelerPlayer> },
    /// Read a player's `at.atpcraft.player.chat` records (their mirrored
    /// in-game chat history) from their own PDS (M16, the read side of the
    /// M5 chat mirror). Chat records are unsigned by design, so there is no
    /// endorsement to verify. Unauthenticated — works logged out.
    FetchChat { subject: String },
    /// Read generic records from any collection in a subject's own PDS
    /// (M44). Works logged out, unauthenticated.
    FetchRecords { subject: String, collection: String },
    /// Check a joining player's linked Bluesky profile for their display name
    /// and pronouns (M45): resolve the UUID through the identity service and
    /// read the profile unauthenticated. Works logged out.
    /// Set (`name` is `Some`) or reset (`None`) an atpcraft-style name
    /// override for a player (`field`: `display`, `profile` or `all`). The
    /// override is stored locally and never written to the player's PDS.
    NameOverride {
        player_uuid: String,
        player_name: String,
        field: String,
        name: Option<String>,
    },
    /// Read a player's name overrides and Bluesky handle (`/atpcraft name info`).
    NameInfo {
        player_uuid: String,
        player_name: String,
    },
    CheckPlayerProfile {
        player_uuid: String,
        player_name: String,
    },
    /// Read the labels on a subject (M12, labeler read side): an AT-URI, a
    /// DID, a handle, or a bsky.app profile/post/list URL. Labels come from
    /// the subject's AppView view (`labels` field). Works logged out.
    FetchLabels { subject: String },
    /// Query a labeler directly (M12, labeler read side): resolve the
    /// labeler's `#atproto_labeler` DID-doc service endpoint and page
    /// `com.atproto.label.queryLabels` for `subject` (an AT-URI/DID/handle;
    /// `None` means the logged-in account's own DID). Works logged out when
    /// `subject` is given.
    FetchLabelerLabels {
        labeler: String,
        subject: Option<String>,
    },
    /// Read a player's latest `at.atpcraft.player.snapshot` record from their
    /// own PDS and verify its endorsement (M13, atpcraft presence read side).
    /// The subject is a DID or a handle. Works logged out: the read is an
    /// unauthenticated `com.atproto.repo.listRecords` against the subject's
    /// PDS.
    FetchPlayer { subject: String },
    /// Read an account's Bluesky profile (M24, atpcraft profile pronouns):
    /// `app.bsky.actor.getProfile` from the AppView plus the direct
    /// `app.bsky.actor.profile` record at rkey `self` from the account's own
    /// PDS. The direct record's `pronouns` wins when the read succeeds, even
    /// when the field is absent; a failed read falls back to the AppView.
    /// The subject is a DID or a handle. Unauthenticated — works logged out.
    FetchProfile { subject: String },
    /// Update one text field of the logged-in account's Bluesky profile
    /// (`app.bsky.actor.profile` at rkey `self`, M65). `field` is `name`,
    /// `description` or `pronouns`; an empty `value` clears it. Every other
    /// field in the record is preserved.
    SetProfileField { field: String, value: String },
    /// Upload a local PNG or JPEG as the logged-in account's avatar or banner
    /// (`app.bsky.actor.profile` at rkey `self`, M66). `field` is `avatar` or
    /// `banner`; the image is capped at the profile lexicon's 1,000,000 bytes.
    /// Every other field in the record is preserved.
    SetProfileImage { field: String, path: String },
    /// Read a player's latest `at.atpcraft.player.skin` record from their own
    /// PDS, verify its endorsement, and — only when it verifies — download
    /// the skin/cape blobs into the mod's storage folder (M14, the atpcraft
    /// skin-sync read side). The subject is a DID or a handle; the reads are
    /// unauthenticated, so this works logged out.
    FetchPlayerSkin { subject: String },
    /// Read another account's `at.atpcraft.server.profile` record from their
    /// own PDS and verify its signing key against trusted keys (M19, the
    /// read side of M10). The subject is a DID or a handle; the read is
    /// unauthenticated — works logged out.
    FetchServerProfile { subject: String },
    /// Read a server's published card (#191, M69 read side) from its own
    /// PDS and assess its liveness from the record's recency. The subject
    /// is a DID or a handle; the read is unauthenticated — works logged out.
    FetchServerCard { subject: String },
    /// Read a published Counting Stones tally (#193) from the subject's own
    /// PDS and verify its signature and structure. The subject is a DID or a
    /// handle; the read is unauthenticated — works logged out.
    FetchPoll { subject: String },
    /// Read a player's active cosmetic warrants (#192) from the pinned
    /// issuers in config, verifying each signature before showing a line.
    /// The subject is a DID or a handle; the read is unauthenticated.
    FetchWarrants { subject: String },
    /// Verify a player's handle cryptographically (#185): issues a fresh
    /// nonce, writes it as a throwaway record through the linked PDS session,
    /// then verifies the resulting signed commit against the PLC-anchored key
    /// and checks that handle resolution agrees in both directions. The
    /// subject is a DID or handle; the write needs an authenticated session.
    VerifyHandle { subject: String },
    /// Open a Counting Stones poll (#193). `poll_id` is a caller-chosen local
    /// key (any short non-empty token); the worker keeps the ballot box in
    /// memory. One DID gets one vote, resolved from the player's identity link.
    OpenPoll {
        poll_id: String,
        question: String,
        options: Vec<String>,
        closes_at: String,
    },
    /// Cast a vote in an open poll (#193). The worker resolves the player's
    /// linked DID; the choice is an index into the poll's options and is never
    /// published next to the DID.
    VotePoll {
        poll_id: String,
        player_uuid: String,
        player_name: String,
        choice: u16,
    },
    /// Close a poll and publish its signed tally (#193). The worker writes one
    /// record to the logged-in account's PDS and keeps the private receipts in
    /// memory for retrieval by each voter.
    ClosePoll { poll_id: String },
    /// Retrieve the caller's private receipt for a published poll (#193). The
    /// worker resolves the linked DID and returns only that voter's receipt;
    /// the choice is never published next to a DID on the PDS.
    PollReceipt {
        poll_id: String,
        player_uuid: String,
        player_name: String,
    },
    /// Read one of an account's public social graphs (M20): `kind` is
    /// "follows", "followers", "blocks" or "mutes", and `subject` is a DID
    /// or a handle. Unauthenticated AppView read — works logged out.
    FetchGraph { kind: String, subject: String },
    /// Write one relationship (M23): `action` is "follow", "unfollow",
    /// "block", "unblock", "mute" or "unmute", and `subject` is a DID or a
    /// handle. Requires a session.
    GraphWrite { action: String, subject: String },
    /// Reply to a post (M21): publish an `app.bsky.feed.post` whose
    /// `reply` root/parent strong refs point at the target thread. The
    /// target is an `at://…/app.bsky.feed.post/<rkey>` URI or a bsky.app
    /// post URL; its CID is read unauthenticated from the author's PDS.
    Reply { uri: String, text: String },
    /// Like a post (M21): publish an `app.bsky.feed.like` strong-ref record.
    Like { uri: String },
    /// Repost a post (M21): publish an `app.bsky.feed.repost` strong-ref
    /// record.
    Repost { uri: String },
    /// Post the player's death message to Bluesky (only when
    /// `post_death_messages` is enabled).
    PostDeathMessage { text: String },
    /// Post the player's advancement/achievement announcement (only when
    /// `post_achievement_messages` is enabled).
    PostAchievement { text: String },
    /// Log out: drop the session and delete the persisted refresh token.
    Logout,
    /// Shut the worker thread down.
    Shutdown,

    // --- Additive per-player sessions for the Fabric client companion. ---
    // The worker remains the only holder of ATProto credentials. These
    // commands never carry a token, DID assertion or file path; the worker
    // checks every write against the identity service's UUID -> DID link.
    /// Start a localhost OAuth login bound to one player's UUID.
    PlayerSessionStart {
        request_id: u64,
        player_uuid: String,
        player_name: String,
        handle: String,
    },
    /// Report one player's session state.
    PlayerSessionStatus {
        request_id: u64,
        player_uuid: String,
        player_name: String,
    },
    /// The chat `/bluesky status` read: the player's linked account and session.
    BlueskyStatus {
        player_uuid: String,
        player_name: String,
    },
    /// Log out and forget one player's persisted session.
    PlayerSessionLogout {
        request_id: u64,
        player_uuid: String,
    },
    /// Publish a text post as the player's linked account.
    PlayerPostText {
        request_id: u64,
        player_uuid: String,
        player_name: String,
        text: String,
    },
    /// Publish a screenshot whose PNG bytes came from the player's client.
    /// The worker never reads a path supplied by a game client.
    PlayerPostImage {
        request_id: u64,
        player_uuid: String,
        player_name: String,
        png_base64: String,
        alt_text: String,
        text: Option<String>,
        automatic: bool,
    },
    /// Publish the player's ATProto snapshot from their own session.
    PlayerPostSnapshot {
        request_id: u64,
        player_uuid: String,
        player_name: String,
    },
    /// Fetch the player's verified snapshot aspects for the client HUD.
    PlayerFetchPlayerData {
        request_id: u64,
        player_uuid: String,
        player_name: String,
    },
    /// Publish a skin record from PNG bytes supplied by the player's client.
    PlayerPublishSkin {
        request_id: u64,
        player_uuid: String,
        player_name: String,
        png_base64: String,
        cape_base64: Option<String>,
        model: String,
    },
}

/// What the worker thread reports back to the game side.
// Serde: same sidecar wire format as [`Command`] (M17).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Event {
    /// A free-form HUD status line (M29 uses it for the pending-approval
    /// notice after a new Colibri membership is created).
    Status(String),
    /// Session health, mirrored on the HUD.
    Session(session::SessionState),
    /// The separate server account's session (M25). `handle` and `did` are
    /// present whenever the account is known, including while logging in.
    ServerAccount {
        state: session::SessionState,
        handle: Option<String>,
        did: Option<String>,
    },
    /// A record was written; carries its `at://` URI.
    Posted { uri: String },
    /// Something failed; carries a HUD-friendly message.
    Failed { message: String },
    /// The OAuth authorize URL to open in a browser (M8); the worker also
    /// tries to open it itself.
    OAuthAuthorize { url: String },
    /// The latest notification digest for the HUD panel.
    Notifications {
        items: Vec<notifications::NotificationDigest>,
    },
    /// The members of a fetched Bluesky list (M11): the AT-URI and the
    /// member DIDs, in page order.
    ListMembers { list: String, members: Vec<String> },
    /// The join-gate decision (M15): the resolved list AT-URI, the subject's
    /// DID, and whether the DID is on the list.
    GateDecision {
        list: String,
        subject: String,
        allowed: bool,
    },
    /// Whether the server join gate is armed (M38), the configured list, and
    /// how often the online sweep re-reads it (M42, seconds; `0` is off). The
    /// runtime caches this so a login can fail closed before placement and the
    /// tick hook can throttle the sweep.
    JoinGateState {
        enabled: bool,
        list: String,
        sweep_seconds: u64,
    },
    /// The admission decision for one `JoinGateCheck` (M38). `message` is the
    /// refusal shown on the disconnect screen; empty when allowed.
    JoinGateDecision {
        request_id: u64,
        allowed: bool,
        message: String,
    },
    /// Linked online players whose DID has left the join-gate list (M42). The
    /// game side disconnects each. Nothing is sent when the sweep is clean or
    /// the list read failed, so a transient failure never kicks anyone.
    JoinGateKicks { players: Vec<SweepPlayer> },
    /// The live status of each linked player the sweep could read (M69).
    /// Players whose record could not be read are left out, so their
    /// membership is unchanged.
    LiveStatus { players: Vec<LiveStatusEntry> },
    /// The smoothed Relay Wind band for the latest completed one-minute window
    /// (#184). Sent only when `relay_wind_enabled` is on; additive, so existing
    /// events are unchanged.
    RelayWind {
        intensity: weather::intensity::Intensity,
    },
    /// A player's chat history (M16): the DID (`subject`), the PDS it was
    /// read from (`via`), the total parseable record count, and the newest
    /// few messages (oldest first). Chat records carry no endorsement, so
    /// there is no verdict — they are plain records in the author's repo.
    ChatHistory {
        subject: String,
        via: String,
        total: usize,
        items: Vec<chats::ChatDigest>,
    },
    /// Generic records from any collection in a subject's PDS (M44):
    /// the DID (`subject`), the PDS (`via`), the collection, the total record
    /// count, and the newest few records as compact JSON strings (oldest first).
    RecordsHistory {
        subject: String,
        via: String,
        collection: String,
        total: usize,
        items: Vec<String>,
    },
    /// A linked joining player's in-game nickname (M45/M47): the canonical
    /// UUID, the Minecraft name, and the composed nickname to show. The worker
    /// never emits a nickname equal to the Minecraft name.
    PlayerProfile {
        player_uuid: String,
        player_name: String,
        nickname: String,
        /// The chat display-name override (`/atpcraft name display`), when set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_name: Option<String>,
        /// The tab-list name override (`/atpcraft name profile`), when set.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tab_name: Option<String>,
    },
    /// The labeler's counts for `/atpcraft labeler status`: the labeler DID,
    /// labels ever emitted, labels active now and live subscribers.
    LabelerStatus {
        player_uuid: String,
        did: String,
        labels_emitted: u64,
        active_labels: u64,
        subscribers: u64,
    },
    /// The result of a name override: the field, the name now set (`None`
    /// after a reset), or the reason it was refused.
    NameOverride {
        player_uuid: String,
        player_name: String,
        field: String,
        name: Option<String>,
        error: Option<String>,
    },
    /// The name overrides and Bluesky handle for a player.
    NameInfo {
        player_uuid: String,
        player_name: String,
        display: Option<String>,
        profile: Option<String>,
        handle: Option<String>,
    },
    /// The labels found on a subject (M12, labeler read side): the subject
    /// (AT-URI or DID), where the labels came from (`via`: the AppView URL or
    /// the labeler's endpoint), and the labels themselves.
    Labels {
        subject: String,
        via: String,
        labels: Vec<labels::LabelDigest>,
    },
    /// The latest snapshot record of a player (M13, presence read side): the
    /// DID (`subject`), the PDS it was read from (`via`), and the digest with
    /// its endorsement verdict (`None` when the repo has no snapshot
    /// records).
    PlayerSnapshot {
        subject: String,
        via: String,
        // Boxed: PlayerDigest is the enum's largest variant.
        snapshot: Box<Option<presence::PlayerDigest>>,
    },
    /// Downloaded aspects from the logged-in account's latest verified
    /// snapshot (M63), for the game to apply to an online player. Each
    /// `data` value is standard base64.
    PlayerDataRestore {
        player_uuid: String,
        player_name: String,
        version: i64,
        aspects: Vec<PlayerAspect>,
    },
    /// An account's profile (M24, atpcraft profile pronouns): the resolved DID
    /// (`subject`), the PDS the direct record was read from (`via`), and the
    /// digest. The digest combines the AppView profile with the direct record,
    /// with atpcraft's pronoun precedence already applied.
    Profile {
        subject: String,
        via: String,
        profile: Box<profiles::ProfileDigest>,
    },
    /// One field of the logged-in account's profile was updated (M65/M66).
    ProfileUpdated { field: String, uri: String },
    /// The latest skin record of a player (M14, skin-sync read side): the DID
    /// (`subject`), the PDS it was read from (`via`), and the digest with its
    /// endorsement verdict and any downloaded blobs (`None` when the repo has
    /// no skin records).
    PlayerSkin {
        subject: String,
        via: String,
        // Boxed: SkinDigest is one of the event enum's largest variants.
        skin: Box<Option<skins::SkinDigest>>,
    },
    /// The latest server profile of an account (M19, the read side of M10):
    /// the DID (`subject`), the PDS it was read from (`via`), and the digest
    /// with its signing-key trust verdict (`None` when the repo has no
    /// server profile).
    ServerProfile {
        subject: String,
        via: String,
        // Boxed: ServerDigest is one of the event enum's largest variants.
        profile: Box<Option<servers::ServerDigest>>,
    },
    /// A server's published card (#191, M69 read side): the resolved DID
    /// (`subject`), the PDS it was read from (`via`), and the digest with
    /// its liveness verdict (`None` when the repo has no valid card).
    ServerCard {
        subject: String,
        via: String,
        // Boxed: CardDigest carries the typed record, one of the event
        // enum's larger variants.
        card: Box<Option<digest::CardDigest>>,
    },
    /// A published Counting Stones tally (#193): the resolved DID
    /// (`subject`), the PDS it was read from (`via`), and the digest. The
    /// digest carries the question, choices, aggregate tally and a verdict
    /// on the server's signature; `None` when the repo has no valid record.
    PollResult {
        subject: String,
        via: String,
        // Boxed: PollDigest carries the full typed record.
        poll: Box<Option<poll::digest::PollDigest>>,
    },
    /// A player's active cosmetic warrants (#192): the resolved DID, the PDS
    /// they were read from, and the verified name-plate lines (`None` when no
    /// issuers are configured or the repo has no valid warrants).
    WarrantResult {
        subject: String,
        via: String,
        warrants: Option<Vec<warrant::digest::WarrantLine>>,
    },
    /// A PLC-verified handle plaque (#185): the subject, the verified handle
    /// and DID, and the fresh commit revision. `None` when verification
    /// failed. This proves PDS repository custody, not human custody.
    HandleProofResult {
        subject: String,
        proof: Option<proof::HandleProof>,
    },
    /// A Counting Stones poll was opened (#193): the local id, question,
    /// choices and close time.
    PollOpened {
        poll_id: String,
        question: String,
        options: Vec<String>,
        closes_at: String,
    },
    /// A vote was accepted (#193): the poll id and the voter's linked DID.
    /// The choice is deliberately absent, so a shared event stream never
    /// pairs an identity with a ballot.
    PollVote { poll_id: String, did: String },
    /// A poll was closed and its tally published (#193): the local id, the
    /// written AT-URI and the signed record.
    PollPublished {
        poll_id: String,
        uri: String,
        record: Box<poll::record::PollRecord>,
    },
    /// A voter's private receipt (#193), returned only to the caller who
    /// requested it. It carries the salted choice and Merkle proof — never
    /// publish it next to the DID on a public service.
    PollReceipt {
        poll_id: String,
        did: String,
        receipt: Box<poll::ballot::Receipt>,
    },
    /// One of an account's social graphs (M20): the relation (`kind`), the
    /// subject's resolved DID, the AppView it was read from (`via`), and the
    /// accounts in page order.
    SocialGraph {
        kind: String,
        subject: String,
        via: String,
        members: Vec<graph::GraphMember>,
    },
    /// A relationship was written (M23): the action (`follow`, `unfollow`,
    /// `block`, `unblock`, `mute` or `unmute`) and the subject's resolved DID.
    GraphChanged { action: String, subject: String },
    /// Colibri bridge state (M26/M34). `error` is set when the stream dropped;
    /// the worker reconnects, so it is a status line rather than a terminal
    /// error. `community` is the owning community's URI.
    Colibri {
        active: bool,
        connected: bool,
        channel: String,
        community: String,
        error: Option<String>,
    },
    /// One Colibri message for the game chat (M26).
    ColibriMessage { handle: String, text: String },
    /// The local player has no `social.colibri.actor.profile` record (M30);
    /// the runtime shows atpcraft's setup prompt with this URL in chat.
    ColibriProfileMissing { url: String },
    /// A linked joining player has no actor profile (M37). The runtime sends
    /// the setup prompt to that player, not to the local HUD.
    ColibriRemoteProfileMissing {
        player_uuid: String,
        player_name: String,
        url: String,
    },
    /// A new local-player Colibri membership needs moderator approval (M32);
    /// the runtime shows `message` in chat and the HUD.
    ColibriMembershipPending { message: String },
    /// A one-time browser link URL (M39) for `player_uuid`. The browser OAuth
    /// result is bound to that UUID, so the URL must only be shown to the
    /// player who requested it.
    BrowserLink {
        player_uuid: String,
        url: String,
        expires_at: u64,
    },
    /// A one-time browser skin-upload URL (M64) for `player_uuid`. The link is
    /// bound to the player's existing DID link and must only be shown to them.
    SkinUploadLink {
        player_uuid: String,
        url: String,
        expires_at: u64,
    },

    // --- Additive per-player session replies. ---
    /// The authorize URL for one player's OAuth flow. This is a capability
    /// URL: the Pumpkin plugin must send it only to `player_uuid`, never log
    /// it and never place it in kick, action-bar or HUD text.
    PlayerSessionAuthorize {
        request_id: u64,
        player_uuid: String,
        handle: String,
        url: String,
    },
    /// One player's session state, correlated with their status request.
    PlayerSessionStatus {
        request_id: u64,
        player_uuid: String,
        player_name: String,
        state: PlayerSessionState,
    },
    /// The answer to `Command::BlueskyStatus`, with the same state the companion sees.
    BlueskyStatus {
        player_uuid: String,
        player_name: String,
        state: PlayerSessionState,
    },
    /// One player's OAuth flow ended: ready for writes or URL-safe failure.
    PlayerSessionReady {
        request_id: u64,
        player_uuid: String,
        player_name: String,
        did: String,
        handle: String,
    },
    /// A failure bound to one player's request. `message` is URL-redacted.
    PlayerSessionFailed {
        request_id: u64,
        player_uuid: String,
        message: String,
    },
    /// A per-player write succeeded.
    PlayerPosted {
        request_id: u64,
        player_uuid: String,
        uri: String,
    },
    /// Verified snapshot aspects for one player's client companion.
    PlayerDataFetched {
        request_id: u64,
        player_uuid: String,
        player_name: String,
        version: i64,
        aspects: Vec<PlayerAspect>,
    },
    /// A skin image for the requesting player's client to apply locally.
    PlayerSkinImage {
        request_id: u64,
        player_uuid: String,
        did: String,
        png_base64: String,
        model: String,
    },
    /// A short status line for the requesting player's HUD.
    PlayerStatus {
        request_id: u64,
        player_uuid: String,
        text: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sidecar wire format (M17) is serde's externally tagged default; the
    /// game-side module hand-rolls exactly these shapes, so pin them here.
    #[test]
    fn command_wire_shapes() {
        assert_eq!(
            serde_json::to_string(&Command::Login).unwrap(),
            r#""Login""#
        );
        assert_eq!(
            serde_json::to_string(&Command::PostText {
                text: "hi \"there\"\n".into()
            })
            .unwrap(),
            r#"{"PostText":{"text":"hi \"there\"\n"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::PostImage {
                path: "/tmp/a.png".into(),
                alt_text: "alt".into(),
                text: None,
                automatic: false,
            })
            .unwrap(),
            r#"{"PostImage":{"path":"/tmp/a.png","alt_text":"alt","text":null,"automatic":false}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::PostChat {
                message: "m".into(),
                automatic: true,
            })
            .unwrap(),
            r#"{"PostChat":{"message":"m","automatic":true}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::PostAchievement { text: "t".into() }).unwrap(),
            r#"{"PostAchievement":{"text":"t"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::FetchLabelerLabels {
                labeler: "did:plc:x".into(),
                subject: None,
            })
            .unwrap(),
            r#"{"FetchLabelerLabels":{"labeler":"did:plc:x","subject":null}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::FetchPoll {
                subject: "did:plc:x".into()
            })
            .unwrap(),
            r#"{"FetchPoll":{"subject":"did:plc:x"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::FetchWarrants {
                subject: "did:plc:x".into()
            })
            .unwrap(),
            r#"{"FetchWarrants":{"subject":"did:plc:x"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::VerifyHandle {
                subject: "did:plc:x".into()
            })
            .unwrap(),
            r#"{"VerifyHandle":{"subject":"did:plc:x"}}"#
        );
        let summary = records::SnapshotSummary {
            username: "Steve".into(),
            dimension: "minecraft:overworld".into(),
            position: records::Position { x: 1, y: 64, z: -2 },
            health: "20".into(),
            food: 20,
            xp_level: 0,
            game_mode: "survival".into(),
            team: None,
            scores: None,
        };
        assert_eq!(
            serde_json::to_string(&Command::PostPlayerData {
                player_uuid: "uuid".into(),
                player_name: "Steve".into(),
                summary: summary.clone(),
                aspects: vec![PlayerAspect {
                    name: "stats".into(),
                    data: "e30=".into(),
                }],
                automatic: true,
            })
            .unwrap(),
            r#"{"PostPlayerData":{"player_uuid":"uuid","player_name":"Steve","summary":{"username":"Steve","dimension":"minecraft:overworld","position":{"x":1,"y":64,"z":-2},"health":"20","food":20,"xpLevel":0,"gameMode":"survival"},"aspects":[{"name":"stats","data":"e30="}],"automatic":true}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::FetchPlayerData {
                player_uuid: "uuid".into(),
                player_name: "Steve".into(),
                automatic: true,
            })
            .unwrap(),
            r#"{"FetchPlayerData":{"player_uuid":"uuid","player_name":"Steve","automatic":true}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::ColibriReconnect).unwrap(),
            r#""ColibriReconnect""#
        );
        assert_eq!(
            serde_json::to_string(&Command::LabelerIdentityStatus).unwrap(),
            r#""LabelerIdentityStatus""#
        );
        assert_eq!(
            serde_json::to_string(&Command::RequestLabelerPlcSignature).unwrap(),
            r#""RequestLabelerPlcSignature""#
        );
        assert_eq!(
            serde_json::to_string(&Command::SubmitLabelerPlcUpdate {
                token: "tok".into()
            })
            .unwrap(),
            r#"{"SubmitLabelerPlcUpdate":{"token":"tok"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::ClaimServerLink {
                code: "ABCD-EFGH".into()
            })
            .unwrap(),
            r#"{"ClaimServerLink":{"code":"ABCD-EFGH"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::StartBrowserLink {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Alex".into(),
            })
            .unwrap(),
            r#"{"StartBrowserLink":{"player_uuid":"00000000-0000-4000-8000-000000000001","player_name":"Alex"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::StartSkinUpload {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Alex".into(),
            })
            .unwrap(),
            r#"{"StartSkinUpload":{"player_uuid":"00000000-0000-4000-8000-000000000001","player_name":"Alex"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::ColibriHandled {
                kind: Some("join".into())
            })
            .unwrap(),
            r#"{"ColibriHandled":{"kind":"join"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::ColibriPresence {
                kind: "join".into(),
                text: "Alex joined the game".into(),
            })
            .unwrap(),
            r#"{"ColibriPresence":{"kind":"join","text":"Alex joined the game"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::ColibriPlayerJoined {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Alex".into(),
            })
            .unwrap(),
            r#"{"ColibriPlayerJoined":{"player_uuid":"00000000-0000-4000-8000-000000000001","player_name":"Alex"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::JoinGateSweep {
                players: vec![SweepPlayer {
                    player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                    player_name: "Alex".into(),
                }],
            })
            .unwrap(),
            r#"{"JoinGateSweep":{"players":[{"player_uuid":"00000000-0000-4000-8000-000000000001","player_name":"Alex"}]}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::LabelerPlayerLeft {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
            })
            .unwrap(),
            r#"{"LabelerPlayerLeft":{"player_uuid":"00000000-0000-4000-8000-000000000001"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::LabelerSweep {
                players: vec![LabelerPlayer {
                    player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                    player_name: "Alex".into(),
                    admin: true,
                    play_time_ticks: 72_000_000,
                    mob_kills: 1_000,
                    deaths: 100,
                    dragon_kills: 1,
                }],
            })
            .unwrap(),
            r#"{"LabelerSweep":{"players":[{"player_uuid":"00000000-0000-4000-8000-000000000001","player_name":"Alex","admin":true,"play_time_ticks":72000000,"mob_kills":1000,"deaths":100,"dragon_kills":1}]}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::PublishServerCard {
                players_online: 3,
                players_max: Some(20),
            })
            .unwrap(),
            r#"{"PublishServerCard":{"players_online":3,"players_max":20}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::FetchServerCard {
                subject: "did:plc:z".into()
            })
            .unwrap(),
            r#"{"FetchServerCard":{"subject":"did:plc:z"}}"#
        );
        // SaveConfig carries the full Config; the game side sends the Settings
        // subset and container-level serde(default) fills the rest.
        let json = serde_json::to_string(&Command::SaveConfig {
            config: Box::new(Config {
                pds_url: "https://pds.example".into(),
                identifier: "alice.test".into(),
                app_password: "aaaa-bbbb-cccc-dddd".into(),
                ..Config::default()
            }),
        })
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value["SaveConfig"]["config"]["pds_url"],
            "https://pds.example"
        );
        assert_eq!(
            value["SaveConfig"]["config"]["image_post_target"],
            "bluesky"
        );
        // Round-trip every variant's shape.
        let commands = vec![
            Command::Login,
            Command::LoginOAuth {
                handle: "a.test".into(),
            },
            Command::LabelerIdentityStatus,
            Command::RequestLabelerPlcSignature,
            Command::SubmitLabelerPlcUpdate {
                token: "tok".into(),
            },
            Command::SaveConfig {
                config: Box::new(Config::default()),
            },
            Command::PostText { text: "t".into() },
            Command::PostImage {
                path: "p".into(),
                alt_text: "a".into(),
                text: Some("t".into()),
                automatic: true,
            },
            Command::RefreshNotifications,
            Command::PostChat {
                message: "m".into(),
                automatic: false,
            },
            Command::ClaimServerLink {
                code: "ABCD-EFGH".into(),
            },
            Command::StartBrowserLink {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Alex".into(),
            },
            Command::StartSkinUpload {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Alex".into(),
            },
            Command::ColibriPlayerJoined {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Alex".into(),
            },
            Command::PostSnapshot {
                summary: records::SnapshotSummary {
                    username: "u".into(),
                    dimension: "overworld".into(),
                    position: records::Position { x: 1, y: 2, z: 3 },
                    health: "20".into(),
                    food: 20,
                    xp_level: 0,
                    game_mode: "survival".into(),
                    team: None,
                    scores: None,
                },
            },
            Command::PostSkin {
                skin_path: None,
                cape_path: Some("c".into()),
                model: "slim".into(),
            },
            Command::PostServerProfile,
            Command::PublishServerCard {
                players_online: 3,
                players_max: Some(20),
            },
            Command::FetchServerCard {
                subject: "did:plc:z".into(),
            },
            Command::FetchList {
                reference: "at://x/app.bsky.graph.list/y".into(),
            },
            Command::CheckGate {
                list: "l".into(),
                subject: "s".into(),
            },
            Command::JoinGateCheck {
                request_id: 7,
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Alex".into(),
            },
            Command::JoinGateSweep {
                players: vec![SweepPlayer {
                    player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                    player_name: "Alex".into(),
                }],
            },
            Command::FetchChat {
                subject: "did:plc:z".into(),
            },
            Command::FetchLabels {
                subject: "did:plc:z".into(),
            },
            Command::FetchLabelerLabels {
                labeler: "l".into(),
                subject: Some("s".into()),
            },
            Command::FetchPlayer {
                subject: "did:plc:z".into(),
            },
            Command::FetchPlayerSkin {
                subject: "did:plc:z".into(),
            },
            Command::FetchServerProfile {
                subject: "did:plc:z".into(),
            },
            Command::FetchGraph {
                kind: "follows".into(),
                subject: "did:plc:z".into(),
            },
            Command::GraphWrite {
                action: "follow".into(),
                subject: "did:plc:z".into(),
            },
            Command::Reply {
                uri: "at://did:plc:z/app.bsky.feed.post/1".into(),
                text: "nice".into(),
            },
            Command::Like {
                uri: "at://did:plc:z/app.bsky.feed.post/1".into(),
            },
            Command::Repost {
                uri: "at://did:plc:z/app.bsky.feed.post/1".into(),
            },
            Command::PostDeathMessage { text: "t".into() },
            Command::PostAchievement { text: "t".into() },
            Command::Logout,
            Command::Shutdown,
        ];
        for command in commands {
            let line = serde_json::to_string(&command).unwrap();
            assert!(!line.contains('\n'));
            let back: Command = serde_json::from_str(&line).unwrap();
            assert_eq!(format!("{back:?}"), format!("{command:?}"));
        }
    }

    /// The game-side runtime hand-rolls this JSON with no serde. Pin the exact
    /// bytes it emits so a rename on either side cannot silently break M63/M68
    /// capture (`xpLevel`/`gameMode` are camelCase in `SnapshotSummary`, even
    /// though the runtime's plain struct uses snake_case fields).
    #[test]
    fn player_data_command_accepts_the_runtime_wire_shape() {
        let line = r#"{"PostPlayerData":{"player_uuid":"uuid","player_name":"Steve","summary":{"username":"Steve","dimension":"minecraft:overworld","position":{"x":1,"y":64,"z":-2},"health":"20","food":20,"xpLevel":0,"gameMode":"survival"},"aspects":[{"name":"stats","data":"e30="}],"automatic":true}}"#;
        let command: Command = serde_json::from_str(line).unwrap();
        let Command::PostPlayerData {
            player_uuid,
            player_name,
            summary,
            aspects,
            automatic,
        } = command
        else {
            panic!("expected PostPlayerData");
        };
        assert_eq!(player_uuid, "uuid");
        assert_eq!(player_name, "Steve");
        assert_eq!(summary.xp_level, 0);
        assert_eq!(summary.game_mode, "survival");
        assert_eq!(summary.position.x, 1);
        assert_eq!(
            aspects,
            vec![PlayerAspect {
                name: "stats".into(),
                data: "e30=".into(),
            }]
        );
        assert!(automatic);

        let line =
            r#"{"FetchPlayerData":{"player_uuid":"uuid","player_name":"Steve","automatic":true}}"#;
        let command: Command = serde_json::from_str(line).unwrap();
        assert!(matches!(
            command,
            Command::FetchPlayerData {
                automatic: true,
                ..
            }
        ));
    }

    #[test]
    fn relay_wind_event_wire_shape() {
        let event = Event::RelayWind {
            intensity: weather::intensity::Intensity::Breeze,
        };
        let raw = serde_json::to_string(&event).unwrap();
        assert_eq!(raw, r#"{"RelayWind":{"intensity":"breeze"}}"#);
        assert!(matches!(
            serde_json::from_str::<Event>(&raw),
            Ok(Event::RelayWind {
                intensity: weather::intensity::Intensity::Breeze
            })
        ));
    }

    #[test]
    fn event_wire_shapes() {
        assert_eq!(
            serde_json::to_string(&Event::Status("pending approval".into())).unwrap(),
            r#"{"Status":"pending approval"}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::ColibriProfileMissing {
                url: "https://colibri.social".into()
            })
            .unwrap(),
            r#"{"ColibriProfileMissing":{"url":"https://colibri.social"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::ColibriRemoteProfileMissing {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Alex".into(),
                url: "https://colibri.social".into(),
            })
            .unwrap(),
            r#"{"ColibriRemoteProfileMissing":{"player_uuid":"00000000-0000-4000-8000-000000000001","player_name":"Alex","url":"https://colibri.social"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::ColibriMembershipPending {
                message: "Your join is pending. A moderator must approve it.".into()
            })
            .unwrap(),
            r#"{"ColibriMembershipPending":{"message":"Your join is pending. A moderator must approve it."}}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::Session(session::SessionState::LoggedOut)).unwrap(),
            r#"{"Session":"LoggedOut"}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::Session(session::SessionState::LoggedIn {
                did: "did:plc:x".into()
            }))
            .unwrap(),
            r#"{"Session":{"LoggedIn":{"did":"did:plc:x"}}}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::Posted {
                uri: "at://did:plc:x/app.bsky.feed.post/3k".into()
            })
            .unwrap(),
            r#"{"Posted":{"uri":"at://did:plc:x/app.bsky.feed.post/3k"}}"#
        );
        // Box<Option<_>> serializes transparently: null or the inner object.
        assert_eq!(
            serde_json::to_string(&Event::PlayerSnapshot {
                subject: "did:plc:x".into(),
                via: "https://pds.example".into(),
                snapshot: Box::new(None),
            })
            .unwrap(),
            r#"{"PlayerSnapshot":{"subject":"did:plc:x","via":"https://pds.example","snapshot":null}}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::ServerCard {
                subject: "did:plc:x".into(),
                via: "https://pds.example".into(),
                card: Box::new(None),
            })
            .unwrap(),
            r#"{"ServerCard":{"subject":"did:plc:x","via":"https://pds.example","card":null}}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::PollResult {
                subject: "did:plc:x".into(),
                via: "https://pds.example".into(),
                poll: Box::new(None),
            })
            .unwrap(),
            r#"{"PollResult":{"subject":"did:plc:x","via":"https://pds.example","poll":null}}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::WarrantResult {
                subject: "did:plc:x".into(),
                via: "https://pds.example".into(),
                warrants: None,
            })
            .unwrap(),
            r#"{"WarrantResult":{"subject":"did:plc:x","via":"https://pds.example","warrants":null}}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::HandleProofResult {
                subject: "did:plc:x".into(),
                proof: None,
            })
            .unwrap(),
            r#"{"HandleProofResult":{"subject":"did:plc:x","proof":null}}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::JoinGateState {
                enabled: true,
                list: "at://l".into(),
                sweep_seconds: 60,
            })
            .unwrap(),
            r#"{"JoinGateState":{"enabled":true,"list":"at://l","sweep_seconds":60}}"#
        );
        assert_eq!(
            serde_json::to_string(&Event::JoinGateKicks {
                players: vec![SweepPlayer {
                    player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                    player_name: "Alex".into(),
                }],
            })
            .unwrap(),
            r#"{"JoinGateKicks":{"players":[{"player_uuid":"00000000-0000-4000-8000-000000000001","player_name":"Alex"}]}}"#
        );
        let events = vec![
            Event::Session(session::SessionState::Failed {
                message: "m".into(),
            }),
            Event::Posted { uri: "u".into() },
            Event::Failed {
                message: "m".into(),
            },
            Event::OAuthAuthorize {
                url: "https://x".into(),
            },
            Event::Notifications { items: vec![] },
            Event::ListMembers {
                list: "l".into(),
                members: vec!["did:plc:a".into()],
            },
            Event::GateDecision {
                list: "l".into(),
                subject: "s".into(),
                allowed: true,
            },
            Event::JoinGateState {
                enabled: true,
                list: "l".into(),
                sweep_seconds: 60,
            },
            Event::JoinGateDecision {
                request_id: 7,
                allowed: false,
                message: "denied".into(),
            },
            Event::JoinGateKicks {
                players: vec![SweepPlayer {
                    player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                    player_name: "Alex".into(),
                }],
            },
            Event::ChatHistory {
                subject: "s".into(),
                via: "v".into(),
                total: 2,
                items: vec![chats::ChatDigest {
                    rkey: "r".into(),
                    at_uri: "at://u".into(),
                    sent_at: "2026-01-01T00:00:00.000Z".into(),
                    server: "srv".into(),
                    message: "hi".into(),
                }],
            },
            Event::RecordsHistory {
                subject: "s".into(),
                via: "v".into(),
                collection: "app.bsky.feed.post".into(),
                total: 1,
                items: vec![r#"{"text":"hi"}"#.into()],
            },
            Event::PlayerProfile {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Alex".into(),
                nickname: "Alice (they/them)".into(),
                display_name: None,
                tab_name: None,
            },
            Event::Labels {
                subject: "s".into(),
                via: "v".into(),
                labels: vec![],
            },
            Event::PlayerSnapshot {
                subject: "s".into(),
                via: "v".into(),
                snapshot: Box::new(None),
            },
            Event::PlayerSkin {
                subject: "s".into(),
                via: "v".into(),
                skin: Box::new(None),
            },
            Event::ServerProfile {
                subject: "s".into(),
                via: "v".into(),
                profile: Box::new(None),
            },
            Event::ServerCard {
                subject: "s".into(),
                via: "v".into(),
                card: Box::new(None),
            },
            Event::SocialGraph {
                kind: "follows".into(),
                subject: "s".into(),
                via: "v".into(),
                members: vec![graph::GraphMember {
                    did: "did:plc:a".into(),
                    handle: "a.test".into(),
                    display_name: "A".into(),
                }],
            },
            Event::GraphChanged {
                action: "follow".into(),
                subject: "did:plc:a".into(),
            },
            Event::ColibriProfileMissing {
                url: "https://colibri.social".into(),
            },
            Event::ColibriRemoteProfileMissing {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Alex".into(),
                url: "https://colibri.social".into(),
            },
            Event::ColibriMembershipPending {
                message: "Your join is pending. A moderator must approve it.".into(),
            },
            Event::BrowserLink {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                url: "https://links.example/link/token".into(),
                expires_at: 1_800_000_000,
            },
            Event::SkinUploadLink {
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                url: "https://links.example/skin/token".into(),
                expires_at: 1_800_000_000,
            },
        ];
        for event in events {
            let line = serde_json::to_string(&event).unwrap();
            assert!(!line.contains('\n'));
            let back: Event = serde_json::from_str(&line).unwrap();
            assert_eq!(format!("{back:?}"), format!("{event:?}"));
        }
    }

    /// The companion protocol is additive: new variants keep the same
    /// externally tagged wire as every existing command and event.
    #[test]
    fn player_session_wire_shapes() {
        assert_eq!(
            serde_json::to_string(&Command::PlayerSessionStatus {
                request_id: 7,
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Alex".into(),
            })
            .unwrap(),
            r#"{"PlayerSessionStatus":{"request_id":7,"player_uuid":"00000000-0000-4000-8000-000000000001","player_name":"Alex"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Command::PlayerPostImage {
                request_id: 8,
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Alex".into(),
                png_base64: "AA==".into(),
                alt_text: "screenshot".into(),
                text: None,
                automatic: false,
            })
            .unwrap(),
            r#"{"PlayerPostImage":{"request_id":8,"player_uuid":"00000000-0000-4000-8000-000000000001","player_name":"Alex","png_base64":"AA==","alt_text":"screenshot","text":null,"automatic":false}}"#
        );

        let authorize = Event::PlayerSessionAuthorize {
            request_id: 7,
            player_uuid: "00000000-0000-4000-8000-000000000001".into(),
            handle: "alex.test".into(),
            url: "https://auth.example/authorize?secret=one-time".into(),
        };
        assert_eq!(
            serde_json::to_string(&authorize).unwrap(),
            r#"{"PlayerSessionAuthorize":{"request_id":7,"player_uuid":"00000000-0000-4000-8000-000000000001","handle":"alex.test","url":"https://auth.example/authorize?secret=one-time"}}"#
        );
        for event in [
            authorize,
            Event::PlayerSessionStatus {
                request_id: 7,
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Alex".into(),
                state: PlayerSessionState::LoggedIn {
                    did: "did:plc:alex".into(),
                    handle: "alex.test".into(),
                },
            },
            Event::PlayerSessionFailed {
                request_id: 7,
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                message: "session failed".into(),
            },
            Event::PlayerPosted {
                request_id: 9,
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                uri: "at://did:plc:alex/app.bsky.feed.post/abc".into(),
            },
            Event::PlayerDataFetched {
                request_id: 10,
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                player_name: "Alex".into(),
                version: 3,
                aspects: vec![PlayerAspect {
                    name: "inventory".into(),
                    data: "AA==".into(),
                }],
            },
            Event::PlayerSkinImage {
                request_id: 11,
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                did: "did:plc:alex".into(),
                png_base64: "AA==".into(),
                model: "slim".into(),
            },
            Event::PlayerStatus {
                request_id: 12,
                player_uuid: "00000000-0000-4000-8000-000000000001".into(),
                text: "Captured player data".into(),
            },
        ] {
            let line = serde_json::to_string(&event).unwrap();
            assert!(!line.contains('\n'));
            let back: Event = serde_json::from_str(&line).unwrap();
            assert_eq!(format!("{back:?}"), format!("{event:?}"));
        }
    }
}
