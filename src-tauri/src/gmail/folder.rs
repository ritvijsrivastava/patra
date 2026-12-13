//! The folders a user can sync. A folder is a Gmail label, or Archive, which is a search.
//! This is the one place that says what is in a folder, both for Gmail (what to list) and for
//! the local database (which stored messages belong to it).

use super::Error;
use crate::db::Membership;

/// Id of the Archive folder. Not a Gmail label id.
const ARCHIVE_ID: &str = "ARCHIVE";
/// Gmail search for archived mail: in no mailbox view. Searches leave out spam and trash.
pub const ARCHIVE_QUERY: &str = "-in:inbox -in:sent -in:drafts";
/// A message with any of these labels is not archived.
const NOT_ARCHIVED: [&str; 5] = ["INBOX", "SENT", "DRAFT", "SPAM", "TRASH"];
/// A message with either of these labels is in no mailbox folder (Inbox, Sent, Drafts) but its
/// own. Gmail's listing leaves such messages out, and a message that was just moved to Trash
/// keeps its `SENT` label until Gmail says otherwise.
const NOT_IN_A_MAILBOX: [&str; 2] = ["SPAM", "TRASH"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Folder {
    /// Messages carrying this Gmail label id.
    Label(String),
    /// Messages that are in no mailbox view.
    Archive,
}

impl Folder {
    pub fn inbox() -> Self {
        Folder::Label("INBOX".into())
    }

    /// The folders offered in the UI, in display order.
    pub fn defaults() -> Vec<Folder> {
        let label = |id: &str| Folder::Label(id.into());
        vec![
            Folder::inbox(),
            Folder::Archive,
            label("SENT"),
            label("DRAFT"),
            label("SPAM"),
            label("TRASH"),
        ]
    }

    /// Looks up one of the [`defaults`](Folder::defaults) by the id the UI sends.
    pub fn parse(id: &str) -> Result<Self, Error> {
        Self::defaults()
            .into_iter()
            .find(|f| f.id() == id)
            .ok_or_else(|| Error::Other(format!("unknown folder {id}")))
    }

    pub fn id(&self) -> &str {
        match self {
            Folder::Label(id) => id,
            Folder::Archive => ARCHIVE_ID,
        }
    }

    pub fn name(&self) -> &str {
        match self.id() {
            "INBOX" => "Inbox",
            "SENT" => "Sent",
            "DRAFT" => "Drafts",
            "SPAM" => "Spam",
            "TRASH" => "Trash",
            "ARCHIVE" => "Archive",
            other => other,
        }
    }

    /// Which stored messages are in this folder. Spam and Trash hold what carries their label; the
    /// other label folders leave out messages that carry `SPAM` or `TRASH`.
    pub fn membership(&self) -> Membership<'_> {
        match self {
            Folder::Label(id) if NOT_IN_A_MAILBOX.contains(&id.as_str()) => {
                Membership::HasLabel(id)
            }
            Folder::Label(id) => Membership::HasLabelButNone(id, &NOT_IN_A_MAILBOX),
            Folder::Archive => Membership::HasNoneOf(&NOT_ARCHIVED),
        }
    }

    /// Whether a message with these labels is in this folder.
    pub fn contains(&self, labels: &[String]) -> bool {
        self.membership().matches(labels)
    }

    /// `sync_state` key: absent (never synced), `in_progress` or `done`.
    pub fn state_key(&self) -> String {
        format!("folder:{}:state", self.id())
    }

    /// `sync_state` key: `nextPageToken` of the listing page to fetch next, during a first sync.
    pub fn page_token_key(&self) -> String {
        format!("folder:{}:page_token", self.id())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_label_folder_holds_messages_with_that_label() {
        assert!(Folder::inbox().contains(&labels(&["INBOX", "UNREAD"])));
        assert!(!Folder::inbox().contains(&labels(&["SENT"])));
    }

    #[test]
    fn a_mailbox_folder_leaves_out_trashed_and_spam_messages_but_those_folders_hold_them() {
        let sent = Folder::Label("SENT".into());
        assert!(sent.contains(&labels(&["SENT", "UNREAD"])));
        assert!(
            !sent.contains(&labels(&["SENT", "TRASH"])),
            "trashed from Sent"
        );
        assert!(!Folder::inbox().contains(&labels(&["INBOX", "SPAM"])));
        assert!(Folder::Label("TRASH".into()).contains(&labels(&["SENT", "TRASH"])));
        assert!(Folder::Label("SPAM".into()).contains(&labels(&["SPAM"])));
    }

    #[test]
    fn archive_holds_messages_outside_inbox_sent_drafts_spam_and_trash() {
        assert!(Folder::Archive.contains(&labels(&[])));
        assert!(Folder::Archive.contains(&labels(&["CATEGORY_UPDATES", "IMPORTANT"])));
        for label in NOT_ARCHIVED {
            assert!(
                !Folder::Archive.contains(&labels(&["IMPORTANT", label])),
                "{label}"
            );
        }
    }

    #[test]
    fn ids_round_trip_and_unknown_ids_are_rejected() {
        for folder in Folder::defaults() {
            assert_eq!(Folder::parse(folder.id()).unwrap(), folder);
        }
        assert!(Folder::parse("Label_1").is_err());
    }

    #[test]
    fn folders_have_their_own_sync_keys() {
        assert_eq!(Folder::inbox().state_key(), "folder:INBOX:state");
        assert_eq!(
            Folder::Archive.page_token_key(),
            "folder:ARCHIVE:page_token"
        );
    }
}
