//! A bounded ring buffer of serialized worker events.
//!
//! Every event the worker emits gets the next sequence number, starting at
//! one, and is kept, already serialized in the stdio wire format, until the
//! buffer is full; then the oldest entry is dropped. Reads never consume:
//! a reader passes the last sequence number it has seen (`after`, 0 for
//! "from the start") and gets everything newer, so retries and several
//! readers are safe. A reader that fell behind the buffer is told how many
//! events it missed.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use serde_json::value::RawValue;
use tokio::sync::watch;

/// How many events the bridge keeps for readers by default.
pub const DEFAULT_CAPACITY: usize = 4096;

/// One buffered event: its sequence number and its stdio-format JSON, kept
/// as the exact string serde wrote so it is re-emitted byte-for-byte.
/// `request_id` is the bridge-layer correlation id of the command that was
/// active when this event was recorded; it is `None` for unsolicited events
/// that arrived with no active command correlation.
#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub seq: u64,
    pub event: Box<RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.seq == other.seq
            && self.event.get() == other.event.get()
            && self.request_id == other.request_id
    }
}

/// The latest state events, for a consumer that starts or reloads after the
/// worker already emitted them. Only the newest of each kind is kept, so a
/// late reader never replays old kick, decision or capability-bearing events.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Snapshot {
    /// The newest sequence number at the time of the read.
    pub cursor: u64,
    /// The latest `JoinGateState` event, if one has been emitted.
    pub join_gate: Option<Box<RawValue>>,
    /// The latest `Session` event, if one has been emitted.
    pub session: Option<Box<RawValue>>,
}

/// The result of one cursor read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Page {
    /// Entries newer than the requested cursor, oldest first.
    pub events: Vec<Entry>,
    /// The cursor to pass as `after` on the next read.
    pub next: u64,
    /// Events newer than the cursor that were dropped from the full buffer
    /// before this read; 0 when nothing was lost.
    pub missed: u64,
    /// True when the requested cursor was ahead of the newest event (a cursor
    /// from an earlier bridge process) and the read restarted from 0.
    pub reset: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Signal {
    latest: u64,
    stopped: bool,
}

#[derive(Debug)]
struct Ring {
    entries: VecDeque<Entry>,
    capacity: usize,
    latest: u64,
    join_gate: Option<Box<RawValue>>,
    session: Option<Box<RawValue>>,
}

/// The shared event record: written by the bridge's event pump thread, read
/// by the HTTP handlers.
#[derive(Debug)]
pub struct Journal {
    ring: Mutex<Ring>,
    signal: watch::Sender<Signal>,
}

impl Journal {
    /// A journal that keeps at most `capacity` events (at least one).
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            ring: Mutex::new(Ring {
                entries: VecDeque::with_capacity(capacity.min(DEFAULT_CAPACITY)),
                capacity,
                latest: 0,
                join_gate: None,
                session: None,
            }),
            signal: watch::Sender::new(Signal::default()),
        }
    }

    /// Append one event in its stdio wire format and wake waiting readers.
    /// Returns the event's sequence number.
    pub fn push<T: Serialize>(&self, event: &T) -> u64 {
        self.push_with_request_id(event, None)
    }

    /// Append one event and attach an optional bridge request id.
    pub fn push_with_request_id<T: Serialize>(&self, event: &T, request_id: Option<String>) -> u64 {
        let event = serde_json::to_string(event).unwrap_or_else(|error| {
            serde_json::json!({ "Failed": { "message": format!("unserializable event: {error}") } })
                .to_string()
        });
        let event = RawValue::from_string(event)
            .unwrap_or_else(|_| RawValue::from_string("null".into()).expect("null is JSON"));
        let seq = {
            let mut ring = self
                .ring
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            ring.latest += 1;
            let seq = ring.latest;
            // Serde writes externally tagged events with no whitespace, so a
            // prefix check is enough to spot the two state events without
            // parsing every notification or capability URL.
            let text = event.get();
            if text.starts_with("{\"JoinGateState\":") {
                ring.join_gate = Some(event.clone());
            } else if text.starts_with("{\"Session\":") {
                ring.session = Some(event.clone());
            }
            if ring.entries.len() == ring.capacity {
                ring.entries.pop_front();
            }
            ring.entries.push_back(Entry {
                seq,
                event,
                request_id,
            });
            seq
        };
        self.signal.send_modify(|signal| signal.latest = seq);
        seq
    }

    /// Mark the worker as gone: waiting readers return at once, and the HTTP
    /// layer reports the worker as stopped.
    pub fn stop(&self) {
        self.signal.send_modify(|signal| signal.stopped = true);
    }

    /// Whether the worker's event stream has ended.
    pub fn is_stopped(&self) -> bool {
        self.signal.borrow().stopped
    }

    /// The newest sequence number handed out (0 before the first event).
    pub fn latest(&self) -> u64 {
        self.ring
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .latest
    }

    /// The latest state events, for a consumer that connected late.
    pub fn snapshot(&self) -> Snapshot {
        let ring = self
            .ring
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        Snapshot {
            cursor: ring.latest,
            join_gate: ring.join_gate.clone(),
            session: ring.session.clone(),
        }
    }

    /// Everything newer than `after`, at most `limit` entries (at least one).
    pub fn read(&self, after: u64, limit: usize) -> Page {
        let ring = self
            .ring
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let reset = after > ring.latest;
        let after = if reset { 0 } else { after };
        let oldest = ring
            .entries
            .front()
            .map_or(ring.latest + 1, |entry| entry.seq);
        // Sequence numbers after+1 .. oldest-1 were dropped from the buffer.
        let missed = oldest.saturating_sub(after + 1);
        let events: Vec<Entry> = ring
            .entries
            .iter()
            .filter(|entry| entry.seq > after)
            .take(limit.max(1))
            .cloned()
            .collect();
        let next = events
            .last()
            .map_or(after.max(oldest.saturating_sub(1)), |entry| entry.seq);
        Page {
            events,
            next,
            missed,
            reset,
        }
    }

    /// Wait up to `timeout` for an event newer than `after`, or for the worker
    /// to stop. Returns at once when either is already true.
    pub async fn wait_beyond(&self, after: u64, timeout: Duration) {
        if timeout.is_zero() {
            return;
        }
        let mut receiver = self.signal.subscribe();
        let ready = receiver.wait_for(|signal| signal.latest > after || signal.stopped);
        let _ = tokio::time::timeout(timeout, ready).await;
    }

    /// Wait until the worker's event stream has ended.
    pub async fn wait_stopped(&self) {
        let mut receiver = self.signal.subscribe();
        let _ = receiver.wait_for(|signal| signal.stopped).await;
    }
}

impl Default for Journal {
    fn default() -> Self {
        Self::new(DEFAULT_CAPACITY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_are_cursor_based_and_non_destructive() {
        let journal = Journal::new(8);
        assert_eq!(journal.push(&json!("a")), 1);
        assert_eq!(journal.push(&json!("b")), 2);
        assert_eq!(journal.push(&json!("c")), 3);

        let all = journal.read(0, 100);
        assert_eq!(
            all.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(all.next, 3);
        assert_eq!(all.missed, 0);
        assert!(!all.reset);
        assert!(all.events.iter().all(|e| e.request_id.is_none()));

        // Reading again returns the same entries: nothing was consumed.
        assert_eq!(journal.read(0, 100), all);

        let tail = journal.read(2, 100);
        assert_eq!(tail.events.len(), 1);
        assert_eq!(tail.events[0].event.get(), r#""c""#);

        let none = journal.read(3, 100);
        assert!(none.events.is_empty());
        assert_eq!(none.next, 3);
    }

    #[test]
    fn request_id_attaches_to_pushed_events() {
        let journal = Journal::new(8);
        journal.push(&json!({"Session":"LoggedOut"}));
        journal.push_with_request_id(&json!({"Status":"ok"}), Some("bridge-1".into()));
        journal.push_with_request_id(&json!({"Posted":{"uri":"at://x"}}), Some("bridge-1".into()));
        journal.push(&json!({"Notifications":{"items":[]}}));

        let page = journal.read(0, 10);
        assert_eq!(page.events[0].request_id, None);
        assert_eq!(page.events[1].request_id.as_deref(), Some("bridge-1"));
        assert_eq!(page.events[2].request_id.as_deref(), Some("bridge-1"));
        assert_eq!(page.events[3].request_id, None);
    }

    #[test]
    fn events_keep_serdes_exact_text() {
        #[derive(Serialize)]
        struct Ordered {
            zulu: u8,
            alpha: u8,
        }
        let journal = Journal::new(8);
        journal.push(&Ordered { zulu: 1, alpha: 2 });
        // Field order is serde's, not a sorted map's.
        assert_eq!(
            journal.read(0, 10).events[0].event.get(),
            r#"{"zulu":1,"alpha":2}"#
        );
    }

    #[test]
    fn limit_pages_through_the_buffer() {
        let journal = Journal::new(8);
        for n in 0..5 {
            journal.push(&json!(n));
        }
        let first = journal.read(0, 2);
        assert_eq!(first.events.len(), 2);
        assert_eq!(first.next, 2);
        let second = journal.read(first.next, 2);
        assert_eq!(
            second.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            [3, 4]
        );
    }

    #[test]
    fn overflow_reports_missed_events() {
        let journal = Journal::new(3);
        for n in 0..5 {
            journal.push(&json!(n));
        }
        // Seqs 1 and 2 were dropped; 3..=5 remain.
        let page = journal.read(0, 100);
        assert_eq!(page.missed, 2);
        assert_eq!(
            page.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
            [3, 4, 5]
        );
        // A reader that saw seq 1 missed only seq 2.
        assert_eq!(journal.read(1, 100).missed, 1);
        // A caught-up reader missed nothing.
        assert_eq!(journal.read(4, 100).missed, 0);
    }

    #[test]
    fn a_cursor_from_the_future_resets_to_the_start() {
        let journal = Journal::new(8);
        journal.push(&json!("only"));
        let page = journal.read(500, 100);
        assert!(page.reset);
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.next, 1);
    }

    #[test]
    fn snapshot_keeps_only_the_latest_state_events() {
        let journal = Journal::new(4);
        journal.push(&json!({"JoinGateState":{"enabled":true,"list":"old","sweep_seconds":0}}));
        journal.push(&json!({"Session":"LoggedOut"}));
        journal.push(&json!({"Failed":{"message":"not state"}}));
        journal.push(&json!({"JoinGateState":{"enabled":false,"list":"new","sweep_seconds":60}}));
        journal.push(&json!({"Session":"LoggedOut"}));

        let snapshot = journal.snapshot();
        assert_eq!(snapshot.cursor, 5);
        assert_eq!(
            snapshot.join_gate.as_ref().map(|value| value.get()),
            Some(r#"{"JoinGateState":{"enabled":false,"list":"new","sweep_seconds":60}}"#)
        );
        assert_eq!(
            snapshot.session.as_ref().map(|value| value.get()),
            Some(r#"{"Session":"LoggedOut"}"#)
        );
    }

    #[tokio::test]
    async fn waiting_wakes_on_a_new_event_and_on_stop() {
        let journal = std::sync::Arc::new(Journal::new(8));
        let writer = std::sync::Arc::clone(&journal);
        let started = std::time::Instant::now();
        let push = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            writer.push(&json!("late"));
        });
        journal.wait_beyond(0, Duration::from_secs(10)).await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(journal.read(0, 10).events.len(), 1);
        push.join().unwrap();

        let writer = std::sync::Arc::clone(&journal);
        let stop = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            writer.stop();
        });
        let started = std::time::Instant::now();
        journal.wait_beyond(1, Duration::from_secs(10)).await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(journal.is_stopped());
        stop.join().unwrap();
    }

    #[tokio::test]
    async fn waiting_times_out_quietly() {
        let journal = Journal::new(8);
        let started = std::time::Instant::now();
        journal.wait_beyond(0, Duration::from_millis(30)).await;
        assert!(started.elapsed() >= Duration::from_millis(30));
        assert!(journal.read(0, 10).events.is_empty());
    }
}
