//! Refresh-token storage in the OS keystore (Linux: Secret Service, e.g. KWallet).
//! One entry per account, keyed `gmail:<account_id>`.

use super::Error;
use serde::{Deserialize, Serialize};

const SERVICE: &str = "dev.patra.app";

#[derive(Serialize, Deserialize)]
pub struct Stored {
    pub email: String,
    pub refresh_token: String,
}

#[cfg(target_os = "linux")]
pub fn init() -> Result<(), Error> {
    let store = dbus_secret_service_keyring_store::Store::new()
        .map_err(|e| Error::Other(format!("cannot open the Secret Service keystore: {e}")))?;
    keyring_core::set_default_store(store);
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn init() -> Result<(), Error> {
    Err(Error::Other(
        "secure token storage is not implemented on this platform yet".into(),
    ))
}

fn entry(account_id: i64) -> Result<keyring_core::Entry, Error> {
    keyring_core::Entry::new(SERVICE, &format!("gmail:{account_id}")).map_err(keystore)
}

fn keystore(e: keyring_core::Error) -> Error {
    Error::Other(format!("keystore: {e}"))
}

pub fn load(account_id: i64) -> Result<Option<Stored>, Error> {
    match entry(account_id)?.get_password() {
        Ok(json) => serde_json::from_str(&json)
            .map(Some)
            .map_err(|e| Error::Other(format!("stored credentials are corrupt: {e}"))),
        Err(keyring_core::Error::NoEntry) => Ok(None),
        Err(e) => Err(keystore(e)),
    }
}

pub fn save(account_id: i64, stored: &Stored) -> Result<(), Error> {
    let json = serde_json::to_string(stored).map_err(|e| Error::Other(e.to_string()))?;
    entry(account_id)?.set_password(&json).map_err(keystore)
}

pub fn clear(account_id: i64) -> Result<(), Error> {
    match entry(account_id)?.delete_credential() {
        Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
        Err(e) => Err(keystore(e)),
    }
}
