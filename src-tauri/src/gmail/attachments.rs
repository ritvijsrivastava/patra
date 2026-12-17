//! Saving attachments to the Downloads folder (Phase 6, part B).
//!
//! The commands here download from Gmail (`Api::download_attachment`) and write with
//! `downloads::save_new_file`. They need the network, take no account lock (reading mail works
//! while the account syncs) and never open, run or change the mode of what they write.
//! Only counts and sizes are logged: a file name can be private.

use super::{
    Error, api::Api, blocking, mark_needs_login, open_session, require_account, session::Sessions,
};
use crate::{
    db::{self, AttachmentRef, Db},
    downloads,
};
use futures_util::{StreamExt, stream};
use log::{info, warn};
use serde::Serialize;
use std::path::{Path, PathBuf};
use tauri::State;

/// Files downloaded at the same time by Save all, through the same paced `Api`.
const SAVE_ALL_PARALLEL: usize = 2;
/// Most bytes one Save all writes. Gmail's own limit per message is 25 MB, so this is for a
/// message that was forwarded many times or whose sizes are wrong.
const SAVE_ALL_MAX_BYTES: u64 = 100 * 1024 * 1024;
/// Folder name when the message has no subject.
const FOLDER_FALLBACK: &str = "message";

/// A file that was saved.
#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct SavedFile {
    /// Full path, for the **Show folder** button.
    pub path: String,
    /// The name the file got, which can differ from the attachment's (cleaned, or `name (1)`).
    pub name: String,
    pub size: u64,
}

/// A file Save all could not save, and why, in words for the user.
#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct FailedFile {
    pub name: String,
    pub reason: String,
}

/// What Save all did. The UI says "Saved 2 of 3. 1 failed: Gmail no longer has it."
#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct SavedAll {
    /// The folder the files went into, or `None` when no file was saved (none is made then).
    pub folder: Option<String>,
    pub saved: Vec<SavedFile>,
    pub failed: Vec<FailedFile>,
}

/// Remembers a rejected sign-in, as `download_body` does, so the UI shows "sign in again".
async fn note_rejected_sign_in<T>(
    db: &Db,
    sessions: &Sessions,
    account_id: i64,
    result: &Result<T, Error>,
) {
    if matches!(result, Err(Error::NeedsLogin)) {
        mark_needs_login(db, sessions, account_id).await;
    }
}

/// Downloads one stored attachment and saves it in the Downloads folder, without a dialog.
///
/// Errors: `offline` (the UI says "Saving needs a connection."), `needs_login`, `needs_scope`,
/// `not_found` (Gmail no longer has the message or the part), `other` (too large, cannot write,
/// or the attachment is not stored any more: open the message again).
#[tauri::command]
pub async fn attachment_save(
    app: tauri::AppHandle,
    db: State<'_, Db>,
    sessions: State<'_, Sessions>,
    attachment_id: i64,
) -> Result<SavedFile, Error> {
    let attachment = find_attachment(&db, attachment_id).await?;
    let account = require_account(&db, attachment.account_id).await?;
    let dir = downloads::downloads_dir(&app)?;
    let saved = async {
        let api = open_session(&app, &sessions, &account).await?;
        save_from_gmail(&api, &attachment, &dir).await
    }
    .await;
    note_rejected_sign_in(&db, &sessions, account.id, &saved).await;
    let saved = saved?;
    info!(
        "account {}: saved an attachment, {} bytes",
        account.id, saved.size
    );
    Ok(saved)
}

/// Downloads the attachment and writes it into `dir`. Everything the command does except the
/// session and the choice of folder, so it is tested with the fake Gmail and a temporary folder.
async fn save_from_gmail(
    api: &Api,
    attachment: &AttachmentRef,
    dir: &Path,
) -> Result<SavedFile, Error> {
    let bytes = api.download_attachment(attachment).await?;
    let size = bytes.len() as u64;
    let (dir, name) = (dir.to_path_buf(), attachment.filename.clone());
    let path = blocking(move || Ok(downloads::save_new_file(&dir, &name, &bytes)?)).await?;
    Ok(SavedFile {
        name: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        path: path.to_string_lossy().into_owned(),
        size,
    })
}

/// The stored attachment, or an error that says to open the message again (its rows are
/// replaced when the body is saved again, so an old id may be gone).
async fn find_attachment(db: &Db, attachment_id: i64) -> Result<AttachmentRef, Error> {
    db.run(move |c| db::get_attachment(c, attachment_id))
        .await?
        .ok_or_else(|| {
            Error::Other("That attachment is not available. Open the message again.".into())
        })
}

/// The attachments Save all saves: everything except the inline images the message shows in its
/// body (they are part of the message, not files the user is waiting for).
fn saveable(attachments: Vec<AttachmentRef>) -> Vec<AttachmentRef> {
    attachments.into_iter().filter(|a| !a.is_inline).collect()
}

/// What the user reads for a failed file.
fn reason(error: &Error) -> String {
    match error {
        Error::NotFound => "Gmail no longer has it.".to_string(),
        Error::Offline => "There is no connection.".to_string(),
        other => other.to_string(),
    }
}

/// Saves every attachment of one message into a new folder in Downloads, named after the subject
/// (cleaned like a file name, `message` when there is none, `Subject (1)` when it exists). The
/// downloads run [`SAVE_ALL_PARALLEL`] at a time. A failure for one file does not stop the others.
///
/// Errors: `offline`, `needs_login`, `needs_scope` before anything was saved (no folder is made),
/// and `other` when the message has nothing to save or the sizes add up to more than 100 MB.
/// Once some file is saved such an error ends the run instead: the rest are listed as failed.
#[tauri::command]
pub async fn attachments_save_all(
    app: tauri::AppHandle,
    db: State<'_, Db>,
    sessions: State<'_, Sessions>,
    message_id: i64,
) -> Result<SavedAll, Error> {
    let (header, attachments) = db
        .run(move |c| {
            Ok((
                db::get_message_header(c, message_id)?,
                db::list_attachments(c, message_id)?,
            ))
        })
        .await?;
    let header = header.ok_or_else(|| Error::Other(format!("unknown message {message_id}")))?;
    let account = require_account(&db, header.account_id).await?;
    let dir = downloads::downloads_dir(&app)?;
    let subject = header.subject.unwrap_or_default();
    let saved = async {
        let api = open_session(&app, &sessions, &account).await?;
        save_all_from_gmail(
            &api,
            saveable(attachments),
            &dir,
            &subject,
            SAVE_ALL_MAX_BYTES,
        )
        .await
    }
    .await;
    note_rejected_sign_in(&db, &sessions, account.id, &saved).await;
    let saved = saved?;
    info!(
        "account {}: Save all saved {} of {}, {} bytes, {} failed",
        account.id,
        saved.saved.len(),
        saved.saved.len() + saved.failed.len(),
        saved.saved.iter().map(|f| f.size).sum::<u64>(),
        saved.failed.len()
    );
    Ok(saved)
}

/// The work of [`attachments_save_all`] without the session, the Downloads folder and the
/// database, so it is tested with the fake Gmail and a temporary folder.
async fn save_all_from_gmail(
    api: &Api,
    attachments: Vec<AttachmentRef>,
    parent: &Path,
    subject: &str,
    max_bytes: u64,
) -> Result<SavedAll, Error> {
    if attachments.is_empty() {
        return Err(Error::Other(
            "This message has no attachments to save.".into(),
        ));
    }
    let announced: u64 = attachments.iter().map(|a| a.size.max(0) as u64).sum();
    if announced > max_bytes {
        return Err(Error::Other(format!(
            "These attachments add up to more than {} MB. Save them one by one.",
            max_bytes / (1024 * 1024)
        )));
    }
    let names: Vec<String> = attachments.iter().map(|a| a.filename.clone()).collect();
    let mut results = stream::iter(attachments)
        .map(|attachment| async move {
            let bytes = api.download_attachment(&attachment).await;
            (attachment.filename, bytes)
        })
        .buffered(SAVE_ALL_PARALLEL);

    let mut done = SavedAll {
        folder: None,
        saved: Vec::new(),
        failed: Vec::new(),
    };
    let mut folder: Option<PathBuf> = None;
    let mut written: u64 = 0;
    let mut stopped: Option<Error> = None;
    let mut handled = 0;
    while let Some((name, result)) = results.next().await {
        handled += 1;
        let bytes = match result {
            Ok(bytes) => bytes,
            Err(e) if e.stops_a_run() => {
                stopped = Some(e);
                break;
            }
            Err(e) => {
                warn!("Save all: one file failed ({})", e.kind());
                done.failed.push(FailedFile {
                    name,
                    reason: reason(&e),
                });
                continue;
            }
        };
        if written + bytes.len() as u64 > max_bytes {
            done.failed.push(FailedFile {
                name,
                reason: "It would go over the 100 MB limit.".into(),
            });
            continue;
        }
        let target = match &folder {
            Some(folder) => folder.clone(),
            None => {
                let (parent, subject) = (parent.to_path_buf(), subject.to_string());
                let made = blocking(move || {
                    Ok(downloads::create_unique_dir(
                        &parent,
                        &subject,
                        FOLDER_FALLBACK,
                    )?)
                })
                .await?;
                folder = Some(made.clone());
                made
            }
        };
        let size = bytes.len() as u64;
        let (to, as_name) = (target, name.clone());
        match blocking(move || Ok(downloads::save_new_file(&to, &as_name, &bytes)?)).await {
            Ok(path) => {
                written += size;
                done.saved.push(SavedFile {
                    name: path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    path: path.to_string_lossy().into_owned(),
                    size,
                });
            }
            Err(e) => done.failed.push(FailedFile {
                name,
                reason: reason(&e),
            }),
        }
    }
    drop(results);

    // Files that were never tried because the run stopped.
    if let Some(error) = stopped {
        if done.saved.is_empty() {
            remove_if_empty(folder).await;
            return Err(error);
        }
        done.failed
            .extend(names[handled - 1..].iter().map(|name| FailedFile {
                name: name.clone(),
                reason: reason(&error),
            }));
    }
    if done.saved.is_empty() {
        remove_if_empty(folder.take()).await;
    }
    done.folder = folder.map(|f| f.to_string_lossy().into_owned());
    Ok(done)
}

/// Removes the Save all folder when nothing was saved into it (a failed write was the only
/// thing that happened). Best effort: it is only ever an empty folder.
async fn remove_if_empty(folder: Option<PathBuf>) {
    if let Some(folder) = folder {
        let _ = blocking(move || Ok(std::fs::remove_dir(folder)?)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gmail::test_support as mock;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use std::path::PathBuf;

    /// A temporary folder removed at the end of the test.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!("patra-att-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn attachment(filename: &str) -> AttachmentRef {
        AttachmentRef {
            id: 1,
            message_id: 1,
            account_id: 1,
            message_remote_id: "m1".into(),
            remote_part_id: Some("ATT".into()),
            part_id: Some("2".into()),
            filename: filename.into(),
            mime_type: "application/pdf".into(),
            size: 9,
            content_id: None,
            is_inline: false,
        }
    }

    fn answer(bytes: &[u8]) -> (u16, String) {
        let body = serde_json::json!({"size": bytes.len(), "data": URL_SAFE_NO_PAD.encode(bytes)});
        (200, body.to_string())
    }

    #[tokio::test]
    async fn an_attachment_is_downloaded_and_saved_into_the_folder() {
        let server = mock::serve(|_| answer(b"%PDF-1.7 body")).await;
        let dir = TempDir::new("save");

        let saved = save_from_gmail(&mock::api(&server), &attachment("Invoice.pdf"), &dir.0)
            .await
            .unwrap();

        assert_eq!(saved.name, "Invoice.pdf");
        assert_eq!(saved.size, 13);
        assert_eq!(PathBuf::from(&saved.path), dir.0.join("Invoice.pdf"));
        assert_eq!(std::fs::read(&saved.path).unwrap(), b"%PDF-1.7 body");
    }

    #[tokio::test]
    async fn a_second_save_of_the_same_name_keeps_both_files() {
        let server = mock::serve(|_| answer(b"data")).await;
        let dir = TempDir::new("twice");
        let api = mock::api(&server);

        let first = save_from_gmail(&api, &attachment("a.pdf"), &dir.0)
            .await
            .unwrap();
        let second = save_from_gmail(&api, &attachment("a.pdf"), &dir.0)
            .await
            .unwrap();

        assert_eq!(
            (first.name.as_str(), second.name.as_str()),
            ("a.pdf", "a (1).pdf")
        );
        assert!(Path::new(&first.path).exists() && Path::new(&second.path).exists());
    }

    #[tokio::test]
    async fn a_hostile_file_name_cannot_leave_the_folder() {
        let server = mock::serve(|_| answer(b"x")).await;
        let dir = TempDir::new("hostile");

        let saved = save_from_gmail(&mock::api(&server), &attachment("../../evil.sh"), &dir.0)
            .await
            .unwrap();

        assert_eq!(PathBuf::from(&saved.path), dir.0.join("evil.sh"));
        assert!(!dir.0.parent().unwrap().join("evil.sh").exists());
    }

    #[tokio::test]
    async fn a_failed_download_writes_nothing() {
        let server = mock::serve(|_| (404, "{}".into())).await;
        let dir = TempDir::new("fail");
        let mut gone = attachment("a.pdf");
        gone.remote_part_id = None;
        gone.part_id = Some("9".into());

        let result = save_from_gmail(&mock::api(&server), &gone, &dir.0).await;

        assert!(matches!(result, Err(Error::NotFound)));
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn offline_is_reported_as_offline_and_writes_nothing() {
        let dead = mock::serve(|_| answer(b"x")).await;
        let port = {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        let api = mock::api(&dead).for_test(format!("http://127.0.0.1:{port}"));
        let dir = TempDir::new("offline");

        let result = save_from_gmail(&api, &attachment("a.pdf"), &dir.0).await;

        assert!(matches!(result, Err(Error::Offline)));
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_folder_that_cannot_be_written_is_an_error() {
        let server = mock::serve(|_| answer(b"x")).await;
        let missing = std::env::temp_dir().join("patra-att-no-such-folder/inner");

        let result = save_from_gmail(&mock::api(&server), &attachment("a.pdf"), &missing).await;

        assert!(matches!(result, Err(Error::Other(_))));
    }

    // ---- Save all ------------------------------------------------------------------------

    /// An attachment with its own id, so the fake can answer each one differently.
    fn numbered(n: u32, filename: &str, size: i64) -> AttachmentRef {
        let mut a = attachment(filename);
        a.id = i64::from(n);
        a.remote_part_id = Some(format!("ATT{n}"));
        a.part_id = Some(n.to_string());
        a.size = size;
        a
    }

    /// Answers `ATT<n>` with the bytes `content-<n>`.
    async fn server_with_content() -> mock::Server {
        mock::serve(|target| {
            let id = target
                .rsplit('/')
                .next()
                .and_then(|t| t.split('?').next())
                .unwrap_or_default()
                .to_string();
            answer(format!("content-{id}").as_bytes())
        })
        .await
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn save_all_puts_every_file_in_one_folder_named_after_the_subject() {
        let server = server_with_content().await;
        let dir = TempDir::new("all");
        let items = vec![
            numbered(1, "a.pdf", 9),
            numbered(2, "b.png", 9),
            numbered(3, "c.txt", 9),
        ];

        let done = save_all_from_gmail(&mock::api(&server), items, &dir.0, "Invoice: March", 1000)
            .await
            .unwrap();

        let folder = dir.0.join("Invoice March");
        assert_eq!(done.folder.as_deref(), folder.to_str());
        assert_eq!(done.failed, []);
        assert_eq!(done.saved.len(), 3);
        assert_eq!(files_in(&folder), ["a.pdf", "b.png", "c.txt"]);
        assert_eq!(
            std::fs::read(folder.join("b.png")).unwrap(),
            b"content-ATT2"
        );
        assert_eq!(files_in(&dir.0), ["Invoice March"], "nothing else was made");
    }

    #[tokio::test]
    async fn one_failure_among_three_does_not_stop_the_others() {
        // Gmail refuses the id of the second file, and the message no longer has its part.
        let server = mock::serve(|target| {
            if target.contains("/ATT2") {
                (404, "{}".into())
            } else if target.starts_with("/messages/m1?") {
                (200, mock::full_response(serde_json::json!({"partId": "", "mimeType": "multipart/mixed", "filename": "", "headers": [], "body": {"size": 0}, "parts": []})))
            } else {
                answer(b"ok")
            }
        })
        .await;
        let dir = TempDir::new("one-fails");
        let items = vec![
            numbered(1, "a.pdf", 5),
            numbered(2, "gone.pdf", 5),
            numbered(3, "c.pdf", 5),
        ];

        let done = save_all_from_gmail(&mock::api(&server), items, &dir.0, "Mail", 1000)
            .await
            .unwrap();

        assert_eq!(done.saved.len(), 2);
        assert_eq!(
            done.failed,
            [FailedFile {
                name: "gone.pdf".into(),
                reason: "Gmail no longer has it.".into()
            }]
        );
        let folder = PathBuf::from(done.folder.unwrap());
        assert_eq!(files_in(&folder), ["a.pdf", "c.pdf"]);
    }

    #[tokio::test]
    async fn two_attachments_with_one_name_both_survive() {
        let server = server_with_content().await;
        let dir = TempDir::new("dup");
        let items = vec![numbered(1, "scan.pdf", 9), numbered(2, "scan.pdf", 9)];

        let done = save_all_from_gmail(&mock::api(&server), items, &dir.0, "Scans", 1000)
            .await
            .unwrap();

        let folder = PathBuf::from(done.folder.unwrap());
        assert_eq!(files_in(&folder), ["scan (1).pdf", "scan.pdf"]);
        assert_eq!(
            std::fs::read(folder.join("scan.pdf")).unwrap(),
            b"content-ATT1"
        );
        assert_eq!(
            std::fs::read(folder.join("scan (1).pdf")).unwrap(),
            b"content-ATT2"
        );
    }

    #[tokio::test]
    async fn a_second_save_all_of_the_same_message_makes_a_second_folder() {
        let server = server_with_content().await;
        let dir = TempDir::new("again");
        let api = mock::api(&server);
        let items = || vec![numbered(1, "a.pdf", 9), numbered(2, "b.pdf", 9)];

        save_all_from_gmail(&api, items(), &dir.0, "Report", 1000)
            .await
            .unwrap();
        let second = save_all_from_gmail(&api, items(), &dir.0, "Report", 1000)
            .await
            .unwrap();

        assert_eq!(files_in(&dir.0), ["Report", "Report (1)"]);
        assert!(second.folder.unwrap().ends_with("Report (1)"));
    }

    #[tokio::test]
    async fn a_missing_or_hostile_subject_still_gives_a_folder_inside_downloads() {
        let server = server_with_content().await;
        let dir = TempDir::new("subject");
        let api = mock::api(&server);
        for subject in ["", "  ", "../../escape"] {
            let items = vec![numbered(1, "a.pdf", 9), numbered(2, "b.pdf", 9)];
            let done = save_all_from_gmail(&api, items, &dir.0, subject, 1000)
                .await
                .unwrap();
            let folder = PathBuf::from(done.folder.unwrap());
            assert_eq!(folder.parent().unwrap(), dir.0, "{subject:?}");
        }
        assert_eq!(files_in(&dir.0), ["escape", "message", "message (1)"]);
    }

    #[test]
    fn inline_images_are_left_out_of_save_all() {
        let mut inline = numbered(2, "logo.png", 9);
        inline.is_inline = true;
        inline.content_id = Some("logo@x".into());
        let kept = saveable(vec![
            numbered(1, "a.pdf", 9),
            inline,
            numbered(3, "c.pdf", 9),
        ]);
        let names: Vec<_> = kept.iter().map(|a| a.filename.as_str()).collect();
        assert_eq!(names, ["a.pdf", "c.pdf"]);
    }

    #[tokio::test]
    async fn sizes_that_add_up_to_more_than_the_cap_save_nothing_and_make_no_call() {
        let server = server_with_content().await;
        let dir = TempDir::new("cap");
        let items = vec![numbered(1, "a.pdf", 60), numbered(2, "b.pdf", 60)];

        let result = save_all_from_gmail(&mock::api(&server), items, &dir.0, "Big", 100).await;

        assert!(matches!(result, Err(Error::Other(m)) if m.contains("add up to more than")));
        assert!(
            server.requests.lock().unwrap().is_empty(),
            "no download was started"
        );
        assert_eq!(
            files_in(&dir.0),
            Vec::<String>::new(),
            "and no folder was made"
        );
    }

    #[tokio::test]
    async fn a_file_bigger_than_announced_cannot_push_the_total_over_the_cap() {
        // Both announce 10 bytes, but the first one really is 30.
        let server = mock::serve(|target| {
            if target.contains("/ATT1") {
                answer(&[7u8; 30])
            } else {
                answer(b"small")
            }
        })
        .await;
        let dir = TempDir::new("liar");
        let items = vec![numbered(1, "liar.bin", 10), numbered(2, "fine.bin", 10)];

        let done = save_all_from_gmail(&mock::api(&server), items, &dir.0, "Mail", 25)
            .await
            .unwrap();

        assert_eq!(done.saved.len(), 1);
        assert_eq!(done.saved[0].name, "fine.bin");
        assert_eq!(done.failed.len(), 1);
        assert_eq!(done.failed[0].name, "liar.bin");
        assert!(done.failed[0].reason.contains("100 MB"));
    }

    #[tokio::test]
    async fn offline_attempts_nothing_and_makes_no_folder() {
        let dead = mock::serve(|_| answer(b"x")).await;
        let port = {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        let api = mock::api(&dead).for_test(format!("http://127.0.0.1:{port}"));
        let dir = TempDir::new("all-offline");
        let items = vec![
            numbered(1, "a.pdf", 9),
            numbered(2, "b.pdf", 9),
            numbered(3, "c.pdf", 9),
        ];

        let result = save_all_from_gmail(&api, items, &dir.0, "Mail", 1000).await;

        assert!(matches!(result, Err(Error::Offline)));
        assert_eq!(files_in(&dir.0), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_missing_scope_ends_the_run_and_lists_the_rest_as_failed() {
        // The first file works, then Gmail says the sign-in has no permission. (By id, not by
        // order: two downloads run at once.)
        let server = mock::serve(|target| {
            if target.contains("/ATT1") {
                answer(b"first")
            } else {
                (
                    403,
                    r#"{"error":{"errors":[{"reason":"insufficientPermissions"}]}}"#.into(),
                )
            }
        })
        .await;
        let dir = TempDir::new("scope");
        let items = vec![
            numbered(1, "a.pdf", 5),
            numbered(2, "b.pdf", 5),
            numbered(3, "c.pdf", 5),
            numbered(4, "d.pdf", 5),
            numbered(5, "e.pdf", 5),
        ];

        let done = save_all_from_gmail(&mock::api(&server), items, &dir.0, "Mail", 1000)
            .await
            .unwrap();

        assert_eq!(done.saved.len(), 1);
        assert_eq!(done.saved[0].name, "a.pdf");
        let failed: Vec<_> = done.failed.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            failed,
            ["b.pdf", "c.pdf", "d.pdf", "e.pdf"],
            "every other file is listed once"
        );
    }

    #[tokio::test]
    async fn nothing_to_save_is_an_error() {
        let server = server_with_content().await;
        let dir = TempDir::new("none");
        let result = save_all_from_gmail(&mock::api(&server), vec![], &dir.0, "Mail", 1000).await;
        assert!(matches!(result, Err(Error::Other(m)) if m.contains("no attachments")));
    }

    #[tokio::test]
    async fn when_every_file_fails_no_folder_is_left_and_the_reasons_are_given() {
        let server = mock::serve(|target| {
            if target.starts_with("/messages/m1?") {
                (200, r#"{"id":"m1"}"#.into())
            } else {
                (404, "{}".into())
            }
        })
        .await;
        let dir = TempDir::new("all-fail");
        let items = vec![numbered(1, "a.pdf", 5), numbered(2, "b.pdf", 5)];

        let done = save_all_from_gmail(&mock::api(&server), items, &dir.0, "Mail", 1000)
            .await
            .unwrap();

        assert_eq!(done.folder, None);
        assert!(done.saved.is_empty());
        assert_eq!(done.failed.len(), 2);
        assert_eq!(files_in(&dir.0), Vec::<String>::new());
    }
}
