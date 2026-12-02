//! IMAP APPEND for mailbox import. Mirrors the Sent-copy APPEND in `send.rs`.

use super::pool;
use crate::{
    mbox::{MboxError, MAX_RECORDS},
    models::AccountRecord,
    security::redact_error,
};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MailboxUidSnapshot {
    pub(crate) uid_validity: u32,
    pub(crate) uids: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppendCommandError {
    Rejected,
    Uncertain,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AppendFailure {
    pub(crate) confirmed: u32,
    pub(crate) uncertain: u32,
    pub(crate) cancelled: bool,
    pub(crate) partial_failure: bool,
}

#[derive(Default)]
pub(crate) struct AppendProgress {
    confirmed: u32,
}

impl AppendProgress {
    pub(crate) fn before_append(&self, cancelled: bool) -> Result<(), AppendFailure> {
        if cancelled {
            Err(AppendFailure {
                confirmed: self.confirmed,
                uncertain: 0,
                cancelled: true,
                partial_failure: false,
            })
        } else {
            Ok(())
        }
    }

    pub(crate) fn record(
        &mut self,
        result: Result<(), AppendCommandError>,
    ) -> Result<(), AppendFailure> {
        match result {
            Ok(()) => {
                self.confirmed = self.confirmed.saturating_add(1);
                Ok(())
            }
            Err(AppendCommandError::Rejected) => Err(AppendFailure {
                confirmed: self.confirmed,
                uncertain: 0,
                cancelled: false,
                partial_failure: true,
            }),
            Err(AppendCommandError::Uncertain) => Err(AppendFailure {
                confirmed: self.confirmed,
                uncertain: 1,
                cancelled: false,
                partial_failure: true,
            }),
        }
    }
}

fn append_command_error(error: &async_imap::error::Error) -> AppendCommandError {
    match error {
        async_imap::error::Error::Bad(_)
        | async_imap::error::Error::No(_)
        | async_imap::error::Error::Append
        | async_imap::error::Error::Validate(_) => AppendCommandError::Rejected,
        _ => AppendCommandError::Uncertain,
    }
}

pub(crate) fn imap_internaldate_from_raw(raw: &[u8]) -> Option<String> {
    super::parse::imap_internaldate_from_raw(raw)
}

/// Read an authoritative, bounded UID set while the caller owns the account
/// lock. UIDVALIDITY binds it to the current server mailbox generation.
pub(crate) async fn mailbox_uid_snapshot(
    account: &AccountRecord,
    password: &str,
    mailbox: &str,
) -> Result<MailboxUidSnapshot, String> {
    let mut session = pool::checkout(account, password).await?;
    let wire_mailbox = session.mailbox_name(mailbox);
    let selected =
        tokio::time::timeout(super::IMAP_COMMAND_TIMEOUT, session.examine(&wire_mailbox))
            .await
            .map_err(|_| "Mailbox export timed out.".to_string())?
            .map_err(|error| redact_error(&error, "Mailbox export"))?;
    let uid_validity = selected
        .uid_validity
        .filter(|value| *value != 0)
        .ok_or_else(|| "Mailbox identity is unavailable; sync and try again.".to_string())?;
    if selected.exists as usize > MAX_RECORDS {
        return Err(MboxError::TooManyRecords.to_string());
    }
    let uids = tokio::time::timeout(super::IMAP_COMMAND_TIMEOUT, session.uid_search("ALL"))
        .await
        .map_err(|_| "Mailbox export timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Mailbox export"))?;
    if uids.len() != selected.exists as usize {
        return Err("The mailbox changed during export. Sync and try again.".into());
    }
    let mut uids: Vec<_> = uids.into_iter().collect();
    uids.sort_unstable();
    session.release();
    Ok(MailboxUidSnapshot { uid_validity, uids })
}

/// Append each message as read (`\Seen`), one APPEND per message. Failures
/// retain confirmed successes and mark the command in flight as uncertain.
/// The caller bounds the batch size and decides whether to retry.
pub async fn append_seen(
    account: &AccountRecord,
    password: &str,
    mailbox: &str,
    messages: &[Vec<u8>],
    cancel: &AtomicBool,
) -> Result<u32, AppendFailure> {
    let mut session = pool::checkout(account, password).await.map_err(|_| {
        if cancel.load(Ordering::SeqCst) {
            AppendFailure {
                confirmed: 0,
                uncertain: 0,
                cancelled: true,
                partial_failure: false,
            }
        } else {
            AppendFailure {
                confirmed: 0,
                uncertain: 0,
                cancelled: false,
                partial_failure: true,
            }
        }
    })?;
    let wire_mailbox = session.mailbox_name(mailbox);
    let mut progress = AppendProgress::default();
    for bytes in messages {
        progress.before_append(cancel.load(Ordering::SeqCst))?;
        let internal_date = imap_internaldate_from_raw(bytes);
        let result = tokio::time::timeout(
            super::send::append_timeout(bytes.len()),
            session.append(
                &wire_mailbox,
                Some("(\\Seen)"),
                internal_date.as_deref(),
                bytes,
            ),
        )
        .await;
        let outcome = match result {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(append_command_error(&error)),
            Err(_) => Err(AppendCommandError::Uncertain),
        };
        progress.record(outcome)?;
    }
    session.release();
    Ok(progress.confirmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Failure modes:
    // 1. Missing or invalid Date header returns None instead of malformed IMAP syntax.
    // 2. Output omits outer double quotes required by RFC 3501 date-time because async-imap writes internaldate verbatim.
    // 3. Valid Date header formats as quoted IMAP INTERNALDATE with numeric offset.
    #[test]
    fn internaldate_formats_rfc3501_quoted_datetime_or_none() {
        assert_eq!(
            super::imap_internaldate_from_raw(b"Subject: No date\r\n\r\nhi"),
            None
        );
        assert_eq!(
            super::imap_internaldate_from_raw(b"Date: not-a-date\r\n\r\nhi"),
            None
        );
        let formatted = super::imap_internaldate_from_raw(
            b"Date: Mon, 5 Jan 2026 10:02:03 -0500\r\nSubject: Hi\r\n\r\nbody",
        )
        .unwrap();
        assert!(formatted.starts_with('"') && formatted.ends_with('"'));
        assert_eq!(formatted, "\"05-Jan-2026 10:02:03 -0500\"");
    }

    #[test]
    fn append_progress_keeps_prior_successes_when_a_mid_batch_append_is_rejected() {
        let mut progress = AppendProgress::default();
        progress.before_append(false).unwrap();
        progress.record(Ok(())).unwrap();
        progress.before_append(false).unwrap();
        progress.record(Ok(())).unwrap();

        let failure = progress
            .record(Err(AppendCommandError::Rejected))
            .unwrap_err();

        assert_eq!(failure.confirmed, 2);
        assert_eq!(failure.uncertain, 0);
        assert!(!failure.cancelled);
        assert!(failure.partial_failure);
    }

    #[test]
    fn cancellation_between_appends_returns_confirmed_count_without_a_retry() {
        let mut progress = AppendProgress::default();
        progress.before_append(false).unwrap();
        progress.record(Ok(())).unwrap();
        progress.before_append(false).unwrap();
        progress.record(Ok(())).unwrap();

        let failure = progress.before_append(true).unwrap_err();

        assert_eq!(failure.confirmed, 2);
        assert_eq!(failure.uncertain, 0);
        assert!(failure.cancelled);
        assert!(!failure.partial_failure);
    }

    #[test]
    fn tagged_append_rejections_are_definite_but_lost_responses_are_uncertain() {
        use async_imap::error::Error;

        assert_eq!(
            append_command_error(&Error::No("mailbox full".into())),
            AppendCommandError::Rejected
        );
        assert_eq!(
            append_command_error(&Error::Bad("unsupported append".into())),
            AppendCommandError::Rejected
        );
        assert_eq!(
            append_command_error(&Error::ConnectionLost),
            AppendCommandError::Uncertain
        );
        assert_eq!(
            append_command_error(&Error::Io(std::io::Error::other("lost response"))),
            AppendCommandError::Uncertain
        );
    }
}
