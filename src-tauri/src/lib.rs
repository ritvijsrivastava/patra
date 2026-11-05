mod gmail;

use rusqlite::Connection;

/// Phase 0 spike: prove bundled SQLite + FTS5 works on this platform.
#[tauri::command]
fn fts_check() -> Result<String, String> {
    let run = || -> rusqlite::Result<String> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE VIRTUAL TABLE mail USING fts5(subject, body, tokenize='unicode61 remove_diacritics 2', prefix='2 3');
             INSERT INTO mail VALUES ('Welcome to Patra', 'Local-first email with fast search');
             INSERT INTO mail VALUES ('Café menu', 'Crème brûlée is back');
             INSERT INTO mail VALUES ('Invoice 42', 'Your invoice is attached');",
        )?;
        let version: String = db.query_row("SELECT sqlite_version()", [], |r| r.get(0))?;
        let mut stmt = db.prepare("SELECT subject FROM mail WHERE mail MATCH ?1 ORDER BY rank")?;
        let hits: Vec<String> = stmt
            .query_map(["cafe*"], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(format!(
            "SQLite {version} | platform {} | search \"cafe*\" -> {hits:?}",
            std::env::consts::OS
        ))
    };
    run().map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .setup(|_app| {
            // A missing keystore is reported when the user tries to sign in, not at startup.
            if let Err(e) = gmail::secrets::init() {
                eprintln!("patra: {e}");
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            fts_check,
            gmail::gmail_status,
            gmail::gmail_login,
            gmail::gmail_logout
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    #[test]
    fn fts_check_finds_accented_word_without_accent() {
        let out = super::fts_check().unwrap();
        assert!(out.contains("Café menu"), "{out}");
    }
}
