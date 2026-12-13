//! Scheduler-driven bridge work.
//!
//! Plugin callbacks share one sequential store on the host. Every socket
//! operation here is bounded by a timeout, commands are sent one at a time, and no
//! game callback waits on the worker. That is what keeps a slow, hung or dead
//! bridge from delaying a tick.

use pumpkin_plugin_api::logging::{LogLevel, log};
use pumpkin_plugin_api::permission::PermissionLevel;
use pumpkin_plugin_api::scheduler;
use pumpkin_plugin_api::team::TeamSettingsBuilder;
use pumpkin_plugin_api::text::TextComponent;
use pumpkin_plugin_api::wit::pumpkin::plugin::player::{
    BedrockDisconnectReason, BedrockKickOptions, JavaKickOptions,
};
use pumpkin_plugin_api::{
    CustomStatistic, Player, ScoreboardTeamExt, Server, StatisticCategory, uuid,
};
use serde_json::Value;

use crate::bridge::{event_kind, field, field_bool, field_str};

use super::companion;
use super::runtime::{self, Work};
use super::work::{LabelerPlayer, Request, SweepPlayer};

/// The M42 sweep uses the same reason as a denied first login. It never
/// contains a link, so it is safe to put on a disconnect screen.
const GATE_SWEEP_DENIED: &str = "You are not on this server's Bluesky whitelist.";
/// Pumpkin's registry id for `minecraft:ender_dragon`, used by M62.
const ENDER_DRAGON_ID: i32 = 44;

/// Poll twice a second. The bridge does not long-poll; `wait_ms` is always 0.
const POLL_TICKS: u64 = 10;

/// Schedule state replay and the recurring poll.
pub fn schedule() {
    scheduler::schedule_delayed_task(1, |_| async { seed() });
    scheduler::schedule_repeating_task(POLL_TICKS, POLL_TICKS, tick);
}

/// Replay the worker's latest state after load or hot reload. A failed seed
/// leaves the gate in its fail-closed startup state.
fn seed() {
    let rt = runtime::runtime();
    let Ok(join_gate) = rt.bridge().and_then(|bridge| bridge.seed()) else {
        return;
    };
    if let Some(state) = join_gate {
        apply_join_gate(&state);
    }
    rt.sync_instance();
}

async fn tick(server: Server) {
    let rt = runtime::runtime();
    let Ok(bridge) = rt.bridge() else {
        return;
    };
    if rt.sync_instance() {
        log(
            LogLevel::Info,
            "atmospheric worker restarted; cached decisions were cleared",
        );
    }

    if rt.refresh_due() {
        rt.queue(Work::fire_and_forget(Request::Refresh));
        rt.mark_refresh();
    }

    let (gate_due, labeler_due) = rt.sweeps_due();
    if gate_due || labeler_due {
        let (gate_players, labeler_players) = collect_players(&server, gate_due, labeler_due);
        if gate_due {
            rt.queue(Work::fire_and_forget(Request::JoinGateSweep {
                players: gate_players,
            }));
        }
        if labeler_due {
            rt.queue(Work::fire_and_forget(Request::LabelerSweep {
                players: labeler_players,
            }));
        }
        rt.mark_sweeps(gate_due, labeler_due);
    }

    if rt.live_sweep_due() {
        rt.mark_live_sweep();
        let live_players: Vec<SweepPlayer> = server
            .get_all_players()
            .iter()
            .map(|player| SweepPlayer {
                player_uuid: uuid::to_string(player.get_id()),
                player_name: player.get_name(),
            })
            .collect();
        if !live_players.is_empty() {
            rt.queue(Work::fire_and_forget(Request::LiveSweep {
                players: live_players,
            }));
        }
    }

    if let Some(work) = rt.expire_active(rt.response_timeout()) {
        if work.request.is_companion() {
            if let Some(uuid) = work.request.companion_uuid()
                && let Some(id) = work.request.request_id()
            {
                companion::send_failed(&server, uuid, id, "Atmospheric did not answer in time.")
                    .await;
            }
        } else if let Some(target) = work.target.as_deref() {
            runtime::tell_player(&server, target, "Atmospheric did not answer in time.");
        }
        if let Request::JoinGateCheck { request_id, .. } = work.request {
            rt.take_gate_uuid(request_id);
        }
    }

    let next = if rt.active().is_none() {
        rt.take_work()
    } else {
        None
    };
    if let Some(work) = next {
        match bridge.send_short(&work.request.command()) {
            Ok(()) => {
                if rt.sync_instance() {
                    log(
                        LogLevel::Info,
                        "atmospheric worker restarted; cached decisions were cleared",
                    );
                }
                if work.request.expects().is_some() {
                    rt.begin(work);
                } else if let Some(target) = work.target.as_deref() {
                    runtime::tell_player(&server, target, work.request.format(&Value::Null));
                }
            }
            Err(_) => {
                if work.request.is_companion() {
                    if let Some(uuid) = work.request.companion_uuid()
                        && let Some(id) = work.request.request_id()
                    {
                        companion::send_failed(
                            &server,
                            uuid,
                            id,
                            "The atmospheric bridge is unavailable.",
                        )
                        .await;
                    }
                } else if let Some(target) = work.target.as_deref() {
                    runtime::tell_player(&server, target, "The atmospheric bridge is unavailable.");
                }
                if let Request::JoinGateCheck { request_id, .. } = work.request {
                    rt.take_gate_uuid(request_id);
                }
            }
        }
    }

    match bridge.poll() {
        Ok(events) => {
            for event in events {
                if !apply_active(&event, &server).await {
                    apply_event(&event, &server).await;
                }
            }
        }
        Err(_) => log(LogLevel::Debug, "atmospheric bridge poll failed"),
    }

    if rt.digest_due() {
        rt.mark_digest();
        if let Some(text) = rt.take_digest() {
            runtime::tell_operators(&server, text).await;
        }
    }
}

/// Route an event to the one command waiting for it. `Failed` is accepted as
/// the answer to any active request; its text is shown only to the requester.
async fn apply_active(event: &Value, server: &Server) -> bool {
    let rt = runtime::runtime();
    let Some((work, _)) = rt.active() else {
        return false;
    };
    let failed = matches!(event_kind(event), Some("Failed" | "PlayerSessionFailed"));
    if !failed && !work.request.matches(event) {
        return false;
    }
    if failed && event_kind(event) == Some("PlayerSessionFailed") && !work.request.matches(event) {
        return false;
    }

    rt.finish();
    if work.request.is_companion() {
        companion::relay_event(server, event).await;
        return true;
    }
    match work.request {
        Request::JoinGateCheck { request_id, .. } => {
            if !failed {
                apply_gate_decision(event, request_id);
            } else {
                // No verdict: let the next login retry after recovery.
                rt.take_gate_uuid(request_id);
            }
        }
        Request::Refresh => {
            if !failed {
                apply_notifications(event);
            }
        }
        other => {
            if let Some(target) = work.target.as_deref() {
                if failed {
                    runtime::tell_player(
                        server,
                        target,
                        format!(
                            "Atmospheric worker error: {}",
                            field_str(event, "Failed", "message").unwrap_or("unknown failure")
                        ),
                    );
                } else {
                    runtime::tell_player(server, target, other.format(event));
                }
            }
        }
    }
    true
}

async fn apply_event(event: &Value, server: &Server) {
    match event_kind(event) {
        Some("JoinGateState") => apply_join_gate(event),
        Some("JoinGateKicks") => apply_gate_kicks(event, server).await,
        Some("LiveStatus") => apply_live_status(event, server),
        Some("PlayerProfile") => apply_player_profile(event, server),
        Some("Notifications") => apply_notifications(event),
        // Never log a Failed message: it may carry a capability URL. The
        // requester, if any, saw it through `apply_active` already.
        Some("Failed") => log(LogLevel::Warn, "the atmospheric worker reported an error"),
        // Per-player replies can arrive before their active request is
        // installed (authorize and logging-in notices do), so relay them by
        // UUID even when no request matched. The relay never logs or broadcasts.
        Some("PlayerSessionAuthorize")
        | Some("PlayerSessionStatus")
        | Some("PlayerSessionReady")
        | Some("PlayerSessionFailed")
        | Some("PlayerPosted")
        | Some("PlayerDataFetched")
        | Some("PlayerSkinImage")
        | Some("PlayerStatus") => companion::relay_event(server, event).await,
        // A decision without a live request is stale (usually from an earlier
        // worker instance). It can contain a link URL, so it is dropped here.
        Some("JoinGateDecision")
        | Some("BrowserLink")
        | Some("SkinUploadLink")
        | Some("OAuthAuthorize")
        | Some("PollReceipt")
        | Some("ColibriRemoteProfileMissing")
        | Some("ColibriProfileMissing") => {}
        Some(_) => {}
        None => {}
    }
}

fn apply_join_gate(event: &Value) {
    let enabled = field_bool(event, "JoinGateState", "enabled").unwrap_or(false);
    let sweep_seconds = field(event, "JoinGateState", "sweep_seconds")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let rt = runtime::runtime();
    rt.set_gate_enabled(rt.gate_required() && enabled);
    rt.set_gate_sweep_seconds(sweep_seconds);
}

/// Capture the online players once for both periodic sweeps. The worker
/// resolves UUIDs through the identity service; it never trusts a name.
fn collect_players(
    server: &Server,
    gate: bool,
    labeler: bool,
) -> (Vec<SweepPlayer>, Vec<LabelerPlayer>) {
    let players = server.get_all_players();
    let gate_players = if gate {
        players
            .iter()
            .map(|player| SweepPlayer {
                player_uuid: uuid::to_string(player.get_id()),
                player_name: player.get_name(),
            })
            .collect()
    } else {
        Vec::new()
    };
    let labeler_players = if labeler {
        players.iter().map(labeler_player).collect()
    } else {
        Vec::new()
    };
    (gate_players, labeler_players)
}

pub(crate) fn labeler_player(player: &Player) -> LabelerPlayer {
    let stat =
        |category: StatisticCategory, id: i32| player.get_statistic(category, id).max(0) as u64;
    let admin = matches!(
        player.get_permission_level(),
        PermissionLevel::One
            | PermissionLevel::Two
            | PermissionLevel::Three
            | PermissionLevel::Four
    );
    LabelerPlayer {
        player_uuid: uuid::to_string(player.get_id()),
        player_name: player.get_name(),
        admin,
        play_time_ticks: stat(StatisticCategory::Custom, CustomStatistic::PlayTime as i32),
        mob_kills: stat(StatisticCategory::Custom, CustomStatistic::MobKills as i32),
        deaths: stat(StatisticCategory::Custom, CustomStatistic::Deaths as i32),
        dragon_kills: stat(StatisticCategory::Killed, ENDER_DRAGON_ID),
    }
}

/// The worker reports linked players whose DID left the gate list. Only those
/// UUIDs are disconnected, and the reason is a fixed, link-free line.
async fn apply_gate_kicks(event: &Value, server: &Server) {
    let Some(players) = field(event, "JoinGateKicks", "players").and_then(Value::as_array) else {
        return;
    };
    for entry in players {
        let Some(text) = entry.get("player_uuid").and_then(Value::as_str) else {
            continue;
        };
        let Some(id) = uuid::parse(text) else {
            continue;
        };
        if let Some(player) = server.get_player_by_uuid(id) {
            if let Some(java) = player.as_java() {
                java.kick(JavaKickOptions::new(TextComponent::text(GATE_SWEEP_DENIED)))
                    .await;
            } else if let Some(bedrock) = player.as_bedrock() {
                bedrock
                    .kick(BedrockKickOptions::new(
                        BedrockDisconnectReason::Kicked,
                        GATE_SWEEP_DENIED,
                    ))
                    .await;
            }
        }
    }
}

/// The scoreboard team behind the live prefix (M69). The name is atpcraft's.
const LIVE_TEAM: &str = "streamplace_live";

/// Keep the live team in step with the worker's reads. Membership changes
/// only when the state differs, and an entry for a player who has left is
/// skipped, so a stale sweep cannot add anyone who is offline.
fn apply_live_status(event: &Value, server: &Server) {
    let Some(entries) = field(event, "LiveStatus", "players").and_then(Value::as_array) else {
        return;
    };
    for entry in entries {
        let Some(text) = entry.get("player_uuid").and_then(Value::as_str) else {
            continue;
        };
        let Some(live) = entry.get("live").and_then(Value::as_bool) else {
            continue;
        };
        let Some(id) = uuid::parse(text) else {
            continue;
        };
        let Some(player) = server.get_player_by_uuid(id) else {
            continue;
        };
        let scoreboard = player.get_world().get_scoreboard();
        let team = match scoreboard.get_team_handle(LIVE_TEAM) {
            Some(team) => team,
            None => scoreboard.register_new_team(LIVE_TEAM, live_team_settings()),
        };
        let name = player.get_name();
        let member = team.has_player(&name);
        if live && !member {
            team.add_player(&name);
        } else if !live && member {
            team.remove_player(&name);
        }
    }
}

/// atpcraft's live prefix: a grey bracket, a red dot, white "live", then a
/// grey bracket and a space. The legacy string carries the same colours.
fn live_team_settings() -> pumpkin_plugin_api::wit::pumpkin::plugin::scoreboard::TeamSettings {
    let prefix = TextComponent::from_legacy_string("§7[§c●§flive§7]§r ");
    TeamSettingsBuilder::new()
        .prefix(prefix)
        .suffix(TextComponent::text(""))
        .build()
}

/// Apply the player's display and tab-list names. An `/atpcraft name` override
/// wins over the composed Bluesky nickname; with neither set (after a reset),
/// the Minecraft name is restored. The event carries a canonical UUID, so a
/// rename cannot hit a different player.
fn apply_player_profile(event: &Value, server: &Server) {
    let Some(uuid_text) = field_str(event, "PlayerProfile", "player_uuid") else {
        return;
    };
    let Some(name) = field_str(event, "PlayerProfile", "player_name") else {
        return;
    };
    let Some(id) = uuid::parse(uuid_text) else {
        return;
    };
    let Some(player) = server.get_player_by_uuid(id) else {
        return;
    };
    let nickname = field_str(event, "PlayerProfile", "nickname")
        .filter(|nickname| !nickname.is_empty() && *nickname != name);
    let display_override =
        field_str(event, "PlayerProfile", "display_name").filter(|value| !value.is_empty());
    let tab_override =
        field_str(event, "PlayerProfile", "tab_name").filter(|value| !value.is_empty());
    let display = display_override.or(nickname).unwrap_or(name);
    player.set_display_name(TextComponent::text(display));
    match tab_override.or(nickname) {
        Some(tab) => player.set_tab_list_name(Some(TextComponent::text(tab))),
        None => player.set_tab_list_name(None),
    }
}

fn apply_gate_decision(event: &Value, request_id: u64) {
    let rt = runtime::runtime();
    let Some(uuid) = rt.take_gate_uuid(request_id) else {
        return;
    };
    let allowed = field_bool(event, "JoinGateDecision", "allowed").unwrap_or(false);
    let message = field_str(event, "JoinGateDecision", "message").unwrap_or_default();
    // The worker may include a fresh one-time link in a denial. A kick reason
    // is logged by the proxy, so never put a capability URL in it. `atp link`
    // remains the only path that carries the URL, and only to its requester.
    rt.cache_gate(&uuid, allowed, redact_urls(message));
}

/// Replace whitespace-delimited URLs before text can reach a kick, log or
/// action bar. This is intentionally broad: every event variant carrying a
/// one-time capability is covered, not just `BrowserLink`.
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

fn apply_notifications(event: &Value) {
    let Some(items) = field(event, "Notifications", "items").and_then(Value::as_array) else {
        return;
    };
    let lines: Vec<String> = items
        .iter()
        .take(8)
        .map(|item| {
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
            let short: String = snippet.chars().take(60).collect();
            format!("{reason} @{author}: {short}")
        })
        .collect();
    if lines.is_empty() {
        runtime::runtime().set_digest("No new notifications".into());
    } else {
        runtime::runtime().set_digest(lines.join(" | "));
    }
}

#[cfg(test)]
mod tests {
    use super::redact_urls;

    #[test]
    fn gate_reasons_never_contain_capability_urls() {
        let message = "This server requires a linked account. Open http://127.0.0.1:38080/link/one-time-secret within 10 minutes to link, then reconnect.";
        let redacted = redact_urls(message);
        assert!(!redacted.contains("http://"));
        assert!(!redacted.contains("one-time-secret"));
        assert!(redacted.contains("[link withheld]"));
        assert!(redacted.contains("requires a linked account"));
    }

    #[test]
    fn plain_gate_reasons_are_unchanged() {
        assert_eq!(
            redact_urls("You are not on this server's Bluesky whitelist."),
            "You are not on this server's Bluesky whitelist."
        );
    }
}
