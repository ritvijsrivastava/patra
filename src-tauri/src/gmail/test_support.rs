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
}

/// Every response carries `Retry-After: 0`, so rate-limit tests do not wait.
pub async fn serve(handler: impl Fn(&str) -> (u16, String) + Send + Sync + 'static) -> Server {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (log, handler) = (Arc::clone(&requests), Arc::new(handler));
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (log, handler) = (Arc::clone(&log), Arc::clone(&handler));
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let mut n = 0;
                while !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf[n..]).await {
                        Ok(0) | Err(_) => break,
                        Ok(r) => n += r,
                    }
                }
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let target = request.split_whitespace().nth(1).unwrap_or("").to_string();
                log.lock().unwrap().push(target.clone());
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
    Server { base, requests }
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
