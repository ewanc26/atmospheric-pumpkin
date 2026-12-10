//! Classification of one Jetstream message (#184).
//!
//! Only the event kind, the commit operation, the collection and a one-way
//! fingerprint of the sender are read. Every other field, including the record
//! body, is skipped by serde and dropped with the message, so no post text or
//! handle reaches the counters. The fingerprint is kept only for the current
//! window, so the per-account rate limit never retains a DID.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use super::window::EventKind;
use serde::Deserialize;

/// The collection whose `create` commits count as posts.
pub const POST_COLLECTION: &str = "app.bsky.feed.post";

#[derive(Deserialize)]
struct Message {
    kind: String,
    #[serde(default)]
    did: Option<String>,
    #[serde(default)]
    commit: Option<Commit>,
}

#[derive(Deserialize)]
struct Commit {
    #[serde(default)]
    operation: Option<String>,
    #[serde(default)]
    collection: Option<String>,
}

/// One classified relay message: its bucket and the sender's fingerprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Classified {
    pub kind: EventKind,
    /// `None` when the message carries no sender DID. Real Jetstream frames
    /// always do; a missing one is counted as a single anonymous source.
    pub did: Option<u64>,
}

/// Classifies one relay message. Malformed JSON, a non-object payload or a
/// missing `kind` is an error; an unknown `kind` is a valid `Other` event.
pub fn classify(text: &str) -> Result<Classified, String> {
    let message: Message =
        serde_json::from_str(text).map_err(|error| format!("malformed relay message: {error}"))?;
    let is_post = message.kind == "commit"
        && message.commit.as_ref().is_some_and(|commit| {
            commit.operation.as_deref() == Some("create")
                && commit.collection.as_deref() == Some(POST_COLLECTION)
        });
    Ok(Classified {
        kind: if is_post {
            EventKind::Post
        } else {
            EventKind::Other
        },
        did: message.did.as_deref().map(fingerprint),
    })
}

/// A stable in-process fingerprint of a DID. Collisions only ever let two
/// accounts share one rate-limit allowance, never retain or reveal the DID.
fn fingerprint(did: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    did.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_post_create_commit_is_a_post() {
        let text = r#"{"did":"did:plc:x","time_us":1,"kind":"commit","commit":{"rev":"r","operation":"create","collection":"app.bsky.feed.post","rkey":"3k","record":{"text":"hello"},"cid":"b"}}"#;
        assert_eq!(classify(text).unwrap().kind, EventKind::Post);
    }

    #[test]
    fn the_sender_fingerprint_is_stable_and_distinct() {
        let one = classify(r#"{"did":"did:plc:one","kind":"identity"}"#).unwrap();
        let again = classify(r#"{"did":"did:plc:one","kind":"account"}"#).unwrap();
        let other = classify(r#"{"did":"did:plc:two","kind":"identity"}"#).unwrap();
        assert_eq!(one.did, again.did);
        assert_ne!(one.did, other.did);
        assert!(one.did.is_some());
    }

    #[test]
    fn a_missing_did_is_anonymous() {
        let classified = classify(r#"{"kind":"identity"}"#).unwrap();
        assert_eq!(classified.did, None);
    }

    #[test]
    fn other_operations_and_collections_are_other() {
        let delete = r#"{"kind":"commit","commit":{"operation":"delete","collection":"app.bsky.feed.post"}}"#;
        let like = r#"{"kind":"commit","commit":{"operation":"create","collection":"app.bsky.feed.like"}}"#;
        let missing = r#"{"kind":"commit","commit":{}}"#;
        assert_eq!(classify(delete).unwrap().kind, EventKind::Other);
        assert_eq!(classify(like).unwrap().kind, EventKind::Other);
        assert_eq!(classify(missing).unwrap().kind, EventKind::Other);
    }

    #[test]
    fn unknown_and_non_commit_kinds_are_other() {
        assert_eq!(
            classify(r#"{"kind":"identity"}"#).unwrap().kind,
            EventKind::Other
        );
        assert_eq!(
            classify(r#"{"kind":"account"}"#).unwrap().kind,
            EventKind::Other
        );
        assert_eq!(
            classify(r#"{"kind":"brand-new"}"#).unwrap().kind,
            EventKind::Other
        );
        let spoof = r#"{"kind":"identity","commit":{"operation":"create","collection":"app.bsky.feed.post"}}"#;
        assert_eq!(classify(spoof).unwrap().kind, EventKind::Other);
    }

    #[test]
    fn malformed_input_is_rejected_without_panicking() {
        for text in [
            "",
            "{",
            "not json",
            "[]",
            "null",
            r#"{"time_us":1}"#,
            r#"{"kind":7}"#,
            "\u{0}\u{1}{\"kind\"",
        ] {
            assert!(classify(text).is_err(), "accepted {text:?}");
        }
    }
}
