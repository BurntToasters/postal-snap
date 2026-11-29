//! Mail storage root selection and one-time legacy migration.

use std::path::{Path, PathBuf};
use std::{fmt, io};

use tauri::Manager;

const DATABASE_FILE: &str = "postal-snap.sqlite3";
const WAL_FILE: &str = "postal-snap.sqlite3-wal";
const SHM_FILE: &str = "postal-snap.sqlite3-shm";
const MIGRATION_MARKER: &str = ".postal-snap-mail-migration-v1";
const MIGRATION_MARKER_CONTENT: &[u8] = b"postal-snap-mail-migration-v1\n";
pub const ATTACHMENT_DIR: &str = "draft-attachments";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationError {
    /// The complete legacy profile is still available for a safe fallback.
    LegacySafe,
    /// Migration state is split or ambiguous; normal storage must stay closed.
    RecoveryRequired,
}

impl fmt::Display for MigrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LegacySafe => write!(
                f,
                "Could not move mail data; the previous profile is complete."
            ),
            Self::RecoveryRequired => write!(
                f,
                "Mail data migration needs recovery. Postal Snap did not open or delete your mail data. Restart Postal Snap after checking that the disk is available."
            ),
        }
    }
}

impl std::error::Error for MigrationError {}

/// Directory that holds the mail database, downloaded bodies, and draft
/// attachments. Windows keeps this out of the roaming profile, which can be
/// synced at logon and is a poor fit for a multi-gigabyte WAL database.
pub fn mail_data_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    {
        app.path()
            .app_local_data_dir()
            .map_err(|error| error.to_string())
    }
    #[cfg(not(target_os = "windows"))]
    {
        app.path().app_data_dir().map_err(|error| error.to_string())
    }
}

/// Move a legacy roaming database (and its WAL companions and attachment
/// directory) into the new location. Returns `Ok(true)` when files moved.
///
/// A journal marker identifies interrupted moves for resumption; the database
/// moves last. Ambiguous or incomplete state returns `RecoveryRequired` so
/// startup can keep both locations closed. An existing target database is not replaced.
pub fn migrate_legacy_mail_data(legacy: &Path, target: &Path) -> Result<bool, MigrationError> {
    migrate_with(legacy, target, |from, to| std::fs::rename(from, to))
}

fn migrate_with<F>(legacy: &Path, target: &Path, mut rename: F) -> Result<bool, MigrationError>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    if legacy == target {
        return Ok(false);
    }

    let target_database = target.join(DATABASE_FILE);
    if entry_exists(&target_database)? {
        if std::fs::symlink_metadata(&target_database)
            .map(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
            .unwrap_or(false)
        {
            let _ = std::fs::remove_file(target.join(MIGRATION_MARKER));
            return Ok(false);
        }
        return Err(MigrationError::RecoveryRequired);
    }
    let legacy_database = legacy.join(DATABASE_FILE);
    if !entry_exists(&legacy_database)? {
        return if entry_exists(&target.join(MIGRATION_MARKER))? || target_has_partial_data(target) {
            Err(MigrationError::RecoveryRequired)
        } else {
            Ok(false)
        };
    }
    if !std::fs::symlink_metadata(&legacy_database)
        .map(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(MigrationError::RecoveryRequired);
    }

    std::fs::create_dir_all(target).map_err(|_| MigrationError::RecoveryRequired)?;
    remove_empty_target_attachments(target)?;

    let marker_path = target.join(MIGRATION_MARKER);
    let journaled = match std::fs::symlink_metadata(&marker_path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
            if matches!(
                std::fs::read(&marker_path),
                Ok(contents) if contents == MIGRATION_MARKER_CONTENT
            ) {
                true
            } else {
                return Err(MigrationError::RecoveryRequired);
            }
        }
        Ok(_) => return Err(MigrationError::RecoveryRequired),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(_) => return Err(MigrationError::RecoveryRequired),
    };
    if !journaled {
        if target_has_partial_data(target) {
            return Err(MigrationError::RecoveryRequired);
        }
        if create_migration_marker(&marker_path).is_err() {
            return Err(MigrationError::LegacySafe);
        }
    }

    let mut steps = Vec::new();
    let mut had_staged_component = false;
    for name in [WAL_FILE, SHM_FILE, ATTACHMENT_DIR, DATABASE_FILE] {
        let source = legacy.join(name);
        let destination = target.join(name);
        let source_exists = entry_exists(&source)?;
        let destination_exists = entry_exists(&destination)?;
        if (source_exists && !valid_migration_entry(&source, name))
            || (destination_exists && !valid_migration_entry(&destination, name))
        {
            return Err(MigrationError::RecoveryRequired);
        }
        if source_exists && destination_exists {
            if name == ATTACHMENT_DIR && is_empty_directory(&destination) {
                std::fs::remove_dir(&destination).map_err(|_| MigrationError::RecoveryRequired)?;
            } else {
                return Err(MigrationError::RecoveryRequired);
            }
        } else if source_exists {
            steps.push(name);
        } else if destination_exists {
            had_staged_component = true;
        }
    }

    let mut moved: Vec<&str> = Vec::new();
    for name in steps {
        if rename(&legacy.join(name), &target.join(name)).is_err() {
            let restored = restore(legacy, target, &moved, &mut rename);
            return if restored && !had_staged_component {
                let _ = std::fs::remove_file(&marker_path);
                Err(MigrationError::LegacySafe)
            } else {
                Err(MigrationError::RecoveryRequired)
            };
        }
        moved.push(name);
    }
    let _ = std::fs::remove_file(&marker_path);
    Ok(true)
}

fn entry_exists(path: &Path) -> Result<bool, MigrationError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(MigrationError::RecoveryRequired),
    }
}

fn valid_migration_entry(path: &Path, name: &str) -> bool {
    std::fs::symlink_metadata(path)
        .map(|metadata| {
            if metadata.file_type().is_symlink() {
                return false;
            }
            if name == ATTACHMENT_DIR {
                metadata.is_dir()
            } else {
                metadata.is_file()
            }
        })
        .unwrap_or(false)
}

fn target_has_partial_data(target: &Path) -> bool {
    [WAL_FILE, SHM_FILE]
        .into_iter()
        .any(|name| entry_exists(&target.join(name)).unwrap_or(true))
        || (entry_exists(&target.join(ATTACHMENT_DIR)).unwrap_or(true)
            && !is_empty_directory(&target.join(ATTACHMENT_DIR)))
}

fn is_empty_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
        .unwrap_or(false)
        && std::fs::read_dir(path)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false)
}

fn remove_empty_target_attachments(target: &Path) -> Result<(), MigrationError> {
    let path = target.join(ATTACHMENT_DIR);
    if is_empty_directory(&path) {
        std::fs::remove_dir(path).map_err(|_| MigrationError::RecoveryRequired)?;
    }
    Ok(())
}

fn create_migration_marker(path: &Path) -> io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut marker = options.open(path)?;
    use std::io::Write as _;
    let result = marker
        .write_all(MIGRATION_MARKER_CONTENT)
        .and_then(|()| marker.sync_all());
    drop(marker);
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// Move already-moved entries back to the legacy folder, newest first.
fn restore<F>(legacy: &Path, target: &Path, moved: &[&str], rename: &mut F) -> bool
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let mut restored = true;
    for name in moved.iter().rev() {
        if rename(&target.join(name), &legacy.join(name)).is_err() {
            restored = false;
        }
    }
    restored
}

#[cfg(test)]
mod tests {
    use super::*;

    // Failure modes covered by these tests:
    // 1. The WAL rename fails first: nothing moves, legacy intact, retry works.
    // 2. The SHM rename fails after the WAL moved: the WAL is restored, retry works.
    // 3. A failed rollback leaves a journal and is resumed before the database
    //    can be opened from either location.
    // 4. The database rename (commit step) fails: everything is restored and
    //    no target database is created, so legacy data is never hidden.
    // 5. A target database already exists: never overwritten, no moves.
    // 6. Unjournaled target companions are ambiguous and refused.
    // 7. No legacy database: no-op.

    /// A rename that fails only when the source file has the given name.
    fn fail_on(name: &'static str) -> impl FnMut(&Path, &Path) -> std::io::Result<()> {
        move |from: &Path, to: &Path| {
            if from.file_name().and_then(|value| value.to_str()) == Some(name) {
                Err(std::io::Error::other("simulated lock"))
            } else {
                std::fs::rename(from, to)
            }
        }
    }

    fn legacy_fixture(root: &Path) -> (PathBuf, PathBuf) {
        let legacy = root.join("roaming");
        let target = root.join("local");
        std::fs::create_dir_all(legacy.join(ATTACHMENT_DIR)).unwrap();
        std::fs::write(legacy.join(DATABASE_FILE), b"db").unwrap();
        std::fs::write(legacy.join(WAL_FILE), b"wal").unwrap();
        std::fs::write(legacy.join(SHM_FILE), b"shm").unwrap();
        std::fs::write(legacy.join("draft-attachments/a.bin"), b"attachment").unwrap();
        (legacy, target)
    }

    fn assert_legacy_intact(legacy: &Path, target: &Path) {
        assert_eq!(std::fs::read(legacy.join(DATABASE_FILE)).unwrap(), b"db");
        assert_eq!(std::fs::read(legacy.join(WAL_FILE)).unwrap(), b"wal");
        assert_eq!(std::fs::read(legacy.join(SHM_FILE)).unwrap(), b"shm");
        assert!(legacy.join("draft-attachments/a.bin").exists());
        assert!(!target.join(DATABASE_FILE).exists());
        assert!(!target.join(WAL_FILE).exists());
        assert!(!target.join(SHM_FILE).exists());
    }

    #[test]
    fn migrates_legacy_database_attachments_and_wal_once() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("roaming");
        let target = root.path().join("local");
        std::fs::create_dir_all(legacy.join("draft-attachments")).unwrap();
        std::fs::write(legacy.join(DATABASE_FILE), b"db").unwrap();
        std::fs::write(legacy.join("postal-snap.sqlite3-wal"), b"wal").unwrap();
        std::fs::write(legacy.join("draft-attachments/a.bin"), b"attachment").unwrap();

        assert!(migrate_legacy_mail_data(&legacy, &target).unwrap());

        assert!(target.join(DATABASE_FILE).exists());
        assert!(target.join("postal-snap.sqlite3-wal").exists());
        assert!(target.join("draft-attachments/a.bin").exists());
        assert!(!legacy.join(DATABASE_FILE).exists());

        // A second run must not clobber the migrated copy.
        std::fs::write(target.join(DATABASE_FILE), b"newer").unwrap();
        assert!(!migrate_legacy_mail_data(&legacy, &target).unwrap());
        assert_eq!(std::fs::read(target.join(DATABASE_FILE)).unwrap(), b"newer");
    }

    #[test]
    fn wal_rename_failure_keeps_legacy_and_retries_next_run() {
        let root = tempfile::tempdir().unwrap();
        let (legacy, target) = legacy_fixture(root.path());

        let result = migrate_with(&legacy, &target, fail_on(WAL_FILE));
        assert!(result.is_err());
        assert_legacy_intact(&legacy, &target);

        assert!(migrate_legacy_mail_data(&legacy, &target).unwrap());
        assert!(target.join(DATABASE_FILE).exists());
        assert!(target.join(WAL_FILE).exists());
        assert!(target.join("draft-attachments/a.bin").exists());
    }

    #[test]
    fn shm_failure_after_wal_restores_wal_and_retries_next_run() {
        let root = tempfile::tempdir().unwrap();
        let (legacy, target) = legacy_fixture(root.path());

        let result = migrate_with(&legacy, &target, fail_on(SHM_FILE));
        assert!(result.is_err());
        assert_legacy_intact(&legacy, &target);

        assert!(migrate_legacy_mail_data(&legacy, &target).unwrap());
        assert!(target.join(DATABASE_FILE).exists());
    }

    #[test]
    fn database_rename_failure_restores_everything_and_creates_no_target_db() {
        let root = tempfile::tempdir().unwrap();
        let (legacy, target) = legacy_fixture(root.path());

        let result = migrate_with(&legacy, &target, fail_on(DATABASE_FILE));
        assert!(result.is_err());
        assert_legacy_intact(&legacy, &target);
        assert!(!target.join("draft-attachments").exists());
    }

    #[test]
    fn stray_target_companions_block_migration_without_moving() {
        let root = tempfile::tempdir().unwrap();
        let (legacy, target) = legacy_fixture(root.path());
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join(WAL_FILE), b"stale").unwrap();

        assert!(migrate_legacy_mail_data(&legacy, &target).is_err());
        assert_eq!(std::fs::read(legacy.join(WAL_FILE)).unwrap(), b"wal");
        assert!(!target.join(DATABASE_FILE).exists());
    }

    #[test]
    fn existing_target_database_is_never_overwritten() {
        let root = tempfile::tempdir().unwrap();
        let (legacy, target) = legacy_fixture(root.path());
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join(DATABASE_FILE), b"current").unwrap();

        assert!(!migrate_with(&legacy, &target, fail_on(DATABASE_FILE)).unwrap());
        assert_eq!(
            std::fs::read(target.join(DATABASE_FILE)).unwrap(),
            b"current"
        );
        assert_eq!(std::fs::read(legacy.join(WAL_FILE)).unwrap(), b"wal");
    }

    #[test]
    fn restore_failure_is_reported_as_error() {
        let root = tempfile::tempdir().unwrap();
        let (legacy, target) = legacy_fixture(root.path());
        // The database rename fails, and every rollback rename fails too.
        let result = migrate_with(&legacy, &target, |from: &Path, to: &Path| {
            if to.starts_with(&legacy)
                || from.file_name().and_then(|v| v.to_str()) == Some(DATABASE_FILE)
            {
                Err(std::io::Error::other("simulated lock"))
            } else {
                std::fs::rename(from, to)
            }
        });
        assert_eq!(result.unwrap_err(), MigrationError::RecoveryRequired);
    }

    #[test]
    fn journaled_partial_migration_resumes_before_target_can_open() {
        let root = tempfile::tempdir().unwrap();
        let (legacy, target) = legacy_fixture(root.path());
        let result = migrate_with(&legacy, &target, |from: &Path, to: &Path| {
            if from.file_name().and_then(|value| value.to_str()) == Some(SHM_FILE)
                || to.starts_with(&legacy)
            {
                Err(std::io::Error::other("simulated interrupted restore"))
            } else {
                std::fs::rename(from, to)
            }
        });

        assert_eq!(result.unwrap_err(), MigrationError::RecoveryRequired);
        assert!(!target.join(DATABASE_FILE).exists());
        assert!(target.join(WAL_FILE).exists());
        assert!(target.join(MIGRATION_MARKER).exists());

        assert!(migrate_legacy_mail_data(&legacy, &target).unwrap());
        assert!(target.join(DATABASE_FILE).exists());
        assert!(target.join(WAL_FILE).exists());
        assert!(target.join(SHM_FILE).exists());
        assert_eq!(
            std::fs::read(target.join("draft-attachments/a.bin")).unwrap(),
            b"attachment"
        );
        assert!(!target.join(MIGRATION_MARKER).exists());
        assert!(!legacy.join(DATABASE_FILE).exists());
    }

    #[test]
    fn failed_rollback_resumes_sqlite_wal_and_keeps_drafts_outbox_and_attachments() {
        use rusqlite::{Connection, FileControl};

        let root = tempfile::tempdir().unwrap();
        let seed = root.path().join("seed");
        let legacy = root.path().join("roaming");
        let target = root.path().join("local");
        std::fs::create_dir_all(&seed).unwrap();
        std::fs::create_dir_all(legacy.join(ATTACHMENT_DIR)).unwrap();
        let database = seed.join(DATABASE_FILE);

        // Put the schema in the main database, then commit the data with WAL
        // persistence enabled so closing the fixture leaves WAL-only rows.
        let schema = Connection::open(&database).unwrap();
        schema
            .execute_batch(
                "CREATE TABLE drafts (id TEXT PRIMARY KEY, body TEXT, attachment_id TEXT);
                 CREATE TABLE outbox (id TEXT PRIMARY KEY, body TEXT, attachment_id TEXT);",
            )
            .unwrap();
        schema.close().unwrap();

        let writer = Connection::open(&database).unwrap();
        writer
            .query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
            .unwrap();
        writer
            .execute_batch("PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        let reader = Connection::open(&database).unwrap();
        reader.execute_batch("BEGIN;").unwrap();
        let baseline_drafts: i64 = reader
            .query_row("SELECT COUNT(*) FROM drafts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(baseline_drafts, 0);
        let mut persist_wal = 1;
        writer
            .file_control(Some("main"), FileControl::PersistWal(&mut persist_wal))
            .unwrap();
        writer
            .execute(
                "INSERT INTO drafts (id, body, attachment_id) VALUES (?1, ?2, ?3)",
                ("draft-marker", "committed draft body", "draft-marker.bin"),
            )
            .unwrap();
        writer
            .execute(
                "INSERT INTO outbox (id, body, attachment_id) VALUES (?1, ?2, ?3)",
                ("outbox-marker", "committed outbox body", "draft-marker.bin"),
            )
            .unwrap();
        writer.close().unwrap();

        let seed_wal = seed.join(WAL_FILE);
        assert!(seed_wal.is_file());
        let main_only = root.path().join("main-only.sqlite3");
        std::fs::copy(&database, &main_only).unwrap();
        let main_reader = Connection::open(&main_only).unwrap();
        let marker_count: i64 = main_reader
            .query_row("SELECT COUNT(*) FROM drafts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(marker_count, 0, "draft marker must be WAL-only");
        let outbox_marker_count: i64 = main_reader
            .query_row("SELECT COUNT(*) FROM outbox", [], |row| row.get(0))
            .unwrap();
        assert_eq!(outbox_marker_count, 0, "outbox marker must be WAL-only");
        main_reader.close().unwrap();

        // Copy the closed-file migration fixture while the reader pins the
        // pre-commit snapshot, then release all SQLite handles before rename.
        std::fs::copy(&database, legacy.join(DATABASE_FILE)).unwrap();
        std::fs::copy(&seed_wal, legacy.join(WAL_FILE)).unwrap();
        reader.close().unwrap();
        let legacy_wal = legacy.join(WAL_FILE);
        assert!(legacy_wal.is_file());

        let attachment = b"matching draft and outbox attachment bytes";
        std::fs::write(
            legacy.join(ATTACHMENT_DIR).join("draft-marker.bin"),
            attachment,
        )
        .unwrap();

        // Interruption after WAL staging plus a failed rollback leaves split
        // data. Startup must refuse to open it, then the journaled retry must
        // finish moving the same set before any database reopen.
        let result = migrate_with(&legacy, &target, |from: &Path, to: &Path| {
            if from == legacy.join(ATTACHMENT_DIR) {
                Err(std::io::Error::other("simulated interruption"))
            } else if to.starts_with(&legacy)
                && from.file_name().and_then(|value| value.to_str()) == Some(WAL_FILE)
            {
                Err(std::io::Error::other("simulated rollback failure"))
            } else {
                std::fs::rename(from, to)
            }
        });
        assert_eq!(result.unwrap_err(), MigrationError::RecoveryRequired);
        assert!(!target.join(DATABASE_FILE).exists());
        assert!(target.join(MIGRATION_MARKER).is_file());
        assert!(legacy.join(DATABASE_FILE).is_file());
        assert!(target.join(WAL_FILE).is_file());
        assert_eq!(
            std::fs::read(legacy.join(ATTACHMENT_DIR).join("draft-marker.bin")).unwrap(),
            attachment
        );

        assert!(migrate_legacy_mail_data(&legacy, &target).unwrap());
        for _ in 0..2 {
            let reopened = Connection::open(target.join(DATABASE_FILE)).unwrap();
            let draft: (String, String) = reopened
                .query_row(
                    "SELECT body, attachment_id FROM drafts WHERE id='draft-marker'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            let outbox: (String, String) = reopened
                .query_row(
                    "SELECT body, attachment_id FROM outbox WHERE id='outbox-marker'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                draft,
                ("committed draft body".into(), "draft-marker.bin".into())
            );
            assert_eq!(
                outbox,
                ("committed outbox body".into(), "draft-marker.bin".into())
            );
            reopened.close().unwrap();
            assert_eq!(
                std::fs::read(target.join(ATTACHMENT_DIR).join("draft-marker.bin")).unwrap(),
                attachment
            );
        }
        assert!(!target.join(MIGRATION_MARKER).exists());
        assert!(!legacy.join(DATABASE_FILE).exists());
    }

    #[test]
    fn skips_when_no_legacy_database_exists() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("roaming");
        let target = root.path().join("local");
        std::fs::create_dir_all(&legacy).unwrap();
        assert!(!migrate_legacy_mail_data(&legacy, &target).unwrap());
        assert!(!target.join(DATABASE_FILE).exists());
    }
}
