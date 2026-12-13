# Pumpkin port plan and go/no-go gates

**Status (29 November 2026): Gate 1 has passed in isolated staging with the live Pumpkin binary; the Gate 2 losses have been reversed with an optional Fabric 26.3 client companion; the live world is still running the earlier server-only build observation-only.** The working build is a **server integration plus client companion** on [Pumpkin](https://github.com/Pumpkin-MC/Pumpkin). It provides 1:1 feature surface coverage at build level, but it is not yet a live-playtest-certified parity release: the companion now applies validated skin images to the local body texture through public rendering APIs (not yet in-world tested), authoritative whole-player restore remains server-side, and the companion has not been exercised in the live world. The plugin and bridge installed in `/Volumes/Storage/Services/server/MC/Pumpkin-data` are the earlier observation-only artifacts; the join gate, chat mirror and digest stay off until real worker credentials are supplied, so no player is gated or published under placeholder credentials.

Evidence labels used below:

- **[source]**: read from this repository, from the published `pumpkin-plugin-api` crate, or from Pumpkin's server source at tag [`0.2.2+26.3-26.60`](https://github.com/Pumpkin-MC/Pumpkin/tree/0.2.2%2B26.3-26.60). Not exercised at runtime.
- **[research]**: carried over from the research report and notes.
- **[validated]**: exercised on 29 November 2026 against Pumpkin binary `0.2.2+26.3-26.63` in an isolated staging world, with a loopback fake identity/AppView service standing in for Bluesky.
- **[build-validated]**: compiled and self-tested locally, including the Fabric companion's pure protocol test, but not exercised in an in-world playtest.
- **[unverified]**: an expectation that still needs a spike or real-account run.

## Background and sources

Horizon's source, releases and mod registry became unavailable around 24 November 2026, with an appeal reported pending and no shutdown notice ([maintainer post](https://x.com/NikitaMGrimm/status/2125291972420399570), [guide](https://xhorizon.me/guides/horizon-rust-deleted-github)). The research recommends a staged pivot to Pumpkin, not a rewrite and not a retreat into the unfinished Horizon native server half. Re-check Horizon's status before acting on this; it was last checked on 28 November.

The research documents live outside this repository, in the scratch folder of the `research-horizon-status` session, and are not published with it:

| Document | Path within that scratch folder |
| --- | --- |
| Report: *Move Atmospheric Horizon Before Horizon Recovers* | `reports/Horizon port status and Pumpkin pivot.md` |
| Pivot feasibility notes | `research_notes/Horizon port status and Pumpkin pivot/pivot_feasibility.md` |
| Pumpkin status notes | `research_notes/Horizon port status and Pumpkin pivot/pumpkin_status.md` |
| Horizon status notes | `research_notes/Horizon port status and Pumpkin pivot/horizon_status.md` |
| Project identity notes | `research_notes/Horizon port status and Pumpkin pivot/atmospheric_horizon_identity.md` |

Primary external references: [Pumpkin plugin introduction](https://docs.pumpkinmc.org/plugin-dev/introduction), [creating a Rust plugin](https://docs.pumpkinmc.org/plugin-dev/rust/creating-project), [plugin configuration](https://docs.pumpkinmc.org/config/plugins), [`pumpkin-plugin-api` 0.2.1](https://docs.rs/crate/pumpkin-plugin-api/0.2.1+26.3-26.51), [WASI HTTP discussion #2838](https://github.com/Pumpkin-MC/Pumpkin/discussions/2838), [1.0 tracking issue #449](https://github.com/Pumpkin-MC/Pumpkin/issues/449).

## Validation record (29 November 2026) [validated]

The server-only integration worktree was `sesh/pumpkin-integration`. Governance waiver `0dde21f` and bridge hardening `c42c202` are committed; the additional client-companion protocol, plugin relay and Fabric module were completed on `sesh/pumpkin-client-companion`. The staging checks below ran on the live Pumpkin binary at `/Volumes/Storage/Services/server/MC/Pumpkin/target/release/pumpkin` (`0.2.2+26.3-26.63`) in an isolated world on port `25569`, not in the live world. The published `pumpkin-plugin-api 0.2.1+26.3-26.51` WIT set was diffed byte-for-byte against that checkout's `crates/pumpkin-plugin-wit/v0.1`.

**Transport decision:** option A, HTTP/1.1 over `wasi:sockets` with `std::net::TcpStream`. The plugin requests exactly `network.tcp.connect`, `network.loopback`, `fs.read.data` and `fs.write.data`. It does **not** request `http.outbound`; `waki`/`wasi:http` were removed. Revisiting option B requires an explicit owner acceptance of unrestricted egress. Every plugin socket wait is bounded (`connect_timeout_ms=1000`, `response_timeout_ms=5000` by default, event polls use `wait_ms=0`), and all player-visible work runs from scheduler tasks because interface 0.1 plugins share a sequential WASM store.

**Build and static checks:** `cargo fmt --all -- --check`, `cargo test --locked --workspace` (295 tests), `cargo clippy --locked --workspace --all-targets -- -D warnings`, the plugin's own host tests (28 passed), plugin clippy with `-D warnings`, `./scripts/build-pumpkin.sh`, the bridge tests (15 library, 12 HTTP, 3 process) and the Fabric `clean build` with its pure-Java `ProtocolSelfTest` all succeeded [validated for Rust/WASM; build-validated for Fabric]. No ATProto credential, PDS URL or `http.outbound` string appears in the built `.wasm`; the plugin data folder contains only `config.json` with the bridge URL and bearer token. The Fabric companion stores neither credentials nor the bridge URL/token.

**Gate 1 results:**

- The plugin loads on the pinned live binary and logs only the four permissions above. `/atp status`, `/atp profile bsky.app`, `/atp link`, `/atp colibri status` and operator-only writes reach the worker and return to the requester. Writes are refused while logged out.
- Bridge auth checks: no token `401`, wrong token `401`, browser `Origin` `403`, wrong `Host` `403`, valid token `200`, `Shutdown` `403`, listener bound to `127.0.0.1` only. The hardening gaps listed in [State of branch A](#state-of-branch-a) are closed in `c42c202`: mandatory token, command denylist, latest-state replay and a 1 s `wait_ms` cap.
- Join gate: allowed, listed-but-unlinked and linked-but-unlisted players all receive the first-contact “checking your join permission … reconnect in a few seconds” kick; the cached verdict allows or denies on reconnect. Denial text is `You are not on this server's Bluesky whitelist.`; unlinked text contains `Open [link withheld] within 10 minutes to link, then reconnect.`
- Fail closed: with a 10 s delayed proxy, a hung proxy and a dead loopback port, second joins were still refused after about 1.6 s with the verifying message. No join was admitted while the worker was unavailable.
- Chat mirror: with `chat_mirror=record`, the operator's chat produced one `app.bsky.chat.record` write; another player's chat produced no write. Digest: with `digest_seconds=5`, the operator's action bar received `No new notifications`; it was not broadcast.
- No stalls: concurrent joins, chat, commands and an advancement ran while the bridge was healthy, delayed 10 s, hung and killed. All 54 `/tps` samples were `20.0`; the worst tick-probe window was `17.84 ms`; zero windows exceeded `100 ms`. The in-world operator's chat and TPS samples kept their normal 3 s / 4 s cadence during the slow-gate checks.
- Recovery: restarting the worker changed the bridge instance from `7ba9-…` to `a37e-…`, replayed gate state, logged `atmospheric worker restarted; cached decisions were cleared`, and issued a fresh `request_id`. Hot-reloading the plugin also re-gated cleanly; no decision ID was reused.
- No leakage: the capability token captured from `/atp link` was absent from server, bridge, fault-proxy and fake-service logs. Unlinked kick text is redacted plugin-side before it is cached. The only related fake-service log line is the route `POST /v1/browser/pairings`, never a generated URL or token.

**Gate 2 decisions (owner direction, 29 November 2026):** the accepted losses were reversed by authorising a Fabric client companion and additive per-player ATProto sessions. Screenshots, keybinds, a companion screen, bottom-left HUD status, private per-player sessions and local body-texture application of a validated `skin.image` are implemented at protocol/build level. Full profile skin replacement (model/cape/elytra) and authoritative whole-player restore remain unavailable under the split contract, so a live 1:1 claim still needs an in-world verification run. The client-companion branch is being delivered through a pull request and rebase merge; the live deployment has not been re-armed or republished as v0.13.0 parity.

### Live world install [validated]

The final component and bridge were installed in `/Volumes/Storage/Services/server/MC/Pumpkin-data` and the server was restarted from `run.sh`, which now starts the bridge on `127.0.0.1:8788` before Pumpkin and stops it with the server. The live log shows `Loaded atmospheric (0.13.0)` and exactly `["network.tcp.connect", "network.loopback", "fs.read.data", "fs.write.data"]`. The bridge reports `{"ok":true,"worker":"running","version":"0.13.0"}`; `/state` reports `JoinGateState.enabled=false` and `Session=LoggedOut`. Unauthenticated `/state` returns `401` and a browser `Origin` returns `403`. No ATProto account, identity-service or admin secret is present in either config; the plugin config, worker config and bridge token are all mode 600. Pre-install `pumpkin.toml`, `run.sh` and `latest.log` were preserved alongside the install.

Current branch build artifact checksums (companion work included; not installed live) [build-validated]:

| Artifact | SHA-256 |
| --- | --- |
| `crates/atmospheric-pumpkin/target/wasm32-wasip3/release/atmospheric_pumpkin.wasm` | `a1abffa1c19c12bcdb4fdcfcb60f08f229388176ca82d46ae3b2d99e28d92ca3` (0.3.0 build; the 0.2 wasip2 build was `686c43fe…`) |
| `target/release/atmospheric-bridge` | `abe88df15a50b96217e627461ff21cb230db6b2163003cad6f8034a8a10c31e8` |
| `fabric/build/libs/atmospheric-horizon-companion-0.1.0.jar` | `a99ed8588cb9ef383f5c2f61ae0af708cebab62576b4a6012148e84bb529e065` |

Installed artifact checksums (unchanged observation-only build) [validated]:

| File | SHA-256 |
| --- | --- |
| `plugins/atmospheric.wasm` | `6f183a41d52984efe4d5acbf416e6f4acdd661d96b983288ad1ca6fa8ae01bbe` |
| `bin/atmospheric-bridge` | `35f91e46c1d90c64492dd418a7ac82e6f22485b640db394023cb913faa4a08c4` |

No live in-world join, chat or account write was attempted: with no real credentials, doing so would either gate real players under a fake identity or publish placeholder data. Those behaviours are covered by the isolated staging record above. Enabling the live gate requires an operator-supplied app password and list identifier, plus an explicit decision to set `join_gate=true` and arm the worker's `join_gate_enabled` list check.

### Corrections to the research

Source reading changed several assumptions. Where this table and the research disagree, follow this table, and re-check it on every Pumpkin bump. Paths are in the Pumpkin repository at the tag above.

| Research assumption | What the source shows | Where |
| --- | --- | --- |
| `network.loopback` / `loopback_only` confine the plugin's HTTP to the local host | They filter **raw sockets only**. `wasi:http` checks just `http.outbound`, so a plugin holding it can reach any host | `crates/pumpkin-wasm-host/src/runtime.rs` (`socket_addr_check`), `crates/pumpkin-wasm-host-common/src/state.rs` (`PluginHttpHooks::send_request`) |
| The server-broadcast event covers join, leave, death and advancement lines | The server fires it from `Server::broadcast_message`, whose callers are `/say`, `/me` and plugin broadcasts. Use the dedicated events | `crates/pumpkin-core/src/server/mod.rs`, `command/commands/{say,me}.rs` |
| `AsyncPlayerChatEvent` is an option for chat mirroring | Declared in the plugin interface, but no server code constructs it. Use `PlayerChatEvent` | `crates/pumpkin-core/src/net/java/play/chat_message.rs` |
| The login gate belongs on `player-login` | `async-player-pre-login` is a better seam: awaited on the connection task before login success, cancellable, with UUID, name and kick message. `player-login` runs synchronously after the player is constructed | `net/java/login/encryption_response.rs`, `server/mod.rs` |
| The atpcraft player-data wire format can stay in the worker | The gzip-NBT aspect encoding and RPG item keys are in the **Horizon mixin layer** (`mixins/atmospheric/playerdata/capture.rs`, `tick.rs`). The plugin interface has no item-to-NBT function | this repository; `item-stack.wit` |
| Plugin commands cover posting for players | The worker holds **one** player session and one server account. See [Identity model](#identity-model-one-worker-one-account) | `crates/atmospheric/src/worker/service.rs` |

## Staged pivot architecture

```text
Fabric companion (client-only, no credentials, bridge URL or token)
┌──────────────────────────────────────┐
│ keybinds, F9 session screen, HUD,     │   chunked JSON on atmospheric:play;
│ screenshot capture, media transport  │   authorization URLs stay in memory
└──────────────────┬───────────────────┘
                   │ Minecraft custom payload, relayed by the server plugin

Pumpkin server (GPL-3.0 process)
┌──────────────────────────────────────┐
│ Atmospheric plugin (WASM component)  │   thin adapter: events and commands in,
│ no ATProto code, no ATProto secrets  │   messages and kicks out
└──────────────────┬───────────────────┘
                   │ HTTP on 127.0.0.1, bearer token, JSON Command / Event
┌──────────────────▼───────────────────┐
│ loopback bridge + existing worker    │   crates/atmospheric: PDS, AppView, PLC,
│ (native process, supervised outside  │   labeler and Colibri I/O; sessions,
│  Pumpkin)                            │   keys and config on disk
└──────────────────┬───────────────────┘
                   │ configured server_api_url
┌──────────────────▼───────────────────┐
│ atmospheric-server (optional)        │   unchanged identity service
└──────────────────────────────────────┘
```

### What "unchanged" means

- Existing `Command` and `Event` variants, worker behaviour, stored files and lexicons keep their wire shapes and meaning. Per-player sessions add new variants and `player-sessions.json` **additively**; no old command or event was repurposed.
- `crates/atmospheric-server`, its routes and its data stay as they are. UUID-to-DID resolution still goes through the configured identity service, and client-supplied DIDs are never trusted.
- The transport is **additive**: a bridge crate (`atmospheric-bridge`) drives `worker::spawn`. The stdio sidecar keeps working, so the Horizon build is unaffected.
- The Fabric companion is client-only. It holds a handle and pending authorization URL in memory, but no ATProto credentials, no bridge URL and no bridge token.
- A requirement that can only be met by changing the enums or the worker is a scope change. Raise it, rather than slipping it into an adapter branch. Known candidates are listed under [Open risks](#open-risks-for-implementation).

### Transport requirements

The stdio pipe gave the Horizon build privacy, a single consumer and lifecycle for free. HTTP gives none of them.

**Choose the client path explicitly (a Gate 1 decision).**

| Option | Plugin permissions | Host-enforced loopback | Cost |
| --- | --- | --- | --- |
| A. HTTP/1.1 over `wasi:sockets` (preferred) | `network.tcp.connect`, `network.loopback` | Yes [source] | Hand-rolled or small HTTP client on `std::net::TcpStream`. Connect, write and read over loopback work on `wasm32-wasip3` under a wasmtime 51 p3 linker with the same loopback policy [build-validated; the plugin under a real 0.3.0 server is still pending]. The 0.2 `wasip2` path is retired with the 0.3.0 migration |
| B. `wasi:http` (`waki`, `golem-wasi-http`) | `http.outbound` | **No** [source] | Easier client; must be documented to operators as unrestricted outbound access |

**The bridge must:**

- bind `127.0.0.1` only, and require a bearer token on every request. Other local processes and other plugins can reach loopback;
- reject requests carrying a browser `Origin`, check `Host`, and require a JSON content type;
- allowlist commands. Over HTTP, refuse `SaveConfig` (it can repoint `pds_url` and replace secrets), `Shutdown`, and the commands that read a caller-supplied path (`PostImage`, `PostSkin`, `SetProfileImage`);
- answer immediately. No long polling and no request that waits for a PDS (see [Gate 1](#gate-1-transport-and-event-mapping-spike));
- expose events through a bounded, sequence-numbered queue for one consumer, and **replay the latest state events** to a consumer that connects late. `JoinGateState` is emitted at worker startup (and after `SaveConfig`), so a plugin that starts or hot-reloads afterwards would otherwise never see it;
- cap request bodies, with room for player-data aspects if they are ever enabled;
- never log tokens or capability-bearing events (`OAuthAuthorize`, `BrowserLink`, `SkinUploadLink`, `PollReceipt`).

#### State of branch A

Read from the transport branch at commit `c3d678c` on 28 November, not built or run for this document. Re-check against its final commits.

It provides `atmospheric-bridge`: loopback-only bind; a `Host` allowlist; `POST /command` (one stdio-format `Command`, answered `202` with `accepted`, `cursor` and `instance`); `GET /events?after=&wait_ms=&limit=` over a non-consuming ring of 4096 events, reporting `next`, `missed`, `reset`, `stopped` and `instance`; unauthenticated `GET /healthz`; and a 16 MiB command body limit.

Against the requirements above, these gaps remain to be closed or accepted in writing:

- the bearer token is **optional**; unset leaves `/command` and `/events` open to any local process;
- there is **no command allowlist**: `SaveConfig`, `Shutdown` and the path commands are accepted;
- there is no latest-state replay. `JoinGateState` survives only until the ring evicts it, and a consumer reading from `after=0` after a plugin reload receives **old** decisions, kicks, messages and capability URLs again;
- `wait_ms` allows waits of up to 30 s. The plugin must leave it at 0.

**Lifecycle.** A WASM plugin cannot spawn the worker, and there is no stdin EOF to stop it. Supervise the bridge outside Pumpkin (systemd, Compose or a launch script). The worker stays the only process that holds ATProto credentials; the plugin holds the bridge address and token, supplied through `[plugins.overrides.<plugin>.environment]`.

### Identity model: one worker, one account

On Horizon every player runs their own client and worker, so "post as me" is natural. On a Pumpkin server one worker serves everyone. With the worker unchanged:

- anything that writes as "the player" writes as the **one configured operator account**. Those commands must require an operator permission **and** be tied to a configured operator UUID where the event comes from a player;
- the plugin must **never** forward another player's chat, death or advancement to `PostChat`, `ColibriSend`, `PostDeathMessage` or `PostAchievement`. That would publish their words under the operator's name;
- self-service player-data commands work only for the player linked to the worker's DID;
- most results carry no requester. `Status`, `Failed` and `Posted` cannot be matched to a command, so the first release should send command results only to the operator who issued them, one command in flight at a time;
- the worker handles commands one after another, so a slow write or sweep delays a join-gate check behind it.

Per-player accounts would need worker changes (or one worker per player, which no one has designed). That is not part of this plan.

### Stages

| Stage | Work | Exit |
| --- | --- | --- |
| 0. Hold Horizon | v0.13.0 is maintenance-only. Preserve a local copy of the pinned Horizon and horizon-mixins inputs named in `compatibility.json`, if one still exists | Copy recorded, or recorded as unobtainable |
| 1. Spike | Transport branch and plugin branch, integrated against one pinned server | [Gate 1](#gate-1-transport-and-event-mapping-spike) |
| 2. Decide scope | Product decision on client fidelity and the single-account model | [Gate 2](#gate-2-client-fidelity-product-decision) |
| 3. Server-side MVP | Commands, link and join gate, chat and join/leave bridge, notifications, labeler triggers | Reviewed release labelled server-side |
| 4. Broaden or retire | Compare with v0.13.0; only then decide the future of the mixin layer | Explicit owner decision |

The research estimates one to two weeks for the spike and six to ten for an MVP. Both are speculative; no porting work has been timed.

### Stage 3 implementation (29 November 2026)

This branch implements the server-side slice without changing the worker's
`Command` or `Event` wire shapes: every needed variant already exists, so there
is **no worker wire-shape proposal** to carry into another branch. No
`PublishServerCard` command is sent, no `atmospheric:play` payload kind changes,
and no tick event is registered.

- **Operator-only writes.** `config.json` gains `operator_uuid`, a canonical
  hyphenated UUID. A player-originated write through the worker's one account
  requires both the existing `atmospheric:command.post` permission and that
  exact UUID. With no UUID configured, every player write to that account is
  disabled, whatever the player's permission level. The chat mirror,
  `/atp post`, `/atp chat`, and the death and advancement hooks all use this
  check; another player's words are dropped in the hook, never rewritten under
  the operator account. The console keeps its existing operator access because
  it has no player identity.
- **Death and achievement posts.** `PlayerDeathEvent` and
  `PlayerAdvancementDoneEvent` handlers enqueue `PostDeathMessage` and
  `PostAchievement` as fire-and-forget scheduler work. Text is flattened,
  control characters are removed and posts are capped at 200 characters. The
  worker honours its own `post_death_messages` / `post_achievement_messages`
  flags and adds the `☠` / `🏆` prefix. The advancement event carries an id, so
  the plugin composes a readable title from its last path segment.
- **Online whitelist sweep.** `JoinGateState.sweep_seconds` is cached from the
  worker, and the scheduler throttles `JoinGateSweep` to that period. It sends
  the online players' canonical UUIDs and names; the worker resolves linked
  DIDs and emits `JoinGateKicks` only for confirmed removals. The plugin kicks
  only those UUIDs, with a fixed link-free reason. A worker restart resets the
  sweep clock with the cached decisions.
- **Linked names and pronouns.** Joining queues `CheckPlayerProfile`; the
  worker reads the profile unauthenticated, applies its existing pronoun
  precedence and emits one composed `nickname`. The scheduler applies that
  nickname to the matching player's display and tab-list names only when it
  differs from the Minecraft name. Pronouns are never sent as a separate field
  or invented by the plugin.
- **Labeler triggers.** Join and leave queue `LabelerSweep` /
  `LabelerPlayerLeft` immediately; a configurable `labeler_sweep_seconds`
  period re-evaluates online players. The plugin reads vanilla op level,
  play-time, mob kills, deaths and dragon kills locally and sends only the
  worker's `LabelerPlayer` fields over loopback; the worker decides which
  labels and milestones to assert.

Validation is host-side only in this branch: wire-shape tests compare each new
hand-built command with the worker's serde `Command` encoding, settings tests
cover the operator UUID and sweep period, and helper tests cover post text and
operator-write gating. No live credentials were used and no in-world playtest
is claimed; the live-world caveat at the top of this file still applies.
Deferred to a later stage: in-world verification of sweeps, linked names,
death and achievement posts, the wrong-engine server card, and worker command
priority/preemption.

## Feature mapping: v0.13.0 to Pumpkin

API names are from the `pumpkin:plugin@0.1.0` interface in the pinned crate. Presence in the interface is [source]; behaviour is [unverified] until a spike exercises it.

**Scope** says who can use a row with the worker unchanged: **All** (every player), **Operator** (the single worker account), **Sidecar** (`atmospheric-server`, no host API needed).

| v0.13.0 capability | Pumpkin API | Scope | Fit and notes | Stage |
| --- | --- | --- | --- | --- |
| `/atmospheric` command tree and permissions | `register-command`, `register-permission`, greedy string arguments | All / Operator | Good. Default every write to operator-only | 1 |
| Public reads: profile, records, labels, lists, gate, graphs, presence, skins, chat history, server profile and card, warrants, poll results (M11–M24, M44, M69, #192, #193) | Commands; `send-system-message` | All | Good. Needs result routing and new event formatting in the plugin | 1 (one command), 3 |
| Login, logout (app password, OAuth) | Command, or configure the worker out of band | Operator | Partial. OAuth redirects to loopback **on the worker host**; a remote headless server needs an app password or a browser/port forward there | 3 |
| Separate server account (M25, M50, M51) | Command | Operator | Partial. OAuth only, with the same remote-host limitation | 3 |
| Text posts, reply, like, repost (M2, M21) | Command | Operator | Good | 3 |
| Follow, block, mute and their reverses (M23) | Command | Operator | Good | 3 |
| Profile text edits (M65) | Command | Operator | Good | 3 |
| Chat records and chat mirroring (M5) | `player-chat-event` | Operator | Partial. Operator's own messages only. Signed-chat behaviour untested | 1 |
| Death posts and achievement announcements (#181) | `player-death-event`, `player-advancement-done-event` | Operator | Partial. The advancement event carries an ID only; compose the text from advancement data | 3 |
| Notification digest (M4) | Scheduler task; `show-actionbar` or system message | Operator | Substitute for the HUD panel. Never broadcast the operator's notifications | 1 |
| Player-state snapshots (M6) | Player getters; command | Operator | Good | 3 |
| Server profile publish (M10) | Command | Operator | Good | 3 |
| Server card publish (M69) | Command / scheduler | Operator | **Blocked.** The worker compiles in `horizon_revision` from `compatibility.json`, so a card from Pumpkin would name the wrong engine. Do not send `PublishServerCard` | Needs worker change |
| Browser linking and pairing codes (M35–M40) | Command; per-player message; kick text | All | Good. Show each link only to its player | 3 |
| Join gate (M38, M40) | `async-player-pre-login-event`, `cancelled`, `kick-message` | All | Good in principle. Requires authenticated UUIDs: online mode or a trusted forwarding proxy. Offline-mode UUIDs derive from names. Bedrock identities need separate testing | 1 |
| Online whitelist sweep (M42) | Scheduler; player list; `kick` | All | Good. The plugin owns the throttle | 3 |
| Linked display names and pronouns (M45, M47) | `set-display-name`, `set-tab-list-name` | All | Good | 3 |
| Colibri: inbound chat and profile prompts (M26, M33, M37) | Broadcast; per-player message | All (needs server account) | Good. Keep the control-character cleanup and length caps | 3 |
| Colibri: outbound player chat (M26, M31, M32) | `player-chat-event` | Operator | Partial. As for chat records | 3 |
| Colibri: join, leave, death, advancement notices (M28, M29) | `player-join-event`, `player-leave-event`, death and advancement events; `ColibriNotice` | All (server account) | Rework. Filtering by translation key and the hidden-line fallback do not carry over; check what `get-text` returns for translated lines | 1 (join/leave) |
| Labeler triggers (M61, M62) | Join, leave, scheduler; op manager; statistics getters | All | Good. The plugin must capture op level and statistics | 3 |
| Counting Stones polls (#193) | Commands | Open/close: Operator. Vote: All | Partial. Votes resolve per player; private receipts arrive keyed by DID, so routing them needs a plugin-side UUID/DID mapping | Later |
| Handle verification (#185) | Command | Operator | Good (subject must be the worker account) | 3 |
| Player-data capture, restore and auto-sync (M63, M68) | Inventory, ender chest, statistics, advancement APIs | Operator | **Not in MVP.** NBT encoding must be rebuilt in the plugin and checked for atpcraft interoperability | Later |
| RPG item discovery (M63) | Statistics and item APIs | Operator | Not in MVP. Key derivation must be ported with matching tests | Later |
| Browser skin upload (M64) | Command; per-player message | All (publishes to the player's own repo) | Good. Publishing only; see in-game application below | 3 |
| Labeler service, lexicons, Operator's Warrant, Continuity Watchman, Ledger of Decisions | None | Sidecar | Unchanged. Nothing in the game calls the continuity or ledger routes today | Already works |

### Previously uncovered server-side, now client-assisted

| v0.13.0 capability or roadmap item | Server-only limitation | Companion route and residual caveat |
| --- | --- | --- |
| F2 screenshot posting, manual and automatic (M3, #182, #183) | No server event for a client's screenshot or its files | `V` captures the latest vanilla screenshot and sends PNG bytes via `post.screenshot`; no filesystem path is sent. In-world capture needs a playtest |
| Keybinds (post location, screenshot, snapshot) and rebinding | No keybind capture API | Fabric registers `G`, `V`, `B`, `H` and `F9` in the companion category; all are rebindable in vanilla Controls |
| Bottom-left HUD status box | No HUD drawing API | `HudElementRegistry.addLast` draws a three-line, 8-second status stack at bottom-left [build-validated] |
| Options > Mods menu entry | Client UI | `F9` opens a companion session screen; it is not a literal Options > Mods entry |
| In-game skin reload/application ([#113](https://github.com/ewanc26/atmospheric-horizon/issues/113)) | `set-skin` "only updates the fields, it doesn't reload the skin" | `skin.image` validates a 64x64 PNG/model and swaps the local body texture through public rendering APIs; model/cape/elytra and remote players' views are unchanged [build-validated] |
| Full player-NBT restore | No whole-player compound setter | `playerdata.restore` reports version and aspect count locally; authoritative restore remains server-side and is not yet full parity |
| Local image paths for posts, avatar, banner and skin from a player's machine | The path would refer to the worker host, and the bridge refuses path commands | Companion screenshots are in-memory bytes; browser upload remains the route for other local images |
| A private account per player for posting and social writes | One worker account | Additive worker `PlayerSession*` commands/events and `player-sessions.json`; UUID-to-DID resolution uses the identity service, and no credentials reach the client |

## Go/no-go gates

### Gate 1: transport and event-mapping spike

One pinned server, one pinned API crate, both branches integrated. Run against scratch AT Protocol accounts. **Every box must pass.** Record results, including the transport option chosen, in this file.

The main hazard is server stalls. At the pinned tag, plugins built for interface 0.1 run in a **sequential** store (one guest call at a time), tick events are fired synchronously from the ticker and awaited even for non-blocking handlers, and some game events (advancement done, for one) are also fired synchronously [source: `pumpkin-plugin-runtime/src/executor.rs`, `pumpkin-core/src/server/ticker.rs`, `plugin/mod.rs`]. The inference to test is that one slow plugin call, such as a login handler waiting on the worker, delays every later call into the plugin, and with it any server thread waiting on one.

Scheduler tasks are spawned from the tick without being awaited [source: `pumpkin-wasm-host/src/scheduler.rs`], but a running task still occupies the plugin's store, so a server event that arrives meanwhile has to wait for it.

So: register no tick events, drive polling from scheduler tasks, give every bridge call a short timeout, and never wait on a PDS inside a handler. A gate decision takes the worker several network reads (the Horizon hook allows 6 seconds). If waiting in the pre-login handler stalls anything, switch to "refuse with *verifying, reconnect shortly*, then cache the verdict".

- [x] **Load.** The plugin builds from a clean checkout and loads on the pinned server, requesting only the permissions for the chosen transport.
- [x] **Command.** A public read (for example `/atmospheric profile <handle>`) reaches the worker and the formatted result returns to the player who asked.
- [x] **Authentication.** Missing or wrong tokens are refused, denied commands are refused, and the listener is unreachable from another host.
- [x] **Login gate, armed.** A listed linked player joins; unlisted and unlinked players are refused with a readable reason (and link URL where configured).
- [x] **Fail closed.** With the plugin's "gate required" setting on, a stopped, hung or slow bridge refuses joins. With it off, joins proceed. This must be a plugin setting: the Horizon runtime admits players when no worker is attached at all.
- [x] **Chat mirror.** The operator's chat produces the expected record; another player's chat is never sent to a write command.
- [x] **Digest.** A scheduler-driven actionbar digest appears for the operator only.
- [x] **No stalls.** With the bridge healthy, delayed by 10 seconds, hung, and killed, and with joins, chat and an advancement happening at the same time, average TPS stays at 19.9 or above and no tick exceeds 100 ms because of the plugin. Results: 54/54 samples at 20.0, worst tick 17.84 ms.
- [x] **Recovery.** Restarting the worker and hot-reloading the plugin both recover without a server restart: gate state is replayed, and no stale decision is accepted (`request_id` values must not repeat across reloads).
- [x] **No leakage.** No ATProto credential reaches the plugin, its data folder or server logs; capability URLs are neither logged nor broadcast.

**Fail:** pause. Do not widen the port, and do not fall back to a native (in-process) plugin without a new decision, since that gives up the sandbox. Do not treat a failure as an automatic return to Horizon.

### Gate 2: client-fidelity product decision

A decision by the repository owner, not an engineering test. It may run alongside the spike but must be recorded before stage 3 starts.

| Question | Original acceptance | Reversed decision (29 Nov 2026) |
| --- | --- | --- |
| Screenshot posting | Accept loss | **Fund Fabric companion**: `post.screenshot` sends PNG bytes from the client [build-validated] |
| Keybinds and companion menu | Accept commands | **Fund Fabric companion**: rebindable `G`/`V`/`B`/`H`/`F9` and an F9 session screen [build-validated] |
| Exact HUD placement | Accept actionbar substitute | **Fund Fabric companion**: bottom-left HUD element [build-validated] |
| In-game skin application | Accept publish-only | **Fund worker + companion extension**: `skin.image` validates PNG/model and applies the body texture locally via public APIs; full profile-model replacement is still blocked [build-validated] |
| Full NBT restore and aspect sync | Drop from server-side MVP | **Fund additive worker/companion protocol**: version/aspect reporting implemented; authoritative whole-player restore still needs host support |
| One operator account instead of per-player accounts | Accept one operator account | **Fund worker redesign**: additive per-player sessions with identity-service UUID-to-DID resolution and `player-sessions.json` |

A client-assisted 1:1 feature surface is now implemented at build level, but it is not a live-parity claim until the companion is playtested in-world and the two bounded gaps above are resolved or explicitly accepted again.

- **Go:** build-validated client-assisted coverage is sufficient to proceed to an in-world validation run with real credentials.
- **No-go:** full profile skin reload (model/cape/elytra and remote visibility) or authoritative whole-player restore is required before that run; pause those items rather than implying the local body-image swap is full parity.

## Pinning and compatibility policy

Pumpkin calls itself pre-release and its docs say the plugin API "may change at any time". Only an exact, recorded pair is supported.

| Input | Pin |
| --- | --- |
| Server release | `0.2.2+26.3-26.60` was the plan pin; validation used the `0.2.2+26.3-26.63` staging binary [validated]; the path originally recorded here, `/Volumes/Storage/Services/server/MC/Pumpkin/target/release/pumpkin`, does not exist on the current machine |
| `pumpkin-X64-Linux` SHA-256 | `3755df414cdece664223388a93421c5c674682f5b9264387416b8a9074cd8d59` (plan pin) |
| `pumpkin-ARM64-macOS` SHA-256 | `b9fc3db0dfd41867c60abedc901539ec08da54454d2e8550fbd8e43a1c3447e1` (plan pin) |
| `pumpkin-plugin-api` | Git dependency pinned to commit `eda69440e6369c5f8a05c3f69fc809c40dab93a6` (the `0.2.2+26.3-26.60` tag). Newest crates.io release is `0.2.1+26.3-26.51`, which is WIT v0.1 only |
| Plugin interface | `pumpkin:plugin@0.2.0` (WIT v0.2) from the pinned commit. The v0.1 interface, which the crates.io 0.2.1 release carries, was validated earlier [validated] |
| Target | `wasm32-wasip3`, `crate-type = ["cdylib"]`, on the Rust 1.100.1 toolchain pinned by `crates/atmospheric-pumpkin/rust-toolchain.toml`. The 0.2.2 build used `wasm32-wasip2` on 1.95.0 (see [the 0.3.0 migration](#pumpkin-030-migration)) |
| Fabric companion | Minecraft `26.4`, Fabric Loader `0.20.1`, Fabric API `0.169.3+26.4`, Java release `25`, Loom `1.19.7` [build-validated on 26.4; `ProtocolSelfTest` passes; in-game skin preview disabled on 26.4, not verified in game] |
| Companion protocol | `atmospheric:play`, envelope version `1`; chunk `<= 28672` bytes, `<= 4096` chunks, message `<= 8 MiB`, assembly TTL `60 s` [build-validated] |

No `0.2.2` crate is published, so the API comes from the upstream tag's commit. The v0.2 component loads on the `0.2.2+26.3-26.60` binary and on a `0.2.2+26.3-26.63` build from upstream source [validated]; on the 26.63 build, shutdown logs a command-unload warning (#253). Record a checksum for the exact live binary before publishing release artifacts.

Rules:

1. Pin the plugin API to a published crate version when one carries the WIT version the server runs. Until one does, the exception is an immutable upstream commit recorded in `Cargo.toml` and `Cargo.lock`. Build with `--locked`.
2. Never use `nightly` or `canary`. They are rolling tags.
3. Never use a branch or tag dependency for the plugin API. A git dependency must name an immutable `rev`, and it must be listed as an exception here with its reason, as the current pin is.
4. Keep Pumpkin pins in their own manifest (for example `pumpkin-compatibility.json`). `compatibility.json` stays Horizon-only: the worker and the release process read it.
5. Bump server and API together in a dedicated pull request that records new hashes, re-diffs the WIT, re-checks the [corrections table](#corrections-to-the-research) and re-runs Gate 1.
6. The pinned tag already contains a `v0.2` host with concurrent execution, which might remove the stall hazard, but it sits behind the `plugin-v0_2` cargo feature, which is not enabled by default ("off until the v0.2 ABI is finished" [source: `crates/pumpkin/Cargo.toml`]), and its guest crate is only on `master`. Whether any release binary enables it is [unverified]. Moving to it is a migration with its own gate run, not a version bump.
7. Track the permission strings as dotted names (`network.loopback`), as the crate defines them. The host compares them literally, so a differently spelled entry in `allowed_permissions` or `blocked_permissions` does not match.
8. Support one pinned pair at a time. The research estimates one to three days of work per API bump, more if the interface breaks.

## Build, test and install

Branches: `sesh/worker-loopback-transport` (A) and `sesh/pumpkin-plugin-adapter` (B) were integrated into `sesh/pumpkin-integration`. The client-companion and per-player-session work continues on `sesh/pumpkin-client-companion`. All three branch differences from the 28 November plan are resolved: `waki`/`wasi:http` were removed in favour of option A, the plugin crate is excluded from the root workspace with its own lockfile, and this file is the only port plan.

### Repository baseline (both branches)

The existing project gates, from `AGENTS.md`:

```bash
bash scripts/check-layout.sh
bash scripts/test-layout.sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

### A: loopback transport

```bash
cargo clippy --locked -p atmospheric-bridge --all-targets -- -D warnings
cargo test --locked -p atmospheric-bridge
cargo build --locked --release -p atmospheric-bridge
cargo test --locked -p atmospheric --test sidecar      # stdio sidecar must still pass
```

Install: copy `target/release/atmospheric-bridge` to the server host and run it under a supervisor, with its own data folder (the worker's `config.json` lives there). Never share a data folder with a running `atmospheric-worker`. Supply the token through the environment from a secret store; always set it.

```bash
# ATMOSPHERIC_BRIDGE_TOKEN must already be exported
./atmospheric-bridge --data-dir /srv/atmospheric/data --listen 127.0.0.1:8788 --no-browser
curl -fsS http://127.0.0.1:8788/healthz
```

Omit `--no-browser` only when the operator can complete OAuth in a browser on that host. `ATMOSPHERIC_DATA_DIR` and `ATMOSPHERIC_BRIDGE_ADDR` are the alternatives to the two flags.

### Pumpkin 0.3.0 migration

Pumpkin `0.3.0+26.4-26.70` (tag commit `6f6321a`) removed the v0.1 plugin API and its WASI 0.2 host bindings. The host links WASI 0.3 only, so this branch changes the plugin's target and toolchain and keeps its transport.

| Change | Detail |
| --- | --- |
| Plugin API pin | `pumpkin-plugin-api` git rev `6f6321a824462476d958f854b29c11bf005e6993` (tag `0.3.0+26.4-26.70`), WIT `pumpkin:plugin@0.2.0` with the async `handle-event` ABI |
| Target and toolchain | `wasm32-wasip3` on Rust 1.100.1, selected by `crates/atmospheric-pumpkin/rust-toolchain.toml`. The root workspace stays on 1.95.0 |
| Transport | Unchanged: HTTP/1.1 over `std::net::TcpStream`. Under `wasm32-wasip3` the component imports `wasi:sockets/types@0.3.0`; the host's p3 linker provides it, and `network.loopback` is enforced by the same socket address check |
| Event handlers | Only the join gate is blocking. It reads the pre-login event, decides, and writes it back. If the event cannot be read, the gate writes a cancelled refusal instead, so the login is refused. The one remaining fail-open path: if the host refuses the write-back, the login is admitted and an error is logged. A blocking registration should make that impossible; it is not tested on a live server |

Validation on this branch:

- `scripts/check-pumpkin.sh` passes: format, 34 host tests, `clippy -D warnings` for host and wasip3, and the component build [build-validated].
- Root gates pass on 1.95.0: layout check and fixture test, `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked` [build-validated].
- Transport on WASI 0.3: a `wasm32-wasip3` `TcpStream` client, run under a wasmtime 51 host with the p3 linker and the pumpkin loopback policy, connects, writes and reads over loopback [build-validated, scratch host outside the repository].
- Live load: the Pumpkin 0.3.0 server built from the upstream tag loaded the plugin with the four requested permissions and no panics, traps or errors. The plugin then noticed a restart of the bridge and logged `atmospheric worker restarted`, which shows it polls the loopback bridge over the WASI 0.3 socket [validated on a scratch world, outside the repository]. The scratch server had telemetry and permission prompts disabled.

Validated on a scratch 0.3.0 server (outside the repository, offline auth, loopback only): a 26.4 client joined, a linked and listed account was allowed through the gate, an unlinked one was refused, and chat reached the server. Not validated: commands, the atproto AppView (a loopback stand-in served list membership), and real Mojang-authenticated play. The 26.3 install was not modified.

### B: Pumpkin plugin

The plugin lives in `crates/atmospheric-pumpkin`, excluded from the root workspace, with its own committed lockfile and its own `rust-toolchain.toml` (Rust 1.100.1, with the `wasm32-wasip3` target). The root workspace keeps the repository's pinned Rust 1.95.0 toolchain, because 1.95 has no WASI 0.3 target and Pumpkin 0.3.0 hosts only WASI 0.3.

```bash
# from the repository root
./scripts/build-pumpkin.sh
# prints crates/atmospheric-pumpkin/target/wasm32-wasip3/release/atmospheric_pumpkin.wasm
```

The scripts resolve the toolchain from the plugin directory and put that toolchain's `bin` first on `PATH`, to avoid Homebrew's `cargo`/`rustc` shadowing the rustup shim. `./scripts/check-pumpkin.sh` runs the format, host test, host clippy, WASI clippy and component build checks with that toolchain [build-validated on 0.3.0]; CI uses it in the `pumpkin-plugin` job. The root workspace gates remain `cargo fmt --all -- --check`, `cargo test --locked --workspace` and `cargo clippy --locked --workspace --all-targets -- -D warnings` [validated].

The plugin lockfile is committed. The generated component is about 986 KB and contains no ATProto credentials or PDS URLs.

### C: Fabric client companion [build-validated]

The optional companion lives in `fabric/`. It uses public Fabric APIs only, with no mixins, no HTTP client and no ATProto library. It sends and receives chunked JSON on `atmospheric:play`; the plugin reassembles it and relays it to the worker as additive `Player*` commands/events.

```bash
cd fabric
export JAVA_HOME="$(/usr/libexec/java_home -v 27)"   # local machines with a global Java 17 pin
./gradlew clean build --no-daemon -Dorg.gradle.java.home="$JAVA_HOME"
# prints build/libs/atmospheric-horizon-companion-0.1.0.jar
```

CI uses Java 25 directly, so it does not need the local Java 27 override. `./gradlew build` runs the pure-Java `ProtocolSelfTest`, which checks envelope framing, chunk reassembly and the server-event parser. Copy the main jar to each client's `mods/` folder. The companion requires Minecraft `26.3`, Fabric Loader `>=0.20.1`, Fabric API and Java `>=25`.

| Key | Action |
| --- | --- |
| `G` | Post current coordinates and dimension |
| `V` | Capture and post the latest vanilla screenshot as PNG bytes |
| `B` | Publish a player-data snapshot |
| `H` | Request per-player session status |
| `F9` | Toggle the session screen (login, status, logout, player data, authorization link) |

All keys are registered in the `Atmospheric Horizon Companion` category and can be rebound in vanilla Controls. The F9 screen keeps only the entered handle and a pending authorization URL in memory. The URL is never logged, displayed, broadcast or stored; it is opened in the system browser or copied to that player's clipboard only when the matching button is pressed.

The plugin relay enforces the same envelope limits as the client: header `ATMP` + version `1` + kind + u64 id + u16 totals/index/length, chunk payload `<= 28672` bytes, `<= 4096` chunks and `<= 8 MiB` per message. Bad framing, duplicates and oversize reset the assembly; incomplete assemblies expire after `60 s`. Worker writes still validate UUID-to-DID through the identity service, so a client cannot publish as another player by supplying a DID.

#### Live skin image apply [build-validated]

The unchanged v1 `skin.image` event is now a bounded client-side texture swap. `SkinImage` validates a 64x64 PNG and the classic/slim model in pure Java; the client reads those bytes with `NativeImage.read`, creates a `DynamicTexture` and calls `TextureManager.register` at the local player's current `PlayerSkin.body().texturePath()`. It refuses default/shared asset paths and paths shared with another listed player. The F9 session screen shows the last applied/failed result and the HUD mirrors it, including a caveat when the requested model differs from the current body model. No envelope field, chunk limit, capability URL rule or credential/bridge configuration changes.

This is **not** a full skin-profile replacement. Public 26.3 surface inspection shows `SkinManager` exposes only `get(GameProfile)` and `createLookup(GameProfile, boolean)`; its cache key and invalidation are private. `PlayerInfo.skinLookup` is private, is built once by `SkinManager.createLookup` (which captures an already-resolved skin in a constant supplier), and has no public setter. `ClientboundPlayerInfoUpdatePacket` has no public constructor from entries — its public forms take server-side `ServerPlayer` objects — and `ClientPacketListener.handlePlayerInfoUpdate` uses `putIfAbsent`, so a synthetic update cannot replace an existing entry; `AbstractClientPlayer` also caches its `PlayerInfo` instance. Fabric API 0.167.0+26.3 has no skin override event. Adding a mixin, reflection into those fields or a direct texture download would break the binding split contract, so the model, cape, elytra and other players' views remain backed by the published profile. Another in-world run is still required before claiming live parity.

### Install into a throwaway server

Use a new, empty directory, never a real world. This is the macOS arm64 build; on Linux use `pumpkin-X64-Linux`, its hash and `sha256sum -c`.

```bash
mkdir pumpkin-spike && cd pumpkin-spike
curl -fsSLO 'https://github.com/Pumpkin-MC/Pumpkin/releases/download/0.2.2%2B26.3-26.60/pumpkin-ARM64-macOS'
echo 'b9fc3db0dfd41867c60abedc901539ec08da54454d2e8550fbd8e43a1c3447e1  pumpkin-ARM64-macOS' | shasum -a 256 -c -
chmod +x pumpkin-ARM64-macOS
./pumpkin-ARM64-macOS            # first run writes ./pumpkin.toml; stop it again
mkdir -p plugins
cp /path/to/atmospheric_pumpkin.wasm plugins/
```

Pumpkin reads `pumpkin.toml` from the **current working directory** [source: `crates/pumpkin/src/main.rs`], so always start it from this directory. The plugin's metadata name is `atmospheric`. Pre-approve only the four permissions it requests; `http.outbound` is deliberately absent.

```toml
[plugins.overrides.atmospheric]
allowed_permissions = ["network.tcp.connect", "network.loopback", "fs.read.data", "fs.write.data"]
blocked_permissions = ["http.outbound", "network.outbound"]
loopback_only = true
```

The plugin does **not** read bridge settings from environment variables. On first load it creates `plugins/data/atmospheric/config.json`; replace it before arming hooks. The same safe starting values ship as [`docs/PUMPKIN_CONFIG.example.json`](docs/PUMPKIN_CONFIG.example.json):

```json
{
  "worker_url": "http://127.0.0.1:8788/command",
  "worker_token": "replace-with-the-bridge-token",
  "join_gate": false,
  "operator_uuid": null,
  "chat_mirror": "off",
  "digest_seconds": 0,
  "labeler_sweep_seconds": 60,
  "connect_timeout_ms": 1000,
  "response_timeout_ms": 5000
}
```

Port 8788 is the bridge's default and avoids `atmospheric-server`'s 8787. Protect `plugins/data/atmospheric/config.json` (`chmod 600`); it holds the bearer token and is the only secret the plugin has. Start the bridge, then the server, and check the log for `Loaded atmospheric` and the four-permission list. Set `join_gate` to `true` only after the worker has real credentials and `GET /healthz` reports `worker: running`; set `chat_mirror` to `record` only on a single-operator server, since that publishes the operator's account. Set `operator_uuid` to the one player who may write through that account; leaving it `null` keeps death, achievement, chat-mirror and `/atp` writes disabled for players. `labeler_sweep_seconds` defaults to `60`; `0` disables the periodic labeler sweep while join and leave triggers remain active.

## Licensing boundary

Engineering guidance, **not legal advice**; no lawyer has reviewed it.

| Component | Licence |
| --- | --- |
| `crates/atmospheric`, `crates/atmospheric-server`, this repository | AGPL-3.0-only |
| `fabric/` client companion | AGPL-3.0-only |
| Pumpkin server | GPL-3.0 |
| `pumpkin-plugin-api`, `pumpkin-plugin-wit` | MIT OR Apache-2.0 |

- Keep the AGPL protocol and service code in **separate processes** from the GPL server. The bridge links `atmospheric` and is AGPL-3.0-only.
- The plugin does not depend on `atmospheric` or `atmospheric-server`. This keeps the boundary clear and avoids pulling `reqwest` and `tokio` networking into a WASM build.
- The Fabric companion is a separate client artifact and declares AGPL-3.0-only in `fabric.mod.json`. It carries no ATProto credentials, bridge URL or token, so distributing it does not move the worker's secrets to clients.
- The plugin's licence must be **declared explicitly** in its manifest. Code in this repository defaults to AGPL-3.0-only; keeping that is the simplest choice. Copying AGPL code into the plugin, including a shared wire-type crate, makes the distributed component AGPL-covered. A more permissive plugin licence is an owner decision and must be made before outside contributions arrive.
- The permissive API licence covers the API only, not the plugin binary built with it. Ship the MIT/Apache notices and the corresponding source for each released `.wasm`.
- GPLv3 and AGPLv3 each contain a section 13 permitting combination with the other. Whether a WASM plugin and its host form a combined work is not settled here.
- Do not copy Horizon source or generated hook fragments (LGPL/MIT obligations), Pumpkin server source (GPL-3.0) into AGPL-or-permissive code without recording the effect, or any atpcraft code (it has no licence).
- AGPL section 13 still applies to a modified `atmospheric-server` or bridge offered to users over a network.

## Integration checklist

Merge A first, then rebase B onto it. Follow `AGENTS.md`: atomic commits, linear history, pull requests, rebase merge.

- [x] Both branches pass the repository baseline separately and together [validated].
- [x] Resolve overlaps in `scripts/check-layout.sh`, `scripts/test-layout.sh`, `AGENTS.md` and `README.md`; the plugin crate is in the layout guard.
- [x] Close or explicitly accept each [branch A gap](#state-of-branch-a) [validated].
- [x] Settle the three [branch B differences](#build-test-and-install): transport option, workspace membership and documentation.
- [x] Update the `AGENTS.md` architecture rule, `docs/ARCHITECTURE.md` and `README.md` (Network use and Layout) to cover the bridge listener and WASM client.
- [x] Decide root workspace membership: `Cargo.toml` keeps the bridge in `members` and adds `crates/atmospheric-pumpkin` to `exclude`.
- [x] Review the root `Cargo.lock` diff; B's root lockfile changes were not copied, and the plugin has its own committed lockfile.
- [x] Agree one wire contract: `/command`, `/events`, `/state`, bearer header, cursor/instance reset, error shapes and size limits.
- [x] Contract test: the plugin's hand-written JSON is exercised against the worker's externally tagged `Command`/`Event` shapes in its host tests.
- [x] Port the behaviour needed at this stage: fail-closed gate wait, cache, sweep-safe routing, remote-text cleanup, command parsing and per-player routing [validated].
- [x] Network disclosure: `README.md` (Network use) and `docs/ARCHITECTURE.md` now describe the loopback listener, its token, the socket-only client and its stored config.
- [x] Add a CI job that builds, lints and tests the plugin for `wasm32-wasip2`. The existing `check` job is unchanged. (Historical: the job now builds `wasm32-wasip3`; see "Pumpkin 0.3.0 migration".)
- [x] Add release artifacts for the bridge and `.wasm`, with `SHA256SUMS` entries. Existing Horizon artifacts are unchanged.
- [x] Add the Pumpkin compatibility manifest (`pumpkin-compatibility.json`) and record the exact `26.63` binary checksum.
- [x] Declare licences in every new manifest; `crates/atmospheric-pumpkin/Cargo.toml` declares `AGPL-3.0-only`, as the bridge and existing workspace crates do.
- [x] Write operator install documentation from a real run, and replace the expected commands above.
- [x] Run Gate 1 on the integrated result and record it here [validated].
- [x] Add additive per-player `Command`/`Event` variants and worker session storage without changing existing wire shapes [validated].
- [x] Relay `atmospheric:play` custom payloads through the WASM plugin with bounded reassembly and targeted event routing [validated].
- [x] Build the Fabric 26.3 companion with keybinds, HUD, session screen, screenshot transport and pure protocol self-test [build-validated].
- [x] Keep capability URLs out of companion logs, chat and HUD; the F9 screen opens or copies them only on explicit request [build-validated].
- [x] Add CI and release artifacts for the companion jar and update the compatibility manifest [build-validated].
- [x] Add stage-3 server-side hooks (operator-only death/achievement posts, gate sweep, linked names, labeler triggers) with host wire and gating tests [host-validated].
- [ ] Run an in-world companion playtest with real per-player credentials before claiming live 1:1 parity.

## Open risks for implementation

| Risk | Owner | What to do |
| --- | --- | --- |
| Slow plugin calls stall the server | A, B | Immediate-return bridge, short timeouts, no tick events, measure |
| `wasi:http` ignores loopback restrictions | B | Prefer sockets; otherwise disclose |
| Local processes or plugins drive the operator's account | A | Mandatory token, command allowlist, loopback bind |
| Other players' content published as the operator | B | Operator UUID check on every player-originated write |
| No requester on most events; single serial command queue | A, B | Bridge now accepts optional client `request_id` on `POST /command`, returns additive `request_id` in `202`, and attaches additive best-effort `request_id` on `/events` journal entries (correlation hint, not causality). Full requester identity on worker `Event` variants and true gate-decision priority are still deferred: the worker consumes one serial `mpsc::Receiver<Command>` in `crates/atmospheric/src/worker/service.rs` with no priority lane, so real preemption/reordering requires a worker wire/protocol change. |
| State lost, or old events replayed, after a late start or reload; stale `request_id` | A, B | Mitigated at bridge layer: `/state` replays latest `JoinGateState`/`Session` only; `/events` cursor reset reports `reset:true` and consumers should reset on new `instance`. Bridge `request_id` values are `<instance>:<counter>[:sanitized-client-id]>`, unique per bridge instance and across restarts/reloads because `instance` includes pid+start nanos and counter is monotonic per process. No replayed history is acted on by bridge; worker/request-id wire correlation remains additive/best-effort. |
| Gate bypass through offline-mode or unverified UUIDs | B | Document the requirement and refuse to arm the gate when it cannot be met, if the API allows detecting it |
| Gate fails open when the bridge is down | B | "Gate required" plugin setting |
| Server card advertises Horizon's revision | B | Do not publish cards; fix in a separate worker change |
| Toolchain mismatch (1.95.0 vs Pumpkin's 1.97) | B | Resolved for the plugin: it builds on Rust 1.100.1 for `wasm32-wasip3`, which Pumpkin 0.3.0 requires. The root workspace stays on 1.95.0 |
| Remote OAuth cannot complete | A, B | Document app password, or run login on the host |
| Companion enables a client to claim another player's session | Worker, plugin | Resolve UUID-to-DID through the identity service only; never trust a client DID; keep bridge token off the client |
| Chunked companion payloads exhaust the sequential WASM store | Plugin | Enforce 28 KiB chunks, 4096 chunks, 8 MiB messages, 60 s expiry; reassemble and enqueue only, then relay from scheduler tasks |
| Capability URL leaks through companion UI or logs | Fabric, plugin, worker | Keep it in memory, send only to the requesting player UUID, never log/broadcast/display it; F9 opens or copies on request only |
| Local skin texture swap or whole-player restore is mistaken for full parity | Docs, release | Keep the model/cape/elytra and server-side restore caveats in this file and the manifest until an in-world run validates them |

## When to pause or return to Horizon

**Pause** (keep v0.13.0 in maintenance) if any of these hold:

- Gate 1 fails, or passes only with server stalls, unrestricted egress that operators will not accept, or a native in-process plugin.
- Gate 2 is a no-go, or stays undecided when the spike ends.
- A Pumpkin interface break costs more than the project can maintain, or the project stops shipping.
- No operator wants it. No ATProto, Bluesky or fediverse plugin was found among 194 marketplace listings on 28 November, which shows an empty field, not demand [research].
- The licensing boundary cannot be kept.

**Reconsider Horizon** only if all of these are true:

- the source, releases and registry are restored, or an exact, licensable copy of the pinned inputs is vendored and builds;
- the pinned revisions in `compatibility.json`, including the trusted native server export, are validated end to end;
- the audience that matters is Horizon mod users, or client-side features are essential.

A successor or fork such as Sunrise is a different product under different terms and needs its own assessment, not a quiet substitution. Whichever way this goes, the protocol crate and identity service stay host-independent, so neither pausing nor returning discards them.
