//! Gmail REST API client: authenticated GET requests with token refresh. Retry and pacing policy
//! lives in [`rate_limit`].
//!
//! This is the only place that knows Gmail's wire format. It hands the rest of the app the
//! types from `crate::db`, so sync code never sees raw Gmail JSON.

use super::{
    Error,
    config::ClientConfig,
    folder::{ARCHIVE_QUERY, Folder},
    mime::{self, ParsedBody},
    oauth,
    rate_limit::{self, MAX_RETRIES, Pacing},
};
use crate::db::{AttachmentRef, NewLabel, NewMessage};
use futures_util::{StreamExt, stream};
use log::{trace, warn};
use reqwest::Method;
use serde::{Deserialize, de::DeserializeOwned};
use std::{
    sync::{Mutex, MutexGuard},
    time::Duration,
};

#[cfg(not(test))]
const BASE: &str = "https://gmail.googleapis.com/gmail/v1/users/me";
/// Tests never talk to Google: this host cannot resolve, so a test that forgets the fake server
/// fails instead of spending quota.
#[cfg(test)]
const BASE: &str = "http://gmail.invalid/gmail/v1/users/me";
/// Gmail's maximum page size for `messages.list` and `history.list`.
const PAGE_SIZE: &str = "500";
/// Parallel `messages.get` calls. Concurrency alone does not bound the rate: 10 in flight reached
/// about 100 requests/s on a real mailbox and Gmail answered with 403 rate-limit errors. The
/// request rate is set by [`Pacing`]; this only keeps a few requests overlapping.
const CONCURRENCY: usize = 4;
/// Headers requested with `format=metadata`. The date comes from `internalDate`, so no `Date` header.
const HEADERS: [&str; 5] = ["From", "To", "Cc", "Bcc", "Subject"];
/// Trims the `messages.get` response to what we store.
const MESSAGE_FIELDS: &str = "id,threadId,labelIds,snippet,internalDate,payload/headers";
/// Trims the `format=full` response to the part tree; labels and snippet are already stored.
const FULL_FIELDS: &str = "id,payload";
/// Largest attachment downloaded. Gmail's own limit for a message is 25 MB.
pub const MAX_ATTACHMENT_BYTES: usize = 50 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub email_address: String,
    /// Starting point for incremental sync.
    pub history_id: String,
}

/// One page of message ids from `messages.list`, newest first.
pub struct IdPage {
    pub ids: Vec<String>,
    pub next_page_token: Option<String>,
}

/// One page of changes from `history.list`.
pub struct HistoryPage {
    /// Messages that were added or had labels changed, oldest event first.
    pub changed: Vec<Changed>,
    pub deleted: Vec<String>,
    /// The mailbox's current history id. Continue from here next time.
    pub history_id: String,
    pub next_page_token: Option<String>,
}

/// A message that was added or had its labels changed.
pub struct Changed {
    pub id: String,
    /// The message's labels right after the change, when Gmail reports them.
    pub label_ids: Option<Vec<String>>,
}

/// Result of [`Api::fetch_metadata`]. It carries what was fetched even when a later call failed,
/// so the caller can store the partial result before reporting the error.
pub struct Fetched {
    pub found: Vec<NewMessage>,
    /// Ids Gmail no longer has: deleted after they were listed.
    pub missing: Vec<String>,
    /// The first error that stopped the fetch, if any. Ids after it were not fetched.
    pub error: Option<Error>,
}

/// A message reference in `messages.list` and `history.list` responses.
#[derive(Deserialize)]
struct Id {
    id: String,
}

pub struct Api {
    /// Always [`BASE`] outside tests.
    base: String,
    http: reqwest::Client,
    cfg: ClientConfig,
    refresh_token: String,
    access_token: Mutex<String>,
    pacing: Mutex<Pacing>,
    /// Parallel `messages.get` calls. [`CONCURRENCY`] outside tests.
    concurrency: usize,
}

/// Locks `m`. A poisoned lock only means another thread panicked while holding it; the data is still usable.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Api {
    pub fn new(
        http: reqwest::Client,
        cfg: ClientConfig,
        refresh_token: String,
        access_token: String,
    ) -> Self {
        Self {
            base: BASE.to_string(),
            http,
            cfg,
            refresh_token,
            access_token: Mutex::new(access_token),
            pacing: Mutex::new(Pacing::new()),
            concurrency: CONCURRENCY,
        }
    }

    /// Exchanges the stored refresh token for an access token. `NeedsLogin` if Google rejects it.
    pub async fn connect(
        http: reqwest::Client,
        cfg: ClientConfig,
        refresh_token: String,
    ) -> Result<Self, Error> {
        let access_token = oauth::refresh_access_token(&http, &cfg, &refresh_token).await?;
        Ok(Self::new(http, cfg, refresh_token, access_token))
    }

    fn token(&self) -> String {
        lock(&self.access_token).clone()
    }

    fn pacing(&self) -> MutexGuard<'_, Pacing> {
        lock(&self.pacing)
    }

    /// Waits for this request's turn so all calls together stay at the current pace.
    async fn pace(&self) {
        let start_at = self.pacing().reserve();
        tokio::time::sleep_until(start_at).await;
    }

    async fn refresh(&self) -> Result<(), Error> {
        let fresh = oauth::refresh_access_token(&self.http, &self.cfg, &self.refresh_token).await?;
        *lock(&self.access_token) = fresh;
        Ok(())
    }

    /// GET `path` under the user's mailbox and decode the JSON body. See [`Api::send`].
    async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, Error> {
        Ok(self
            .send(Method::GET, path, query, None)
            .await?
            .json()
            .await?)
    }

    /// POST `body` (JSON, or none) to `path` and decode the JSON answer. See [`Api::send`].
    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&serde_json::Value>,
    ) -> Result<T, Error> {
        Ok(self
            .send(Method::POST, path, query, body)
            .await?
            .json()
            .await?)
    }

    /// Sends one request under the user's mailbox and returns the successful response.
    ///
    /// - 401: the access token expired. Refresh it once and retry.
    /// - 403 for a missing scope: [`Error::NeedsScope`].
    /// - 429 or a rate-limit 403: wait with exponential backoff, honoring `Retry-After`. Gmail
    ///   rejected the request, so repeating a change is safe.
    /// - 404: [`Error::NotFound`], the caller decides what that means.
    async fn send(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&serde_json::Value>,
    ) -> Result<reqwest::Response, Error> {
        let url = format!("{}/{path}", self.base);
        let mut retries = 0;
        let mut refreshed = false;
        loop {
            self.pace().await;
            trace!("{method} {path}");
            let mut request = self
                .http
                .request(method.clone(), &url)
                .query(query)
                .bearer_auth(self.token());
            if let Some(body) = body {
                request = request.json(body);
            } else if method == Method::POST {
                // Google answers 411 to a POST without Content-Length, and reqwest leaves the
                // header out when there is no body.
                request = request.header(reqwest::header::CONTENT_LENGTH, "0");
            }
            let resp = request.send().await?;
            let status = resp.status();
            if status.is_success() {
                return Ok(resp);
            }
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok())
                .map(Duration::from_secs);
            let body = resp.text().await.unwrap_or_default();
            match status.as_u16() {
                401 if !refreshed => {
                    self.refresh().await?;
                    refreshed = true;
                }
                401 => return Err(Error::NeedsLogin),
                403 if is_insufficient_scope(&body) => {
                    warn!("Gmail API 403 on {path}: {}", error_message(&body));
                    return Err(Error::NeedsScope);
                }
                404 => return Err(Error::NotFound),
                400 => {
                    warn!("Gmail API 400 on {path}: {}", error_message(&body));
                    return Err(Error::BadRequest);
                }
                _ if rate_limit::is_rate_limited(status.as_u16(), &body)
                    && retries < MAX_RETRIES =>
                {
                    let wait =
                        rate_limit::backoff_delay(retries, retry_after, rate_limit::jitter());
                    // Pause every request, not just this one: the quota is per user, so the
                    // others in flight would be rejected too. The retry waits in `pace`.
                    let (new_pause, slower) = {
                        let mut pacing = self.pacing();
                        (pacing.hold_off(wait), pacing.slow_down())
                    };
                    // Requests already in flight fail together: log the pause once, not per request.
                    let level = if new_pause {
                        log::Level::Warn
                    } else {
                        log::Level::Debug
                    };
                    log::log!(
                        level,
                        "Gmail rate limit on {path} ({status}), pausing requests for {wait:?} (retry {}): {}{}",
                        retries + 1,
                        error_message(&body),
                        quota_limit_note(&body)
                    );
                    if let Some(interval) = slower {
                        warn!("slowing down to one request per {interval:?}");
                    }
                    retries += 1;
                }
                _ => {
                    // The message can name the cause (API disabled, scope missing), so keep it in the log only.
                    warn!("Gmail API {status} on {path}: {}", error_message(&body));
                    return Err(Error::Other(format!(
                        "Gmail API returned {status} for {path}. Is the Gmail API enabled in your Google Cloud project?"
                    )));
                }
            }
        }
    }

    pub async fn profile(&self) -> Result<Profile, Error> {
        self.get("profile", &[]).await
    }

    /// How many messages Gmail has under the label.
    pub async fn label_total(&self, label_id: &str) -> Result<u64, Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Label {
            messages_total: u64,
        }
        let label: Label = self.get(&format!("labels/{label_id}"), &[]).await?;
        Ok(label.messages_total)
    }

    pub async fn labels(&self) -> Result<Vec<NewLabel>, Error> {
        #[derive(Deserialize)]
        struct Wire {
            id: String,
            name: String,
        }
        #[derive(Deserialize)]
        struct List {
            #[serde(default)]
            labels: Vec<Wire>,
        }
        let list: List = self.get("labels", &[]).await?;
        Ok(list
            .labels
            .into_iter()
            .map(|l| NewLabel {
                role: role_for(&l.id),
                remote_id: l.id,
                name: l.name,
            })
            .collect())
    }

    /// Lists the ids of the messages in `folder`, newest first. Searches leave out spam and
    /// trash, as Gmail does by default; those two are listed only when they are the folder.
    pub async fn list_message_ids(
        &self,
        folder: &Folder,
        page_token: Option<&str>,
    ) -> Result<IdPage, Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct List {
            #[serde(default)]
            messages: Vec<Id>,
            next_page_token: Option<String>,
        }
        let mut query = vec![("maxResults", PAGE_SIZE)];
        match folder {
            Folder::Label(id) => {
                query.push(("labelIds", id));
                if id == "SPAM" || id == "TRASH" {
                    query.push(("includeSpamTrash", "true"));
                }
            }
            Folder::Archive => query.push(("q", ARCHIVE_QUERY)),
        }
        query.extend(page_token.map(|t| ("pageToken", t)));
        let list: List = match self.get("messages", &query).await {
            // A 400 on a request that carries a page token means the token is no longer valid.
            Err(Error::BadRequest) if page_token.is_some() => {
                return Err(Error::InvalidPageToken);
            }
            other => other?,
        };
        Ok(IdPage {
            ids: list.messages.into_iter().map(|m| m.id).collect(),
            next_page_token: list.next_page_token,
        })
    }

    /// Lists changes since `start_history_id`. `Error::NotFound` means Gmail no longer has that history.
    pub async fn history(
        &self,
        start_history_id: &str,
        page_token: Option<&str>,
    ) -> Result<HistoryPage, Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Msg {
            id: String,
            label_ids: Option<Vec<String>>,
        }
        #[derive(Deserialize)]
        struct Change {
            message: Msg,
        }
        #[derive(Deserialize, Default)]
        #[serde(rename_all = "camelCase", default)]
        struct Record {
            messages_added: Vec<Change>,
            messages_deleted: Vec<Change>,
            labels_added: Vec<Change>,
            labels_removed: Vec<Change>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct List {
            #[serde(default)]
            history: Vec<Record>,
            history_id: String,
            next_page_token: Option<String>,
        }
        let mut query = vec![
            ("startHistoryId", start_history_id),
            ("maxResults", PAGE_SIZE),
        ];
        query.extend(page_token.map(|t| ("pageToken", t)));
        let list: List = self.get("history", &query).await?;

        let (mut changed, mut deleted) = (Vec::new(), Vec::new());
        for r in list.history {
            let touched = [r.messages_added, r.labels_added, r.labels_removed]
                .into_iter()
                .flatten();
            changed.extend(touched.map(|c| Changed {
                id: c.message.id,
                label_ids: c.message.label_ids,
            }));
            deleted.extend(r.messages_deleted.into_iter().map(|c| c.message.id));
        }
        Ok(HistoryPage {
            changed,
            deleted,
            history_id: list.history_id,
            next_page_token: list.next_page_token,
        })
    }

    /// Fetches one message, returning its id with the result so unordered results can be matched up.
    /// Takes an owned id: borrowed stream items trip a compiler limitation with `Send` futures.
    async fn fetch_one(
        &self,
        id: String,
        query: &[(&str, &str)],
    ) -> (String, Result<WireMessage, Error>) {
        let result = self.get(&format!("messages/{id}"), query).await;
        (id, result)
    }

    /// Fetches one message with its whole part tree (`format=full`) and reads its bodies and
    /// attachment list. One request. `Error::NotFound` when Gmail no longer has the message.
    pub async fn fetch_full(&self, remote_id: &str) -> Result<ParsedBody, Error> {
        Ok(self
            .fetch_payload(remote_id)
            .await?
            .as_ref()
            .map(mime::parse_body)
            .unwrap_or_default())
    }

    /// The whole part tree of a message (`format=full`), as Gmail sends it. One request.
    /// `Error::NotFound` when Gmail no longer has the message.
    async fn fetch_payload(&self, remote_id: &str) -> Result<Option<mime::Part>, Error> {
        #[derive(Deserialize)]
        struct Wire {
            payload: Option<mime::Part>,
        }
        let query = [("format", "full"), ("fields", FULL_FIELDS)];
        let wire: Wire = self.get(&format!("messages/{remote_id}"), &query).await?;
        Ok(wire.payload)
    }

    /// Downloads one attachment by its `attachmentId` (`messages.attachments.get`, 5 quota
    /// units). Fails with `Error::NotFound` when Gmail no longer knows the id, and with
    /// `Error::Other` for one over [`MAX_ATTACHMENT_BYTES`] or data that cannot be decoded.
    pub async fn attachment_bytes(
        &self,
        message_remote_id: &str,
        attachment_id: &str,
    ) -> Result<Vec<u8>, Error> {
        self.attachment_bytes_up_to(message_remote_id, attachment_id, MAX_ATTACHMENT_BYTES)
            .await
    }

    async fn attachment_bytes_up_to(
        &self,
        message_remote_id: &str,
        attachment_id: &str,
        max: usize,
    ) -> Result<Vec<u8>, Error> {
        #[derive(Deserialize)]
        struct Wire {
            size: Option<u64>,
            data: Option<String>,
        }
        let path = format!("messages/{message_remote_id}/attachments/{attachment_id}");
        let wire: Wire = self.get(&path, &[("fields", "size,data")]).await?;
        // Gmail says how big it is before we decode a byte of it.
        if wire.size.is_some_and(|size| size > max as u64) {
            return Err(too_large(max));
        }
        let data = wire.data.unwrap_or_default();
        match mime::decode_limited(&data, max) {
            Some((_, true)) => Err(too_large(max)),
            Some((bytes, false)) => Ok(bytes),
            None => Err(Error::Other(
                "Gmail sent an attachment that could not be read.".into(),
            )),
        }
    }

    /// Downloads the bytes of a stored attachment.
    ///
    /// 1. With an `attachmentId` (`remote_part_id`), ask for it. Gmail's docs say an id may
    ///    change between fetches (UNVERIFIED), so a 404 is not the end.
    /// 2. Without one, or after a 404, fetch the message again and find the part: by `part_id`,
    ///    or for rows saved before `part_id` existed by file name and size. The part has its
    ///    bytes inline (small attachments) or a fresh `attachmentId`.
    ///
    /// `Error::NotFound` when Gmail no longer has the message or the part.
    pub async fn download_attachment(&self, attachment: &AttachmentRef) -> Result<Vec<u8>, Error> {
        let message = attachment.message_remote_id.as_str();
        let tried = attachment
            .remote_part_id
            .as_deref()
            .filter(|id| is_plain_id(id));
        if let Some(id) = tried {
            match self.attachment_bytes(message, id).await {
                Err(Error::NotFound) => {
                    warn!("an attachment id was refused, finding the part again")
                }
                other => return other,
            }
        }
        let payload = self.fetch_payload(message).await?.ok_or(Error::NotFound)?;
        let part = match attachment.part_id.as_deref() {
            Some(part_id) => mime::find_part_by_id(&payload, part_id),
            None => mime::find_part_by_name_and_size(
                &payload,
                &attachment.filename,
                u64::try_from(attachment.size).unwrap_or(0),
            ),
        }
        .ok_or(Error::NotFound)?;
        if let Some(data) = part.body.data.as_deref() {
            return match mime::decode_limited(data, MAX_ATTACHMENT_BYTES) {
                Some((_, true)) => Err(too_large(MAX_ATTACHMENT_BYTES)),
                Some((bytes, false)) => Ok(bytes),
                None => Err(Error::Other(
                    "Gmail sent an attachment that could not be read.".into(),
                )),
            };
        }
        match part.body.attachment_id.as_deref() {
            // The same id that was just refused would fail again.
            Some(id) if Some(id) != tried && is_plain_id(id) => {
                self.attachment_bytes(message, id).await
            }
            _ => Err(Error::NotFound),
        }
    }

    /// Fetches headers, labels and snippet for `ids`, [`CONCURRENCY`] requests at a time.
    ///
    /// This is the one place that fetches message metadata. Gmail's batch endpoint
    /// (`POST https://www.googleapis.com/batch/gmail/v1`, `multipart/mixed`, up to 100 calls per
    /// request) would cut the round trips, but needs a multipart request builder and a response
    /// parser. Switch to it only if this proves too slow; the signature can stay the same.
    /// See PLAN.md, "Header fetching".
    ///
    /// Never fails as a whole: messages fetched before an error are returned together with the
    /// error in [`Fetched::error`]. A message that cannot be converted (bad `internalDate`) is
    /// logged and skipped.
    pub async fn fetch_metadata(&self, ids: &[String]) -> Fetched {
        let mut query: Vec<(&str, &str)> = vec![("format", "metadata"), ("fields", MESSAGE_FIELDS)];
        query.extend(HEADERS.iter().map(|h| ("metadataHeaders", *h)));
        let query = &query;

        let mut results = stream::iter(ids.to_vec())
            .map(|id| self.fetch_one(id, query))
            .buffer_unordered(self.concurrency);

        let mut fetched = Fetched {
            found: Vec::with_capacity(ids.len()),
            missing: Vec::new(),
            error: None,
        };
        while let Some((id, result)) = results.next().await {
            match result {
                Ok(wire) => match wire.into_new_message() {
                    Ok(message) => fetched.found.push(message),
                    Err(e) => warn!("skipping message {id}: {e}"),
                },
                Err(Error::NotFound) => fetched.missing.push(id),
                Err(e) => {
                    fetched.error = Some(e);
                    break;
                }
            }
        }
        fetched
    }
}

/// Most message ids `messages.batchModify` accepts in one call.
pub const BATCH_MODIFY_MAX_IDS: usize = 1000;

/// What `messages.modify`, `trash` and `untrash` answer, trimmed by [`CHANGE_FIELDS`].
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LabelsAfter {
    /// Gmail leaves the field out when the message has no labels left.
    #[serde(default)]
    label_ids: Vec<String>,
}

/// Trims a change answer to the labels the message has now.
const CHANGE_FIELDS: &str = "id,labelIds";

impl Api {
    /// Adds and removes labels on one message (`messages.modify`, 5 quota units). Returns the
    /// labels the message has afterwards. `NotFound` when Gmail no longer has the message.
    pub async fn modify_labels(
        &self,
        remote_id: &str,
        add: &[String],
        remove: &[String],
    ) -> Result<Vec<String>, Error> {
        let body = serde_json::json!({ "addLabelIds": add, "removeLabelIds": remove });
        let answer: LabelsAfter = self
            .post(
                &format!("messages/{remote_id}/modify"),
                &[("fields", CHANGE_FIELDS)],
                Some(&body),
            )
            .await?;
        Ok(answer.label_ids)
    }

    /// Adds and removes the same labels on up to [`BATCH_MODIFY_MAX_IDS`] messages in one call
    /// (`messages.batchModify`, 50 quota units). Gmail answers with an empty body, so the
    /// resulting labels are not known. UNVERIFIED: how it fails when one id is bad (the plan
    /// assumes the whole call is rejected).
    pub async fn batch_modify_labels(
        &self,
        remote_ids: &[String],
        add: &[String],
        remove: &[String],
    ) -> Result<(), Error> {
        if remote_ids.is_empty() {
            return Ok(());
        }
        if remote_ids.len() > BATCH_MODIFY_MAX_IDS {
            return Err(Error::Other(format!(
                "a batch can change at most {BATCH_MODIFY_MAX_IDS} messages, got {}",
                remote_ids.len()
            )));
        }
        let body = serde_json::json!({
            "ids": remote_ids,
            "addLabelIds": add,
            "removeLabelIds": remove,
        });
        self.send(Method::POST, "messages/batchModify", &[], Some(&body))
            .await?;
        Ok(())
    }

    /// Moves one message to Trash (`messages.trash`, 5 units). Returns its labels afterwards.
    pub async fn trash(&self, remote_id: &str) -> Result<Vec<String>, Error> {
        self.move_trash(remote_id, "trash").await
    }

    /// Takes one message out of Trash (`messages.untrash`, 5 units). Returns its labels
    /// afterwards. UNVERIFIED: which labels Gmail leaves on it.
    pub async fn untrash(&self, remote_id: &str) -> Result<Vec<String>, Error> {
        self.move_trash(remote_id, "untrash").await
    }

    async fn move_trash(&self, remote_id: &str, verb: &str) -> Result<Vec<String>, Error> {
        let answer: LabelsAfter = self
            .post(
                &format!("messages/{remote_id}/{verb}"),
                &[("fields", CHANGE_FIELDS)],
                None,
            )
            .await?;
        Ok(answer.label_ids)
    }
}

#[cfg(test)]
impl Api {
    /// Points the client at a fake server and removes the pacing delay.
    pub fn for_test(mut self, base: String) -> Self {
        self.base = base;
        lock(&self.pacing).set_interval(Duration::ZERO);
        self
    }

    /// Applies one slow-down step to the shared pacing, as a rate-limit response would.
    pub fn slow_down_for_test(&self) -> Option<Duration> {
        let mut pacing = lock(&self.pacing);
        pacing.set_interval(Duration::from_millis(100));
        pacing.slow_down()
    }

    /// Limits parallel `messages.get` calls, so tests can fix the order of results.
    pub fn with_concurrency(mut self, concurrency: usize) -> Self {
        self.concurrency = concurrency;
        self
    }
}

// ---- wire format ----------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireMessage {
    id: String,
    thread_id: String,
    #[serde(default)]
    label_ids: Vec<String>,
    #[serde(default)]
    snippet: String,
    /// Milliseconds since the epoch, as a string.
    internal_date: String,
    payload: Option<Payload>,
}

#[derive(Deserialize)]
struct Payload {
    #[serde(default)]
    headers: Vec<Header>,
}

#[derive(Deserialize)]
struct Header {
    name: String,
    value: String,
}

impl WireMessage {
    fn header(&self, name: &str) -> Option<String> {
        let headers = &self.payload.as_ref()?.headers;
        let h = headers.iter().find(|h| h.name.eq_ignore_ascii_case(name))?;
        Some(h.value.clone()).filter(|v| !v.trim().is_empty())
    }

    fn into_new_message(self) -> Result<NewMessage, Error> {
        let date = self
            .internal_date
            .parse()
            .map_err(|_| Error::Other(format!("message {} has a bad internalDate", self.id)))?;
        let (from_name, from_addr) = self
            .header("From")
            .map_or((None, None), |raw| parse_address(&raw));
        Ok(NewMessage {
            subject: self.header("Subject"),
            from_name,
            from_addr,
            to_addrs: self.header("To"),
            cc_addrs: self.header("Cc"),
            bcc_addrs: self.header("Bcc"),
            date,
            snippet: self.snippet,
            is_read: !self.label_ids.iter().any(|l| l == "UNREAD"),
            is_starred: self.label_ids.iter().any(|l| l == "STARRED"),
            label_ids: self.label_ids,
            remote_id: self.id,
            thread_id: self.thread_id,
        })
    }
}

/// Splits `Name <addr>`, `"Name" <addr>` or a bare `addr` into (name, address).
fn parse_address(raw: &str) -> (Option<String>, Option<String>) {
    let (name, addr) = match (raw.rfind('<'), raw.rfind('>')) {
        (Some(open), Some(close)) if open < close => (
            raw[..open].trim().trim_matches('"').trim(),
            raw[open + 1..close].trim(),
        ),
        _ => ("", raw.trim()),
    };
    let non_empty = |s: &str| (!s.is_empty()).then(|| s.to_string());
    (non_empty(name), non_empty(addr))
}

/// Maps Gmail's system label ids to the roles stored in `labels.role`.
fn role_for(label_id: &str) -> Option<String> {
    let role = match label_id {
        "INBOX" => "inbox",
        "SENT" => "sent",
        "TRASH" => "trash",
        "SPAM" => "spam",
        "DRAFT" => "drafts",
        _ => return None,
    };
    Some(role.to_string())
}

/// The quota size Google reports in a rate-limit body (`error.details[].metadata.quota_limit_value`),
/// formatted for a log line. Empty when the body has none.
fn quota_limit_note(body: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    value["error"]["details"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|d| d["metadata"]["quota_limit_value"].as_str())
        .map_or(String::new(), |limit| {
            format!(" (quota limit value {limit})")
        })
}

/// An id that is safe to put in a URL path as it is: Gmail's ids use letters, digits, `-` and `_`.
fn is_plain_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '='))
}

fn too_large(max: usize) -> Error {
    Error::Other(format!(
        "This attachment is larger than {} MB and is not downloaded.",
        max / (1024 * 1024)
    ))
}

/// True when a 403 body says the token lacks the scope for the call. UNVERIFIED against real
/// Gmail: Google's usual body has `errors[].reason = "insufficientPermissions"` and
/// `details[].reason = "ACCESS_TOKEN_SCOPE_INSUFFICIENT"`; either one counts.
fn is_insufficient_scope(body: &str) -> bool {
    let value: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let error = &value["error"];
    let listed = |field: &str, reason: &str| {
        error[field]
            .as_array()
            .into_iter()
            .flatten()
            .any(|e| e["reason"].as_str() == Some(reason))
    };
    listed("errors", "insufficientPermissions")
        || listed("details", "ACCESS_TOKEN_SCOPE_INSUFFICIENT")
}

/// The `error.message` of a Gmail error body, or the whole body if it has none.
fn error_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| body.chars().take(200).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gmail::test_support as mock;
    use tokio::time::Instant;

    #[tokio::test]
    async fn a_full_message_is_requested_once_and_its_body_is_read() {
        let server = mock::serve(|_| {
            let payload = serde_json::json!({
                "mimeType": "multipart/alternative", "filename": "", "headers": [], "body": {"size": 0},
                "parts": [mock::text_part("text/plain", "plain"), mock::text_part("text/html", "<p>rich</p>")],
            });
            (200, mock::full_response(payload))
        })
        .await;
        let parsed = mock::api(&server).fetch_full("m1").await.unwrap();
        assert_eq!(parsed.text.as_deref(), Some("plain"));
        assert_eq!(parsed.html.as_deref(), Some("<p>rich</p>"));
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].starts_with("/messages/m1?"), "{requests:?}");
        assert!(requests[0].contains("format=full"), "{requests:?}");
        assert!(requests[0].contains("fields=id%2Cpayload"), "{requests:?}");
    }

    fn ids(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[tokio::test]
    async fn modify_posts_the_label_changes_and_returns_the_labels_now() {
        let server =
            mock::serve(|_| (200, r#"{"id":"m1","labelIds":["STARRED","UNREAD"]}"#.into())).await;
        let labels = mock::api(&server)
            .modify_labels("m1", &ids(&["STARRED"]), &ids(&["INBOX"]))
            .await
            .unwrap();
        assert_eq!(labels, ["STARRED", "UNREAD"]);
        let calls = server.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, "POST");
        assert!(
            calls[0].target.starts_with("/messages/m1/modify?"),
            "{calls:?}"
        );
        assert!(
            calls[0].target.contains("fields=id%2ClabelIds"),
            "{calls:?}"
        );
        assert_eq!(
            calls[0].body,
            serde_json::json!({"addLabelIds": ["STARRED"], "removeLabelIds": ["INBOX"]})
        );
    }

    #[tokio::test]
    async fn modify_answers_no_labels_when_gmail_leaves_the_field_out() {
        let server = mock::serve(|_| (200, r#"{"id":"m1"}"#.into())).await;
        let labels = mock::api(&server)
            .modify_labels("m1", &[], &ids(&["INBOX"]))
            .await
            .unwrap();
        assert!(labels.is_empty());
    }

    #[tokio::test]
    async fn trash_and_untrash_post_without_a_body_and_return_the_labels() {
        let server = mock::serve(|t| {
            let labels = if t.contains("/untrash") {
                r#"["UNREAD"]"#
            } else {
                r#"["TRASH"]"#
            };
            (200, format!(r#"{{"id":"m1","labelIds":{labels}}}"#))
        })
        .await;
        let api = mock::api(&server);
        assert_eq!(api.trash("m1").await.unwrap(), ["TRASH"]);
        assert_eq!(api.untrash("m1").await.unwrap(), ["UNREAD"]);
        let calls = server.calls.lock().unwrap();
        assert_eq!(calls[0].method, "POST");
        assert!(
            calls[0].target.starts_with("/messages/m1/trash?"),
            "{calls:?}"
        );
        assert!(
            calls[1].target.starts_with("/messages/m1/untrash?"),
            "{calls:?}"
        );
        assert!(calls.iter().all(|c| c.body.is_null()), "{calls:?}");
        // Google answers 411 Length Required to a POST that has no Content-Length.
        assert!(
            calls.iter().all(|c| c.content_length == Some(0)),
            "a bodiless POST must say Content-Length: 0: {calls:?}"
        );
    }

    #[tokio::test]
    async fn batch_modify_posts_every_id_and_accepts_an_empty_answer() {
        let server = mock::serve(|_| (200, String::new())).await;
        mock::api(&server)
            .batch_modify_labels(&ids(&["a", "b"]), &[], &ids(&["INBOX"]))
            .await
            .unwrap();
        let calls = server.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, "POST");
        assert_eq!(calls[0].target, "/messages/batchModify");
        assert_eq!(
            calls[0].body,
            serde_json::json!({"ids": ["a", "b"], "addLabelIds": [], "removeLabelIds": ["INBOX"]})
        );
    }

    #[tokio::test]
    async fn an_empty_batch_sends_nothing_and_an_oversized_one_is_refused() {
        let server = mock::serve(|_| (200, String::new())).await;
        let api = mock::api(&server);
        api.batch_modify_labels(&[], &[], &ids(&["INBOX"]))
            .await
            .unwrap();
        let too_many: Vec<String> = (0..=BATCH_MODIFY_MAX_IDS).map(|i| i.to_string()).collect();
        let refused = api
            .batch_modify_labels(&too_many, &[], &ids(&["INBOX"]))
            .await;
        assert!(matches!(refused, Err(Error::Other(_))));
        assert!(server.calls.lock().unwrap().is_empty());
        let exact: Vec<String> = (0..BATCH_MODIFY_MAX_IDS).map(|i| i.to_string()).collect();
        api.batch_modify_labels(&exact, &[], &ids(&["INBOX"]))
            .await
            .unwrap();
        assert_eq!(server.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_change_to_a_message_gmail_no_longer_has_is_not_found() {
        let server = mock::serve(|_| (404, "{}".into())).await;
        let api = mock::api(&server);
        assert!(matches!(
            api.modify_labels("gone", &[], &ids(&["UNREAD"])).await,
            Err(Error::NotFound)
        ));
        assert!(matches!(api.trash("gone").await, Err(Error::NotFound)));
        assert!(matches!(
            api.batch_modify_labels(&ids(&["gone"]), &[], &ids(&["UNREAD"]))
                .await,
            Err(Error::NotFound)
        ));
    }

    #[tokio::test]
    async fn a_change_with_a_read_only_token_is_needs_scope() {
        let body = r#"{"error":{"code":403,"errors":[{"reason":"insufficientPermissions"}]}}"#;
        let server = mock::serve(move |_| (403, body.into())).await;
        let api = mock::api(&server);
        assert!(matches!(api.trash("m1").await, Err(Error::NeedsScope)));
        assert!(matches!(
            api.modify_labels("m1", &[], &ids(&["UNREAD"])).await,
            Err(Error::NeedsScope)
        ));
        assert_eq!(server.calls.lock().unwrap().len(), 2, "never retried");
    }

    #[tokio::test]
    async fn a_rate_limited_change_is_retried_with_the_same_body() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let server =
            mock::serve(
                move |_| match calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => (429, "{}".into()),
                    _ => (200, r#"{"id":"m1","labelIds":[]}"#.into()),
                },
            )
            .await;
        mock::api(&server)
            .modify_labels("m1", &[], &ids(&["UNREAD"]))
            .await
            .unwrap();
        let calls = server.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].body, calls[1].body);
        assert_eq!(
            calls[1].body["removeLabelIds"],
            serde_json::json!(["UNREAD"])
        );
    }

    #[tokio::test]
    async fn a_change_with_an_expired_token_refreshes_and_posts_again() {
        let seen = std::sync::atomic::AtomicUsize::new(0);
        let server = mock::serve(move |t| match t {
            "/token" => (200, r#"{"access_token":"fresh"}"#.into()),
            _ if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 => (401, "{}".into()),
            _ => (200, r#"{"id":"m1","labelIds":["STARRED"]}"#.into()),
        })
        .await;
        let labels = mock::api(&server)
            .modify_labels("m1", &ids(&["STARRED"]), &[])
            .await
            .unwrap();
        assert_eq!(labels, ["STARRED"]);
        let calls = server.calls.lock().unwrap();
        let targets: Vec<_> = calls.iter().map(|c| c.method.as_str()).collect();
        assert_eq!(targets, ["POST", "POST", "POST"]);
        assert_eq!(calls[0].body, calls[2].body);
    }

    #[tokio::test]
    async fn a_message_gmail_no_longer_has_is_not_found() {
        let server = mock::serve(|_| (404, "{}".into())).await;
        assert!(matches!(
            mock::api(&server).fetch_full("gone").await,
            Err(Error::NotFound)
        ));
    }

    #[tokio::test]
    async fn a_full_message_without_a_payload_has_an_empty_body() {
        let server = mock::serve(|_| (200, r#"{"id":"m1"}"#.into())).await;
        let parsed = mock::api(&server).fetch_full("m1").await.unwrap();
        assert_eq!(parsed, ParsedBody::default());
    }

    // ---- attachments (Phase 6, part B) ------------------------------------------------------

    fn stored_attachment(remote_part_id: Option<&str>, part_id: Option<&str>) -> AttachmentRef {
        AttachmentRef {
            id: 1,
            message_id: 1,
            account_id: 1,
            message_remote_id: "m1".into(),
            remote_part_id: remote_part_id.map(Into::into),
            part_id: part_id.map(Into::into),
            filename: "a.pdf".into(),
            mime_type: "application/pdf".into(),
            size: 5,
            content_id: None,
            is_inline: false,
        }
    }

    /// An attachment part as `format=full` shows it.
    fn attachment_part(
        part_id: &str,
        name: &str,
        size: u64,
        attachment_id: Option<&str>,
    ) -> serde_json::Value {
        let mut body = serde_json::json!({"size": size});
        if let Some(id) = attachment_id {
            body["attachmentId"] = id.into();
        }
        serde_json::json!({
            "partId": part_id, "mimeType": "application/pdf", "filename": name,
            "headers": [], "body": body,
        })
    }

    fn message_with(parts: Vec<serde_json::Value>) -> String {
        mock::full_response(serde_json::json!({
            "partId": "", "mimeType": "multipart/mixed", "filename": "", "headers": [],
            "body": {"size": 0}, "parts": parts,
        }))
    }

    /// `messages.attachments.get` answer for `bytes`.
    fn attachment_answer(bytes: &[u8]) -> (u16, String) {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let body = serde_json::json!({"size": bytes.len(), "data": URL_SAFE_NO_PAD.encode(bytes)});
        (200, body.to_string())
    }

    #[tokio::test]
    async fn an_attachment_is_downloaded_by_its_id_and_decoded() {
        let server = mock::serve(|_| attachment_answer(b"hello \xff\x00 bytes")).await;
        let bytes = mock::api(&server)
            .attachment_bytes("m1", "ATT-1_x")
            .await
            .unwrap();
        assert_eq!(bytes, b"hello \xff\x00 bytes");
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0].starts_with("/messages/m1/attachments/ATT-1_x?"),
            "{requests:?}"
        );
        assert!(requests[0].contains("fields=size%2Cdata"), "{requests:?}");
    }

    #[tokio::test]
    async fn padded_attachment_data_is_accepted_too() {
        let server = mock::serve(|_| (200, r#"{"size":5,"data":"aGVsbG8="}"#.into())).await;
        let bytes = mock::api(&server)
            .attachment_bytes("m1", "A")
            .await
            .unwrap();
        assert_eq!(bytes, b"hello");
    }

    #[tokio::test]
    async fn an_attachment_id_gmail_does_not_know_is_not_found() {
        let server = mock::serve(|_| (404, "{}".into())).await;
        assert!(matches!(
            mock::api(&server).attachment_bytes("m1", "OLD").await,
            Err(Error::NotFound)
        ));
    }

    #[tokio::test]
    async fn an_attachment_over_the_cap_is_refused_by_its_size_or_its_data() {
        let by_size = mock::serve(|_| (200, r#"{"size":9,"data":"aGVsbG8"}"#.into())).await;
        let error = mock::api(&by_size)
            .attachment_bytes_up_to("m1", "A", 8)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, Error::Other(m) if m.contains("larger than")),
            "{error}"
        );
        assert_eq!(by_size.requests.lock().unwrap().len(), 1);

        // No size given: the decoded data is what is measured.
        let by_data = mock::serve(|_| (200, r#"{"data":"aGVsbG8"}"#.into())).await;
        assert!(matches!(
            mock::api(&by_data)
                .attachment_bytes_up_to("m1", "A", 4)
                .await,
            Err(Error::Other(_))
        ));
        // Exactly at the cap is fine.
        assert_eq!(
            mock::api(&by_data)
                .attachment_bytes_up_to("m1", "A", 5)
                .await
                .unwrap(),
            b"hello"
        );
    }

    #[tokio::test]
    async fn data_that_is_not_base64_is_an_error_not_a_panic() {
        let server = mock::serve(|_| (200, r#"{"size":3,"data":"!!!"}"#.into())).await;
        assert!(matches!(
            mock::api(&server).attachment_bytes("m1", "A").await,
            Err(Error::Other(m)) if m.contains("could not be read")
        ));
    }

    #[tokio::test]
    async fn a_download_with_a_working_id_makes_one_call() {
        let server = mock::serve(|_| attachment_answer(b"pdf")).await;
        let attachment = stored_attachment(Some("ATT"), Some("2"));
        let bytes = mock::api(&server)
            .download_attachment(&attachment)
            .await
            .unwrap();
        assert_eq!(bytes, b"pdf");
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_refused_id_is_replaced_by_the_one_in_the_message_found_by_part_id() {
        let server = mock::serve(|target| {
            if target.starts_with("/messages/m1/attachments/OLD") {
                (404, "{}".into())
            } else if target.starts_with("/messages/m1/attachments/NEW") {
                attachment_answer(b"the file")
            } else {
                (
                    200,
                    message_with(vec![
                        attachment_part("1", "other.pdf", 5, Some("OTHER")),
                        attachment_part("2", "a.pdf", 8, Some("NEW")),
                    ]),
                )
            }
        })
        .await;
        let attachment = stored_attachment(Some("OLD"), Some("2"));

        let bytes = mock::api(&server)
            .download_attachment(&attachment)
            .await
            .unwrap();

        assert_eq!(bytes, b"the file");
        let requests = server.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert!(requests[0].starts_with("/messages/m1/attachments/OLD"));
        assert!(requests[1].starts_with("/messages/m1?"));
        assert!(requests[2].starts_with("/messages/m1/attachments/NEW"));
    }

    #[tokio::test]
    async fn a_small_attachment_with_its_bytes_in_the_message_needs_no_id() {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let server = mock::serve(|_| {
            let mut part = attachment_part("1", "note.txt", 4, None);
            part["body"]["data"] = URL_SAFE_NO_PAD.encode("note").into();
            (200, message_with(vec![part]))
        })
        .await;
        let attachment = stored_attachment(None, Some("1"));

        let bytes = mock::api(&server)
            .download_attachment(&attachment)
            .await
            .unwrap();

        assert_eq!(bytes, b"note");
        let requests = server.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            1,
            "only the message was fetched: {requests:?}"
        );
        assert!(requests[0].starts_with("/messages/m1?"));
    }

    #[tokio::test]
    async fn a_row_saved_before_part_ids_is_found_by_file_name_and_size() {
        let server = mock::serve(|target| {
            if target.starts_with("/messages/m1/attachments/RIGHT") {
                attachment_answer(b"right")
            } else {
                (
                    200,
                    message_with(vec![
                        attachment_part("1", "a.pdf", 99, Some("WRONG-SIZE")),
                        attachment_part("2", "b.pdf", 5, Some("WRONG-NAME")),
                        attachment_part("3", "a.pdf", 5, Some("RIGHT")),
                    ]),
                )
            }
        })
        .await;
        let attachment = stored_attachment(None, None); // name a.pdf, size 5

        let bytes = mock::api(&server)
            .download_attachment(&attachment)
            .await
            .unwrap();

        assert_eq!(bytes, b"right");
    }

    #[tokio::test]
    async fn a_part_or_a_message_gmail_no_longer_has_is_not_found() {
        let no_part = mock::serve(|_| {
            (
                200,
                message_with(vec![attachment_part("1", "a.pdf", 5, Some("X"))]),
            )
        })
        .await;
        let attachment = stored_attachment(None, Some("7"));
        assert!(matches!(
            mock::api(&no_part).download_attachment(&attachment).await,
            Err(Error::NotFound)
        ));

        let gone = mock::serve(|_| (404, "{}".into())).await;
        let attachment = stored_attachment(Some("OLD"), Some("1"));
        assert!(matches!(
            mock::api(&gone).download_attachment(&attachment).await,
            Err(Error::NotFound)
        ));
        let requests = gone.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "the id, then the message, then stop: {requests:?}"
        );
    }

    #[tokio::test]
    async fn an_id_that_was_just_refused_is_not_tried_twice() {
        let server = mock::serve(|target| {
            if target.starts_with("/messages/m1?") {
                (
                    200,
                    message_with(vec![attachment_part("1", "a.pdf", 5, Some("OLD"))]),
                )
            } else {
                (404, "{}".into())
            }
        })
        .await;
        let attachment = stored_attachment(Some("OLD"), Some("1"));
        assert!(matches!(
            mock::api(&server).download_attachment(&attachment).await,
            Err(Error::NotFound)
        ));
        assert_eq!(server.requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn an_id_with_odd_characters_never_reaches_the_url() {
        let server = mock::serve(|target| {
            if target.starts_with("/messages/m1?") {
                (
                    200,
                    message_with(vec![attachment_part("1", "a.pdf", 5, Some("../../x"))]),
                )
            } else {
                attachment_answer(b"nope")
            }
        })
        .await;
        let attachment = stored_attachment(Some("a/../b"), Some("1"));
        assert!(matches!(
            mock::api(&server).download_attachment(&attachment).await,
            Err(Error::NotFound)
        ));
        let requests = server.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            1,
            "no attachment URL was built: {requests:?}"
        );
    }

    #[tokio::test]
    async fn another_error_is_passed_on_without_a_second_look() {
        let server = mock::serve(|_| (500, "{}".into())).await;
        let attachment = stored_attachment(Some("ATT"), Some("1"));
        assert!(
            mock::api(&server)
                .download_attachment(&attachment)
                .await
                .is_err()
        );
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn address_forms() {
        let name_and_addr = (
            Some("Ada L".to_string()),
            Some("ada@example.com".to_string()),
        );
        assert_eq!(parse_address("Ada L <ada@example.com>"), name_and_addr);
        assert_eq!(parse_address("\"Ada L\" <ada@example.com>"), name_and_addr);
        assert_eq!(
            parse_address("ada@example.com"),
            (None, Some("ada@example.com".to_string()))
        );
        assert_eq!(
            parse_address("<ada@example.com>"),
            (None, Some("ada@example.com".to_string()))
        );
        assert_eq!(parse_address("  "), (None, None));
    }

    #[test]
    fn quota_limit_is_read_from_error_details() {
        let body = r#"{"error":{"message":"m","details":[{"@type":"x"},
            {"metadata":{"quota_limit_value":"6000"}}]}}"#;
        assert_eq!(quota_limit_note(body), " (quota limit value 6000)");
        assert_eq!(quota_limit_note(r#"{"error":{"message":"m"}}"#), "");
        assert_eq!(quota_limit_note("not json"), "");
    }

    #[test]
    fn roles_cover_the_core_system_labels_only() {
        assert_eq!(role_for("DRAFT").as_deref(), Some("drafts"));
        assert_eq!(role_for("INBOX").as_deref(), Some("inbox"));
        assert_eq!(role_for("Label_12"), None);
    }

    #[test]
    fn error_message_is_extracted_or_falls_back_to_the_body() {
        assert_eq!(
            error_message(&"x".repeat(5000)).len(),
            200,
            "a long page is cut for the log"
        );
        assert_eq!(
            error_message(r#"{"error":{"code":403,"message":"Quota exceeded"}}"#),
            "Quota exceeded"
        );
        assert_eq!(error_message("not json"), "not json");
    }

    #[test]
    fn converts_a_gmail_message() {
        let wire: WireMessage = serde_json::from_str(
            r#"{"id":"m1","threadId":"t1","labelIds":["INBOX","UNREAD","STARRED"],"snippet":"hello",
                "internalDate":"1700000000000",
                "payload":{"headers":[{"name":"from","value":"Ada <ada@example.com>"},
                                      {"name":"Subject","value":"Hi"},
                                      {"name":"Cc","value":"b@example.com, c@example.com"}]}}"#,
        )
        .unwrap();
        let m = wire.into_new_message().unwrap();
        assert_eq!((m.remote_id.as_str(), m.thread_id.as_str()), ("m1", "t1"));
        assert_eq!(m.date, 1_700_000_000_000);
        assert_eq!(m.from_name.as_deref(), Some("Ada"));
        assert_eq!(m.from_addr.as_deref(), Some("ada@example.com"));
        assert_eq!(m.subject.as_deref(), Some("Hi"));
        assert_eq!(m.cc_addrs.as_deref(), Some("b@example.com, c@example.com"));
        assert_eq!(m.to_addrs, None);
        assert!(!m.is_read && m.is_starred);
        assert_eq!(m.label_ids, ["INBOX", "UNREAD", "STARRED"]);
    }

    #[test]
    fn converts_a_message_without_headers() {
        let wire: WireMessage =
            serde_json::from_str(r#"{"id":"m2","threadId":"t2","internalDate":"5"}"#).unwrap();
        let m = wire.into_new_message().unwrap();
        assert!(m.is_read && !m.is_starred);
        assert_eq!((m.subject, m.from_addr), (None, None));
    }

    #[tokio::test]
    async fn expired_access_token_is_refreshed_once_and_the_call_retried() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let server = mock::serve(move |t| match t {
            "/token" => (200, r#"{"access_token":"fresh"}"#.into()),
            _ if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 => (401, "{}".into()),
            _ => (
                200,
                r#"{"emailAddress":"me@example.com","messagesTotal":1,"historyId":"7"}"#.into(),
            ),
        })
        .await;
        let profile = mock::api(&server).profile().await.unwrap();
        assert_eq!(profile.history_id, "7");
        assert_eq!(
            server.requests.lock().unwrap().as_slice(),
            ["/profile", "/token", "/profile"]
        );
    }

    #[tokio::test]
    async fn a_second_401_means_sign_in_again() {
        let server = mock::serve(|t| {
            if t == "/token" {
                (200, r#"{"access_token":"x"}"#.into())
            } else {
                (401, "{}".into())
            }
        })
        .await;
        assert!(matches!(
            mock::api(&server).profile().await,
            Err(Error::NeedsLogin)
        ));
    }

    #[tokio::test]
    async fn rate_limited_calls_are_retried() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let server =
            mock::serve(
                move |_| match calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => (429, "{}".into()),
                    1 => (
                        403,
                        r#"{"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}"#.into(),
                    ),
                    _ => (200, r#"{"labels":[{"id":"INBOX","name":"INBOX"}]}"#.into()),
                },
            )
            .await;
        let labels = mock::api(&server).labels().await.unwrap();
        assert_eq!(labels[0].role.as_deref(), Some("inbox"));
        assert_eq!(server.requests.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn other_errors_are_not_retried() {
        let server = mock::serve(|_| {
            (
                403,
                r#"{"error":{"errors":[{"reason":"accessNotConfigured"}]}}"#.into(),
            )
        })
        .await;
        assert!(matches!(
            mock::api(&server).labels().await,
            Err(Error::Other(_))
        ));
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_403_for_a_missing_scope_is_needs_scope_and_is_not_retried() {
        for body in [
            r#"{"error":{"code":403,"errors":[{"reason":"insufficientPermissions"}]}}"#,
            r#"{"error":{"code":403,"status":"PERMISSION_DENIED","details":[{"reason":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"}]}}"#,
        ] {
            let server = mock::serve(move |_| (403, body.into())).await;
            let result = mock::api(&server).labels().await;
            assert!(matches!(result, Err(Error::NeedsScope)), "{body}");
            assert_eq!(server.requests.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn only_a_scope_error_body_counts_as_insufficient_scope() {
        assert!(!is_insufficient_scope("not json"));
        assert!(!is_insufficient_scope("{}"));
        assert!(!is_insufficient_scope(
            r#"{"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}"#
        ));
    }

    #[tokio::test]
    async fn each_folder_is_listed_with_its_own_query() {
        let server = mock::serve(|_| (200, r#"{"messages":[{"id":"a"}]}"#.into())).await;
        let api = mock::api(&server);
        let inbox = Folder::inbox();
        let spam = Folder::Label("SPAM".into());
        api.list_message_ids(&inbox, None).await.unwrap();
        api.list_message_ids(&spam, Some("tok")).await.unwrap();
        api.list_message_ids(&Folder::Archive, None).await.unwrap();

        let requests = server.requests.lock().unwrap().clone();
        assert!(
            requests[0].contains("labelIds=INBOX") && !requests[0].contains("includeSpamTrash")
        );
        assert!(
            requests[1].contains("labelIds=SPAM")
                && requests[1].contains("includeSpamTrash=true")
                && requests[1].contains("pageToken=tok")
        );
        assert!(requests[2].contains("q=-in%3Ainbox") && !requests[2].contains("labelIds"));
    }

    #[tokio::test]
    async fn history_reports_the_labels_a_change_left() {
        let server = mock::serve(|_| {
            (
                200,
                r#"{"history":[
                    {"messagesAdded":[{"message":{"id":"a","labelIds":["INBOX"]}}]},
                    {"labelsRemoved":[{"message":{"id":"b"}}]},
                    {"messagesDeleted":[{"message":{"id":"c"}}]}],
                   "historyId":"9"}"#
                    .into(),
            )
        })
        .await;
        let page = mock::api(&server).history("1", None).await.unwrap();
        let changed: Vec<_> = page
            .changed
            .iter()
            .map(|c| (c.id.as_str(), c.label_ids.clone()))
            .collect();
        assert_eq!(
            changed,
            [("a", Some(vec!["INBOX".to_string()])), ("b", None)]
        );
        assert_eq!(page.deleted, ["c"]);
    }

    #[tokio::test]
    async fn label_total_reads_the_message_count() {
        let server = mock::serve(|_| (200, r#"{"id":"INBOX","messagesTotal":42}"#.into())).await;
        assert_eq!(mock::api(&server).label_total("INBOX").await.unwrap(), 42);
        assert!(server.requests.lock().unwrap()[0].starts_with("/labels/INBOX"));
    }

    #[tokio::test]
    async fn fetch_metadata_separates_missing_messages() {
        let server = mock::serve(|t| {
            if t.contains("gone") {
                (404, "{}".into())
            } else {
                (
                    200,
                    r#"{"id":"m1","threadId":"t","internalDate":"1"}"#.into(),
                )
            }
        })
        .await;
        let fetched = mock::api(&server)
            .fetch_metadata(&["m1".into(), "gone".into()])
            .await;
        assert!(fetched.error.is_none());
        assert_eq!(fetched.found.len(), 1);
        assert_eq!(fetched.missing, ["gone"]);
        let request = server.requests.lock().unwrap()[0].clone();
        assert!(
            request.contains("metadataHeaders=From") && request.contains("metadataHeaders=Bcc"),
            "{request}"
        );
    }

    #[tokio::test]
    async fn fetch_metadata_keeps_what_it_fetched_when_a_call_fails() {
        let server = mock::serve(|t| {
            if t.contains("broken") {
                (500, r#"{"error":{"message":"backend error"}}"#.into())
            } else {
                (
                    200,
                    r#"{"id":"ok","threadId":"t","internalDate":"1"}"#.into(),
                )
            }
        })
        .await;
        // One at a time, so the order is known: `ok` is fetched before `broken` fails.
        let ids: Vec<String> = ["ok", "broken", "never"].map(String::from).into();
        let mut api = mock::api(&server);
        api.concurrency = 1;
        let fetched = api.fetch_metadata(&ids).await;
        assert_eq!(fetched.found.len(), 1);
        assert!(matches!(fetched.error, Some(Error::Other(_))));
    }

    #[tokio::test]
    async fn a_message_with_a_bad_date_is_skipped_not_fatal() {
        let server = mock::serve(|t| {
            let date = if t.contains("bad") { "x" } else { "1" };
            (
                200,
                format!(r#"{{"id":"m","threadId":"t","internalDate":"{date}"}}"#),
            )
        })
        .await;
        let ids: Vec<String> = ["bad", "good"].map(String::from).into();
        let fetched = mock::api(&server).fetch_metadata(&ids).await;
        assert_eq!(fetched.found.len(), 1);
        assert!(fetched.error.is_none());
    }

    #[tokio::test]
    async fn a_400_on_a_page_token_is_reported_as_an_invalid_token() {
        let server =
            mock::serve(|_| (400, r#"{"error":{"message":"Invalid pageToken"}}"#.into())).await;
        let api = mock::api(&server);
        assert!(matches!(
            api.list_message_ids(&Folder::inbox(), Some("old")).await,
            Err(Error::InvalidPageToken)
        ));
        // Without a token a 400 is just a bad request.
        assert!(matches!(
            api.list_message_ids(&Folder::inbox(), None).await,
            Err(Error::BadRequest)
        ));
    }

    #[tokio::test]
    async fn a_closed_port_means_offline() {
        let port = {
            let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            l.local_addr().unwrap().port() // dropped here: nothing listens any more
        };
        let server = mock::serve(|_| (200, "{}".into())).await;
        let api = mock::api(&server).for_test(format!("http://127.0.0.1:{port}"));
        assert!(matches!(api.profile().await, Err(Error::Offline)));
    }

    #[tokio::test]
    async fn a_rate_limit_pauses_other_requests_too() {
        let server = mock::serve(|_| (200, r#"{"labels":[]}"#.into())).await;
        let api = mock::api(&server);
        api.pacing().hold_off(Duration::from_millis(150));
        let started = Instant::now();
        api.labels().await.unwrap();
        assert!(
            started.elapsed() >= Duration::from_millis(140),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn requests_are_paced() {
        let server = mock::serve(|_| (200, r#"{"labels":[]}"#.into())).await;
        let api = mock::api(&server);
        api.pacing().set_interval(Duration::from_millis(50));
        let started = Instant::now();
        for _ in 0..4 {
            api.labels().await.unwrap();
        }
        assert!(
            started.elapsed() >= Duration::from_millis(150),
            "{:?}",
            started.elapsed()
        );
    }
}
