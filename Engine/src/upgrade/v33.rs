//! Format 32 → 33: Abyssal identity marker (`~/.atoryn/abyssal/`).
//!
//! Ensures the home carries `.atoryn-abyssal-owner.json` and, if `abyssal.db`
//! exists with an unset SQLite `application_id`, stamps it as Abyssal.
use super::Plan;
use crate::Result;
use std::path::Path;

pub(super) fn apply(store: &Path, settings: &Path, _backup: &Path, _plan: &mut Plan) -> Result<()> {
    let legacy_cfg = settings.join(crate::store::identity::LEGACY_CONFIG_FILE);
    let active_cfg = settings.join(crate::store::identity::CONFIG_FILE);
    if legacy_cfg.is_file() && !active_cfg.exists() {
        let bytes = std::fs::read(&legacy_cfg)?;
        crate::settings::secrets::atomic_write(&active_cfg, &bytes)?;
    }
    let db_path = store.join(crate::store::identity::DB_FILE);
    if db_path.is_file() {
        if let Ok(conn) = rusqlite::Connection::open(&db_path) {
            crate::store::identity::verify_sqlite_app_id(&conn)?;
        }
    }
    crate::store::identity::ensure_owner_marker(store, crate::VERSION)
}
