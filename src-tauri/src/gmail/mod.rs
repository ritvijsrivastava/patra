//! Gmail account: sign-in, session restore, sign-out, and sync.

pub mod api;
pub mod config;
pub mod folder;
pub mod oauth;
mod rate_limit;
pub mod secrets;
pub mod sync;
#[cfg(test)]
mod test_support;

use crate::db::{self, Account, Db};
use api::Api;
use folder::Folder;
use log::info;
use serde::{Serialize, Serializer};
use std::{fmt, time::Duration};
use tauri::{Emitter, Manager, State};
use tokio::net::TcpListener;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug)]
pub enum Error {
    /// Refresh token rejected or expired: sign in again.
    NeedsLogin,
    /// Gmail answered 404: the item or history no longer exists.
    NotFound,
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Other(m) => f.write_str(m),
            Error::NeedsLogin => f.write_str("Google rejected the saved sign-in. Sign in again."),
            Error::NotFound => f.write_str("Gmail no longer has the requested item"),
        }
    }
}

/// Tauri commands send errors to the UI as plain text.
impl Serialize for Error {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl From<tauri::Error> for Error {
    fn from(e: tauri::Error) -> Self {
        Error::Other(e.to_string())
    }
}

impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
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

/// What the UI shows. Serialized as `{ "state": "...", ...fields }`.
#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    SignedOut,
    /// Google no longer accepts the saved sign-in.
    NeedsLogin {
        email: String,
    },
    SignedIn {
        email: String,
        /// Messages in the Inbox, according to Gmail.
        inbox_total: u64,
        folders: Vec<FolderInfo>,
    },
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

/// Connects to Gmail with the account's saved sign-in. `NeedsLogin` if there is none or Google rejects it.
async fn open_session(app: &tauri::AppHandle, account: &Account) -> Result<Api, Error> {
    let id = account.id;
    let stored = blocking(move || secrets::load(id))
        .await?
        .ok_or(Error::NeedsLogin)?;
    Api::connect(
        http()?,
        config::load(&config_dir(app)?)?,
        stored.refresh_token,
    )
    .await
}

async fn signed_in(db: &Db, api: &Api, id: i64, email: String) -> Result<Status, Error> {
    Ok(Status::SignedIn {
        email,
        inbox_total: api.label_total("INBOX").await?,
        folders: folder_infos(db, id).await?,
    })
}

#[tauri::command]
pub async fn gmail_status(app: tauri::AppHandle, db: State<'_, Db>) -> Result<Status, Error> {
    let Some(account) = db.run(|c| db::first_account(c)).await? else {
        return Ok(Status::SignedOut);
    };
    match open_session(&app, &account).await {
        Ok(api) => signed_in(&db, &api, account.id, account.email).await,
        Err(Error::NeedsLogin) => Ok(Status::NeedsLogin {
            email: account.email,
        }),
        Err(e) => Err(e),
    }
}

#[tauri::command]
pub async fn gmail_login(app: tauri::AppHandle, db: State<'_, Db>) -> Result<Status, Error> {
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
    let api = Api::new(http, cfg, refresh_token.clone(), tokens.access_token);
    let profile = api.profile().await?;

    // The account row comes first: its id names the keystore entry.
    let email = profile.email_address.clone();
    let id = db
        .run(move |c| db::upsert_account(c, "gmail", &email))
        .await?;
    let stored = secrets::Stored {
        email: profile.email_address.clone(),
        refresh_token,
    };
    blocking(move || secrets::save(id, &stored)).await?;
    info!("signed in account {id}");

    signed_in(&db, &api, id, profile.email_address).await
}

/// Syncs one folder of the signed-in account (`folder` is a [`FolderInfo`] id) and returns the
/// folders' new state. Emits `gmail-sync-progress` with the number of messages stored on this
/// device after every batch.
#[tauri::command]
pub async fn gmail_sync(
    app: tauri::AppHandle,
    db: State<'_, Db>,
    folder: String,
) -> Result<Vec<FolderInfo>, Error> {
    let folder = Folder::parse(&folder)?;
    let account = db
        .run(|c| db::first_account(c))
        .await?
        .ok_or_else(|| Error::Other("Sign in before syncing".into()))?;
    let api = open_session(&app, &account).await?;

    let report = |stored_total: i64| {
        let _ = app.emit("gmail-sync-progress", stored_total);
    };
    sync::sync(&api, &db, account.id, &folder, &report).await?;
    folder_infos(&db, account.id).await
}

/// Signs out and deletes the account and all its local mail.
#[tauri::command]
pub async fn gmail_logout(db: State<'_, Db>) -> Result<(), Error> {
    let Some(account) = db.run(|c| db::first_account(c)).await? else {
        return Ok(());
    };
    let id = account.id;
    if let Some(stored) = blocking(move || secrets::load(id)).await? {
        oauth::revoke(&http()?, &stored.refresh_token).await;
    }
    blocking(move || secrets::clear(id)).await?;
    db.run(move |c| db::delete_account(c, id)).await?;
    info!("signed out account {id}");
    Ok(())
}
