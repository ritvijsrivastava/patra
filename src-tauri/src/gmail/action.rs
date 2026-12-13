//! The mail actions the UI can ask for, and the Gmail label change each one is.
//!
//! Every action is a label change on one message. Trash and untrash have their own Gmail
//! endpoints, but the outbox (`outbox.rs`) works with label changes only and picks the endpoint
//! when it sends.

use serde::Deserialize;

pub const INBOX: &str = "INBOX";
pub const TRASH: &str = "TRASH";
pub const SPAM: &str = "SPAM";
pub const STARRED: &str = "STARRED";
pub const UNREAD: &str = "UNREAD";

/// The labels an action adds and removes.
pub struct Labels {
    pub add: &'static [&'static str],
    pub remove: &'static [&'static str],
}

/// What the UI sends: the action's name in `snake_case`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Remove `INBOX`.
    Archive,
    /// Add `INBOX`.
    MoveToInbox,
    /// Add `TRASH`. Gmail also drops `INBOX` (UNVERIFIED), so the local copy does too.
    Trash,
    /// Remove `TRASH`.
    Restore,
    /// Add `SPAM`, remove `INBOX`.
    Spam,
    /// Remove `SPAM`, add `INBOX`.
    NotSpam,
    Star,
    Unstar,
    MarkRead,
    MarkUnread,
}

impl Action {
    /// Every action, for tests.
    #[cfg(test)]
    pub const ALL: [Action; 10] = [
        Action::Archive,
        Action::MoveToInbox,
        Action::Trash,
        Action::Restore,
        Action::Spam,
        Action::NotSpam,
        Action::Star,
        Action::Unstar,
        Action::MarkRead,
        Action::MarkUnread,
    ];

    /// The label change. Pure, so the table in `docs/plans/phase-5-actions.md` is testable
    /// without a network.
    pub fn labels(self) -> Labels {
        let (add, remove): (&'static [&'static str], &'static [&'static str]) = match self {
            Action::Archive => (&[], &[INBOX]),
            Action::MoveToInbox => (&[INBOX], &[]),
            Action::Trash => (&[TRASH], &[INBOX]),
            Action::Restore => (&[], &[TRASH]),
            Action::Spam => (&[SPAM], &[INBOX]),
            Action::NotSpam => (&[INBOX], &[SPAM]),
            Action::Star => (&[STARRED], &[]),
            Action::Unstar => (&[], &[STARRED]),
            Action::MarkRead => (&[], &[UNREAD]),
            Action::MarkUnread => (&[UNREAD], &[]),
        };
        Labels { add, remove }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(action: Action) -> (Vec<&'static str>, Vec<&'static str>) {
        let l = action.labels();
        (l.add.to_vec(), l.remove.to_vec())
    }

    #[test]
    fn every_action_is_the_label_change_in_the_plan() {
        assert_eq!(of(Action::Archive), (vec![], vec!["INBOX"]));
        assert_eq!(of(Action::MoveToInbox), (vec!["INBOX"], vec![]));
        assert_eq!(of(Action::Trash), (vec!["TRASH"], vec!["INBOX"]));
        assert_eq!(of(Action::Restore), (vec![], vec!["TRASH"]));
        assert_eq!(of(Action::Spam), (vec!["SPAM"], vec!["INBOX"]));
        assert_eq!(of(Action::NotSpam), (vec!["INBOX"], vec!["SPAM"]));
        assert_eq!(of(Action::Star), (vec!["STARRED"], vec![]));
        assert_eq!(of(Action::Unstar), (vec![], vec!["STARRED"]));
        assert_eq!(of(Action::MarkRead), (vec![], vec!["UNREAD"]));
        assert_eq!(of(Action::MarkUnread), (vec!["UNREAD"], vec![]));
    }

    #[test]
    fn an_action_never_adds_and_removes_the_same_label() {
        for action in Action::ALL {
            let (add, remove) = of(action);
            assert!(add.iter().all(|l| !remove.contains(l)), "{action:?}");
            assert!(
                !add.is_empty() || !remove.is_empty(),
                "{action:?} does nothing"
            );
        }
    }

    #[test]
    fn the_inverse_pairs_undo_each_other() {
        for (a, b) in [
            (Action::Archive, Action::MoveToInbox),
            (Action::Trash, Action::Restore),
            (Action::Spam, Action::NotSpam),
            (Action::Star, Action::Unstar),
            (Action::MarkRead, Action::MarkUnread),
        ] {
            let (add_a, remove_a) = of(a);
            let (add_b, remove_b) = of(b);
            // The labels b adds are among those a removed, and the other way round. Trash and
            // restore are the one exception: trash also drops INBOX, restore does not bring it back.
            if a != Action::Trash {
                assert_eq!(add_b, remove_a, "{b:?} undoes {a:?}");
                assert_eq!(remove_b, add_a, "{b:?} undoes {a:?}");
            } else {
                assert_eq!(remove_b, add_a);
            }
        }
    }

    #[test]
    fn the_ui_names_are_snake_case() {
        let parse = |s: &str| serde_json::from_str::<Action>(&format!("\"{s}\""));
        assert_eq!(parse("move_to_inbox").unwrap(), Action::MoveToInbox);
        assert_eq!(parse("not_spam").unwrap(), Action::NotSpam);
        assert_eq!(parse("mark_unread").unwrap(), Action::MarkUnread);
        assert!(parse("delete_forever").is_err());
        assert!(parse("MarkRead").is_err());
    }
}
