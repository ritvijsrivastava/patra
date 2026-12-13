mod db;
// `excerpt` and `search_query` are used from step 5 of the Phase 4 plan (the search command);
// until then only the tests call them.
#[cfg_attr(not(test), allow(dead_code))]
mod excerpt;
mod gmail;
mod links;
mod mail;
mod sanitize;
mod sanitize_css;
#[cfg_attr(not(test), allow(dead_code))]
mod search_query;
mod text;

use tauri::Manager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(
            tauri_plugin_log::Builder::new()
                .level(log::LevelFilter::Info)
                .build(),
        )
        .setup(|app| {
            // A missing keystore is reported when the user tries to sign in, not at startup.
            if let Err(e) = gmail::secrets::init() {
                log::warn!("{e}");
            }

            let dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&dir)?;
            let db = db::Db::open(&dir.join("patra.db"))?;
            log::info!("database ready in {}", dir.display());

            app.manage(db);
            // Shared by all commands: one Gmail session and one lock per account.
            app.manage(gmail::session::Sessions::default());
            app.manage(gmail::session::AccountLocks::default());
            app.manage(gmail::session::LoginLock::default());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            gmail::accounts_list,
            gmail::gmail_refresh,
            gmail::gmail_login,
            gmail::gmail_sync,
            gmail::gmail_logout,
            mail::messages_list,
            mail::message_get,
            links::open_link
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
