use std::{
    collections::{HashMap, HashSet},
    sync::{LazyLock, Mutex},
};

use futures_util::TryStreamExt;
use mail_parser::{MessageParser, MimeHeaders};

use super::parse::{
    attachment_id, legacy_attachment_id, normalize_rfc_message_id, parsed_addresses,
    validate_mime_resource_shape,
};
use super::sync::body_fetch_query;
use super::{
    BodyBudget, ImapSession, RemoteDraftAttachment, RemoteDraftData, RemoteDraftLocation,
    RemoteDraftSnapshot, IMAP_COMMAND_TIMEOUT, MAX_ATTACHMENTS, MAX_MESSAGE_BYTES, MAX_MIME_PARTS,
};
use crate::{
    date_time::{format_rfc3339, now_utc},
    models::AccountRecord,
    security::{redact_error, safe_filename},
};

/// Cumulative delivered-body cap for one draft import chunk. The declared
/// RFC822.SIZE only filters which UIDs are requested; the delivered length and
/// this cumulative budget bound what is retained.
const DRAFT_BATCH_TOTAL_BYTES: usize = MAX_MESSAGE_BYTES;
const MAX_DRAFT_FETCH_ROWS_PER_PASS: usize = 100;
const MAX_DRAFT_FETCH_GROUP_ROWS: usize = 100;
const MAX_DRAFT_FETCH_CURSORS: usize = 64;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct DraftCursorKey {
    account_id: String,
    mailbox: String,
    uid_validity: u32,
}

impl DraftCursorKey {
    fn new(account_id: &str, mailbox: &str, uid_validity: u32) -> Self {
        Self {
            account_id: account_id.to_string(),
            mailbox: mailbox.to_string(),
            uid_validity,
        }
    }
}

#[derive(Default)]
struct DraftFetchCursors {
    after_uid: HashMap<DraftCursorKey, u32>,
}

impl DraftFetchCursors {
    fn last_uid(&mut self, key: &DraftCursorKey) -> Option<u32> {
        self.remove_old_generations(key);
        self.after_uid.get(key).copied()
    }

    fn advance(&mut self, key: &DraftCursorKey, uid: u32) {
        self.remove_old_generations(key);
        if !self.after_uid.contains_key(key) && self.after_uid.len() >= MAX_DRAFT_FETCH_CURSORS {
            if let Some(oldest) = self.after_uid.keys().next().cloned() {
                self.after_uid.remove(&oldest);
            }
        }
        self.after_uid.insert(key.clone(), uid);
    }

    fn remove(&mut self, key: &DraftCursorKey) {
        self.after_uid.remove(key);
    }

    fn remove_mailbox(&mut self, account_id: &str, mailbox: &str) {
        self.after_uid
            .retain(|key, _| key.account_id != account_id || key.mailbox != mailbox);
    }

    fn remove_old_generations(&mut self, current: &DraftCursorKey) {
        self.after_uid.retain(|key, _| {
            key.account_id != current.account_id
                || key.mailbox != current.mailbox
                || key.uid_validity == current.uid_validity
        });
    }

    fn remove_account(&mut self, account_id: &str) {
        self.after_uid.retain(|key, _| key.account_id != account_id);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.after_uid.len()
    }

    #[cfg(test)]
    fn contains(&self, key: &DraftCursorKey) -> bool {
        self.after_uid.contains_key(key)
    }
}

static DRAFT_FETCH_CURSORS: LazyLock<Mutex<DraftFetchCursors>> =
    LazyLock::new(|| Mutex::new(DraftFetchCursors::default()));

pub fn forget_account_cursors(account_id: &str) {
    DRAFT_FETCH_CURSORS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove_account(account_id);
}

fn known_draft_uids_for_validity(
    known_uids: &HashSet<u32>,
    known_uid_validity: Option<u32>,
    selected_uid_validity: u32,
) -> HashSet<u32> {
    if known_uid_validity == Some(selected_uid_validity) {
        known_uids.clone()
    } else {
        HashSet::new()
    }
}

fn next_draft_fetch_uids(
    server_uids: &[u32],
    known_uids: &HashSet<u32>,
    after_uid: Option<u32>,
    limit: usize,
) -> Vec<u32> {
    let unknown = server_uids
        .iter()
        .copied()
        .filter(|uid| !known_uids.contains(uid))
        .collect::<Vec<_>>();
    if unknown.is_empty() {
        return Vec::new();
    }
    let start = after_uid.map_or(0, |after| unknown.partition_point(|uid| *uid <= after));
    unknown[start..]
        .iter()
        .chain(unknown[..start].iter())
        .take(limit.min(unknown.len()))
        .copied()
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_remote_draft(
    account: &AccountRecord,
    password: &str,
    mailbox: &str,
    message_id: &str,
    bytes: &[u8],
    previous_uid: Option<u32>,
    previous_uid_validity: Option<u32>,
) -> Result<RemoteDraftLocation, String> {
    let mut session = super::pool::checkout(account, password).await?;
    let wire_mailbox = session.mailbox_name(mailbox);
    let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.select(&wire_mailbox))
        .await
        .map_err(|_| "Draft synchronization timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Draft synchronization"))?;
    let selected_uid_validity = selected.uid_validity.ok_or_else(|| {
        "The Drafts folder identity is unavailable; Postal Snap kept the local draft safely."
            .to_string()
    })?;
    let capabilities = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.capabilities())
        .await
        .map_err(|_| "Draft synchronization timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Draft synchronization"))?;
    if previous_uid.is_some() && !capabilities.has_str("UIDPLUS") {
        return Err("This mail server cannot safely replace synchronized drafts.".into());
    }
    let mut matching = search_message_id(&mut session, message_id, "Draft synchronization").await?;
    if matching.is_empty() {
        tokio::time::timeout(
            super::send::append_timeout(bytes.len()),
            session.append(&wire_mailbox, Some("(\\Draft)"), None, bytes),
        )
        .await
        .map_err(|_| "Draft upload timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Draft upload"))?;
        let refreshed = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.select(&wire_mailbox))
            .await
            .map_err(|_| "Draft synchronization timed out.".to_string())?
            .map_err(|error| redact_error(&error, "Draft synchronization"))?;
        if refreshed.uid_validity != Some(selected_uid_validity) {
            return Err(
                "The Drafts folder changed; Postal Snap kept the local draft safely.".into(),
            );
        }
        matching = search_message_id(&mut session, message_id, "Draft synchronization").await?;
    }
    let uid = matching
        .into_iter()
        .max()
        .ok_or_else(|| "The uploaded draft could not be confirmed.".to_string())?;
    if previous_uid_validity == Some(selected_uid_validity) {
        if let Some(previous_uid) = previous_uid.filter(|previous_uid| *previous_uid != uid) {
            tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
                session
                    .uid_store(previous_uid.to_string(), "+FLAGS.SILENT (\\Deleted)")
                    .await
                    .map_err(|error| redact_error(&error, "Draft replacement"))?
                    .try_collect::<Vec<_>>()
                    .await
                    .map_err(|error| redact_error(&error, "Draft replacement"))
            })
            .await
            .map_err(|_| "Draft replacement timed out.".to_string())??;
            tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
                session
                    .uid_expunge(previous_uid.to_string())
                    .await
                    .map_err(|error| redact_error(&error, "Draft replacement"))?
                    .try_collect::<Vec<_>>()
                    .await
                    .map_err(|error| redact_error(&error, "Draft replacement"))
            })
            .await
            .map_err(|_| "Draft replacement timed out.".to_string())??;
        }
    }
    session.release();
    Ok(RemoteDraftLocation {
        uid,
        uid_validity: Some(selected_uid_validity),
    })
}

pub async fn delete_remote_draft(
    account: &AccountRecord,
    password: &str,
    mailbox: &str,
    uid: u32,
    expected_uid_validity: Option<u32>,
) -> Result<(), String> {
    let expected_uid_validity = expected_uid_validity.ok_or_else(|| {
        "The Drafts folder identity is unavailable; Postal Snap kept the local draft safely."
            .to_string()
    })?;
    let mut session = super::pool::checkout(account, password).await?;
    let wire_mailbox = session.mailbox_name(mailbox);
    let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.select(&wire_mailbox))
        .await
        .map_err(|_| "Draft deletion timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Draft deletion"))?;
    if selected.uid_validity != Some(expected_uid_validity) {
        return Err("The Drafts folder changed; Postal Snap kept the local draft safely.".into());
    }
    let capabilities = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.capabilities())
        .await
        .map_err(|_| "Draft deletion timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Draft deletion"))?;
    if !capabilities.has_str("UIDPLUS") {
        return Err("This mail server cannot safely delete synchronized drafts.".into());
    }
    tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
        session
            .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Deleted)")
            .await
            .map_err(|error| redact_error(&error, "Draft deletion"))?
            .try_collect::<Vec<_>>()
            .await
            .map_err(|error| redact_error(&error, "Draft deletion"))
    })
    .await
    .map_err(|_| "Draft deletion timed out.".to_string())??;
    tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
        session
            .uid_expunge(uid.to_string())
            .await
            .map_err(|error| redact_error(&error, "Draft deletion"))?
            .try_collect::<Vec<_>>()
            .await
            .map_err(|error| redact_error(&error, "Draft deletion"))
    })
    .await
    .map_err(|_| "Draft deletion timed out.".to_string())??;
    session.release();
    Ok(())
}

#[cfg(test)]
pub async fn fetch_remote_drafts(
    account: &AccountRecord,
    password: &str,
    mailbox: &str,
    known_uids: &HashSet<u32>,
) -> Result<RemoteDraftSnapshot, String> {
    fetch_remote_drafts_for_validity(account, password, mailbox, known_uids, None).await
}

pub async fn fetch_remote_drafts_for_validity(
    account: &AccountRecord,
    password: &str,
    mailbox: &str,
    known_uids: &HashSet<u32>,
    known_uid_validity: Option<u32>,
) -> Result<RemoteDraftSnapshot, String> {
    let mut session = super::pool::checkout(account, password).await?;
    let wire_mailbox = session.mailbox_name(mailbox);
    let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.examine(&wire_mailbox))
        .await
        .map_err(|_| "Draft download timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Draft download"))?;
    let Some(selected_uid_validity) = selected.uid_validity else {
        DRAFT_FETCH_CURSORS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove_mailbox(&account.summary.id, mailbox);
        return Err(
            "The Drafts folder identity is unavailable; server drafts were not imported."
                .to_string(),
        );
    };
    let known_uids =
        known_draft_uids_for_validity(known_uids, known_uid_validity, selected_uid_validity);
    let mut uids = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.uid_search("ALL"))
        .await
        .map_err(|_| "Draft download timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Draft download"))?
        .into_iter()
        .collect::<Vec<_>>();
    uids.sort_unstable();
    let cursor_key = DraftCursorKey::new(&account.summary.id, mailbox, selected_uid_validity);
    let after_uid = DRAFT_FETCH_CURSORS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .last_uid(&cursor_key);
    let unknown =
        next_draft_fetch_uids(&uids, &known_uids, after_uid, MAX_DRAFT_FETCH_ROWS_PER_PASS);
    if unknown.is_empty() {
        DRAFT_FETCH_CURSORS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&cursor_key);
    }
    let mut drafts = Vec::new();
    let mut budget = BodyBudget::default();
    let mut size_rows_left = MAX_DRAFT_FETCH_ROWS_PER_PASS;
    let mut size_uids_left = MAX_DRAFT_FETCH_ROWS_PER_PASS;
    for chunk in unknown.chunks(MAX_DRAFT_FETCH_GROUP_ROWS) {
        let remaining = budget.remaining(DRAFT_BATCH_TOTAL_BYTES);
        if remaining == 0 || size_rows_left == 0 || size_uids_left == 0 {
            break;
        }
        let requested = chunk.len().min(size_uids_left);
        let chunk = &chunk[..requested];
        size_uids_left -= requested;
        let set = chunk
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let mut size_rows = tokio::time::timeout(
            IMAP_COMMAND_TIMEOUT,
            session.uid_fetch(&set, "(UID RFC822.SIZE)"),
        )
        .await
        .map_err(|_| "Draft download timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Draft download"))?;
        let mut sizes = Vec::with_capacity(chunk.len());
        loop {
            let row = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, size_rows.try_next())
                .await
                .map_err(|_| "Draft download timed out.".to_string())?
                .map_err(|error| redact_error(&error, "Draft download"))?;
            let Some(row) = row else {
                break;
            };
            if sizes.len() >= chunk.len() {
                drop(size_rows);
                session.discard();
                return Err("Draft download returned too many messages.".into());
            }
            let Some(uid) = row.uid else {
                drop(size_rows);
                session.discard();
                return Err("Draft download returned an invalid message list.".into());
            };
            if !chunk.contains(&uid) {
                drop(size_rows);
                session.discard();
                return Err("Draft download returned an invalid message list.".into());
            }
            sizes.push((uid, row.size.and_then(|size| usize::try_from(size).ok())));
            size_rows_left -= 1;
        }
        drop(size_rows);
        if let Some(last_uid) = chunk.last() {
            DRAFT_FETCH_CURSORS
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .advance(&cursor_key, *last_uid);
        }
        let safe = fit_draft_fetches(&sizes, remaining);
        if safe.is_empty() {
            continue;
        }
        let safe_set = safe
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let body_query = body_fetch_query("UID INTERNALDATE");
        let mut fetched = tokio::time::timeout(
            IMAP_COMMAND_TIMEOUT,
            session.uid_fetch(safe_set, body_query),
        )
        .await
        .map_err(|_| "Draft download timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Draft download"))?;
        let mut fetched_rows = 0;
        let mut fetched_uids = std::collections::HashSet::with_capacity(safe.len());
        loop {
            let row = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, fetched.try_next())
                .await
                .map_err(|_| "Draft download timed out.".to_string())?
                .map_err(|error| redact_error(&error, "Draft download"))?;
            let Some(row) = row else {
                break;
            };
            fetched_rows += 1;
            if fetched_rows > safe.len() {
                drop(fetched);
                session.discard();
                return Err("Draft download returned too many messages.".into());
            }
            let Some(uid) = row.uid else {
                drop(fetched);
                session.discard();
                return Err("Draft download returned an invalid message list.".into());
            };
            if !safe.contains(&uid) || !fetched_uids.insert(uid) {
                drop(fetched);
                session.discard();
                return Err("Draft download returned an invalid message list.".into());
            }
            let Some(raw) = row.body() else { continue };
            if !budget.admit(raw.len(), MAX_MESSAGE_BYTES, DRAFT_BATCH_TOTAL_BYTES) {
                drop(fetched);
                session.discard();
                return Ok(RemoteDraftSnapshot {
                    uid_validity: Some(selected_uid_validity),
                    uids,
                    drafts,
                });
            }
            let updated_at = row
                .internal_date()
                .and_then(|date| date.checked_to_offset(time::UtcOffset::UTC))
                .map(format_rfc3339)
                .unwrap_or_else(|| format_rfc3339(now_utc()));
            let raw_owned = raw.to_vec();
            let parsed = tokio::task::spawn_blocking(move || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    parse_remote_draft(uid, &raw_owned, updated_at)
                }))
            })
            .await;
            if let Ok(Ok(Ok(draft))) = parsed {
                drafts.push(draft);
            }
        }
    }
    session.release();
    Ok(RemoteDraftSnapshot {
        uid_validity: Some(selected_uid_validity),
        uids,
        drafts,
    })
}

fn fit_draft_fetches(sizes: &[(u32, Option<usize>)], remaining: usize) -> Vec<u32> {
    let mut selected = Vec::new();
    let mut selected_size = 0usize;
    let mut seen = std::collections::HashSet::with_capacity(sizes.len());
    for (uid, size) in sizes {
        let Some(size) = size else { continue };
        if *uid == 0 || *size > MAX_MESSAGE_BYTES || !seen.insert(*uid) {
            continue;
        }
        if *size <= remaining.saturating_sub(selected_size) {
            selected.push(*uid);
            selected_size = selected_size.saturating_add(*size);
        }
    }
    selected
}

pub(crate) fn parse_remote_draft(
    uid: u32,
    raw: &[u8],
    updated_at: String,
) -> Result<RemoteDraftData, String> {
    validate_mime_resource_shape(raw)?;
    let message = MessageParser::default()
        .parse(raw)
        .ok_or_else(|| "A malformed server draft was skipped.".to_string())?;
    if message.parts.len() > MAX_MIME_PARTS || message.attachment_count() > MAX_ATTACHMENTS {
        return Err("A server draft exceeded safe MIME limits and was skipped.".into());
    }
    let attachments = message
        .attachments()
        .take(MAX_ATTACHMENTS)
        .map(|part| {
            let filename = safe_filename(part.attachment_name().unwrap_or("attachment"));
            let content_type = part
                .content_type()
                .and_then(|value| {
                    value
                        .subtype()
                        .map(|subtype| format!("{}/{subtype}", value.ctype()))
                })
                .unwrap_or_else(|| {
                    mime_guess::from_path(&filename)
                        .first_or_octet_stream()
                        .to_string()
                });
            RemoteDraftAttachment {
                filename,
                content_type,
                inline: part.content_id().is_some(),
                content_id: part.content_id().map(ToOwned::to_owned),
                bytes: part.contents().to_vec(),
            }
        })
        .collect();
    let has_html = message.html_body.iter().any(|&id| {
        matches!(
            message.part(id).map(|part| &part.body),
            Some(mail_parser::PartType::Html(_))
        )
    });
    let raw_html = if has_html {
        message.body_html(0).map(|body| body.into_owned())
    } else {
        None
    };
    Ok(RemoteDraftData {
        uid,
        message_id: message.message_id().and_then(normalize_rfc_message_id),
        updated_at,
        from: message
            .from()
            .and_then(|address| address.first())
            .and_then(|entry| entry.address.as_deref())
            .filter(|address| address.contains('@'))
            .map(ToOwned::to_owned),
        to: parsed_addresses(message.to()),
        cc: parsed_addresses(message.cc()),
        bcc: parsed_addresses(message.bcc()),
        subject: message.subject().unwrap_or_default().to_string(),
        has_html,
        html_body: raw_html
            .map(|html| crate::html_sanitize::sanitize_compose_html(&html))
            .unwrap_or_default(),
        text_body: message
            .body_text(0)
            .map(|body| body.into_owned())
            .unwrap_or_default(),
        in_reply_to: message.in_reply_to().as_text().map(ToOwned::to_owned),
        references: message
            .references()
            .as_text_list()
            .map(|values| values.iter().map(|value| value.to_string()).collect()),
        attachments,
    })
}

pub(crate) async fn search_message_id(
    session: &mut ImapSession,
    message_id: &str,
    context: &str,
) -> Result<Vec<u32>, String> {
    search_header_id(session, "Message-ID", message_id, context).await
}

/// `header` is one of the two names this client writes. Anything else is refused.
pub(crate) async fn search_header_id(
    session: &mut ImapSession,
    header: &str,
    message_id: &str,
    context: &str,
) -> Result<Vec<u32>, String> {
    if header != "Message-ID" && header != "Resent-Message-ID" {
        return Err(format!("{context} could not be confirmed."));
    }
    let value = message_id
        .chars()
        .filter(|character| !character.is_control())
        .take(998)
        .collect::<String>()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let mut matches = tokio::time::timeout(
        IMAP_COMMAND_TIMEOUT,
        session.uid_search(format!("HEADER {header} \"{value}\"")),
    )
    .await
    .map_err(|_| format!("{context} timed out."))?
    .map_err(|error| redact_error(&error, context))?
    .into_iter()
    .collect::<Vec<_>>();
    matches.sort_unstable();
    Ok(matches)
}

pub fn extract_attachment(raw: &[u8], requested_id: &str) -> Result<(String, Vec<u8>), String> {
    validate_mime_resource_shape(raw)?;
    let message = MessageParser::default()
        .parse(raw)
        .ok_or_else(|| "The attachment could not be decoded.".to_string())?;
    for (index, part) in message.attachments().take(MAX_ATTACHMENTS).enumerate() {
        let filename = safe_filename(part.attachment_name().unwrap_or("attachment"));
        let stable = attachment_id(&filename, part.content_id(), part.len(), index);
        if stable == requested_id || legacy_attachment_id(index, &filename) == requested_id {
            return Ok((filename, part.contents().to_vec()));
        }
    }
    Err("Attachment not found.".into())
}

#[cfg(test)]
mod tests {
    use super::{
        fit_draft_fetches, known_draft_uids_for_validity, next_draft_fetch_uids,
        parse_remote_draft, DraftCursorKey, DraftFetchCursors, MAX_DRAFT_FETCH_ROWS_PER_PASS,
    };
    use crate::mail::BodyBudget;
    use std::collections::HashSet;

    #[test]
    fn draft_scan_advances_past_unknown_ineligible_front_pages() {
        // Failure modes:
        // 1. Oversized or missing-size drafts remain unknown and pin every
        //    pass to the same first UIDs.
        // 2. The full UID inventory is lost while rotating fetch pages.
        let key = DraftCursorKey::new("account-a", "Drafts", 7);
        let mut cursors = DraftFetchCursors::default();
        let inventory = (1..=201).collect::<Vec<_>>();
        let known = HashSet::new();
        let first = next_draft_fetch_uids(
            &inventory,
            &known,
            cursors.last_uid(&key),
            MAX_DRAFT_FETCH_ROWS_PER_PASS,
        );
        assert_eq!(first.first(), Some(&1));
        assert_eq!(first.len(), MAX_DRAFT_FETCH_ROWS_PER_PASS);
        let ineligible = first
            .iter()
            .enumerate()
            .map(|(index, uid)| {
                (
                    *uid,
                    (index % 2 == 0).then_some(super::MAX_MESSAGE_BYTES + 1),
                )
            })
            .collect::<Vec<_>>();
        assert!(fit_draft_fetches(&ineligible, super::MAX_MESSAGE_BYTES).is_empty());
        cursors.advance(&key, *first.last().unwrap());

        let next = next_draft_fetch_uids(
            &inventory,
            &known,
            cursors.last_uid(&key),
            MAX_DRAFT_FETCH_ROWS_PER_PASS,
        );
        assert_eq!(next.first(), Some(&101));
        assert_eq!(next.len(), MAX_DRAFT_FETCH_ROWS_PER_PASS);
        assert_eq!(inventory.len(), 201);
    }

    #[test]
    fn draft_scan_cursors_are_isolated_and_old_uidvalidity_is_removed() {
        // Failure modes: one account or mailbox inherits another's cursor, or
        // a recreated Drafts folder reuses the prior UID sequence.
        let mut cursors = DraftFetchCursors::default();
        let drafts_v7 = DraftCursorKey::new("account-a", "Drafts", 7);
        cursors.advance(&drafts_v7, 100);
        assert_eq!(cursors.last_uid(&drafts_v7), Some(100));
        assert_eq!(
            cursors.last_uid(&DraftCursorKey::new("account-b", "Drafts", 7)),
            None
        );
        assert_eq!(
            cursors.last_uid(&DraftCursorKey::new("account-a", "Sent", 7)),
            None
        );

        let drafts_v8 = DraftCursorKey::new("account-a", "Drafts", 8);
        assert_eq!(cursors.last_uid(&drafts_v8), None);
        assert_eq!(cursors.len(), 0);
        assert!(!cursors.contains(&drafts_v7));
    }

    #[test]
    fn only_same_generation_uids_are_excluded_from_draft_fetches() {
        // Failure modes: unknown or changed UIDVALIDITY hides current drafts
        // because old mailbox-scoped UIDs are treated as current.
        let known = HashSet::from([3, 8]);
        assert!(known_draft_uids_for_validity(&known, None, 7).is_empty());
        assert!(known_draft_uids_for_validity(&known, Some(6), 7).is_empty());
        assert_eq!(known_draft_uids_for_validity(&known, Some(7), 7), known);
    }

    #[test]
    fn draft_fetch_plan_respects_the_remaining_body_budget() {
        // Failure modes:
        // 1. Bodies are requested after the per-pass budget is spent.
        // 2. A fetch group requests more declared bytes than remain.
        // 3. Missing or individually oversized drafts consume the budget.
        let sizes = [
            (1, Some(40)),
            (2, Some(20)),
            (3, Some(10)),
            (4, None),
            (5, Some(super::MAX_MESSAGE_BYTES + 1)),
        ];

        assert_eq!(fit_draft_fetches(&sizes, 50), vec![1, 3]);
        assert!(fit_draft_fetches(&sizes, 0).is_empty());
    }

    #[test]
    fn actual_draft_bytes_leave_budget_for_later_reads_only_when_they_fit() {
        // Failure modes: declared sizes are trusted over delivered bytes, or
        // an over-budget body is admitted and keeps the pass fetching.
        let mut budget = BodyBudget::default();
        assert!(budget.admit(30, 50, 50));
        assert_eq!(budget.remaining(50), 20);
        assert!(!budget.admit(21, 50, 50));
        assert_eq!(budget.remaining(50), 20);
    }

    // Failure modes:
    // 1. Plain-text remote draft claims has_html=true so Composer forces HTML mode.
    #[test]
    fn plain_text_remote_draft_keeps_has_html_false() {
        let raw = b"From: sam@example.com\r\nTo: jane@example.com\r\nSubject: Plain draft\r\nMIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello plain world.\r\n";
        let parsed = parse_remote_draft(1, raw, "2026-10-01T00:00:00Z".into()).unwrap();
        assert!(!parsed.has_html);
        assert!(parsed.html_body.is_empty());
        assert_eq!(parsed.text_body.trim(), "Hello plain world.");
    }
}
