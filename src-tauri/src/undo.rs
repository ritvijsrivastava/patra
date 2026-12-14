//! The undo tokens of recent mail actions, kept in memory for [`UNDO_HOLD`] (Phase 6, part A).
//!
//! An action returns a token. The token stands for the changes the action really made, so
//! `message_undo` can reverse exactly those (a star on a message that already was starred changed
//! nothing and is not undone). A token works once and only inside the undo hold, the same 5
//! seconds a change is held back from Gmail (`gmail/outbox.rs`). It is not stored on disk: after
//! a restart the changes are sent and there is nothing to undo.
//!
//! Pure (the clock is passed in), so it is tested without Tauri.

use crate::db::MessageChange;
use crate::gmail::outbox::UNDO_HOLD;
use serde::Serialize;
use std::{collections::HashMap, sync::Mutex, time::Instant};

/// What the UI gets back from an action: the token to pass to `message_undo`, and how long it
/// stays valid (the toast shows for the same time).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct UndoToken {
    pub id: u64,
    pub expires_in_ms: u64,
}

struct Entry {
    /// The reverse of each change that was made.
    changes: Vec<MessageChange>,
    expires_at: Instant,
}

#[derive(Default)]
struct Inner {
    next_id: u64,
    entries: HashMap<u64, Entry>,
}

/// Registered with `app.manage(...)` in `lib.rs`.
#[derive(Default)]
pub struct UndoStore {
    inner: Mutex<Inner>,
}

impl UndoStore {
    /// Keeps the changes that undo an action and returns the token for them. Tokens that have
    /// expired are forgotten.
    pub fn insert(&self, undo: Vec<MessageChange>, now: Instant) -> UndoToken {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.retain(|_, e| e.expires_at > now);
        inner.next_id += 1;
        let id = inner.next_id;
        inner.entries.insert(
            id,
            Entry {
                changes: undo,
                expires_at: now + UNDO_HOLD,
            },
        );
        UndoToken {
            id,
            expires_in_ms: UNDO_HOLD.as_millis() as u64,
        }
    }

    /// Hands out the changes of a token, once. `None` when the token is unknown, was used, or
    /// has expired.
    pub fn take(&self, id: u64, now: Instant) -> Option<Vec<MessageChange>> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.retain(|_, e| e.expires_at > now);
        inner.entries.remove(&id).map(|e| e.changes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::LabelChange;
    use std::time::Duration;

    fn change(message_id: i64) -> Vec<MessageChange> {
        vec![MessageChange {
            message_id,
            change: LabelChange {
                add: vec!["INBOX".into()],
                remove: vec![],
            },
        }]
    }

    #[test]
    fn a_token_returns_its_changes_once() {
        let store = UndoStore::default();
        let now = Instant::now();
        let token = store.insert(change(7), now);

        assert_eq!(token.expires_in_ms, 5000);
        assert_eq!(store.take(token.id, now), Some(change(7)));
        assert_eq!(store.take(token.id, now), None, "a token works once");
    }

    #[test]
    fn a_token_works_until_the_hold_is_over() {
        let store = UndoStore::default();
        let now = Instant::now();
        let token = store.insert(change(1), now);

        let almost = now + UNDO_HOLD - Duration::from_millis(1);
        assert_eq!(store.take(token.id, almost), Some(change(1)));

        let token = store.insert(change(1), now);
        assert_eq!(
            store.take(token.id, now + UNDO_HOLD),
            None,
            "expired after 5 s"
        );
    }

    #[test]
    fn tokens_are_distinct_and_independent() {
        let store = UndoStore::default();
        let now = Instant::now();
        let a = store.insert(change(1), now);
        let b = store.insert(change(2), now);

        assert_ne!(a.id, b.id);
        assert_eq!(store.take(b.id, now), Some(change(2)));
        assert_eq!(store.take(a.id, now), Some(change(1)));
        assert_eq!(store.take(999, now), None, "unknown token");
    }

    #[test]
    fn expired_tokens_are_forgotten_on_the_next_insert() {
        let store = UndoStore::default();
        let now = Instant::now();
        store.insert(change(1), now);
        store.insert(change(2), now + UNDO_HOLD * 2);

        let inner = store.inner.lock().unwrap();
        assert_eq!(inner.entries.len(), 1);
    }
}
