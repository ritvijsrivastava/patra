//! The outbox sender: sends the label changes waiting in `pending_actions` to Gmail.
//!
//! An action changes the local copy at once and leaves a row in `pending_actions` (see
//! `db::enqueue_action`). This module sends the rows. It is the only place that decides between
//! single calls and a batch, and the only one that knows how a failed send is handled. The
//! sending logic ([`plan_sends`], [`send_pending`]) does not use Tauri, so it is tested with the
//! fake Gmail server. The Tauri side (state, events, commands, timer) is at the end.
//!
//! A send runs (per account, never two at once) [`UNDO_HOLD`] after an action, when the app
//! starts, after every sync, when the UI says the network is back or the user presses Send now,
//! and every 60 seconds while a change waits (every 5 minutes after 5 rounds in a row that
//! failed).
//!
//! Every change is held back for [`UNDO_HOLD`] after its last change, so the user can undo it
//! (Phase 6, `docs/plans/phase-6-multiselect-attachments.md`, part A). All triggers honor the
//! hold except Send now ([`Hold::Skip`]).

use super::{
    Error,
    action::{INBOX, SPAM, TRASH},
    api::{Api, BATCH_MODIFY_MAX_IDS},
    mark_needs_login, open_session, require_account,
    session::{AccountLocks, Sessions},
    sync,
};
use crate::db::{self, Db, LabelChange, PendingAction, key};
use log::{info, warn};
use serde::Serialize;
use std::{collections::HashMap, sync::Mutex, time::Duration};
use tauri::{Emitter, Manager, State};

/// Changes shared by this many messages or more go in one `messages.batchModify`. A batch costs
/// 50 quota units and a single `messages.modify` costs 5, so below 10 single calls are cheaper
/// (and they return the real labels). Tune it from `patra.log` after real use.
pub const BATCH_MIN: usize = 10;
/// Messages per batch call. Gmail allows [`BATCH_MODIFY_MAX_IDS`]; a smaller call fails smaller.
pub const BATCH_CHUNK: usize = 500;
const _: () = assert!(BATCH_CHUNK <= BATCH_MODIFY_MAX_IDS);
/// A change that fails alone this many times in a row is dropped.
pub const MAX_ATTEMPTS: i64 = 5;
/// Labels that are never sent in a batch: rows that touch them are sent one by one, Trash with
/// `messages.trash` and `messages.untrash`. Empty since 2026-12-14: batches of 10 and 14 Trash
/// changes and a batch of Spam changes were accepted by real Gmail (step A7 of
/// `docs/plans/phase-6-multiselect-attachments.md`, KI-24). Add a label here if Gmail ever
/// rejects it in `messages.batchModify`; `plan_sends` then sends its changes singly again.
const NOT_BATCHED: [&str; 0] = [];
/// How long a change waits after its last change before it is sent, so the user can undo it. A
/// newer change to the same message restarts the wait (`pending_actions.updated_at_ms`).
pub const UNDO_HOLD: Duration = Duration::from_secs(5);
/// Added to [`UNDO_HOLD`] before the delayed send that follows an action, so the row is surely
/// older than the hold when that send looks at it.
const HOLD_MARGIN: Duration = Duration::from_millis(250);
/// Time between rounds of the timer, and after [`SLOW_AFTER_ROUNDS`] failed rounds in a row.
const TIMER_FAST: Duration = Duration::from_secs(60);
const TIMER_SLOW: Duration = Duration::from_secs(300);
const SLOW_AFTER_ROUNDS: u32 = 5;

/// Whether a send waits for the undo hold to pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    /// Send only the changes older than [`UNDO_HOLD`]. Every trigger but Send now.
    Respect,
    /// Send every change, held or not. Send now: the user asked for it.
    Skip,
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// The newest `updated_at_ms` a change may have to be sent now (`db::claim_pending`). Pure.
pub fn ready_before_ms(now_ms: i64, hold: Hold) -> i64 {
    match hold {
        Hold::Respect => now_ms.saturating_sub(UNDO_HOLD.as_millis() as i64),
        Hold::Skip => i64::MAX,
    }
}

/// A message in a send: its Gmail id and the `seq` its row had when it was picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub remote_id: String,
    pub seq: i64,
}

/// One call to Gmail, or one group of calls for a single message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dispatch {
    /// One message: `messages.trash`, `untrash` or `modify`, as the change needs.
    Single { item: Item, change: LabelChange },
    /// Many messages with the same change: one `messages.batchModify`.
    Batch {
        items: Vec<Item>,
        change: LabelChange,
    },
}

/// Whether a change may be sent in a batch.
fn batchable(change: &LabelChange) -> bool {
    !change
        .add
        .iter()
        .chain(&change.remove)
        .any(|label| NOT_BATCHED.contains(&label.as_str()))
}

/// Decides how to send the rows. Pure.
///
/// Rows are grouped by their exact change. A group of [`BATCH_MIN`] or more goes in batches of
/// up to [`BATCH_CHUNK`] messages (a leftover chunk smaller than [`BATCH_MIN`] goes single);
/// anything smaller, and any change that touches [`NOT_BATCHED`] labels, goes in single calls.
/// Different changes never share a batch.
pub fn plan_sends(rows: &[PendingAction]) -> Vec<Dispatch> {
    let mut groups: Vec<(LabelChange, Vec<Item>)> = Vec::new();
    for row in rows {
        let item = Item {
            remote_id: row.remote_id.clone(),
            seq: row.seq,
        };
        match groups.iter_mut().find(|(change, _)| *change == row.change) {
            Some((_, items)) => items.push(item),
            None => groups.push((row.change.clone(), vec![item])),
        }
    }
    let mut plan = Vec::new();
    for (change, items) in groups {
        let singles = |items: &[Item], plan: &mut Vec<Dispatch>| {
            plan.extend(items.iter().map(|item| Dispatch::Single {
                item: item.clone(),
                change: change.clone(),
            }));
        };
        if !batchable(&change) {
            singles(&items, &mut plan);
            continue;
        }
        for chunk in items.chunks(BATCH_CHUNK) {
            if chunk.len() >= BATCH_MIN {
                plan.push(Dispatch::Batch {
                    items: chunk.to_vec(),
                    change: change.clone(),
                });
            } else {
                singles(chunk, &mut plan);
            }
        }
    }
    plan
}

/// A change that was dropped without reaching Gmail, because it failed [`MAX_ATTEMPTS`] times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dropped {
    pub remote_id: String,
    pub reason: String,
}

/// What a call to [`send_pending`] did.
#[derive(Debug, Default)]
pub struct SendReport {
    /// Changes Gmail accepted.
    pub sent: usize,
    /// Changes dropped because Gmail no longer has the message.
    pub gone: usize,
    /// Changes that failed and will be tried again.
    pub failed: usize,
    /// Changes that failed too often and were dropped.
    pub dropped: Vec<Dropped>,
    /// The error that stopped the send (`Offline`, `NeedsLogin`, `NeedsScope`), if any. The rows
    /// not sent yet stay in the outbox.
    pub error: Option<Error>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Continue,
    Stop,
}

/// One send run for one account.
struct Pass<'a> {
    db: &'a Db,
    api: &'a Api,
    account_id: i64,
    report: SendReport,
}

/// Sends the account's waiting changes. Picks the rows no other send has picked that were last
/// changed at or before `ready_before_ms` (see [`ready_before_ms`]), sends them
/// (see [`plan_sends`]), and repeats while that made progress, to catch changes made meanwhile.
/// Never fails: see [`SendReport`].
///
/// - Success: the row is deleted if it has not changed since it was picked
///   (`db::finish_pending`). A single call stores the labels Gmail reports.
/// - `Offline`, `NeedsLogin`, `NeedsScope`: stop. Every row not sent stays, with no failure counted.
/// - 404: Gmail no longer has the message. The row is dropped (the next sync removes the message).
/// - Any other error: counted. A failed batch is retried one message at a time to find the bad
///   one. A row that fails [`MAX_ATTEMPTS`] times is dropped and the message is fetched again,
///   so it shows Gmail's real labels.
/// - Rate limits are handled inside `Api` (shared pacing and backoff).
pub async fn send_pending(db: &Db, api: &Api, account_id: i64, ready_before_ms: i64) -> SendReport {
    let mut pass = Pass {
        db,
        api,
        account_id,
        report: SendReport::default(),
    };
    // The changes already tried in this call, with the `seq` they had. A change that failed is not
    // tried again in the same call (that would burn its attempts at once), unless the user
    // changed it meanwhile.
    let mut tried: HashMap<String, i64> = HashMap::new();
    loop {
        let picked = match db
            .run(move |c| db::claim_pending(c, account_id, ready_before_ms))
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                pass.report.error = Some(e.into());
                break;
            }
        };
        let (rows, again): (Vec<_>, Vec<_>) = picked
            .into_iter()
            .partition(|r| tried.get(&r.remote_id) != Some(&r.seq));
        if !again.is_empty() {
            let ids: Vec<String> = again.into_iter().map(|r| r.remote_id).collect();
            if let Err(e) = db
                .run(move |c| db::release_pending(c, account_id, &ids))
                .await
            {
                warn!("account {account_id}: cannot give back unsent changes: {e}");
            }
        }
        if rows.is_empty() {
            break;
        }
        tried.extend(rows.iter().map(|r| (r.remote_id.clone(), r.seq)));
        let before = pass.progress();
        let mut stopped = false;
        for dispatch in plan_sends(&rows) {
            if pass.run(dispatch).await == Flow::Stop {
                stopped = true;
                break;
            }
        }
        // Give back whatever was not finished, so the next send can pick it up.
        let ids: Vec<String> = rows.into_iter().map(|r| r.remote_id).collect();
        if let Err(e) = db
            .run(move |c| db::release_pending(c, account_id, &ids))
            .await
        {
            warn!("account {account_id}: cannot give back unsent changes: {e}");
        }
        if stopped || pass.progress() == before {
            break;
        }
    }
    pass.report
}

impl Pass<'_> {
    /// Changes settled so far (sent, gone or dropped).
    fn progress(&self) -> usize {
        self.report.sent + self.report.gone + self.report.dropped.len()
    }

    async fn run(&mut self, dispatch: Dispatch) -> Flow {
        match dispatch {
            Dispatch::Single { item, change } => self.single(item, &change).await,
            Dispatch::Batch { items, change } => self.batch(items, &change).await,
        }
    }

    async fn single(&mut self, item: Item, change: &LabelChange) -> Flow {
        match send_one(self.api, &item.remote_id, change).await {
            Ok(labels) => {
                self.finished(&item, labels).await;
                Flow::Continue
            }
            Err(e) => self.failed(&item, e).await,
        }
    }

    async fn batch(&mut self, items: Vec<Item>, change: &LabelChange) -> Flow {
        let ids: Vec<String> = items.iter().map(|i| i.remote_id.clone()).collect();
        match self
            .api
            .batch_modify_labels(&ids, &change.add, &change.remove)
            .await
        {
            Ok(()) => {
                // A batch answers with nothing: the labels set at click time stand, and the
                // next sync confirms them.
                for item in &items {
                    self.finished(item, None).await;
                }
                Flow::Continue
            }
            Err(e @ (Error::Offline | Error::NeedsLogin | Error::NeedsScope)) => {
                self.report.error = Some(e);
                Flow::Stop
            }
            Err(e) => {
                warn!(
                    "account {}: a batch of {} changes failed ({}), sending them one by one",
                    self.account_id,
                    items.len(),
                    e.kind()
                );
                for item in items {
                    if self.single(item, change).await == Flow::Stop {
                        return Flow::Stop;
                    }
                }
                Flow::Continue
            }
        }
    }

    /// Gmail accepted the change. `labels` are the labels it reported, if the call returns them.
    async fn finished(&mut self, item: &Item, labels: Option<Vec<String>>) {
        let (account_id, remote_id, seq) = (self.account_id, item.remote_id.clone(), item.seq);
        let done = self
            .db
            .run(move |c| db::finish_pending(c, account_id, &remote_id, seq, labels.as_deref()))
            .await;
        match done {
            Ok(removed) => {
                self.report.sent += 1;
                // A newer change is waiting for this message: leave it alone.
                if removed {
                    self.forget_if_unrequested(&item.remote_id).await;
                }
            }
            Err(e) => warn!("account {account_id}: cannot settle a sent change: {e}"),
        }
    }

    /// A message that now carries `SPAM` or `TRASH` is kept only if the user synced that folder
    /// (ADR-033). Otherwise the local copy is removed: it is not in any list.
    async fn forget_if_unrequested(&self, remote_id: &str) {
        let (account_id, id) = (self.account_id, remote_id.to_string());
        let labels = self
            .db
            .run(move |c| db::message_label_ids(c, account_id, &id))
            .await;
        let Ok(Some(labels)) = labels else {
            return;
        };
        for label in [SPAM, TRASH] {
            if !labels.iter().any(|l| l == label) {
                continue;
            }
            // When unsure, keep the message.
            let requested = sync::folder_requested(self.db, account_id, label)
                .await
                .unwrap_or(true);
            if !requested {
                let id = vec![remote_id.to_string()];
                if let Err(e) = self
                    .db
                    .run(move |c| db::delete_messages(c, account_id, &id))
                    .await
                {
                    warn!("account {account_id}: cannot remove a message from the list: {e}");
                }
                return;
            }
        }
    }

    /// A single call failed.
    async fn failed(&mut self, item: &Item, error: Error) -> Flow {
        let (account_id, remote_id) = (self.account_id, item.remote_id.clone());
        match error {
            Error::Offline | Error::NeedsLogin | Error::NeedsScope => {
                self.report.error = Some(error);
                Flow::Stop
            }
            Error::NotFound => {
                self.drop_row(&remote_id).await;
                self.report.gone += 1;
                Flow::Continue
            }
            other => {
                let reason = other.to_string();
                warn!(
                    "account {account_id}: a change could not be sent ({}): {reason}",
                    other.kind()
                );
                let (id, why) = (remote_id.clone(), reason.clone());
                let attempts = self
                    .db
                    .run(move |c| db::fail_pending(c, account_id, &id, &why))
                    .await
                    .unwrap_or(0);
                if attempts >= MAX_ATTEMPTS {
                    self.drop_row(&remote_id).await;
                    self.refetch(&remote_id).await;
                    self.report.dropped.push(Dropped { remote_id, reason });
                } else {
                    self.report.failed += 1;
                }
                Flow::Continue
            }
        }
    }

    async fn drop_row(&self, remote_id: &str) {
        let (account_id, id) = (self.account_id, remote_id.to_string());
        if let Err(e) = self
            .db
            .run(move |c| db::drop_pending(c, account_id, &id))
            .await
        {
            warn!("account {account_id}: cannot drop a change: {e}");
        }
    }

    /// Reads the message from Gmail again, so the list shows its real labels after a change was
    /// dropped. Failure is only logged: the next sync does the same.
    async fn refetch(&self, remote_id: &str) {
        let account_id = self.account_id;
        let fetched = self.api.fetch_metadata(&[remote_id.to_string()]).await;
        let stored = self
            .db
            .run(move |c| {
                db::upsert_messages(c, account_id, &fetched.found)?;
                db::delete_messages(c, account_id, &fetched.missing)
            })
            .await;
        if let Err(e) = stored {
            warn!("account {account_id}: cannot refresh a message after a dropped change: {e}");
        }
    }
}

/// Sends one message's change with the calls it needs. Returns the labels Gmail reports, or
/// `None` when the change was empty and nothing was sent.
///
/// A change that adds `TRASH` is `messages.trash` (which also takes the message out of the Inbox,
/// so a removed `INBOX` needs no call of its own), one that removes `TRASH` is
/// `messages.untrash`. What is left of the change goes in one `messages.modify`.
async fn send_one(
    api: &Api,
    remote_id: &str,
    change: &LabelChange,
) -> Result<Option<Vec<String>>, Error> {
    let mut remaining = change.clone();
    let mut labels = None;
    if change.add.iter().any(|l| l == TRASH) {
        labels = Some(api.trash(remote_id).await?);
        remaining.add.retain(|l| l != TRASH);
        remaining.remove.retain(|l| l != INBOX);
    } else if change.remove.iter().any(|l| l == TRASH) {
        labels = Some(api.untrash(remote_id).await?);
        remaining.remove.retain(|l| l != TRASH);
    }
    if !remaining.is_empty() {
        labels = Some(
            api.modify_labels(remote_id, &remaining.add, &remaining.remove)
                .await?,
        );
    }
    Ok(labels)
}

// ---- the Tauri side: state, events, commands, timer -----------------------------------------

/// An error as the UI shows it.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub kind: &'static str,
    pub message: String,
}

impl From<&Error> for Notice {
    fn from(e: &Error) -> Self {
        Notice {
            kind: e.kind(),
            message: e.to_string(),
        }
    }
}

/// One account's outbox as the UI shows it. Also the payload of the `gmail-outbox` event.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct OutboxStatus {
    pub account_id: i64,
    /// Changes waiting to be sent.
    pub pending: i64,
    /// A send is running.
    pub sending: bool,
    /// Why the last send stopped (`offline`, `needs_login`, `needs_scope`, ...). The changes stay.
    pub error: Option<Notice>,
    /// Reasons of the changes the last send dropped ("N changes could not be saved").
    pub dropped: Vec<String>,
}

#[derive(Default, Clone, PartialEq, Eq)]
struct Run {
    sending: bool,
    error: Option<Notice>,
    dropped: Vec<String>,
}

/// Shared state of the sender: one lock per account (two sends of one account never overlap) and
/// what the last send of each account did. Registered with `app.manage(...)` in `lib.rs`.
#[derive(Default)]
pub struct Outbox {
    locks: AccountLocks,
    runs: Mutex<HashMap<i64, Run>>,
}

impl Outbox {
    fn run(&self, account_id: i64) -> Run {
        let runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        runs.get(&account_id).cloned().unwrap_or_default()
    }

    /// Changes the account's run info. Returns whether it changed.
    fn update(&self, account_id: i64, change: impl FnOnce(&mut Run)) -> bool {
        let mut runs = self.runs.lock().unwrap_or_else(|e| e.into_inner());
        let run = runs.entry(account_id).or_default();
        let before = run.clone();
        change(run);
        *run != before
    }
}

async fn status(db: &Db, outbox: &Outbox, account_id: i64) -> OutboxStatus {
    let pending = db
        .run(move |c| db::count_pending(c, Some(account_id)))
        .await
        .unwrap_or(0);
    let run = outbox.run(account_id);
    OutboxStatus {
        account_id,
        pending,
        sending: run.sending,
        error: run.error,
        dropped: run.dropped,
    }
}

async fn publish(app: &tauri::AppHandle, db: &Db, outbox: &Outbox, account_id: i64) {
    let _ = app.emit("gmail-outbox", status(db, outbox, account_id).await);
}

/// Sends the account's waiting changes now. Does nothing if none is ready (with [`Hold::Respect`]
/// a change younger than [`UNDO_HOLD`] is not), or if a send for the account is already running.
/// Emits `gmail-outbox` when the status changes. Returns the status afterwards.
pub async fn send_account(
    app: &tauri::AppHandle,
    db: &Db,
    sessions: &Sessions,
    outbox: &Outbox,
    account_id: i64,
    hold: Hold,
) -> OutboxStatus {
    let Ok(_one_at_a_time) = outbox.locks.try_lock(account_id) else {
        return status(db, outbox, account_id).await;
    };
    let ready_before = ready_before_ms(now_ms(), hold);
    let waiting = db
        .run(move |c| db::count_pending_ready(c, account_id, ready_before))
        .await
        .unwrap_or(0);
    if waiting == 0 {
        // Nothing to send. Publish anyway: an action that cancelled a waiting change (star, then
        // unstar) changed the count, and the UI learns it from this event.
        outbox.update(account_id, |r| r.error = None);
        publish(app, db, outbox, account_id).await;
        return status(db, outbox, account_id).await;
    }
    outbox.update(account_id, |r| {
        r.sending = true;
        r.dropped.clear();
    });
    publish(app, db, outbox, account_id).await;

    let result = run_send(app, db, sessions, account_id, ready_before).await;
    let (error, dropped) = match result {
        Ok(report) => {
            info!(
                "account {account_id}: outbox sent {}, gone {}, failed {}, dropped {}",
                report.sent,
                report.gone,
                report.failed,
                report.dropped.len()
            );
            let dropped = report.dropped.into_iter().map(|d| d.reason).collect();
            (report.error, dropped)
        }
        Err(e) => (Some(e), Vec::new()),
    };
    let notice = error.as_ref().map(Notice::from);
    if let Some(e) = &error {
        info!("account {account_id}: outbox stopped ({}): {e}", e.kind());
    }
    outbox.update(account_id, |r| {
        r.sending = false;
        r.error = notice;
        r.dropped = dropped;
    });
    publish(app, db, outbox, account_id).await;
    status(db, outbox, account_id).await
}

/// Opens the account's session and sends. `NeedsLogin` and `NeedsScope` mark the account as
/// needing a new sign-in, which is what the existing "Sign in again" button renews (ADR-038).
async fn run_send(
    app: &tauri::AppHandle,
    db: &Db,
    sessions: &Sessions,
    account_id: i64,
    ready_before_ms: i64,
) -> Result<SendReport, Error> {
    let account = require_account(db, account_id).await?;
    let flagged = db
        .run(move |c| db::get_state(c, account_id, key::NEEDS_LOGIN))
        .await?;
    if flagged.as_deref() == Some("1") {
        return Err(Error::NeedsLogin); // no network call needed to know
    }
    let api = match open_session(app, sessions, &account).await {
        Ok(api) => api,
        Err(e) => {
            if matches!(e, Error::NeedsLogin) {
                mark_needs_login(db, sessions, account_id).await;
            }
            return Err(e);
        }
    };
    let report = send_pending(db, &api, account_id, ready_before_ms).await;
    if matches!(report.error, Some(Error::NeedsLogin | Error::NeedsScope)) {
        mark_needs_login(db, sessions, account_id).await;
    }
    Ok(report)
}

/// Starts a send for the account in the background, for triggers that do not wait for it. It
/// honors the undo hold: changes younger than [`UNDO_HOLD`] stay.
pub fn send_in_background(app: &tauri::AppHandle, account_id: i64) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let (db, sessions, outbox) = (
            app.state::<Db>(),
            app.state::<Sessions>(),
            app.state::<Outbox>(),
        );
        send_account(&app, &db, &sessions, &outbox, account_id, Hold::Respect).await;
    });
}

/// Schedules the send that follows an action: it runs once the action is older than
/// [`UNDO_HOLD`]. Several actions schedule several sends. One that finds nothing old enough does
/// nothing, and one that finds a send running is skipped; the timer catches anything missed.
pub fn send_after_hold(app: &tauri::AppHandle, account_id: i64) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(UNDO_HOLD + HOLD_MARGIN).await;
        let (db, sessions, outbox) = (
            app.state::<Db>(),
            app.state::<Sessions>(),
            app.state::<Outbox>(),
        );
        send_account(&app, &db, &sessions, &outbox, account_id, Hold::Respect).await;
    });
}

/// Sends for every account that has changes ready to send (older than the undo hold). Returns
/// (some account had ready changes, some send stopped with an error).
async fn send_all(app: &tauri::AppHandle) -> (bool, bool) {
    let (db, sessions, outbox) = (
        app.state::<Db>(),
        app.state::<Sessions>(),
        app.state::<Outbox>(),
    );
    let Ok(accounts) = db.run(|c| db::list_accounts(c)).await else {
        return (false, false);
    };
    let ready_before = ready_before_ms(now_ms(), Hold::Respect);
    let mut waiting = Vec::new();
    for account in accounts {
        let id = account.id;
        if db
            .run(move |c| db::count_pending_ready(c, id, ready_before))
            .await
            .unwrap_or(0)
            > 0
        {
            waiting.push(id);
        }
    }
    let results = futures_util::future::join_all(
        waiting
            .iter()
            .map(|id| send_account(app, &db, &sessions, &outbox, *id, Hold::Respect)),
    )
    .await;
    (
        !waiting.is_empty(),
        results.iter().any(|s| s.error.is_some()),
    )
}

/// Time to wait before the timer's next round.
fn timer_interval(failed_rounds: u32) -> Duration {
    if failed_rounds >= SLOW_AFTER_ROUNDS {
        TIMER_SLOW
    } else {
        TIMER_FAST
    }
}

/// Runs at app start: sends what an earlier run left, then keeps trying on a timer. A round does
/// nothing when no change waits.
pub fn start(app: &tauri::AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut failed_rounds = 0u32;
        let (attempted, errored) = send_all(&app).await;
        if attempted && errored {
            failed_rounds += 1;
        }
        loop {
            tokio::time::sleep(timer_interval(failed_rounds)).await;
            let (attempted, errored) = send_all(&app).await;
            failed_rounds = if attempted && errored {
                failed_rounds.saturating_add(1)
            } else {
                0
            };
        }
    });
}

/// The outbox of every account: how many changes wait, and what the last send did. Reads SQLite
/// and memory only, so it works offline.
#[tauri::command]
pub async fn outbox_status(
    db: State<'_, Db>,
    outbox: State<'_, Outbox>,
) -> Result<Vec<OutboxStatus>, Error> {
    let accounts = db.run(|c| db::list_accounts(c)).await?;
    let mut all = Vec::with_capacity(accounts.len());
    for account in accounts {
        all.push(status(&db, &outbox, account.id).await);
    }
    Ok(all)
}

/// Sends the waiting changes of these accounts now ("Send now", and the UI saying the network is
/// back). Waits for the sends to finish and returns each account's status. A failure is in the
/// status, not an error. With `skip_hold` (Send now) changes still in the undo hold go too;
/// without it (the network is back) they stay until they are older than [`UNDO_HOLD`].
#[tauri::command]
pub async fn outbox_send_now(
    app: tauri::AppHandle,
    db: State<'_, Db>,
    sessions: State<'_, Sessions>,
    outbox: State<'_, Outbox>,
    account_ids: Vec<i64>,
    skip_hold: bool,
) -> Result<Vec<OutboxStatus>, Error> {
    let hold = if skip_hold { Hold::Skip } else { Hold::Respect };
    let mut ids = account_ids;
    ids.sort_unstable();
    ids.dedup();
    let sends = ids
        .iter()
        .map(|id| send_account(&app, &db, &sessions, &outbox, *id, hold));
    Ok(futures_util::future::join_all(sends).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{NewLabel, NewMessage};
    use crate::gmail::{folder::Folder, test_support as mock};

    // ---- plan_sends -------------------------------------------------------------------------

    fn row(remote_id: &str, add: &[&str], remove: &[&str]) -> PendingAction {
        PendingAction {
            account_id: 1,
            remote_id: remote_id.into(),
            change: LabelChange {
                add: add.iter().map(|s| s.to_string()).collect(),
                remove: remove.iter().map(|s| s.to_string()).collect(),
            },
            seq: 1,
            created_at: 0,
            attempts: 0,
            last_error: None,
            updated_at_ms: 0,
        }
    }

    fn rows(n: usize, add: &[&str], remove: &[&str]) -> Vec<PendingAction> {
        (0..n).map(|i| row(&format!("m{i}"), add, remove)).collect()
    }

    fn kinds(plan: &[Dispatch]) -> (usize, usize) {
        let singles = plan
            .iter()
            .filter(|d| matches!(d, Dispatch::Single { .. }))
            .count();
        (singles, plan.len() - singles)
    }

    #[test]
    fn a_lone_row_is_one_single_call() {
        let plan = plan_sends(&[row("m1", &[], &["INBOX"])]);
        assert_eq!(kinds(&plan), (1, 0));
    }

    #[test]
    fn fewer_than_ten_identical_changes_go_one_by_one() {
        let plan = plan_sends(&rows(9, &[], &["INBOX"]));
        assert_eq!(kinds(&plan), (9, 0));
    }

    #[test]
    fn ten_identical_changes_go_in_one_batch() {
        let plan = plan_sends(&rows(10, &[], &["INBOX"]));
        assert_eq!(kinds(&plan), (0, 1));
        let Dispatch::Batch { items, change } = &plan[0] else {
            panic!("not a batch")
        };
        assert_eq!(items.len(), 10);
        assert_eq!(change.remove, ["INBOX"]);
    }

    #[test]
    fn twenty_five_archives_are_one_batch() {
        let plan = plan_sends(&rows(25, &[], &["INBOX"]));
        assert_eq!(kinds(&plan), (0, 1));
    }

    #[test]
    fn different_changes_never_share_a_batch() {
        let mut all = rows(3, &[], &["INBOX"]);
        all.extend((0..2).map(|i| row(&format!("s{i}"), &["STARRED"], &[])));
        all.push(row("r", &[], &["UNREAD"]));
        let plan = plan_sends(&all);
        assert_eq!(
            kinds(&plan),
            (6, 0),
            "3 archives, 2 stars and 1 read: 6 single calls"
        );
    }

    #[test]
    fn a_big_group_is_split_into_chunks_and_a_small_leftover_goes_single() {
        let plan = plan_sends(&rows(1003, &[], &["INBOX"]));
        let sizes: Vec<usize> = plan
            .iter()
            .map(|d| match d {
                Dispatch::Batch { items, .. } => items.len(),
                Dispatch::Single { .. } => 1,
            })
            .collect();
        assert_eq!(sizes, [500, 500, 1, 1, 1]);
        let plan = plan_sends(&rows(510, &[], &["INBOX"]));
        assert_eq!(kinds(&plan), (0, 2), "a leftover of 10 is a batch too");
    }

    #[test]
    fn trash_and_spam_changes_are_batched_like_any_other_since_real_gmail_accepted_them() {
        for (add, remove) in [
            (&["TRASH"][..], &["INBOX"][..]),
            (&[], &["TRASH"]),
            (&["SPAM"], &["INBOX"]),
            (&["INBOX"], &["SPAM"]),
        ] {
            assert_eq!(kinds(&plan_sends(&rows(20, add, remove))), (0, 1));
        }
        // Still only from 10 identical changes.
        assert_eq!(kinds(&plan_sends(&rows(9, &["TRASH"], &["INBOX"]))), (9, 0));
    }

    #[test]
    fn every_row_is_in_exactly_one_dispatch_with_its_seq() {
        let mut all = rows(12, &[], &["INBOX"]);
        all.extend(rows(3, &["STARRED"], &[]).into_iter().map(|mut r| {
            r.remote_id = format!("star-{}", r.remote_id);
            r.seq = 7;
            r
        }));
        let plan = plan_sends(&all);
        let mut seen: Vec<(String, i64)> = Vec::new();
        for d in &plan {
            match d {
                Dispatch::Single { item, .. } => seen.push((item.remote_id.clone(), item.seq)),
                Dispatch::Batch { items, .. } => {
                    seen.extend(items.iter().map(|i| (i.remote_id.clone(), i.seq)))
                }
            }
        }
        seen.sort();
        let mut expected: Vec<(String, i64)> =
            all.iter().map(|r| (r.remote_id.clone(), r.seq)).collect();
        expected.sort();
        assert_eq!(seen, expected);
    }

    #[test]
    fn the_batch_limits_fit_gmails() {
        assert_eq!(BATCH_MIN, 10);
        assert_eq!(BATCH_CHUNK, 500);
    }

    #[test]
    fn the_timer_slows_down_after_five_failed_rounds() {
        assert_eq!(timer_interval(0), Duration::from_secs(60));
        assert_eq!(timer_interval(4), Duration::from_secs(60));
        assert_eq!(timer_interval(5), Duration::from_secs(300));
        assert_eq!(timer_interval(500), Duration::from_secs(300));
    }

    // ---- sending, against the fake Gmail ----------------------------------------------------

    /// `ready_before_ms` that lets every row through, held or not.
    const EVERYTHING: i64 = i64::MAX;

    const LABELS: [&str; 5] = ["INBOX", "STARRED", "UNREAD", "TRASH", "SPAM"];

    fn label(id: &str) -> NewLabel {
        NewLabel {
            remote_id: id.into(),
            name: id.into(),
            role: None,
        }
    }

    fn stored(id: &str, labels: &[&str]) -> NewMessage {
        let mut m = mock::stored_message(id);
        m.is_read = !labels.contains(&"UNREAD");
        m.is_starred = labels.contains(&"STARRED");
        m.label_ids = labels.iter().map(|s| s.to_string()).collect();
        m
    }

    /// A database with an account, its labels and `n` Inbox messages `m0`, `m1`, ...
    async fn inbox_of(n: usize) -> (Db, i64) {
        let db = Db::open_in_memory();
        let account = db
            .run(move |c| {
                let account = db::upsert_account(c, "gmail", "me@example.com")?;
                db::sync_labels(c, account, &LABELS.map(label))?;
                let messages: Vec<NewMessage> = (0..n)
                    .map(|i| stored(&format!("m{i}"), &["INBOX"]))
                    .collect();
                db::upsert_messages(c, account, &messages)?;
                Ok(account)
            })
            .await
            .unwrap();
        (db, account)
    }

    async fn act(
        db: &Db,
        remote_id: &str,
        add: &'static [&'static str],
        remove: &'static [&'static str],
    ) {
        act_at(db, remote_id, add, remove, 1000).await;
    }

    /// Like [`act`], with the time of the action in milliseconds.
    async fn act_at(
        db: &Db,
        remote_id: &str,
        add: &'static [&'static str],
        remove: &'static [&'static str],
        now_ms: i64,
    ) {
        let remote_id = remote_id.to_string();
        db.run(move |c| {
            let id: i64 = c.query_row(
                "SELECT id FROM messages WHERE remote_id = ?1",
                [&remote_id],
                |r| r.get(0),
            )?;
            db::enqueue_action(c, id, add, remove, now_ms).map(|_| ())
        })
        .await
        .unwrap();
    }

    async fn waiting(db: &Db, account: i64) -> Vec<PendingAction> {
        db.run(move |c| db::pending_for_account(c, account))
            .await
            .unwrap()
    }

    async fn labels_of(db: &Db, account: i64, remote_id: &'static str) -> Option<Vec<String>> {
        db.run(move |c| db::message_label_ids(c, account, remote_id))
            .await
            .unwrap()
    }

    fn ok_labels(labels: &str) -> (u16, String) {
        (200, format!(r#"{{"id":"x","labelIds":{labels}}}"#))
    }

    #[tokio::test]
    async fn an_archive_is_one_modify_and_the_row_is_gone() {
        let server = mock::serve(|_| ok_labels("[]")).await;
        let (db, account) = inbox_of(1).await;
        act(&db, "m0", &[], &["INBOX"]).await;

        let report = send_pending(&db, &mock::api(&server), account, EVERYTHING).await;

        assert_eq!((report.sent, report.failed), (1, 0));
        assert!(report.error.is_none());
        assert!(waiting(&db, account).await.is_empty());
        let calls = server.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, "POST");
        assert!(
            calls[0].target.starts_with("/messages/m0/modify"),
            "{calls:?}"
        );
        assert_eq!(
            calls[0].body,
            serde_json::json!({"addLabelIds": [], "removeLabelIds": ["INBOX"]})
        );
    }

    // ---- the undo hold ----------------------------------------------------------------------

    #[test]
    fn the_hold_is_five_seconds_and_send_now_skips_it() {
        assert_eq!(UNDO_HOLD, Duration::from_secs(5));
        assert_eq!(ready_before_ms(20_000, Hold::Respect), 15_000);
        assert_eq!(ready_before_ms(20_000, Hold::Skip), i64::MAX);
        assert_eq!(ready_before_ms(i64::MIN, Hold::Respect), i64::MIN);
    }

    #[tokio::test]
    async fn nothing_is_sent_inside_the_hold() {
        let server = mock::serve(|_| ok_labels("[]")).await;
        let (db, account) = inbox_of(1).await;
        act_at(&db, "m0", &[], &["INBOX"], 10_000).await;

        // Four seconds after the action: still held.
        let ready = ready_before_ms(14_000, Hold::Respect);
        let report = send_pending(&db, &mock::api(&server), account, ready).await;

        assert_eq!((report.sent, report.failed), (0, 0));
        assert!(report.error.is_none());
        assert!(server.calls.lock().unwrap().is_empty(), "no call to Gmail");
        let rows = waiting(&db, account).await;
        assert_eq!(rows.len(), 1, "the change waits");
        assert_eq!(rows[0].attempts, 0);
    }

    #[tokio::test]
    async fn a_change_is_sent_in_one_batch_once_the_hold_has_passed() {
        let server = mock::serve(|_| (200, String::new())).await;
        let (db, account) = inbox_of(12).await;
        for i in 0..12 {
            act_at(&db, &format!("m{i}"), &[], &["INBOX"], 10_000 + i).await;
        }

        // Inside the hold: nothing. Just after it: all twelve, in one call.
        let held = ready_before_ms(14_999, Hold::Respect);
        send_pending(&db, &mock::api(&server), account, held).await;
        assert!(server.calls.lock().unwrap().is_empty());

        let after = ready_before_ms(15_011, Hold::Respect);
        let report = send_pending(&db, &mock::api(&server), account, after).await;

        assert_eq!(report.sent, 12);
        let calls = server.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1, "one batch, not 12 calls");
        assert_eq!(calls[0].target, "/messages/batchModify");
        assert!(waiting(&db, account).await.is_empty());
    }

    #[tokio::test]
    async fn only_the_changes_past_the_hold_are_sent() {
        let server = mock::serve(|_| ok_labels("[]")).await;
        let (db, account) = inbox_of(2).await;
        act_at(&db, "m0", &[], &["INBOX"], 1_000).await;
        act_at(&db, "m1", &[], &["INBOX"], 9_000).await;

        let ready = ready_before_ms(10_000, Hold::Respect);
        let report = send_pending(&db, &mock::api(&server), account, ready).await;

        assert_eq!(report.sent, 1);
        let calls = server.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].target.starts_with("/messages/m0/modify"));
        let rows = waiting(&db, account).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].remote_id, "m1");
    }

    #[tokio::test]
    async fn send_now_sends_a_held_change() {
        let server = mock::serve(|_| ok_labels("[]")).await;
        let (db, account) = inbox_of(1).await;
        act_at(&db, "m0", &[], &["INBOX"], 10_000).await;

        // One second after the action, but the user pressed Send now.
        let ready = ready_before_ms(11_000, Hold::Skip);
        let report = send_pending(&db, &mock::api(&server), account, ready).await;

        assert_eq!(report.sent, 1);
        assert_eq!(server.calls.lock().unwrap().len(), 1);
        assert!(waiting(&db, account).await.is_empty());
    }

    #[tokio::test]
    async fn two_actions_inside_the_hold_are_one_row_and_one_call() {
        let server = mock::serve(|_| ok_labels("[]")).await;
        let (db, account) = inbox_of(1).await;
        act_at(&db, "m0", &[], &["INBOX"], 10_000).await;
        act_at(&db, "m0", &["STARRED"], &[], 12_000).await;

        let rows = waiting(&db, account).await;
        assert_eq!(rows.len(), 1, "one row per message");
        assert_eq!(rows[0].updated_at_ms, 12_000);

        // Five seconds after the first action, only three after the second: still held.
        let early = ready_before_ms(15_000, Hold::Respect);
        send_pending(&db, &mock::api(&server), account, early).await;
        assert!(server.calls.lock().unwrap().is_empty());

        // Five seconds after the second action: one call with both changes.
        let late = ready_before_ms(17_000, Hold::Respect);
        let report = send_pending(&db, &mock::api(&server), account, late).await;
        assert_eq!(report.sent, 1);
        let calls = server.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].body,
            serde_json::json!({"addLabelIds": ["STARRED"], "removeLabelIds": ["INBOX"]})
        );
    }

    #[tokio::test]
    async fn an_undone_action_makes_no_call_to_gmail() {
        use crate::{mail, undo::UndoStore};
        let server = mock::serve(|_| ok_labels("[]")).await;
        let (db, account) = inbox_of(2).await;
        let undo = UndoStore::default();
        let ids: Vec<i64> = db
            .run(|c| {
                let mut stmt = c.prepare("SELECT id FROM messages ORDER BY id")?;
                stmt.query_map([], |r| r.get(0))?.collect()
            })
            .await
            .unwrap();

        let acted = mail::act_on_messages(&db, &undo, ids, crate::gmail::action::Action::Trash)
            .await
            .unwrap();
        mail::undo_action(&db, &undo, acted.undo.unwrap().id)
            .await
            .unwrap();
        let report = send_pending(&db, &mock::api(&server), account, EVERYTHING).await;

        assert_eq!(report.sent, 0);
        assert!(
            server.calls.lock().unwrap().is_empty(),
            "nothing was sent for an undone action"
        );
        assert!(waiting(&db, account).await.is_empty());
    }

    #[tokio::test]
    async fn an_action_undone_inside_the_hold_sends_nothing() {
        let server = mock::serve(|_| ok_labels("[]")).await;
        let (db, account) = inbox_of(1).await;
        act_at(&db, "m0", &[], &["INBOX"], 10_000).await;
        act_at(&db, "m0", &["INBOX"], &[], 11_000).await;

        let report = send_pending(&db, &mock::api(&server), account, EVERYTHING).await;

        assert_eq!(report.sent, 0);
        assert!(server.calls.lock().unwrap().is_empty());
        assert!(waiting(&db, account).await.is_empty());
    }

    #[tokio::test]
    async fn the_labels_gmail_reports_replace_the_local_ones() {
        let server = mock::serve(|_| ok_labels(r#"["STARRED"]"#)).await;
        let (db, account) = inbox_of(1).await;
        act(&db, "m0", &[], &["INBOX"]).await;

        send_pending(&db, &mock::api(&server), account, EVERYTHING).await;

        assert_eq!(
            labels_of(&db, account, "m0").await,
            Some(vec!["STARRED".to_string()])
        );
    }

    #[tokio::test]
    async fn offline_stops_keeps_every_row_and_counts_no_failure() {
        let (db, account) = inbox_of(3).await;
        for id in ["m0", "m1", "m2"] {
            act(&db, id, &[], &["INBOX"]).await;
        }
        let dead = mock::serve(|_| ok_labels("[]")).await;
        let port = {
            let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            l.local_addr().unwrap().port()
        };
        let api = mock::api(&dead).for_test(format!("http://127.0.0.1:{port}"));

        let report = send_pending(&db, &api, account, EVERYTHING).await;

        assert!(matches!(report.error, Some(Error::Offline)));
        assert_eq!(report.sent, 0);
        let rows = waiting(&db, account).await;
        assert_eq!(rows.len(), 3, "nothing is lost");
        assert!(
            rows.iter().all(|r| r.attempts == 0),
            "offline is not a failure"
        );

        // Back online: the same rows go out.
        let server = mock::serve(|_| ok_labels("[]")).await;
        let report = send_pending(&db, &mock::api(&server), account, EVERYTHING).await;
        assert_eq!(report.sent, 3);
        assert!(waiting(&db, account).await.is_empty());
    }

    #[tokio::test]
    async fn twenty_five_archived_messages_go_out_as_one_batch() {
        let server = mock::serve(|_| (200, String::new())).await;
        let (db, account) = inbox_of(25).await;
        for i in 0..25 {
            let id = format!("m{i}");
            db.run(move |c| {
                let row: i64 =
                    c.query_row("SELECT id FROM messages WHERE remote_id = ?1", [&id], |r| {
                        r.get(0)
                    })?;
                db::enqueue_action(c, row, &[], &["INBOX"], 1000).map(|_| ())
            })
            .await
            .unwrap();
        }

        let report = send_pending(&db, &mock::api(&server), account, EVERYTHING).await;

        assert_eq!(report.sent, 25);
        let calls = server.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1, "one call, not 25");
        assert_eq!(calls[0].target, "/messages/batchModify");
        assert_eq!(calls[0].body["ids"].as_array().unwrap().len(), 25);
        assert_eq!(
            calls[0].body["removeLabelIds"],
            serde_json::json!(["INBOX"])
        );
        assert!(waiting(&db, account).await.is_empty());
        assert_eq!(
            labels_of(&db, account, "m3").await,
            Some(vec![]),
            "the labels set at click time stand"
        );
    }

    #[tokio::test]
    async fn a_failed_batch_is_retried_one_by_one_and_the_bad_row_is_isolated() {
        let server = mock::serve(|t| {
            if t == "/messages/batchModify" || t.contains("/m3/") {
                (400, r#"{"error":{"message":"bad id"}}"#.into())
            } else {
                ok_labels("[]")
            }
        })
        .await;
        let (db, account) = inbox_of(12).await;
        for i in 0..12 {
            act(&db, &format!("m{i}"), &[], &["INBOX"]).await;
        }

        let report = send_pending(&db, &mock::api(&server), account, EVERYTHING).await;

        assert_eq!(report.sent, 11, "everything but the bad row");
        assert_eq!(report.failed, 1);
        let rows = waiting(&db, account).await;
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].remote_id.as_str(), rows[0].attempts), ("m3", 1));
        assert!(
            rows[0].last_error.as_deref().unwrap().contains("400"),
            "{rows:?}"
        );
    }

    #[tokio::test]
    async fn a_row_that_fails_five_times_is_dropped_and_the_message_is_fetched_again() {
        let server = mock::serve(|t| {
            if t.starts_with("/messages/m0/modify") {
                (400, r#"{"error":{"message":"no"}}"#.into())
            } else {
                // The refetch: Gmail says the message is still in the Inbox.
                (
                    200,
                    r#"{"id":"m0","threadId":"t","internalDate":"1","labelIds":["INBOX"]}"#.into(),
                )
            }
        })
        .await;
        let (db, account) = inbox_of(1).await;
        act(&db, "m0", &[], &["INBOX"]).await;
        assert_eq!(labels_of(&db, account, "m0").await, Some(vec![]));

        let api = mock::api(&server);
        let mut last = SendReport::default();
        for round in 1..=MAX_ATTEMPTS {
            last = send_pending(&db, &api, account, EVERYTHING).await;
            if round < MAX_ATTEMPTS {
                assert_eq!(last.failed, 1, "round {round}");
                assert_eq!(waiting(&db, account).await[0].attempts, round);
            }
        }

        assert_eq!(last.dropped.len(), 1);
        assert_eq!(last.dropped[0].remote_id, "m0");
        assert!(last.dropped[0].reason.contains("400"), "{:?}", last.dropped);
        assert!(waiting(&db, account).await.is_empty());
        assert_eq!(
            labels_of(&db, account, "m0").await,
            Some(vec!["INBOX".to_string()]),
            "Gmail's real labels are shown again"
        );
    }

    #[tokio::test]
    async fn a_message_gmail_no_longer_has_drops_its_row() {
        let server = mock::serve(|_| (404, "{}".into())).await;
        let (db, account) = inbox_of(2).await;
        act(&db, "m0", &[], &["INBOX"]).await;
        act(&db, "m1", &["STARRED"], &[]).await;

        let report = send_pending(&db, &mock::api(&server), account, EVERYTHING).await;

        assert_eq!((report.gone, report.sent, report.failed), (2, 0, 0));
        assert!(report.dropped.is_empty(), "not a 'could not be saved' case");
        assert!(report.error.is_none());
        assert!(waiting(&db, account).await.is_empty());
    }

    #[tokio::test]
    async fn a_read_only_token_stops_the_send_and_keeps_the_rows() {
        let body = r#"{"error":{"errors":[{"reason":"insufficientPermissions"}]}}"#;
        let server = mock::serve(move |_| (403, body.into())).await;
        let (db, account) = inbox_of(3).await;
        for id in ["m0", "m1", "m2"] {
            act(&db, id, &["STARRED"], &[]).await;
        }

        let report = send_pending(&db, &mock::api(&server), account, EVERYTHING).await;

        assert!(matches!(report.error, Some(Error::NeedsScope)));
        assert_eq!(
            server.calls.lock().unwrap().len(),
            1,
            "it stops at the first refusal"
        );
        let rows = waiting(&db, account).await;
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|r| r.attempts == 0));
        // The rows are free to be picked again after the sign-in is renewed.
        let again = db
            .run(move |c| db::claim_pending(c, account, i64::MAX))
            .await
            .unwrap();
        assert_eq!(again.len(), 3);
    }

    #[tokio::test]
    async fn a_rejected_sign_in_stops_the_send_the_same_way() {
        let server = mock::serve(|t| {
            if t == "/token" {
                (400, r#"{"error":"invalid_grant"}"#.into())
            } else {
                (401, "{}".into())
            }
        })
        .await;
        let (db, account) = inbox_of(1).await;
        act(&db, "m0", &[], &["INBOX"]).await;
        let report = send_pending(&db, &mock::api(&server), account, EVERYTHING).await;
        assert!(
            matches!(report.error, Some(Error::NeedsLogin)),
            "{:?}",
            report.error
        );
        assert_eq!(waiting(&db, account).await.len(), 1);
    }

    #[tokio::test]
    async fn a_change_made_while_it_was_sent_stays_for_the_next_send() {
        // The handler cannot reach the database, so make the second action before the send
        // finishes by acting between claim and finish with the db functions directly.
        let (db, account) = inbox_of(1).await;
        act(&db, "m0", &[], &["INBOX"]).await;
        let picked = db
            .run(move |c| db::claim_pending(c, account, i64::MAX))
            .await
            .unwrap();
        act(&db, "m0", &["STARRED"], &[]).await;

        let seq = picked[0].seq;
        let removed = db
            .run(move |c| db::finish_pending(c, account, "m0", seq, None))
            .await
            .unwrap();

        assert!(!removed);
        let server = mock::serve(|_| ok_labels(r#"["STARRED"]"#)).await;
        let report = send_pending(&db, &mock::api(&server), account, EVERYTHING).await;
        assert_eq!(report.sent, 1);
        assert!(waiting(&db, account).await.is_empty());
    }

    #[tokio::test]
    async fn two_sends_at_once_send_each_change_once() {
        let server = mock::serve(|_| ok_labels("[]")).await;
        let (db, account) = inbox_of(6).await;
        for i in 0..6 {
            act(&db, &format!("m{i}"), &["STARRED"], &[]).await;
        }
        let api = mock::api(&server);

        let (a, b) = tokio::join!(
            send_pending(&db, &api, account, EVERYTHING),
            send_pending(&db, &api, account, EVERYTHING)
        );

        assert_eq!(a.sent + b.sent, 6);
        assert_eq!(
            server.calls.lock().unwrap().len(),
            6,
            "no change was sent twice"
        );
        assert!(waiting(&db, account).await.is_empty());
    }

    #[tokio::test]
    async fn an_empty_outbox_makes_no_call() {
        let server = mock::serve(|_| ok_labels("[]")).await;
        let (db, account) = inbox_of(2).await;
        let report = send_pending(&db, &mock::api(&server), account, EVERYTHING).await;
        assert_eq!(report.sent, 0);
        assert!(server.calls.lock().unwrap().is_empty());
    }

    // Trash, untrash and what is left of a change after them.

    #[tokio::test]
    async fn trash_is_the_trash_call_alone_and_it_covers_the_inbox_removal() {
        let server = mock::serve(|_| ok_labels(r#"["TRASH"]"#)).await;
        let (db, account) = inbox_of(1).await;
        act(&db, "m0", &["TRASH"], &["INBOX"]).await;

        send_pending(&db, &mock::api(&server), account, EVERYTHING).await;

        let calls = server.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(
            calls[0].target.starts_with("/messages/m0/trash"),
            "{calls:?}"
        );
    }

    #[tokio::test]
    async fn restore_is_the_untrash_call() {
        let server = mock::serve(|_| ok_labels(r#"["INBOX"]"#)).await;
        let (db, account) = inbox_of(0).await;
        db.run(move |c| db::upsert_messages(c, account, &[stored("t1", &["TRASH"])]))
            .await
            .unwrap();
        act(&db, "t1", &[], &["TRASH"]).await;

        send_pending(&db, &mock::api(&server), account, EVERYTHING).await;

        let calls = server.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(
            calls[0].target.starts_with("/messages/t1/untrash"),
            "{calls:?}"
        );
        assert_eq!(
            labels_of(&db, account, "t1").await,
            Some(vec!["INBOX".to_string()])
        );
    }

    #[tokio::test]
    async fn the_rest_of_a_trash_change_is_one_more_modify() {
        let server = mock::serve(|t| {
            if t.contains("/trash") {
                ok_labels(r#"["TRASH","UNREAD"]"#)
            } else {
                ok_labels(r#"["TRASH","STARRED","UNREAD"]"#)
            }
        })
        .await;
        let (db, account) = inbox_of(1).await;
        act(&db, "m0", &["STARRED"], &[]).await;
        act(&db, "m0", &["TRASH"], &["INBOX"]).await;

        send_pending(&db, &mock::api(&server), account, EVERYTHING).await;

        let calls = server.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls[0].target.starts_with("/messages/m0/trash"));
        assert!(calls[1].target.starts_with("/messages/m0/modify"));
        assert_eq!(
            calls[1].body,
            serde_json::json!({"addLabelIds": ["STARRED"], "removeLabelIds": []})
        );
        assert!(waiting(&db, account).await.is_empty());
    }

    // ADR-033 after a confirmed send.

    async fn trashed_in(db: &Db, account: i64, trash_folder: Option<&'static str>) {
        if let Some(state) = trash_folder {
            db.run(move |c| {
                db::set_state(
                    c,
                    account,
                    &Folder::Label("TRASH".into()).state_key(),
                    state,
                )
            })
            .await
            .unwrap();
        }
        act(db, "m0", &["TRASH"], &["INBOX"]).await;
    }

    #[tokio::test]
    async fn a_trashed_message_leaves_the_device_unless_trash_was_synced() {
        let server = mock::serve(|_| ok_labels(r#"["TRASH"]"#)).await;
        let (db, account) = inbox_of(1).await;
        trashed_in(&db, account, None).await;
        assert!(
            labels_of(&db, account, "m0").await.is_some(),
            "kept until Gmail confirms"
        );

        send_pending(&db, &mock::api(&server), account, EVERYTHING).await;

        assert_eq!(
            labels_of(&db, account, "m0").await,
            None,
            "Trash was never requested"
        );
    }

    #[tokio::test]
    async fn a_trashed_message_stays_when_trash_was_synced_or_is_being_synced() {
        for state in ["done", "in_progress"] {
            let server = mock::serve(|_| ok_labels(r#"["TRASH"]"#)).await;
            let (db, account) = inbox_of(1).await;
            trashed_in(&db, account, Some(state)).await;

            send_pending(&db, &mock::api(&server), account, EVERYTHING).await;

            assert_eq!(
                labels_of(&db, account, "m0").await,
                Some(vec!["TRASH".to_string()]),
                "{state}"
            );
        }
    }

    #[tokio::test]
    async fn a_spam_message_follows_the_same_rule() {
        let server = mock::serve(|_| ok_labels(r#"["SPAM"]"#)).await;
        let (db, account) = inbox_of(2).await;
        act(&db, "m0", &["SPAM"], &["INBOX"]).await;
        act(&db, "m1", &["SPAM"], &["INBOX"]).await;
        db.run(move |c| {
            db::set_state(
                c,
                account,
                &Folder::Label("SPAM".into()).state_key(),
                "done",
            )
        })
        .await
        .unwrap();

        send_pending(&db, &mock::api(&server), account, EVERYTHING).await;

        assert_eq!(
            labels_of(&db, account, "m0").await,
            Some(vec!["SPAM".to_string()])
        );
    }

    #[tokio::test]
    async fn a_newer_change_keeps_the_message_even_when_it_was_trashed() {
        let server = mock::serve(|_| ok_labels("[]")).await;
        let (db, account) = inbox_of(1).await;
        act(&db, "m0", &["TRASH"], &["INBOX"]).await;
        let picked = db
            .run(move |c| db::claim_pending(c, account, i64::MAX))
            .await
            .unwrap();
        act(&db, "m0", &["STARRED"], &[]).await; // the user stars it while it is being trashed
        let api = mock::api(&server);
        let mut pass = Pass {
            db: &db,
            api: &api,
            account_id: account,
            report: SendReport::default(),
        };

        // Gmail accepts the trash. The row has a newer change, so it stays, and so does the
        // message, although Trash was never synced.
        let item = Item {
            remote_id: "m0".into(),
            seq: picked[0].seq,
        };
        pass.finished(&item, Some(vec!["TRASH".to_string()])).await;

        let labels = labels_of(&db, account, "m0")
            .await
            .expect("the message stays");
        assert!(labels.contains(&"STARRED".to_string()), "{labels:?}");
        assert_eq!(waiting(&db, account).await.len(), 1);
    }
}
