//! Connection + migrations for the local SQLite database.
//!
//! Ported from `backend/src/db/client.ts` (JT-24 Drizzle scaffold, removed in
//! JT-25): same pragmas (WAL, foreign keys on), same idea of a single pooled
//! connection managed as Tauri state. The schema itself moved to
//! `migrations/0001_init.sql`, translated column-for-column from
//! `backend/src/db/schema.ts`.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;

/// Filename of the SQLite database inside the platform app-data dir. Never
/// the repo — CLAUDE.md is explicit that this isn't a checked-in file like
/// the old `backend/data.sqlite` was.
const DB_FILENAME: &str = "data.sqlite";

/// Subdirectory under the data dir where pre-migration backups are kept.
const BACKUPS_DIR: &str = "backups";

/// Maximum number of pre-migration backups to retain.
const MAX_BACKUPS: usize = 10;

/// Resolves the database directory: uses `DATA_DIR` from the environment
/// (loaded from `.env` by `load_dotenv`) when set and non-empty, otherwise
/// falls back to `default` (Tauri's platform app-data dir).
pub fn resolve_data_dir(default: PathBuf) -> PathBuf {
    resolve_data_dir_from(
        std::env::var("DATA_DIR").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
        default,
    )
}

fn resolve_data_dir_from(
    override_dir: Option<&str>,
    home: Option<&str>,
    default: PathBuf,
) -> PathBuf {
    let Some(raw) = override_dir.map(str::trim).filter(|s| !s.is_empty()) else {
        return default;
    };
    if raw == "~" {
        if let Some(h) = home {
            return PathBuf::from(h);
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(h) = home {
            return PathBuf::from(h).join(rest);
        }
    }
    PathBuf::from(raw)
}

/// Opens (creating if needed) the database under `app_data_dir` and runs any
/// pending migrations. If `data.sqlite` already exists, copies it to
/// `backups/data-<utc-timestamp>.sqlite` before running migrations and keeps
/// the last `MAX_BACKUPS` copies.
pub async fn connect(app_data_dir: &Path) -> sqlx::Result<SqlitePool> {
    std::fs::create_dir_all(app_data_dir).map_err(sqlx::Error::Io)?;
    let db_path = app_data_dir.join(DB_FILENAME);
    let existed = db_path.metadata().map(|m| m.len() > 0).unwrap_or(false);

    let options = SqliteConnectOptions::from_str(&db_path.to_string_lossy())?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true)
        // Overwrite deleted or replaced content with zeros instead of
        // leaving it in free pages. Ignored and blocked mail has its body
        // cleared (mail::refilter); this makes the clearing real on disk.
        .pragma("secure_delete", "ON");

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await?;

    if existed {
        let stamp = format_utc_timestamp(SystemTime::now());
        let backup_path = backup_before_migrations(&pool, app_data_dir, &db_path, &stamp).await?;
        log::info!("backed up database to {}", backup_path.display());
    }

    // Path is relative to CARGO_MANIFEST_DIR (src-tauri/), not to this file.
    sqlx::migrate!("./migrations").run(&pool).await?;
    // JT-38: job_cities is filled by the Rust parser, so after migrations
    // (a no-op unless the parser version changed or a job lacks rows).
    crate::cities::ensure(&pool).await?;

    Ok(pool)
}

/// Flushes any pending WAL frames into `data.sqlite`, copies it into
/// `backups/data-<stamp>.sqlite`, and prunes older backups beyond
/// `MAX_BACKUPS`.
async fn backup_before_migrations(
    pool: &SqlitePool,
    app_data_dir: &Path,
    db_path: &Path,
    stamp: &str,
) -> sqlx::Result<PathBuf> {
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(pool)
        .await?;
    copy_and_prune_backup(app_data_dir, db_path, stamp, MAX_BACKUPS).map_err(sqlx::Error::Io)
}

fn copy_and_prune_backup(
    app_data_dir: &Path,
    db_path: &Path,
    stamp: &str,
    keep: usize,
) -> std::io::Result<PathBuf> {
    let backups_dir = app_data_dir.join(BACKUPS_DIR);
    std::fs::create_dir_all(&backups_dir)?;

    let mut dest = backups_dir.join(format!("data-{stamp}.sqlite"));
    let mut seq = 1u32;
    while dest.exists() {
        dest = backups_dir.join(format!("data-{stamp}-{seq:02}.sqlite"));
        seq += 1;
    }

    std::fs::copy(db_path, &dest)?;
    prune_backups(&backups_dir, keep)?;
    Ok(dest)
}

fn prune_backups(backups_dir: &Path, keep: usize) -> std::io::Result<()> {
    let mut backups: Vec<(String, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(backups_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(stem) = name.strip_prefix("data-").and_then(|s| s.strip_suffix(".sqlite")) {
            // Sort by stem (without `.sqlite`) so `data-<ts>` sorts before
            // `data-<ts>-01` (since `'-'` < `'.'` in ASCII).
            backups.push((stem.to_string(), path));
        }
    }

    backups.sort_by(|a, b| a.0.cmp(&b.0));
    if backups.len() > keep {
        for (_, old_path) in &backups[..backups.len() - keep] {
            std::fs::remove_file(old_path)?;
        }
    }
    Ok(())
}

/// Formats a `SystemTime` as UTC `YYYY-MM-DDTHH-MM-SSZ` (filesystem-safe
/// ISO-8601 that sorts chronologically). Uses Howard Hinnant's civil-from-days
/// conversion to avoid pulling in a date/time crate.
fn format_utc_timestamp(now: SystemTime) -> String {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y = if m <= 2 { y + 1 } else { y };

    format!("{y:04}-{m:02}-{d:02}T{hour:02}-{minute:02}-{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No `tempfile` crate on hand, so a PID + timestamp-suffixed dir under
    /// the OS temp dir stands in for one; cleaned up at the end of the test.
    fn scratch_dir() -> std::path::PathBuf {
        let unique = format!(
            "job-trackwsp-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        std::env::temp_dir().join(unique)
    }

    #[test]
    fn connect_creates_db_and_runs_migrations() {
        let dir = scratch_dir();
        let pool = tauri::async_runtime::block_on(connect(&dir)).expect("connect");

        assert!(dir.join(DB_FILENAME).exists());
        assert!(!dir.join(BACKUPS_DIR).exists());

        let tables: Vec<String> = tauri::async_runtime::block_on(async {
            sqlx::query_scalar(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '_sqlx_%' ORDER BY name",
            )
            .fetch_all(&pool)
            .await
            .expect("list tables")
        });
        assert_eq!(
            tables,
            vec![
                "application_events",
                "applications",
                "email_matches",
                "emails",
                "extractions",
                "job_cities",
                "job_notes",
                "jobs",
                "llm_match_hints",
                "settings",
            ]
        );

        // Foreign keys pragma is per-connection, not persisted — confirm the
        // option actually took on this pool rather than trusting the builder.
        let fk_on: i64 = tauri::async_runtime::block_on(async {
            sqlx::query_scalar("PRAGMA foreign_keys")
                .fetch_one(&pool)
                .await
                .expect("read pragma")
        });
        assert_eq!(fk_on, 1);

        drop(pool);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn connect_backs_up_existing_db_before_migrations() {
        let dir = scratch_dir();
        let pool = tauri::async_runtime::block_on(connect(&dir)).expect("first connect");
        tauri::async_runtime::block_on(async {
            sqlx::query("INSERT INTO settings (key, value) VALUES ('sentinel', 'before-backup')")
                .execute(&pool)
                .await
                .expect("insert sentinel");
        });
        drop(pool);

        // Second connect sees existing data.sqlite and must copy it to backups/.
        let pool2 = tauri::async_runtime::block_on(connect(&dir)).expect("second connect");
        drop(pool2);

        let backups_dir = dir.join(BACKUPS_DIR);
        let entries: Vec<PathBuf> = std::fs::read_dir(&backups_dir)
            .expect("read backups dir")
            .map(|e| e.expect("entry").path())
            .collect();
        assert_eq!(entries.len(), 1);
        let name = entries[0].file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("data-") && name.ends_with(".sqlite"), "unexpected name: {name}");

        // Open the backup file itself and confirm the WAL-written sentinel survived.
        let backup_val: String = tauri::async_runtime::block_on(async {
            let opts = SqliteConnectOptions::from_str(&entries[0].to_string_lossy())
                .unwrap()
                .read_only(true);
            let backup_pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(opts)
                .await
                .expect("open backup");
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'sentinel'")
                .fetch_one(&backup_pool)
                .await
                .expect("read sentinel from backup")
        });
        assert_eq!(backup_val, "before-backup");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backups_keep_only_last_10_and_leave_other_files_alone() {
        let dir = scratch_dir();
        std::fs::create_dir_all(dir.join(BACKUPS_DIR)).unwrap();
        let db_path = dir.join(DB_FILENAME);
        std::fs::write(&db_path, b"sqlite-placeholder").unwrap();

        // An unrelated file in backups/ should never be deleted.
        let unrelated = dir.join(BACKUPS_DIR).join("keep-me.txt");
        std::fs::write(&unrelated, b"user note").unwrap();

        for day in 1..=12 {
            let stamp = format!("2026-12-{day:02}T12-00-00Z");
            copy_and_prune_backup(&dir, &db_path, &stamp, MAX_BACKUPS).unwrap();
        }

        let mut remaining: Vec<String> = std::fs::read_dir(dir.join(BACKUPS_DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_str().unwrap().to_string())
            .filter(|n| n.starts_with("data-") && n.ends_with(".sqlite"))
            .collect();
        remaining.sort();

        assert_eq!(remaining.len(), 10);
        assert_eq!(remaining.first().unwrap(), "data-2026-12-03T12-00-00Z.sqlite");
        assert_eq!(remaining.last().unwrap(), "data-2026-12-12T12-00-00Z.sqlite");
        assert!(unrelated.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_second_backups_disambiguate_and_prune_oldest_first() {
        let dir = scratch_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join(DB_FILENAME);
        std::fs::write(&db_path, b"sqlite-placeholder").unwrap();

        let stamp = "2026-12-18T18-00-00Z";
        let first = copy_and_prune_backup(&dir, &db_path, stamp, 2).unwrap();
        let second = copy_and_prune_backup(&dir, &db_path, stamp, 2).unwrap();
        let third = copy_and_prune_backup(&dir, &db_path, stamp, 2).unwrap();

        assert_ne!(first, second);
        assert_ne!(second, third);
        assert!(!first.exists(), "oldest backup should be pruned");
        assert!(second.exists());
        assert!(third.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_data_dir_respects_override_and_falls_back() {
        let default = PathBuf::from("/default/app-data");
        assert_eq!(resolve_data_dir_from(None, Some("/home/u"), default.clone()), default);
        assert_eq!(resolve_data_dir_from(Some(""), Some("/home/u"), default.clone()), default);
        assert_eq!(resolve_data_dir_from(Some("   "), Some("/home/u"), default.clone()), default);
        assert_eq!(
            resolve_data_dir_from(Some("/tmp/jt-b-data"), Some("/home/u"), default.clone()),
            PathBuf::from("/tmp/jt-b-data")
        );
        assert_eq!(
            resolve_data_dir_from(Some(" ~/jt-copy "), Some("/home/u"), default.clone()),
            PathBuf::from("/home/u/jt-copy")
        );
        assert_eq!(
            resolve_data_dir_from(Some("~"), Some("/home/u"), default),
            PathBuf::from("/home/u")
        );
    }

    #[test]
    fn format_utc_timestamp_matches_known_dates() {
        use std::time::Duration;

        assert_eq!(format_utc_timestamp(UNIX_EPOCH), "1970-01-01T00-00-00Z");
        // 2024-02-29T23:59:59Z (leap day) = 1709251199
        assert_eq!(
            format_utc_timestamp(UNIX_EPOCH + Duration::from_secs(1_709_251_199)),
            "2024-02-29T23-59-59Z"
        );
        // 2026-12-18T23:08:44Z = 1797635324
        assert_eq!(
            format_utc_timestamp(UNIX_EPOCH + Duration::from_secs(1_797_635_324)),
            "2026-12-18T23-08-44Z"
        );
    }
}
