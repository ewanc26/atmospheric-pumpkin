# AGENTS.md

Guidance for AI coding agents working in **atmospheric-pumpkin**.

## Project overview

- Language: Rust
- Default branch: main
- What: an AT Protocol / Bluesky integration for the [Pumpkin](https://github.com/Pumpkin-MC/Pumpkin) server (WASM plugin, loopback bridge and Fabric client companion). The Horizon native mod (`.hnmod`, via horizon-mixins) is **legacy and unsupported**: Horizon's source became unavailable, and its code is kept only until the retarget (#244) removes it. See `docs/PUMPKIN_PORT.md`.
- Protocol layer: [ATrium](https://github.com/atrium-rs/atrium) (`atrium-api`, `atrium-xrpc-client`)

## Architecture rules

- One boundary, one worker:
  - `crates/atmospheric` — all AT Protocol logic, builds and tests without a game. The worker thread (`worker/service.rs`) is the **only** place that performs AT Protocol network or disk I/O. Host transports for its channels — the stdio `atmospheric-worker` binary and the loopback-only `crates/atmospheric-bridge` HTTP listener — only move the same Command/Event JSON and perform no AT Protocol or disk I/O of their own. `crates/atmospheric-pumpkin` is a thin WASM client of that listener: it holds only the bridge URL and token, uses `wasi:sockets` with loopback permissions, and never requests `http.outbound`.
- Rust modules follow `<scope>/[<subscope>/]<atom>.rs`: the directory names the domain scope, the final file name is a single-word atom, and `mod.rs` only declares the scope. `crates/atmospheric`, `crates/atmospheric-server`, `crates/atmospheric-bridge` and `crates/atmospheric-pumpkin` are migrated; keep new code in scopes rather than adding flat files or multi-word atoms. Entry points (`lib.rs`, `main.rs`) keep their required paths.
- The Horizon mixin tree and its horizon-mixins pipeline were removed in #244. Do not reintroduce them; Pumpkin is the only game target.
- Do not commit binaries, exported sources or Minecraft assets.

## Working rules

- Inspect the README, manifests, CI workflows, and nearby code before editing.
- Preserve existing architecture, naming, formatting, and error-handling conventions.
- Use project scripts for validation; never claim checks you did not run.
- Keep changes scoped and update tests or documentation when behavior changes.
- Use feature branches and pull requests.
- Treat generated files, credentials, deployment configuration, and release metadata as sensitive.

## Git history and pull requests (hard rules)

- **Atomic, scoped commits.** One logical change per commit, with a subject that says what and why (`type: what — detail`). No WIP, fixup, or "misc" commits on `main`; each commit should leave the tree buildable and tests passing where feasible. Split large work into a sequence of atomic commits on the PR branch.
- **Rebase PRs, never merge commits into them.** Keep a PR branch linear: `git rebase` onto the target branch (resolving conflicts as they come) and push the branch with `--force-with-lease`. Do not `git merge main` into a feature branch.
- **Merge PRs with rebase only.** `gh pr merge <n> --rebase`. Squash merges and merge commits are not allowed on `main` — they destroy the atomic commits. Branch protection on `main` enforces linear history (`required_linear_history`) plus the `check` status check; do not weaken it.
- **History rewrites of `main` are exceptional.** They require explicit owner authorization in the PR/issue first. Because `main` forbids force-pushes, a rewrite needs a temporary, announced change to the branch protection (`allow_force_pushes: true`), a single `--force-with-lease` push of the rewritten branch, and immediate restoration of `allow_force_pushes: false`.

## Network disclosure

This mod talks to the network **by design**: the PDS the user configures, the public AppView and labelers, and the optional identity service configured for link claims, browser link creation/OAuth, skin upload and join-time profile checks. Any change that adds an endpoint, a field sent over the wire, or a new kind of stored data must update `README.md` (Network use) and `docs/ARCHITECTURE.md` in the same pull request.

## Validation

```bash
bash scripts/check-layout.sh
bash scripts/test-layout.sh
cargo fmt
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

The dependency-free layout check and its isolated fixture test run in CI's `check` job. The check enforces single-word Rust filenames everywhere plus scope placement and `mod.rs` declarations in every Rust crate (`atmospheric`, `atmospheric-server`, `atmospheric-bridge` and `atmospheric-pumpkin`).

Pumpkin plugin build (targets `wasm32-wasip3`; the plugin's own `rust-toolchain.toml` selects stable):

```bash
cargo fetch --locked
cargo test --workspace --locked --offline
```

Keep validation claims and supported revisions honest.

## Recent history

M1 scaffold; M2 worker wiring (login + posts, game-side hooks); docs (successor + atpcraft roadmap); M3 screenshot posts; M4 notification polling; M5 atpcraft chat records; M6 snapshots; M8 OAuth; M9 skins; M10 server profile; M11 list reads; M12 label reads (#29 read side); M13 presence reads (#31); M14 skin reads (#33); M15 join-gate decision (#36); M16 chat-history reads (#38); M17 sidecar worker process — the game spawns `atmospheric-worker` next to the executable and bridges the channel over stdio JSON-lines (#40, issue #2 option 3); M18 v0.1.0 release — changelog, tag-driven per-OS worker archives and the mixins bundle (#42); M19 server-profile reads (#44); M20 social-graph reads (#48); M21 reply/like/repost interactions (#53); repository conventions — shared issue/PR templates, gitattributes, README sections (#50); M22 v0.2.0 release (#55); M23 social-graph writes — follow/unfollow, block/unblock and mute/unmute (#60); M24 profile reads — AppView profile plus direct record, with atpcraft's pronoun precedence (#63); M25 server account — separate persisted OAuth session, startup resume/refresh, and server-profile publishing as that account (#65); M26 Colibri bridge core — channel parsing, service-auth WebSocket stream, inbound native chat, outbound player records and OAuth grants (#67); M27 Colibri membership and token rotation — server-account membership repair plus 45-minute service-auth re-mint (#69); M28 Colibri server event notices — broadcast_message join/leave/death/advancement relay as the server account (#71); M29 Colibri presence fallback and approval notice — connection-event fallback for hidden/rewritten join/leave lines plus the community approval read (#73); M30 Colibri local profile prompt — checks the local player's actor profile at bridge start and shows atpcraft's setup link when absent (#75); M31 Colibri reconnect and send throttle — re-mints and restarts only the stream, plus atpcraft's 20-per-minute player limit (#77); M32 local Colibri player membership — repairs the player's own community record and shows the pending-approval line (#79); M33 Colibri incoming chat hygiene — atpcraft-style control/whitespace cleanup and 64/512 caps (#81); M34 Colibri community URI in bridge status (#83); M35 server-side player identity service — optional `atmospheric-server` with public UUID reads, admin-token writes, one-time pairing codes, atomic persistence and a Docker end-to-end test (#85); M36 in-game identity link claim — `/atmospheric link <code>` posts the code, player DID and optional handle to `server_api_url` and reports the linked player (#87); M37 server-wide Colibri profile checks — the join hook carries the player UUID, the worker resolves the public link and prompts a linked player with no actor profile via targeted chat (#89); M38 linked-account join gate — `player_login` waits for the worker's public link plus list decision, refuses before placement, and fails closed (#91); M39 browser self-service linking — `/atmospheric link` starts a one-time browser OAuth flow authenticated with a server-only link token, so a player who is online but not linked can bind their own UUID without an operator code; M40 gate-refusal browser link — an unlinked player refused by the armed gate receives a one-time browser URL in the disconnect reason, using the same M39 endpoint and token; M41 v0.3.0 release — social-graph writes through the server-side identity service and browser linking, plus the scope/atom layout migration (#101); M42 online whitelist sweep — the armed join gate re-reads join_gate_list each sweep_seconds and disconnects a linked player whose DID left it (#103); M43 v0.3.1 release — changelog, version bump and tag (#105); M44 generic record browser — `/atmospheric records <did|handle> <collection>` pages any public collection and shows the newest records as JSON (#107); M45 linked-player display names and pronouns — a linked joining player's Bluesky display name and pronouns become their in-game name, applied through `native_set_nickname` (#109); M46 lexicon documents — `atmospheric-server` serves the five `at.atpcraft.*` lexicons at `/lexicons` (#114); M47 atpcraft-compatible linked-player name sanitization — the 16-character Minecraft-safe display name with handle fallback, plus the plain-text pronoun suffix (#116); M48 signing-key chat server id — chat records name the persisted Ed25519 key id by default, with `chat_server_id` as an override (#118); M49 server-profile name/capability parity — blank `server_name` falls back to `client_name`, and capabilities derive from active features with an override (#120); M50 server-account token refresh — the worker checks the server account's OAuth token on a configurable cadence, with the existing expiry check skipping the network for a healthy token (#122); M51 automatic server-profile publish — a server-account login or startup resume re-publishes the descriptor through the existing best-effort writer (#124); M52 list-member cache — atpcraft's default 300-second cache with stale and fresh-miss refresh, reused by explicit reads, gate checks and the sweep (#126); M53 configurable OAuth scope — `oauth_scope` replaces the default base and still appends each Colibri grant once when the bridge is enabled (#128); M54 required OAuth grants — a narrow base gains the player write grants, and the server scope adds its descriptor and stream grants (#130); M55 configurable browser-link lifetime — `browser_link_ttl_seconds` is sent as the browser link's `ttl_seconds` and bounded to 60–3600 seconds (#132); M56 label signing core — canonical CBOR and K-256 label signatures for the labeler (#134); M57 label log and queryLabels — owner-only key persistence, durable signed labels and the public query endpoint (#136); M58 live label subscription — canonical DAG-CBOR frames, cursor backfill/live fan-out, FutureCursor and permissive CORS for the public XRPC reads (#138); M59 labeler service declaration — default-off server-account `app.bsky.labeler.service` upsert, 11-value vocabulary, narrow OAuth grant and labeler capability (#140); M60 labeler PLC identity publication — public labeler identity route, DID-document merge that preserves existing entries, PDS sign/submit and labeler-identity commands (#142); M61 labeler game triggers — join/logout/sweep hooks, rolling `player` badge, `online` presence, startup recovery and the admin emission route (#144); M62 op-level and vanilla-stat labels — forced join sweep, `admin`, playtime tiers and achievements (#146); M63 RPG discovery and player-data aspects — server-tick capture/restore, atpcraft gzip-NBT/JSON wire formats, link-gated self-service, deterministic equipment records and optional OAuth grants (#111); M64 browser skin upload — one-time `/skin/{token}` links for linked players, browser OAuth, PNG validation, and signed `at.atpcraft.player.skin` publishing with the game worker's Ed25519 key, preserving the cape and foreign endorsements, with in-game application blocked on a native Horizon setter (#113); M65 profile-field editing — authenticated get/put of `app.bsky.actor.profile`, preserving every other field, with a narrow OAuth grant and a live PDS check (#150); M66 profile avatar and banner uploads — local PNG/JPEG validation, `uploadBlob`, merged blob references preserving every other field, and live PDS checks (#152); M67 v0.4.0 release — generic record browsing, linked-player names and lexicon hosting, the labeler, player-data aspects and RPG discovery, browser skin upload, and profile editing through M66 (#160); M68 automatic player-data sync — default-off leave/join hooks gated in the worker, sharing the M63 aspect encoder and restoring trusted peer snapshots through the raw `native_player_logging_out` target (#162). History is atomic-scoped and linear (see the hard rules above).

<!-- allowed-agents -->
## Allowed agents

Only **Claude** (Anthropic), **Mistral** (Mistral AI) and **OpenCode** (Sesh) may be used as coding agents in this repository. This rule supersedes any earlier agent-attribution guidance in this file. This limit keeps the repository's contributor list clean: every agent credited in a commit trailer appears as a contributor. It governs commit metadata only, so outside contributors may use any tool, as long as their commits credit only the agents listed here.

- Agent-assisted commits must credit only one of those agents:
  - `Co-Authored-By: Claude <noreply@anthropic.com>`
  - `Co-Authored-By: Mistral Vibe <vibe@mistral.ai>`
  - `Co-Authored-By: OpenCode <noreply@opencode.ai>`
- Allowed agent footers are `🤖 Generated with [Claude Code](https://claude.com/claude-code)`, `🤖 Generated with [Mistral Vibe](https://mistral.ai)` and `🤖 Generated with [OpenCode](https://opencode.ai)`.
- Do not add `Co-Authored-By:` trailers, `Generated with` footers, author names, or committer identities for any other agent or AI tool.
- Do not credit another agent in commit metadata.
