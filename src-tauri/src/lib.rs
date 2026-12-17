mod db;
mod downloads;
mod excerpt;
mod gmail;
mod links;
mod mail;
mod sanitize;
mod sanitize_css;
mod search_query;
mod text;
mod undo;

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

            // A sender that died (app closed mid-send) left its changes marked as being sent.
            tauri::async_runtime::block_on(db.run(|c| db::release_all_pending(c)))?;

            app.manage(db);
            // Shared by all commands: one Gmail session and one lock per account.
            app.manage(gmail::session::Sessions::default());
            app.manage(gmail::session::AccountLocks::default());
            app.manage(gmail::session::LoginLock::default());
            app.manage(gmail::outbox::Outbox::default());
            // The undo tokens of recent actions: in memory, valid for the 5-second hold.
            app.manage(undo::UndoStore::default());
            // Sends what an earlier run left, then retries on a timer while changes wait.
            gmail::outbox::start(app.handle());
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
            mail::messages_search,
            mail::messages_act,
            mail::message_undo,
            mail::messages_starred,
            gmail::outbox::outbox_status,
            gmail::outbox::outbox_send_now,
            gmail::attachments::attachment_save,
            gmail::attachments::attachments_save_all,
            links::open_link,
            links::show_folder
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
