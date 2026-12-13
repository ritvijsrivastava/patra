//! OAuth 2.0 for installed apps: authorization code + PKCE (RFC 7636) with a
//! loopback redirect (RFC 8252). Hand-rolled on purpose: the maintained `oauth2`
//! crate still pulls in an older `reqwest` and `rand`.

use super::{Error, config::ClientConfig};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use log::warn;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// Read, label changes, trash and untrash. Cannot send mail or delete it permanently (ADR-038).
const SCOPE: &str = "https://www.googleapis.com/auth/gmail.modify";
const READ_TIMEOUT: Duration = Duration::from_secs(5);

fn random_b64(bytes: usize) -> Result<String, Error> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|e| Error::Other(format!("random number generator: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

pub fn new_state() -> Result<String, Error> {
    random_b64(16)
}

pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

fn challenge_for(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

impl Pkce {
    pub fn new() -> Result<Self, Error> {
        let verifier = random_b64(32)?; // 43 chars, within RFC 7636's 43..=128
        let challenge = challenge_for(&verifier);
        Ok(Self {
            verifier,
            challenge,
        })
    }
}

/// `login_hint` asks Google to preselect that account. It is only a hint: the user can still
/// choose another account, so the caller must check which account signed in.
pub fn auth_url(
    cfg: &ClientConfig,
    redirect_uri: &str,
    state: &str,
    challenge: &str,
    login_hint: Option<&str>,
) -> Result<String, Error> {
    let mut url = url::Url::parse(&cfg.auth_uri)
        .map_err(|e| Error::Other(format!("bad auth_uri in google_client.json: {e}")))?;
    url.query_pairs_mut()
        .append_pair("client_id", &cfg.client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", SCOPE)
        .append_pair("state", state)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        // offline + consent: make Google return a refresh token every time.
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent");
    if let Some(hint) = login_hint {
        url.query_pairs_mut().append_pair("login_hint", hint);
    }
    Ok(url.into())
}

#[derive(Debug, PartialEq)]
enum Callback {
    Code { code: String, state: String },
    Denied(String),
    Other,
}

fn parse_request_line(line: &str) -> Callback {
    let mut parts = line.split_whitespace();
    let (Some("GET"), Some(target)) = (parts.next(), parts.next()) else {
        return Callback::Other;
    };
    let Ok(url) = url::Url::parse(&format!("http://127.0.0.1{target}")) else {
        return Callback::Other;
    };
    if url.path() != "/" {
        return Callback::Other;
    }
    let (mut code, mut state, mut error) = (None, None, None);
    for (k, v) in url.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => error = Some(v.into_owned()),
            _ => {}
        }
    }
    match (error, code, state) {
        (Some(e), _, _) => Callback::Denied(e),
        (None, Some(code), Some(state)) => Callback::Code { code, state },
        _ => Callback::Other,
    }
}

async fn respond(mut sock: TcpStream, status: &str, body: &str) {
    let msg = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = sock.write_all(msg.as_bytes()).await;
    let _ = sock.shutdown().await;
}

async fn read_request_line(sock: &mut TcpStream) -> Option<String> {
    let mut buf = vec![0u8; 8192];
    let mut n = 0;
    let read = async {
        loop {
            let r = sock.read(&mut buf[n..]).await.ok()?;
            if r == 0 {
                break;
            }
            n += r;
            if buf[..n].windows(2).any(|w| w == b"\r\n") || n == buf.len() {
                break;
            }
        }
        Some(())
    };
    tokio::time::timeout(READ_TIMEOUT, read).await.ok()??;
    String::from_utf8_lossy(&buf[..n])
        .lines()
        .next()
        .map(str::to_owned)
}

const PAGE: &str = "<!doctype html><meta charset=utf-8><title>Patra</title>\
<body style=\"font-family:system-ui;padding:3rem\"><h1>Patra</h1><p>";

/// Serves the loopback redirect until the browser delivers the authorization code.
pub async fn wait_for_code(listener: &TcpListener, expected_state: &str) -> Result<String, Error> {
    loop {
        let (mut sock, _) = listener.accept().await?;
        let Some(line) = read_request_line(&mut sock).await else {
            continue;
        };
        match parse_request_line(&line) {
            Callback::Code { code, state } if state == expected_state => {
                respond(
                    sock,
                    "200 OK",
                    &format!("{PAGE}Signed in. You can close this tab.</p>"),
                )
                .await;
                return Ok(code);
            }
            Callback::Code { .. } => {
                respond(
                    sock,
                    "400 Bad Request",
                    &format!("{PAGE}Sign-in failed: state mismatch.</p>"),
                )
                .await;
                return Err(Error::Other("state mismatch in OAuth redirect".into()));
            }
            Callback::Denied(reason) => {
                respond(
                    sock,
                    "200 OK",
                    &format!("{PAGE}Sign-in was cancelled. You can close this tab.</p>"),
                )
                .await;
                return Err(Error::Other(format!(
                    "Sign-in was not completed ({reason})"
                )));
            }
            Callback::Other => respond(sock, "404 Not Found", "").await,
        }
    }
}

#[derive(Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
}

#[derive(Deserialize)]
struct TokenError {
    error: String,
    error_description: Option<String>,
}

async fn post_token(
    http: &reqwest::Client,
    cfg: &ClientConfig,
    params: &[(&str, &str)],
) -> Result<TokenResponse, Error> {
    let resp = http.post(&cfg.token_uri).form(params).send().await?;
    let status = resp.status();
    if status.is_success() {
        return Ok(resp.json().await?);
    }
    let body = resp.text().await.unwrap_or_default();
    match serde_json::from_str::<TokenError>(&body) {
        Ok(e) if e.error == "invalid_grant" => {
            // Google's reason ("Token has been expired or revoked.", ...) is not a secret and
            // is the only way to tell why a saved sign-in stopped working.
            warn!(
                "Google rejected the token (invalid_grant): {}",
                e.error_description.as_deref().unwrap_or("no description")
            );
            Err(Error::NeedsLogin)
        }
        Ok(e) => Err(Error::Other(format!(
            "Google token endpoint: {} {}",
            e.error,
            e.error_description.unwrap_or_default()
        ))),
        Err(_) => Err(Error::Other(format!(
            "Google token endpoint returned {status}"
        ))),
    }
}

pub async fn exchange_code(
    http: &reqwest::Client,
    cfg: &ClientConfig,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<TokenResponse, Error> {
    post_token(
        http,
        cfg,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", verifier),
            ("redirect_uri", redirect_uri),
            ("client_id", &cfg.client_id),
            ("client_secret", &cfg.client_secret),
        ],
    )
    .await
}

pub async fn refresh_access_token(
    http: &reqwest::Client,
    cfg: &ClientConfig,
    refresh_token: &str,
) -> Result<String, Error> {
    Ok(post_token(
        http,
        cfg,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", &cfg.client_id),
            ("client_secret", &cfg.client_secret),
        ],
    )
    .await?
    .access_token)
}

#[cfg(not(test))]
const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
/// Tests never talk to Google: this host cannot resolve.
#[cfg(test)]
const REVOKE_URL: &str = "http://oauth.invalid/revoke";

/// Best effort: tell Google the refresh token is dead.
pub async fn revoke(http: &reqwest::Client, refresh_token: &str) {
    let _ = http
        .post(REVOKE_URL)
        .form(&[("token", refresh_token)])
        .send()
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> ClientConfig {
        ClientConfig {
            client_id: "id".into(),
            client_secret: "secret".into(),
            auth_uri: "https://accounts.example.com/auth".into(),
            token_uri: "https://accounts.example.com/token".into(),
        }
    }

    fn query_of(url: &str) -> std::collections::HashMap<String, String> {
        url::Url::parse(url)
            .unwrap()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    #[test]
    fn auth_url_carries_the_login_hint_only_when_given() {
        let cfg = test_config();
        let plain = auth_url(&cfg, "http://127.0.0.1:1", "s", "c", None).unwrap();
        let plain = query_of(&plain);
        assert!(!plain.contains_key("login_hint"));
        assert_eq!(plain["code_challenge_method"], "S256");
        assert_eq!(plain["prompt"], "consent");

        let hinted =
            auth_url(&cfg, "http://127.0.0.1:1", "s", "c", Some("me@example.com")).unwrap();
        assert!(hinted.contains("login_hint=me%40example.com"), "{hinted}");
        let hinted = query_of(&hinted);
        assert_eq!(hinted["login_hint"], "me@example.com");
        assert_eq!(hinted["client_id"], "id", "the other parameters stay");
        assert_eq!(hinted["state"], "s");
    }

    #[test]
    fn pkce_matches_rfc7636_appendix_b() {
        assert_eq!(
            challenge_for("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn generated_verifier_is_valid_length_and_unique() {
        let (a, b) = (Pkce::new().unwrap(), Pkce::new().unwrap());
        assert!((43..=128).contains(&a.verifier.len()));
        assert_ne!(a.verifier, b.verifier);
    }

    #[test]
    fn parses_success_callback() {
        assert_eq!(
            parse_request_line("GET /?code=4%2F0abc&state=xyz&scope=s HTTP/1.1"),
            Callback::Code {
                code: "4/0abc".into(),
                state: "xyz".into()
            }
        );
    }

    #[test]
    fn parses_denied_callback() {
        assert_eq!(
            parse_request_line("GET /?error=access_denied&state=xyz HTTP/1.1"),
            Callback::Denied("access_denied".into())
        );
    }

    #[test]
    fn ignores_favicon_and_garbage() {
        assert_eq!(
            parse_request_line("GET /favicon.ico HTTP/1.1"),
            Callback::Other
        );
        assert_eq!(
            parse_request_line("POST /?code=a&state=b HTTP/1.1"),
            Callback::Other
        );
        assert_eq!(parse_request_line(""), Callback::Other);
    }

    #[tokio::test]
    async fn loopback_server_returns_code_and_rejects_wrong_state() {
        async fn hit(port: u16, query: &str) {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(format!("GET /?{query} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).await.unwrap();
        }

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { wait_for_code(&listener, "good").await });
        hit(port, "code=abc&state=good").await;
        assert_eq!(server.await.unwrap().unwrap(), "abc");

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { wait_for_code(&listener, "good").await });
        hit(port, "code=abc&state=evil").await;
        assert!(server.await.unwrap().is_err());
    }
}
