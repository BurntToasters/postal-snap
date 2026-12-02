use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD, Engine};
use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;
use tokio::io::AsyncWriteExt;

use super::messages::{ensure_message_content_for, Need};
use super::{
    managed_account_dir, release_attachment_tokens, write_managed_file, AppState, CommandResult,
};
use crate::{
    bounded_file::{self, BoundedFileError},
    db::messages::MessageMeta,
    mail,
    models::{Attachment, AttachmentPreview, ComposeAttachment, OpenedMessage},
    opened_mail, security,
};

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InlineImageResult {
    data_url: String,
    pixel_count: u64,
}

#[tauri::command]
pub async fn save_attachment(
    account_id: String,
    message_id: i64,
    attachment_id: String,
    suggested_filename: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> CommandResult<()> {
    let cached = state.db.message_meta(message_id, &account_id)?;
    let suggested = security::safe_filename(&suggested_filename);
    let picker = app.clone();
    let destination = tokio::task::spawn_blocking(move || {
        picker
            .dialog()
            .file()
            .set_file_name(suggested)
            .blocking_save_file()
    })
    .await
    .map_err(|_| "Could not open the save dialog.".to_string())?;
    let Some(destination) = destination else {
        return Ok(());
    };
    let destination = destination
        .into_path()
        .map_err(|_| "Choose a valid save location.".to_string())?;
    let destination_snapshot = snapshot_user_chosen_destination(&destination).await?;
    ensure_message_content_for(&account_id, message_id, &state, Need::Full).await?;
    let raw = state.db.raw_message(message_id, &account_id)?;
    let raw_clone = raw.clone();
    let requested_id = attachment_id.clone();
    let cached_attachments = cached.attachments.clone();
    let (attachment, bytes) = tokio::task::spawn_blocking(move || {
        let (aliases, current) = mail::parse::attachment_id_variants(&raw_clone)?;
        let attachment =
            resolve_attachment_id(&cached_attachments, &aliases, &current, &requested_id)
                .ok_or_else(|| "Attachment not found.".to_string())?
                .clone();
        let (_, bytes) = mail::extract_attachment(&raw_clone, &attachment.id)?;
        Ok::<_, String>((attachment, bytes))
    })
    .await
    .map_err(|_| "Could not read the attachment.".to_string())??;
    let stored = attachment.filename.clone();
    // Judge the name the message gives and the name the user typed; the
    // frontend's suggestion is never trusted for this.
    let chosen = destination
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let mut risky = risky_file_names([stored.as_str(), chosen]);
    risky.dedup();
    if !confirm_risky_files(&app, risky).await? {
        return Ok(());
    }
    write_user_chosen_file_with_snapshot(&destination, destination_snapshot, &bytes).await?;
    crate::download_mark::mark_downloaded(&destination);
    Ok(())
}

/// Opening these can run code, install software, or imitate a sign-in page.
const RISKY_EXTENSIONS: &[&str] = &[
    "apk",
    "app",
    "appimage",
    "application",
    "appref-ms",
    "appinstaller",
    "appx",
    "appxbundle",
    "bat",
    "cab",
    "chm",
    "cmd",
    "com",
    "command",
    "cpl",
    "deb",
    "desktop",
    "dmg",
    "docm",
    "dotm",
    "exe",
    "gadget",
    "hlp",
    "hta",
    "htm",
    "html",
    "img",
    "inetloc",
    "inf",
    "ins",
    "iqy",
    "iso",
    "isp",
    "jar",
    "jnlp",
    "js",
    "jse",
    "library-ms",
    "lnk",
    "mht",
    "mhtml",
    "mpkg",
    "msc",
    "msi",
    "msix",
    "msixbundle",
    "msu",
    "msp",
    "one",
    "pif",
    "pkg",
    "potm",
    "ppam",
    "ppsm",
    "pptm",
    "ps1",
    "ps1xml",
    "psc1",
    "psd1",
    "psm1",
    "reg",
    "rpm",
    "scf",
    "scpt",
    "scr",
    "sct",
    "search-ms",
    "settingcontent-ms",
    "sh",
    "shtml",
    "sldm",
    "slk",
    "svg",
    "svgz",
    "terminal",
    "tool",
    "url",
    "vbe",
    "vbs",
    "vhd",
    "vhdx",
    "webloc",
    "website",
    "workflow",
    "wsc",
    "wsf",
    "wsh",
    "xht",
    "xhtml",
    "xlam",
    "xll",
    "xlsm",
    "xltm",
];

/// Saved names (after cleaning) whose extension can run code when opened.
pub(crate) fn risky_file_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    names
        .into_iter()
        .map(security::safe_filename)
        .filter(|name| {
            name.rsplit_once('.').is_some_and(|(_, extension)| {
                RISKY_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
            })
        })
        .collect()
}

/// Ask once before saving files that can run code. True means continue.
pub(crate) async fn confirm_risky_files(
    app: &AppHandle,
    names: Vec<String>,
) -> Result<bool, String> {
    if names.is_empty() {
        return Ok(true);
    }
    use crate::strings::files;
    let shown: Vec<String> = names
        .iter()
        .take(8)
        .map(|name| name.chars().take(120).collect())
        .collect();
    let message = files::risky_message(&shown, names.len());
    let dialog = app.clone();
    tokio::task::spawn_blocking(move || {
        dialog
            .dialog()
            .message(message)
            .title(files::RISKY_TITLE)
            .kind(tauri_plugin_dialog::MessageDialogKind::Warning)
            .buttons(tauri_plugin_dialog::MessageDialogButtons::OkCancelCustom(
                files::RISKY_SAVE.into(),
                files::CANCEL.into(),
            ))
            .blocking_show()
    })
    .await
    .map_err(|_| "Could not open the confirmation dialog.".to_string())
}

fn regular_file_names(attachments: &[Attachment]) -> impl Iterator<Item = &str> {
    attachments
        .iter()
        .filter(|item| !item.inline)
        .map(|item| item.filename.as_str())
}

fn chosen_message_files(
    cached: &[Attachment],
    aliases: &[Attachment],
    attachments: &[Attachment],
    attachment_ids: &[String],
) -> Result<Vec<Attachment>, String> {
    if attachment_ids.is_empty() || attachment_ids.len() > 100 {
        return Err("Choose a file from this message.".into());
    }
    let mut seen = HashSet::new();
    for id in attachment_ids {
        if id.trim().is_empty() || !seen.insert(id.as_str()) {
            return Err("Choose a file from this message.".into());
        }
    }
    let mut chosen = Vec::with_capacity(seen.len());
    let mut resolved = HashSet::new();
    for id in attachment_ids {
        let Some(item) = resolve_attachment_id(cached, aliases, attachments, id) else {
            return Err("Choose a file from this message.".into());
        };
        if item.inline || !resolved.insert(item.id.as_str()) {
            return Err("Choose a file from this message.".into());
        }
        chosen.push(item.clone());
    }
    Ok(chosen)
}

/// Resolve an ID against the same ordered MIME parts after a partial upgrade.
/// Ignore size because prefix metadata may declare it while full parsing measures decoded bytes.
fn resolve_attachment_id<'a>(
    cached: &[Attachment],
    aliases: &[Attachment],
    attachments: &'a [Attachment],
    requested_id: &str,
) -> Option<&'a Attachment> {
    if let Some(item) = attachments.iter().find(|item| item.id == requested_id) {
        return Some(item);
    }

    for candidates in [cached, aliases] {
        let Some((index, previous)) = candidates.iter().enumerate().find(|(index, item)| {
            item.id == requested_id
                || crate::mail::parse::legacy_attachment_id(*index, &item.filename) == requested_id
        }) else {
            continue;
        };
        let current = attachments.get(index)?;
        if same_attachment_part(previous, current) {
            return Some(current);
        }
    }
    None
}

fn same_attachment_part(previous: &Attachment, current: &Attachment) -> bool {
    previous.filename == current.filename
        && previous.content_type == current.content_type
        && previous.content_id == current.content_id
        && previous.inline == current.inline
}

/// Save the chosen regular attachments into one folder the user picks.
#[tauri::command]
pub async fn save_chosen_attachments(
    account_id: String,
    message_id: i64,
    attachment_ids: Vec<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> CommandResult<u32> {
    state.db.account(&account_id)?;
    let cached = state.db.message_meta(message_id, &account_id)?;
    ensure_message_content_for(&account_id, message_id, &state, Need::Full).await?;
    let raw = state.db.raw_message(message_id, &account_id)?;
    let chosen = tokio::task::spawn_blocking(move || {
        let (aliases, current) = mail::parse::attachment_id_variants(&raw)?;
        chosen_message_files(&cached.attachments, &aliases, &current, &attachment_ids)
    })
    .await
    .map_err(|_| "Could not inspect attachments.".to_string())??;
    if !confirm_risky_files(&app, risky_file_names(regular_file_names(&chosen))).await? {
        return Ok(0);
    }
    let Some(folder) = pick_folder(&app).await? else {
        return Ok(0);
    };
    let raw = state.db.raw_message(message_id, &account_id)?;
    let mut used = HashSet::new();
    let saved = write_message_files(&folder, &raw, &chosen, &mut used).await?;
    Ok(saved)
}

/// Save every regular attachment into one folder the user picks.
#[tauri::command]
pub async fn save_all_attachments(
    account_id: String,
    message_id: i64,
    app: AppHandle,
    state: State<'_, AppState>,
) -> CommandResult<u32> {
    state.db.account(&account_id)?;
    ensure_message_content_for(&account_id, message_id, &state, Need::Full).await?;
    let detail = state.db.message_meta(message_id, &account_id)?;
    if !detail.attachments.iter().any(|item| !item.inline) {
        return Err("This message has no files to save.".into());
    }
    let raw = state.db.raw_message(message_id, &account_id)?;
    if !confirm_risky_files(
        &app,
        risky_file_names(regular_file_names(&detail.attachments)),
    )
    .await?
    {
        return Ok(0);
    }
    let Some(folder) = pick_folder(&app).await? else {
        return Ok(0);
    };
    let mut used = HashSet::new();
    let saved = write_message_files(&folder, &raw, &detail.attachments, &mut used).await?;
    Ok(saved)
}

/// Save every regular file from the loaded messages into one chosen folder.
#[tauri::command]
pub async fn save_conversation_attachments(
    account_id: String,
    message_ids: Vec<i64>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> CommandResult<u32> {
    let ids = normalize_conversation_ids(&message_ids)?;
    state.db.account(&account_id)?;
    // Each message's meta loads once: here when cached, else in the risky pass.
    let mut cached: Vec<Option<MessageMeta>> = Vec::with_capacity(ids.len());
    for id in &ids {
        let meta = if state.db.message_content_cached(*id, &account_id)? {
            Some(state.db.message_meta(*id, &account_id)?)
        } else {
            None
        };
        cached.push(meta);
    }
    let known: Vec<Option<bool>> = cached
        .iter()
        .map(|meta| {
            meta.as_ref()
                .map(|meta| meta.attachments.iter().any(|item| !item.inline))
        })
        .collect();
    if conversation_lacks_files(&known) {
        return Err("This conversation has no files to save.".into());
    }
    let Some(folder) = pick_folder(&app).await? else {
        return Ok(0);
    };
    let mut metas = Vec::with_capacity(ids.len());
    let mut risky = Vec::new();
    for (id, meta) in ids.iter().zip(cached) {
        ensure_message_content_for(&account_id, *id, &state, Need::Full).await?;
        let meta = match meta {
            Some(meta) => meta,
            None => state.db.message_meta(*id, &account_id)?,
        };
        risky.extend(risky_file_names(regular_file_names(&meta.attachments)));
        metas.push(meta);
    }
    if !confirm_risky_files(&app, risky).await? {
        return Ok(0);
    }
    let mut used = HashSet::new();
    let mut saved = 0u32;
    for (id, meta) in ids.iter().zip(&metas) {
        // Only one message's source is held in memory at a time.
        let raw = state.db.raw_message(*id, &account_id)?;
        saved += write_message_files(&folder, &raw, &meta.attachments, &mut used).await?;
    }
    if saved == 0 {
        return Err("This conversation has no files to save.".into());
    }
    Ok(saved)
}

/// Save each message's original source as an `.eml` file in one chosen folder.
#[tauri::command]
pub async fn save_messages_eml(
    account_id: String,
    message_ids: Vec<i64>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> CommandResult<u32> {
    let ids = normalize_conversation_ids(&message_ids)?;
    state.db.account(&account_id)?;
    for id in &ids {
        // Ownership check only; the bodies are fetched after the folder is chosen.
        state.db.message_content_cached(*id, &account_id)?;
    }
    let Some(folder) = pick_folder(&app).await? else {
        return Ok(0);
    };
    let mut used = HashSet::new();
    let mut saved = 0u32;
    for id in &ids {
        // Only one message's source is held in memory at a time.
        ensure_message_content_for(&account_id, *id, &state, Need::Full).await?;
        let detail = state.db.message_meta(*id, &account_id)?;
        let raw = state.db.raw_message(*id, &account_id)?;
        write_message_eml(&folder, &detail.summary.subject, &raw, &mut used).await?;
        saved += 1;
    }
    Ok(saved)
}

/// True only when cached metadata proves no message has a regular file.
/// `None` means the content is not cached yet, so absence is unknown.
fn conversation_lacks_files(known: &[Option<bool>]) -> bool {
    !known.is_empty() && known.iter().all(|item| *item == Some(false))
}

fn normalize_conversation_ids(message_ids: &[i64]) -> Result<Vec<i64>, String> {
    if message_ids.is_empty() {
        return Err("Choose a message to save.".into());
    }
    let mut ids = Vec::new();
    for id in message_ids {
        if !ids.contains(id) {
            ids.push(*id);
        }
    }
    if ids.len() > 200 {
        return Err("Select up to 200 messages at a time.".into());
    }
    Ok(ids)
}

async fn pick_folder(app: &AppHandle) -> Result<Option<PathBuf>, String> {
    let picker = app.clone();
    let destination =
        tokio::task::spawn_blocking(move || picker.dialog().file().blocking_pick_folder())
            .await
            .map_err(|_| "Could not open the save dialog.".to_string())?;
    let Some(destination) = destination else {
        return Ok(None);
    };
    let folder = destination
        .into_path()
        .map_err(|_| "Choose a valid save location.".to_string())?;
    if !folder.is_dir() {
        return Err("Choose a folder.".into());
    }
    Ok(Some(folder))
}

async fn write_message_files(
    folder: &Path,
    raw: &[u8],
    attachments: &[Attachment],
    used: &mut HashSet<String>,
) -> Result<u32, String> {
    let raw_owned = raw.to_vec();
    let target_ids: Vec<(String, String)> = attachments
        .iter()
        .filter(|item| !item.inline)
        .map(|item| (item.id.clone(), item.filename.clone()))
        .collect();
    let extracted = tokio::task::spawn_blocking(move || {
        let mut items = Vec::with_capacity(target_ids.len());
        for (id, filename) in target_ids {
            let (_, bytes) = mail::extract_attachment(&raw_owned, &id)?;
            items.push((filename, bytes));
        }
        Ok::<_, String>(items)
    })
    .await
    .map_err(|_| "Could not read message attachments.".to_string())??;
    let mut saved = 0u32;
    for (filename, bytes) in extracted {
        write_new_file(
            folder,
            &filename,
            &bytes,
            used,
            "Could not save the attachments in that folder.",
        )
        .await?;
        saved += 1;
    }
    Ok(saved)
}

/// Create a new file with a free name. Never follows or replaces an entry.
async fn write_new_file(
    folder: &Path,
    filename: &str,
    bytes: &[u8],
    used: &mut HashSet<String>,
    failure: &str,
) -> Result<PathBuf, String> {
    for _ in 0..1000 {
        let path = allocate_attachment_path(folder, filename, used)?;
        match create_new_file(&path).await {
            Ok(file) => {
                write_all_or_remove(file, &path, bytes, true)
                    .await
                    .map_err(|_| failure.to_string())?;
                crate::download_mark::mark_downloaded(&path);
                return Ok(path);
            }
            // Something appeared after the name was chosen; the name is now in `used`.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(failure.into()),
        }
    }
    Err(failure.into())
}

/// Write and flush, then drop the handle. When `remove_on_failure` is set, a
/// failed write deletes a file this call just created; overwrites keep the path.
async fn write_all_or_remove<W>(
    mut file: W,
    path: &Path,
    bytes: &[u8],
    remove_on_failure: bool,
) -> io::Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    let result: io::Result<()> = async {
        file.write_all(bytes).await?;
        file.flush().await
    }
    .await;
    drop(file);
    if result.is_err() && remove_on_failure {
        let _ = tokio::fs::remove_file(path).await;
    }
    result
}

const USER_SAVE_FAILURE: &str = "Could not save the attachment at that location.";

/// Write attachment bytes to the exact path the user chose. Never follows a
/// symlink or reparse point; overwrites an existing regular file in place only.
pub(crate) async fn write_user_chosen_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let snapshot = snapshot_user_chosen_destination(path).await?;
    write_user_chosen_file_with_snapshot(path, snapshot, bytes).await
}

async fn snapshot_user_chosen_destination(
    path: &Path,
) -> Result<bounded_file::AtomicFileSnapshot, String> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || bounded_file::snapshot_destination(&path))
        .await
        .map_err(|_| USER_SAVE_FAILURE.to_string())?
        .map_err(|_| USER_SAVE_FAILURE.to_string())
}

async fn write_user_chosen_file_with_snapshot(
    path: &Path,
    snapshot: bounded_file::AtomicFileSnapshot,
    bytes: &[u8],
) -> Result<(), String> {
    write_user_chosen_file_with_snapshot_and(path, snapshot, bytes, |stage, content| {
        use std::io::Write as _;
        stage.write_all(content)?;
        stage.flush()
    })
    .await
}

#[cfg(test)]
async fn write_user_chosen_file_with<F>(path: &Path, bytes: &[u8], write: F) -> Result<(), String>
where
    F: FnOnce(&mut std::fs::File, &[u8]) -> io::Result<()> + Send + 'static,
{
    let snapshot = snapshot_user_chosen_destination(path).await?;
    write_user_chosen_file_with_snapshot_and(path, snapshot, bytes, write).await
}

async fn write_user_chosen_file_with_snapshot_and<F>(
    path: &Path,
    snapshot: bounded_file::AtomicFileSnapshot,
    bytes: &[u8],
    write: F,
) -> Result<(), String>
where
    F: FnOnce(&mut std::fs::File, &[u8]) -> io::Result<()> + Send + 'static,
{
    let path = path.to_owned();
    let bytes = bytes.to_vec();
    tokio::task::spawn_blocking(move || {
        bounded_file::atomic_replace_file_with_snapshot(
            &path,
            snapshot,
            bounded_file::AtomicFilePolicy::PreserveExisting,
            |stage| write(stage, &bytes),
        )
    })
    .await
    .map_err(|_| USER_SAVE_FAILURE.to_string())?
    .map_err(|_| USER_SAVE_FAILURE.to_string())
}

/// O_EXCL-style open: fails on any existing entry, including a symlink.
async fn create_new_file(path: &Path) -> io::Result<tokio::fs::File> {
    tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
}

/// A file name inside `folder` that does not replace an existing entry.
fn allocate_attachment_path(
    folder: &Path,
    filename: &str,
    used: &mut HashSet<String>,
) -> Result<PathBuf, String> {
    let safe = security::safe_filename(filename);
    for index in 1..1000 {
        let candidate = if index == 1 {
            safe.clone()
        } else {
            numbered_filename(&safe, index)
        };
        if used.contains(&candidate) || folder.join(&candidate).symlink_metadata().is_ok() {
            continue;
        }
        let path = folder.join(&candidate);
        if path.parent() != Some(folder) {
            return Err("Could not save the attachments.".into());
        }
        used.insert(candidate);
        return Ok(path);
    }
    Err("Could not save the attachments.".into())
}

async fn write_message_eml(
    folder: &Path,
    subject: &str,
    raw: &[u8],
    used: &mut HashSet<String>,
) -> Result<(), String> {
    write_new_file(
        folder,
        &forwarded_message_filename(subject),
        raw,
        used,
        "Could not save the messages in that folder.",
    )
    .await
    .map(|_| ())
}

fn numbered_filename(filename: &str, index: usize) -> String {
    match filename.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            format!("{stem}-{index}.{extension}")
        }
        _ => format!("{filename}-{index}"),
    }
}

pub(crate) const MAX_PREVIEW_BYTES: usize = 10 * 1024 * 1024;

pub(crate) fn preview_text(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    if text
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\r' && c != '\t')
    {
        return None;
    }
    Some(text.into_owned())
}

#[tauri::command]
pub async fn preview_attachment(
    account_id: String,
    message_id: i64,
    attachment_id: String,
    state: State<'_, AppState>,
) -> CommandResult<AttachmentPreview> {
    let cached = state.db.message_meta(message_id, &account_id)?;
    ensure_message_content_for(&account_id, message_id, &state, Need::Full).await?;
    let raw = state.db.raw_message(message_id, &account_id)?;
    let (attachment, filename, bytes) = tokio::task::spawn_blocking(move || {
        let (aliases, current) = mail::parse::attachment_id_variants(&raw)?;
        let attachment =
            resolve_attachment_id(&cached.attachments, &aliases, &current, &attachment_id)
                .filter(|item| !item.inline)
                .ok_or_else(|| "Attachment not found.".to_string())?
                .clone();
        if attachment.size > MAX_PREVIEW_BYTES as u64 {
            return Err("This attachment is too large to preview.".into());
        }
        let (filename, bytes) = mail::extract_attachment(&raw, &attachment.id)?;
        Ok::<_, String>((attachment, filename, bytes))
    })
    .await
    .map_err(|_| "Could not preview the attachment.".to_string())??;
    Ok(preview_bytes(filename, &attachment.content_type, bytes).await?)
}

/// A PDF by declared type or by name. The bytes must still start with %PDF-.
fn is_pdf_candidate(filename: &str, content_type: &str) -> bool {
    content_type == "application/pdf" || filename.to_ascii_lowercase().ends_with(".pdf")
}

/// Preview bytes already read from a message: images, PDFs and plain text.
pub(crate) async fn preview_bytes(
    filename: String,
    content_type: &str,
    bytes: Vec<u8>,
) -> Result<AttachmentPreview, String> {
    if bytes.len() > MAX_PREVIEW_BYTES {
        return Err("This attachment is too large to preview.".into());
    }
    if is_pdf_candidate(&filename, content_type) && bytes.starts_with(b"%PDF-") {
        return crate::pdf_preview::render_pdf_pages(filename, bytes).await;
    }
    if security::is_allowed_image_content_type(content_type) {
        if let Some(sniffed) = security::detect_image_mime(&bytes) {
            if !security::image_within_pixel_limit(&bytes, sniffed) {
                return Err("This image format is not supported.".into());
            }
            return Ok(AttachmentPreview {
                pages: None,
                page_count: None,
                pages_truncated: false,
                filename,
                content_type: sniffed.to_string(),
                size: bytes.len() as u64,
                text: None,
                image_data_url: Some(format!("data:{sniffed};base64,{}", STANDARD.encode(&bytes))),
            });
        }
        if content_type != "application/octet-stream" {
            return Err("This image format is not supported.".into());
        }
    }
    if content_type == "text/plain" {
        let Some(text) = preview_text(&bytes) else {
            return Err("This text file cannot be previewed.".into());
        };
        return Ok(AttachmentPreview {
            pages: None,
            page_count: None,
            pages_truncated: false,
            filename,
            content_type: content_type.to_string(),
            size: bytes.len() as u64,
            text: Some(text.chars().take(200_000).collect()),
            image_data_url: None,
        });
    }
    Err("Only images and plain-text files can be previewed.".into())
}

/// Open a message/rfc822 attachment in its own store entry. Only the bytes
/// of that one part are read, from the bounded message source.
#[tauri::command]
pub async fn view_attachment_message(
    account_id: String,
    message_id: i64,
    attachment_id: String,
    state: State<'_, AppState>,
) -> CommandResult<OpenedMessage> {
    let cached = state.db.message_meta(message_id, &account_id)?;
    ensure_message_content_for(&account_id, message_id, &state, Need::Full).await?;
    let raw = state.db.raw_message(message_id, &account_id)?;
    let opened = tokio::task::spawn_blocking(move || {
        let (aliases, current) = mail::parse::attachment_id_variants(&raw)?;
        let attachment =
            resolve_attachment_id(&cached.attachments, &aliases, &current, &attachment_id)
                .ok_or_else(|| "Attachment not found.".to_string())?;
        if !opened_mail::is_message_attachment(attachment) {
            return Err("This attachment is not an email message.".to_string());
        }
        let (_, bytes) = mail::extract_attachment(&raw, &attachment.id)?;
        opened_mail::open_bytes(bytes)
    })
    .await
    .map_err(|_| "Could not open the attached message.".to_string())??;
    Ok(opened)
}

/// Forward an inline image as inline only when the forwarded text shows it by
/// Content-ID; otherwise it would be invisible, so it travels as a file.
pub(crate) fn forward_as_inline(
    attachment: &crate::models::Attachment,
    html_body: Option<&str>,
) -> bool {
    let Some(content_id) = attachment.content_id.as_deref() else {
        return false;
    };
    let content_id = content_id
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>');
    let content_id = content_id.to_ascii_lowercase();
    // Stored received HTML keeps the reference as data-inline-cid.
    attachment.inline
        && !content_id.is_empty()
        && html_body.is_some_and(|html| {
            let html = html.to_ascii_lowercase();
            html.contains(&format!("cid:{content_id}"))
                || html.contains(&format!("data-inline-cid=\"{content_id}\""))
        })
}

pub(crate) fn forwarded_message_filename(subject: &str) -> String {
    let safe = security::safe_filename(subject);
    let base = if safe == "attachment" {
        "message".to_string()
    } else {
        safe
    };
    if base.to_ascii_lowercase().ends_with(".eml") {
        base
    } else {
        format!("{base}.eml")
    }
}

#[tauri::command]
pub async fn prepare_forwarded_message(
    account_id: String,
    message_id: i64,
    state: State<'_, AppState>,
) -> CommandResult<ComposeAttachment> {
    ensure_message_content_for(&account_id, message_id, &state, Need::Full).await?;
    let detail = state.db.message_meta(message_id, &account_id)?;
    let raw = state.db.raw_message(message_id, &account_id)?;
    if raw.is_empty() {
        return Err("This message has not been downloaded yet.".into());
    }
    if raw.len() > mail::MAX_MESSAGE_BYTES {
        return Err("This message is too large to forward as an attachment.".into());
    }
    let account_dir = managed_account_dir(&state.attachment_dir, &account_id)?;
    tokio::fs::create_dir_all(&account_dir)
        .await
        .map_err(|_| "Could not create private draft storage.".to_string())?;
    let token = write_managed_file(&state, &account_id, &account_dir, &raw).await?;
    Ok(ComposeAttachment {
        token,
        filename: forwarded_message_filename(&detail.summary.subject),
        content_type: Some("message/rfc822".into()),
        inline: false,
        content_id: None,
        size: Some(raw.len()),
    })
}

/// File attachments a reply can include. Inline images stay with the original.
pub(crate) fn reply_files(attachments: &[Attachment]) -> Vec<&Attachment> {
    attachments.iter().filter(|item| !item.inline).collect()
}

#[tauri::command]
pub async fn prepare_forward_attachments(
    account_id: String,
    message_id: i64,
    state: State<'_, AppState>,
) -> CommandResult<Vec<ComposeAttachment>> {
    prepare_message_attachments(account_id, message_id, false, state).await
}

#[tauri::command]
pub async fn prepare_reply_attachments(
    account_id: String,
    message_id: i64,
    state: State<'_, AppState>,
) -> CommandResult<Vec<ComposeAttachment>> {
    prepare_message_attachments(account_id, message_id, true, state).await
}

async fn prepare_message_attachments(
    account_id: String,
    message_id: i64,
    files_only: bool,
    state: State<'_, AppState>,
) -> CommandResult<Vec<ComposeAttachment>> {
    ensure_message_content_for(&account_id, message_id, &state, Need::Full).await?;
    let detail = state.db.message_detail(message_id, &account_id)?;
    let raw = state.db.raw_message(message_id, &account_id)?;
    let account_dir = managed_account_dir(&state.attachment_dir, &account_id)?;
    tokio::fs::create_dir_all(&account_dir)
        .await
        .map_err(|_| "Could not create private draft storage.".to_string())?;
    let mut prepared = Vec::new();
    let mut created_tokens = Vec::new();
    let chosen: Vec<Attachment> = if files_only {
        reply_files(&detail.attachments)
            .into_iter()
            .cloned()
            .collect()
    } else {
        detail.attachments.clone()
    };
    let html_body = detail.html_body.clone();
    let extracted = tokio::task::spawn_blocking(move || {
        let mut items = Vec::with_capacity(chosen.len());
        let mut total = 0usize;
        for attachment in chosen {
            let inline = !files_only && forward_as_inline(&attachment, html_body.as_deref());
            let (_, bytes) = mail::extract_attachment(&raw, &attachment.id)?;
            total = total.saturating_add(bytes.len());
            if total > mail::MAX_MESSAGE_BYTES {
                return Err(if files_only {
                    "Those files are too large to attach."
                } else {
                    "Forwarded attachments are too large to prepare safely."
                }
                .to_string());
            }
            items.push((attachment, inline, bytes));
        }
        Ok::<_, String>(items)
    })
    .await
    .map_err(|_| "Could not prepare attachments.".to_string())??;
    let result = async {
        for (attachment, inline, bytes) in extracted {
            let token = write_managed_file(&state, &account_id, &account_dir, &bytes).await?;
            created_tokens.push(token.clone());
            prepared.push(ComposeAttachment {
                token,
                filename: attachment.filename.clone(),
                content_type: Some(attachment.content_type.clone()),
                inline,
                // The quoted text refers to it as cid:<id>; keep that id.
                content_id: inline.then(|| {
                    attachment
                        .content_id
                        .as_deref()
                        .unwrap_or_default()
                        .trim()
                        .trim_start_matches('<')
                        .trim_end_matches('>')
                        .to_string()
                }),
                size: Some(bytes.len()),
            });
        }
        Ok(prepared)
    }
    .await;
    if result.is_err() {
        release_attachment_tokens(
            &state,
            &account_id,
            created_tokens.iter().map(String::as_str),
        )
        .await;
    }
    result
}

/// Decoded pasted images stay at or under this size. Larger clipboard
/// payloads are refused before they are written.
pub const MAX_PASTED_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// Decode a pasted image. Accepts raw base64 or a data URL. The bytes are
/// sniffed, so a claimed type cannot smuggle another format.
pub fn pasted_image(data: &str) -> Result<(Vec<u8>, &'static str, String), String> {
    if data.len() > MAX_PASTED_IMAGE_BYTES * 2 {
        return Err("That image is too large.".into());
    }
    let payload = data
        .split_once(',')
        .filter(|(head, _)| head.to_ascii_lowercase().starts_with("data:image/"))
        .map(|(_, body)| body)
        .unwrap_or(data);
    let bytes = STANDARD
        .decode(payload.trim())
        .map_err(|_| "Could not read that image.".to_string())?;
    if bytes.is_empty() || bytes.len() > MAX_PASTED_IMAGE_BYTES {
        return Err("That image is too large.".into());
    }
    let mime = security::detect_image_mime(&bytes)
        .filter(|mime| security::image_within_pixel_limit(&bytes, mime))
        .ok_or_else(|| "Choose a PNG, JPEG, GIF, or WebP image.".to_string())?;
    let extension = match mime {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    };
    Ok((
        bytes,
        mime,
        security::safe_filename(&format!("Pasted image.{extension}")),
    ))
}

#[tauri::command]
pub async fn stage_pasted_image(
    account_id: String,
    data: String,
    state: State<'_, AppState>,
) -> CommandResult<ComposeAttachment> {
    state.db.account(&account_id)?;
    let (bytes, mime, filename) = pasted_image(&data)?;
    let account_dir = managed_account_dir(&state.attachment_dir, &account_id)?;
    tokio::fs::create_dir_all(&account_dir)
        .await
        .map_err(|_| "Could not create private draft storage.".to_string())?;
    #[cfg(unix)]
    tokio::fs::set_permissions(
        &account_dir,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .await
    .map_err(|_| "Could not secure private draft storage.".to_string())?;
    let token = write_managed_file(&state, &account_id, &account_dir, &bytes).await?;
    Ok(ComposeAttachment {
        token,
        filename,
        content_type: Some(mime.to_string()),
        inline: false,
        content_id: None,
        size: Some(bytes.len()),
    })
}

#[tauri::command]
pub async fn choose_attachments(
    account_id: String,
    inline: bool,
    app: AppHandle,
    state: State<'_, AppState>,
) -> CommandResult<Vec<ComposeAttachment>> {
    state.db.account(&account_id)?;
    let picker = app.clone();
    let selected = tokio::task::spawn_blocking(move || {
        let builder = picker.dialog().file();
        if inline {
            builder
                .add_filter("Images", &["png", "jpg", "jpeg", "gif", "webp"])
                .blocking_pick_file()
                .into_iter()
                .collect::<Vec<_>>()
        } else {
            builder.blocking_pick_files().unwrap_or_default()
        }
    })
    .await
    .map_err(|_| "Could not open the file dialog.".to_string())?;
    let paths = selected
        .into_iter()
        .map(|item| {
            item.into_path()
                .map_err(|_| "That selected file is unavailable.".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    stage_attachment_paths(&state, &account_id, paths, inline).await
}

/// Read one user-chosen file. Regular files only: no directories, no
/// symlinks, and nothing over `max_bytes`. Errors never name the path.
pub(crate) async fn read_attachment_source(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let limit = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    match bounded_file::read_regular_file(path, limit).await {
        Ok(bytes) => Ok(bytes),
        Err(BoundedFileError::TooLarge) => Err("That attachment is too large.".into()),
        Err(BoundedFileError::Unavailable) => Err("That selected file is unavailable.".into()),
    }
}

/// Copy chosen or dropped files into private storage and return opaque
/// tokens. Shared by the picker and drag-drop; all or nothing.
pub(crate) async fn stage_attachment_paths(
    state: &AppState,
    account_id: &str,
    selected: Vec<PathBuf>,
    inline: bool,
) -> CommandResult<Vec<ComposeAttachment>> {
    let account_dir = managed_account_dir(&state.attachment_dir, account_id)?;
    tokio::fs::create_dir_all(&account_dir)
        .await
        .map_err(|_| "Could not create private draft storage.".to_string())?;
    #[cfg(unix)]
    tokio::fs::set_permissions(
        &account_dir,
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .await
    .map_err(|_| "Could not secure private draft storage.".to_string())?;
    let mut attachments = Vec::new();
    let mut created_tokens = Vec::new();
    let result = async {
        if selected.len() > 100 {
            return Err("Choose no more than 100 attachments.".into());
        }
        let mut total = 0usize;
        for path in selected {
            let bytes = read_attachment_source(&path, mail::MAX_MESSAGE_BYTES as u64).await?;
            total = total.saturating_add(bytes.len());
            if total > mail::MAX_OUTGOING_BYTES {
                return Err("The selected attachments are too large.".into());
            }
            let token = write_managed_file(state, account_id, &account_dir, &bytes).await?;
            created_tokens.push(token.clone());
            attachments.push(ComposeAttachment {
                token,
                filename: security::safe_filename(
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("attachment"),
                ),
                content_type: Some(
                    mime_guess::from_path(&path)
                        .first_or_octet_stream()
                        .to_string(),
                ),
                inline,
                content_id: None,
                size: Some(bytes.len()),
            });
        }
        Ok(attachments)
    }
    .await;
    if result.is_err() {
        release_attachment_tokens(state, account_id, created_tokens.iter().map(String::as_str))
            .await;
    }
    result
}

#[tauri::command]
pub async fn read_message_inline_image(
    account_id: String,
    message_id: i64,
    attachment_id: String,
    state: State<'_, AppState>,
) -> CommandResult<InlineImageResult> {
    let cached = state.db.message_meta(message_id, &account_id)?;
    ensure_message_content_for(&account_id, message_id, &state, Need::Full).await?;
    let raw = state.db.raw_message(message_id, &account_id)?;
    let (content_type, bytes) = tokio::task::spawn_blocking(move || {
        let (aliases, current) = mail::parse::attachment_id_variants(&raw)?;
        let attachment =
            resolve_attachment_id(&cached.attachments, &aliases, &current, &attachment_id)
                .filter(|item| item.inline && item.content_id.is_some())
                .ok_or_else(|| "Inline image not found.".to_string())?;
        if !security::is_allowed_image_content_type(&attachment.content_type) {
            return Err("This inline image format is not supported.".to_string());
        }
        if attachment.size > 20 * 1024 * 1024 {
            return Err("This inline image is too large.".to_string());
        }
        let (_, bytes) = mail::extract_attachment(&raw, &attachment.id)?;
        if bytes.len() > 20 * 1024 * 1024 {
            return Err("This inline image is too large.".to_string());
        }
        Ok::<_, String>((attachment.content_type.clone(), bytes))
    })
    .await
    .map_err(|_| "Could not load the inline image.".to_string())??;
    let _ = content_type;
    let sniffed = security::detect_image_mime(&bytes)
        .ok_or_else(|| "This inline image format is not supported.".to_string())?;
    let pixel_count = security::image_pixel_count(&bytes, sniffed, 20_000_000)
        .ok_or_else(|| "This inline image format is not supported.".to_string())?;
    Ok(InlineImageResult {
        data_url: format!("data:{sniffed};base64,{}", STANDARD.encode(bytes)),
        pixel_count,
    })
}

/// Compose previews decode at most this many image bytes.
const MAX_COMPOSE_IMAGE_BYTES: usize = 20 * 1024 * 1024;

#[tauri::command]
pub async fn read_compose_image(
    token: String,
    account_id: String,
    state: State<'_, AppState>,
) -> CommandResult<String> {
    let path = state.db.resolve_file(&token, &account_id)?;
    if !path.is_absolute() {
        return Err("Choose a valid image file.".into());
    }
    let metadata = tokio::fs::symlink_metadata(&path)
        .await
        .map_err(|_| "Choose a valid image file.".to_string())?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("Choose a valid image file.".into());
    }
    if metadata.len() > MAX_COMPOSE_IMAGE_BYTES as u64 {
        return Err("That image is too large.".into());
    }
    let bytes = bounded_file::read_regular_file(&path, MAX_COMPOSE_IMAGE_BYTES)
        .await
        .map_err(|error| match error {
            BoundedFileError::TooLarge => "That image is too large.".to_string(),
            BoundedFileError::Unavailable => "Could not read that image.".to_string(),
        })?;
    let mime = security::detect_image_mime(&bytes)
        .filter(|mime| security::image_within_pixel_limit(&bytes, mime))
        .ok_or_else(|| "Choose a PNG, JPEG, GIF, or WebP image.".to_string())?;
    Ok(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
}

#[tauri::command]
pub async fn release_compose_attachments(
    account_id: String,
    tokens: Vec<String>,
    state: State<'_, AppState>,
) -> CommandResult<()> {
    state.db.account(&account_id)?;
    release_attachment_tokens(&state, &account_id, tokens.iter().map(String::as_str)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::parse::{attachment_id_variants, parse_message, parse_partial_message};

    fn compose_preview_app(
        path: &Path,
        token: &str,
    ) -> (
        tauri::App<tauri::test::MockRuntime>,
        tempfile::TempDir,
        String,
    ) {
        use crate::models::{
            AccountRecord, AccountSummary, BodyFormat, ProviderKind, ServerConfig, TlsMode,
        };
        use tauri::Manager;

        let app_dir = tempfile::tempdir().unwrap();
        let db = crate::db::Database::memory();
        let account_id = "preview-account".to_string();
        let account = AccountRecord {
            summary: AccountSummary {
                notify_new_mail: true,
                id: account_id.clone(),
                provider: ProviderKind::Manual,
                provider_id: None,
                app_password_policy: None,
                app_password_url: None,
                password_format: None,
                email: "preview@example.test".into(),
                display_name: "Preview".into(),
                sync_state: "idle".into(),
                error: None,
                aliases: vec![],
                auth_method: "password".into(),
                signature: String::new(),
                signature_html: String::new(),
                reply_to: String::new(),
                color: None,
                default_body_format: BodyFormat::Html,
            },
            imap: ServerConfig {
                host: "imap.example.test".into(),
                port: 993,
                tls_mode: TlsMode::Tls,
                username: "preview@example.test".into(),
                trusted_certificate: None,
            },
            smtp: ServerConfig {
                host: "smtp.example.test".into(),
                port: 465,
                tls_mode: TlsMode::Tls,
                username: "preview@example.test".into(),
                trusted_certificate: None,
            },
        };
        db.insert_account(&account).unwrap();
        db.grant_file(
            token,
            &account_id,
            path,
            std::fs::metadata(path).unwrap().len(),
        )
        .unwrap();
        let settings =
            crate::settings::SettingsStore::load(app_dir.path().join("settings.json"), &db)
                .unwrap();
        let app = tauri::test::mock_app();
        app.app_handle().manage(crate::commands::AppState::new(
            db,
            settings,
            app_dir.path().to_path_buf(),
        ));
        (app, app_dir, account_id)
    }

    #[tokio::test]
    async fn compose_preview_preserves_valid_image_mime_and_bytes() {
        use tauri::Manager;

        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("preview.png");
        // A 1x1 PNG header, so the header-only pixel budget accepts it.
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0preview");
        std::fs::write(&image, &bytes).unwrap();
        let (app, _app_dir, account_id) = compose_preview_app(&image, "preview-token");
        let state = app.app_handle().state::<AppState>();

        let preview = read_compose_image("preview-token".into(), account_id, state)
            .await
            .unwrap();
        assert_eq!(
            preview,
            format!("data:image/png;base64,{}", STANDARD.encode(bytes))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn compose_preview_rejects_a_static_symlink() {
        use tauri::Manager;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.png");
        let link = dir.path().join("link.png");
        std::fs::write(&target, b"\x89PNG\r\n\x1a\nprivate fixture").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let (app, _app_dir, account_id) = compose_preview_app(&link, "symlink-token");
        let state = app.app_handle().state::<AppState>();

        let error = read_compose_image("symlink-token".into(), account_id, state)
            .await
            .unwrap_err();
        assert_eq!(error.code, "invalidInput");
        assert!(!error.message.contains(link.to_str().unwrap()));
    }

    // Failure modes: stale prefix IDs stop resolving after a full fetch;
    // duplicate filenames select the wrong part; or unrelated IDs are accepted.
    #[test]
    fn resolves_partial_and_legacy_ids_to_the_same_full_message_parts() {
        let long_payload = "QUJD\r\n".repeat(4000);
        let raw = format!(
            "From: Jane <jane@example.test>\r\nSubject: Synthetic attachments\r\nContent-Type: multipart/mixed; boundary=\"bnd\"\r\n\r\n\
             --bnd\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello\r\n\
             --bnd\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"report.pdf\"; size=99\r\nContent-ID: <first@example.test>\r\nContent-Transfer-Encoding: base64\r\n\r\nQUJD\r\n\
             --bnd\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"report.pdf\"\r\nContent-ID: <second@example.test>\r\nContent-Transfer-Encoding: base64\r\n\r\n{long_payload}\r\n--bnd--\r\n"
        );
        let marker = b"QUJD\r\nQUJD\r\n";
        let cut = raw
            .as_bytes()
            .windows(marker.len())
            .position(|window| window == marker)
            .unwrap()
            + marker.len();
        let partial = parse_partial_message(
            7,
            &raw.as_bytes()[..cut],
            raw.len() as u64,
            true,
            false,
            None,
        )
        .unwrap()
        .expect("synthetic partial message is usable");
        let full = parse_message(7, raw.as_bytes(), true, false, None).unwrap();

        assert_eq!(partial.attachments.len(), 2);
        assert_eq!(full.attachments.len(), 2);
        assert_eq!(partial.attachments[0].size, 99);
        assert_eq!(partial.attachments[1].size, 0);
        assert!(full.attachments.iter().all(|item| item.size > 0));
        assert_ne!(partial.attachments[0].id, full.attachments[0].id);
        assert_ne!(partial.attachments[0].size, full.attachments[0].size);
        assert_eq!(
            partial.attachments[0].filename,
            partial.attachments[1].filename
        );
        let (aliases, parsed_full) = attachment_id_variants(raw.as_bytes())
            .expect("full MIME can reproduce prefix and current attachment IDs");
        assert_eq!(
            parsed_full
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            full.attachments
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            aliases
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            partial
                .attachments
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(aliases[0].size, 99);
        assert_eq!(aliases[1].size, 0);

        let requested = partial
            .attachments
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>();
        let chosen = chosen_message_files(
            &partial.attachments,
            &aliases,
            &full.attachments,
            &requested,
        )
        .expect("both prefix IDs map to their exact full parts");
        assert_eq!(
            chosen
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            full.attachments
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(chosen[0].content_id, partial.attachments[0].content_id);
        assert_eq!(chosen[1].content_id, partial.attachments[1].content_id);

        let first_operation = resolve_attachment_id(
            &partial.attachments,
            &aliases,
            &full.attachments,
            &partial.attachments[0].id,
        )
        .expect("the first operation resolves the prefix ID after full fetch");
        assert_eq!(
            first_operation.content_id,
            partial.attachments[0].content_id
        );

        let later_operation = resolve_attachment_id(
            &full.attachments,
            &aliases,
            &full.attachments,
            &partial.attachments[0].id,
        )
        .expect(
            "the original prefix ID still resolves after another operation cached full metadata",
        );
        assert_eq!(
            later_operation.content_id,
            partial.attachments[0].content_id
        );

        let mut legacy = partial.attachments.clone();
        legacy[0].id = crate::mail::parse::legacy_attachment_id(0, "report.pdf");
        let resolved = resolve_attachment_id(&legacy, &aliases, &full.attachments, &legacy[0].id)
            .expect("legacy cached ID maps by its original part position");
        assert_eq!(resolved.content_id, partial.attachments[0].content_id);

        let mut unrelated = partial.attachments.clone();
        unrelated[0].filename = "different.pdf".into();
        unrelated[0].id = crate::mail::parse::attachment_id(
            &unrelated[0].filename,
            unrelated[0].content_id.as_deref(),
            unrelated[0].size as usize,
            0,
        );
        assert!(
            resolve_attachment_id(&unrelated, &aliases, &full.attachments, &unrelated[0].id)
                .is_none()
        );
    }

    // Failure modes for the risky-file warning:
    // 1. A double extension (invoice.pdf.exe) is judged by its first part.
    // 2. Trailing dots, spaces, or bidi controls hide the real extension.
    // 3. Upper-case extensions slip through.
    // 4. Ordinary documents and pictures trigger the warning.
    #[test]
    fn risky_file_names_judge_the_saved_extension() {
        let risky = risky_file_names([
            "invoice.pdf.exe",
            "setup.EXE",
            "notes.js. ",
            "photo\u{202e}gnp.scr",
            "Login.html",
            "report.pdf",
            "picture.jpeg",
            "budget.xlsx",
            "README",
        ]);
        assert_eq!(
            risky,
            vec![
                "invoice.pdf.exe",
                "setup.EXE",
                "notes.js",
                "photognp.scr",
                "Login.html"
            ]
        );
    }

    // 5. Web-archive, desktop-launcher, shortcut, and macro-template types
    //    used in mail attacks are not flagged.
    #[test]
    fn risky_file_names_cover_launchers_archives_and_macro_templates() {
        let names = [
            "page.mht",
            "page.MHTML",
            "a.xhtml",
            "a.xht",
            "a.svgz",
            "run.desktop",
            "console.msc",
            "app.application",
            "app.appref-ms",
            "x.settingcontent-ms",
            "x.library-ms",
            "x.search-ms",
            "start.jnlp",
            "x.wsc",
            "x.sct",
            "x.ps1xml",
            "x.psd1",
            "x.psc1",
            "x.mpkg",
            "x.terminal",
            "x.webloc",
            "x.inetloc",
            "x.workflow",
            "x.scpt",
            "x.dotm",
            "x.xltm",
            "x.ppam",
            "x.ppsm",
            "x.sldm",
            "x.iqy",
            "x.slk",
            "x.cab",
            "x.website",
            "x.gadget",
            "x.hlp",
            "x.ins",
            "x.isp",
            "run.tool",
            "app.msixbundle",
            "store.appinstaller",
            "update.msu",
        ];
        assert_eq!(risky_file_names(names).len(), names.len());
    }

    // Failure mode: save-all warns from prefix metadata and misses risky files
    // downloaded only after the full-body fetch.
    #[test]
    fn save_all_risky_names_use_full_message_attachments() {
        let safe = "From: Jane <jane@example.test>\r\nSubject: Late attachment\r\nContent-Type: multipart/mixed; boundary=\"bnd\"\r\n\r\n\
             --bnd\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello\r\n\
             --bnd\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"report.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\nQUJD\r\n\
             --bnd\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=\"notes.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\nQUJD\r\n\
             --bnd\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"setup.exe\"\r\nContent-Transfer-Encoding: base64\r\n\r\nTVpB\r\n--bnd--\r\n";
        let setup_marker = "--bnd\r\nContent-Type: application/octet-stream";
        let cut = safe
            .find(setup_marker)
            .expect("fixture includes late executable part");
        let partial = parse_partial_message(
            1,
            &safe.as_bytes()[..cut],
            safe.len() as u64,
            true,
            false,
            None,
        )
        .unwrap()
        .expect("partial fixture");
        let full = parse_message(1, safe.as_bytes(), true, false, None).unwrap();
        let prefix_risky = risky_file_names(regular_file_names(&partial.attachments));
        let full_risky = risky_file_names(regular_file_names(&full.attachments));
        assert!(!prefix_risky.iter().any(|name| name.ends_with(".exe")));
        assert!(full_risky.iter().any(|name| name == "setup.exe"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn user_chosen_save_refuses_a_symlink_destination() {
        // Failure mode: tokio::fs::write follows the symlink and overwrites the target.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("secret.bin");
        let link = dir.path().join("save-as.bin");
        std::fs::write(&target, b"secret").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let error = write_user_chosen_file(&link, b"MZ").await.unwrap_err();
        assert_eq!(error, USER_SAVE_FAILURE);
        assert_eq!(std::fs::read(&target).unwrap(), b"secret");
    }

    #[tokio::test]
    async fn user_chosen_save_writes_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        write_user_chosen_file(&path, b"hello").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        write_user_chosen_file(&path, b"updated").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"updated");
    }

    #[tokio::test]
    async fn selected_absent_attachment_destination_is_not_replaced() {
        // Failure mode: a file created after the save dialog is silently overwritten.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("selected.bin");
        let snapshot = bounded_file::snapshot_destination(&path).unwrap();
        std::fs::write(&path, b"concurrent file").unwrap();

        let error =
            super::write_user_chosen_file_with_snapshot(&path, snapshot, b"attachment bytes")
                .await
                .unwrap_err();

        assert_eq!(error, USER_SAVE_FAILURE);
        assert_eq!(std::fs::read(&path).unwrap(), b"concurrent file");
    }

    struct FailingWriter;

    impl tokio::io::AsyncWrite for FailingWriter {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            std::task::Poll::Ready(Err(io::Error::other("disk full")))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn user_chosen_failed_overwrite_keeps_existing_file() {
        // Failure mode: a failed overwrite deletes the user's existing file.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        std::fs::write(&path, b"keep me").unwrap();
        let error = super::write_user_chosen_file_with(&path, b"replacement", |file, _| {
            use std::io::Write as _;
            file.write_all(b"partial")?;
            Err(io::Error::other("simulated flush failure"))
        })
        .await
        .unwrap_err();
        assert_eq!(error, USER_SAVE_FAILURE);
        assert_eq!(std::fs::read(&path).unwrap(), b"keep me");
    }

    #[tokio::test]
    async fn failed_attachment_write_removes_partial_file() {
        // Ways this can fail: a failed write leaves a partial file behind, a
        // successful write is deleted, or the error is swallowed.
        let dir = std::env::temp_dir().join(format!("postal-snap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let failed = dir.join("failed.bin");
        std::fs::write(&failed, b"partial").unwrap();
        assert!(
            super::write_all_or_remove(FailingWriter, &failed, b"data", true)
                .await
                .is_err()
        );
        assert!(!failed.exists());

        let kept = dir.join("kept.bin");
        std::fs::write(&kept, b"").unwrap();
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&kept)
            .await
            .unwrap();
        super::write_all_or_remove(file, &kept, b"hello", true)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&kept).unwrap(), b"hello");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pasted_images_keep_real_picture_bytes() {
        let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let (bytes, mime, name) = pasted_image(png).unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(name, "Pasted image.png");
        assert!(bytes.starts_with(b"\x89PNG"));
        assert_eq!(
            pasted_image("aGVsbG8=").unwrap_err(),
            "Choose a PNG, JPEG, GIF, or WebP image."
        );
        assert_eq!(
            pasted_image("%%%").unwrap_err(),
            "Could not read that image."
        );
        assert_eq!(
            pasted_image(&"A".repeat(MAX_PASTED_IMAGE_BYTES * 2 + 1)).unwrap_err(),
            "That image is too large."
        );
    }

    #[test]
    fn chosen_files_keep_only_the_requested_message_files() {
        let files = vec![
            file("notes", false),
            file("photo", true),
            file("budget", false),
        ];
        assert_eq!(
            chosen_message_files(&files, &files, &files, &["budget".into()])
                .unwrap()
                .iter()
                .map(|item| item.id.as_str())
                .collect::<Vec<_>>(),
            vec!["budget"]
        );
        assert!(chosen_message_files(&files, &files, &files, &[]).is_err());
        assert!(chosen_message_files(&files, &files, &files, &["photo".into()]).is_err());
        assert!(chosen_message_files(&files, &files, &files, &["missing".into()]).is_err());
        assert!(
            chosen_message_files(&files, &files, &files, &["notes".into(), "notes".into()])
                .is_err()
        );
    }

    fn file(id: &str, inline: bool) -> Attachment {
        Attachment {
            id: id.into(),
            filename: format!("{id}.bin"),
            content_type: "application/octet-stream".into(),
            size: 4,
            content_id: None,
            inline,
        }
    }

    #[test]
    fn forwarded_message_names_use_the_subject() {
        assert_eq!(forwarded_message_filename("Picnic plan"), "Picnic plan.eml");
        assert_eq!(forwarded_message_filename(""), "message.eml");
        assert_eq!(forwarded_message_filename("notes.eml"), "notes.eml");
        assert_eq!(forwarded_message_filename("a/b:c"), "abc.eml");
    }

    // Failure modes for attachment sources (picker and drop):
    // 1. A directory is accepted.
    // 2. A symlink is followed, so a link can smuggle another file in.
    // 3. A file over the per-file limit is read into memory first.
    // 4. A missing file panics or the error names the path.
    // 5. A regular file is refused or its bytes change.

    #[tokio::test]
    async fn regular_files_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        std::fs::write(&path, b"hello").unwrap();
        assert_eq!(read_attachment_source(&path, 1024).await.unwrap(), b"hello");
    }

    #[tokio::test]
    async fn directories_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let error = read_attachment_source(dir.path(), 1024).await.unwrap_err();
        assert!(!error.contains(dir.path().to_str().unwrap()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, b"secret").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(read_attachment_source(&link, 1024).await.is_err());
    }

    #[tokio::test]
    async fn oversized_files_are_refused_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.bin");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(2048).unwrap();
        let error = read_attachment_source(&path, 1024).await.unwrap_err();
        assert!(error.contains("too large"));
    }

    #[test]
    fn save_all_names_stay_in_the_chosen_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"keep").unwrap();
        let mut used = HashSet::new();
        let first = allocate_attachment_path(dir.path(), "../notes.txt", &mut used).unwrap();
        let second = allocate_attachment_path(dir.path(), "notes.txt", &mut used).unwrap();
        assert_eq!(first, dir.path().join("notes-2.txt"));
        assert_eq!(second, dir.path().join("notes-3.txt"));
        assert_eq!(first.parent(), Some(dir.path()));
        assert!(std::fs::read(dir.path().join("notes.txt")).unwrap() == b"keep");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn new_file_open_never_follows_a_symlink() {
        // Failure modes:
        // 1. A symlink at the name is followed and its target is truncated.
        // 2. A dangling symlink is followed and creates a file outside the folder.
        // 3. An existing regular file is truncated instead of refused.
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("secret.txt");
        let dangling = outside.path().join("missing.txt");
        std::fs::write(&target, b"secret").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("link.txt")).unwrap();
        std::os::unix::fs::symlink(&dangling, dir.path().join("dangling.txt")).unwrap();
        std::fs::write(dir.path().join("kept.txt"), b"keep").unwrap();
        for name in ["link.txt", "dangling.txt", "kept.txt"] {
            let error = create_new_file(&dir.path().join(name)).await.err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        }
        assert_eq!(std::fs::read(&target).unwrap(), b"secret");
        assert!(!dangling.exists());
        assert_eq!(std::fs::read(dir.path().join("kept.txt")).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn save_all_does_not_replace_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("secret.txt");
        std::fs::write(&target, b"secret").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("notes.txt")).unwrap();
        let mut used = HashSet::new();
        let path = allocate_attachment_path(dir.path(), "notes.txt", &mut used).unwrap();
        assert_eq!(path, dir.path().join("notes-2.txt"));
        assert_eq!(std::fs::read(&target).unwrap(), b"secret");
    }

    #[tokio::test]
    async fn message_eml_files_stay_in_the_folder_and_keep_their_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let mut used = HashSet::new();
        write_message_eml(
            dir.path(),
            "Weekend plans",
            b"From: Jane\r\n\r\nHi",
            &mut used,
        )
        .await
        .unwrap();
        write_message_eml(
            dir.path(),
            "Weekend plans",
            b"From: Ada\r\n\r\nLater",
            &mut used,
        )
        .await
        .unwrap();
        write_message_eml(dir.path(), "  ", b"From: Sam\r\n\r\nEmpty", &mut used)
            .await
            .unwrap();
        write_message_eml(
            dir.path(),
            "../../secret.eml",
            b"From: Pat\r\n\r\nStay",
            &mut used,
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("Weekend plans.eml")).unwrap(),
            b"From: Jane\r\n\r\nHi"
        );
        assert_eq!(
            std::fs::read(dir.path().join("Weekend plans-2.eml")).unwrap(),
            b"From: Ada\r\n\r\nLater"
        );
        assert_eq!(
            std::fs::read(dir.path().join("message.eml")).unwrap(),
            b"From: Sam\r\n\r\nEmpty"
        );
        let escaped = dir.path().join("secret.eml");
        assert_eq!(escaped.parent(), Some(dir.path()));
        assert_eq!(std::fs::read(&escaped).unwrap(), b"From: Pat\r\n\r\nStay");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn message_eml_does_not_replace_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("secret.eml");
        std::fs::write(&target, b"secret").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("Weekend plans.eml")).unwrap();
        let mut used = HashSet::new();
        write_message_eml(
            dir.path(),
            "Weekend plans",
            b"From: Jane\r\n\r\nHi",
            &mut used,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"secret");
        assert_eq!(
            std::fs::read(dir.path().join("Weekend plans-2.eml")).unwrap(),
            b"From: Jane\r\n\r\nHi"
        );
    }

    #[test]
    fn conversation_save_ids_collapse_duplicates_and_stop_at_200() {
        assert_eq!(normalize_conversation_ids(&[4, 4, 9]).unwrap(), vec![4, 9]);
        assert!(normalize_conversation_ids(&[]).is_err());
        let too_many: Vec<i64> = (1..=201).collect();
        assert_eq!(
            normalize_conversation_ids(&too_many).unwrap_err(),
            "Select up to 200 messages at a time."
        );
    }

    #[tokio::test]
    async fn conversation_files_share_one_folder_and_skip_inline_parts() {
        let photo = b"From: Jane <jane@example.com>\r\nTo: Sam <sam@example.com>\r\nSubject: Photo\r\nContent-Type: multipart/mixed; boundary=postal\r\n\r\n--postal\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nSee attached\r\n--postal\r\nContent-Type: image/png\r\nContent-Disposition: attachment; filename=\"photo.png\"\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n--postal\r\nContent-Type: image/png\r\nContent-Disposition: inline; filename=\"logo.png\"\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n--postal--\r\n";
        let notes = b"From: Jane <jane@example.com>\r\nTo: Sam <sam@example.com>\r\nSubject: Notes\r\nContent-Type: multipart/mixed; boundary=postal\r\n\r\n--postal\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nNotes\r\n--postal\r\nContent-Type: image/png\r\nContent-Disposition: attachment; filename=\"photo.png\"\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8h\r\n--postal\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=\"notes.txt\"\r\n\r\nBring sandwiches\r\n--postal--\r\n";
        let first = mail::parse::parse_message(1, photo, true, false, None).unwrap();
        let second = mail::parse::parse_message(2, notes, true, false, None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut used = HashSet::new();
        let saved = write_message_files(dir.path(), photo, &first.attachments, &mut used)
            .await
            .unwrap()
            + write_message_files(dir.path(), notes, &second.attachments, &mut used)
                .await
                .unwrap();
        assert_eq!(saved, 3);
        assert_eq!(
            std::fs::read(dir.path().join("photo.png")).unwrap(),
            b"hello"
        );
        assert_eq!(
            std::fs::read(dir.path().join("photo-2.png")).unwrap(),
            b"hello!"
        );
        assert_eq!(
            std::fs::read(dir.path().join("notes.txt")).unwrap(),
            b"Bring sandwiches"
        );
        assert!(!dir.path().join("logo.png").exists());
    }

    #[test]
    fn reply_files_keep_attachments_and_skip_inline_images() {
        let raw = b"From: Jane <jane@example.com>\r\nTo: Sam <sam@example.com>\r\nSubject: Photo\r\nContent-Type: multipart/mixed; boundary=postal\r\n\r\n--postal\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nSee attached\r\n--postal\r\nContent-Type: image/png\r\nContent-Disposition: attachment; filename=\"photo.png\"\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n--postal\r\nContent-Type: image/png\r\nContent-Disposition: inline; filename=\"logo.png\"\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n--postal--\r\n";
        let parsed = mail::parse::parse_message(1, raw, true, false, None).unwrap();
        let names: Vec<_> = super::reply_files(&parsed.attachments)
            .iter()
            .map(|item| item.filename.as_str())
            .collect();
        assert_eq!(names, vec!["photo.png"]);
    }

    // Failure modes covered here:
    // 1. A message with unknown content is treated as having no files and refused early.
    // 2. A conversation with one file is refused before the folder picker.
    // 3. A name collision across messages overwrites an earlier file.
    // 4. A saved file lacks the download mark on Windows.
    #[test]
    fn conversation_refusal_needs_proof_that_no_message_has_files() {
        assert!(conversation_lacks_files(&[Some(false), Some(false)]));
        assert!(!conversation_lacks_files(&[Some(false), None]));
        assert!(!conversation_lacks_files(&[Some(false), Some(true)]));
        assert!(!conversation_lacks_files(&[]));
    }

    #[tokio::test]
    async fn per_message_writes_keep_names_unique_across_messages() {
        let dir = tempfile::tempdir().unwrap();
        let mut used = HashSet::new();
        let first = b"From: Jane <jane@example.com>\r\nTo: Sam <sam@example.com>\r\nSubject: One\r\nContent-Type: multipart/mixed; boundary=postal\r\n\r\n--postal\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=\"plan.txt\"\r\n\r\nfirst\r\n--postal--\r\n";
        let second = b"From: Ada <ada@example.com>\r\nTo: Sam <sam@example.com>\r\nSubject: Two\r\nContent-Type: multipart/mixed; boundary=postal\r\n\r\n--postal\r\nContent-Type: text/plain\r\nContent-Disposition: attachment; filename=\"plan.txt\"\r\n\r\nsecond\r\n--postal--\r\n";
        for raw in [&first[..], &second[..]] {
            let parsed = mail::parse::parse_message(1, raw, true, false, None).unwrap();
            write_message_files(dir.path(), raw, &parsed.attachments, &mut used)
                .await
                .unwrap();
        }
        assert_eq!(
            std::fs::read(dir.path().join("plan.txt")).unwrap(),
            b"first"
        );
        assert_eq!(
            std::fs::read(dir.path().join("plan-2.txt")).unwrap(),
            b"second"
        );
    }

    #[tokio::test]
    async fn saved_files_carry_the_download_mark_contents() {
        let dir = tempfile::tempdir().unwrap();
        let mut used = HashSet::new();
        let path = write_new_file(dir.path(), "tool.exe", b"MZ", &mut used, "failed")
            .await
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"MZ");
        #[cfg(windows)]
        assert_eq!(
            std::fs::read_to_string(format!("{}:Zone.Identifier", path.display())).unwrap(),
            crate::download_mark::zone_identifier_contents()
        );
    }

    #[tokio::test]
    async fn missing_files_give_a_plain_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gone.txt");
        let error = read_attachment_source(&path, 1024).await.unwrap_err();
        assert!(!error.contains("gone.txt"));
    }

    #[tokio::test]
    async fn sparse_oversized_sources_are_refused_before_allocation() {
        // Failure modes: the metadata size is trusted into a buffer before
        // the limit is checked; the stream is read without a cap, so a file
        // that grew after admission exhausts memory; the error names the path.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.bin");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(128 * 1024 * 1024).unwrap();
        let error = read_attachment_source(&path, 1024).await.unwrap_err();
        assert_eq!(error, "That attachment is too large.");
        assert!(!error.contains("sparse.bin"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_user_chosen_file_rejects_fifo_and_symlinks_without_blocking() {
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("save-pipe.txt");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            write_user_chosen_file(&fifo, b"data"),
        )
        .await
        .expect("saving over a FIFO must not hang");
        assert!(result.is_err());

        let target = dir.path().join("target.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(write_user_chosen_file(&link, b"overwrite").await.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    }
}
