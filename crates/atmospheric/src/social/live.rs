//! Live status (M69): the `app.bsky.actor.status` record that drives the
//! in-game live team. The window and the rule match atpcraft's
//! `DynamicLiveTeam`: a status record counts while its `createdAt` is at most
//! five minutes old. A record without a parseable `createdAt` falls back to a
//! numeric record key read as Unix seconds, as atpcraft does.

use crate::card::digest::epoch_seconds;

/// The collection atpcraft reads for live status.
pub const LIVE_COLLECTION: &str = "app.bsky.actor.status";

/// How old a status record may be and still count as live, in seconds.
pub const LIVE_WINDOW_SECONDS: i64 = 300;

/// Whether the player is live at Unix time `now`. `records` is the
/// collection in listRecords order, newest first. Only the newest record is
/// consulted, so an older record never keeps a player live.
pub fn is_live(records: &[(String, serde_json::Value)], now: i64) -> bool {
    let Some((rkey, value)) = records.first() else {
        return false;
    };
    let within = |published: i64| now - published <= LIVE_WINDOW_SECONDS;
    match value.get("createdAt").and_then(serde_json::Value::as_str) {
        Some(created_at) => epoch_seconds(created_at).is_some_and(within),
        None => rkey.parse::<i64>().is_ok_and(within),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_800_000_000;

    fn record(rkey: &str, value: serde_json::Value) -> (String, serde_json::Value) {
        (rkey.to_string(), value)
    }

    #[test]
    fn no_records_is_not_live() {
        assert!(!is_live(&[], NOW));
    }

    #[test]
    fn a_fresh_created_at_is_live() {
        let created = crate::card::digest::epoch_seconds("2026-11-23T09:30:00.000Z").unwrap();
        let iso = "2026-11-23T09:30:00.000Z";
        let now = created + 120;
        assert!(is_live(&[record("3kx", json!({ "createdAt": iso }))], now));
    }

    #[test]
    fn the_window_edge_is_inclusive_and_one_second_past_is_not_live() {
        let iso = "2026-11-23T09:30:00.000Z";
        let created = crate::card::digest::epoch_seconds(iso).unwrap();
        let records = [record("3kx", json!({ "createdAt": iso }))];
        assert!(is_live(&records, created + LIVE_WINDOW_SECONDS));
        assert!(!is_live(&records, created + LIVE_WINDOW_SECONDS + 1));
    }

    #[test]
    fn only_the_newest_record_counts() {
        // The newest record is an hour old; the older one is a minute old.
        // The older record must not keep the player live.
        let newest = json!({ "createdAt": "2026-11-23T08:30:00.000Z" });
        let older = json!({ "createdAt": "2026-11-23T09:29:00.000Z" });
        let records = [record("3newest", newest), record("3older", older)];
        let older_epoch = crate::card::digest::epoch_seconds("2026-11-23T09:29:00.000Z").unwrap();
        assert!(!is_live(&records, older_epoch + 60));
    }

    #[test]
    fn a_numeric_rkey_is_the_fallback_without_created_at() {
        let fresh_key = (NOW - 60).to_string();
        assert!(is_live(&[record(&fresh_key, json!({}))], NOW));
        let old_key = (NOW - 3_600).to_string();
        assert!(!is_live(&[record(&old_key, json!({}))], NOW));
    }

    #[test]
    fn an_unparseable_created_at_is_not_live() {
        assert!(!is_live(
            &[record("3kx", json!({ "createdAt": "not a time" }))],
            NOW
        ));
    }

    #[test]
    fn the_sweep_and_status_wire_format_is_stable() {
        use crate::{Command, Event, LiveStatusEntry, SweepPlayer};
        let uuid = "00000000-0000-4000-8000-000000000001";
        assert_eq!(
            serde_json::to_string(&Command::LiveSweep {
                players: vec![SweepPlayer {
                    player_uuid: uuid.into(),
                    player_name: "Alex".into(),
                }],
            })
            .unwrap(),
            format!(
                r#"{{"LiveSweep":{{"players":[{{"player_uuid":"{uuid}","player_name":"Alex"}}]}}}}"#
            )
        );
        assert_eq!(
            serde_json::to_string(&Event::LiveStatus {
                players: vec![LiveStatusEntry {
                    player_uuid: uuid.into(),
                    live: true,
                }],
            })
            .unwrap(),
            format!(r#"{{"LiveStatus":{{"players":[{{"player_uuid":"{uuid}","live":true}}]}}}}"#)
        );
    }
}
