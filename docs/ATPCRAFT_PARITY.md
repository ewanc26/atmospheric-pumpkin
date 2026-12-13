# atpcraft parity matrix

Goal: match atpcraft's end-user behaviour in the Pumpkin build, 1:1 for players and operators. The internals may differ.

Important: the Pumpkin build (`crates/atmospheric-pumpkin/src/plugin/commands.rs`) registers only `/atp` with these literals: `status`, `login` (no handle), `logout`, `refresh`, `profile <subject>`, `post <text>`, `chat <text>`, `notifications`, `link`, `colibri status|start|reconnect|stop`. The README's wider command table (`skin`, `server`, `warrants`, `records`, `follow`, and others) describes the older Horizon and companion surface and is **not** present in the Pumpkin build. Rows below say which build they refer to.

Status key: **Done** (same command, same visible result), **Partial** (feature exists under another name or with a narrower result), **Missing**, **Verify** (needs a live check before it can be marked).

Source reference: `atpcraft` at `5bda5b6` (Minecraft 26.1.2 Fabric mod). Command roots: `/bluesky` (alias `/b`), `/skin` (alias `/s`), `/atpcraft`.

## Player commands

| atpcraft surface | Behaviour | atmospheric today | Status |
| --- | --- | --- | --- |
| `/bluesky`, `/b` | Starts browser OAuth sign-in for the player's own account, with a clickable link in chat | `/bluesky` and `/b` start the same browser sign-in through the identity sidecar (sealed per-player sessions). The link is plain text | Built, in-game check pending |
| `/bluesky status` | Shows account, DID, session and PDS sync health | `/bluesky status` shows account, DID and session state. The PDS-sync and last-push lines are not tracked | Partial |
| PDS sync expiry message | Tells the player to run `/bluesky` to restore sync | No matching message | Missing |
| `/skin`, `/s` | Sends a single-use browser link to upload a PNG; requires a Bluesky login | `/skin` and `/s` (and `/atp skin`) send the same single-use browser link through the identity sidecar; the link is shown in chat | Built, in-game check pending |
| `/skin <path> [default\|slim]` | Not in atpcraft at `5bda5b6`: `/skin` only sends the upload link, and Classic/Slim is chosen on the upload page | Upload page offers Classic and Slim (`/skin` and `/s`) | Not applicable |
| Skin shown in game | Applies the signed textures property and refreshes other players' view | Not implemented; `set-skin` only stores the profile field and does not broadcast (see notes) | Missing |
| `/atpcraft name display set\|reset <player> [name]` | Sets or resets the chat display name | `/atpcraft name display` (op level 3); local override, needs a linked Bluesky account | Built, in-game check pending |
| `/atpcraft name profile set\|reset <player> [name]` | Sets or resets the tab-list name | `/atpcraft name profile` (op level 3); local override | Built, in-game check pending |
| `/atpcraft name all set\|reset <player> [name]` | Sets both | `/atpcraft name all` (op level 3); local override | Built, in-game check pending |
| `/atpcraft name info <player>` | Shows profile name, handle, display name, DID, session | `/atpcraft name info` as one chat line (overrides and handle; no DID or session lines) | Partial |
| Live status team (`streamplace_live`, prefix `[● live]`) | Adds players with a fresh `app.bsky.actor.status` record (under 5 minutes) to a team with a live prefix | M69: worker sweep every 30 seconds plus the plugin's scoreboard team. Built and unit-tested; in-game check pending | Partial |
| Pronoun and profile placeholders | Chat and tab names use pronouns and profile fields | Linked-player name and pronoun handling is in the worker's join path (M45/M47); no in-game placeholder set | Partial |
| Clickable links in chat | Sign-in, skin upload and Colibri prompts use clickable components with hover text | Links are plain text; chat replies parse § colour codes | Partial |

## Operator commands

| atpcraft surface | Behaviour | atmospheric today | Status |
| --- | --- | --- | --- |
| `/atpcraft serveraccount login\|status` | Server account login and status | Not in the Pumpkin build; the server account is managed by the worker, not by in-game commands | Missing |
| `/atpcraft colibri status\|reconnect` | Colibri bridge status and reconnect | `/atp colibri status\|start\|reconnect\|stop` (no `send`) | Partial |
| `/atpcraft labeler status` | Labeler status and counts | `/atpcraft labeler status` shows the DID, labels emitted, labels active and live subscribers (no preset or active-player lines) | Partial |
| `/atpcraft labeler enable\|disable\|reload\|stats` | Labeler control | Not built; `status` covers the counts | Missing |
| `/atpcraft labeler did-info\|link-account\|request-plc-token\|submit-plc-update\|plc-status` | PLC and account linking for the labeler | Sidecar only (M60), not in game | Missing |
| `/atpcraft labeler publish-declaration` | Publishes the labeler declaration | Sidecar only (M59), not in game | Missing |
| `/atpcraft labeler label add\|remove\|list` | Manages labels in game | Sidecar admin route only (M61/M62), not in game | Missing |

## Notes

- `set-skin` in the Pumpkin 0.3.0 host (`crates/pumpkin-wasm-host/src/player.rs:2648`) writes only the game-profile `textures` property. It sends no packets, so other players keep the old skin. A refresh needs `send-raw-packet` to every online player, with the Java packets hand-encoded. The textures value also needs a signature, and atpcraft's `SkinTextureSigner` source has not been checked yet.
- The `/bluesky` and `/skin` roots need the same results as atpcraft's. Aliases can be registered as extra `Command::new` names with the same handler. `Command::new` takes a list of names (see `crates/atmospheric-pumpkin/src/plugin/commands.rs:80`).

## Next steps (in order)

1. Done: `/bluesky`, `/b`, `/skin`, `/s`, `/bluesky status` and `/atpcraft name` (display, profile, all, info) are built; see the rows above for in-game status.
2. Compare `/bluesky status` and the skin-upload messages against atpcraft in game.
3. Clickable chat components for the sign-in, upload and Colibri prompts.
4. `/atpcraft name` admin commands: built on the `/atpcraft` root; in-game check pending.
5. Live status team and placeholders.
6. In-game skin application (needs the broadcast work above).
7. Labeler in-game commands, or a 1:1 mapping of the sidecar's admin routes.
