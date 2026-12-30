//! Abyssal data-home identity, collision protection, and legacy Rune read/migration.
//!
//! Every Abyssal home lives under a vendor-namespaced root by default:
//! - Unix (Linux/macOS): `$HOME/.atoryn/abyssal/`
//! - Windows: `%LOCALAPPDATA%\Atoryn\Abyssal\`
//!
//! Each home carries `.atoryn-abyssal-owner.json` and stamps `abyssal.db` with
//! SQLite `PRAGMA application_id = 0x41425953` (`"ABYS"`) so unrelated software
//! can never overwrite or be overwritten by Abyssal.
//!
//! Legacy Rune (`~/.rune/` or `$RUNE_HOME`) is treated strictly as read-only
//! unless the user explicitly runs migration (`abyss -migrate`, also offered
//! interactively by `install.sh` / `install.ps1`). Nothing is silently copied
//! or deleted during normal runs.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, UNIX_EPOCH};

use rand::RngCore;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

pub const OWNER_MARKER_FILE: &str = ".atoryn-abyssal-owner.json";
pub const DISMISSED_MARKER_FILE: &str = ".legacy-migration-dismissed";
pub const STAGING_JOURNAL_FILE: &str = "migration-state.json";
pub const VENDOR: &str = "com.atoryn.studio";
pub const PRODUCT: &str = "abyssal";
pub const LEGACY_PRODUCT: &str = "rune";
pub const HOME_SCHEMA: &str = "abyssal-home-v1";

/// SQLite `PRAGMA application_id` for `abyssal.db` (`"ABYS"`).
pub const APP_DB_ID: i32 = 0x4142_5953;

pub const DB_FILE: &str = "abyssal.db";
pub const CONFIG_FILE: &str = "abyssal.toml";
pub const PROJECT_DIR: &str = ".abyssal";

pub const LEGACY_DB_FILE: &str = "rune.db";
pub const LEGACY_CONFIG_FILE: &str = "rune.toml";
pub const LEGACY_PROJECT_DIR: &str = ".rune";

const KNOWN_ABYSSAL_ENTRIES: &[&str] = &[
    OWNER_MARKER_FILE,
    DISMISSED_MARKER_FILE,
    DB_FILE,
    CONFIG_FILE,
    "version.json",
    "master.key",
    "secrets.vault",
    "secrets.lock",
    "projects",
    "sessions",
    "run",
    "backups",
    "browser-profiles",
    "drafts.json",
    "skills",
    "memory",
    "objects",
    "scratch",
    "Capabilities",
    "notices",
    "sandbox",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerMarker {
    pub vendor: String,
    pub product: String,
    #[serde(default)]
    pub legacy_product: Option<String>,
    pub schema: String,
    pub created_by: String,
    pub home_id: String,
}

impl OwnerMarker {
    pub fn new(created_by: &str) -> Self {
        Self {
            vendor: VENDOR.to_string(),
            product: PRODUCT.to_string(),
            legacy_product: Some(LEGACY_PRODUCT.to_string()),
            schema: HOME_SCHEMA.to_string(),
            created_by: created_by.to_string(),
            home_id: new_uuid_v4(),
        }
    }

    pub fn is_abyssal(&self) -> bool {
        self.vendor == VENDOR && self.product == PRODUCT
    }
}

fn new_uuid_v4() -> String {
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Read a user-facing environment variable where the new `ABYSSAL_*` name
/// always takes precedence over the legacy `RUNE_*` alias.
pub fn user_env(primary: &str, legacy_alias: &str) -> Option<OsString> {
    std::env::var_os(primary)
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os(legacy_alias).filter(|v| !v.is_empty()))
}

/// Default vendor-namespaced Abyssal home for this OS.
pub fn default_abyssal_home() -> Option<PathBuf> {
    if crate::platform::OS == crate::platform::Os::Windows {
        crate::platform::app_data_dir()
            .map(|d| d.join("Atoryn").join("Abyssal"))
            .or_else(|| crate::platform::home_dir().map(|h| h.join(".atoryn").join("abyssal")))
    } else {
        crate::platform::home_dir().map(|h| h.join(".atoryn").join("abyssal"))
    }
}

/// Default per-user notices directory for this OS.
pub fn notices_dir() -> Option<PathBuf> {
    if crate::platform::OS == crate::platform::Os::Windows {
        default_abyssal_home().map(|h| h.join("notices"))
    } else {
        crate::platform::app_data_dir().map(|d| d.join("atoryn").join("abyssal"))
    }
}

/// Default legacy Rune home (`$RUNE_HOME` when set, else `~/.rune`).
pub fn legacy_rune_home() -> Option<PathBuf> {
    if let Some(val) = std::env::var_os("RUNE_HOME").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(val);
        let abs = if p.is_absolute() {
            p
        } else {
            std::env::current_dir().ok()?.join(p)
        };
        return Some(crate::jail::canonical_spelling(&abs));
    }
    crate::platform::home_dir().map(|h| crate::jail::canonical_spelling(&h.join(".rune")))
}

/// Read `.atoryn-abyssal-owner.json` if present and valid JSON.
pub fn read_owner_marker(home: &Path) -> Result<Option<OwnerMarker>> {
    let path = home.join(OWNER_MARKER_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let marker: OwnerMarker = serde_json::from_slice(&bytes)
        .map_err(|e| Error::invalid(format!("{}: {e}", path.display())))?;
    Ok(Some(marker))
}

/// Ensure `.atoryn-abyssal-owner.json` exists and matches Abyssal's identity.
/// Refuses to overwrite a foreign marker file.
pub fn ensure_owner_marker(home: &Path, created_by: &str) -> Result<()> {
    if let Some(existing) = read_owner_marker(home)? {
        if existing.is_abyssal() {
            return Ok(());
        }
        return Err(Error::invalid(format!(
            "refusing to write to `{}`: owner marker belongs to `{}/{}`",
            home.display(),
            existing.vendor,
            existing.product
        )));
    }
    std::fs::create_dir_all(home)?;
    let marker = OwnerMarker::new(created_by);
    let bytes = serde_json::to_vec_pretty(&marker)
        .map_err(|e| Error::invalid(format!("serialize owner marker: {e}")))?;
    let target = home.join(OWNER_MARKER_FILE);
    let tmp = home.join(format!("{OWNER_MARKER_FILE}.{}.tmp", std::process::id()));
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(&bytes)?;
    f.write_all(b"\n")?;
    f.sync_all()?;
    drop(f);
    crate::platform::replace(&tmp, &target)?;
    let _ = crate::platform::sync_dir(home);
    Ok(())
}

/// Returns true when `dir` exists, is non-empty, and carries neither Abyssal's
/// owner marker nor recognizable Abyssal layout files.
pub fn is_foreign_dir(dir: &Path) -> bool {
    if !dir.exists() {
        return false;
    }
    if !dir.is_dir() {
        return true;
    }
    if let Ok(Some(marker)) = read_owner_marker(dir) {
        return !marker.is_abyssal();
    }
    if dir.join(OWNER_MARKER_FILE).exists() {
        // Exists but failed to parse as our marker — treat as foreign.
        return true;
    }
    let mut entries = match std::fs::read_dir(dir) {
        Ok(it) => it,
        Err(_) => return false,
    };
    let mut saw_any = false;
    for entry in entries.by_ref().flatten() {
        saw_any = true;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if KNOWN_ABYSSAL_ENTRIES.iter().any(|k| *k == name_str) {
            return false;
        }
    }
    saw_any
}

/// Strictly read-only fingerprint check verifying `dir` is an Atoryn Studio
/// Rune home (never an unrelated tool that happens to use `~/.rune`).
pub fn verify_legacy_rune_home(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let db_path = dir.join(LEGACY_DB_FILE);
    if db_path.is_file() && looks_like_rune_sqlite(&db_path) {
        return true;
    }
    let marker_path = dir.join("version.json");
    if marker_path.is_file() {
        let valid_marker = std::fs::read_to_string(&marker_path)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .is_some_and(|v| v.get("version").and_then(|x| x.as_u64()).is_some());
        if valid_marker
            && (dir.join(LEGACY_CONFIG_FILE).is_file()
                || dir.join("secrets.vault").is_file()
                || dir.join("projects").is_dir()
                || dir.join("sessions").is_dir())
        {
            return true;
        }
    }
    false
}

fn looks_like_rune_sqlite(path: &Path) -> bool {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = Connection::open_with_flags(path, flags) else {
        return false;
    };
    let app_id: i32 = conn
        .query_row("PRAGMA application_id", [], |r| r.get(0))
        .unwrap_or(-1);
    if app_id != 0 && app_id != APP_DB_ID {
        return false;
    }
    let has_sessions: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sessions'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .is_ok_and(|c| c > 0);
    if !has_sessions {
        return false;
    }
    let cols = read_table_columns(&conn, "sessions");
    ["id", "project", "title", "created_at", "updated_at"]
        .iter()
        .all(|c| cols.iter().any(|x| x == c))
}

fn read_table_columns(conn: &Connection, table: &str) -> Vec<String> {
    let mut out = Vec::new();
    let sql = format!("PRAGMA table_info({table})");
    if let Ok(mut stmt) = conn.prepare(&sql) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
            for col in rows.flatten() {
                out.push(col);
            }
        }
    }
    out
}

/// Resolve the active Abyssal home directory deterministically and safely.
///
/// Order:
/// 1. `abyssal_home` (`$ABYSSAL_HOME`) if non-empty. Refuses foreign non-empty dirs.
/// 2. `legacy_home_env` (`$RUNE_HOME`) if non-empty:
///    - If it already looks like a legacy Rune home (without Abyssal marker/db),
///      do NOT silently mutate it; fall through to the default Abyssal home so
///      legacy reads still see `$RUNE_HOME` read-only.
///    - Otherwise treat it as a user-facing alias for an empty/Abyssal dir.
/// 3. Default vendor-namespaced root (`~/.atoryn/abyssal` on Unix,
///    `%LOCALAPPDATA%\Atoryn\Abyssal` on Windows). Refuses foreign non-empty dirs.
pub fn resolve_home(
    abyssal_home: Option<OsString>,
    legacy_home_env: Option<OsString>,
    default_home: Option<PathBuf>,
    cwd: impl FnOnce() -> std::io::Result<PathBuf>,
) -> Result<PathBuf> {
    let absolutize = |val: OsString,
                      cwd_fn: &mut Option<Box<dyn FnOnce() -> std::io::Result<PathBuf>>>|
     -> Result<PathBuf> {
        let path = PathBuf::from(val);
        let abs = if path.is_absolute() {
            path
        } else {
            let f = cwd_fn
                .take()
                .ok_or_else(|| Error::invalid("cannot resolve relative home twice"))?;
            f()?.join(path)
        };
        Ok(crate::jail::canonical_spelling(&abs))
    };
    let mut cwd_opt: Option<Box<dyn FnOnce() -> std::io::Result<PathBuf>>> = Some(Box::new(cwd));

    if let Some(value) = abyssal_home.filter(|v| !v.is_empty()) {
        let resolved = absolutize(value, &mut cwd_opt)?;
        if is_foreign_dir(&resolved) {
            return Err(Error::invalid(format!(
                "refusing to use `ABYSSAL_HOME={}` because it contains files belonging to another application",
                resolved.display()
            )));
        }
        return Ok(resolved);
    }

    if let Some(value) = legacy_home_env.filter(|v| !v.is_empty()) {
        let resolved = absolutize(value, &mut cwd_opt)?;
        let has_abyssal = resolved.join(OWNER_MARKER_FILE).exists()
            || resolved.join(DB_FILE).exists()
            || resolved.join(CONFIG_FILE).exists();
        if has_abyssal || !verify_legacy_rune_home(&resolved) {
            if is_foreign_dir(&resolved) {
                return Err(Error::invalid(format!(
                    "refusing to use `RUNE_HOME={}` because it contains files belonging to another application",
                    resolved.display()
                )));
            }
            return Ok(resolved);
        }
        // Points to an unmigrated legacy Rune home: never mutate it in place.
    }

    let base = default_home.ok_or_else(|| {
        Error::invalid("home directory is not set; pass an explicit db path or set ABYSSAL_HOME")
    })?;
    let resolved = crate::jail::canonical_spelling(&base);
    if is_foreign_dir(&resolved) {
        return Err(Error::invalid(format!(
            "refusing to use `{}` because it contains files belonging to another application; move it aside or set `ABYSSAL_HOME`",
            resolved.display()
        )));
    }
    Ok(resolved)
}

/// Stamp a new SQLite database with [`APP_DB_ID`] and reject foreign files
/// whose non-zero `application_id` belongs to another application.
pub fn verify_sqlite_app_id(conn: &Connection) -> Result<()> {
    let app_id: i32 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    if app_id == 0 {
        conn.pragma_update(None, "application_id", APP_DB_ID)?;
        return Ok(());
    }
    if app_id != APP_DB_ID {
        return Err(Error::invalid(format!(
            "refusing to open foreign SQLite database (application_id={app_id:#010x}, expected {APP_DB_ID:#010x})"
        )));
    }
    Ok(())
}

/// Read-only snapshot of the user's latest theme/model/mode from a legacy Rune
/// home so the migration wizard's hero banner reflects real user state without
/// mutating or copying any file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyBannerState {
    pub theme: Option<String>,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub thinking: bool,
    pub effort: Option<String>,
}

pub fn peek_legacy_banner_state(legacy_home: &Path) -> LegacyBannerState {
    let mut out = LegacyBannerState::default();
    if !verify_legacy_rune_home(legacy_home) {
        return out;
    }
    if let Ok(text) = std::fs::read_to_string(legacy_home.join(LEGACY_CONFIG_FILE)) {
        if let Ok(doc) = text.parse::<toml_edit::DocumentMut>() {
            out.theme = doc
                .get("ui")
                .and_then(|u| u.get("theme"))
                .and_then(|t| t.as_str())
                .or_else(|| doc.get("theme").and_then(|t| t.as_str()))
                .map(|s| s.to_string());
        }
    }
    let db_path = legacy_home.join(LEGACY_DB_FILE);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if let Ok(conn) = Connection::open_with_flags(&db_path, flags) {
        let row: std::result::Result<(Option<String>, Option<String>), _> = conn.query_row(
            "SELECT mode, settings FROM sessions ORDER BY updated_at DESC, id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        );
        if let Ok((mode, settings)) = row {
            out.mode = mode.filter(|s| !s.trim().is_empty());
            if let Some(raw) = settings {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                    let model = v
                        .get("model")
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.trim().is_empty());
                    let provider = v
                        .get("provider")
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.trim().is_empty());
                    out.model = match (provider, model) {
                        (Some(p), Some(m)) if !m.contains('/') && !m.contains(':') => {
                            Some(format!("{p}/{m}"))
                        }
                        (_, Some(m)) => Some(m.to_string()),
                        _ => None,
                    };
                    out.thinking = v.get("thinking").and_then(|x| x.as_bool()).unwrap_or(false);
                    out.effort = v
                        .get("effort")
                        .or_else(|| v.get("reasoning_effort"))
                        .and_then(|x| x.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| s.to_string());
                }
            }
        }
    }
    out
}

/// Summary of a session read strictly read-only from a verified legacy Rune home.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacySession {
    pub id: i64,
    pub project: String,
    pub title: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub source_home: PathBuf,
}

pub fn list_legacy_sessions(legacy_home: &Path) -> Vec<LegacySession> {
    if !verify_legacy_rune_home(legacy_home) {
        return Vec::new();
    }
    let db_path = legacy_home.join(LEGACY_DB_FILE);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = Connection::open_with_flags(&db_path, flags) else {
        return Vec::new();
    };
    let mut stmt = match conn.prepare(
        "SELECT id, project, COALESCE(title, ''), created_at, updated_at FROM sessions ORDER BY updated_at DESC, id DESC",
    ) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let rows = stmt.query_map([], |r| {
        Ok(LegacySession {
            id: r.get(0)?,
            project: r.get(1)?,
            title: r.get(2)?,
            created_at: r.get(3)?,
            updated_at: r.get(4)?,
            source_home: legacy_home.to_path_buf(),
        })
    });
    match rows {
        Ok(it) => it.flatten().collect(),
        Err(_) => Vec::new(),
    }
}

pub fn find_legacy_session(legacy_home: &Path, id: i64) -> Option<LegacySession> {
    if !verify_legacy_rune_home(legacy_home) {
        return None;
    }
    let db_path = legacy_home.join(LEGACY_DB_FILE);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&db_path, flags).ok()?;
    conn.query_row(
        "SELECT id, project, COALESCE(title, ''), created_at, updated_at FROM sessions WHERE id = ?1",
        [id],
        |r| {
            Ok(LegacySession {
                id: r.get(0)?,
                project: r.get(1)?,
                title: r.get(2)?,
                created_at: r.get(3)?,
                updated_at: r.get(4)?,
                source_home: legacy_home.to_path_buf(),
            })
        },
    )
    .ok()
}

/// Read-only preview lines from a legacy session's `session.jsonl` if present.
pub fn load_legacy_transcript_tail(
    legacy_home: &Path,
    session: &LegacySession,
    max_lines: usize,
) -> Vec<String> {
    let key = crate::project::project_key(Path::new(&session.project));
    let candidates = [
        legacy_home
            .join("projects")
            .join(&key)
            .join("sessions")
            .join(session.id.to_string())
            .join("session.jsonl"),
        legacy_home
            .join("sessions")
            .join(session.id.to_string())
            .join("session.jsonl"),
    ];
    let Some(path) = candidates.into_iter().find(|p| p.is_file()) else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let role = v.get("role").and_then(|x| x.as_str()).unwrap_or("");
        let content = v.get("content").and_then(|x| x.as_str()).unwrap_or("");
        if matches!(role, "user" | "assistant") && !content.trim().is_empty() {
            let trimmed: String = content
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(120)
                .collect();
            lines.push(format!("{role}: {trimmed}"));
        }
    }
    if lines.len() > max_lines {
        lines.split_off(lines.len() - max_lines)
    } else {
        lines
    }
}

/// Summary of an incomplete sibling staging directory left by a paused or crashed migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagingInfo {
    pub path: PathBuf,
    pub source: PathBuf,
    pub completed_files: usize,
    pub total_files: usize,
    pub sessions: usize,
    pub source_matches: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FileStamp {
    size: u64,
    mtime_ns: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MigrationJournal {
    source: String,
    destination: String,
    total_files: usize,
    sessions: usize,
    completed: BTreeMap<String, FileStamp>,
    browser_profiles_renamed: usize,
    config_migrated: bool,
    started_at_ms: i64,
    updated_at_ms: i64,
}

impl MigrationJournal {
    fn new(src: &Path, dst: &Path, total_files: usize, sessions: usize) -> Self {
        let now = now_ms();
        Self {
            source: src.display().to_string(),
            destination: dst.display().to_string(),
            total_files,
            sessions,
            completed: BTreeMap::new(),
            browser_profiles_renamed: 0,
            config_migrated: false,
            started_at_ms: now,
            updated_at_ms: now,
        }
    }

    fn load(staging: &Path) -> Option<Self> {
        let bytes = std::fs::read(staging.join(STAGING_JOURNAL_FILE)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn save(&mut self, staging: &Path) -> Result<()> {
        self.updated_at_ms = now_ms();
        let target = staging.join(STAGING_JOURNAL_FILE);
        let tmp = staging.join(format!("{STAGING_JOURNAL_FILE}.{}.tmp", std::process::id()));
        let bytes = serde_json::to_vec(self)?;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&bytes)?;
        let _ = f.sync_all();
        drop(f);
        crate::platform::replace(&tmp, &target)?;
        let _ = crate::platform::sync_dir(staging);
        Ok(())
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn file_stamp(meta: &std::fs::Metadata) -> FileStamp {
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    FileStamp {
        size: meta.len(),
        mtime_ns,
    }
}

/// Sibling staging directory on the exact same filesystem as `dst`, so commit
/// is an O(1) instant directory rename with zero double copying.
pub fn staging_dir(dst: &Path) -> PathBuf {
    let name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("abyssal");
    let hidden = format!(".{name}-migrating");
    match dst.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(hidden),
        _ => PathBuf::from(hidden),
    }
}

/// Inspect an incomplete migration staging directory alongside `dst`.
pub fn inspect_staging(dst: &Path, expected_src: Option<&Path>) -> Option<StagingInfo> {
    let dst = crate::jail::canonical_spelling(dst);
    let staging = staging_dir(&dst);
    if !staging.is_dir() {
        return None;
    }
    let journal = MigrationJournal::load(&staging)?;
    let source = PathBuf::from(&journal.source);
    let source_matches = match expected_src {
        Some(exp) => {
            crate::jail::canonical_spelling(exp) == crate::jail::canonical_spelling(&source)
        }
        None => true,
    };
    Some(StagingInfo {
        path: staging,
        source,
        completed_files: journal.completed.len(),
        total_files: journal.total_files,
        sessions: journal.sessions,
        source_matches,
    })
}

/// Remove an incomplete sibling staging directory cleanly (never touches source or live `dst`).
pub fn discard_staging(dst: &Path) -> Result<()> {
    let dst = crate::jail::canonical_spelling(dst);
    let staging = staging_dir(&dst);
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    Ok(())
}

fn is_tmp_artifact(name: &str) -> bool {
    // Matches `foo.tmp.12345`, `foo.db.tmp.12345`, and `foo.12345.tmp` created by atomic writes.
    if name.ends_with(".tmp") {
        return true;
    }
    if let Some((_, tail)) = name.rsplit_once(".tmp.") {
        return !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn sweep_stale_tmps(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            sweep_stale_tmps(&entry.path());
        } else if ft.is_file() && is_tmp_artifact(&name_str) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationCheck {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub legacy_valid: bool,
    /// True only when `destination` already holds real Abyssal user data
    /// (sessions, config, or credentials) — NOT merely an empty skeleton
    /// created by launching `abyss` once.
    pub destination_initialized: bool,
    /// True when `destination` exists only as an empty skeleton (0 sessions,
    /// no config, no credential store) that migration may safely populate.
    #[serde(default)]
    pub destination_empty_skeleton: bool,
    #[serde(default)]
    pub dismissal_marked: bool,
    pub destination_foreign: bool,
    pub session_count: usize,
    pub has_config: bool,
    pub has_vault: bool,
    pub has_browser_profiles: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete_migration: Option<StagingInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationReport {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub sessions_migrated: usize,
    pub files_copied: usize,
    pub config_migrated: bool,
    pub db_migrated: bool,
    pub secrets_verified: bool,
    pub browser_profiles_renamed: usize,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationPhase {
    Scanning,
    Scanned {
        total_files: usize,
        total_sessions: usize,
    },
    Copying {
        done_files: usize,
        total_files: usize,
        current_item: String,
    },
    CopyDone {
        copied_files: usize,
    },
    BrowserProfilesStarting {
        total_files: usize,
    },
    BrowserProfilesCopying {
        done_files: usize,
        total_files: usize,
        current_profile: String,
    },
    BrowserProfilesDone {
        renamed: usize,
    },
    ConfigMigrating,
    ConfigDone,
    DbBackingUp {
        sessions: usize,
    },
    DbVerified {
        sessions: usize,
    },
    SecretsVerifying,
    SecretsVerified,
    Finalizing,
    Done,
}

pub fn dismissal_marker_path(dst: &Path) -> PathBuf {
    dst.join(DISMISSED_MARKER_FILE)
}

pub fn is_migration_dismissed(dst: &Path) -> bool {
    dismissal_marker_path(dst).is_file()
}

pub fn dismiss_migration(dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    let target = dismissal_marker_path(dst);
    let tmp = dst.join(format!(
        "{DISMISSED_MARKER_FILE}.{}.tmp",
        std::process::id()
    ));
    std::fs::write(&tmp, b"dismissed\n")?;
    crate::platform::replace(&tmp, &target)?;
    let _ = crate::platform::sync_dir(dst);
    Ok(())
}

/// Returns `(has_real_data, is_empty_skeleton)` for an Abyssal destination home.
///
/// Launching `abyss` once creates an empty `abyssal.db` + `version.json` +
/// owner marker; treating that bare skeleton as "already initialized" would
/// permanently block migration of a user's existing Rune history and API keys.
fn inspect_destination_state(dst: &Path) -> (bool, bool) {
    if !dst.exists() {
        return (false, false);
    }
    if dst.join(CONFIG_FILE).is_file()
        || dst.join("secrets.vault").is_file()
        || dst.join("master.key").is_file()
    {
        return (true, false);
    }
    let db_path = dst.join(DB_FILE);
    if !db_path.is_file() {
        let has_marker =
            dst.join(OWNER_MARKER_FILE).is_file() || dst.join("version.json").is_file();
        return (false, has_marker);
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = Connection::open_with_flags(&db_path, flags) else {
        // Cannot inspect safely: refuse to overwrite.
        return (true, false);
    };
    let count_rows = |table: &str| -> i64 {
        let sql = format!("SELECT COUNT(*) FROM {table}");
        conn.query_row(&sql, [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
    };
    let has_data = count_rows("sessions") > 0
        || count_rows("provider_models") > 0
        || count_rows("model_settings") > 0
        || count_rows("permissions") > 0;
    if has_data {
        (true, false)
    } else {
        (false, true)
    }
}

pub fn check_migration(src: &Path, dst: &Path) -> MigrationCheck {
    let legacy_valid = verify_legacy_rune_home(src);
    let destination_foreign = is_foreign_dir(dst);
    let (destination_initialized, destination_empty_skeleton) = if destination_foreign {
        (false, false)
    } else {
        inspect_destination_state(dst)
    };
    let dismissal_marked = is_migration_dismissed(dst);
    let session_count = if legacy_valid {
        list_legacy_sessions(src).len()
    } else {
        0
    };
    let incomplete_migration = inspect_staging(dst, Some(src));
    MigrationCheck {
        source: src.to_path_buf(),
        destination: dst.to_path_buf(),
        legacy_valid,
        destination_initialized,
        destination_empty_skeleton,
        dismissal_marked,
        destination_foreign,
        session_count,
        has_config: src.join(LEGACY_CONFIG_FILE).is_file(),
        has_vault: src.join("secrets.vault").is_file() && src.join("master.key").is_file(),
        has_browser_profiles: src.join("browser-profiles").is_dir(),
        incomplete_migration,
    }
}

fn is_same_or_nested(parent: &Path, child: &Path) -> bool {
    let p_comps: Vec<Component<'_>> = parent.components().collect();
    let c_comps: Vec<Component<'_>> = child.components().collect();
    c_comps.len() >= p_comps.len() && c_comps[..p_comps.len()] == p_comps[..]
}

fn should_skip_top_entry(name: &str) -> bool {
    matches!(
        name,
        "run" | "product-skills" | OWNER_MARKER_FILE | DISMISSED_MARKER_FILE | STAGING_JOURNAL_FILE
    ) || name == LEGACY_DB_FILE
        || name.starts_with(&format!("{LEGACY_DB_FILE}-"))
        || name == LEGACY_CONFIG_FILE
        || name == DB_FILE
        || name.starts_with(&format!("{DB_FILE}-"))
        || name == CONFIG_FILE
}

fn should_skip_runtime_file(name: &str) -> bool {
    name.ends_with(".lock")
        || name.ends_with(".sock")
        || name.ends_with(".db-wal")
        || name.ends_with(".db-shm")
        || name.ends_with(".db-journal")
        || matches!(
            name,
            "SingletonLock" | "SingletonSocket" | "SingletonCookie" | "DevToolsActivePort"
        )
}

fn sha256_file(path: &Path) -> Result<[u8; 32]> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

fn copy_file_atomic(src: &Path, dst: &Path, secret: bool) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = dst.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::copy(src, &tmp)?;
    if secret {
        let _ = crate::platform::set_file_mode(&tmp, 0o600);
        let _ = crate::platform::restrict_to_owner(&tmp);
    }
    if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&tmp) {
        let _ = f.sync_all();
    }
    crate::platform::replace(&tmp, dst)?;
    if secret {
        let _ = crate::platform::set_file_mode(dst, 0o600);
        let _ = crate::platform::restrict_to_owner(dst);
    }
    Ok(())
}

fn count_tree_files(dir: &Path) -> usize {
    let mut total = 0usize;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_runtime_file(&name_str) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            total += count_tree_files(&entry.path());
        } else if ft.is_file() {
            total += 1;
        }
    }
    total
}

fn count_legacy_files_split(src: &Path) -> (usize, usize) {
    let mut non_bp = 0usize;
    let mut bp = 0usize;
    let Ok(entries) = std::fs::read_dir(src) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_top_entry(&name_str) || should_skip_runtime_file(&name_str) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if name_str == "browser-profiles" && ft.is_dir() {
            if let Ok(profiles) = std::fs::read_dir(entry.path()) {
                for prof in profiles.flatten() {
                    if prof.file_type().is_ok_and(|t| t.is_dir()) {
                        bp += count_tree_files(&prof.path());
                    }
                }
            }
            continue;
        }
        if ft.is_dir() {
            non_bp += count_tree_files(&entry.path());
        } else if ft.is_file() {
            non_bp += 1;
        }
    }
    (non_bp, bp)
}

#[allow(clippy::too_many_arguments)]
fn copy_tree_resumable(
    src: &Path,
    dst: &Path,
    rel_prefix: &str,
    staging: &Path,
    journal: &mut MigrationJournal,
    since_flush: &mut usize,
    last_flush: &mut Instant,
    copied: &mut usize,
    total_files: usize,
    cancel: &AtomicBool,
    on_file: &mut dyn FnMut(usize, usize),
) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    let mut entries: Vec<_> = std::fs::read_dir(src)?.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if cancel.load(Ordering::Acquire) {
            let _ = journal.save(staging);
            return Err(Error::Cancelled);
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_runtime_file(&name_str) {
            continue;
        }
        let ft = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(&name);
        if ft.is_symlink() {
            continue;
        }
        let rel = if rel_prefix.is_empty() {
            name_str.to_string()
        } else {
            format!("{rel_prefix}/{name_str}")
        };
        if ft.is_dir() {
            copy_tree_resumable(
                &from,
                &to,
                &rel,
                staging,
                journal,
                since_flush,
                last_flush,
                copied,
                total_files,
                cancel,
                on_file,
            )?;
        } else if ft.is_file() {
            let src_meta = std::fs::metadata(&from)?;
            let stamp = file_stamp(&src_meta);
            let already_copied = journal.completed.get(&rel) == Some(&stamp)
                && std::fs::metadata(&to).is_ok_and(|dm| dm.len() == stamp.size);
            if !already_copied {
                let is_secret = matches!(name_str.as_ref(), "master.key" | "secrets.vault");
                copy_file_atomic(&from, &to, is_secret)?;
                journal.completed.insert(rel, stamp);
                *since_flush += 1;
                if *since_flush >= 64
                    || last_flush.elapsed() >= std::time::Duration::from_millis(500)
                {
                    journal.save(staging)?;
                    *since_flush = 0;
                    *last_flush = Instant::now();
                }
            }
            *copied += 1;
            on_file(*copied, total_files.max(*copied));
        }
    }
    Ok(())
}

fn rewrite_legacy_config_text(text: &str) -> Result<String> {
    // Preserve every comment, key, provider, and user choice verbatim;
    // update only default `~/.rune` home path references when present.
    let updated = text
        .replace("~/.rune/", "~/.atoryn/abyssal/")
        .replace("\"~/.rune\"", "\"~/.atoryn/abyssal\"")
        .replace("'~/.rune'", "'~/.atoryn/abyssal'")
        .replace("$HOME/.rune/", "$HOME/.atoryn/abyssal/");
    // Validate syntax strictly before writing.
    let _: toml_edit::DocumentMut = updated
        .parse()
        .map_err(|e| Error::invalid(format!("migrated {CONFIG_FILE} failed TOML parse: {e}")))?;
    Ok(updated)
}

fn backup_sqlite_read_only(src_db: &Path, dst_db: &Path) -> Result<usize> {
    if let Some(parent) = dst_db.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = dst_db.with_extension(format!("db.tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let src_conn = Connection::open_with_flags(src_db, flags)?;
    src_conn.execute("VACUUM INTO ?1", rusqlite::params![tmp.to_string_lossy()])?;
    let dst_conn = Connection::open(&tmp)?;
    dst_conn.pragma_update(None, "application_id", APP_DB_ID)?;
    let src_count: i64 = src_conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
        .unwrap_or(0);
    let dst_count: i64 = dst_conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
        .unwrap_or(0);
    if src_count != dst_count {
        drop(dst_conn);
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::invalid(format!(
            "database migration verification failed: source has {src_count} sessions, copy has {dst_count}"
        )));
    }
    drop(dst_conn);
    // Clear stale WAL/SHM/journal files if replacing an empty skeleton DB.
    for ext in ["db-wal", "db-shm", "db-journal"] {
        let _ = std::fs::remove_file(dst_db.with_extension(ext));
    }
    crate::platform::replace(&tmp, dst_db)?;
    let _ = crate::platform::set_file_mode(dst_db, 0o600);
    Ok(dst_count.max(0) as usize)
}

/// Non-destructively migrate a verified legacy Rune home into Abyssal's home.
pub fn migrate_legacy_home(src: &Path, dst: &Path, dry_run: bool) -> Result<MigrationReport> {
    migrate_legacy_home_with_progress(src, dst, dry_run, &mut |_| {})
}

/// Non-destructively migrate a verified legacy Rune home into Abyssal's home,
/// emitting realtime [`MigrationPhase`] updates for CLI/TUI progress rendering.
pub fn migrate_legacy_home_with_progress(
    src: &Path,
    dst: &Path,
    dry_run: bool,
    on_progress: &mut dyn FnMut(MigrationPhase),
) -> Result<MigrationReport> {
    let never_cancel = AtomicBool::new(false);
    migrate_legacy_home_resumable(src, dst, dry_run, true, &never_cancel, on_progress)
}

/// Non-destructively migrate a verified legacy Rune home using a sibling
/// staging directory (`.<name>-migrating`), persistent resumable journal
/// (`migration-state.json`), cooperative cancellation, strictly sequential
/// stages (1 -> 2 -> 3 -> 4 -> 5 -> 6), and O(1) instant atomic rename commit.
///
/// The source directory is opened strictly read-only and never modified or
/// removed. Secret files (`master.key`, `secrets.vault`) are copied atomically
/// with owner-only permissions, verified by SHA-256, and verified to decrypt
/// cleanly via `Secrets::load` before committing.
pub fn migrate_legacy_home_resumable(
    src: &Path,
    dst: &Path,
    dry_run: bool,
    resume: bool,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(MigrationPhase),
) -> Result<MigrationReport> {
    on_progress(MigrationPhase::Scanning);
    let src = crate::jail::canonical_spelling(src);
    let dst = crate::jail::canonical_spelling(dst);
    let check = check_migration(&src, &dst);
    if !check.legacy_valid {
        return Err(Error::invalid(format!(
            "`{}` does not look like a valid Atoryn Studio Rune data directory",
            src.display()
        )));
    }
    if is_same_or_nested(&src, &dst) || is_same_or_nested(&dst, &src) {
        return Err(Error::invalid(format!(
            "source `{}` and destination `{}` must be separate directories",
            src.display(),
            dst.display()
        )));
    }
    if check.destination_foreign {
        return Err(Error::invalid(format!(
            "refusing to migrate into foreign directory `{}`",
            dst.display()
        )));
    }
    if check.destination_initialized {
        return Err(Error::invalid(format!(
            "destination `{}` already contains Abyssal data; refusing to overwrite",
            dst.display()
        )));
    }

    if dry_run {
        let mut renamed = 0usize;
        if let Ok(entries) = std::fs::read_dir(src.join("browser-profiles")) {
            for e in entries.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if n.starts_with("rune-") {
                    renamed += 1;
                }
            }
        }
        on_progress(MigrationPhase::Done);
        return Ok(MigrationReport {
            db_migrated: src.join(LEGACY_DB_FILE).is_file(),
            source: src,
            destination: dst,
            sessions_migrated: check.session_count,
            files_copied: 0,
            config_migrated: check.has_config,
            secrets_verified: false,
            browser_profiles_renamed: renamed,
            dry_run: true,
        });
    }

    let (non_bp_files, bp_files) = count_legacy_files_split(&src);
    let total_files = non_bp_files + bp_files;
    on_progress(MigrationPhase::Scanned {
        total_files,
        total_sessions: check.session_count,
    });

    let staging = staging_dir(&dst);
    if !resume && staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    std::fs::create_dir_all(staging.join("run"))?;
    let lock = crate::lock::exclusive(&staging.join("run/Migration.lock"), crate::lock::Wait::Yes)?;
    sweep_stale_tmps(&staging);

    let mut journal = if resume {
        match MigrationJournal::load(&staging) {
            Some(existing) => {
                let existing_src = crate::jail::canonical_spelling(Path::new(&existing.source));
                if existing_src != src {
                    return Err(Error::invalid(format!(
                        "paused migration belongs to `{}`; pass --reset or restart from scratch to migrate `{}`",
                        existing_src.display(),
                        src.display()
                    )));
                }
                existing
            }
            None => MigrationJournal::new(&src, &dst, total_files, check.session_count),
        }
    } else {
        MigrationJournal::new(&src, &dst, total_files, check.session_count)
    };
    journal.total_files = total_files;
    journal.sessions = check.session_count;
    journal.save(&staging)?;

    let mut since_flush = 0usize;
    let mut last_flush = Instant::now();
    let mut done_non_bp = 0usize;

    // Stage 2: Copy sessions & files strictly BEFORE browser-profiles.
    let mut top_entries: Vec<_> = std::fs::read_dir(&src)?.filter_map(|e| e.ok()).collect();
    top_entries.sort_by_key(|e| e.file_name());
    for entry in top_entries {
        if cancel.load(Ordering::Acquire) {
            let _ = journal.save(&staging);
            return Err(Error::Cancelled);
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy().to_string();
        if name_str == "browser-profiles"
            || should_skip_top_entry(&name_str)
            || should_skip_runtime_file(&name_str)
        {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let from = entry.path();
        let to = staging.join(&name);
        if ft.is_dir() {
            let group = name_str.clone();
            let mut emit = |done: usize, total: usize| {
                on_progress(MigrationPhase::Copying {
                    done_files: done,
                    total_files: total,
                    current_item: group.clone(),
                });
            };
            copy_tree_resumable(
                &from,
                &to,
                &name_str,
                &staging,
                &mut journal,
                &mut since_flush,
                &mut last_flush,
                &mut done_non_bp,
                non_bp_files,
                cancel,
                &mut emit,
            )?;
        } else if ft.is_file() {
            let src_meta = std::fs::metadata(&from)?;
            let stamp = file_stamp(&src_meta);
            let already_copied = journal.completed.get(&name_str) == Some(&stamp)
                && std::fs::metadata(&to).is_ok_and(|dm| dm.len() == stamp.size);
            if !already_copied {
                let is_secret = matches!(name_str.as_str(), "master.key" | "secrets.vault");
                copy_file_atomic(&from, &to, is_secret)?;
                journal.completed.insert(name_str.clone(), stamp);
                since_flush += 1;
                if since_flush >= 64
                    || last_flush.elapsed() >= std::time::Duration::from_millis(500)
                {
                    journal.save(&staging)?;
                    since_flush = 0;
                    last_flush = Instant::now();
                }
            }
            done_non_bp += 1;
            let label = if matches!(name_str.as_str(), "master.key" | "secrets.vault") {
                "encrypted credentials".to_string()
            } else {
                name_str
            };
            on_progress(MigrationPhase::Copying {
                done_files: done_non_bp,
                total_files: non_bp_files.max(done_non_bp),
                current_item: label,
            });
        }
    }
    journal.save(&staging)?;
    on_progress(MigrationPhase::CopyDone {
        copied_files: done_non_bp,
    });

    if cancel.load(Ordering::Acquire) {
        return Err(Error::Cancelled);
    }

    // Stage 3: Rename browser profiles (runs strictly AFTER stage 2 completes).
    on_progress(MigrationPhase::BrowserProfilesStarting {
        total_files: bp_files,
    });
    let mut done_bp = 0usize;
    let mut browser_profiles_renamed = 0usize;
    let bp_src = src.join("browser-profiles");
    if bp_src.is_dir() {
        let dst_bp = staging.join("browser-profiles");
        std::fs::create_dir_all(&dst_bp)?;
        let mut profiles: Vec<_> = std::fs::read_dir(&bp_src)?.filter_map(|e| e.ok()).collect();
        profiles.sort_by_key(|e| e.file_name());
        for bp in profiles {
            if cancel.load(Ordering::Acquire) {
                let _ = journal.save(&staging);
                return Err(Error::Cancelled);
            }
            if !bp.file_type()?.is_dir() {
                continue;
            }
            let bn = bp.file_name().to_string_lossy().to_string();
            let new_bn = if let Some(rest) = bn.strip_prefix("rune-") {
                browser_profiles_renamed += 1;
                format!("abyssal-{rest}")
            } else {
                bn
            };
            let dst_profile = dst_bp.join(&new_bn);
            let rel_pref = format!("browser-profiles/{new_bn}");
            let label = new_bn.clone();
            let mut emit = |done: usize, total: usize| {
                on_progress(MigrationPhase::BrowserProfilesCopying {
                    done_files: done,
                    total_files: total,
                    current_profile: label.clone(),
                });
            };
            copy_tree_resumable(
                &bp.path(),
                &dst_profile,
                &rel_pref,
                &staging,
                &mut journal,
                &mut since_flush,
                &mut last_flush,
                &mut done_bp,
                bp_files,
                cancel,
                &mut emit,
            )?;
            if let Ok(meta) = std::fs::metadata(bp.path()) {
                let mode = crate::platform::file_mode(&meta) & 0o777;
                if mode != 0 {
                    let _ = crate::platform::set_file_mode(&dst_profile, mode);
                }
            }
        }
    }
    journal.browser_profiles_renamed = browser_profiles_renamed;
    journal.save(&staging)?;
    on_progress(MigrationPhase::BrowserProfilesDone {
        renamed: browser_profiles_renamed,
    });

    if cancel.load(Ordering::Acquire) {
        return Err(Error::Cancelled);
    }

    // Stage 4: Migrate & validate abyssal.toml inside staging.
    let mut config_migrated = false;
    let src_cfg = src.join(LEGACY_CONFIG_FILE);
    if src_cfg.is_file() {
        on_progress(MigrationPhase::ConfigMigrating);
        let text = std::fs::read_to_string(&src_cfg)?;
        let rewritten = rewrite_legacy_config_text(&text)?;
        let dst_cfg = staging.join(CONFIG_FILE);
        let tmp = staging.join(format!("{CONFIG_FILE}.{}.tmp", std::process::id()));
        std::fs::write(&tmp, rewritten.as_bytes())?;
        let _ = crate::platform::set_file_mode(&tmp, 0o600);
        crate::platform::replace(&tmp, &dst_cfg)?;
        config_migrated = true;
        journal.config_migrated = true;
        journal.save(&staging)?;
        on_progress(MigrationPhase::ConfigDone);
    }

    if cancel.load(Ordering::Acquire) {
        return Err(Error::Cancelled);
    }

    // Stage 5: Always take a fresh read-only VACUUM INTO backup of rune.db.
    let mut db_migrated = false;
    let mut sessions_migrated = 0usize;
    let src_db = src.join(LEGACY_DB_FILE);
    if src_db.is_file() {
        on_progress(MigrationPhase::DbBackingUp {
            sessions: check.session_count,
        });
        sessions_migrated = backup_sqlite_read_only(&src_db, &staging.join(DB_FILE))?;
        db_migrated = true;
        on_progress(MigrationPhase::DbVerified {
            sessions: sessions_migrated,
        });
    }

    if cancel.load(Ordering::Acquire) {
        return Err(Error::Cancelled);
    }

    // Stage 6: Verify credentials (SHA-256 + real decryption), finalize, atomic rename commit.
    on_progress(MigrationPhase::SecretsVerifying);
    let mut secrets_verified = true;
    for secret_name in ["master.key", "secrets.vault"] {
        let s = src.join(secret_name);
        let d = staging.join(secret_name);
        if s.is_file() && (!d.is_file() || sha256_file(&s)? != sha256_file(&d)?) {
            secrets_verified = false;
        }
    }
    if !secrets_verified {
        return Err(Error::invalid(
            "secret file integrity verification failed during migration (source was not modified)",
        ));
    }
    if staging.join("master.key").is_file() && staging.join("secrets.vault").is_file() {
        let loaded = crate::settings::secrets::Secrets::load(&staging)?;
        if let crate::settings::secrets::Store::Unavailable(why) = loaded.store() {
            return Err(Error::invalid(format!(
                "credential store failed decryption verification during migration: {} (source was not modified)",
                why.message()
            )));
        }
    }
    on_progress(MigrationPhase::SecretsVerified);

    on_progress(MigrationPhase::Finalizing);
    let _ = std::fs::remove_file(dismissal_marker_path(&staging));
    let _ = std::fs::remove_file(staging.join(STAGING_JOURNAL_FILE));
    ensure_owner_marker(&staging, crate::VERSION)?;
    let marker = serde_json::json!({
        "version": crate::upgrade::MIN_READER_VERSION,
        "format": crate::upgrade::VERSION,
        "min_reader": crate::upgrade::MIN_READER_VERSION,
    });
    let tmp_ver = staging.join(format!("version.json.{}.tmp", std::process::id()));
    std::fs::write(&tmp_ver, format!("{}\n", marker))?;
    crate::platform::replace(&tmp_ver, &staging.join("version.json"))?;
    sweep_stale_tmps(&staging);
    drop(lock);
    let _ = std::fs::remove_file(staging.join("run/Migration.lock"));

    // O(1) instant atomic rename on the same filesystem.
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if dst.exists() {
        let skel_backup =
            dst.with_file_name(format!(".abyssal-old-skeleton-{}", std::process::id()));
        if skel_backup.exists() {
            let _ = std::fs::remove_dir_all(&skel_backup);
        }
        std::fs::rename(&dst, &skel_backup)?;
        if let Err(err) = std::fs::rename(&staging, &dst) {
            let _ = std::fs::rename(&skel_backup, &dst);
            return Err(err.into());
        }
        let _ = std::fs::remove_dir_all(&skel_backup);
    } else {
        std::fs::rename(&staging, &dst)?;
    }
    let _ = crate::platform::sync_dir(&dst);
    on_progress(MigrationPhase::Done);

    let files_copied =
        done_non_bp + done_bp + usize::from(config_migrated) + usize::from(db_migrated);
    Ok(MigrationReport {
        source: src,
        destination: dst,
        sessions_migrated,
        files_copied,
        config_migrated,
        db_migrated,
        secrets_verified,
        browser_profiles_renamed,
        dry_run: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "abyssal-identity-test-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn seal_legacy_rune_blob(key: &[u8; 32], json: &[u8]) -> Vec<u8> {
        use aes_gcm::aead::{Aead, KeyInit, Payload};
        use aes_gcm::{Aes256Gcm, Nonce};
        let cipher = Aes256Gcm::new_from_slice(key).unwrap();
        let nonce = [5u8; 12];
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: json,
                    aad: b"rune-secret",
                },
            )
            .unwrap();
        let mut blob = Vec::with_capacity(12 + ct.len());
        blob.extend_from_slice(&nonce);
        blob.extend_from_slice(&ct);
        blob
    }

    fn make_legacy_rune_home(dir: &Path) {
        std::fs::create_dir_all(dir.join("run")).unwrap();
        std::fs::create_dir_all(dir.join("projects/p1/sessions/7")).unwrap();
        std::fs::create_dir_all(dir.join("browser-profiles/rune-work")).unwrap();
        std::fs::write(dir.join("browser-profiles/rune-work/Bookmarks"), "{}").unwrap();
        std::fs::write(dir.join("browser-profiles/rune-work/SingletonLock"), "pid").unwrap();
        std::fs::write(dir.join("run/session_7.lock"), "busy").unwrap();
        let key = [7u8; 32];
        std::fs::write(dir.join("master.key"), key).unwrap();
        std::fs::write(
            dir.join("secrets.vault"),
            seal_legacy_rune_blob(&key, br#"{"TokenHarbor":"sk-legacy-migrated"}"#),
        )
        .unwrap();
        std::fs::write(
            dir.join("rune.toml"),
            "# keep comment\n[ui]\ntheme = \"obsidian\"\npath_note = \"~/.rune/skills\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("version.json"),
            r#"{"version":31,"format":32,"min_reader":31}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("projects/p1/sessions/7/session.jsonl"),
            r#"{"role":"user","content":"hello from rune"}"#,
        )
        .unwrap();
        let conn = Connection::open(dir.join("rune.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id INTEGER PRIMARY KEY, project TEXT, title TEXT, created_at INTEGER, updated_at INTEGER);
             INSERT INTO sessions VALUES (7, '/work/demo', 'Legacy session', 100, 200);",
        )
        .unwrap();
    }

    #[test]
    fn resolves_vendor_namespaced_home_and_rejects_foreign_dirs() {
        let base = temp_dir("resolve");
        let default = base.join(".atoryn/abyssal");
        let foreign = base.join("foreign");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join("unrelated.txt"), "not ours").unwrap();

        assert_eq!(
            resolve_home(None, None, Some(default.clone()), || Ok(base.clone())).unwrap(),
            crate::jail::canonical_spelling(&default)
        );
        assert!(resolve_home(
            Some(foreign.clone().into_os_string()),
            None,
            Some(default.clone()),
            || Ok(base.clone())
        )
        .is_err());

        // Legacy RUNE_HOME pointing to a valid Rune home does NOT become mutable primary.
        let legacy = base.join(".rune");
        make_legacy_rune_home(&legacy);
        assert_eq!(
            resolve_home(
                None,
                Some(legacy.clone().into_os_string()),
                Some(default.clone()),
                || Ok(base.clone())
            )
            .unwrap(),
            crate::jail::canonical_spelling(&default)
        );

        // Empty RUNE_HOME dir still works as user-facing alias.
        let alias = base.join("alias-home");
        std::fs::create_dir_all(&alias).unwrap();
        assert_eq!(
            resolve_home(
                None,
                Some(alias.clone().into_os_string()),
                Some(default),
                || Ok(base.clone())
            )
            .unwrap(),
            crate::jail::canonical_spelling(&alias)
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn sqlite_app_id_and_owner_marker_guard_against_collisions() {
        let base = temp_dir("marker");
        ensure_owner_marker(&base, "1.0.0").unwrap();
        let m = read_owner_marker(&base).unwrap().unwrap();
        assert!(m.is_abyssal());
        assert_eq!(m.legacy_product.as_deref(), Some("rune"));
        ensure_owner_marker(&base, "1.0.1").unwrap();
        assert_eq!(
            read_owner_marker(&base).unwrap().unwrap().home_id,
            m.home_id
        );

        let conn = Connection::open_in_memory().unwrap();
        verify_sqlite_app_id(&conn).unwrap();
        let id: i32 = conn
            .query_row("PRAGMA application_id", [], |r| r.get(0))
            .unwrap();
        assert_eq!(id, APP_DB_ID);

        let foreign = Connection::open_in_memory().unwrap();
        foreign
            .pragma_update(None, "application_id", 0x1234_5678i32)
            .unwrap();
        assert!(verify_sqlite_app_id(&foreign).is_err());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn legacy_verify_reads_and_migrates_non_destructively() {
        let base = temp_dir("migrate");
        let src = base.join(".rune");
        let dst = base.join(".atoryn/abyssal");
        let fake = base.join("fake-rune");
        std::fs::create_dir_all(&fake).unwrap();
        let fconn = Connection::open(fake.join("rune.db")).unwrap();
        fconn
            .execute_batch("CREATE TABLE unrelated (id INTEGER);")
            .unwrap();
        drop(fconn);
        assert!(!verify_legacy_rune_home(&fake));

        make_legacy_rune_home(&src);
        assert!(verify_legacy_rune_home(&src));
        let found = find_legacy_session(&src, 7).expect("legacy session 7");
        assert_eq!(found.title, "Legacy session");

        let dry = migrate_legacy_home(&src, &dst, true).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.sessions_migrated, 1);
        assert_eq!(dry.browser_profiles_renamed, 1);
        assert!(!dst.exists());

        let rep = migrate_legacy_home(&src, &dst, false).unwrap();
        assert!(!rep.dry_run);
        assert_eq!(rep.sessions_migrated, 1);
        assert!(rep.config_migrated && rep.db_migrated && rep.secrets_verified);
        assert_eq!(rep.browser_profiles_renamed, 1);
        assert!(dst.join(OWNER_MARKER_FILE).is_file());
        assert!(dst.join(DB_FILE).is_file());
        assert!(dst
            .join("browser-profiles/abyssal-work/Bookmarks")
            .is_file());
        assert!(!dst
            .join("browser-profiles/abyssal-work/SingletonLock")
            .exists());
        assert!(!dst.join("run/session_7.lock").exists());
        let cfg = std::fs::read_to_string(dst.join(CONFIG_FILE)).unwrap();
        assert!(cfg.contains("# keep comment"));
        assert!(cfg.contains("~/.atoryn/abyssal/skills"));
        assert!(src.join("rune.db").is_file(), "source must stay untouched");
        assert!(
            src.join("rune.toml").is_file(),
            "source must stay untouched"
        );

        let conn = Connection::open(dst.join(DB_FILE)).unwrap();
        let app_id: i32 = conn
            .query_row("PRAGMA application_id", [], |r| r.get(0))
            .unwrap();
        assert_eq!(app_id, APP_DB_ID);

        if crate::platform::OS != crate::platform::Os::Windows {
            let meta = std::fs::metadata(dst.join("master.key")).unwrap();
            let mode = crate::platform::file_mode(&meta);
            assert_eq!(mode & 0o777, 0o600);
        }

        // Migrated legacy Rune vault opens seamlessly with exact key material & identical SHA-256.
        assert_eq!(
            sha256_file(&src.join("secrets.vault")).unwrap(),
            sha256_file(&dst.join("secrets.vault")).unwrap()
        );
        let migrated_secrets = crate::settings::secrets::Secrets::load(&dst).unwrap();
        assert_eq!(
            migrated_secrets.store(),
            &crate::settings::secrets::Store::Ready
        );
        assert_eq!(
            migrated_secrets.get("TokenHarbor"),
            Some("sk-legacy-migrated")
        );

        // Mismatched master.key / secrets.vault must FAIL migration loudly instead of lying.
        let bad_src = base.join("bad-vault-src");
        let bad_dst = base.join("bad-vault-dst");
        make_legacy_rune_home(&bad_src);
        std::fs::write(bad_src.join("master.key"), [9u8; 32]).unwrap();
        let bad_err = migrate_legacy_home(&bad_src, &bad_dst, false)
            .expect_err("mismatched vault must fail migration verification");
        assert!(
            bad_err.to_string().contains("decryption verification"),
            "unexpected error: {bad_err}"
        );

        // An empty skeleton created by launching `abyss` once must NOT block migration.
        let skel = base.join("empty-skel");
        std::fs::create_dir_all(&skel).unwrap();
        {
            let _db =
                crate::store::Db::open(&skel.join(DB_FILE), std::time::Duration::from_secs(5))
                    .unwrap();
        }
        let skel_check = check_migration(&src, &skel);
        assert!(
            !skel_check.destination_initialized,
            "empty skeleton must be migratable"
        );
        assert!(skel_check.destination_empty_skeleton);
        let skel_rep = migrate_legacy_home(&src, &skel, false).unwrap();
        assert_eq!(skel_rep.sessions_migrated, 1);
        assert!(skel.join(CONFIG_FILE).is_file());
        assert!(check_migration(&src, &skel).destination_initialized);

        // Dismissal flag persists without touching source.
        let d2 = base.join("dismiss-dst");
        dismiss_migration(&d2).unwrap();
        assert!(is_migration_dismissed(&d2));

        // Refuses overwriting an already initialized Abyssal home.
        assert!(migrate_legacy_home(&src, &dst, false).is_err());

        // Progress callback emits strictly sequential phases (1 -> 2 -> 3 -> 4 -> 5 -> 6).
        let p_dst = base.join("progress-dst");
        let mut phases = Vec::new();
        let p_rep = migrate_legacy_home_with_progress(&src, &p_dst, false, &mut |ph| {
            phases.push(ph);
        })
        .unwrap();
        assert_eq!(p_rep.sessions_migrated, 1);
        assert!(matches!(phases.first(), Some(MigrationPhase::Scanning)));
        let idx_copy_done = phases
            .iter()
            .position(|p| matches!(p, MigrationPhase::CopyDone { .. }))
            .expect("CopyDone");
        let idx_bp_start = phases
            .iter()
            .position(|p| matches!(p, MigrationPhase::BrowserProfilesStarting { .. }))
            .expect("BrowserProfilesStarting");
        let idx_bp_done = phases
            .iter()
            .position(|p| matches!(p, MigrationPhase::BrowserProfilesDone { .. }))
            .expect("BrowserProfilesDone");
        let idx_cfg = phases
            .iter()
            .position(|p| matches!(p, MigrationPhase::ConfigDone))
            .expect("ConfigDone");
        let idx_db = phases
            .iter()
            .position(|p| matches!(p, MigrationPhase::DbVerified { sessions: 1 }))
            .expect("DbVerified");
        let idx_sec = phases
            .iter()
            .position(|p| matches!(p, MigrationPhase::SecretsVerified))
            .expect("SecretsVerified");
        assert!(
            idx_copy_done < idx_bp_start
                && idx_bp_start < idx_bp_done
                && idx_bp_done < idx_cfg
                && idx_cfg < idx_db
                && idx_db < idx_sec
        );
        assert!(matches!(phases.last(), Some(MigrationPhase::Done)));
        assert!(
            !staging_dir(&p_dst).exists(),
            "staging must be gone after atomic rename commit"
        );

        // Cooperative cancel keeps sibling staging + journal intact and resumes cleanly without locking dst!
        let r_dst = base.join("resume-dst");
        let cancel = AtomicBool::new(false);
        let cancel_err =
            migrate_legacy_home_resumable(&src, &r_dst, false, true, &cancel, &mut |ph| {
                if matches!(ph, MigrationPhase::Copying { done_files: 1, .. }) {
                    cancel.store(true, Ordering::Release);
                }
            })
            .expect_err("cancel must stop cleanly");
        assert!(matches!(cancel_err, Error::Cancelled));
        assert!(
            !r_dst.exists(),
            "live destination must stay untouched when paused"
        );
        let st = inspect_staging(&r_dst, Some(&src)).expect("staging journal must exist");
        assert!(st.completed_files >= 1 && st.source_matches);
        assert!(
            !check_migration(&src, &r_dst).destination_initialized,
            "paused migration must never lock dst"
        );
        // Drop a stale .tmp artifact to prove resume sweeps it.
        std::fs::write(staging_dir(&r_dst).join("orphan.tmp.99999"), b"junk").unwrap();
        let resumed = migrate_legacy_home_resumable(
            &src,
            &r_dst,
            false,
            true,
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(resumed.sessions_migrated, 1);
        assert!(r_dst.join(DB_FILE).is_file());
        assert!(!staging_dir(&r_dst).exists());
        assert!(!r_dst.join("orphan.tmp.99999").exists());

        // Discarding staging removes only temporary folder and keeps source untouched.
        let d_dst = base.join("discard-dst");
        let c2 = AtomicBool::new(true);
        let _ = migrate_legacy_home_resumable(&src, &d_dst, false, true, &c2, &mut |_| {});
        assert!(staging_dir(&d_dst).exists());
        discard_staging(&d_dst).unwrap();
        assert!(!staging_dir(&d_dst).exists());
        assert!(src.join("rune.db").is_file());
        let _ = std::fs::remove_dir_all(base);
    }
}
