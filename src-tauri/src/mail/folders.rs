use std::collections::HashSet;

use futures_util::TryStreamExt;

use super::keywords::{
    junk_store_plan, keyword_permitted, ColorChange, JUNK_KEYWORD, NOT_JUNK_KEYWORD,
};
use super::{ImapSession, IMAP_COMMAND_TIMEOUT, MAX_MESSAGE_BYTES};
use crate::{models::AccountRecord, security::redact_error};

const MAX_REPLAY_MATCH_CANDIDATES: usize = 64;
const MAX_REPLAY_COMPARE_BYTES: usize = MAX_MESSAGE_BYTES * 2;
const MAX_REPLAY_VERIFY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// A failed mailbox operation that keeps the terminal/transient distinction
/// the redacted error string cannot carry. Terminal failures must not be
/// replayed forever from the offline queue.
#[derive(Debug, Clone)]
pub struct MailboxOperationError {
    pub terminal: bool,
    pub needs_attention: bool,
    pub message: String,
}

impl MailboxOperationError {
    pub(crate) fn transient(message: String) -> Self {
        Self {
            terminal: false,
            needs_attention: false,
            message,
        }
    }

    pub(crate) fn terminal(message: String) -> Self {
        Self {
            terminal: true,
            needs_attention: false,
            message,
        }
    }

    pub(crate) fn needs_attention(message: String) -> Self {
        Self {
            terminal: false,
            needs_attention: true,
            message,
        }
    }
}

impl std::fmt::Display for MailboxOperationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl From<MailboxOperationError> for String {
    fn from(error: MailboxOperationError) -> Self {
        error.message
    }
}

/// Terminal only when the server names a condition that retrying cannot fix.
/// Response codes win over wording; a NO or BAD without either stays transient
/// so an unclear refusal is never dropped from the queue.
fn classify_imap_failure(error: &async_imap::error::Error) -> bool {
    match error {
        async_imap::error::Error::No(message) | async_imap::error::Error::Bad(message) => {
            let lower = message.to_ascii_lowercase();
            if TRANSIENT_IMAP_CODES.iter().any(|code| lower.contains(code)) {
                return false;
            }
            if TERMINAL_IMAP_CODES.iter().any(|code| lower.contains(code)) {
                return true;
            }
            DEFINITE_IMAP_WORDING
                .iter()
                .any(|text| lower.contains(text))
        }
        async_imap::error::Error::Validate(_) => true,
        _ => false,
    }
}

/// Codes that clear on retry. async-imap keeps unrecognised codes in the
/// text, and recognised ones appear as Debug names.
const TRANSIENT_IMAP_CODES: &[&str] = &["[unavailable]", "[inuse]", "[limit]", "[serverbug]"];

/// Codes that name a permanent condition for this exact operation.
const TERMINAL_IMAP_CODES: &[&str] = &[
    "[nonexistent]",
    "[trycreate]",
    "some(trycreate)",
    "[expungeissued]",
];

/// Servers that send no code but say the target is gone.
const DEFINITE_IMAP_WORDING: &[&str] = &[
    "does not exist",
    "no such mailbox",
    "no such message",
    "unknown mailbox",
];

fn remote_failure(error: async_imap::error::Error, action: &str) -> MailboxOperationError {
    let message = redact_error(&error, action);
    if classify_imap_failure(&error) {
        MailboxOperationError::terminal(message)
    } else {
        MailboxOperationError::transient(message)
    }
}

/// Replied/forwarded keyword set on the source message after a sent reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKeyword {
    Answered,
    Forwarded,
}

impl SourceKeyword {
    fn atom(self) -> &'static str {
        match self {
            Self::Answered => "\\Answered",
            Self::Forwarded => "$Forwarded",
        }
    }
}

/// `$Forwarded` is a custom keyword: only set it when the mailbox lets
/// clients create keywords (`\*`) or already lists it.
pub fn forwarded_permitted(permanent: &[async_imap::types::Flag<'_>]) -> bool {
    super::keywords::keyword_permitted(permanent, "$Forwarded")
}

/// Set one keyword on one message. `$Forwarded` on a server that forbids it
/// is skipped without error.
pub async fn set_remote_keyword(
    account: &AccountRecord,
    password: &str,
    mailbox: &str,
    uid: u32,
    expected_uid_validity: Option<u32>,
    keyword: SourceKeyword,
) -> Result<(), MailboxOperationError> {
    let expected_uid_validity = expected_uid_validity.ok_or_else(|| {
        MailboxOperationError::transient(
            "Mailbox identity is unavailable; refresh mail and try again.".to_string(),
        )
    })?;
    let mut session = super::pool::checkout(account, password)
        .await
        .map_err(|error| MailboxOperationError::transient(error.into()))?;
    let wire_mailbox = session.mailbox_name(mailbox);
    let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.select(&wire_mailbox))
        .await
        .map_err(|_| MailboxOperationError::transient("Message update timed out.".to_string()))?
        .map_err(|error| remote_failure(error, "Message update"))?;
    if selected.uid_validity != Some(expected_uid_validity) {
        return Err(MailboxOperationError::terminal(
            "This mailbox changed; refresh mail and try again.".to_string(),
        ));
    }
    if keyword == SourceKeyword::Forwarded && !forwarded_permitted(&selected.permanent_flags) {
        session.release();
        return Ok(());
    }
    let command = format!("+FLAGS.SILENT ({})", keyword.atom());
    tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
        session
            .uid_store(uid.to_string(), command)
            .await
            .map_err(|error| remote_failure(error, "Message update"))?
            .try_collect::<Vec<_>>()
            .await
            .map_err(|error| remote_failure(error, "Message update"))
    })
    .await
    .map_err(|_| MailboxOperationError::transient("Message update timed out.".to_string()))??;
    session.release();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn set_remote_flags(
    account: &AccountRecord,
    password: &str,
    mailbox: &str,
    uid: u32,
    expected_uid_validity: Option<u32>,
    is_read: Option<bool>,
    is_starred: Option<bool>,
    color: Option<ColorChange>,
) -> Result<(), MailboxOperationError> {
    set_remote_uid_flags(
        account,
        password,
        mailbox,
        &[uid],
        expected_uid_validity,
        is_read,
        is_starred,
        color,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn set_remote_uid_flags(
    account: &AccountRecord,
    password: &str,
    mailbox: &str,
    uids: &[u32],
    expected_uid_validity: Option<u32>,
    is_read: Option<bool>,
    is_starred: Option<bool>,
    color: Option<ColorChange>,
) -> Result<(), MailboxOperationError> {
    if uids.is_empty() {
        return Ok(());
    }
    let expected_uid_validity = expected_uid_validity.ok_or_else(|| {
        MailboxOperationError::transient(
            "Mailbox identity is unavailable; refresh mail and try again.".to_string(),
        )
    })?;
    let mut session = super::pool::checkout(account, password)
        .await
        .map_err(|error| MailboxOperationError::transient(error.into()))?;
    let wire_mailbox = session.mailbox_name(mailbox);
    let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.select(&wire_mailbox))
        .await
        .map_err(|_| MailboxOperationError::transient("Message update timed out.".to_string()))?
        .map_err(|error| remote_failure(error, "Message update"))?;
    if selected.uid_validity != Some(expected_uid_validity) {
        return Err(MailboxOperationError::terminal(
            "This mailbox changed; refresh mail and try again.".to_string(),
        ));
    }
    let keywords = super::keywords::color_bits_permitted(&selected.permanent_flags);
    store_uid_flags_selected(
        &mut session,
        uids,
        FlagUpdate {
            is_read,
            is_starred,
            color,
            keywords,
        },
        "Message update",
    )
    .await?;
    session.release();
    Ok(())
}

/// One flag update for a set of UIDs in the selected mailbox.
#[derive(Clone, Copy, Default)]
struct FlagUpdate {
    is_read: Option<bool>,
    is_starred: Option<bool>,
    color: Option<ColorChange>,
    keywords: bool,
}

async fn store_uid_flags_selected(
    session: &mut ImapSession,
    uids: &[u32],
    update: FlagUpdate,
    action: &str,
) -> Result<(), MailboxOperationError> {
    if uids.is_empty() {
        return Ok(());
    }
    let set = uids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let commands = super::keywords::flag_store_commands(
        update.is_read,
        update.is_starred,
        update.color,
        update.keywords,
    );
    for operation in commands {
        tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
            session
                .uid_store(set.clone(), operation)
                .await
                .map_err(|error| remote_failure(error, action))?
                .try_collect::<Vec<_>>()
                .await
                .map_err(|error| remote_failure(error, action))
        })
        .await
        .map_err(|_| MailboxOperationError::transient(format!("{action} timed out.")))??;
    }
    Ok(())
}

#[derive(Clone, Copy, Default)]
pub struct MoveReplayFlags {
    pub is_read: Option<bool>,
    pub is_starred: Option<bool>,
    pub color: Option<ColorChange>,
    /// From the mailbox's recorded PERMANENTFLAGS at the last SELECT.
    pub keywords_permitted: bool,
}

#[derive(Clone, Copy, Default)]
pub struct MoveOptions<'a> {
    pub message_id: Option<&'a str>,
    /// Set when replaying an offline move so an already-applied server move is
    /// recognized instead of copied twice.
    pub dedupe_existing: bool,
    /// Latest queued source flags, copied to an existing destination before
    /// the replay removes its source.
    pub replay_flags: Option<MoveReplayFlags>,
    /// Junk training for the source copy: `Some(true)` into junk, `Some(false)` out.
    pub junk_keyword: Option<bool>,
}

pub async fn move_remote(
    account: &AccountRecord,
    password: &str,
    source: &str,
    destination: &str,
    uid: u32,
    expected_uid_validity: Option<u32>,
    options: MoveOptions<'_>,
) -> Result<(), MailboxOperationError> {
    move_remote_inner(
        account,
        password,
        source,
        destination,
        &[uid],
        expected_uid_validity,
        options,
    )
    .await
}

#[derive(Default)]
pub struct CopyOptions<'a> {
    pub message_id: Option<&'a str>,
    /// Set on replay so a copy that already landed is not stored twice.
    pub dedupe_existing: bool,
}

/// Copy one message. The source stays.
pub async fn copy_remote(
    account: &AccountRecord,
    password: &str,
    source: &str,
    destination: &str,
    uid: u32,
    expected_uid_validity: Option<u32>,
    options: CopyOptions<'_>,
) -> Result<(), MailboxOperationError> {
    let expected_uid_validity = expected_uid_validity.ok_or_else(|| {
        MailboxOperationError::transient(
            "Mailbox identity is unavailable; refresh mail and try again.".to_string(),
        )
    })?;
    let mut session = super::pool::checkout(account, password)
        .await
        .map_err(|error| MailboxOperationError::transient(error.into()))?;
    let wire_source = session.mailbox_name(source);
    let wire_destination = session.mailbox_name(destination);
    let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.select(&wire_source))
        .await
        .map_err(|_| MailboxOperationError::transient("Copy timed out.".to_string()))?
        .map_err(|error| remote_failure(error, "Copy"))?;
    if selected.uid_validity != Some(expected_uid_validity) {
        return Err(MailboxOperationError::terminal(
            "This mailbox changed; refresh mail and try again.".to_string(),
        ));
    }
    if options.dedupe_existing {
        let search = options
            .message_id
            .and_then(header_message_id_search)
            .ok_or_else(|| {
                MailboxOperationError::needs_attention(
                    "Copy replay cannot be verified; the offline change needs attention."
                        .to_string(),
                )
            })?;
        match matching_destination_content(
            &mut session,
            &wire_source,
            &wire_destination,
            uid,
            expected_uid_validity,
            &search,
            "Copy",
        )
        .await?
        {
            ReplayContentMatch::ExistingCopy { .. } => {
                session.release();
                return Ok(());
            }
            ReplayContentMatch::SourceMissing => {
                return Err(MailboxOperationError::terminal(
                    "This message is no longer available on the server.".to_string(),
                ));
            }
            ReplayContentMatch::NoMatch => {}
        }
    }
    tokio::time::timeout(
        IMAP_COMMAND_TIMEOUT,
        session.uid_copy(uid.to_string(), &wire_destination),
    )
    .await
    .map_err(|_| MailboxOperationError::transient("Copy timed out.".to_string()))?
    .map_err(|error| remote_failure(error, "Copy"))?;
    session.release();
    Ok(())
}

/// Copy several messages in one IMAP command. The source messages stay.
pub async fn copy_remote_uids(
    account: &AccountRecord,
    password: &str,
    source: &str,
    destination: &str,
    uids: &[u32],
    expected_uid_validity: Option<u32>,
) -> Result<(), MailboxOperationError> {
    if uids.is_empty() {
        return Ok(());
    }
    let expected_uid_validity = expected_uid_validity.ok_or_else(|| {
        MailboxOperationError::transient(
            "Mailbox identity is unavailable; refresh mail and try again.".to_string(),
        )
    })?;
    let mut session = super::pool::checkout(account, password)
        .await
        .map_err(|error| MailboxOperationError::transient(error.into()))?;
    let wire_source = session.mailbox_name(source);
    let wire_destination = session.mailbox_name(destination);
    let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.select(&wire_source))
        .await
        .map_err(|_| MailboxOperationError::transient("Copy timed out.".to_string()))?
        .map_err(|error| remote_failure(error, "Copy"))?;
    if selected.uid_validity != Some(expected_uid_validity) {
        return Err(MailboxOperationError::terminal(
            "This mailbox changed; refresh mail and try again.".to_string(),
        ));
    }
    let set = uids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    tokio::time::timeout(
        IMAP_COMMAND_TIMEOUT,
        session.uid_copy(set, &wire_destination),
    )
    .await
    .map_err(|_| MailboxOperationError::transient("Copy timed out.".to_string()))?
    .map_err(|error| remote_failure(error, "Copy"))?;
    session.release();
    Ok(())
}

/// Whether the server advertises MOVE. Batched replay only moves in bulk
/// when it does, because MOVE is atomic per UID set.
pub async fn server_supports_move(
    account: &AccountRecord,
    password: &str,
) -> Result<bool, MailboxOperationError> {
    let session = super::pool::checkout(account, password)
        .await
        .map_err(|error| MailboxOperationError::transient(error.into()))?;
    let supported = session.capabilities.mv;
    session.release();
    Ok(supported)
}

/// Bulk move with optional junk training on the source UIDs.
#[allow(clippy::too_many_arguments)]
pub async fn move_remote_uids_with_junk(
    account: &AccountRecord,
    password: &str,
    source: &str,
    destination: &str,
    uids: &[u32],
    expected_uid_validity: Option<u32>,
    junk_keyword: Option<bool>,
) -> Result<(), MailboxOperationError> {
    move_remote_inner(
        account,
        password,
        source,
        destination,
        uids,
        expected_uid_validity,
        MoveOptions {
            junk_keyword,
            ..MoveOptions::default()
        },
    )
    .await
}

fn quote_imap_search(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The dedupe SEARCH for a Message-ID, or None when the id is unsafe to send.
/// None means no dedupe: the copy or move proceeds as a normal operation.
fn header_message_id_search(raw: &str) -> Option<String> {
    // Checked before trimming so a trailing CR or LF also disables the search.
    if raw.trim().is_empty() || !raw.is_ascii() || raw.chars().any(|c| c.is_ascii_control()) {
        return None;
    }
    Some(format!(
        "HEADER Message-ID \"{}\"",
        quote_imap_search(raw.trim())
    ))
}

async fn fetch_replay_body(
    session: &mut ImapSession,
    uid: u32,
    action: &str,
) -> Result<Option<Vec<u8>>, MailboxOperationError> {
    let query = super::sync::body_fetch_query("UID RFC822.SIZE");
    let timeout = super::sync::download_timeout(MAX_MESSAGE_BYTES as u64);
    let mut rows = tokio::time::timeout(timeout, async {
        session
            .uid_fetch(uid.to_string(), query)
            .await
            .map_err(|error| remote_failure(error, action))?
            .try_collect::<Vec<_>>()
            .await
            .map_err(|error| remote_failure(error, action))
    })
    .await
    .map_err(|_| MailboxOperationError::transient(format!("{action} timed out.")))??;
    // Invalid BODY evidence must not masquerade as a missing source message.
    rows.retain(|item| item.uid == Some(uid) || item.body().is_some());
    if rows.len() > 1 {
        return Err(MailboxOperationError::transient(format!(
            "Could not safely verify whether the {action} already completed."
        )));
    }
    let Some(item) = rows.pop() else {
        return Ok(None);
    };
    if item.uid != Some(uid) {
        return Err(MailboxOperationError::transient(format!(
            "The mail server returned a different message while verifying {action}."
        )));
    }
    let Some(body) = item.body() else {
        return Err(MailboxOperationError::transient(format!(
            "The mail server did not return the message needed to verify {action}."
        )));
    };
    let Some(size) = item.size else {
        return Err(MailboxOperationError::transient(format!(
            "The mail server did not return the message size needed to verify {action}."
        )));
    };
    if size as usize > MAX_MESSAGE_BYTES || body.len() > MAX_MESSAGE_BYTES {
        return Err(MailboxOperationError::transient(format!(
            "The message could not be bounded for safe {action} replay."
        )));
    }
    if body.len() != size as usize {
        return Err(MailboxOperationError::transient(format!(
            "The mail server returned incomplete content while verifying {action}."
        )));
    }
    Ok(Some(body.to_vec()))
}

async fn replay_uid_exists(
    session: &mut ImapSession,
    uid: u32,
    action: &str,
) -> Result<bool, MailboxOperationError> {
    let rows = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
        session
            .uid_fetch(uid.to_string(), "(UID)")
            .await
            .map_err(|error| remote_failure(error, action))?
            .try_collect::<Vec<_>>()
            .await
            .map_err(|error| remote_failure(error, action))
    })
    .await
    .map_err(|_| MailboxOperationError::transient(format!("{action} timed out.")))??;
    Ok(rows.iter().any(|item| item.uid == Some(uid)))
}

async fn verify_replayed_flags(
    session: &mut ImapSession,
    uid: u32,
    flags: MoveReplayFlags,
    action: &str,
) -> Result<(), MailboxOperationError> {
    let mut rows = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
        session
            .uid_fetch(uid.to_string(), "(UID FLAGS)")
            .await
            .map_err(|error| remote_failure(error, action))?
            .try_collect::<Vec<_>>()
            .await
            .map_err(|error| remote_failure(error, action))
    })
    .await
    .map_err(|_| MailboxOperationError::transient(format!("{action} timed out.")))??;
    rows.retain(|item| item.uid == Some(uid));
    if rows.len() != 1 {
        return Err(MailboxOperationError::transient(format!(
            "The copied message changed while verifying {action}; the source was kept."
        )));
    }
    let item = rows.pop().expect("one fetched row was checked");
    if item.uid != Some(uid) {
        return Err(MailboxOperationError::transient(format!(
            "The mail server returned a different message while verifying {action}."
        )));
    }
    let (seen, flagged) = item
        .flags()
        .fold((false, false), |(seen, flagged), flag| match flag {
            async_imap::types::Flag::Seen => (true, flagged),
            async_imap::types::Flag::Flagged => (seen, true),
            _ => (seen, flagged),
        });
    let names: Vec<String> = item
        .flags()
        .filter_map(|flag| match flag {
            async_imap::types::Flag::Custom(name) => Some(name.to_string()),
            _ => None,
        })
        .collect();
    let color = super::keywords::color_from_keyword_names(names.iter().map(String::as_str));
    let (expected_starred, expected_color) = match flags.color {
        Some(ColorChange::Set(value)) => (
            Some(true),
            Some(if flags.keywords_permitted { value } else { 0 }),
        ),
        Some(ColorChange::Clear) => (Some(false), None),
        None => (flags.is_starred, None),
    };
    if flags.is_read.is_some_and(|expected| expected != seen)
        || expected_starred.is_some_and(|expected| expected != flagged)
        || (flagged && expected_color.is_some_and(|expected| expected != color))
    {
        return Err(MailboxOperationError::transient(format!(
            "The mail server did not save the copied message flags for {action}; the source was kept."
        )));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplayContentMatch {
    SourceMissing,
    NoMatch,
    ExistingCopy { uid: u32, uid_validity: u32 },
}

/// Match full RFC822 content after a Message-ID search; the header alone is
/// not reliable identity. The selected mailbox is the source on return.
async fn matching_destination_content(
    session: &mut ImapSession,
    source: &str,
    destination: &str,
    source_uid: u32,
    expected_uid_validity: u32,
    search: &str,
    action: &str,
) -> Result<ReplayContentMatch, MailboxOperationError> {
    tokio::time::timeout(
        MAX_REPLAY_VERIFY_TIMEOUT,
        matching_destination_content_inner(
            session,
            source,
            destination,
            source_uid,
            expected_uid_validity,
            search,
            action,
        ),
    )
    .await
    .map_err(|_| {
        MailboxOperationError::transient(format!(
            "Could not safely verify whether the {action} already completed; the operation was kept."
        ))
    })?
}

async fn matching_destination_content_inner(
    session: &mut ImapSession,
    source: &str,
    destination: &str,
    source_uid: u32,
    expected_uid_validity: u32,
    search: &str,
    action: &str,
) -> Result<ReplayContentMatch, MailboxOperationError> {
    select_replay_source(session, source, expected_uid_validity, action).await?;
    if !replay_uid_exists(session, source_uid, action).await? {
        return Ok(ReplayContentMatch::SourceMissing);
    }

    let destination_selected =
        tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.select(destination))
            .await
            .map_err(|_| MailboxOperationError::transient(format!("{action} timed out.")))?
            .map_err(|error| remote_failure(error, action))?;
    let Some(destination_validity) = destination_selected.uid_validity else {
        return Err(MailboxOperationError::transient(format!(
            "The destination mailbox identity is unavailable; the {action} was kept for safety."
        )));
    };
    let existing = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.uid_search(search))
        .await
        .map_err(|_| MailboxOperationError::transient(format!("{action} timed out.")))?
        .map_err(|error| remote_failure(error, action))?;
    if existing.is_empty() {
        select_replay_destination(session, destination, destination_validity, action).await?;
        select_replay_source(session, source, expected_uid_validity, action).await?;
        return Ok(ReplayContentMatch::NoMatch);
    }
    if existing.len() > MAX_REPLAY_MATCH_CANDIDATES {
        return Err(MailboxOperationError::transient(format!(
            "Too many matching messages to verify {action} safely; the operation was kept."
        )));
    }
    select_replay_source(session, source, expected_uid_validity, action).await?;
    let Some(source_body) = fetch_replay_body(session, source_uid, action).await? else {
        return Ok(ReplayContentMatch::SourceMissing);
    };
    let source_size = source_body.len();
    select_replay_destination(session, destination, destination_validity, action).await?;
    let mut compared_bytes = source_size;
    let mut identical = None;
    for uid in existing {
        if let Some(body) = fetch_replay_body(session, uid, action).await? {
            compared_bytes = compared_bytes.saturating_add(body.len());
            if compared_bytes > MAX_REPLAY_COMPARE_BYTES {
                return Err(MailboxOperationError::transient(format!(
                    "Too many matching messages to verify {action} safely; the operation was kept."
                )));
            }
            if body == source_body && identical.replace(uid).is_some() {
                return Err(MailboxOperationError::transient(format!(
                    "Matching copies are ambiguous; the {action} was kept for safety."
                )));
            }
        }
    }
    select_replay_destination(session, destination, destination_validity, action).await?;
    select_replay_source(session, source, expected_uid_validity, action).await?;
    Ok(match identical {
        Some(uid) => ReplayContentMatch::ExistingCopy {
            uid,
            uid_validity: destination_validity,
        },
        None => ReplayContentMatch::NoMatch,
    })
}

async fn select_replay_destination(
    session: &mut ImapSession,
    destination: &str,
    expected_uid_validity: u32,
    action: &str,
) -> Result<(), MailboxOperationError> {
    let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.select(destination))
        .await
        .map_err(|_| MailboxOperationError::transient(format!("{action} timed out.")))?
        .map_err(|error| remote_failure(error, action))?;
    if selected.uid_validity != Some(expected_uid_validity) {
        return Err(MailboxOperationError::transient(format!(
            "The destination mailbox changed while verifying {action}; the operation was kept."
        )));
    }
    Ok(())
}

async fn select_replay_source(
    session: &mut ImapSession,
    source: &str,
    expected_uid_validity: u32,
    action: &str,
) -> Result<(), MailboxOperationError> {
    let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.select(source))
        .await
        .map_err(|_| MailboxOperationError::transient(format!("{action} timed out.")))?
        .map_err(|error| remote_failure(error, action))?;
    if selected.uid_validity != Some(expected_uid_validity) {
        return Err(MailboxOperationError::terminal(
            "This mailbox changed; refresh mail and try again.".to_string(),
        ));
    }
    Ok(())
}

async fn move_remote_inner(
    account: &AccountRecord,
    password: &str,
    source: &str,
    destination: &str,
    uids: &[u32],
    expected_uid_validity: Option<u32>,
    options: MoveOptions<'_>,
) -> Result<(), MailboxOperationError> {
    if uids.is_empty() {
        return Ok(());
    }
    let expected_uid_validity = expected_uid_validity.ok_or_else(|| {
        MailboxOperationError::transient(
            "Mailbox identity is unavailable; refresh mail and try again.".to_string(),
        )
    })?;
    let mut session = super::pool::checkout(account, password)
        .await
        .map_err(|error| MailboxOperationError::transient(error.into()))?;
    let wire_source = session.mailbox_name(source);
    let wire_destination = session.mailbox_name(destination);
    let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.select(&wire_source))
        .await
        .map_err(|_| MailboxOperationError::transient("Move timed out.".to_string()))?
        .map_err(|error| remote_failure(error, "Move"))?;
    if selected.uid_validity != Some(expected_uid_validity) {
        return Err(MailboxOperationError::terminal(
            "This mailbox changed; refresh mail and try again.".to_string(),
        ));
    }
    // Checked once per connection by the pool; saves a round trip per move.
    let can_move = session.capabilities.mv;
    let has_uidplus = session.capabilities.uidplus;
    if options.dedupe_existing
        && uids.len() == 1
        && !can_move
        && options
            .message_id
            .and_then(header_message_id_search)
            .is_none()
    {
        return Err(MailboxOperationError::needs_attention(
            "Fallback move replay cannot be verified; the offline change needs attention."
                .to_string(),
        ));
    }
    let set = uids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    if let Some(to_junk) = options.junk_keyword {
        // Best effort: NO/BAD is tolerated; timeout/IO discards the desynced socket.
        let keywords = keyword_permitted(&selected.permanent_flags, JUNK_KEYWORD)
            && keyword_permitted(&selected.permanent_flags, NOT_JUNK_KEYWORD);
        let mut need_reselect = false;
        for (junk_set, command) in junk_store_plan(uids, to_junk, keywords) {
            let outcome = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
                let stream = session.uid_store(junk_set, command).await?;
                stream.try_collect::<Vec<_>>().await
            })
            .await;
            let desynced = match outcome {
                Err(_) => true,
                Ok(Err(async_imap::error::Error::No(_) | async_imap::error::Error::Bad(_))) => {
                    false
                }
                Ok(Err(_)) => true,
                Ok(Ok(_)) => false,
            };
            if desynced {
                session.discard();
                session = super::pool::checkout(account, password)
                    .await
                    .map_err(|error| MailboxOperationError::transient(error.into()))?;
                need_reselect = true;
                break;
            }
        }
        if need_reselect {
            select_replay_source(&mut session, &wire_source, expected_uid_validity, "Move").await?;
        }
    }
    if options.dedupe_existing && uids.len() == 1 {
        if let Some(search) = options.message_id.and_then(header_message_id_search) {
            let replay_match = matching_destination_content(
                &mut session,
                &wire_source,
                &wire_destination,
                uids[0],
                expected_uid_validity,
                &search,
                "Move",
            )
            .await?;
            match replay_match {
                ReplayContentMatch::SourceMissing => {
                    return Err(MailboxOperationError::terminal(
                        "This message is no longer available on the server.".to_string(),
                    ));
                }
                ReplayContentMatch::NoMatch => {}
                ReplayContentMatch::ExistingCopy { uid, uid_validity } => {
                    if !has_uidplus {
                        return Err(MailboxOperationError::terminal(
                            "This mail server cannot safely move messages.".to_string(),
                        ));
                    }
                    if let Some(flags) = options.replay_flags.filter(|flags| {
                        flags.is_read.is_some()
                            || flags.is_starred.is_some()
                            || flags.color.is_some()
                    }) {
                        select_replay_destination(
                            &mut session,
                            &wire_destination,
                            uid_validity,
                            "Move",
                        )
                        .await?;
                        if !replay_uid_exists(&mut session, uid, "Move").await? {
                            return Err(MailboxOperationError::transient(
                                "The copied message changed while replaying its flags; the source was kept."
                                    .to_string(),
                            ));
                        }
                        store_uid_flags_selected(
                            &mut session,
                            &[uid],
                            FlagUpdate {
                                is_read: flags.is_read,
                                is_starred: flags.is_starred,
                                color: flags.color,
                                keywords: flags.keywords_permitted,
                            },
                            "Move",
                        )
                        .await?;
                        select_replay_destination(
                            &mut session,
                            &wire_destination,
                            uid_validity,
                            "Move",
                        )
                        .await?;
                        verify_replayed_flags(&mut session, uid, flags, "Move").await?;
                    }
                    select_replay_source(&mut session, &wire_source, expected_uid_validity, "Move")
                        .await?;
                    if !replay_uid_exists(&mut session, uids[0], "Move").await? {
                        return Err(MailboxOperationError::terminal(
                            "This message is no longer available on the server.".to_string(),
                        ));
                    }
                    tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
                        session
                            .uid_store(set.clone(), "+FLAGS.SILENT (\\Deleted)")
                            .await
                            .map_err(|error| remote_failure(error, "Move"))?
                            .try_collect::<Vec<_>>()
                            .await
                            .map_err(|error| remote_failure(error, "Move"))
                    })
                    .await
                    .map_err(|_| {
                        MailboxOperationError::transient("Move timed out.".to_string())
                    })??;
                    tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
                        session
                            .uid_expunge(set)
                            .await
                            .map_err(|error| remote_failure(error, "Move"))?
                            .try_collect::<Vec<_>>()
                            .await
                            .map_err(|error| remote_failure(error, "Move"))
                    })
                    .await
                    .map_err(|_| {
                        MailboxOperationError::transient("Move timed out.".to_string())
                    })??;
                    session.release();
                    return Ok(());
                }
            }
        }
    }
    if can_move {
        tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.uid_mv(set, &wire_destination))
            .await
            .map_err(|_| MailboxOperationError::transient("Move timed out.".to_string()))?
            .map_err(|error| remote_failure(error, "Move"))?;
    } else if has_uidplus {
        tokio::time::timeout(
            IMAP_COMMAND_TIMEOUT,
            session.uid_copy(set.clone(), &wire_destination),
        )
        .await
        .map_err(|_| MailboxOperationError::transient("Move timed out.".to_string()))?
        .map_err(|error| remote_failure(error, "Move"))?;
        tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
            session
                .uid_store(set.clone(), "+FLAGS.SILENT (\\Deleted)")
                .await
                .map_err(|error| remote_failure(error, "Move"))?
                .try_collect::<Vec<_>>()
                .await
                .map_err(|error| remote_failure(error, "Move"))
        })
        .await
        .map_err(|_| MailboxOperationError::transient("Move timed out.".to_string()))??;
        tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
            session
                .uid_expunge(set)
                .await
                .map_err(|error| remote_failure(error, "Move"))?
                .try_collect::<Vec<_>>()
                .await
                .map_err(|error| remote_failure(error, "Move"))
        })
        .await
        .map_err(|_| MailboxOperationError::transient("Move timed out.".to_string()))??;
    } else {
        return Err(MailboxOperationError::terminal(
            "This mail server cannot safely move messages.".to_string(),
        ));
    }
    session.release();
    Ok(())
}

pub async fn create_folder(
    account: &AccountRecord,
    password: &str,
    name: &str,
) -> Result<(), String> {
    let mut session = super::pool::checkout(account, password).await?;
    let wire_name = session.mailbox_name(name);
    let result = match tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.create(&wire_name)).await
    {
        Ok(inner) => inner.map_err(|error| redact_error(&error, "Folder creation")),
        Err(_) => Err("Creating the folder timed out.".to_string()),
    };
    if result.is_ok() {
        session.release();
    } else {
        session.discard();
    }
    result
}

pub async fn rename_folder(
    account: &AccountRecord,
    password: &str,
    old_name: &str,
    new_name: &str,
) -> Result<(), String> {
    let mut session = super::pool::checkout(account, password).await?;
    let wire_old_name = session.mailbox_name(old_name);
    let wire_new_name = session.mailbox_name(new_name);
    let result = match tokio::time::timeout(
        IMAP_COMMAND_TIMEOUT,
        session.rename(&wire_old_name, &wire_new_name),
    )
    .await
    {
        Ok(inner) => inner.map_err(|error| redact_error(&error, "Folder rename")),
        Err(_) => Err("Renaming the folder timed out.".to_string()),
    };
    if result.is_ok() {
        session.release();
    } else {
        session.discard();
    }
    result
}

pub async fn delete_folder(
    account: &AccountRecord,
    password: &str,
    name: &str,
) -> Result<(), String> {
    let mut session = super::pool::checkout(account, password).await?;
    let wire_name = session.mailbox_name(name);
    let result = match tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.delete(&wire_name)).await
    {
        Ok(inner) => inner.map_err(|error| redact_error(&error, "Folder deletion")),
        Err(_) => Err("Deleting the folder timed out.".to_string()),
    };
    if result.is_ok() {
        session.release();
    } else {
        session.discard();
    }
    result
}

#[cfg(test)]
thread_local! {
    static EMPTY_FOLDER_TIMEOUT_OVERRIDE: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
struct TestEmptyFolderTimeoutGuard;

#[cfg(test)]
impl TestEmptyFolderTimeoutGuard {
    fn install(timeout: std::time::Duration) -> Self {
        EMPTY_FOLDER_TIMEOUT_OVERRIDE.with(|slot| slot.set(Some(timeout)));
        Self
    }
}

#[cfg(test)]
impl Drop for TestEmptyFolderTimeoutGuard {
    fn drop(&mut self) {
        EMPTY_FOLDER_TIMEOUT_OVERRIDE.with(|slot| slot.set(None));
    }
}

fn empty_folder_timeout() -> std::time::Duration {
    #[cfg(test)]
    if let Some(limit) = EMPTY_FOLDER_TIMEOUT_OVERRIDE.with(std::cell::Cell::get) {
        return limit;
    }
    IMAP_COMMAND_TIMEOUT
}

pub async fn empty_folder(
    account: &AccountRecord,
    password: &str,
    name: &str,
    expected_uid_validity: Option<u32>,
    protected_uids: &[u32],
) -> Result<(), String> {
    let expected_uid_validity = expected_uid_validity.ok_or_else(|| {
        "Mailbox identity is unavailable; refresh mail and try again.".to_string()
    })?;
    let mut session = super::pool::checkout(account, password).await?;
    let wire_name = session.mailbox_name(name);
    let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.select(&wire_name))
        .await
        .map_err(|_| "Emptying the folder timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Folder empty"))?;
    if selected.uid_validity != Some(expected_uid_validity) {
        return Err("This mailbox changed; refresh mail and try again.".into());
    }
    if selected.exists == 0 {
        session.release();
        return Ok(());
    }
    let all_uids: Vec<u32> = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.uid_search("ALL"))
        .await
        .map_err(|_| "Emptying the folder timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Folder empty"))?
        .into_iter()
        .collect();
    if all_uids.is_empty() {
        session.release();
        return Ok(());
    }
    let sets = empty_folder_uid_sets(&all_uids, protected_uids)?;
    if sets.is_empty() {
        session.release();
        return Ok(());
    }
    let capabilities = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.capabilities())
        .await
        .map_err(|_| "Emptying the folder timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Folder empty"))?;
    if !capabilities.has_str("UIDPLUS") {
        session.release();
        return Err("This mail server cannot safely empty the folder.".into());
    }
    for set in sets {
        let flagged = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
            session
                .uid_store(set.clone(), "+FLAGS.SILENT (\\Deleted)")
                .await
                .map_err(|error| redact_error(&error, "Folder empty"))?
                .try_collect::<Vec<_>>()
                .await
                .map_err(|error| redact_error(&error, "Folder empty"))
        })
        .await;
        match flagged {
            Ok(Ok(_)) => {}
            Err(_) => {
                session.discard();
                return Err("Emptying the folder timed out.".into());
            }
            Ok(Err(error)) => {
                session.discard();
                return Err(error);
            }
        }
        let expunged = tokio::time::timeout(empty_folder_timeout(), async {
            session
                .uid_expunge(set)
                .await
                .map_err(|error| redact_error(&error, "Folder empty"))?
                .try_collect::<Vec<_>>()
                .await
                .map_err(|error| redact_error(&error, "Folder empty"))
        })
        .await;
        match expunged {
            Ok(Ok(_)) => {}
            Err(_) => {
                session.discard();
                return Err("Emptying the folder timed out.".into());
            }
            Ok(Err(error)) => {
                session.discard();
                return Err(error);
            }
        }
    }
    session.release();
    Ok(())
}

fn empty_folder_uid_sets(all_uids: &[u32], protected_uids: &[u32]) -> Result<Vec<String>, String> {
    if all_uids.contains(&0) {
        return Err("The server returned an invalid message identity.".into());
    }
    let protected = protected_uids.iter().copied().collect::<HashSet<_>>();
    let mut approved = all_uids
        .iter()
        .copied()
        .filter(|uid| !protected.contains(uid))
        .collect::<Vec<_>>();
    approved.sort_unstable();
    approved.dedup();
    approved.chunks(200).map(uid_set).collect()
}

/// Compressed UID range string (`1:3,5,7:9`) for STORE / COPY / EXPUNGE.
pub(crate) fn uid_set(uids: &[u32]) -> Result<String, String> {
    if uids.is_empty() || uids.len() > 200 || uids.contains(&0) {
        return Err("Choose up to 200 messages.".into());
    }
    let mut ordered = uids.to_vec();
    ordered.sort_unstable();
    ordered.dedup();
    let mut ranges = Vec::new();
    let mut start = ordered[0];
    let mut end = ordered[0];
    for &uid in &ordered[1..] {
        if uid == end.saturating_add(1) {
            end = uid;
        } else {
            ranges.push(if start == end {
                start.to_string()
            } else {
                format!("{start}:{end}")
            });
            start = uid;
            end = uid;
        }
    }
    ranges.push(if start == end {
        start.to_string()
    } else {
        format!("{start}:{end}")
    });
    Ok(ranges.join(","))
}

/// Delete specific Trash messages. UID EXPUNGE is limited to `uids`. A server
/// without UIDPLUS is told to clear `\Deleted` on that same set; this never
/// falls back to a mailbox-wide EXPUNGE.
pub async fn expunge_uids(
    account: &AccountRecord,
    password: &str,
    name: &str,
    expected_uid_validity: u32,
    uids: &[u32],
) -> Result<(), String> {
    let set = uid_set(uids)?;
    let mut session = super::pool::checkout(account, password).await?;
    let wire_name = session.mailbox_name(name);
    let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.select(&wire_name))
        .await
        .map_err(|_| "Deleting the message timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Delete message"))?;
    if selected.uid_validity != Some(expected_uid_validity) {
        session.release();
        return Err("This mailbox changed; refresh mail and try again.".into());
    }
    let flagged = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
        session
            .uid_store(set.clone(), "+FLAGS.SILENT (\\Deleted)")
            .await
            .map_err(|error| redact_error(&error, "Delete message"))?
            .try_collect::<Vec<_>>()
            .await
            .map_err(|error| redact_error(&error, "Delete message"))
    })
    .await
    .map_err(|_| "Deleting the message timed out.".to_string())?;
    if let Err(error) = flagged {
        session.discard();
        return Err(error);
    }
    let expunged = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
        session
            .uid_expunge(set.clone())
            .await
            .map_err(|error| redact_error(&error, "Delete message"))?
            .try_collect::<Vec<_>>()
            .await
            .map_err(|error| redact_error(&error, "Delete message"))
    })
    .await;
    match expunged {
        Ok(Ok(_)) => {
            session.release();
            Ok(())
        }
        // The command may still be running on the wire; the session cannot be reused.
        Err(_) => {
            session.discard();
            Err("Deleting the message timed out.".into())
        }
        // The server refused UID EXPUNGE; restore the flags on the same session.
        Ok(Err(_)) => {
            let restored = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
                session
                    .uid_store(set, "-FLAGS.SILENT (\\Deleted)")
                    .await
                    .map_err(|error| redact_error(&error, "Delete message"))?
                    .try_collect::<Vec<_>>()
                    .await
                    .map_err(|error| redact_error(&error, "Delete message"))
            })
            .await;
            if matches!(restored, Ok(Ok(_))) {
                session.release();
            } else {
                session.discard();
            }
            Err("This mail server cannot delete individual messages. Use Empty trash.".into())
        }
    }
}

/// Mark every message up to the current UIDNEXT as read on the server, not
/// only the ones cached locally. Mail arriving after the click stays unread.
pub async fn mark_folder_read(
    account: &AccountRecord,
    password: &str,
    mailbox: &str,
    expected_uid_validity: u32,
) -> Result<(), String> {
    let mut session = super::pool::checkout(account, password).await?;
    let wire_mailbox = session.mailbox_name(mailbox);
    let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.select(&wire_mailbox))
        .await
        .map_err(|_| "Marking the folder read timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Mark folder read"))?;
    if selected.uid_validity != Some(expected_uid_validity) {
        return Err("This mailbox changed; refresh mail and try again.".into());
    }
    if selected.exists == 0 {
        session.release();
        return Ok(());
    }
    if let Some(next) = selected.uid_next.filter(|&next| next > 1) {
        let newest = next - 1;
        tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
            session
                .uid_store(format!("1:{newest}"), "+FLAGS.SILENT (\\Seen)")
                .await
                .map_err(|error| redact_error(&error, "Mark folder read"))?
                .try_collect::<Vec<_>>()
                .await
                .map_err(|error| redact_error(&error, "Mark folder read"))
        })
        .await
        .map_err(|_| "Marking the folder read timed out.".to_string())??;
    } else {
        // Servers omitting UIDNEXT still have UNSEEN UIDs searchable on SELECT.
        let mut unseen: Vec<u32> =
            tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.uid_search("UNSEEN"))
                .await
                .map_err(|_| "Marking the folder read timed out.".to_string())?
                .map_err(|error| redact_error(&error, "Mark folder read"))?
                .into_iter()
                .collect();
        unseen.sort_unstable();
        for chunk in unseen.chunks(200) {
            let set = uid_set(chunk)?;
            tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
                session
                    .uid_store(set, "+FLAGS.SILENT (\\Seen)")
                    .await
                    .map_err(|error| redact_error(&error, "Mark folder read"))?
                    .try_collect::<Vec<_>>()
                    .await
                    .map_err(|error| redact_error(&error, "Mark folder read"))
            })
            .await
            .map_err(|_| "Marking the folder read timed out.".to_string())??;
        }
    }
    session.release();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{empty_folder_uid_sets, header_message_id_search, quote_imap_search, uid_set};

    // Failure modes for the dedupe SEARCH built from a Message-ID:
    // 1. CR or LF would split the IMAP command and inject a new command.
    // 2. NUL or tab could truncate or corrupt the quoted search string.
    // 3. Non-ASCII needs a charset/literal the dedupe search does not send.
    // 4. An unescaped quote or backslash would end the quoted string early.
    // 5. Empty input must not produce a match-everything search.
    // 6. A safe id must still produce the normal HEADER search.
    #[test]
    fn dedupe_search_is_skipped_for_unsafe_message_ids() {
        for bad in [
            "<a@b>\r\nA1 LOGOUT",
            "<a@b>\n",
            "<a\0@b>",
            "<a\t@b>",
            "<ä@b>",
            "",
            "   ",
        ] {
            assert_eq!(
                header_message_id_search(bad),
                None,
                "built search for {bad:?}"
            );
        }
    }

    #[test]
    fn dedupe_search_quotes_safe_message_ids() {
        assert_eq!(
            header_message_id_search("<a@b.example>").as_deref(),
            Some("HEADER Message-ID \"<a@b.example>\"")
        );
        assert_eq!(
            header_message_id_search(r#"<a"\@b>"#).as_deref(),
            Some(r#"HEADER Message-ID "<a\"\\@b>""#)
        );
    }

    #[test]
    fn quoted_search_never_emits_control_characters() {
        for byte in 0u8..=127 {
            let raw = format!("<a{}b@c>", byte as char);
            if let Some(search) = header_message_id_search(&raw) {
                assert!(!search.chars().any(|c| c.is_ascii_control()), "byte {byte}");
            }
        }
        assert_eq!(quote_imap_search(r#"a"\b"#), r#"a\"\\b"#);
    }

    #[test]
    fn uid_set_sorts_and_rejects_a_wide_delete() {
        assert_eq!(uid_set(&[4, 2, 4]).unwrap(), "2,4");
        assert!(uid_set(&[]).is_err());
        assert!(uid_set(&[0, 2]).is_err());
        assert!(uid_set(&[1; 201]).is_err());
    }

    #[test]
    fn empty_folder_plan_excludes_protected_uids_before_store_and_expunge() {
        // Failure modes:
        // 1. A protected UID is in the range marked \Deleted.
        // 2. UID EXPUNGE receives a wider set than the approved deletions.
        // 3. A large folder creates an overlong IMAP UID set.
        assert_eq!(
            empty_folder_uid_sets(&[1, 2, 3, 4, 5], &[2, 5]).unwrap(),
            vec!["1,3:4"]
        );
        assert!(empty_folder_uid_sets(&[2, 4], &[2, 4]).unwrap().is_empty());

        let large = (1..=401).collect::<Vec<_>>();
        let sets = empty_folder_uid_sets(&large, &[]).unwrap();
        assert_eq!(sets.len(), 3);
        assert_eq!(sets[0], "1:200");
        assert_eq!(sets[1], "201:400");
        assert_eq!(sets[2], "401");
    }

    fn empty_folder_test_account(port: u16) -> crate::models::AccountRecord {
        use crate::models::{
            AccountRecord, AccountSummary, BodyFormat, ProviderKind, ServerConfig, TlsMode,
        };
        let server = ServerConfig {
            host: "127.0.0.1".into(),
            port,
            tls_mode: TlsMode::Tls,
            username: "fixture@example.test".into(),
            trusted_certificate: Some(crate::mail::test_tls::CERT_PEM.into()),
        };
        AccountRecord {
            summary: AccountSummary {
                notify_new_mail: true,
                id: format!("b7-empty-{}", uuid::Uuid::new_v4()),
                provider: ProviderKind::ProtonBridge,
                provider_id: None,
                app_password_policy: None,
                app_password_url: None,
                password_format: None,
                email: "fixture@example.test".into(),
                display_name: "Fixture".into(),
                sync_state: "idle".into(),
                error: None,
                aliases: vec![],
                auth_method: "password".into(),
                signature: String::new(),
                signature_html: String::new(),
                reply_to: String::new(),
                color: None,
                default_body_format: BodyFormat::Plain,
            },
            imap: server.clone(),
            smtp: server,
        }
    }

    #[tokio::test]
    async fn empty_folder_without_uidplus_refuses_before_flagging_messages() {
        // Failure modes: the wrong folder is selected, the no-UIDPLUS refusal
        // is skipped, or a message is flagged, moved, closed, or expunged.
        let (port, command_log, server) = crate::mail::test_tls::spawn_imap_server(|tag, verb, rest| {
            let tag = tag.to_string();
            let verb = verb.to_string();
            let rest = rest.to_string();
            Box::pin(async move {
                let upper = rest.to_ascii_uppercase();
                let reply = match verb.as_str() {
                    "CAPABILITY" => format!("* CAPABILITY IMAP4rev1\r\n{tag} OK done\r\n").into_bytes(),
                    "LOGIN" => format!("{tag} OK logged in\r\n").into_bytes(),
                    "SELECT" | "EXAMINE" => format!(
                        "* 2 EXISTS\r\n* OK [UIDVALIDITY 7]\r\n* OK [UIDNEXT 3]\r\n* OK [PERMANENTFLAGS (\\Seen \\Deleted)]\r\n{tag} OK selected\r\n"
                    )
                    .into_bytes(),
                    "UID" if upper.starts_with("UID SEARCH") => {
                        format!("* SEARCH 1 2\r\n{tag} OK search\r\n").into_bytes()
                    }
                    _ => format!("{tag} OK ok\r\n").into_bytes(),
                };
                Some(reply)
            })
        })
        .await;
        let account = empty_folder_test_account(port);
        crate::mail::pool::forget(&account.summary.id);

        let result = super::empty_folder(&account, "pw", "Trash", Some(7), &[2]).await;
        assert_eq!(
            result.unwrap_err(),
            "This mail server cannot safely empty the folder."
        );
        let commands = command_log.lock().unwrap().clone();
        assert!(commands
            .iter()
            .any(|command| command.contains(" CAPABILITY")));
        assert!(
            commands.iter().any(|command| {
                command
                    .split_once(' ')
                    .is_some_and(|(_, rest)| matches!(rest, "SELECT Trash" | "SELECT \"Trash\""))
            }),
            "Empty Trash must select Trash."
        );
        assert!(commands
            .iter()
            .any(|command| command.contains(" UID SEARCH ALL")));
        let has_deletion_mutation = |command: &String| {
            let mut parts = command.split_whitespace().skip(1);
            match parts.next().map(str::to_ascii_uppercase).as_deref() {
                Some("STORE" | "MOVE" | "EXPUNGE" | "CLOSE") => true,
                Some("UID") => matches!(
                    parts.next().map(str::to_ascii_uppercase).as_deref(),
                    Some("STORE" | "MOVE" | "EXPUNGE")
                ),
                _ => false,
            }
        };
        assert!(
            !commands.iter().any(has_deletion_mutation),
            "No deletion mutation may be sent without UIDPLUS."
        );

        crate::mail::pool::forget(&account.summary.id);
        server.abort();
    }

    #[tokio::test]
    async fn empty_folder_timeout_discards_session_without_expunge() {
        use crate::models::{
            AccountRecord, AccountSummary, BodyFormat, ProviderKind, ServerConfig, TlsMode,
        };
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let _timeout =
            super::TestEmptyFolderTimeoutGuard::install(std::time::Duration::from_millis(60));
        let login_count = Arc::new(AtomicUsize::new(0));
        let logins = login_count.clone();
        let (port, cmd_log, server) = crate::mail::test_tls::spawn_imap_server(move |tag, verb, rest| {
            let logins = logins.clone();
            let tag = tag.to_string();
            let verb = verb.to_string();
            let rest = rest.to_string();
            Box::pin(async move {
                let upper = rest.to_ascii_uppercase();
                let reply = match verb.as_str() {
                    "CAPABILITY" => format!("* CAPABILITY IMAP4rev1 UIDPLUS\r\n{tag} OK done\r\n").into_bytes(),
                    "LOGIN" => {
                        logins.fetch_add(1, Ordering::SeqCst);
                        format!("{tag} OK logged in\r\n").into_bytes()
                    }
                    "SELECT" | "EXAMINE" => format!(
                        "* 1 EXISTS\r\n* OK [UIDVALIDITY 7]\r\n* OK [UIDNEXT 2]\r\n* OK [PERMANENTFLAGS (\\Seen \\Deleted)]\r\n{tag} OK selected\r\n"
                    )
                    .into_bytes(),
                    "UID" if upper.starts_with("UID SEARCH") => {
                        format!("* SEARCH 1\r\n{tag} OK search\r\n").into_bytes()
                    }
                    "UID" if upper.starts_with("UID EXPUNGE") => {
                        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                        format!("{tag} OK expunged\r\n").into_bytes()
                    }
                    _ => format!("{tag} OK ok\r\n").into_bytes(),
                };
                Some(reply)
            })
        })
        .await;

        let account_id = format!("b7-empty-{}", uuid::Uuid::new_v4());
        let server_cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port,
            tls_mode: TlsMode::Tls,
            username: "fixture@example.test".into(),
            trusted_certificate: Some(crate::mail::test_tls::CERT_PEM.into()),
        };
        let account = AccountRecord {
            summary: AccountSummary {
                notify_new_mail: true,
                id: account_id.clone(),
                provider: ProviderKind::ProtonBridge,
                provider_id: None,
                app_password_policy: None,
                app_password_url: None,
                password_format: None,
                email: "fixture@example.test".into(),
                display_name: "Fixture".into(),
                sync_state: "idle".into(),
                error: None,
                aliases: vec![],
                auth_method: "password".into(),
                signature: String::new(),
                signature_html: String::new(),
                reply_to: String::new(),
                color: None,
                default_body_format: BodyFormat::Plain,
            },
            imap: server_cfg.clone(),
            smtp: server_cfg,
        };
        crate::mail::pool::forget(&account_id);
        let result = super::empty_folder(&account, "pw", "Trash", Some(7), &[]).await;
        assert!(result.is_err(), "timed-out UID EXPUNGE must return Err");
        let commands = cmd_log.lock().unwrap().clone();
        assert!(
            !commands.iter().any(|cmd| cmd.ends_with(" EXPUNGE")),
            "timed-out UID EXPUNGE must never fall back to session.expunge(); got {commands:?}"
        );
        crate::mail::pool::forget(&account_id);
        server.abort();
    }

    #[tokio::test]
    async fn folder_mutation_error_discards_broken_session() {
        use crate::models::{
            AccountRecord, AccountSummary, BodyFormat, ProviderKind, ServerConfig, TlsMode,
        };
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let login_count = Arc::new(AtomicUsize::new(0));
        let logins = login_count.clone();
        let (port, _, server) = crate::mail::test_tls::spawn_imap_server(move |tag, verb, rest| {
            let logins = logins.clone();
            let tag = tag.to_string();
            let verb = verb.to_string();
            let rest = rest.to_string();
            Box::pin(async move {
                if verb == "LOGIN" {
                    logins.fetch_add(1, Ordering::SeqCst);
                    return Some(format!("{tag} OK ok\r\n").into_bytes());
                }
                if verb == "CAPABILITY" {
                    return Some(
                        format!("* CAPABILITY IMAP4rev1\r\n{tag} OK done\r\n").into_bytes(),
                    );
                }
                if verb == "DELETE" && rest.contains("Broken") {
                    return Some(format!("{tag} BAD broken state\r\n").into_bytes());
                }
                Some(format!("{tag} OK ok\r\n").into_bytes())
            })
        })
        .await;

        let account_id = format!("b7-folder-{}", uuid::Uuid::new_v4());
        let server_cfg = ServerConfig {
            host: "127.0.0.1".into(),
            port,
            tls_mode: TlsMode::Tls,
            username: "fixture@example.test".into(),
            trusted_certificate: Some(crate::mail::test_tls::CERT_PEM.into()),
        };
        let account = AccountRecord {
            summary: AccountSummary {
                notify_new_mail: true,
                id: account_id.clone(),
                provider: ProviderKind::ProtonBridge,
                provider_id: None,
                app_password_policy: None,
                app_password_url: None,
                password_format: None,
                email: "fixture@example.test".into(),
                display_name: "Fixture".into(),
                sync_state: "idle".into(),
                error: None,
                aliases: vec![],
                auth_method: "password".into(),
                signature: String::new(),
                signature_html: String::new(),
                reply_to: String::new(),
                color: None,
                default_body_format: BodyFormat::Plain,
            },
            imap: server_cfg.clone(),
            smtp: server_cfg,
        };
        crate::mail::pool::forget(&account_id);
        assert!(super::delete_folder(&account, "pw", "Broken")
            .await
            .is_err());
        super::delete_folder(&account, "pw", "Healthy")
            .await
            .unwrap();
        assert_eq!(
            login_count.load(Ordering::SeqCst),
            2,
            "errored folder session must be discarded instead of released back to pool"
        );
        crate::mail::pool::forget(&account_id);
        server.abort();
    }
}

#[cfg(test)]
mod failure_classification_tests {
    use super::classify_imap_failure;
    use async_imap::error::{Error, ParseError};

    // Shapes match async-imap's `check_status_ok`: `code: <Debug>, info: <Debug>`.
    fn no(text: &str) -> Error {
        Error::No(format!("code: None, info: Some({text:?})"))
    }

    fn bad(text: &str) -> Error {
        Error::Bad(format!("code: None, info: Some({text:?})"))
    }

    // Failure modes for response-code classification:
    // 1. A recognised code that cannot succeed on retry is terminal.
    // 2. A code that clears on retry is transient, even with a terminal word.
    // 3. A NO with no code and no definite wording stays transient.
    // 4. Connection and local errors never drop a queued op.
    #[test]
    fn terminal_codes_drop_the_queued_operation() {
        assert!(classify_imap_failure(&no("[NONEXISTENT] Unknown Mailbox")));
        assert!(classify_imap_failure(&no("[TRYCREATE] Mailbox is missing")));
        assert!(classify_imap_failure(&no(
            "[EXPUNGEISSUED] Some messages are gone"
        )));
        assert!(classify_imap_failure(&Error::No(
            "code: Some(TryCreate), info: Some(\"Mailbox does not exist\")".into()
        )));
    }

    #[test]
    fn transient_codes_keep_the_queued_operation() {
        assert!(!classify_imap_failure(&no("[UNAVAILABLE] Try again later")));
        assert!(!classify_imap_failure(&no("[INUSE] Mailbox is busy")));
        assert!(!classify_imap_failure(&no("[LIMIT] Too many commands")));
        assert!(!classify_imap_failure(&bad("[SERVERBUG] Internal error")));
    }

    #[test]
    fn transient_code_wins_over_terminal_wording() {
        assert!(!classify_imap_failure(&no(
            "[UNAVAILABLE] Mailbox does not exist yet, retry"
        )));
    }

    #[test]
    fn invalid_state_reconnect_is_transient() {
        assert!(!classify_imap_failure(&no("Invalid state, reconnect")));
        assert!(!classify_imap_failure(&bad("Invalid state, reconnect")));
    }

    #[test]
    fn unknown_no_and_bad_replies_are_transient() {
        assert!(!classify_imap_failure(&no("Permission denied")));
        assert!(!classify_imap_failure(&no(
            "Message already expunged, retry"
        )));
        assert!(!classify_imap_failure(&bad("Command syntax error")));
    }

    #[test]
    fn definite_wording_without_a_code_is_terminal() {
        assert!(classify_imap_failure(&no("Mailbox does not exist")));
        assert!(classify_imap_failure(&no("No such message")));
        assert!(classify_imap_failure(&no("Unknown mailbox: Archive")));
    }

    #[test]
    fn connection_and_parse_failures_are_transient() {
        assert!(!classify_imap_failure(&Error::ConnectionLost));
        assert!(!classify_imap_failure(&Error::Parse(
            ParseError::Unexpected("x".into())
        )));
        assert!(!classify_imap_failure(&Error::Io(std::io::Error::other(
            "reset"
        ))));
    }

    // Failure modes:
    // 1. Contiguous UIDs are sent individually instead of compressed IMAP ranges.
    // 2. mark_folder_read returns early when UIDNEXT is omitted.
    // 3. Timed-out junk training leaves a desynced session for the move or pool.
    #[test]
    fn uid_set_compresses_contiguous_runs() {
        assert_eq!(super::uid_set(&[1, 2, 3, 5, 7, 8, 9]).unwrap(), "1:3,5,7:9");
        assert_eq!(super::uid_set(&[10, 9, 8, 10]).unwrap(), "8:10");
    }

    #[tokio::test]
    async fn mark_folder_read_without_uidnext_marks_unseen_messages() {
        use crate::models::{
            AccountRecord, AccountSummary, BodyFormat, ProviderKind, ServerConfig, TlsMode,
        };
        use std::sync::{Arc, Mutex};

        let stored = Arc::new(Mutex::new(Vec::<String>::new()));
        let stored_log = stored.clone();
        let (port, _cmd_log, server) = crate::mail::test_tls::spawn_imap_server(move |tag, verb, rest| {
            let stored_log = stored_log.clone();
            let tag = tag.to_string();
            let verb = verb.to_string();
            let rest = rest.to_string();
            Box::pin(async move {
                let reply = match verb.as_str() {
                    "CAPABILITY" => format!("* CAPABILITY IMAP4rev1\r\n{tag} OK done\r\n").into_bytes(),
                    "LOGIN" => format!("{tag} OK logged in\r\n").into_bytes(),
                    "SELECT" => format!(
                        "* 2 EXISTS\r\n* OK [UIDVALIDITY 7]\r\n* OK [PERMANENTFLAGS (\\Seen)]\r\n{tag} OK selected\r\n"
                    )
                    .into_bytes(),
                    "UID" => {
                        let upper = rest.to_ascii_uppercase();
                        if upper.starts_with("UID SEARCH UNSEEN") {
                            format!("* SEARCH 4 5\r\n{tag} OK search\r\n").into_bytes()
                        } else if upper.starts_with("UID STORE ") {
                            stored_log.lock().unwrap().push(rest);
                            format!("{tag} OK stored\r\n").into_bytes()
                        } else {
                            format!("{tag} NO unexpected\r\n").into_bytes()
                        }
                    }
                    _ => format!("{tag} OK done\r\n").into_bytes(),
                };
                Some(reply)
            })
        })
        .await;
        let account = AccountRecord {
            summary: AccountSummary {
                id: uuid::Uuid::new_v4().to_string(),
                provider: ProviderKind::Manual,
                provider_id: None,
                app_password_policy: None,
                app_password_url: None,
                password_format: None,
                email: "markread@example.test".into(),
                display_name: "Mark".into(),
                sync_state: "idle".into(),
                error: None,
                aliases: Vec::new(),
                auth_method: "password".into(),
                signature: String::new(),
                signature_html: String::new(),
                reply_to: String::new(),
                color: None,
                default_body_format: BodyFormat::Html,
                notify_new_mail: true,
            },
            imap: ServerConfig {
                host: "127.0.0.1".into(),
                port,
                tls_mode: TlsMode::Tls,
                username: "markread@example.test".into(),
                trusted_certificate: Some(crate::mail::test_tls::CERT_PEM.into()),
            },
            smtp: ServerConfig {
                host: "127.0.0.1".into(),
                port: 587,
                tls_mode: TlsMode::StartTls,
                username: "markread@example.test".into(),
                trusted_certificate: Some(crate::mail::test_tls::CERT_PEM.into()),
            },
        };
        crate::mail::pool::forget(&account.summary.id);
        super::mark_folder_read(&account, "secret", "INBOX", 7)
            .await
            .unwrap();
        server.abort();
        let commands = stored.lock().unwrap();
        assert_eq!(
            commands.as_slice(),
            &["UID STORE 4:5 +FLAGS.SILENT (\\Seen)"]
        );
    }
}
