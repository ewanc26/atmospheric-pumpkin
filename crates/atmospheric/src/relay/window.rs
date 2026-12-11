//! Fixed one-minute windows of relay activity (#184).
//!
//! The counter keeps two numbers for the open window, post-create events and
//! every other event, plus a short per-account allowance that stops one DID
//! from driving the weather alone. Nothing else is kept: no DID, no text, no
//! record content. Time is passed in by the caller as microseconds since the
//! Unix epoch, so the boundaries are testable without a clock.

use std::collections::HashMap;

use crate::weather::activity::{WEATHER_MAX_COUNT, WindowActivity};

/// Length of one counting window, in microseconds.
pub const WINDOW_MICROS: u64 = 60_000_000;

/// Most empty windows reported for one catch-up step. Beyond this the band has
/// already decayed to calm, so later empty windows add nothing.
pub const MAX_IDLE_WINDOWS: u64 = 10;

/// Events one sender fingerprint may contribute to a window. With the Breeze
/// threshold at 20, a single account can never raise the band on its own.
pub const PER_DID_EVENT_CAP: u8 = 5;

/// Distinct sender fingerprints tracked per window. Beyond this the window is
/// already far past the Gale threshold, so new accounts are simply ignored.
pub const MAX_TRACKED_DIDS: usize = 10_000;

/// The two buckets a relay event can fall into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    /// A `create` commit for `app.bsky.feed.post`.
    Post,
    /// Any other event: other commits, identity, account and unknown kinds.
    Other,
}

#[derive(Debug)]
struct Open {
    index: u64,
    activity: WindowActivity,
    senders: HashMap<u64, u8>,
}

/// Counts events into fixed windows and reports each window once it closes.
#[derive(Debug, Default)]
pub struct WindowCounter {
    open: Option<Open>,
}

impl WindowCounter {
    /// Counts one event observed at `now_micros`. Returns the windows that
    /// closed before it, oldest first. `sender` is the one-way fingerprint from
    /// the relay classifier; `None` is one anonymous source per window.
    pub fn record(
        &mut self,
        kind: EventKind,
        sender: Option<u64>,
        now_micros: u64,
    ) -> Vec<WindowActivity> {
        let closed = self.advance(now_micros);
        let Some(open) = self.open.as_mut() else {
            return closed;
        };
        if !allow(open, sender) {
            return closed;
        }
        let count = match kind {
            EventKind::Post => &mut open.activity.posts,
            EventKind::Other => &mut open.activity.events,
        };
        *count = count.saturating_add(1).min(WEATHER_MAX_COUNT);
        closed
    }

    /// Closes every window that ended before `now_micros` without counting
    /// anything, so a silent relay still decays to calm. Returns the closed
    /// windows, oldest first, with empty windows for any silent minutes.
    pub fn advance(&mut self, now_micros: u64) -> Vec<WindowActivity> {
        let index = now_micros / WINDOW_MICROS;
        let Some(open) = self.open.as_ref() else {
            self.open = Some(Open {
                index,
                activity: WindowActivity::default(),
                senders: HashMap::new(),
            });
            return Vec::new();
        };
        if open.index >= index {
            // Same window, or a clock that stepped backwards: keep counting.
            return Vec::new();
        }
        let idle = (index - open.index - 1).min(MAX_IDLE_WINDOWS);
        let mut closed = Vec::with_capacity(1 + idle as usize);
        closed.push(open.activity);
        closed.extend((0..idle).map(|_| WindowActivity::default()));
        self.open = Some(Open {
            index,
            activity: WindowActivity::default(),
            senders: HashMap::new(),
        });
        closed
    }
}

/// Charges one event to the sender's per-window allowance. `false` when the
/// sender is already at the cap or the tracking table is full.
fn allow(open: &mut Open, sender: Option<u64>) -> bool {
    let Some(sender) = sender else {
        // Anonymous frames share a reserved key, so a flood without a DID is
        // capped like any other single source.
        return charge(open, u64::MAX);
    };
    charge(open, sender)
}

fn charge(open: &mut Open, sender: u64) -> bool {
    if let Some(count) = open.senders.get_mut(&sender) {
        if *count >= PER_DID_EVENT_CAP {
            return false;
        }
        *count += 1;
        return true;
    }
    if open.senders.len() >= MAX_TRACKED_DIDS {
        return false;
    }
    open.senders.insert(sender, 1);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: u64 = WINDOW_MICROS;

    #[test]
    fn events_inside_one_window_are_counted_together() {
        let mut counter = WindowCounter::default();
        assert!(counter.record(EventKind::Post, Some(1), 0).is_empty());
        assert!(counter.record(EventKind::Other, Some(2), 1).is_empty());
        assert!(
            counter
                .record(EventKind::Post, Some(3), MINUTE - 1)
                .is_empty()
        );
        let closed = counter.record(EventKind::Post, Some(4), MINUTE);
        assert_eq!(
            closed,
            vec![WindowActivity {
                posts: 2,
                events: 1
            }]
        );
    }

    #[test]
    fn one_sender_cannot_exceed_its_allowance() {
        let mut counter = WindowCounter::default();
        for _ in 0..100 {
            counter.record(EventKind::Post, Some(7), 0);
        }
        let closed = counter.advance(MINUTE);
        assert_eq!(
            closed,
            vec![WindowActivity {
                posts: u32::from(PER_DID_EVENT_CAP),
                events: 0
            }]
        );
    }

    #[test]
    fn the_allowance_is_per_window() {
        let mut counter = WindowCounter::default();
        for _ in 0..100 {
            counter.record(EventKind::Post, Some(7), 0);
        }
        let first = counter.advance(MINUTE);
        assert_eq!(first[0].posts, u32::from(PER_DID_EVENT_CAP));
        for _ in 0..100 {
            counter.record(EventKind::Post, Some(7), MINUTE + 1);
        }
        let second = counter.advance(2 * MINUTE);
        assert_eq!(second[0].posts, u32::from(PER_DID_EVENT_CAP));
    }

    #[test]
    fn many_senders_add_up() {
        let mut counter = WindowCounter::default();
        for sender in 0..40 {
            for _ in 0..PER_DID_EVENT_CAP {
                counter.record(EventKind::Post, Some(sender), 0);
            }
        }
        let closed = counter.advance(MINUTE);
        assert_eq!(closed[0].posts, 40 * u32::from(PER_DID_EVENT_CAP));
    }

    #[test]
    fn anonymous_frames_share_one_allowance() {
        let mut counter = WindowCounter::default();
        for _ in 0..100 {
            counter.record(EventKind::Other, None, 0);
        }
        let closed = counter.advance(MINUTE);
        assert_eq!(closed[0].events, u32::from(PER_DID_EVENT_CAP));
    }

    #[test]
    fn the_sender_table_is_bounded() {
        let mut counter = WindowCounter::default();
        for sender in 0..(MAX_TRACKED_DIDS as u64 + 100) {
            counter.record(EventKind::Other, Some(sender), 0);
        }
        let closed = counter.advance(MINUTE);
        assert_eq!(closed[0].events, MAX_TRACKED_DIDS as u32);
    }

    #[test]
    fn the_boundary_belongs_to_the_next_window() {
        let mut counter = WindowCounter::default();
        assert!(
            counter
                .record(EventKind::Post, Some(1), MINUTE - 1)
                .is_empty()
        );
        let closed = counter.record(EventKind::Other, Some(1), MINUTE);
        assert_eq!(
            closed,
            vec![WindowActivity {
                posts: 1,
                events: 0
            }]
        );
        let later = counter.advance(2 * MINUTE);
        assert_eq!(
            later,
            vec![WindowActivity {
                posts: 0,
                events: 1
            }]
        );
    }

    #[test]
    fn a_window_with_no_events_yields_zero() {
        let mut counter = WindowCounter::default();
        assert!(counter.advance(5).is_empty());
        let closed = counter.advance(MINUTE);
        assert_eq!(closed, vec![WindowActivity::default()]);
    }

    #[test]
    fn silent_minutes_report_empty_windows() {
        let mut counter = WindowCounter::default();
        counter.record(EventKind::Post, Some(1), 0);
        let closed = counter.record(EventKind::Post, Some(1), 3 * MINUTE);
        assert_eq!(
            closed,
            vec![
                WindowActivity {
                    posts: 1,
                    events: 0
                },
                WindowActivity::default(),
                WindowActivity::default(),
            ]
        );
    }

    #[test]
    fn long_silences_report_at_most_the_idle_cap() {
        let mut counter = WindowCounter::default();
        counter.record(EventKind::Other, Some(1), 0);
        let closed = counter.advance(1_000 * MINUTE);
        assert_eq!(closed.len(), 1 + MAX_IDLE_WINDOWS as usize);
        assert_eq!(closed[0].events, 1);
        assert!(closed[1..].iter().all(|w| *w == WindowActivity::default()));
    }

    #[test]
    fn a_clock_that_steps_backwards_keeps_the_open_window() {
        let mut counter = WindowCounter::default();
        counter.record(EventKind::Post, Some(1), 5 * MINUTE);
        assert!(
            counter
                .record(EventKind::Post, Some(2), 4 * MINUTE)
                .is_empty()
        );
        let closed = counter.advance(6 * MINUTE);
        assert_eq!(
            closed,
            vec![WindowActivity {
                posts: 2,
                events: 0
            }]
        );
    }

    #[test]
    fn counts_saturate_at_the_validation_cap() {
        let mut counter = WindowCounter::default();
        counter.record(EventKind::Post, Some(1), 0);
        if let Some(open) = counter.open.as_mut() {
            open.activity.posts = WEATHER_MAX_COUNT;
        }
        counter.record(EventKind::Post, Some(2), 1);
        let closed = counter.advance(MINUTE);
        assert_eq!(closed[0].posts, WEATHER_MAX_COUNT);
        assert!(closed[0].validate().is_ok());
    }
}
