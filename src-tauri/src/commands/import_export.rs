use std::{
    collections::HashMap,
    fs::File,
    future::Future,
    io::{BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock, PoisonError,
    },
};

use serde::Serialize;
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_dialog::DialogExt;
use tokio::{io::AsyncWriteExt, sync::mpsc};

use super::messages::{ensure_message_content_for, Need};
use super::{wake, AppState, CommandResult};
use crate::{
    bounded_file::{self, BoundedFileError},
    download_mark,
    mail::{self, failure::FailureKind},
    mbox::{self, MboxError, MboxReader, Record, MAX_EXPORT_BYTES, MAX_IMPORT_BYTES, MAX_RECORDS},
    models::MessageSummary,
};

/// Messages per IMAP APPEND batch.
const APPEND_BATCH: usize = 50;
/// Bytes per batch, so 50 large messages cannot hold gigabytes at once.
const BATCH_BYTES: usize = 32 * 1024 * 1024;
const PROGRESS_STEP: u32 = 20;

type Registry = Mutex<HashMap<String, Arc<AtomicBool>>>;

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn locked_registry() -> std::sync::MutexGuard<'static, HashMap<String, Arc<AtomicBool>>> {
    registry().lock().unwrap_or_else(PoisonError::into_inner)
}

/// One running export or import. Dropping it removes it from the registry.
struct Operation {
    id: String,
    cancel: Arc<AtomicBool>,
}

impl Operation {
    fn start() -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        locked_registry().insert(id.clone(), cancel.clone());
        Self { id, cancel }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}

impl Drop for Operation {
    fn drop(&mut self) {
        locked_registry().remove(&self.id);
    }
}

/// Unknown or finished ids are ignored, so a late cancel is harmless.
fn cancel_operation(id: &str) {
    if let Some(flag) = locked_registry().get(id) {
        flag.store(true, Ordering::SeqCst);
    }
}

fn check_cancelled(operation: &Operation, action: &str) -> Result<(), String> {
    if operation.cancelled() {
        Err(format!("{action} was cancelled."))
    } else {
        Ok(())
    }
}

fn io_failure() -> String {
    MboxError::Io.to_string()
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MboxExportResult {
    /// None when the save dialog was dismissed; nothing ran.
    pub operation_id: Option<String>,
    pub exported: u32,
    pub skipped: u32,
    pub committed: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MboxImportResult {
    /// None when the open dialog was dismissed; nothing ran.
    pub operation_id: Option<String>,
    /// APPEND commands with a confirmed successful server response.
    pub confirmed: u32,
    pub skipped: u32,
    /// APPEND commands whose server outcome could not be confirmed.
    pub uncertain: u32,
    pub cancelled: bool,
    pub partial_failure: bool,
}

#[derive(Debug)]
struct ExportAttempt {
    exported: u32,
    skipped: u32,
    complete: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct ExportFinish {
    exported: u32,
    skipped: u32,
    committed: bool,
}

struct ExportJob<'a> {
    account: &'a crate::models::AccountRecord,
    mailbox_name: &'a str,
    mailbox_id: i64,
    messages: Vec<MessageSummary>,
    initial_snapshot: mail::append::MailboxUidSnapshot,
}

#[derive(Default)]
struct ImportCounts {
    confirmed: u32,
    skipped: u32,
    uncertain: u32,
    cancelled: bool,
    partial_failure: bool,
}

impl ImportCounts {
    fn record_append_failure(&mut self, failure: mail::append::AppendFailure) {
        self.confirmed = self.confirmed.saturating_add(failure.confirmed);
        self.uncertain = self.uncertain.saturating_add(failure.uncertain);
        self.cancelled |= failure.cancelled;
        self.partial_failure |= failure.partial_failure;
    }

    fn result(self, operation_id: Option<String>) -> MboxImportResult {
        MboxImportResult {
            operation_id,
            confirmed: self.confirmed,
            skipped: self.skipped,
            uncertain: self.uncertain,
            cancelled: self.cancelled,
            partial_failure: self.partial_failure,
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct MboxProgress {
    operation_id: String,
    done: u32,
    total: u32,
}

fn report(app: &AppHandle, operation: &Operation, done: u32, total: u32) {
    if done.is_multiple_of(PROGRESS_STEP) || done >= total {
        let _ = app.emit(
            "mbox-progress",
            MboxProgress {
                operation_id: operation.id.clone(),
                done,
                total,
            },
        );
    }
}

async fn snapshot_after_destination<T, E, F, Fut>(
    destination: Option<PathBuf>,
    snapshot: F,
) -> Result<Option<(PathBuf, T)>, E>
where
    F: FnOnce(&Path) -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let Some(destination) = destination else {
        return Ok(None);
    };
    let snapshot = snapshot(&destination).await?;
    Ok(Some((destination, snapshot)))
}

#[tauri::command]
pub async fn export_mailbox_mbox(
    account_id: String,
    mailbox_id: i64,
    app: AppHandle,
    state: State<'_, AppState>,
) -> CommandResult<MboxExportResult> {
    let account = state.db.account(&account_id)?;
    let (owner, mailbox_name) = state.db.mailbox(mailbox_id)?;
    if owner != account_id {
        return Err("That mailbox does not belong to this account.".into());
    }
    if state
        .db
        .mailbox_has_pending_transfer(&account_id, mailbox_id)?
    {
        return Err("Finish or review pending mailbox moves before exporting this mailbox.".into());
    }
    let messages = state
        .db
        .export_mailbox_messages(mailbox_id, MAX_RECORDS as u32 + 1)?;
    if messages.len() > MAX_RECORDS {
        return Err(
            "This mailbox has too many messages to export at once. The limit is 10,000.".into(),
        );
    }
    let sync_meta = state.db.mailbox_sync_meta(mailbox_id)?;
    let destination = pick_export_destination(&app).await?;
    let state_ref: &AppState = &state;
    let account_ref = &account;
    let mailbox_name_ref = mailbox_name.as_str();
    let Some((path, (destination_snapshot, server_snapshot))) =
        snapshot_after_destination(destination, |path| {
            let path = path.to_path_buf();
            async move {
                let destination_snapshot =
                    tokio::task::spawn_blocking(move || bounded_file::snapshot_destination(&path))
                        .await
                        .map_err(|_| io_failure())?
                        .map_err(|_| io_failure())?;
                let server_snapshot =
                    current_server_uid_snapshot(state_ref, account_ref, mailbox_name_ref).await?;
                Ok::<_, String>((destination_snapshot, server_snapshot))
            }
        })
        .await?
    else {
        return Ok(MboxExportResult {
            operation_id: None,
            exported: 0,
            skipped: 0,
            committed: false,
        });
    };
    let local_uids: Vec<_> = messages.iter().map(|message| message.uid).collect();
    if !export_snapshot_matches(
        sync_meta.uid_validity,
        server_snapshot.uid_validity,
        &local_uids,
        &server_snapshot.uids,
    ) {
        return Err(
            "This mailbox is not fully cached or changed during export. Sync all mail and try again."
                .into(),
        );
    }
    let total = server_snapshot.uids.len() as u32;
    let (stage, file) = create_export_temp(&path).await?;
    let operation = Operation::start();
    let outcome = export_messages(
        &app,
        &state,
        ExportJob {
            account: &account,
            mailbox_name: &mailbox_name,
            mailbox_id,
            messages,
            initial_snapshot: server_snapshot,
        },
        file,
        &operation,
        total,
    )
    .await;
    let outcome = finish_export(stage, &path, destination_snapshot, &operation, outcome).await?;
    if outcome.committed {
        download_mark::mark_downloaded(&path);
    }
    Ok(MboxExportResult {
        operation_id: Some(operation.id.clone()),
        exported: outcome.exported,
        skipped: outcome.skipped,
        committed: outcome.committed,
    })
}

/// Creates and secures a sibling stage, retaining its original open handle
/// until the commit decision.
async fn create_export_temp(
    destination: &Path,
) -> Result<(bounded_file::AtomicFileStage, tokio::fs::File), String> {
    let destination = destination.to_path_buf();
    let stage =
        tokio::task::spawn_blocking(move || bounded_file::create_private_stage(&destination))
            .await
            .map_err(|_| io_failure())?
            .map_err(|_| io_failure())?;
    let writer = stage.writer_file().map_err(|_| io_failure())?;
    Ok((stage, tokio::fs::File::from_std(writer)))
}

/// Commits only a complete export. The shared helper owns stage cleanup and
/// applies private permissions before the atomic replacement.
async fn finish_export(
    stage: bounded_file::AtomicFileStage,
    destination: &Path,
    snapshot: bounded_file::AtomicFileSnapshot,
    operation: &Operation,
    outcome: Result<ExportAttempt, String>,
) -> Result<ExportFinish, String> {
    let attempt = match outcome {
        Ok(attempt) => attempt,
        Err(error) => return Err(error),
    };
    if !attempt.complete || attempt.skipped > 0 {
        return Ok(ExportFinish {
            exported: attempt.exported,
            skipped: attempt.skipped,
            committed: false,
        });
    }
    if operation.cancelled() {
        return Err("Export was cancelled.".into());
    }
    let destination = destination.to_path_buf();
    let committed = tokio::task::spawn_blocking(move || {
        bounded_file::atomic_commit_stage(
            stage,
            &destination,
            snapshot,
            bounded_file::AtomicFilePolicy::Private,
        )
    })
    .await;
    let committed = match committed {
        Ok(result) => result.map_err(|_| io_failure()),
        Err(_) => return Err(io_failure()),
    };
    committed?;
    Ok(ExportFinish {
        exported: attempt.exported,
        skipped: attempt.skipped,
        committed: true,
    })
}

async fn pick_export_destination(app: &AppHandle) -> Result<Option<PathBuf>, String> {
    let picker = app.clone();
    let destination = tokio::task::spawn_blocking(move || {
        picker
            .dialog()
            .file()
            .set_file_name("Mailbox.mbox")
            .blocking_save_file()
    })
    .await
    .map_err(|_| "Could not open the save dialog.".to_string())?;
    let Some(destination) = destination else {
        return Ok(None);
    };
    destination
        .into_path()
        .map(Some)
        .map_err(|_| "Choose a valid save location.".to_string())
}

async fn current_server_uid_snapshot(
    state: &AppState,
    account: &crate::models::AccountRecord,
    mailbox_name: &str,
) -> Result<mail::append::MailboxUidSnapshot, String> {
    let _guard = state.lock_account(&account.summary.id).await?;
    let password = crate::oauth::session_secret(account).await?;
    mail::append::mailbox_uid_snapshot(account, &password, mailbox_name).await
}

fn export_snapshot_matches(
    expected_uid_validity: Option<u32>,
    server_uid_validity: u32,
    cached_uids: &[u32],
    server_uids: &[u32],
) -> bool {
    if expected_uid_validity != Some(server_uid_validity) || server_uid_validity == 0 {
        return false;
    }
    let mut cached = cached_uids.to_vec();
    cached.sort_unstable();
    cached == server_uids
}

/// Writes all cached mailbox members, including snoozed and pending-move
/// rows. A fresh server UID comparison before commit prevents stale snapshots
/// and recent-mode cache cutoffs from producing a partial replacement.
async fn export_messages(
    app: &AppHandle,
    state: &AppState,
    job: ExportJob<'_>,
    mut file: tokio::fs::File,
    operation: &Operation,
    total: u32,
) -> Result<ExportAttempt, String> {
    let ExportJob {
        account,
        mailbox_name,
        mailbox_id,
        messages,
        initial_snapshot,
    } = job;
    let mut exported = 0u32;
    let mut skipped = 0u32;
    let mut written = 0u64;
    let mut record = Vec::new();
    report(app, operation, 0, total);
    let mut complete = true;
    for item in &messages {
        check_cancelled(operation, "Export")?;
        let fetched = if item.size > mail::MAX_MESSAGE_BYTES as u64 {
            Err(())
        } else {
            match ensure_message_content_for(&account.summary.id, item.id, state, Need::Full).await
            {
                Ok(()) => Ok(()),
                Err(error)
                    if matches!(
                        error.kind,
                        FailureKind::Connection
                            | FailureKind::SignInRejected
                            | FailureKind::LocalStorage
                    ) =>
                {
                    skipped += 1;
                    complete = false;
                    report(app, operation, exported + skipped, total);
                    break;
                }
                Err(_) => Err(()),
            }
        };
        let raw = match fetched.and_then(|()| {
            state
                .db
                .raw_message(item.id, &account.summary.id)
                .map_err(|_| ())
        }) {
            Ok(raw) if raw.len() <= mail::MAX_MESSAGE_BYTES => raw,
            _ => {
                skipped += 1;
                complete = false;
                report(app, operation, exported + skipped, total);
                continue;
            }
        };
        record.clear();
        let len = mbox::write_record(&mut record, &raw, &mbox::asctime_for(&item.received_at))
            .map_err(|_| io_failure())?;
        written = written.saturating_add(len);
        if written > MAX_EXPORT_BYTES {
            return Err(MboxError::OutputTooLarge.to_string());
        }
        file.write_all(&record).await.map_err(|_| io_failure())?;
        exported += 1;
        report(app, operation, exported + skipped, total);
    }
    file.flush().await.map_err(|_| io_failure())?;
    drop(file);

    if complete {
        let stable: Result<bool, String> = async {
            if state
                .db
                .mailbox_has_pending_transfer(&account.summary.id, mailbox_id)?
            {
                return Ok(false);
            }
            let current = current_server_uid_snapshot(state, account, mailbox_name).await?;
            let current_messages = state
                .db
                .export_mailbox_messages(mailbox_id, MAX_RECORDS as u32 + 1)?;
            let current_uids: Vec<_> = current_messages.iter().map(|message| message.uid).collect();
            Ok(current_messages.len() <= MAX_RECORDS
                && initial_snapshot.uids == current.uids
                && export_snapshot_matches(
                    Some(initial_snapshot.uid_validity),
                    current.uid_validity,
                    &current_uids,
                    &current.uids,
                ))
        }
        .await;
        complete = matches!(stable, Ok(true));
    }

    Ok(ExportAttempt {
        exported,
        skipped,
        complete,
    })
}

#[tauri::command]
pub async fn import_mbox(
    account_id: String,
    mailbox_id: i64,
    app: AppHandle,
    state: State<'_, AppState>,
) -> CommandResult<MboxImportResult> {
    let account = state.db.account(&account_id)?;
    let (owner, mailbox_name) = state.db.mailbox(mailbox_id)?;
    if owner != account_id {
        return Err("That mailbox does not belong to this account.".into());
    }
    let Some(path) = pick_import_source(&app).await? else {
        return Ok(MboxImportResult {
            operation_id: None,
            confirmed: 0,
            skipped: 0,
            uncertain: 0,
            cancelled: false,
            partial_failure: false,
        });
    };
    let import_path = path.clone();
    let file = tokio::task::spawn_blocking(move || {
        bounded_file::open_regular_for_stream(&import_path, MAX_IMPORT_BYTES)
    })
    .await
    .map_err(|_| "Could not open the selected file.".to_string())?
    .map_err(|error| error.to_string())?;
    let operation = Operation::start();
    let counts = import_messages(
        &app,
        &state,
        &account,
        mailbox_id,
        &mailbox_name,
        file,
        &operation,
    )
    .await?;
    // Imported batches stay on the server; wake a sync so they appear.
    let _ = state.request(&account_id, wake::SYNC);
    Ok(counts.result(Some(operation.id.clone())))
}

async fn pick_import_source(app: &AppHandle) -> Result<Option<PathBuf>, String> {
    let picker = app.clone();
    let source = tokio::task::spawn_blocking(move || picker.dialog().file().blocking_pick_file())
        .await
        .map_err(|_| "Could not open the open dialog.".to_string())?;
    let Some(source) = source else {
        return Ok(None);
    };
    source
        .into_path()
        .map(Some)
        .map_err(|_| "Choose a valid file.".to_string())
}

/// Pass one: validate the mbox structure and count records. Nothing is
/// appended yet, so a bad or oversized file fails before any server change.
/// The file is rewound for pass two.
fn scan_records(mut file: File) -> Result<(File, u32), String> {
    let mut reader = MboxReader::new(BufReader::new((&mut file).take(MAX_IMPORT_BYTES + 1)));
    let mut count = 0u32;
    while reader
        .next_record()
        .map_err(|error| error.to_string())?
        .is_some()
    {
        count += 1;
    }
    let limit_left = reader.into_inner().get_ref().limit();
    if limit_left == 0 {
        return Err(BoundedFileError::TooLarge.to_string());
    }
    file.seek(SeekFrom::Start(0)).map_err(|_| io_failure())?;
    Ok((file, count))
}

#[derive(Default)]
struct Batch {
    messages: Vec<Vec<u8>>,
    bytes: usize,
    skipped: u32,
}

/// Pass two, on a blocking thread: parse each record and send batches. The
/// bounded channel keeps at most one batch waiting for the async side.
fn send_batches(
    file: File,
    sender: mpsc::Sender<Batch>,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    let mut reader = MboxReader::new(BufReader::new(file.take(MAX_IMPORT_BYTES + 1)));
    let mut batch = Batch::default();
    while let Some(record) = reader.next_record().map_err(|error| error.to_string())? {
        if cancel.load(Ordering::SeqCst) {
            let skipped = batch.skipped;
            send_batch(
                &sender,
                Batch {
                    skipped,
                    ..Batch::default()
                },
            )?;
            return Err("Import was cancelled.".into());
        }
        match record {
            Record::Message(raw)
                if matches!(
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        mail_parser::MessageParser::default().parse(&raw).is_some()
                    })),
                    Ok(true)
                ) =>
            {
                batch.bytes += raw.len();
                batch.messages.push(raw);
            }
            _ => batch.skipped += 1,
        }
        if batch.messages.len() >= APPEND_BATCH || batch.bytes >= BATCH_BYTES {
            send_batch(&sender, std::mem::take(&mut batch))?;
        }
    }
    if reader.into_inner().get_ref().limit() == 0 {
        return Err(BoundedFileError::TooLarge.to_string());
    }
    send_batch(&sender, batch)
}

fn send_batch(sender: &mpsc::Sender<Batch>, batch: Batch) -> Result<(), String> {
    // A closed channel means the async side stopped (cancel or APPEND failure).
    sender
        .blocking_send(batch)
        .map_err(|_| "Import stopped.".to_string())
}

/// Check the pre-picker destination after acquiring each batch lock.
pub(crate) fn validate_import_target(
    db: &crate::db::Database,
    account: &crate::models::AccountRecord,
    mailbox_id: i64,
    mailbox_name: &str,
) -> Result<(), String> {
    super::sync::validate_connection_identity(db, &account.summary.id, account)?;
    let (owner, current_name) = db.mailbox(mailbox_id)?;
    if owner != account.summary.id || current_name != mailbox_name {
        return Err("The import destination changed. Restart the import.".into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
/// APPEND under one account lock per batch, preserving partial outcomes.
async fn import_messages(
    app: &AppHandle,
    state: &AppState,
    account: &crate::models::AccountRecord,
    mailbox_id: i64,
    mailbox_name: &str,
    file: File,
    operation: &Operation,
) -> Result<ImportCounts, String> {
    let (file, total) = tokio::task::spawn_blocking(move || scan_records(file))
        .await
        .map_err(|_| io_failure())??;
    let account_id = &account.summary.id;
    let (sender, mut receiver) = mpsc::channel::<Batch>(1);
    let cancel = operation.cancel.clone();
    let reader = tokio::task::spawn_blocking(move || send_batches(file, sender, cancel));
    report(app, operation, 0, total);
    let mut counts = ImportCounts::default();
    let mut stopped = false;
    while let Some(batch) = receiver.recv().await {
        counts.skipped = counts.skipped.saturating_add(batch.skipped);
        if operation.cancelled() {
            counts.cancelled = true;
            report(app, operation, counts.confirmed + counts.skipped, total);
            continue;
        }
        if stopped {
            report(app, operation, counts.confirmed + counts.skipped, total);
            continue;
        }
        if !batch.messages.is_empty() {
            let guard = match state.lock_account(account_id).await {
                Ok(guard) => guard,
                Err(_) => {
                    counts.partial_failure = true;
                    stopped = true;
                    report(app, operation, counts.confirmed + counts.skipped, total);
                    continue;
                }
            };
            if operation.cancelled() {
                counts.cancelled = true;
                stopped = true;
                drop(guard);
                report(app, operation, counts.confirmed + counts.skipped, total);
                continue;
            }
            if validate_import_target(&state.db, account, mailbox_id, mailbox_name).is_err() {
                counts.partial_failure = true;
                stopped = true;
                drop(guard);
                report(app, operation, counts.confirmed + counts.skipped, total);
                continue;
            }
            let appended = match crate::oauth::session_secret(account).await {
                Ok(password) => {
                    mail::append::append_seen(
                        account,
                        &password,
                        mailbox_name,
                        &batch.messages,
                        &operation.cancel,
                    )
                    .await
                }
                Err(_) => Err(mail::append::AppendFailure {
                    confirmed: 0,
                    uncertain: 0,
                    cancelled: false,
                    partial_failure: true,
                }),
            };
            drop(guard);
            match appended {
                Ok(count) => counts.confirmed = counts.confirmed.saturating_add(count),
                Err(error) => {
                    counts.record_append_failure(error);
                    stopped = true;
                    report(app, operation, counts.confirmed + counts.skipped, total);
                    continue;
                }
            }
        }
        report(app, operation, counts.confirmed + counts.skipped, total);
    }
    // Closing the receiver lets the reader stop if it is still sending.
    drop(receiver);
    match reader.await {
        Ok(Ok(())) => {}
        Ok(Err(_)) if operation.cancelled() => counts.cancelled = true,
        Ok(Err(_)) => counts.partial_failure = true,
        Err(_) => counts.partial_failure = true,
    }
    Ok(counts)
}

#[tauri::command]
pub fn cancel_mbox_operation(operation_id: String) -> CommandResult<()> {
    // Parse before lookup so arbitrary text never reaches the registry.
    uuid::Uuid::parse_str(&operation_id)
        .map_err(|_| "That operation is not running.".to_string())?;
    cancel_operation(&operation_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::*;

    fn temp_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn cancel_flags_only_the_registered_operation_and_drop_unregisters_it() {
        let operation = Operation::start();
        assert!(!operation.cancelled());
        cancel_operation("not-a-running-operation");
        assert!(!operation.cancelled());
        cancel_operation(&operation.id);
        assert!(operation.cancelled());
        let id = operation.id.clone();
        drop(operation);
        assert!(!locked_registry().contains_key(&id));
    }

    #[test]
    fn cancel_command_rejects_text_that_is_not_an_operation_id() {
        assert!(cancel_mbox_operation("../../etc".into()).is_err());
        assert!(cancel_mbox_operation(uuid::Uuid::new_v4().to_string()).is_ok());
    }

    #[tokio::test]
    async fn cancelled_export_removes_only_its_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("Mailbox.mbox");
        let snapshot = bounded_file::snapshot_destination(&destination).unwrap();
        let (stage, mut file) = create_export_temp(&destination).await.unwrap();
        let temp = stage.path().to_path_buf();
        file.write_all(b"From a\n\nfirst\n").await.unwrap();
        drop(file);
        let operation = Operation::start();
        let outcome = finish_export(
            stage,
            &destination,
            snapshot,
            &operation,
            Err("Export was cancelled.".into()),
        )
        .await;
        assert_eq!(outcome, Err("Export was cancelled.".into()));
        assert!(!temp.exists());
        assert!(!destination.exists());
    }

    #[tokio::test]
    async fn failed_export_keeps_a_preexisting_destination() {
        // Failure mode: a failed export deletes the user's earlier file.
        let dir = tempfile::tempdir().unwrap();
        let destination = temp_file(dir.path(), "Mailbox.mbox", b"earlier export");
        let snapshot = bounded_file::snapshot_destination(&destination).unwrap();
        let (stage, file) = create_export_temp(&destination).await.unwrap();
        let temp = stage.path().to_path_buf();
        drop(file);
        let operation = Operation::start();
        let outcome = finish_export(
            stage,
            &destination,
            snapshot,
            &operation,
            Err("Export was cancelled.".into()),
        )
        .await;
        assert_eq!(outcome, Err("Export was cancelled.".into()));
        assert_eq!(std::fs::read(&destination).unwrap(), b"earlier export");
        assert!(!temp.exists());
    }

    #[tokio::test]
    async fn successful_export_replaces_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let destination = temp_file(dir.path(), "Mailbox.mbox", b"old");
        let snapshot = bounded_file::snapshot_destination(&destination).unwrap();
        let (stage, mut file) = create_export_temp(&destination).await.unwrap();
        let temp = stage.path().to_path_buf();
        file.write_all(b"From new\n\n").await.unwrap();
        drop(file);
        let operation = Operation::start();
        let outcome = finish_export(
            stage,
            &destination,
            snapshot,
            &operation,
            Ok(ExportAttempt {
                exported: 1,
                skipped: 0,
                complete: true,
            }),
        )
        .await
        .unwrap();
        assert!(outcome.committed);
        assert_eq!((outcome.exported, outcome.skipped), (1, 0));
        assert_eq!(std::fs::read(&destination).unwrap(), b"From new\n\n");
        assert!(!temp.exists());
    }

    #[tokio::test]
    async fn incomplete_export_keeps_a_preexisting_destination() {
        // Failure mode: a partial archive silently replaces the complete one.
        let dir = tempfile::tempdir().unwrap();
        let destination = temp_file(dir.path(), "Mailbox.mbox", b"complete earlier export");
        let snapshot = bounded_file::snapshot_destination(&destination).unwrap();
        let (stage, mut file) = create_export_temp(&destination).await.unwrap();
        let temp = stage.path().to_path_buf();
        file.write_all(b"partial export").await.unwrap();
        drop(file);
        let operation = Operation::start();
        let outcome = finish_export(
            stage,
            &destination,
            snapshot,
            &operation,
            Ok(ExportAttempt {
                exported: 1,
                skipped: 1,
                complete: false,
            }),
        )
        .await
        .unwrap();
        assert!(!outcome.committed);
        assert_eq!(
            std::fs::read(&destination).unwrap(),
            b"complete earlier export"
        );
        assert!(!temp.exists());
    }

    #[tokio::test]
    async fn dismissed_export_destination_does_not_query_server_membership() {
        let queried = Arc::new(AtomicBool::new(false));
        let query_marker = queried.clone();
        let result = snapshot_after_destination(None::<PathBuf>, move |_| {
            query_marker.store(true, Ordering::SeqCst);
            std::future::ready(Ok::<(), String>(()))
        })
        .await
        .unwrap();
        assert!(result.is_none());
        assert!(!queried.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn cancellation_after_membership_check_keeps_the_existing_export() {
        let dir = tempfile::tempdir().unwrap();
        let destination = temp_file(dir.path(), "Mailbox.mbox", b"complete earlier export");
        let snapshot = bounded_file::snapshot_destination(&destination).unwrap();
        let (stage, mut file) = create_export_temp(&destination).await.unwrap();
        let temp = stage.path().to_path_buf();
        file.write_all(b"complete staged export").await.unwrap();
        drop(file);
        let operation = Operation::start();
        cancel_operation(&operation.id);

        let result = finish_export(
            stage,
            &destination,
            snapshot,
            &operation,
            Ok(ExportAttempt {
                exported: 1,
                skipped: 0,
                complete: true,
            }),
        )
        .await;

        assert_eq!(result, Err("Export was cancelled.".into()));
        assert_eq!(
            std::fs::read(&destination).unwrap(),
            b"complete earlier export"
        );
        assert!(!temp.exists());
    }

    #[tokio::test]
    async fn export_refuses_a_destination_that_appears_after_selection() {
        // Failure mode: a file created after the picker snapshot is overwritten.
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("Mailbox.mbox");
        let snapshot = bounded_file::snapshot_destination(&destination).unwrap();
        let (stage, mut file) = create_export_temp(&destination).await.unwrap();
        let temp = stage.path().to_path_buf();
        file.write_all(b"complete staged export").await.unwrap();
        drop(file);
        std::fs::write(&destination, b"concurrent file").unwrap();
        let operation = Operation::start();

        let result = finish_export(
            stage,
            &destination,
            snapshot,
            &operation,
            Ok(ExportAttempt {
                exported: 1,
                skipped: 0,
                complete: true,
            }),
        )
        .await;

        assert!(result.is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"concurrent file");
        assert!(!temp.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn export_staging_file_is_owner_only() {
        // Failure mode: the temporary mbox is readable while it is being written.
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("Mailbox.mbox");
        let (stage, file) = create_export_temp(&destination).await.unwrap();
        drop(file);
        let mode = std::fs::metadata(stage.path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        drop(stage);
    }

    #[test]
    fn import_counts_keep_confirmed_skipped_uncertain_and_cancelled_state() {
        let counts = ImportCounts {
            confirmed: 4,
            skipped: 3,
            uncertain: 1,
            cancelled: true,
            ..ImportCounts::default()
        };
        let result = counts.result(Some("operation".to_string()));
        assert_eq!(result.confirmed, 4);
        assert_eq!(result.skipped, 3);
        assert_eq!(result.uncertain, 1);
        assert!(result.cancelled);
        assert!(!result.partial_failure);
    }

    #[test]
    fn import_counts_preserve_confirmed_appends_before_a_mid_batch_rejection() {
        let mut progress = mail::append::AppendProgress::default();
        progress.before_append(false).unwrap();
        progress.record(Ok(())).unwrap();
        progress.before_append(false).unwrap();
        progress.record(Ok(())).unwrap();
        let failure = progress
            .record(Err(mail::append::AppendCommandError::Rejected))
            .unwrap_err();
        let mut counts = ImportCounts {
            skipped: 1,
            ..ImportCounts::default()
        };
        counts.record_append_failure(failure);

        assert_eq!(counts.confirmed, 2);
        assert_eq!(counts.skipped, 1);
        assert_eq!(counts.uncertain, 0);
        assert!(!counts.cancelled);
        assert!(counts.partial_failure);
    }

    #[test]
    fn export_requires_current_uid_validity_and_exact_server_membership() {
        assert!(export_snapshot_matches(Some(7), 7, &[2, 5], &[2, 5]));
        assert!(!export_snapshot_matches(Some(7), 8, &[2, 5], &[2, 5]));
        assert!(!export_snapshot_matches(Some(7), 7, &[2], &[2, 5]));
        assert!(!export_snapshot_matches(Some(7), 7, &[2, 5], &[2, 6]));
        assert!(export_snapshot_matches(Some(7), 7, &[], &[]));
        assert!(!export_snapshot_matches(None, 7, &[], &[]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn export_refuses_a_symlink_destination() {
        // Failure mode: a selected link is followed and its target is replaced.
        let dir = tempfile::tempdir().unwrap();
        let target = temp_file(dir.path(), "target.mbox", b"keep me");
        let link = dir.path().join("Mailbox.mbox");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(bounded_file::snapshot_destination(&link).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep me");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn import_rejects_a_non_mbox_file_before_any_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_file(dir.path(), "plain.txt", b"Subject: not a mailbox\n\nbody\n");
        let file = File::open(path).unwrap();
        assert_eq!(
            scan_records(file).map(|(_, count)| count).unwrap_err(),
            MboxError::NotMbox.to_string()
        );
    }

    #[test]
    fn import_scan_counts_records_and_rewinds_for_the_send_pass() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_file(
            dir.path(),
            "two.mbox",
            b"From a\nSubject: a\n\nFrom b\nSubject: b\n\n",
        );
        let (mut file, count) = scan_records(File::open(path).unwrap()).unwrap();
        assert_eq!(count, 2);
        assert_eq!(file.stream_position().unwrap(), 0);
        let mut first = String::new();
        std::io::Read::read_to_string(&mut file, &mut first).unwrap();
        assert!(first.starts_with("From a"));
    }

    #[test]
    fn import_scan_fails_closed_past_the_record_cap_before_any_append() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = "From a\n\n".repeat(MAX_RECORDS + 1);
        let path = temp_file(dir.path(), "many.mbox", bytes.as_bytes());
        assert_eq!(
            scan_records(File::open(path).unwrap())
                .map(|(_, count)| count)
                .unwrap_err(),
            MboxError::TooManyRecords.to_string()
        );
    }

    #[test]
    fn import_stream_stops_when_the_operation_is_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let path = temp_file(dir.path(), "cancel.mbox", b"From a\nSubject: a\n\n");
        let (sender, _receiver) = mpsc::channel::<Batch>(1);
        let cancel = Arc::new(AtomicBool::new(true));
        let result = send_batches(File::open(path).unwrap(), sender, cancel);
        assert_eq!(result, Err("Import was cancelled.".into()));
    }

    #[cfg(unix)]
    #[test]
    fn import_refuses_a_symlink_source() {
        let dir = tempfile::tempdir().unwrap();
        let target = temp_file(dir.path(), "target.mbox", b"From a\n\n");
        let link = dir.path().join("link.mbox");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(bounded_file::open_regular_for_stream(&link, MAX_IMPORT_BYTES).is_err());
    }
}
