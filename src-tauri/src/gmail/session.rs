//! Shared state the commands use: one [`Api`] per account, and locks that keep two operations
//! from running on the same account at once. Registered with `app.manage(...)` in `lib.rs`.
//!
//! - [`Sessions`]: an `Api` holds the request pacing (and the slowed pace after rate limits), so
//!   it must live as long as the app, not as long as one command. Fixes KI-01.
//! - [`AccountLocks`]: a sync or sign-out takes the account's lock without waiting. A second
//!   caller gets `Error::Busy`. Fixes KI-03.
//! - [`LoginLock`]: only one browser sign-in at a time.

use super::{Error, api::Api};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

/// Locks `m`. A poisoned lock only means another thread panicked while holding it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The connected [`Api`] of each account. Never held across an `.await`.
#[derive(Default)]
pub struct Sessions(Mutex<HashMap<i64, Arc<Api>>>);

impl Sessions {
    pub fn get(&self, account_id: i64) -> Option<Arc<Api>> {
        lock(&self.0).get(&account_id).cloned()
    }

    /// Stores `api` unless a session for the account was stored meanwhile (two callers
    /// connecting at once). Returns the session that is in use afterwards.
    pub fn insert_if_absent(&self, account_id: i64, api: Arc<Api>) -> Arc<Api> {
        Arc::clone(lock(&self.0).entry(account_id).or_insert(api))
    }

    /// Replaces the session, for a fresh sign-in.
    pub fn replace(&self, account_id: i64, api: Arc<Api>) {
        lock(&self.0).insert(account_id, api);
    }

    /// Forgets the session: sign-out, or Google rejected the sign-in.
    pub fn remove(&self, account_id: i64) {
        lock(&self.0).remove(&account_id);
    }
}

/// One async lock per account.
#[derive(Default)]
pub struct AccountLocks(Mutex<HashMap<i64, Arc<AsyncMutex<()>>>>);

impl AccountLocks {
    /// Takes the account's lock, or `Error::Busy` if an operation already holds it.
    /// The lock is released when the returned guard is dropped.
    pub fn try_lock(&self, account_id: i64) -> Result<OwnedMutexGuard<()>, Error> {
        let account_lock = Arc::clone(lock(&self.0).entry(account_id).or_default());
        account_lock.try_lock_owned().map_err(|_| Error::Busy)
    }
}

/// Allows one browser sign-in at a time.
#[derive(Default)]
pub struct LoginLock(AsyncMutex<()>);

impl LoginLock {
    pub fn try_lock(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, Error> {
        self.0.try_lock().map_err(|_| Error::Busy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gmail::test_support as mock;

    #[tokio::test]
    async fn a_busy_account_refuses_a_second_operation_but_others_are_free() {
        let locks = AccountLocks::default();
        let first = locks.try_lock(1).unwrap();
        assert!(matches!(locks.try_lock(1), Err(Error::Busy)));
        assert!(locks.try_lock(2).is_ok(), "another account is independent");
        drop(first);
        assert!(
            locks.try_lock(1).is_ok(),
            "released when the guard is dropped"
        );
    }

    #[tokio::test]
    async fn only_one_sign_in_runs_at_a_time() {
        let login = LoginLock::default();
        let first = login.try_lock().unwrap();
        assert!(matches!(login.try_lock(), Err(Error::Busy)));
        drop(first);
        assert!(login.try_lock().is_ok());
    }

    #[tokio::test]
    async fn a_session_keeps_its_slowed_pace_across_lookups() {
        let server = mock::serve(|_| (200, "{}".into())).await;
        let sessions = Sessions::default();
        let api = sessions.insert_if_absent(1, Arc::new(mock::api(&server)));
        assert!(
            api.slow_down_for_test().is_some(),
            "the first rate limit slows the pace"
        );

        // A later command gets the same Api, so the pace is still slow.
        let again = sessions.get(1).unwrap();
        assert!(Arc::ptr_eq(&api, &again));
        assert!(
            again.slow_down_for_test().is_none(),
            "no second slow-down inside the cooldown: the pacing state was kept"
        );

        // A second insert does not replace the session in use.
        let other = sessions.insert_if_absent(1, Arc::new(mock::api(&server)));
        assert!(Arc::ptr_eq(&api, &other));

        sessions.remove(1);
        assert!(sessions.get(1).is_none());
    }
}
