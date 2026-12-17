//! Gmail account: sign-in, session restore, sign-out, and sync.

pub mod action;
pub mod api;
pub mod attachments;
pub mod config;
pub mod folder;
mod inline;
pub mod mime;
pub mod oauth;
pub mod outbox;
mod rate_limit;
pub mod secrets;
pub mod session;
pub mod sync;
#[cfg(test)]
mod test_support;

use crate::db::{self, Account, Db, MessageHeader, NewAttachment, NewBody, key};
use crate::sanitize;
use api::Api;
use folder::Folder;
use log::{info, warn};
use serde::{Serialize, Serializer, ser::SerializeStruct};
use session::{AccountLocks, LoginLock, Sessions};
use std::{
    fmt,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tauri::{Emitter, Manager, State};
use tokio::net::TcpListener;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
/// Longest wait to open a connection. When packets are silently dropped (no route, a captive
/// network) a connect would otherwise hang until the request timeout. After this the call fails
/// with `Error::Offline`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest wait for a whole request, including the response.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum Error {
    /// Refresh token rejected or expired: sign in again.
    NeedsLogin,
    /// Gmail answered 404: the item or history no longer exists.
    NotFound,
    /// The network is unreachable (no connection, DNS failure, timeout).
    Offline,
    /// A sync or sign-out is already running for this account.
    Busy,
    /// Gmail answered 403 because the saved sign-in lacks the permission to change mail (it was
    /// granted before Phase 5, with `gmail.readonly`). Signing in again asks for the new scope.
    NeedsScope,
    /// Gmail answered 400. Internal: callers turn it into a more specific error.
    BadRequest,
    /// Gmail rejected a saved `pageToken`. Internal: `sync_folder` restarts from page one.
    InvalidPageToken,
    /// Signed in with a different Google account than the one being renewed.
    WrongAccount {
        expected: String,
        got: String,
    },
    /// The undo token is unknown or older than the undo hold (`undo.rs`): too late to undo.
    Expired,
    Other(String),
}

impl Error {
    /// The error would repeat for every call that follows (no connection, or the sign-in is
    /// rejected or lacks permission), so a batch of downloads stops instead of trying the rest.
    pub fn stops_a_run(&self) -> bool {
        matches!(self, Error::Offline | Error::NeedsLogin | Error::NeedsScope)
    }

    /// Stable machine-readable name the UI branches on.
    pub fn kind(&self) -> &'static str {
        match self {
            Error::NeedsLogin => "needs_login",
            Error::NotFound => "not_found",
            Error::Offline => "offline",
            Error::Busy => "busy",
            Error::NeedsScope => "needs_scope",
            Error::WrongAccount { .. } => "wrong_account",
            Error::Expired => "expired",
            Error::BadRequest | Error::InvalidPageToken | Error::Other(_) => "other",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Other(m) => f.write_str(m),
            Error::NeedsLogin => f.write_str("Google rejected the saved sign-in. Sign in again."),
            Error::NotFound => f.write_str("Gmail no longer has the requested item"),
            Error::Offline => f.write_str(
                "You're not connected to the internet. Mail stored on this device is still available.",
            ),
            Error::Busy => {
                f.write_str("A sync or sign-out is already running for this account.")
            }
            Error::NeedsScope => {
                f.write_str("Patra needs permission to change mail. Sign in again.")
            }
            Error::Expired => f.write_str("Too late to undo."),
            Error::BadRequest => f.write_str("Gmail rejected the request (HTTP 400)"),
            Error::InvalidPageToken => f.write_str("Gmail rejected the saved page token"),
            Error::WrongAccount { expected, got } => write!(
                f,
                "You signed in as {got}, but this account is {expected}. Choose {expected} in the Google sign-in, or use + Add account to add {got}."
            ),
        }
    }
}

/// Tauri commands send errors to the UI as `{ kind, message }`.
impl Serialize for Error {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut s = serializer.serialize_struct("Error", 2)?;
        s.serialize_field("kind", self.kind())?;
        s.serialize_field("message", &self.to_string())?;
        s.end()
    }
}

impl From<tauri::Error> for Error {
    fn from(e: tauri::Error) -> Self {
        Error::Other(e.to_string())
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        // A failed connection (no route, DNS failure, refused) or a timeout: treat as offline.
        if e.is_connect() || e.is_timeout() {
            return Error::Offline;
        }
        Error::Other(format!("network error: {}", e.without_url()))
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Other(format!("io error: {e}"))
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Other(format!("database error: {e}"))
    }
}

/// What the app knows about the account's sign-in without using the network.
#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthState {
    Ok,
    /// No saved sign-in, or Google rejected it. The account's stored mail is still readable.
    NeedsLogin,
    /// The OS keystore could not be read.
    KeystoreUnavailable,
}

/// One account as the UI shows it. Built from SQLite and the keystore only: no network.
#[derive(Serialize)]
pub struct AccountView {
    id: i64,
    email: String,
    auth: AuthState,
    /// Messages in the Inbox according to Gmail, as of `inbox_total_at`. `None` before the first read.
    inbox_total: Option<u64>,
    /// Seconds since the Unix epoch.
    inbox_total_at: Option<i64>,
    folders: Vec<FolderInfo>,
}

/// One folder as the UI shows it.
#[derive(Serialize)]
pub struct FolderInfo {
    id: String,
    name: String,
    /// False until the first sync of the folder has finished.
    synced: bool,
    /// Messages of this folder stored on this device.
    stored: i64,
}

/// Outcome of syncing one account. One account failing does not affect the others.
#[derive(Serialize)]
pub struct SyncReport {
    account_id: i64,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Error>,
    /// The account's folders after the sync (stored counts), also after a failure.
    folders: Vec<FolderInfo>,
}

/// Payload of the `gmail-sync-progress` event.
#[derive(Serialize, Clone)]
struct Progress {
    account_id: i64,
    /// Messages of this account stored on this device, after the latest batch.
    stored: i64,
}

async fn folder_infos(db: &Db, account_id: i64) -> Result<Vec<FolderInfo>, Error> {
    Ok(db
        .run(move |c| {
            Folder::defaults()
                .into_iter()
                .map(|f| {
                    let state = db::get_state(c, account_id, &f.state_key())?;
                    Ok(FolderInfo {
                        synced: state.as_deref() == Some("done"),
                        stored: db::count_folder(c, account_id, &f.membership())?,
                        id: f.id().to_string(),
                        name: f.name().to_string(),
                    })
                })
                .collect()
        })
        .await?)
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn http() -> Result<reqwest::Client, Error> {
    client(CONNECT_TIMEOUT)
}

fn client(connect_timeout: Duration) -> Result<reqwest::Client, Error> {
    Ok(reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(REQUEST_TIMEOUT)
        .user_agent(concat!("patra/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

/// Keystore calls block (D-Bus, and possibly an unlock prompt), so keep them off the async threads.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| Error::Other(format!("background task failed: {e}")))?
}

/// Opens the sign-in page. Failure is not an error: the UI also shows the link to copy.
fn open_browser(url: &str) {
    let _ = crate::links::open_external(url);
}

fn config_dir(app: &tauri::AppHandle) -> Result<std::path::PathBuf, Error> {
    Ok(app.path().app_config_dir()?)
}

async fn require_account(db: &Db, account_id: i64) -> Result<Account, Error> {
    db.run(move |c| db::get_account(c, account_id))
        .await?
        .ok_or_else(|| Error::Other(format!("unknown account {account_id}")))
}

/// The account's Gmail session. Reuses the shared one, so request pacing persists between
/// commands. Otherwise connects with the saved sign-in: `NeedsLogin` if there is none or Google
/// rejects it, `Offline` if Google cannot be reached.
async fn open_session(
    app: &tauri::AppHandle,
    sessions: &Sessions,
    account: &Account,
) -> Result<Arc<Api>, Error> {
    if let Some(api) = sessions.get(account.id) {
        return Ok(api);
    }
    let id = account.id;
    let stored = blocking(move || secrets::load(id))
        .await?
        .ok_or(Error::NeedsLogin)?;
    let api = Api::connect(
        http()?,
        config::load(&config_dir(app)?)?,
        stored.refresh_token,
    )
    .await?;
    Ok(sessions.insert_if_absent(id, Arc::new(api)))
}

/// Downloads the body of a message that has none stored, and stores it. Takes no account lock:
/// reading a message must work while that account syncs.
pub async fn download_body(
    app: &tauri::AppHandle,
    db: &Db,
    sessions: &Sessions,
    header: &MessageHeader,
) -> Result<(), Error> {
    let account = Account {
        id: header.account_id,
        email: header.account_email.clone(),
    };
    let result = async {
        let api = open_session(app, sessions, &account).await?;
        fetch_and_store_body(db, &api, header).await
    }
    .await;
    if matches!(result, Err(Error::NeedsLogin)) {
        mark_needs_login(db, sessions, account.id).await;
    }
    result
}

/// Fetches a message in full, sanitizes its HTML and stores body and attachment list.
async fn fetch_and_store_body(db: &Db, api: &Api, header: &MessageHeader) -> Result<(), Error> {
    let parsed = api.fetch_full(&header.remote_id).await?;
    // Sanitizing a large document takes real CPU time: keep it off the async runtime.
    let html = match parsed.html {
        Some(untrusted) => blocking(move || Ok(sanitize::sanitize_html(&untrusted)))
            .await
            .map(Some)?,
        None => None,
    };
    let had_remote_content = html.as_ref().is_some_and(|h| h.had_remote_content);
    // Everything stripped (a message that was only a script) counts as no HTML.
    let html = html.map(|h| h.html).filter(|h| !h.trim().is_empty());
    // The pictures the message shows with `cid:`: their bytes are stored with the attachments.
    let referenced = html
        .as_deref()
        .map(sanitize::cid_references)
        .unwrap_or_default();
    let body = NewBody {
        html,
        text: parsed.text,
        had_remote_content,
        truncated: parsed.truncated,
    };
    let mut attachments: Vec<NewAttachment> = parsed
        .attachments
        .into_iter()
        .map(|a| NewAttachment {
            remote_part_id: a.remote_part_id,
            part_id: a.part_id,
            filename: a.filename,
            mime_type: a.mime_type,
            size: i64::try_from(a.size).unwrap_or(i64::MAX),
            content_id: a.content_id,
            is_inline: a.is_inline,
            data: a.data,
        })
        .collect();
    let images = inline::collect(api, &header.remote_id, &mut attachments, &referenced).await?;
    if images > 0 {
        info!(
            "account {}: {images} inline images stored",
            header.account_id
        );
    }
    let (message_id, fetched_at) = (header.id, now_ms());
    db.run(move |c| db::save_body(c, message_id, &body, &attachments, fetched_at))
        .await
        .map_err(|e| match e {
            // A sync deleted the message while its body was downloading.
            rusqlite::Error::QueryReturnedNoRows => Error::NotFound,
            other => other.into(),
        })
}

/// Remembers that Google rejected the sign-in (so the UI can say so offline) and drops the session.
async fn mark_needs_login(db: &Db, sessions: &Sessions, account_id: i64) {
    warn!("account {account_id}: sign-in rejected, marked as needing sign-in");
    sessions.remove(account_id);
    let marked = db
        .run(move |c| db::set_state(c, account_id, key::NEEDS_LOGIN, "1"))
        .await;
    if let Err(e) = marked {
        warn!("account {account_id}: cannot save the needs-login flag: {e}");
    }
}

/// Reads Gmail's Inbox size and stores it, so it can be shown while offline.
async fn record_inbox_total(db: &Db, api: &Api, account_id: i64) -> Result<(), Error> {
    let total = api.label_total("INBOX").await?;
    let at = now();
    db.run(move |c| {
        db::set_state(c, account_id, key::INBOX_TOTAL, &total.to_string())?;
        db::set_state(c, account_id, key::INBOX_TOTAL_AT, &at.to_string())
    })
    .await?;
    Ok(())
}

/// Builds the UI view of an account from local data only: SQLite and the keystore.
async fn account_view(db: &Db, account: Account) -> Result<AccountView, Error> {
    let id = account.id;
    let (flag, total, at) = db
        .run(move |c| {
            Ok((
                db::get_state(c, id, key::NEEDS_LOGIN)?,
                db::get_state(c, id, key::INBOX_TOTAL)?,
                db::get_state(c, id, key::INBOX_TOTAL_AT)?,
            ))
        })
        .await?;
    let auth = if flag.as_deref() == Some("1") {
        AuthState::NeedsLogin
    } else {
        match blocking(move || secrets::load(id)).await {
            Ok(Some(_)) => AuthState::Ok,
            Ok(None) => AuthState::NeedsLogin,
            Err(_) => AuthState::KeystoreUnavailable,
        }
    };
    Ok(AccountView {
        id,
        email: account.email,
        auth,
        inbox_total: total.and_then(|v| v.parse().ok()),
        inbox_total_at: at.and_then(|v| v.parse().ok()),
        folders: folder_infos(db, id).await?,
    })
}

/// Every account with its folders and last known Inbox size. Reads only SQLite and the
/// keystore, so it works offline.
#[tauri::command]
pub async fn accounts_list(db: State<'_, Db>) -> Result<Vec<AccountView>, Error> {
    let accounts = db.run(|c| db::list_accounts(c)).await?;
    let mut views = Vec::with_capacity(accounts.len());
    for account in accounts {
        views.push(account_view(&db, account).await?);
    }
    Ok(views)
}

/// Checks the sign-in with Gmail and stores the current Inbox size. Needs the network:
/// `Offline` when Google cannot be reached. A rejected sign-in is not an error: the returned
/// view has `auth: "needs_login"`.
#[tauri::command]
pub async fn gmail_refresh(
    app: tauri::AppHandle,
    db: State<'_, Db>,
    sessions: State<'_, Sessions>,
    account_id: i64,
) -> Result<AccountView, Error> {
    let account = require_account(&db, account_id).await?;
    let checked = async {
        let api = open_session(&app, &sessions, &account).await?;
        record_inbox_total(&db, &api, account_id).await?;
        // Gmail accepted the sign-in.
        db.run(move |c| db::delete_state(c, account_id, key::NEEDS_LOGIN))
            .await?;
        Ok::<(), Error>(())
    }
    .await;
    match checked {
        Ok(()) => {}
        Err(Error::NeedsLogin) => mark_needs_login(&db, &sessions, account_id).await,
        Err(e) => {
            info!("account {account_id}: refresh failed ({}): {e}", e.kind());
            return Err(e);
        }
    }
    account_view(&db, account).await
}

/// Fails with `WrongAccount` unless `got` is the account being renewed. `expected` is `None`
/// when any account is welcome (adding an account). Emails compare without regard to case.
fn check_signed_in_as(expected: Option<&str>, got: &str) -> Result<(), Error> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let (expected, got) = (expected.to_lowercase(), got.to_lowercase());
    if expected == got {
        return Ok(());
    }
    info!("sign-in as {got} rejected: renewing {expected}");
    Err(Error::WrongAccount { expected, got })
}

/// Signs in with Google in the browser and adds the account (or renews an existing one with
/// the same email). One sign-in at a time.
///
/// With `account_id` the sign-in renews that account: Google is asked to preselect it, and a
/// different account is rejected (`WrongAccount`) before anything is saved. Without it, any
/// account is accepted.
#[tauri::command]
pub async fn gmail_login(
    app: tauri::AppHandle,
    db: State<'_, Db>,
    sessions: State<'_, Sessions>,
    login: State<'_, LoginLock>,
    account_id: Option<i64>,
) -> Result<AccountView, Error> {
    let result = sign_in(&app, &db, &sessions, &login, account_id).await;
    // The UI shows the error, but a sign-in that stops halfway would otherwise leave no trace.
    if let Err(e) = &result {
        warn!("sign-in failed ({}): {e}", e.kind());
    }
    result
}

async fn sign_in(
    app: &tauri::AppHandle,
    db: &Db,
    sessions: &Sessions,
    login: &LoginLock,
    account_id: Option<i64>,
) -> Result<AccountView, Error> {
    let _only_one_login = login.try_lock()?;
    let expected = match account_id {
        Some(id) => Some(require_account(db, id).await?.email),
        None => None,
    };
    let cfg = config::load(&config_dir(app)?)?;
    let http = http()?;
    let pkce = oauth::Pkce::new()?;
    let state = oauth::new_state()?;

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let redirect_uri = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let url = oauth::auth_url(
        &cfg,
        &redirect_uri,
        &state,
        &pkce.challenge,
        expected.as_deref(),
    )?;

    let _ = app.emit("gmail-auth-url", &url);
    open_browser(&url);

    let code = tokio::time::timeout(LOGIN_TIMEOUT, oauth::wait_for_code(&listener, &state))
        .await
        .map_err(|_| Error::Other("Timed out waiting for sign-in in the browser".into()))??;

    let tokens = oauth::exchange_code(&http, &cfg, &code, &pkce.verifier, &redirect_uri).await?;
    let refresh_token = tokens
        .refresh_token
        .ok_or_else(|| Error::Other("Google did not return a refresh token".into()))?;
    let api = Arc::new(Api::new(
        http,
        cfg,
        refresh_token.clone(),
        tokens.access_token,
    ));
    let profile = api.profile().await?;
    // Nothing has been saved yet: a wrong account leaves no trace. The tokens are only in
    // memory and are dropped. They are not revoked: revoking might revoke the grant of an
    // account added earlier with the same email.
    check_signed_in_as(expected.as_deref(), &profile.email_address)?;

    // The account row comes first: its id names the keystore entry.
    let email = profile.email_address.to_lowercase();
    let id = db
        .run({
            let email = email.clone();
            move |c| db::upsert_account(c, "gmail", &email)
        })
        .await?;
    let stored = secrets::Stored {
        email: email.clone(),
        refresh_token,
    };
    blocking(move || secrets::save(id, &stored)).await?;
    info!("account {id}: new sign-in saved to the keystore");
    // A fresh sign-in replaces any old session and clears a rejected-sign-in flag.
    sessions.replace(id, Arc::clone(&api));
    db.run(move |c| db::delete_state(c, id, key::NEEDS_LOGIN))
        .await?;
    info!("signed in account {id}");

    // The Inbox size is only a nicety: the sign-in already worked.
    if let Err(e) = record_inbox_total(db, &api, id).await {
        warn!("account {id}: cannot read the Inbox size: {e}");
    }
    account_view(db, Account { id, email }).await
}

/// Syncs one account's folder, with progress events.
async fn sync_account(
    app: &tauri::AppHandle,
    db: &Db,
    sessions: &Sessions,
    locks: &AccountLocks,
    account_id: i64,
    folder: &Folder,
) -> Result<(), Error> {
    let _guard = locks.try_lock(account_id)?;
    let account = require_account(db, account_id).await?;
    // Skip an account whose sign-in was rejected: no network call needed to know.
    let flagged = db
        .run(move |c| db::get_state(c, account_id, key::NEEDS_LOGIN))
        .await?;
    if flagged.as_deref() == Some("1") {
        return Err(Error::NeedsLogin);
    }

    let result = async {
        let api = open_session(app, sessions, &account).await?;
        let report = |stored: i64| {
            let _ = app.emit("gmail-sync-progress", Progress { account_id, stored });
        };
        sync::sync(&api, db, account_id, folder, &report).await
    }
    .await;
    if matches!(result, Err(Error::NeedsLogin)) {
        mark_needs_login(db, sessions, account_id).await;
    }
    result
}

async fn sync_one(
    app: &tauri::AppHandle,
    db: &Db,
    sessions: &Sessions,
    locks: &AccountLocks,
    account_id: i64,
    folder: &Folder,
) -> SyncReport {
    let result = sync_account(app, db, sessions, locks, account_id, folder).await;
    let folders = folder_infos(db, account_id).await.unwrap_or_default();
    if let Err(e) = &result {
        warn!("account {account_id}: sync failed ({}): {e}", e.kind());
    }
    match result {
        Ok(()) => SyncReport {
            account_id,
            ok: true,
            error: None,
            folders,
        },
        Err(e) => SyncReport {
            account_id,
            ok: false,
            error: Some(e),
            folders,
        },
    }
}

/// Syncs `folder` for each account in `account_ids`, all at once. One account failing (offline,
/// sign-in rejected, busy) never stops the others: each gets its own [`SyncReport`]. Emits
/// `gmail-sync-progress` with `{ account_id, stored }` after every batch.
#[tauri::command]
pub async fn gmail_sync(
    app: tauri::AppHandle,
    db: State<'_, Db>,
    sessions: State<'_, Sessions>,
    locks: State<'_, AccountLocks>,
    account_ids: Vec<i64>,
    folder: String,
) -> Result<Vec<SyncReport>, Error> {
    let folder = Folder::parse(&folder)?;
    let mut ids = account_ids;
    ids.sort_unstable();
    ids.dedup();
    let tasks = ids
        .into_iter()
        .map(|id| sync_one(&app, &db, &sessions, &locks, id, &folder));
    let reports = futures_util::future::join_all(tasks).await;
    // Changes that waited for the network can go out now. Nothing waits for this.
    for report in reports.iter().filter(|r| r.ok) {
        outbox::send_in_background(&app, report.account_id);
    }
    Ok(reports)
}

/// Signs out one account and deletes it and all its local mail.
#[tauri::command]
pub async fn gmail_logout(
    db: State<'_, Db>,
    sessions: State<'_, Sessions>,
    locks: State<'_, AccountLocks>,
    account_id: i64,
) -> Result<(), Error> {
    let _guard = locks.try_lock(account_id)?;
    let Some(account) = db.run(move |c| db::get_account(c, account_id)).await? else {
        return Ok(());
    };
    let id = account.id;
    if let Some(stored) = blocking(move || secrets::load(id)).await? {
        oauth::revoke(&http()?, &stored.refresh_token).await;
    }
    blocking(move || secrets::clear(id)).await?;
    db.run(move |c| db::delete_account(c, id)).await?;
    sessions.remove(id);
    info!("signed out account {id}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_serialize_as_kind_and_message() {
        let offline = serde_json::to_value(Error::Offline).unwrap();
        assert_eq!(offline["kind"], "offline");
        assert!(
            offline["message"]
                .as_str()
                .unwrap()
                .contains("not connected to the internet")
        );
        let other = serde_json::to_value(Error::Other("boom".into())).unwrap();
        assert_eq!(other["kind"], "other");
        assert_eq!(other["message"], "boom");
        for (error, kind) in [
            (Error::NeedsLogin, "needs_login"),
            (Error::Busy, "busy"),
            (Error::NeedsScope, "needs_scope"),
            (Error::NotFound, "not_found"),
        ] {
            assert_eq!(serde_json::to_value(error).unwrap()["kind"], kind);
        }
        let wrong = check_signed_in_as(Some("a@example.com"), "b@example.com").unwrap_err();
        let wrong = serde_json::to_value(wrong).unwrap();
        assert_eq!(wrong["kind"], "wrong_account");
        let message = wrong["message"].as_str().unwrap();
        assert!(message.contains("signed in as b@example.com"), "{message}");
        assert!(
            message.contains("this account is a@example.com"),
            "{message}"
        );
        assert!(message.contains("+ Add account"), "{message}");
    }

    // ---- opening a message (Phase 3) --------------------------------------------------------

    use crate::gmail::test_support as mock;

    /// A database with one account and one stored message `m1`, plus its header.
    async fn db_with_message() -> (Db, MessageHeader) {
        let db = Db::open_in_memory();
        let id = db
            .run(|c| {
                let account = db::upsert_account(c, "gmail", "me@example.com")?;
                db::upsert_messages(c, account, &[mock::stored_message("m1")])?;
                c.query_row("SELECT id FROM messages", [], |r| r.get::<_, i64>(0))
            })
            .await
            .unwrap();
        let header = db
            .run(move |c| db::get_message_header(c, id))
            .await
            .unwrap()
            .unwrap();
        (db, header)
    }

    #[tokio::test]
    async fn a_downloaded_body_is_sanitized_and_stored_with_its_attachments() {
        let html = r#"<p onclick="x()">Hi</p><script>alert(1)</script><img src="https://track.example/p.gif">"#;
        let server = mock::serve(move |_| {
            let payload = serde_json::json!({
                "mimeType": "multipart/mixed", "filename": "", "headers": [], "body": {"size": 0},
                "parts": [
                    mock::text_part("text/html", html),
                    mock::text_part("text/plain", "Hi"),
                    {"mimeType": "application/pdf", "filename": "a.pdf", "headers": [],
                     "body": {"attachmentId": "ATT", "size": 77}},
                ],
            });
            (200, mock::full_response(payload))
        })
        .await;
        let (db, header) = db_with_message().await;

        fetch_and_store_body(&db, &mock::api(&server), &header)
            .await
            .unwrap();

        let id = header.id;
        let stored = db.run(move |c| db::get_body(c, id)).await.unwrap().unwrap();
        let html = stored.html.unwrap();
        assert!(html.contains("<p>Hi</p>"), "{html}");
        assert!(
            !html.contains("script") && !html.contains("onclick"),
            "{html}"
        );
        assert!(!html.contains(" src="), "{html}");
        assert!(
            html.contains("data-patra-src=\"https://track.example/p.gif\""),
            "{html}"
        );
        assert!(stored.had_remote_content);
        assert_eq!(stored.text.as_deref(), Some("Hi"));
        assert!(!stored.truncated);
        assert!(
            stored.fetched_at > 1_600_000_000_000,
            "milliseconds: {}",
            stored.fetched_at
        );
        assert_eq!(stored.attachments.len(), 1);
        assert_eq!(stored.attachments[0].filename, "a.pdf");
        assert_eq!(stored.attachments[0].size, 77);
    }

    #[tokio::test]
    async fn plain_text_mail_is_stored_without_html() {
        let server = mock::serve(|_| {
            (
                200,
                mock::full_response(mock::text_part("text/plain", "just text")),
            )
        })
        .await;
        let (db, header) = db_with_message().await;
        fetch_and_store_body(&db, &mock::api(&server), &header)
            .await
            .unwrap();
        let id = header.id;
        let stored = db.run(move |c| db::get_body(c, id)).await.unwrap().unwrap();
        assert_eq!(
            (stored.html, stored.text.as_deref()),
            (None, Some("just text"))
        );
        assert!(!stored.had_remote_content);
    }

    #[tokio::test]
    async fn html_that_sanitizes_to_nothing_falls_back_to_the_text() {
        let payload = serde_json::json!({
            "mimeType": "multipart/alternative", "filename": "", "headers": [], "body": {"size": 0},
            "parts": [mock::text_part("text/plain", "readable"),
                      mock::text_part("text/html", "<script>alert(1)</script>")],
        });
        let server = mock::serve(move |_| (200, mock::full_response(payload.clone()))).await;
        let (db, header) = db_with_message().await;
        fetch_and_store_body(&db, &mock::api(&server), &header)
            .await
            .unwrap();
        let id = header.id;
        let stored = db.run(move |c| db::get_body(c, id)).await.unwrap().unwrap();
        assert_eq!(
            (stored.html, stored.text.as_deref()),
            (None, Some("readable"))
        );
    }

    #[tokio::test]
    async fn a_message_deleted_while_downloading_is_not_found_and_nothing_is_stored() {
        let server =
            mock::serve(|_| (200, mock::full_response(mock::text_part("text/plain", "x")))).await;
        let (db, mut header) = db_with_message().await;
        header.id += 100; // the row is gone by the time the body arrives
        let result = fetch_and_store_body(&db, &mock::api(&server), &header).await;
        assert!(matches!(result, Err(Error::NotFound)), "{result:?}");
        let stored = db.run(|c| db::get_body(c, 1)).await.unwrap();
        assert_eq!(stored, None);
    }

    #[tokio::test]
    async fn an_unreachable_server_is_offline_and_nothing_is_stored() {
        let api = Api::new(
            client(Duration::from_millis(300)).unwrap(),
            config::ClientConfig {
                client_id: "id".into(),
                client_secret: "secret".into(),
                auth_uri: "http://127.0.0.1:1/auth".into(),
                token_uri: "http://127.0.0.1:1/token".into(),
            },
            "refresh".into(),
            "access".into(),
        )
        .for_test("http://127.0.0.1:1".into());
        let (db, header) = db_with_message().await;
        let result = fetch_and_store_body(&db, &api, &header).await;
        assert!(matches!(result, Err(Error::Offline)), "{result:?}");
        let id = header.id;
        assert_eq!(db.run(move |c| db::get_body(c, id)).await.unwrap(), None);
    }

    #[tokio::test]
    async fn opening_a_message_twice_downloads_it_once_and_the_second_open_needs_no_network() {
        let server = mock::serve(|_| {
            (
                200,
                mock::full_response(mock::text_part("text/html", "<b>hi</b>")),
            )
        })
        .await;
        let (db, header) = db_with_message().await;
        let api = mock::api(&server);
        let id = header.id;

        let first = crate::mail::open_message(
            &db,
            id,
            |_| false,
            |h| {
                let api = &api;
                let db = &db;
                async move { fetch_and_store_body(db, api, &h).await }
            },
        )
        .await
        .unwrap();
        assert_eq!(first.body.html.as_deref(), Some("<b>hi</b>"));
        assert_eq!(server.requests.lock().unwrap().len(), 1);

        // The server is gone: a stored body must still open.
        let second = crate::mail::open_message(
            &db,
            id,
            |_| false,
            |_| async { Err::<(), _>(Error::Offline) },
        )
        .await
        .unwrap();
        assert_eq!(second.body, first.body);
        assert_eq!(
            server.requests.lock().unwrap().len(),
            1,
            "no second request"
        );
    }

    // ---- inline images (Phase 6, part B) ------------------------------------------------

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nIMAGEDATA";

    /// An image part with a Content-ID. `data` is the bytes Gmail put inline in the message;
    /// without it the part has an `attachmentId` (`ATT-<cid>`) to fetch them with.
    fn cid_part(
        part_id: u32,
        cid: &str,
        mime: &str,
        data: Option<&[u8]>,
        size: u64,
    ) -> serde_json::Value {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let body = match data {
            Some(bytes) => {
                serde_json::json!({"size": bytes.len(), "data": URL_SAFE_NO_PAD.encode(bytes)})
            }
            None => serde_json::json!({"size": size, "attachmentId": format!("ATT-{cid}")}),
        };
        serde_json::json!({
            "partId": part_id.to_string(), "mimeType": mime, "filename": format!("{cid}.img"),
            "headers": [
                {"name": "Content-Disposition", "value": "inline"},
                {"name": "Content-ID", "value": format!("<{cid}>")},
            ],
            "body": body,
        })
    }

    /// A message whose HTML shows `shown` by `cid:` and which carries all of `parts`.
    fn message_showing(shown: &[&str], parts: Vec<serde_json::Value>) -> String {
        let tags: String = shown
            .iter()
            .map(|cid| format!(r#"<img src="cid:{cid}" alt="{cid}">"#))
            .collect();
        let mut all = vec![mock::text_part("text/html", &format!("<p>hi</p>{tags}"))];
        all.extend(parts);
        mock::full_response(serde_json::json!({
            "partId": "", "mimeType": "multipart/related", "filename": "", "headers": [],
            "body": {"size": 0}, "parts": all,
        }))
    }

    /// Serves the message, and `PNG` for any attachment request that is not in `refused`.
    async fn server_for(message: String, refused: &'static [&'static str]) -> mock::Server {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        mock::serve(move |target| {
            if target.starts_with("/messages/m1?") {
                (200, message.clone())
            } else if refused.iter().any(|id| target.contains(id)) {
                (404, "{}".into())
            } else {
                (
                    200,
                    serde_json::json!({"size": PNG.len(), "data": URL_SAFE_NO_PAD.encode(PNG)})
                        .to_string(),
                )
            }
        })
        .await
    }

    async fn stored_images(db: &Db, id: i64) -> Vec<db::InlineImage> {
        db.run(move |c| db::inline_images(c, id)).await.unwrap()
    }

    async fn opened_html(db: &Db, id: i64) -> String {
        crate::mail::open_message(
            db,
            id,
            |_| false,
            |_| async { Err::<(), _>(Error::Offline) },
        )
        .await
        .unwrap()
        .body
        .html
        .unwrap()
    }

    #[tokio::test]
    async fn an_image_gmail_sent_inline_is_stored_and_shown() {
        let message = message_showing(
            &["logo@x"],
            vec![cid_part(2, "logo@x", "image/png", Some(PNG), 0)],
        );
        let server = server_for(message, &[]).await;
        let (db, header) = db_with_message().await;

        fetch_and_store_body(&db, &mock::api(&server), &header)
            .await
            .unwrap();

        assert_eq!(
            server.requests.lock().unwrap().len(),
            1,
            "only the message was fetched"
        );
        let images = stored_images(&db, header.id).await;
        assert_eq!(
            (images[0].content_id.as_str(), images[0].data.as_slice()),
            ("logo@x", PNG)
        );
        let stored = db
            .run(move |c| db::get_body(c, header.id))
            .await
            .unwrap()
            .unwrap();
        assert!(stored.html.unwrap().contains(r#"data-patra-cid="logo@x""#));
        assert_eq!(
            stored.attachments.len(),
            1,
            "it is also listed as an attachment"
        );
        let html = opened_html(&db, header.id).await;
        assert!(html.contains(r#"src="data:image/png;base64,"#), "{html}");
    }

    #[tokio::test]
    async fn an_image_gmail_left_out_is_fetched_by_its_id() {
        let message = message_showing(
            &["logo@x"],
            vec![cid_part(2, "logo@x", "image/png", None, 500)],
        );
        let server = server_for(message, &[]).await;
        let (db, header) = db_with_message().await;

        fetch_and_store_body(&db, &mock::api(&server), &header)
            .await
            .unwrap();

        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(
            requests[1].starts_with("/messages/m1/attachments/ATT-logo@x"),
            "{requests:?}"
        );
        assert_eq!(stored_images(&db, header.id).await[0].data, PNG);
        assert!(
            opened_html(&db, header.id)
                .await
                .contains(r#"src="data:image/png"#)
        );
    }

    #[tokio::test]
    async fn an_image_the_message_does_not_show_is_neither_fetched_nor_stored() {
        let parts = vec![
            cid_part(2, "unused-inline@x", "image/png", Some(PNG), 0),
            cid_part(3, "unused-remote@x", "image/png", None, 500),
        ];
        let server = server_for(message_showing(&[], parts), &[]).await;
        let (db, header) = db_with_message().await;

        fetch_and_store_body(&db, &mock::api(&server), &header)
            .await
            .unwrap();

        assert_eq!(
            server.requests.lock().unwrap().len(),
            1,
            "no image was fetched"
        );
        assert!(stored_images(&db, header.id).await.is_empty());
        let stored = db
            .run(move |c| db::get_body(c, header.id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.attachments.len(), 2, "both are still listed");
    }

    #[tokio::test]
    async fn svg_big_and_non_image_parts_are_not_kept_or_fetched() {
        let parts = vec![
            cid_part(2, "svg@x", "image/svg+xml", None, 500),
            cid_part(3, "big@x", "image/png", None, 1024 * 1024 + 1),
            cid_part(4, "pdf@x", "application/pdf", None, 500),
            cid_part(5, "empty@x", "image/png", None, 0),
        ];
        let server = server_for(
            message_showing(&["svg@x", "big@x", "pdf@x", "empty@x"], parts),
            &[],
        )
        .await;
        let (db, header) = db_with_message().await;

        fetch_and_store_body(&db, &mock::api(&server), &header)
            .await
            .unwrap();

        assert_eq!(
            server.requests.lock().unwrap().len(),
            1,
            "nothing was fetched"
        );
        assert!(stored_images(&db, header.id).await.is_empty());
        let html = opened_html(&db, header.id).await;
        assert!(!html.contains(" src="), "{html}");
    }

    #[tokio::test]
    async fn bytes_called_png_that_are_not_an_image_are_stored_but_never_shown() {
        // The label says PNG; the bytes are an SVG with a script.
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg' onload='alert(1)'></svg>";
        let message = message_showing(
            &["evil@x"],
            vec![cid_part(2, "evil@x", "image/png", Some(svg), 0)],
        );
        let server = server_for(message, &[]).await;
        let (db, header) = db_with_message().await;

        fetch_and_store_body(&db, &mock::api(&server), &header)
            .await
            .unwrap();

        let html = opened_html(&db, header.id).await;
        assert!(!html.contains(" src=") && !html.contains("<svg"), "{html}");
        assert!(html.contains(r#"alt="evil@x""#));
    }

    #[tokio::test]
    async fn at_most_twenty_images_are_kept_per_message() {
        let cids: Vec<String> = (0..25).map(|i| format!("c{i}@x")).collect();
        let parts: Vec<_> = cids
            .iter()
            .enumerate()
            .map(|(i, cid)| cid_part(i as u32 + 2, cid, "image/png", None, 500))
            .collect();
        let shown: Vec<&str> = cids.iter().map(String::as_str).collect();
        let server = server_for(message_showing(&shown, parts), &[]).await;
        let (db, header) = db_with_message().await;

        fetch_and_store_body(&db, &mock::api(&server), &header)
            .await
            .unwrap();

        assert_eq!(stored_images(&db, header.id).await.len(), 20);
        assert_eq!(
            server.requests.lock().unwrap().len(),
            21,
            "the message and 20 images"
        );
    }

    #[tokio::test]
    async fn an_image_that_cannot_be_fetched_only_loses_that_image() {
        let parts = vec![
            cid_part(2, "gone@x", "image/png", None, 500),
            cid_part(3, "ok@x", "image/png", None, 500),
        ];
        let server = server_for(message_showing(&["gone@x", "ok@x"], parts), &["ATT-gone@x"]).await;
        let (db, header) = db_with_message().await;

        fetch_and_store_body(&db, &mock::api(&server), &header)
            .await
            .unwrap();

        let images = stored_images(&db, header.id).await;
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].content_id, "ok@x");
        let html = opened_html(&db, header.id).await;
        assert_eq!(html.matches(r#" src=""#).count(), 1, "{html}");
    }

    #[tokio::test]
    async fn an_error_that_would_repeat_for_every_image_stores_no_body() {
        // The message arrives; then Gmail says the sign-in may not read attachments.
        let message = message_showing(
            &["logo@x"],
            vec![cid_part(2, "logo@x", "image/png", None, 500)],
        );
        let server = mock::serve(move |target| {
            if target.starts_with("/messages/m1?") {
                (200, message.clone())
            } else {
                (
                    403,
                    r#"{"error":{"errors":[{"reason":"insufficientPermissions"}]}}"#.into(),
                )
            }
        })
        .await;
        let (db, header) = db_with_message().await;

        let result = fetch_and_store_body(&db, &mock::api(&server), &header).await;

        assert!(matches!(result, Err(Error::NeedsScope)));
        let id = header.id;
        assert_eq!(
            db.run(move |c| db::get_body(c, id)).await.unwrap(),
            None,
            "nothing was stored"
        );
    }

    #[tokio::test]
    async fn a_message_never_opened_cannot_be_read_offline() {
        let (db, header) = db_with_message().await;
        let result = crate::mail::open_message(
            &db,
            header.id,
            |_| false,
            |_| async { Err::<(), _>(Error::Offline) },
        )
        .await;
        assert!(matches!(result, Err(Error::Offline)));
    }

    #[tokio::test]
    async fn a_connection_that_never_completes_is_reported_as_offline_quickly() {
        // 192.0.2.1 is TEST-NET-1 (RFC 5737): reserved, never routed. Packets to it are dropped
        // or rejected, so the connect cannot succeed. With a short connect timeout the call must
        // fail fast as Offline instead of waiting for the 30 s request timeout.
        let client = client(Duration::from_millis(300)).unwrap();
        let started = std::time::Instant::now();
        let failure = client.get("http://192.0.2.1:81/").send().await.unwrap_err();
        let error = Error::from(failure);
        assert!(matches!(error, Error::Offline), "{error:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_connect_timeout_is_shorter_than_the_request_timeout() {
        assert_eq!(CONNECT_TIMEOUT, Duration::from_secs(10));
        assert!(CONNECT_TIMEOUT < REQUEST_TIMEOUT);
    }

    #[test]
    fn signing_in_again_accepts_only_the_same_account() {
        assert!(check_signed_in_as(Some("me@example.com"), "me@example.com").is_ok());
        assert!(
            check_signed_in_as(Some("Me@Example.com"), "me@EXAMPLE.com").is_ok(),
            "case does not matter"
        );
        assert!(matches!(
            check_signed_in_as(Some("a@example.com"), "b@example.com"),
            Err(Error::WrongAccount { .. })
        ));
    }

    #[test]
    fn any_account_is_welcome_when_none_is_expected() {
        assert!(check_signed_in_as(None, "anyone@example.com").is_ok());
    }

    #[tokio::test]
    async fn the_account_view_needs_no_network() {
        let db = Db::open_in_memory();
        let id = db
            .run(|c| db::upsert_account(c, "gmail", "me@example.com"))
            .await
            .unwrap();
        db.run(move |c| {
            db::set_state(c, id, key::NEEDS_LOGIN, "1")?;
            db::set_state(c, id, key::INBOX_TOTAL, "1003")?;
            db::set_state(c, id, key::INBOX_TOTAL_AT, "1700000000")?;
            db::set_state(c, id, &Folder::inbox().state_key(), "done")
        })
        .await
        .unwrap();

        let account = Account {
            id,
            email: "me@example.com".into(),
        };
        let view = account_view(&db, account).await.unwrap();

        assert_eq!(view.auth, AuthState::NeedsLogin);
        assert_eq!(view.inbox_total, Some(1003));
        assert_eq!(view.inbox_total_at, Some(1_700_000_000));
        assert_eq!(view.folders.len(), 6);
        assert!(view.folders[0].synced, "Inbox is first and done");
        assert!(!view.folders[1].synced);
    }
}
