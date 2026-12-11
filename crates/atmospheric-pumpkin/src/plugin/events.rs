//! Pumpkin event hooks.
//!
//! No hook waits on the worker. The pre-login gate refuses the first attempt
//! with a short "verifying" reason, queues a bounded check, and caches the
//! worker's verdict for the next attempt. Chat, join and leave hooks only
//! enqueue notices for the scheduler.

use pumpkin_plugin_api::events::{
    AsyncPlayerPreLoginEvent, EventHandler, EventPriority, PlayerAdvancementDoneEvent,
    PlayerChatEvent, PlayerCustomPayloadEvent, PlayerDeathEvent, PlayerJoinEvent, PlayerLeaveEvent,
};
use pumpkin_plugin_api::text::TextComponent;
use pumpkin_plugin_api::uuid;
use pumpkin_plugin_api::wit::pumpkin::plugin::event::{
    AsyncPlayerPreLoginEventData, PlayerAdvancementDoneEventData, PlayerChatEventData,
    PlayerCustomPayloadEventData, PlayerDeathEventData, PlayerJoinEventData, PlayerLeaveEventData,
};
use pumpkin_plugin_api::{Context, Server};

use crate::config::settings::ChatMirror;

use super::{companion, runtime, tasks, work::Request};

const GATE_OFFLINE: &str = "Atmospheric is verifying join permissions; please reconnect shortly.";
const GATE_DENIED: &str = "You are not permitted on this server.";

/// Register the gate and the notice/mirror hooks.
pub fn register(context: &Context) {
    // The pre-login event is cancellable and has the authenticated UUID. It
    // must not wait: refusing once and caching the verdict avoids stalling the
    // server while the worker reads AppView and the identity service.
    let _ = context.register_event_handler(JoinGate, EventPriority::Highest, true);
    let _ = context.register_event_handler(ChatMirrorHandler, EventPriority::Normal, false);
    let _ = context.register_event_handler(JoinNotice, EventPriority::Normal, false);
    let _ = context.register_event_handler(LeaveNotice, EventPriority::Normal, false);
    let _ = context.register_event_handler(DeathPost, EventPriority::Normal, false);
    let _ = context.register_event_handler(AchievementPost, EventPriority::Normal, false);
    let _ = context.register_event_handler(CompanionPayload, EventPriority::Normal, false);
}

fn refuse(data: &mut AsyncPlayerPreLoginEventData, reason: &str) {
    data.cancelled = true;
    data.kick_message = TextComponent::text(reason);
}

struct JoinGate;

impl EventHandler<AsyncPlayerPreLoginEvent> for JoinGate {
    fn handle(
        &self,
        _server: Server,
        mut data: AsyncPlayerPreLoginEventData,
    ) -> AsyncPlayerPreLoginEventData {
        let rt = runtime::runtime();
        if data.cancelled || !rt.gate_required() || !rt.gate_enabled() {
            return data;
        }

        let uuid = data.player_uuid.clone();
        if let Some((allowed, message)) = rt.gate_verdict(&uuid) {
            if !allowed {
                let reason = if message.is_empty() {
                    GATE_DENIED
                } else {
                    &message
                };
                refuse(&mut data, reason);
            }
            return data;
        }

        // One request per player is enough; a second spammed attempt must not
        // create extra worker reads while the first is still in flight.
        if rt.has_pending_gate(&uuid) {
            refuse(&mut data, GATE_OFFLINE);
            return data;
        }

        let Ok(bridge) = rt.bridge() else {
            refuse(&mut data, GATE_OFFLINE);
            return data;
        };
        let request_id = bridge.next_request_id();
        rt.note_gate_request(request_id, &uuid);
        rt.queue(runtime::Work {
            request: Request::JoinGateCheck {
                request_id,
                player_uuid: uuid,
                player_name: data.player_name.clone(),
            },
            target: None,
            console: false,
        });
        refuse(&mut data, GATE_OFFLINE);
        data
    }
}

struct ChatMirrorHandler;

impl EventHandler<PlayerChatEvent> for ChatMirrorHandler {
    fn handle(&self, _server: Server, data: PlayerChatEventData) -> PlayerChatEventData {
        let rt = runtime::runtime();
        if data.cancelled || rt.chat_mirror() == ChatMirror::Off {
            return data;
        }
        // Commands should not become chat records, and a player who is not the
        // configured operator must never publish through the worker's one
        // logged-in account, whatever their permission level says.
        if data.message.starts_with('/') || !rt.is_operator_player(&data.player) {
            return data;
        }
        let request = match rt.chat_mirror() {
            ChatMirror::Off => return data,
            ChatMirror::Notice => {
                Request::Notice(format!("{}: {}", data.player.get_name(), data.message))
            }
            ChatMirror::Record => Request::PostChatAuto(data.message.clone()),
        };
        rt.queue(runtime::Work::fire_and_forget(request));
        data
    }
}

struct JoinNotice;

impl EventHandler<PlayerJoinEvent> for JoinNotice {
    fn handle(&self, _server: Server, data: PlayerJoinEventData) -> PlayerJoinEventData {
        if !data.cancelled {
            let rt = runtime::runtime();
            let player_uuid = uuid::to_string(data.player.get_id());
            let player_name = data.player.get_name();
            rt.queue(runtime::Work::fire_and_forget(Request::Notice(format!(
                "{player_name} joined the game"
            ))));
            // M45/M47: the worker reads the linked profile unauthenticated and
            // emits a PlayerProfile event with the composed nickname.
            rt.queue(runtime::Work::fire_and_forget(
                Request::CheckPlayerProfile {
                    player_uuid: player_uuid.clone(),
                    player_name: player_name.clone(),
                },
            ));
            // M61/M62: assert the online label and milestones for this join.
            rt.queue(runtime::Work::fire_and_forget(Request::LabelerSweep {
                players: vec![tasks::labeler_player(&data.player)],
            }));
        }
        data
    }
}

struct LeaveNotice;

impl EventHandler<PlayerLeaveEvent> for LeaveNotice {
    fn handle(&self, _server: Server, data: PlayerLeaveEventData) -> PlayerLeaveEventData {
        if !data.cancelled {
            let rt = runtime::runtime();
            let player_uuid = uuid::to_string(data.player.get_id());
            rt.queue(runtime::Work::fire_and_forget(Request::Notice(format!(
                "{} left the game",
                data.player.get_name()
            ))));
            // M61: the rolling `player` badge stays; only `online` is negated.
            rt.queue(runtime::Work::fire_and_forget(Request::LabelerPlayerLeft {
                player_uuid,
            }));
        }
        data
    }
}

/// Death and advancement posts use the worker's **single** account, so only
/// the configured operator's own event may be queued. Every other player's
/// line is dropped here, never rewritten under that account.
struct DeathPost;

impl EventHandler<PlayerDeathEvent> for DeathPost {
    fn handle(&self, _server: Server, data: PlayerDeathEventData) -> PlayerDeathEventData {
        let rt = runtime::runtime();
        if !data.cancelled && rt.is_operator_player(&data.player) {
            let text = plain_text(&data.death_message.get_text());
            if !text.is_empty() {
                rt.queue(runtime::Work::fire_and_forget(Request::PostDeathMessage(
                    text,
                )));
            }
        }
        data
    }
}

struct AchievementPost;

impl EventHandler<PlayerAdvancementDoneEvent> for AchievementPost {
    fn handle(
        &self,
        _server: Server,
        data: PlayerAdvancementDoneEventData,
    ) -> PlayerAdvancementDoneEventData {
        let rt = runtime::runtime();
        if !data.cancelled && rt.is_operator_player(&data.player) {
            let title = achievement_title(&data.advancement_id);
            let text = plain_text(&format!(
                "{} has made the advancement [{title}]",
                data.player.get_name()
            ));
            rt.queue(runtime::Work::fire_and_forget(Request::PostAchievement(
                text,
            )));
        }
        data
    }
}

/// Flatten a translated component or composed announcement into one bounded
/// line. Control characters cannot reach a Bluesky post or a Colibri notice.
fn plain_text(text: &str) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    flat.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

/// The Pumpkin advancement event carries an id, not a display component. Use
/// the last path segment as atpcraft's announcement title would read.
fn achievement_title(id: &str) -> String {
    let tail = id.rsplit([':', '/']).next().unwrap_or("Advancement");
    let words: Vec<String> = tail
        .split('_')
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        "Advancement".into()
    } else {
        words.join(" ")
    }
}

/// Inbound companion commands. This handler only reassembles bytes and
/// enqueues work; the scheduler performs every bridge call. The UUID comes
/// from the authenticated Pumpkin player, never from the client payload.
struct CompanionPayload;

impl EventHandler<PlayerCustomPayloadEvent> for CompanionPayload {
    fn handle(
        &self,
        _server: Server,
        data: PlayerCustomPayloadEventData,
    ) -> PlayerCustomPayloadEventData {
        if data.channel != companion::CHANNEL {
            return data;
        }
        let player_uuid = uuid::to_string(data.player.get_id());
        let player_name = data.player.get_name();
        if let Ok(Some(json)) = companion::collect(&player_uuid, &data.data)
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&json)
            && let Ok(request) = Request::from_companion_json(&value, &player_uuid, &player_name)
        {
            runtime::runtime().queue(runtime::Work {
                request,
                target: None,
                console: false,
            });
        }
        data
    }
}

#[cfg(test)]
mod tests {
    use super::{achievement_title, plain_text};

    #[test]
    fn player_posts_are_flat_and_bounded() {
        let text = plain_text("Alex\nwas §cslain\u{0007} by a zombie");
        assert_eq!(text, "Alex was §cslain by a zombie");
        let long = plain_text(&"x".repeat(500));
        assert_eq!(long.chars().count(), 200);
    }

    #[test]
    fn advancement_ids_become_readable_titles() {
        assert_eq!(
            achievement_title("minecraft:story/mine_stone"),
            "Mine Stone"
        );
        assert_eq!(
            achievement_title("minecraft:adventure/kill_a_mob"),
            "Kill A Mob"
        );
        assert_eq!(achievement_title(""), "Advancement");
    }
}
