//! A local fake of the Gmail API for tests: answers every request by calling a handler with the
//! request target (path and query) and records the targets it saw.

use super::{api::Api, config::ClientConfig};
use crate::db::NewMessage;
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

pub struct Server {
    pub base: String,
    pub requests: Arc<Mutex<Vec<String>>>,
    /// The same requests with their method and JSON body.
    pub calls: Arc<Mutex<Vec<Call>>>,
}

/// One request the fake server saw.
#[derive(Clone, Debug)]
pub struct Call {
    pub method: String,
    /// Path and query.
    pub target: String,
    /// The JSON body, `Null` when there was none.
    pub body: serde_json::Value,
    /// The `Content-Length` header, if the request had one. Google refuses a POST without it.
    pub content_length: Option<usize>,
}

/// Every response carries `Retry-After: 0`, so rate-limit tests do not wait.
pub async fn serve(handler: impl Fn(&str) -> (u16, String) + Send + Sync + 'static) -> Server {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (log, handler) = (Arc::clone(&requests), Arc::new(handler));
    let call_log = Arc::clone(&calls);
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (log, handler) = (Arc::clone(&log), Arc::clone(&handler));
            let call_log = Arc::clone(&call_log);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let mut n = 0;
                let mut body_at = None;
                while body_at.is_none() {
                    match sock.read(&mut buf[n..]).await {
                        Ok(0) | Err(_) => break,
                        Ok(r) => n += r,
                    }
                    body_at = buf[..n]
                        .windows(4)
                        .position(|w| w == b"\r\n\r\n")
                        .map(|i| i + 4);
                }
                let body_at = body_at.unwrap_or(n);
                let head = String::from_utf8_lossy(&buf[..body_at]).into_owned();
                // Read the rest of the body, as long as the request says it is.
                let declared = head.lines().find_map(|l| {
                    let (name, value) = l.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                });
                let length = declared.unwrap_or(0);
                while n < body_at + length {
                    match sock.read(&mut buf[n..]).await {
                        Ok(0) | Err(_) => break,
                        Ok(r) => n += r,
                    }
                }
                let mut words = head.split_whitespace();
                let method = words.next().unwrap_or("").to_string();
                let target = words.next().unwrap_or("").to_string();
                let body = serde_json::from_slice(&buf[body_at..n]).unwrap_or_default();
                log.lock().unwrap().push(target.clone());
                call_log.lock().unwrap().push(Call {
                    method,
                    target: target.clone(),
                    body,
                    content_length: declared,
                });
                let (status, body) = handler(&target);
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    Server {
        base,
        requests,
        calls,
    }
}

/// The OAuth client config used by tests. Its token endpoint is the mock server itself.
fn config(server: &Server) -> ClientConfig {
    ClientConfig {
        client_id: "id".into(),
        client_secret: "secret".into(),
        auth_uri: format!("{}/auth", server.base),
        token_uri: format!("{}/token", server.base),
    }
}

pub fn api(server: &Server) -> Api {
    Api::new(
        reqwest::Client::new(),
        config(server),
        "refresh".into(),
        "access".into(),
    )
    .for_test(server.base.clone())
}

/// A `format=full` response with the given `payload` (a MIME part as Gmail sends it).
pub fn full_response(payload: serde_json::Value) -> String {
    serde_json::json!({"id": "m1", "threadId": "t", "payload": payload}).to_string()
}

/// A MIME part holding `content` inline, as Gmail sends it (base64url, no padding).
pub fn text_part(mime_type: &str, content: &str) -> serde_json::Value {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    serde_json::json!({
        "mimeType": mime_type,
        "filename": "",
        "headers": [],
        "body": {"size": content.len(), "data": URL_SAFE_NO_PAD.encode(content)},
    })
}

/// A minimal stored message for seeding the database.
pub fn stored_message(remote_id: &str) -> NewMessage {
    NewMessage {
        remote_id: remote_id.into(),
        thread_id: "t".into(),
        subject: None,
        from_name: None,
        from_addr: None,
        to_addrs: None,
        cc_addrs: None,
        bcc_addrs: None,
        date: 1,
        snippet: String::new(),
        is_read: true,
        is_starred: false,
        label_ids: vec![],
    }
}
