//! Gmail account: sign-in, session restore, sign-out.

pub mod config;
pub mod oauth;
pub mod secrets;

use serde::{Deserialize, Serialize};
use std::{fmt, time::Duration};
use tauri::{Emitter, Manager};
use tokio::net::TcpListener;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug)]
pub enum Error {
    /// `google_client.json` missing or unusable.
    NotConfigured(String),
    /// Refresh token rejected or expired: sign in again.
    NeedsLogin,
    /// User closed or denied the Google consent screen.
    Denied(String),
    Other(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotConfigured(m) | Error::Other(m) => f.write_str(m),
            Error::NeedsLogin => f.write_str("Google rejected the saved sign-in. Sign in again."),
            Error::Denied(r) => write!(f, "Sign-in was not completed ({r})"),
        }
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

#[derive(Serialize)]
pub struct Status {
    /// "signed_out" | "signed_in" | "needs_login"
    state: &'static str,
    email: Option<String>,
    messages_total: Option<u64>,
}

impl Status {
    fn signed_out() -> Self {
        Self { state: "signed_out", email: None, messages_total: None }
    }
    fn needs_login(email: String) -> Self {
        Self { state: "needs_login", email: Some(email), messages_total: None }
    }
    fn signed_in(p: Profile) -> Self {
        Self { state: "signed_in", email: Some(p.email_address), messages_total: Some(p.messages_total) }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Profile {
    email_address: String,
    messages_total: u64,
}

fn http() -> Result<reqwest::Client, Error> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("patra/", env!("CARGO_PKG_VERSION")))
        .build()?)
}

async fn fetch_profile(http: &reqwest::Client, access_token: &str) -> Result<Profile, Error> {
    let resp = http
        .get("https://gmail.googleapis.com/gmail/v1/users/me/profile")
        .bearer_auth(access_token)
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(Error::Other(format!(
            "Gmail API returned {} for users.getProfile. Is the Gmail API enabled in your Google Cloud project?",
            resp.status()
        )));
    }
    Ok(resp.json().await?)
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

async fn status_inner(config_dir: &std::path::Path) -> Result<Status, Error> {
    let Some(stored) = blocking(secrets::load).await? else {
        return Ok(Status::signed_out());
    };
    let cfg = config::load(config_dir)?;
    let http = http()?;
    let access = match oauth::refresh_access_token(&http, &cfg, &stored.refresh_token).await {
        Ok(t) => t,
        Err(Error::NeedsLogin) => return Ok(Status::needs_login(stored.email)),
        Err(e) => return Err(e),
    };
    Ok(Status::signed_in(fetch_profile(&http, &access).await?))
}

async fn login_inner(app: &tauri::AppHandle, config_dir: &std::path::Path) -> Result<Status, Error> {
    let cfg = config::load(config_dir)?;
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
    let profile = fetch_profile(&http, &tokens.access_token).await?;

    let stored = secrets::Stored { email: profile.email_address.clone(), refresh_token };
    blocking(move || secrets::save(&stored)).await?;
    Ok(Status::signed_in(profile))
}

fn config_dir(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    app.path().app_config_dir().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn gmail_status(app: tauri::AppHandle) -> Result<Status, String> {
    let dir = config_dir(&app)?;
    status_inner(&dir).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn gmail_login(app: tauri::AppHandle) -> Result<Status, String> {
    let dir = config_dir(&app)?;
    login_inner(&app, &dir).await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn gmail_logout() -> Result<(), String> {
    let run = async {
        if let Some(stored) = blocking(secrets::load).await? {
            oauth::revoke(&http()?, &stored.refresh_token).await;
        }
        blocking(secrets::clear).await
    };
    run.await.map_err(|e: Error| e.to_string())
}
