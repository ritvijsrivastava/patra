//! Gmail account: sign-in, session restore, sign-out, and sync.

pub mod api;
pub mod config;
pub mod folder;
pub mod oauth;
mod rate_limit;
pub mod secrets;
pub mod session;
pub mod sync;
#[cfg(test)]
mod test_support;

use crate::db::{self, Account, Db, key};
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
    /// Gmail answered 400. Internal: callers turn it into a more specific error.
    BadRequest,
    /// Gmail rejected a saved `pageToken`. Internal: `sync_folder` restarts from page one.
    InvalidPageToken,
    Other(String),
}

impl Error {
    /// Stable machine-readable name the UI branches on.
    pub fn kind(&self) -> &'static str {
        match self {
            Error::NeedsLogin => "needs_login",
            Error::NotFound => "not_found",
            Error::Offline => "offline",
            Error::Busy => "busy",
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
            Error::BadRequest => f.write_str("Gmail rejected the request (HTTP 400)"),
            Error::InvalidPageToken => f.write_str("Gmail rejected the saved page token"),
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

fn http() -> Result<reqwest::Client, Error> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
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

fn open_browser(url: &str) {
    #[cfg(target_os = "linux")]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    #[cfg(not(target_os = "linux"))]
    let _ = url; // the UI also shows the link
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

/// Remembers that Google rejected the sign-in (so the UI can say so offline) and drops the session.
async fn mark_needs_login(db: &Db, sessions: &Sessions, account_id: i64) {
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
        Err(e) => return Err(e),
    }
    account_view(&db, account).await
}

/// Signs in with Google in the browser and adds the account (or renews an existing one with
/// the same email). One sign-in at a time.
#[tauri::command]
pub async fn gmail_login(
    app: tauri::AppHandle,
    db: State<'_, Db>,
    sessions: State<'_, Sessions>,
    login: State<'_, LoginLock>,
) -> Result<AccountView, Error> {
    let _only_one_login = login.try_lock()?;
    let cfg = config::load(&config_dir(&app)?)?;
    let http = http()?;
    let pkce = oauth::Pkce::new()?;
    let state = oauth::new_state()?;

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let redirect_uri = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let url = oauth::auth_url(&cfg, &redirect_uri, &state, &pkce.challenge)?;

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
    // A fresh sign-in replaces any old session and clears a rejected-sign-in flag.
    sessions.replace(id, Arc::clone(&api));
    db.run(move |c| db::delete_state(c, id, key::NEEDS_LOGIN))
        .await?;
    info!("signed in account {id}");

    // The Inbox size is only a nicety: the sign-in already worked.
    if let Err(e) = record_inbox_total(&db, &api, id).await {
        warn!("account {id}: cannot read the Inbox size: {e}");
    }
    account_view(&db, Account { id, email }).await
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
    Ok(futures_util::future::join_all(tasks).await)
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
            (Error::NotFound, "not_found"),
        ] {
            assert_eq!(serde_json::to_value(error).unwrap()["kind"], kind);
        }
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
