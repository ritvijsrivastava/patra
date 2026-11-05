//! Loads the user's own Google OAuth client (bring-your-own credentials).
//!
//! The file is the JSON that Google Cloud Console offers as "Download JSON" for a
//! "Desktop app" OAuth client. It lives in the app config dir, never in the repo.

use super::Error;
use serde::Deserialize;
use std::path::Path;

pub const FILE_NAME: &str = "google_client.json";

/// Intentionally no `Debug`: it holds the client secret.
pub struct ClientConfig {
    pub client_id: String,
    pub client_secret: String,
    pub auth_uri: String,
    pub token_uri: String,
}

#[derive(Deserialize)]
struct File {
    installed: Option<Inner>,
}

#[derive(Deserialize)]
struct Inner {
    client_id: String,
    client_secret: String,
    auth_uri: String,
    token_uri: String,
}

pub fn parse(json: &str) -> Result<ClientConfig, Error> {
    let file: File = serde_json::from_str(json)
        .map_err(|e| Error::NotConfigured(format!("{FILE_NAME} is not valid JSON: {e}")))?;
    let inner = file.installed.ok_or_else(|| {
        Error::NotConfigured(format!(
            "{FILE_NAME} has no \"installed\" section. Create an OAuth client of type \"Desktop app\"."
        ))
    })?;
    Ok(ClientConfig {
        client_id: inner.client_id,
        client_secret: inner.client_secret,
        auth_uri: inner.auth_uri,
        token_uri: inner.token_uri,
    })
}

pub fn load(config_dir: &Path) -> Result<ClientConfig, Error> {
    let path = config_dir.join(FILE_NAME);
    let json = std::fs::read_to_string(&path).map_err(|e| {
        Error::NotConfigured(format!("cannot read {}: {e}", path.display()))
    })?;
    parse(&json)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"installed":{"client_id":"1.apps.googleusercontent.com",
        "project_id":"p","auth_uri":"https://accounts.google.com/o/oauth2/auth",
        "token_uri":"https://oauth2.googleapis.com/token","client_secret":"s",
        "redirect_uris":["http://localhost"]}}"#;

    #[test]
    fn parses_desktop_client() {
        let c = parse(SAMPLE).unwrap();
        assert_eq!(c.client_id, "1.apps.googleusercontent.com");
        assert_eq!(c.token_uri, "https://oauth2.googleapis.com/token");
    }

    #[test]
    fn rejects_web_client() {
        let err = parse(r#"{"web":{"client_id":"x"}}"#).err().unwrap();
        assert!(err.to_string().contains("Desktop app"));
    }
}
