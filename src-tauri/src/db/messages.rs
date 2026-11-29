use super::{
    adjust_mailbox_counts, db_error, fts_query, has_remote_images, json_or_default,
    mailboxes::effective_role_sql, map_message_summary, provisional_thread_root,
    references_from_raw, BodyState, CachedMessage, Database, MailboxSyncState,
    MESSAGE_DETAIL_SELECT, MESSAGE_SUMMARY_SELECT,
};
use rusqlite::{params, OptionalExtension};
use std::collections::HashSet;

use crate::models::{
    Attachment, MessageCursor, MessageDetail, MessageListFilter, MessageListSort, MessagePage,
    MessageSummary, RecipientSuggestion, SearchQuery,
};

/// Message fields for ownership, subject, and file checks. No body.
#[derive(Clone, Debug)]
pub struct MessageMeta {
    pub summary: MessageSummary,
    pub attachments: Vec<Attachment>,
    /// Stored receipt choice: `sent`, `declined`, or empty.
    pub receipt_choice: String,
}

#[cfg(test)]
thread_local! {
    pub(crate) static SANITIZE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static SANITIZE_HOOK: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Sanitize stored HTML. Callers must not hold a database guard.
fn sanitize_stored_html(html: &str) -> crate::html_sanitize::SanitizedHtml {
    #[cfg(test)]
    {
        SANITIZE_CALLS.with(|calls| calls.set(calls.get() + 1));
        SANITIZE_HOOK.with(|hook| {
            if let Some(hook) = hook.borrow().as_ref() {
                hook();
            }
        });
    }
    crate::html_sanitize::sanitize_received_html(html)
}

fn suggestion_domain_ok(domain: &str) -> bool {
    let labels = domain.split('.').collect::<Vec<_>>();
    labels.len() > 1
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn suggestion_address(value: &str) -> Option<String> {
    let address = crate::models::receipt_mailbox(value)?;
    let (local, domain) = address.rsplit_once('@')?;
    let local_valid = local.len() <= 64
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && local.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'.' | b'!'
                        | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'/'
                        | b'='
                        | b'?'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'{'
                        | b'|'
                        | b'}'
                        | b'~'
                )
        });
    (local_valid && suggestion_domain_ok(domain)).then_some(address)
}

fn suggestion_is_noreply(address: &str) -> bool {
    let local = address
        .split_once('@')
        .map(|(local, _)| local.split('+').next().unwrap_or(local))
        .unwrap_or_default();
    let normalized = local
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "noreply" | "donotreply" | "mailerdaemon"
    )
}

fn suggestion_domain_matches(address: &str, blocked_domains: &[String]) -> bool {
    let Some((_, domain)) = address.rsplit_once('@') else {
        return false;
    };
    if !suggestion_domain_ok(domain) {
        return false;
    }
    blocked_domains.iter().any(|blocked| {
        domain == blocked
            || domain
                .strip_suffix(blocked.as_str())
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

/// Rows snoozed until later hide from lists, folder counts, and searches
/// alike. Times compare as text; until values are canonical RFC 3339
/// (+00:00) at write, and expired rows surf again without a prune. `m` must
/// be the outer `messages` alias. Shared by `db::messages` and `db::mailboxes`
/// so counts and search never drift from what lists show.
pub(crate) const NOT_SNOOZED_SQL: &str = "NOT EXISTS (SELECT 1 FROM snoozed_messages s WHERE s.account_id=m.account_id AND s.message_id=m.id \
          AND s.snoozed_until>strftime('%Y-%m-%dT%H:%M:%S+00:00','now'))";

/// Unfinished parses in a row before a message is quarantined. One is
/// forgiven: the app may simply have quit mid-parse.
pub(crate) const PARSE_QUARANTINE_AT: u32 = 2;
pub(crate) const ARRIVAL_RULE_PENDING: i64 = 1;
pub(crate) const ARRIVAL_NOTICE_PENDING: i64 = 2;
pub(crate) const RULE_NOTICE_CLAIMED: i64 = 4;
pub(crate) const NEW_MAIL_NOTICE_CLAIMED: i64 = 8;
const RULE_ARRIVAL_PAGE_LIMIT: i64 = 100;
/// Subtree visits one thread repair may make for each arrived message.
const THREAD_REPAIR_ROUNDS: usize = 2000;

fn pending_rule_arrival_sql() -> String {
    let effective_role = effective_role_sql("f");
    format!(
        "SELECT m.id FROM messages m INDEXED BY messages_pending_rule_arrival
         JOIN mailboxes f ON f.id=m.mailbox_id
         WHERE m.account_id=?1 AND {effective_role}='inbox' AND m.is_read=0
           AND m.pending_move_to IS NULL
           AND (m.notification_state & {ARRIVAL_RULE_PENDING}) != 0
         ORDER BY m.id ASC LIMIT ?2"
    )
}

fn consume_new_mail_arrival_select_sql() -> String {
    let effective_role = effective_role_sql("box");
    format!(
        "{MESSAGE_SUMMARY_SELECT} INDEXED BY messages_pending_notice_arrival
         JOIN mailboxes box ON box.id=m.mailbox_id
         WHERE m.account_id=?1 AND {effective_role}='inbox'
           AND m.pending_move_to IS NULL AND m.is_read=0
           AND (m.notification_state & {ARRIVAL_NOTICE_PENDING}) != 0
           AND (m.notification_state & ?2) = 0
         ORDER BY m.id DESC LIMIT 1"
    )
}

fn consume_new_mail_arrival_clear_sql() -> String {
    format!(
        "UPDATE messages SET notification_state=
           (notification_state & ~?2) |
           CASE WHEN (notification_state & ?3)=0 THEN ?4 ELSE 0 END
         WHERE account_id=?1 AND (notification_state & {ARRIVAL_NOTICE_PENDING}) != 0"
    )
}

database_operations! {
impl Database {
    /// Server flag colors from one FLAGS batch. Rows whose color is unchanged
    /// are not written, so a color-only server change is still detected.
    pub fn reconcile_flag_colors(
        &self,
        mailbox_id: i64,
        colors: &[(u32, u8)],
    ) -> Result<(), String> {
        if colors.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        reconcile_flag_colors_tx(&transaction, mailbox_id, colors)?;
        transaction.commit().map_err(db_error)
    }

    /// Records whether the mailbox accepts keywords, from the last SELECT.
    pub fn set_mailbox_allows_keywords(&self, mailbox_id: i64, allows: bool) -> Result<(), String> {
        self.conn()?
            .execute(
                "UPDATE mailboxes SET allows_keywords=?2 WHERE id=?1 AND allows_keywords<>?2",
                params![mailbox_id, i64::from(allows)],
            )
            .map(|_| ())
            .map_err(db_error)
    }

    #[cfg(test)]
    pub fn reconcile_flags(
        &self,
        mailbox_id: i64,
        seen: &[(u32, bool, bool)],
        requested: &[u32],
    ) -> Result<(), String> {
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        reconcile_flags_tx(&transaction, mailbox_id, seen, requested)?;
        transaction.commit().map_err(db_error)
    }

    /// Reconcile seen/starred, reply/forward, and flag colors in one transaction.
    pub fn reconcile_flag_batch(
        &self,
        mailbox_id: i64,
        flags: &[(u32, bool, bool)],
        replies: &[(u32, bool, bool)],
        colors: &[(u32, u8)],
        requested: &[u32],
    ) -> Result<(), String> {
        if flags.is_empty() && replies.is_empty() && colors.is_empty() && requested.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        reconcile_reply_flags_tx(&transaction, mailbox_id, replies)?;
        reconcile_flags_tx(&transaction, mailbox_id, flags, requested)?;
        reconcile_flag_colors_tx(&transaction, mailbox_id, colors)?;
        transaction.commit().map_err(db_error)
    }

    /// Optimistic local mark after a confirmed send; only ever turns flags on.
    pub fn mark_replied(
        &self,
        id: i64,
        account_id: &str,
        answered: bool,
        forwarded: bool,
    ) -> Result<(), String> {
        self.conn()?
            .execute(
                "UPDATE messages SET is_answered=is_answered OR ?3, is_forwarded=is_forwarded OR ?4
                 WHERE id=?1 AND account_id=?2",
                params![id, account_id, answered as i32, forwarded as i32],
            )
            .map_err(db_error)?;
        Ok(())
    }

    #[cfg(test)]
    pub fn upsert_message(
        &self,
        account_id: &str,
        mailbox_id: i64,
        message: &CachedMessage,
    ) -> Result<(), String> {
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        write_full_message(&transaction, account_id, mailbox_id, message, false)?;
        transaction.commit().map_err(db_error)
    }

    /// Store a downloaded body only when the envelope row still exists in the
    /// same mailbox generation. A body fetched while a UIDVALIDITY purge or an
    /// expunge ran must never resurrect the row under a recycled UID.
    pub fn attach_body_if_current(
        &self,
        mailbox_id: i64,
        expected_uid_validity: u32,
        message: &CachedMessage,
    ) -> Result<bool, String> {
        self.attach_body(mailbox_id, expected_uid_validity, message, false)
    }

    /// Like `attach_body_if_current` for a prefix of a large message: the raw
    /// bytes are not stored and the row stays out of prefetch until the full
    /// body arrives.
    pub fn attach_partial_body_if_current(
        &self,
        mailbox_id: i64,
        expected_uid_validity: u32,
        message: &CachedMessage,
    ) -> Result<bool, String> {
        self.attach_body(mailbox_id, expected_uid_validity, message, true)
    }

    fn attach_body(
        &self,
        mailbox_id: i64,
        expected_uid_validity: u32,
        message: &CachedMessage,
        body_partial: bool,
    ) -> Result<bool, String> {
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        let current: Option<(String, Option<u32>)> = transaction
            .query_row(
                "SELECT m.account_id, box.uid_validity FROM messages m JOIN mailboxes box ON box.id=m.mailbox_id
                 WHERE m.mailbox_id=?1 AND m.uid=?2",
                params![mailbox_id, message.uid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_error)?;
        let Some((account_id, uid_validity)) = current else {
            return Ok(false);
        };
        if uid_validity != Some(expected_uid_validity) {
            return Ok(false);
        }
        write_full_message(
            &transaction,
            &account_id,
            mailbox_id,
            message,
            body_partial,
        )?;
        transaction.commit().map_err(db_error)?;
        Ok(true)
    }

    /// Record a failed background body download so poison messages back off
    /// exponentially instead of being re-selected first on every pass.
    pub fn record_prefetch_failure(&self, mailbox_id: i64, uid: u32) -> Result<(), String> {
        self.conn()?
            .execute(
                "UPDATE messages SET prefetch_failures=prefetch_failures+1,
                 prefetch_retry_at=strftime('%Y-%m-%dT%H:%M:%S+00:00','now',
                   '+' || (15 * (1 << MIN(prefetch_failures, 8))) || ' minutes')
                 WHERE mailbox_id=?1 AND uid=?2",
                params![mailbox_id, uid],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Count one parse that has started. Committed before parsing, so an
    /// attempt that never returns stays counted.
    pub fn begin_parse(&self, mailbox_id: i64, uid: u32) -> Result<(), String> {
        self.conn()?
            .execute(
                "UPDATE messages SET parse_pending=MIN(parse_pending+1, ?3) WHERE mailbox_id=?1 AND uid=?2",
                params![mailbox_id, uid, PARSE_QUARANTINE_AT],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// The parse returned (success or a handled error); clear the count.
    pub fn end_parse(&self, mailbox_id: i64, uid: u32) -> Result<(), String> {
        self.conn()?
            .execute(
                "UPDATE messages SET parse_pending=0 WHERE mailbox_id=?1 AND uid=?2",
                params![mailbox_id, uid],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// The parser panicked; never parse this message automatically again.
    pub fn quarantine_parse(&self, mailbox_id: i64, uid: u32) -> Result<(), String> {
        self.conn()?
            .execute(
                "UPDATE messages SET parse_pending=?3 WHERE mailbox_id=?1 AND uid=?2",
                params![mailbox_id, uid, PARSE_QUARANTINE_AT],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Parses that never returned twice in a row: a repeat crash, not a quit.
    pub fn parse_quarantined(&self, id: i64, account_id: &str) -> Result<bool, String> {
        self.read_conn()?
            .query_row(
                "SELECT parse_pending>=?3 FROM messages WHERE id=?1 AND account_id=?2",
                params![id, account_id, PARSE_QUARANTINE_AT],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(|| "Message not found.".into())
    }

    #[cfg(test)]
    pub fn upsert_envelope(
        &self,
        account_id: &str,
        mailbox_id: i64,
        message: &CachedMessage,
    ) -> Result<(), String> {
        self.upsert_envelopes(account_id, mailbox_id, std::slice::from_ref(message))
    }

    /// Write a fetched envelope chunk in one transaction: all rows and their
    /// FTS entries land together or not at all.
    pub fn upsert_envelopes(
        &self,
        account_id: &str,
        mailbox_id: i64,
        messages: &[CachedMessage],
    ) -> Result<(), String> {
        upsert_envelopes_inner(
            self,
            account_id,
            mailbox_id,
            messages,
            EnvelopeArrival::None,
        )
    }

    /// Catch-up sync only: records true Inbox arrivals separately from search,
    /// initial discovery, and historical backfill cache writes.
    pub fn upsert_arrival_envelopes(
        &self,
        account_id: &str,
        mailbox_id: i64,
        messages: &[CachedMessage],
    ) -> Result<(), String> {
        upsert_envelopes_inner(
            self,
            account_id,
            mailbox_id,
            messages,
            EnvelopeArrival::All,
        )
    }

    pub fn upsert_search_arrival_envelopes(
        &self,
        account_id: &str,
        mailbox_id: i64,
        messages: &[CachedMessage],
        arrival_uid_floor: u32,
    ) -> Result<(), String> {
        upsert_envelopes_inner(
            self,
            account_id,
            mailbox_id,
            messages,
            EnvelopeArrival::UidAtOrAbove(arrival_uid_floor),
        )
    }

    #[cfg(test)]
    pub fn record_new_mail_arrival(
        &self,
        account_id: &str,
        message_id: i64,
    ) -> Result<(), String> {
        self.conn()?
            .execute(
                "UPDATE messages SET notification_state=notification_state | ?3
                 WHERE account_id=?1 AND id=?2 AND (notification_state & ?4)=0",
                params![
                    account_id,
                    message_id,
                    ARRIVAL_RULE_PENDING | ARRIVAL_NOTICE_PENDING,
                    RULE_NOTICE_CLAIMED | NEW_MAIL_NOTICE_CLAIMED,
                ],
            )
            .map_err(db_error)?;
        Ok(())
    }

    /// Oldest pending unread Inbox arrivals for one automatic-rule pass.
    pub fn pending_rule_arrival_ids(&self, account_id: &str) -> Result<Vec<i64>, String> {
        let conn = self.read_conn()?;
        let mut statement = conn
            .prepare(&pending_rule_arrival_sql())
            .map_err(db_error)?;
        let rows = statement
            .query_map(params![account_id, RULE_ARRIVAL_PAGE_LIMIT], |row| row.get(0))
            .map_err(db_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_error)?;
        Ok(rows)
    }

    /// Consumes one account's pending arrival burst and returns its newest
    /// unread Inbox message. The claim lands before the native notice is shown.
    pub fn consume_new_mail_arrival(
        &self,
        account_id: &str,
    ) -> Result<Option<MessageSummary>, String> {
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        let message = transaction
            .query_row(
                &consume_new_mail_arrival_select_sql(),
                params![account_id, RULE_NOTICE_CLAIMED | NEW_MAIL_NOTICE_CLAIMED],
                map_message_summary,
            )
            .optional()
            .map_err(db_error)?;
        transaction
            .execute(
                &consume_new_mail_arrival_clear_sql(),
                params![
                    account_id,
                    ARRIVAL_NOTICE_PENDING,
                    RULE_NOTICE_CLAIMED | NEW_MAIL_NOTICE_CLAIMED,
                    NEW_MAIL_NOTICE_CLAIMED,
                ],
            )
            .map_err(db_error)?;
        transaction.commit().map_err(db_error)?;
        Ok(message)
    }

    /// Claims a rule's selected notice before the OS is asked to display it.
    pub fn claim_rule_notification(
        &self,
        account_id: &str,
        message_id: i64,
    ) -> Result<bool, String> {
        let claimed = self
            .conn()?
            .execute(
                "UPDATE messages SET notification_state=
                   (notification_state & ~?3) | ?4
                 WHERE account_id=?1 AND id=?2 AND (notification_state & ?5)=0",
                params![
                    account_id,
                    message_id,
                    ARRIVAL_NOTICE_PENDING,
                    RULE_NOTICE_CLAIMED,
                    RULE_NOTICE_CLAIMED | NEW_MAIL_NOTICE_CLAIMED,
                ],
            )
            .map_err(db_error)?;
        Ok(claimed == 1)
    }

    /// Advances durable rule provenance by successful candidates, independent
    /// of the batch cap. Notify matches also suppress the generic arrival path.
    pub fn finish_rule_arrivals(
        &self,
        account_id: &str,
        complete: bool,
        handled_ids: &[i64],
        notify_ids: &[i64],
    ) -> Result<(), String> {
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        let mut clear_rule = transaction
            .prepare_cached(
                "UPDATE messages SET notification_state=notification_state & ~?3
                 WHERE account_id=?1 AND id=?2",
            )
            .map_err(db_error)?;
        for id in handled_ids {
            clear_rule
                .execute(params![account_id, id, ARRIVAL_RULE_PENDING])
                .map_err(db_error)?;
        }
        drop(clear_rule);
        if complete {
            transaction
                .execute(
                    "UPDATE messages SET notification_state=notification_state & ~?2
                     WHERE account_id=?1 AND (notification_state & ?2) != 0",
                    params![account_id, ARRIVAL_RULE_PENDING],
                )
                .map_err(db_error)?;
        }
        let mut suppress = transaction
            .prepare_cached(
                "UPDATE messages SET notification_state=
                   (notification_state & ~?3) | ?4
                 WHERE account_id=?1 AND id=?2",
            )
            .map_err(db_error)?;
        for id in notify_ids {
            suppress
                .execute(params![
                    account_id,
                    id,
                    ARRIVAL_NOTICE_PENDING,
                    RULE_NOTICE_CLAIMED,
                ])
                .map_err(db_error)?;
        }
        drop(suppress);
        transaction.commit().map_err(db_error)
    }

    fn resolve_thread_root(
        transaction: &rusqlite::Transaction,
        account_id: &str,
        start: &str,
    ) -> Result<String, String> {
        let mut current = start.to_string();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for _ in 0..25 {
            if !seen.insert(current.clone()) {
                break;
            }
            let parent: Option<Option<String>> = transaction
                .prepare_cached(
                    "SELECT thread_parent FROM messages WHERE account_id=?1 AND message_id=?2 LIMIT 1",
                )
                .map_err(db_error)?
                .query_row(params![account_id, current], |row| row.get(0))
                .optional()
                .map_err(db_error)?;
            match parent.flatten() {
                Some(next) if next != current => current = next,
                _ => break,
            }
        }
        Ok(current)
    }

    /// Repair thread roots for freshly cached messages and their
    /// descendants. Arrival order is arbitrary (parents often sync after
    /// children), so every sync pass re-resolves the touched subtrees to a
    /// fixpoint instead of trusting provisional roots.
    pub fn repair_thread_roots(&self, account_id: &str, arrived: &[String]) -> Result<(), String> {
        self.repair_thread_roots_within(account_id, arrived, THREAD_REPAIR_ROUNDS)
    }

    /// One call for a prefetch batch. Each id keeps its own round budget, so
    /// the batch covers every subtree that separate calls would have covered.
    pub fn repair_thread_roots_batch(
        &self,
        account_id: &str,
        arrived: &[String],
    ) -> Result<(), String> {
        self.repair_thread_roots_within(
            account_id,
            arrived,
            THREAD_REPAIR_ROUNDS.saturating_mul(arrived.len()),
        )
    }

    fn repair_thread_roots_within(
        &self,
        account_id: &str,
        arrived: &[String],
        max_rounds: usize,
    ) -> Result<(), String> {
        if arrived.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        let mut stack: Vec<String> = arrived.to_vec();
        let mut seen: std::collections::HashSet<String> = stack.iter().cloned().collect();
        let mut rounds = 0usize;
        while let Some(id) = stack.pop() {
            if rounds >= max_rounds {
                break;
            }
            rounds += 1;
            let root = Self::resolve_thread_root(&transaction, account_id, &id)?;
            transaction
                .prepare_cached(
                    "UPDATE messages SET thread_root=?3 WHERE account_id=?1 AND message_id=?2 AND (thread_root IS NULL OR thread_root<>?3)",
                )
                .map_err(db_error)?
                .execute(params![account_id, id, root])
                .map_err(db_error)?;
            let mut statement = transaction
                .prepare_cached(
                    "SELECT DISTINCT message_id FROM messages WHERE account_id=?1 AND message_id IS NOT NULL AND message_id<>?2 AND (thread_root=?2 OR thread_parent=?2)",
                )
                .map_err(db_error)?;
            let children = statement
                .query_map(params![account_id, id], |row| row.get::<_, String>(0))
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            drop(statement);
            for child in children {
                if seen.insert(child.clone()) {
                    stack.push(child);
                }
            }
        }
        transaction.commit().map_err(db_error)
    }

    #[cfg(test)]
    pub fn list_messages(
        &self,
        mailbox_id: i64,
        cursor: Option<&MessageCursor>,
        limit: u32,
    ) -> Result<MessagePage, String> {
        self.list_messages_filtered(
            mailbox_id,
            cursor,
            limit,
            MessageListFilter::All,
            MessageListSort::Date,
        )
    }

    pub fn list_messages_filtered(
        &self,
        mailbox_id: i64,
        cursor: Option<&MessageCursor>,
        limit: u32,
        filter: MessageListFilter,
        sort: MessageListSort,
    ) -> Result<MessagePage, String> {
        let page_size = limit.clamp(1, 200);
        // Snoozed mail hides from browsing until due. The query ignores
        // expired rows, so pruning them is cleanup that may wait. Times compare
        // as text: until values are canonical RFC3339 (+00:00) at write.
        if let Some(conn) = self.try_conn() {
            let _ = conn.execute(
                "DELETE FROM snoozed_messages WHERE message_id IN (SELECT id FROM messages WHERE mailbox_id=?1) AND snoozed_until<=strftime('%Y-%m-%dT%H:%M:%S+00:00','now')",
                [mailbox_id],
            );
        }
        let conn = self.read_conn()?;
        let filter_sql = match filter {
            MessageListFilter::All => "",
            MessageListFilter::Unread => " AND m.is_read=0",
            MessageListFilter::Starred => " AND m.is_starred=1",
            MessageListFilter::Attachments => " AND m.has_attachments=1",
            MessageListFilter::Pinned => " AND m.pinned=1",
            MessageListFilter::ToMe => " AND m.to_me=1",
            MessageListFilter::Invitations => " AND m.has_calendar=1",
        };
        // A cursor from another order would skip the wrong rows.
        let cursor = cursor.filter(|item| item.sort == sort);
        let sender_sort = "(CASE WHEN sender_name != '' THEN sender_name ELSE sender_address END)";
        // Pins stay above the chosen order. The cursor remembers whether the
        // last row was pinned so the next page does not repeat it.
        let (inner_cursor, order_sql) = match sort {
            MessageListSort::Date => (
                "(?2 IS NULL OR received_at < ?2 OR (received_at = ?2 AND uid < ?3))",
                "ORDER BY pinned DESC, received_at DESC, uid DESC",
            ),
            MessageListSort::DateOldest => (
                "(?2 IS NULL OR received_at > ?2 OR (received_at = ?2 AND uid > ?3))",
                "ORDER BY pinned DESC, received_at ASC, uid ASC",
            ),
            MessageListSort::Sender => (
                "(?2 IS NULL OR sender_sort > ?2 COLLATE NOCASE OR (sender_sort = ?2 COLLATE NOCASE AND uid < ?3))",
                "ORDER BY pinned DESC, sender_sort COLLATE NOCASE ASC, uid DESC",
            ),
            MessageListSort::SenderDesc => (
                "(?2 IS NULL OR sender_sort < ?2 COLLATE NOCASE OR (sender_sort = ?2 COLLATE NOCASE AND uid > ?3))",
                "ORDER BY pinned DESC, sender_sort COLLATE NOCASE DESC, uid ASC",
            ),
            MessageListSort::Subject => (
                "(?2 IS NULL OR subject > ?2 COLLATE NOCASE OR (subject = ?2 COLLATE NOCASE AND uid < ?3))",
                "ORDER BY pinned DESC, subject COLLATE NOCASE ASC, uid DESC",
            ),
            MessageListSort::SubjectDesc => (
                "(?2 IS NULL OR subject < ?2 COLLATE NOCASE OR (subject = ?2 COLLATE NOCASE AND uid > ?3))",
                "ORDER BY pinned DESC, subject COLLATE NOCASE DESC, uid ASC",
            ),
            MessageListSort::Size => (
                "(?2 IS NULL OR size < ?2 OR (size = ?2 AND uid < ?3))",
                "ORDER BY pinned DESC, size DESC, uid DESC",
            ),
            MessageListSort::SizeAsc => (
                "(?2 IS NULL OR size > ?2 OR (size = ?2 AND uid > ?3))",
                "ORDER BY pinned DESC, size ASC, uid ASC",
            ),
        };
        let cursor_sql =
            format!("AND (?5 IS NULL OR pinned < ?5 OR (pinned = ?5 AND {inner_cursor}))")
                .replace("sender_sort", sender_sort);
        let order_sql = order_sql.replace("sender_sort", sender_sort);
        let mut statement = conn
            .prepare(&format!(
                "{} WHERE mailbox_id = ?1 AND pending_move_to IS NULL
                 AND {NOT_SNOOZED_SQL}
                 {filter_sql}
                 {cursor_sql}
                 {order_sql} LIMIT ?4",
                MESSAGE_SUMMARY_SELECT,
            ))
            .map_err(db_error)?;
        let cursor_uid = cursor.map(|value| value.uid);
        let cursor_pin = cursor.map(|item| i64::from(i32::from(item.pinned)));
        let mut items = if sort == MessageListSort::Size || sort == MessageListSort::SizeAsc {
            let size_key = cursor.and_then(|item| item.key.parse::<i64>().ok());
            statement
                .query_map(
                    params![mailbox_id, size_key, cursor_uid, page_size + 1, cursor_pin],
                    map_message_summary,
                )
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
        } else if sort == MessageListSort::Date || sort == MessageListSort::DateOldest {
            let cursor_date = cursor.map(|value| value.received_at.as_str());
            statement
                .query_map(
                    params![
                        mailbox_id,
                        cursor_date,
                        cursor_uid,
                        page_size + 1,
                        cursor_pin
                    ],
                    map_message_summary,
                )
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
        } else {
            let text_key = cursor.map(|item| item.key.clone());
            statement
                .query_map(
                    params![mailbox_id, text_key, cursor_uid, page_size + 1, cursor_pin],
                    map_message_summary,
                )
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
        }
        .map_err(db_error)?;
        let has_more = items.len() > page_size as usize;
        if has_more {
            items.truncate(page_size as usize);
        }
        let next_cursor = has_more
            .then(|| items.last())
            .flatten()
            .map(|last| list_cursor(sort, last));
        Ok(MessagePage {
            items,
            next_cursor,
            has_more,
        })
    }

    /// Mailbox membership for a complete export. Unlike browsing, this keeps
    /// snoozed messages and rows with queued moves so membership can be
    /// compared with the current server UID set before export.
    pub fn export_mailbox_messages(
        &self,
        mailbox_id: i64,
        limit: u32,
    ) -> Result<Vec<MessageSummary>, String> {
        let conn = self.read_conn()?;
        let mut statement = conn
            .prepare(&format!(
                "{MESSAGE_SUMMARY_SELECT} WHERE m.mailbox_id=?1
                 ORDER BY m.received_at ASC, m.uid ASC LIMIT ?2"
            ))
            .map_err(db_error)?;
        let rows = statement
            .query_map(params![mailbox_id, limit.max(1)], map_message_summary)
            .map_err(db_error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
    }

    pub fn message_body_cached_by_uid(&self, mailbox_id: i64, uid: u32) -> Result<bool, String> {
        Ok(self
            .read_conn()?
            .query_row(
                "SELECT (COALESCE(body_bytes, 0) > 0 OR LENGTH(COALESCE(raw_message, X'')) > 0)
                 FROM messages WHERE mailbox_id=?1 AND uid=?2",
                params![mailbox_id, uid],
                |row| row.get::<_, i32>(0),
            )
            .optional()
            .map_err(db_error)?
            .unwrap_or(0)
            != 0)
    }

    pub fn message_still_snoozed(&self, account_id: &str, message_id: i64) -> Result<bool, String> {
        Ok(self
            .read_conn()?
            .query_row(
                "SELECT 1 FROM snoozed_messages s WHERE s.message_id=?1 AND s.account_id=?2
                 AND s.snoozed_until>strftime('%Y-%m-%dT%H:%M:%S+00:00','now')",
                params![message_id, account_id],
                |_| Ok(()),
            )
            .optional()
            .map_err(db_error)?
            .is_some())
    }

    pub fn message_summary_by_uid(
        &self,
        mailbox_id: i64,
        uid: u32,
    ) -> Result<Option<MessageSummary>, String> {
        self.read_conn()?
            .query_row(
                &format!(
                    "{} WHERE m.mailbox_id=?1 AND m.uid=?2 AND m.pending_move_to IS NULL",
                    MESSAGE_SUMMARY_SELECT
                ),
                params![mailbox_id, uid],
                map_message_summary,
            )
            .optional()
            .map_err(db_error)
    }

    /// Legacy test helper for old row-id high-water behavior.
    #[cfg(test)]
    pub fn inbox_high_water(&self, account_id: &str) -> Result<Option<i64>, String> {
        let effective_role = effective_role_sql("box");
        self.read_conn()?
            .query_row(
                &format!(
                    "SELECT MAX(m.id) FROM messages m JOIN mailboxes box ON box.id=m.mailbox_id
                     WHERE m.account_id=?1 AND {effective_role}='inbox'"
                ),
                [account_id],
                |row| row.get(0),
            )
            .map_err(db_error)
    }

    /// Newest unread Inbox arrival cached after `after`, by arrival order.
    #[cfg(test)]
    pub fn newest_unread_inbox_after(
        &self,
        account_id: &str,
        after: Option<i64>,
    ) -> Result<Option<MessageSummary>, String> {
        self.newest_unread_inbox_after_excluding(account_id, after, &[])
    }

    /// Legacy row-id helper retained only by notification regression tests.
    #[cfg(test)]
    pub fn newest_unread_inbox_after_excluding(
        &self,
        account_id: &str,
        after: Option<i64>,
        exclude_ids: &[i64],
    ) -> Result<Option<MessageSummary>, String> {
        let conn = self.read_conn()?;
        let excluded: std::collections::HashSet<i64> = exclude_ids.iter().copied().collect();
        let effective_role = effective_role_sql("box");
        let mut statement = conn
            .prepare(&format!(
                "{} JOIN mailboxes box ON box.id=m.mailbox_id WHERE m.account_id=?1 AND {effective_role}='inbox' AND m.pending_move_to IS NULL AND m.is_read=0 AND (?2 IS NULL OR m.id>?2) ORDER BY m.id DESC",
                MESSAGE_SUMMARY_SELECT
            ))
            .map_err(db_error)?;
        let mut rows = statement
            .query(params![account_id, after])
            .map_err(db_error)?;
        while let Some(row) = rows.next().map_err(db_error)? {
            let summary = map_message_summary(row).map_err(db_error)?;
            if !excluded.contains(&summary.id) {
                return Ok(Some(summary));
            }
        }
        Ok(None)
    }

    /// Full message for display. Sanitizes the body after the reader guard
    /// drops, and skips the recency touch while the writer is busy.
    pub fn message_detail(&self, id: i64, account_id: &str) -> Result<MessageDetail, String> {
        const TOUCH: &str =
            "UPDATE messages SET accessed_at = CURRENT_TIMESTAMP WHERE id = ?1 AND account_id = ?2";
        if let Some(conn) = self.try_conn() {
            let _ = conn.execute(TOUCH, params![id, account_id]);
        }
        let (mut detail, raw_html, raw) = {
            let conn = self.read_conn()?;
            let (detail, raw_html) = conn
                .query_row(
                    &format!(
                        "{} WHERE m.id = ?1 AND m.account_id = ?2",
                        MESSAGE_DETAIL_SELECT
                    ),
                    params![id, account_id],
                    |row| {
                        let raw_html: Option<String> = row.get(19)?;
                        let list_unsubscribe: Option<String> = row.get("list_unsubscribe")?;
                    let list_unsubscribe_post: Option<String> =
                        row.get("list_unsubscribe_post")?;
                    let calendar_json: Option<String> = row.get("calendar_json")?;
                    let detail = MessageDetail {
                        summary: map_message_summary(row)?,
                        to: json_or_default(row.get::<_, String>(15)?),
                        cc: json_or_default(row.get::<_, String>(16)?),
                        bcc: json_or_default(row.get::<_, String>("bcc_json")?),
                        reply_to: row.get(17)?,
                        text_body: row.get(18)?,
                        // Set after the reader guard drops.
                        remote_images_blocked: false,
                        html_body: None,
                        attachments: json_or_default(row.get::<_, String>(20)?),
                        references: Vec::new(),
                        body_status: "available".into(),
                        unsubscribe: crate::mail::list_unsubscribe::options(
                            list_unsubscribe.as_deref(),
                            list_unsubscribe_post.as_deref(),
                        ),
                        list_unsubscribe,
                        list_unsubscribe_post,
                        list_post: None,
                        invite: calendar_json
                            .as_deref()
                            .and_then(|json| serde_json::from_str(json).ok()),
                        disposition_to: crate::models::receipt_mailbox(
                            &row.get::<_, String>("disposition_to")?,
                        )
                        .unwrap_or_default(),
                        receipt_choice: match row.get::<_, String>("receipt_choice")?.as_str() {
                            "sent" => "sent".to_string(),
                            "declined" => "declined".to_string(),
                            _ => String::new(),
                        },
                        body_partial: row.get("body_partial")?,
                    };
                    Ok((detail, raw_html))
                },
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(|| "Message not found in the local cache.".to_string())?;
            let raw: Option<Vec<u8>> = conn
                .query_row(
                    // substr() of an empty or NULL blob is NULL; coalesce to an empty blob.
                    "SELECT COALESCE(substr(raw_message, 1, 16384), X'') FROM messages WHERE id=?1 AND account_id=?2",
                    params![id, account_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)?;
            (detail, raw_html, raw)
        };
        let sanitized = raw_html.as_deref().map(sanitize_stored_html);
        detail.remote_images_blocked = sanitized
            .as_ref()
            .is_some_and(|item| item.blocked_images > 0 || has_remote_images(&item.html));
        detail.html_body = sanitized.map(|item| item.html);
        if let Some(raw) = raw {
            detail.list_post = crate::mail::list_unsubscribe::list_post_address(&raw);
        }
        Ok(detail)
    }

    /// Ownership, subject, and file list only. No body and no sanitizing.
    pub fn message_meta(&self, id: i64, account_id: &str) -> Result<MessageMeta, String> {
        let conn = self.read_conn()?;
        // Summary columns come first, so the extra columns go before FROM.
        let select = MESSAGE_SUMMARY_SELECT.trim_end_matches(" FROM messages m");
        conn.query_row(
            &format!(
                "{select}, m.attachments_json, m.receipt_choice FROM messages m WHERE m.id = ?1 AND m.account_id = ?2"
            ),
            params![id, account_id],
            |row| {
                Ok(MessageMeta {
                    summary: map_message_summary(row)?,
                    attachments: json_or_default(row.get::<_, String>("attachments_json")?),
                    receipt_choice: row.get("receipt_choice")?,
                })
            },
        )
        .optional()
        .map_err(db_error)?
        .ok_or_else(|| "Message not found in the local cache.".to_string())
    }

    /// Record a read-receipt choice once. A later choice does not replace it.
    pub fn set_receipt_choice(
        &self,
        id: i64,
        account_id: &str,
        choice: &str,
    ) -> Result<String, String> {
        if choice != "sent" && choice != "declined" {
            return Err("Could not save that choice.".into());
        }
        let conn = self.conn()?;
        conn.execute(
            "UPDATE messages SET receipt_choice=?1 WHERE id=?2 AND account_id=?3 AND receipt_choice=''",
            params![choice, id, account_id],
        )
        .map_err(db_error)?;
        conn.query_row(
            "SELECT receipt_choice FROM messages WHERE id=?1 AND account_id=?2",
            params![id, account_id],
            |row| row.get(0),
        )
        .map_err(|_| "Message not found in the local cache.".to_string())
    }

    pub fn message_references(&self, id: i64, account_id: &str) -> Result<Vec<String>, String> {
        let (thread_parent, raw): (Option<String>, Vec<u8>) = self
            .read_conn()?
            .query_row(
                "SELECT thread_parent, substr(raw_message, 1, 16384) FROM messages WHERE id=?1 AND account_id=?2",
                params![id, account_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(|| "Message not found in the local cache.".to_string())?;
        let mut references = references_from_raw(&raw);
        if references.is_empty() {
            if let Some(parent) = thread_parent {
                references.push(parent);
            }
        }
        Ok(references)
    }

    /// The cached copy of a Message-ID. A trash or junk copy loses to any other folder.
    pub fn find_message_by_header_id(
        &self,
        account_id: &str,
        header_id: &str,
    ) -> Result<Option<MessageSummary>, String> {
        if header_id.is_empty() {
            return Ok(None);
        }
        let effective_role = crate::db::mailboxes::effective_role_sql("box");
        self.read_conn()?
            .query_row(
                &format!(
                    "{MESSAGE_SUMMARY_SELECT} JOIN mailboxes box ON box.id=m.mailbox_id \
                     WHERE m.account_id=?1 AND m.message_id=?2 AND m.pending_move_to IS NULL \
                     ORDER BY CASE WHEN {effective_role} IN ('trash','junk') THEN 1 ELSE 0 END, \
                     m.received_at DESC, m.uid DESC LIMIT 1"
                ),
                params![account_id, header_id],
                map_message_summary,
            )
            .optional()
            .map_err(db_error)
    }

    /// Find the refreshed local copy in one destination mailbox.
    pub fn find_message_by_header_id_in_mailbox(
        &self,
        account_id: &str,
        mailbox_id: i64,
        header_id: &str,
    ) -> Result<Option<MessageSummary>, String> {
        if header_id.is_empty() {
            return Ok(None);
        }
        self.read_conn()?
            .query_row(
                &format!(
                    "{MESSAGE_SUMMARY_SELECT} WHERE m.account_id=?1 AND m.mailbox_id=?2 \
                     AND m.message_id=?3 AND m.pending_move_to IS NULL \
                     ORDER BY m.received_at DESC, m.uid DESC LIMIT 1"
                ),
                params![account_id, mailbox_id, header_id],
                map_message_summary,
            )
            .optional()
            .map_err(db_error)
    }

    pub fn raw_message(&self, id: i64, account_id: &str) -> Result<Vec<u8>, String> {
        let raw: Vec<u8> = self
            .read_conn()?
            .query_row(
                "SELECT raw_message FROM messages WHERE id=?1 AND account_id=?2",
                params![id, account_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(|| "Message not found.".to_string())?;
        if raw.is_empty() {
            Err("Message content is not downloaded.".into())
        } else {
            Ok(raw)
        }
    }

    /// Stored-body facts that decide whether a download is needed.
    pub fn body_state(&self, id: i64, account_id: &str) -> Result<BodyState, String> {
        self.read_conn()?
            .query_row(
                "SELECT LENGTH(raw_message) > 0, body_partial != 0, COALESCE(html_body LIKE '%cid:%', 0)
                 FROM messages WHERE id=?1 AND account_id=?2",
                params![id, account_id],
                |row| {
                    Ok(BodyState {
                        has_raw: row.get(0)?,
                        body_partial: row.get(1)?,
                        html_has_cid: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(|| "Message not found.".into())
    }

    pub fn message_content_cached(&self, id: i64, account_id: &str) -> Result<bool, String> {
        self.read_conn()?
            .query_row(
                "SELECT LENGTH(raw_message) > 0 FROM messages WHERE id=?1 AND account_id=?2",
                params![id, account_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(|| "Message not found.".into())
    }

    pub fn set_flags(
        &self,
        id: i64,
        is_read: Option<bool>,
        is_starred: Option<bool>,
    ) -> Result<(), String> {
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        let (
            source_mailbox_id,
            pending_destination_id,
            was_read,
            source_overlay_active,
            destination_overlay_active,
        ): (i64, Option<i64>, bool, bool, bool) = transaction
            .query_row(
                "SELECT m.mailbox_id,m.pending_move_to,m.is_read != 0,
                         COALESCE(m.pending_move_to IS NOT NULL AND m.pending_source_generation=s.counts_generation,0),
                         COALESCE(m.pending_move_to IS NOT NULL AND m.pending_destination_generation=d.counts_generation,0)
                 FROM messages m JOIN mailboxes s ON s.id=m.mailbox_id
                 LEFT JOIN mailboxes d ON d.id=m.pending_move_to
                 WHERE m.id=?1",
                [id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(|| "Message not found.".to_string())?;
        transaction.execute(
            "UPDATE messages SET is_read=COALESCE(?2,is_read), is_starred=COALESCE(?3,is_starred) WHERE id=?1",
            params![id, is_read.map(i32::from), is_starred.map(i32::from)],
        ).map_err(db_error)?;
        if let Some(is_read) = is_read.filter(|is_read| *is_read != was_read) {
            let delta = if is_read { -1 } else { 1 };
            if pending_destination_id.is_none() || !source_overlay_active {
                adjust_mailbox_counts(&transaction, source_mailbox_id, 0, Some(delta))?;
            }
            if let Some(destination_id) =
                pending_destination_id.filter(|_| destination_overlay_active)
            {
                adjust_mailbox_counts(&transaction, destination_id, 0, Some(delta))?;
            }
        }
        transaction.commit().map_err(db_error)?;
        Ok(())
    }

    /// Local pin. Sync and envelope refresh leave the stored value alone.
    pub fn set_pinned(&self, account_id: &str, ids: &[i64], pinned: bool) -> Result<u32, String> {
        if ids.is_empty() {
            return Ok(0);
        }
        if ids.len() > 200 {
            return Err("Select up to 200 messages at a time.".into());
        }
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        let mut updated = 0u32;
        for id in ids {
            let changed = transaction
                .execute(
                    "UPDATE messages SET pinned=?1 WHERE id=?2 AND account_id=?3",
                    params![i32::from(pinned), id, account_id],
                )
                .map_err(db_error)?;
            updated += u32::try_from(changed).unwrap_or(0);
        }
        transaction.commit().map_err(db_error)?;
        Ok(updated)
    }

    #[cfg(test)]
    pub fn set_flags_bulk(
        &self,
        ids: &[i64],
        is_read: Option<bool>,
        is_starred: Option<bool>,
    ) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        for id in ids {
            let (mailbox_id, was_read): (i64, bool) = transaction
                .query_row(
                    "SELECT mailbox_id,is_read != 0 FROM messages WHERE id=?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(db_error)?
                .ok_or_else(|| "Message not found.".to_string())?;
            transaction.execute(
                "UPDATE messages SET is_read=COALESCE(?2,is_read), is_starred=COALESCE(?3,is_starred) WHERE id=?1",
                params![id, is_read.map(i32::from), is_starred.map(i32::from)],
            ).map_err(db_error)?;
            if let Some(is_read) = is_read.filter(|is_read| *is_read != was_read) {
                let delta = if is_read { -1 } else { 1 };
                transaction
                    .execute(
                        "UPDATE mailboxes SET local_unread_delta=local_unread_delta + ?2 WHERE id=?1",
                        params![mailbox_id, delta],
                    )
                    .map_err(db_error)?;
            }
        }
        transaction.commit().map_err(db_error)?;
        Ok(())
    }

    pub fn unread_message_ids(&self, mailbox_id: i64) -> Result<Vec<(i64, u32)>, String> {
        let conn = self.read_conn()?;
        let mut statement = conn
            .prepare_cached("SELECT id,uid FROM messages WHERE mailbox_id=?1 AND is_read=0 AND pending_move_to IS NULL ORDER BY uid")
            .map_err(db_error)?;
        let rows = statement
            .query_map([mailbox_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(db_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_error)?;
        Ok(rows)
    }

    pub fn pending_move_uids(&self, mailbox_id: i64) -> Result<Vec<u32>, String> {
        let conn = self.read_conn()?;
        let mut statement = conn
            .prepare_cached("SELECT uid FROM messages WHERE mailbox_id=?1 AND pending_move_to IS NOT NULL ORDER BY uid DESC")
            .map_err(db_error)?;
        let rows = statement
            .query_map([mailbox_id], |row| row.get(0))
            .map_err(db_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_error)?;
        Ok(rows)
    }

    pub fn clear_mailbox_messages(&self, mailbox_id: i64) -> Result<(), String> {
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        transaction
            .execute(
                "DELETE FROM message_fts WHERE rowid IN (SELECT id FROM messages WHERE mailbox_id=?1)",
                [mailbox_id],
            )
            .map_err(db_error)?;
        transaction
            .execute("DELETE FROM messages WHERE mailbox_id=?1", [mailbox_id])
            .map_err(db_error)?;
        transaction
            .execute(
                "UPDATE mailboxes SET backfill_uid=NULL,backfill_state='active',highest_modseq=NULL,last_flag_scan_at=NULL WHERE id=?1",
                [mailbox_id],
            )
            .map_err(db_error)?;
        transaction.commit().map_err(db_error)
    }

    /// Drop a UIDVALIDITY generation that no longer matches the server:
    /// cached rows, plus queued operations that name its UIDs.
    pub fn purge_stale_mailbox(
        &self,
        account_id: &str,
        mailbox_name: &str,
        mailbox_id: i64,
    ) -> Result<(), String> {
        self.clear_mailbox_messages(mailbox_id)?;
        self.conn()?
            .execute(
                "UPDATE offline_ops SET state='needs_attention',not_before=NULL,undo_token=NULL
                 WHERE account_id=?1 AND ((kind IN ('flags','keyword') AND json_extract(payload,'$.mailbox')=?2) OR (kind IN ('move','copy') AND json_extract(payload,'$.source')=?2))",
                params![account_id, mailbox_name],
            )
            .map_err(db_error)?;
        Ok(())
    }

    pub fn record_recipients(
        &self,
        account_id: &str,
        entries: &[(String, String)],
    ) -> Result<(), String> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        for (address, name) in entries {
            let address = address.trim().to_ascii_lowercase();
            if address.is_empty() || address.len() > 320 || !address.contains('@') {
                continue;
            }
            let name = name.trim().chars().take(200).collect::<String>();
            transaction
                .execute(
                    "INSERT INTO recipient_history(account_id,address,name,use_count,last_used)
                     VALUES(?1,?2,?3,1,CURRENT_TIMESTAMP)
                     ON CONFLICT(account_id,address) DO UPDATE SET
                       use_count=use_count+1, last_used=CURRENT_TIMESTAMP,
                       name=CASE WHEN ?3='' THEN name ELSE ?3 END",
                    params![account_id, address, name],
                )
                .map_err(db_error)?;
        }
        transaction.commit().map_err(db_error)?;
        Ok(())
    }

    pub fn suggest_recipients(
        &self,
        account_id: &str,
        prefix: &str,
        limit: u32,
    ) -> Result<Vec<RecipientSuggestion>, String> {
        let escaped: String = prefix
            .trim()
            .to_ascii_lowercase()
            .chars()
            .take(200)
            .flat_map(|character| match character {
                '\\' => vec!['\\', '\\'],
                '%' => vec!['\\', '%'],
                '_' => vec!['\\', '_'],
                other => vec![other],
            })
            .collect();
        if escaped.is_empty() {
            return Ok(Vec::new());
        }
        let like = format!("%{escaped}%");
        let max_results = limit.clamp(1, 20) as usize;
        let conn = self.read_conn()?;
        let account: Option<(String, String)> = conn
            .query_row(
                "SELECT email,aliases_json FROM accounts WHERE id=?1",
                [account_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_error)?;
        let Some((email, aliases_json)) = account else {
            return Ok(Vec::new());
        };
        let aliases = serde_json::from_str::<Vec<String>>(&aliases_json).unwrap_or_default();
        let mut own_addresses = HashSet::new();
        for address in std::iter::once(email.as_str()).chain(aliases.iter().map(String::as_str)) {
            if let Some(address) = crate::models::receipt_mailbox(address) {
                own_addresses.insert(address);
            }
        }

        let mut blocked_senders = HashSet::new();
        let mut blocked_domains = Vec::new();
        {
            let mut rules = conn
                .prepare(
                    "SELECT field,contains FROM filter_rules
                     WHERE account_id=?1 AND enabled=1 AND action='move_junk'
                       AND field IN ('from','domain')",
                )
                .map_err(db_error)?;
            let rows = rules
                .query_map([account_id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            for (field, value) in rows {
                if field == "from" {
                    if let Some(address) = crate::models::receipt_mailbox(&value) {
                        blocked_senders.insert(address);
                    }
                } else {
                    let domain = value.trim().to_ascii_lowercase();
                    if suggestion_domain_ok(&domain) && !blocked_domains.contains(&domain) {
                        blocked_domains.push(domain);
                    }
                }
            }
        }

        let mut suggestions = Vec::with_capacity(max_results);
        let mut seen = HashSet::new();
        {
            let mut history = conn
                .prepare(
                    "SELECT address,name,use_count FROM recipient_history
                     WHERE account_id=?1 AND (address LIKE ?2 ESCAPE '\\' OR name LIKE ?2 ESCAPE '\\')
                     ORDER BY use_count DESC, last_used DESC LIMIT 200",
                )
                .map_err(db_error)?;
            let rows = history
                .query_map(params![account_id, like], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(db_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_error)?;
            for (address, name, use_count) in rows {
                let Some(address) = crate::models::receipt_mailbox(&address) else {
                    continue;
                };
                if !seen.insert(address.clone()) {
                    continue;
                }
                suggestions.push(RecipientSuggestion {
                    address,
                    name,
                    use_count: use_count.max(0) as u32,
                });
                if suggestions.len() == max_results {
                    return Ok(suggestions);
                }
            }
        }

        let remaining = max_results.saturating_sub(suggestions.len());
        if remaining == 0 {
            return Ok(suggestions);
        }
        let effective_role = effective_role_sql("f");
        let mut received = conn
            .prepare(&format!(
                "WITH effective_mailbox_roles AS (
                   SELECT f.id,f.account_id,{effective_role} AS effective_role
                   FROM mailboxes f
                 )
                 SELECT m.sender_address,m.sender_name
                 FROM messages m
                 JOIN effective_mailbox_roles src ON src.id=m.mailbox_id
                 LEFT JOIN effective_mailbox_roles dest ON dest.id=m.pending_move_to
                 WHERE m.account_id=?1
                   AND (LOWER(m.sender_address) LIKE ?2 ESCAPE '\\'
                     OR LOWER(m.sender_name) LIKE ?2 ESCAPE '\\')
                   AND CASE WHEN m.pending_move_to IS NULL
                     THEN src.effective_role ELSE dest.effective_role END NOT IN ('junk','trash')
                   AND NOT EXISTS (
                     SELECT 1 FROM muted_ids mu
                     WHERE mu.account_id=m.account_id
                       AND (mu.message_id=m.message_id OR mu.message_id=m.thread_parent)
                   )
                 ORDER BY m.received_at DESC,m.id DESC LIMIT 500"
            ))
            .map_err(db_error)?;
        let rows = received
            .query_map(params![account_id, like], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(db_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_error)?;
        for (raw_address, raw_name) in rows {
            let Some(address) = suggestion_address(&raw_address) else {
                continue;
            };
            if own_addresses.contains(&address)
                || blocked_senders.contains(&address)
                || suggestion_is_noreply(&address)
                || suggestion_domain_matches(&address, &blocked_domains)
                || !seen.insert(address.clone())
            {
                continue;
            }
            suggestions.push(RecipientSuggestion {
                address,
                name: raw_name.chars().take(200).collect(),
                use_count: 0,
            });
            if suggestions.len() == max_results {
                break;
            }
        }
        Ok(suggestions)
    }

    pub fn mark_pending_move(&self, id: i64, mailbox_id: i64) -> Result<(), String> {
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        mark_pending_move_in_transaction(&transaction, id, mailbox_id)?;
        transaction.commit().map_err(db_error)?;
        Ok(())
    }

    pub fn clear_pending_move(&self, id: i64) -> Result<(), String> {
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        super::clear_pending_move_in_transaction(&transaction, id)?;
        transaction.commit().map_err(db_error)?;
        Ok(())
    }

    pub fn message_location(&self, id: i64) -> Result<(String, String, u32), String> {
        self.read_conn()?
            .prepare_cached("SELECT m.account_id, f.name, m.uid FROM messages m JOIN mailboxes f ON f.id=m.mailbox_id WHERE m.id=?1")
            .map_err(db_error)?
            .query_row([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .optional()
            .map_err(db_error)?
            .ok_or_else(|| "Message not found.".into())
    }

    pub fn message_rfc_id(&self, id: i64) -> Result<Option<String>, String> {
        self.read_conn()?
            .query_row("SELECT message_id FROM messages WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()
            .map_err(db_error)
            .map(Option::flatten)
    }

    pub fn mailbox_uid_validity(
        &self,
        account_id: &str,
        mailbox: &str,
    ) -> Result<Option<u32>, String> {
        let value: Option<Option<u32>> = self
            .read_conn()?
            .prepare_cached("SELECT uid_validity FROM mailboxes WHERE account_id=?1 AND name=?2")
            .map_err(db_error)?
            .query_row(params![account_id, mailbox], |row| row.get(0))
            .optional()
            .map_err(db_error)?;
        Ok(value.flatten())
    }

    pub fn mailbox_sync_state(
        &self,
        account_id: &str,
        mailbox: &str,
    ) -> Result<Option<MailboxSyncState>, String> {
        let value: Option<MailboxSyncState> = self
            .read_conn()?
            .query_row(
                "SELECT uid_validity, uid_next, server_total, server_unread FROM mailboxes WHERE account_id=?1 AND name=?2",
                params![account_id, mailbox],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(db_error)?;
        Ok(value)
    }

    pub fn mailbox_id_for_name(
        &self,
        account_id: &str,
        mailbox: &str,
    ) -> Result<Option<i64>, String> {
        self.read_conn()?
            .query_row(
                "SELECT id FROM mailboxes WHERE account_id=?1 AND name=?2",
                params![account_id, mailbox],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)
    }

    pub fn update_mailbox_status(
        &self,
        mailbox_id: i64,
        uid_validity: Option<u32>,
        uid_next: Option<u32>,
        server_unread: Option<u32>,
        server_total: u32,
    ) -> Result<(), String> {
        self.conn()?
            .execute(
                "UPDATE mailboxes SET uid_validity=?2, uid_next=?3, server_unread=?4, server_total=?5,
                 counts_updated_at=CURRENT_TIMESTAMP, local_total_delta=0, local_unread_delta=0,
                 counts_generation=counts_generation+1
                 WHERE id=?1",
                params![mailbox_id, uid_validity, uid_next, server_unread, server_total],
            )
            .map_err(db_error)?;
        Ok(())
    }

    pub fn message_fetch_location(
        &self,
        id: i64,
    ) -> Result<(String, i64, String, u32, u64), String> {
        self.read_conn()?.query_row(
            "SELECT m.account_id, m.mailbox_id, f.name, m.uid, m.size FROM messages m JOIN mailboxes f ON f.id=m.mailbox_id WHERE m.id=?1",
            [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get::<_, i64>(4)?.max(0) as u64)),
        ).optional().map_err(db_error)?.ok_or_else(|| "Message not found.".into())
    }

    pub fn search(&self, query: &SearchQuery) -> Result<Vec<MessageSummary>, String> {
        use rusqlite::types::Value;
        let parsed = crate::search_query::parse(&query.text);
        if parsed.is_empty() {
            return Ok(Vec::new());
        }
        let folder_ids = if parsed.folders.is_empty() {
            None
        } else {
            let ids = self
                .list_mailboxes(&query.account_id)?
                .into_iter()
                .filter(|mailbox| {
                    parsed.folders.iter().any(|needle| {
                        crate::search_query::folder_needle_matches(
                            needle,
                            mailbox.role.as_str(),
                            &mailbox.name,
                            &mailbox.display_name,
                            mailbox.delimiter.as_deref(),
                        )
                    })
                })
                .map(|mailbox| mailbox.id)
                .collect::<Vec<_>>();
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            Some(ids)
        };
        let identities = if parsed.from_self || parsed.to_self || parsed.cc_self {
            let account = self.account(&query.account_id)?;
            crate::search_query::search_identities(&account.summary.email, &account.summary.aliases)
        } else {
            Vec::new()
        };
        let conn = self.read_conn()?;
        let expression = parsed.fts_match();
        let mut values = vec![Value::from(query.account_id.clone())];
        let mut sql = MESSAGE_SUMMARY_SELECT.to_string();
        if expression.is_some() {
            sql.push_str(" JOIN message_fts fts ON fts.rowid=m.id");
        }
        sql.push_str(" WHERE m.account_id=?1 AND m.pending_move_to IS NULL AND ");
        sql.push_str(NOT_SNOOZED_SQL);
        if let Some(expression) = expression.clone() {
            values.push(Value::from(expression));
            sql.push_str(&format!(" AND message_fts MATCH ?{}", values.len()));
        }
        if let (false, Some(mailbox_id)) = (query.all_folders, query.mailbox_id) {
            values.push(Value::from(mailbox_id));
            sql.push_str(&format!(" AND m.mailbox_id = ?{}", values.len()));
        }
        if let Some(ids) = &folder_ids {
            let mut marks = Vec::with_capacity(ids.len());
            for id in ids {
                values.push(Value::from(*id));
                marks.push(format!("?{}", values.len()));
            }
            sql.push_str(&format!(" AND m.mailbox_id IN ({})", marks.join(",")));
        }
        if parsed.has_attachment {
            sql.push_str(" AND m.has_attachments=1");
        }
        match parsed.read {
            Some(true) => sql.push_str(" AND m.is_read=1"),
            Some(false) => sql.push_str(" AND m.is_read=0"),
            None => {}
        }
        if parsed.flagged {
            sql.push_str(" AND m.is_starred=1");
        }
        if let Some(color) = parsed.flag_color {
            // A plain integer from the closed color list, never user text.
            sql.push_str(&format!(" AND m.flag_color={color}"));
        }
        let identity_json = if parsed.from_self || parsed.to_self || parsed.cc_self {
            let json = serde_json::to_string(&identities).unwrap_or_else(|_| "[]".into());
            values.push(Value::from(json));
            Some(values.len())
        } else {
            None
        };
        if let Some(index) = identity_json.filter(|_| parsed.from_self) {
            sql.push_str(&format!(
                " AND EXISTS (SELECT 1 FROM json_each(?{index}) AS me WHERE lower(m.sender_address)=me.value)"
            ));
        }
        if let Some(index) = identity_json.filter(|_| parsed.to_self) {
            sql.push_str(&format!(
                " AND EXISTS (
                    SELECT 1 FROM json_each(?{index}) AS me
                    WHERE EXISTS (
                        SELECT 1 FROM json_each(CASE WHEN json_valid(m.to_json) THEN m.to_json ELSE '[]' END) AS addr
                        WHERE lower(addr.value)=me.value
                    )
                    OR EXISTS (
                        SELECT 1 FROM json_each(CASE WHEN json_valid(m.cc_json) THEN m.cc_json ELSE '[]' END) AS addr
                        WHERE lower(addr.value)=me.value
                    )
                    OR instr(',' || replace(lower(m.recipients), ' ', '') || ',', ',' || me.value || ',') > 0
                )"
            ));
        }
        if let Some(index) = identity_json.filter(|_| parsed.cc_self) {
            sql.push_str(&format!(
                " AND EXISTS (
                    SELECT 1 FROM json_each(?{index}) AS me
                    WHERE EXISTS (
                        SELECT 1 FROM json_each(CASE WHEN json_valid(m.cc_json) THEN m.cc_json ELSE '[]' END) AS addr
                        WHERE lower(addr.value)=me.value
                    )
                )"
            ));
        }
        for needle in &parsed.cc {
            let lowered = needle.to_ascii_lowercase();
            values.push(Value::from(lowered.clone()));
            let index = values.len();
            if lowered.contains('@') {
                sql.push_str(&format!(
                    " AND EXISTS (
                        SELECT 1 FROM json_each(CASE WHEN json_valid(m.cc_json) THEN m.cc_json ELSE '[]' END) AS addr
                        WHERE lower(addr.value)=?{index}
                    )"
                ));
            } else {
                values.push(Value::from(crate::search_query::cc_local_like(&lowered)));
                let like_index = values.len();
                sql.push_str(&format!(
                    " AND EXISTS (
                        SELECT 1 FROM json_each(CASE WHEN json_valid(m.cc_json) THEN m.cc_json ELSE '[]' END) AS addr
                        WHERE lower(addr.value)=?{index}
                           OR lower(addr.value) LIKE ?{like_index} ESCAPE '\\'
                    )"
                ));
            }
        }
        if parsed.answered {
            sql.push_str(" AND m.is_answered=1");
        }
        if parsed.forwarded {
            sql.push_str(" AND m.is_forwarded=1");
        }
        if parsed.muted {
            sql.push_str(
                " AND EXISTS (SELECT 1 FROM muted_ids mu WHERE mu.account_id=m.account_id AND (mu.message_id=m.message_id OR mu.message_id=m.thread_parent))",
            );
        }
        if parsed.pinned {
            sql.push_str(" AND m.pinned=1");
        }
        if let Some(importance) = parsed.importance {
            values.push(Value::from(importance.to_string()));
            sql.push_str(&format!(" AND m.importance=?{}", values.len()));
        }
        for needle in &parsed.filenames {
            values.push(Value::from(crate::search_query::filename_like_pattern(
                needle,
            )));
            sql.push_str(&format!(
                " AND EXISTS (
                    SELECT 1 FROM json_each(
                        CASE WHEN json_valid(m.attachments_json) THEN m.attachments_json ELSE '[]' END
                    ) AS attachment
                    WHERE lower(COALESCE(json_extract(attachment.value, '$.filename'), ''))
                          LIKE ?{} ESCAPE '\\'
                 )",
                values.len()
            ));
        }
        if let Some(min) = parsed.larger_than {
            values.push(Value::from(min));
            sql.push_str(&format!(" AND m.size > ?{}", values.len()));
        }
        if let Some(max) = parsed.smaller_than {
            values.push(Value::from(max));
            sql.push_str(&format!(" AND m.size < ?{}", values.len()));
        }
        // Dates are UTC days; received_at is RFC 3339, so text compares.
        if let Some(date) = parsed.after {
            values.push(Value::from(crate::date_time::format_iso_date(date)));
            sql.push_str(&format!(" AND m.received_at >= ?{}", values.len()));
        }
        if let Some(date) = parsed.before {
            values.push(Value::from(crate::date_time::format_iso_date(date)));
            sql.push_str(&format!(" AND m.received_at < ?{}", values.len()));
        }
        if let Some(date) = parsed.on {
            values.push(Value::from(crate::date_time::format_iso_date(date)));
            sql.push_str(&format!(" AND m.received_at >= ?{}", values.len()));
            if let Some(next) = date.next_day() {
                values.push(Value::from(crate::date_time::format_iso_date(next)));
                sql.push_str(&format!(" AND m.received_at < ?{}", values.len()));
            }
        }
        // Weights: subject, sender, recipients, body.
        sql.push_str(if expression.is_some() {
            " ORDER BY bm25(message_fts, 10.0, 6.0, 3.0, 1.0), m.received_at DESC"
        } else {
            " ORDER BY m.received_at DESC, m.uid DESC"
        });
        values.push(Value::from(i64::from(query.limit.min(500))));
        sql.push_str(&format!(" LIMIT ?{}", values.len()));
        let mut statement = conn.prepare(&sql).map_err(db_error)?;
        let rows = statement
            .query_map(rusqlite::params_from_iter(values), map_message_summary)
            .map_err(db_error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
    }

    /// Attachment names stored with a downloaded message. Empty when only the
    /// envelope is cached.
    pub fn attachment_filenames(&self, mailbox_id: i64, uid: u32) -> Result<Vec<String>, String> {
        let conn = self.read_conn()?;
        let mut statement = conn
            .prepare(
                "SELECT json_extract(attachment.value, '$.filename')
                 FROM messages m, json_each(
                    CASE WHEN json_valid(m.attachments_json) THEN m.attachments_json ELSE '[]' END
                 ) AS attachment
                 WHERE m.mailbox_id=?1 AND m.uid=?2
                   AND json_extract(attachment.value, '$.filename') IS NOT NULL",
            )
            .map_err(db_error)?;
        let rows = statement
            .query_map(params![mailbox_id, uid], |row| row.get(0))
            .map_err(db_error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
    }

    /// Parked for the planned unified-inbox search; no command or mailbox UI
    /// calls this yet (see `docs/partially_implemented.md`).
    #[allow(dead_code)]
    pub fn search_all_accounts(
        &self,
        text: &str,
        limit: u32,
    ) -> Result<Vec<MessageSummary>, String> {
        let conn = self.read_conn()?;
        let terms = fts_query(text);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!(
            "{} JOIN message_fts fts ON fts.rowid=m.id WHERE m.pending_move_to IS NULL AND {NOT_SNOOZED_SQL} AND message_fts MATCH ?1 ORDER BY bm25(message_fts, 10.0, 6.0, 3.0, 1.0), m.received_at DESC LIMIT ?2",
            MESSAGE_SUMMARY_SELECT,
        );
        let mut statement = conn.prepare(&sql).map_err(db_error)?;
        let rows = statement
            .query_map(params![terms, limit.min(500)], map_message_summary)
            .map_err(db_error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
    }

    /// Messages already in Trash that can be removed by UID EXPUNGE.
    pub fn trash_expunge_plan(
        &self,
        account_id: &str,
        message_ids: &[i64],
    ) -> Result<TrashExpungePlan, String> {
        if message_ids.is_empty() {
            return Err("Choose a message to delete.".into());
        }
        let mut ids = message_ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        if ids.len() > 200 {
            return Err("Choose up to 200 messages.".into());
        }
        let conn = self.read_conn()?;
        let mut mailbox_id: Option<i64> = None;
        let mut mailbox_name = String::new();
        let mut uid_validity = 0u32;
        let mut uids = Vec::with_capacity(ids.len());
        for id in ids {
            let row = trash_row(&conn, id)?;
            let Some(row) = row else {
                return Err("Message not found.".into());
            };
            if row.account_id != account_id {
                return Err("Message does not belong to this account.".into());
            }
            if row.role != "trash" {
                return Err("Move the message to Trash before deleting it.".into());
            }
            if row.pending_move_to.is_some() {
                return Err("A message is still moving. Try again after it finishes.".into());
            }
            if row.uid == 0 {
                return Err("This mailbox changed; refresh mail and try again.".into());
            }
            let validity = row.uid_validity.ok_or_else(|| {
                "Mailbox identity is unavailable; refresh mail and try again.".to_string()
            })?;
            match mailbox_id {
                Some(existing) if existing != row.mailbox_id => {
                    return Err("Delete messages from one folder at a time.".into());
                }
                Some(_) => {}
                None => {
                    mailbox_id = Some(row.mailbox_id);
                    mailbox_name = row.name;
                    uid_validity = validity;
                }
            }
            uids.push(row.uid);
        }
        uids.sort_unstable();
        uids.dedup();
        Ok(TrashExpungePlan {
            mailbox_name,
            uid_validity,
            uids,
        })
    }

    /// Remember this conversation so later Inbox copies are filed to Archive.
    pub fn remember_muted_conversation(
        &self,
        account_id: &str,
        message_id: i64,
    ) -> Result<(), String> {
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        let ids = conversation_mute_ids(&transaction, account_id, message_id)?;
        let mut group_id: Option<String> = None;
        for id in &ids {
            let found: Option<String> = transaction
                .query_row(
                    "SELECT group_id FROM muted_ids WHERE account_id=?1 AND message_id=?2",
                    params![account_id, id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)?;
            if found.is_some() {
                group_id = found;
                break;
            }
        }
        let group_id = group_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        for id in ids {
            transaction
                .execute(
                    "INSERT OR IGNORE INTO muted_ids(account_id,message_id,group_id) VALUES(?1,?2,?3)",
                    params![account_id, id, group_id],
                )
                .map_err(db_error)?;
        }
        transaction.commit().map_err(db_error)
    }

    /// Stop filing later mail in this conversation. Mail already moved stays put.
    pub fn forget_muted_conversation(
        &self,
        account_id: &str,
        message_id: i64,
    ) -> Result<(), String> {
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        let ids = conversation_mute_ids(&transaction, account_id, message_id)?;
        let mut groups = Vec::new();
        for id in &ids {
            let found: Option<String> = transaction
                .query_row(
                    "SELECT group_id FROM muted_ids WHERE account_id=?1 AND message_id=?2",
                    params![account_id, id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)?;
            if let Some(group_id) = found {
                if !groups.contains(&group_id) {
                    groups.push(group_id);
                }
            }
        }
        for group_id in groups {
            transaction
                .execute(
                    "DELETE FROM muted_ids WHERE account_id=?1 AND group_id=?2",
                    params![account_id, group_id],
                )
                .map_err(db_error)?;
        }
        transaction.commit().map_err(db_error)
    }

    /// Mark matching Inbox mail read and queue a move to Archive.
    /// Runs again after sync so a reply that arrives later is filed too.
    pub fn file_muted_inbox(&self, account_id: &str) -> Result<Vec<i64>, String> {
        let Some((destination_id, destination)) = self.mailbox_for_role(account_id, "archive")?
        else {
            return Ok(Vec::new());
        };
        let mut filed = Vec::new();
        for _ in 0..5 {
            let hits = muted_inbox_hits(self, account_id)?;
            if hits.is_empty() {
                break;
            }
            let mut progressed = false;
            for hit in hits {
                if hit.mailbox == destination {
                    continue;
                }
                let Some(validity) = self.mailbox_uid_validity(account_id, &hit.mailbox)? else {
                    continue;
                };
                let flag = serde_json::json!({
                    "messageId": hit.id,
                    "uid": hit.uid,
                    "mailbox": hit.mailbox,
                    "uidValidity": validity,
                    "isRead": true,
                    "isStarred": null,
                });
                self.record_colored_flag_change(
                    account_id,
                    hit.id,
                    Some(true),
                    None,
                    None,
                    Some(&flag),
                )?;
                if let Some(rfc_id) = hit.message_id.as_deref() {
                    remember_reply_id(self, account_id, rfc_id, hit.thread_parent.as_deref())?;
                }
                let operation = serde_json::json!({
                    "messageId": hit.id,
                    "uid": hit.uid,
                    "source": hit.mailbox,
                    "destination": destination,
                    "uidValidity": validity,
                });
                self.queue_operation(
                    account_id,
                    "move",
                    &operation,
                    Some(&format!("move:{}", hit.id)),
                )?;
                self.mark_pending_move(hit.id, destination_id)?;
                filed.push(hit.id);
                progressed = true;
            }
            if !progressed {
                break;
            }
        }
        Ok(filed)
    }
}
}

struct TrashRow {
    account_id: String,
    mailbox_id: i64,
    name: String,
    role: String,
    uid: u32,
    pending_move_to: Option<i64>,
    uid_validity: Option<u32>,
}

/// Mark a message as hidden in its source and counted in `mailbox_id`.
/// Callers that need several writes atomically pass their own transaction.
pub(crate) fn mark_pending_move_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    id: i64,
    mailbox_id: i64,
) -> Result<(), String> {
    let (source_id, is_read, current_pending, source_overlay, destination_overlay):
        (i64, bool, Option<i64>, Option<i64>, Option<i64>) = transaction
        .query_row(
            "SELECT mailbox_id,is_read != 0,pending_move_to,pending_source_generation,pending_destination_generation FROM messages WHERE id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .map_err(db_error)?;
    let source_account: String = transaction
        .query_row(
            "SELECT account_id FROM mailboxes WHERE id=?1",
            [source_id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    let dest_account: String = transaction
        .query_row(
            "SELECT account_id FROM mailboxes WHERE id=?1",
            [mailbox_id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    if source_account != dest_account {
        return Err("Messages cannot be moved between different accounts.".into());
    }
    let source_generation: i64 = transaction
        .query_row(
            "SELECT counts_generation FROM mailboxes WHERE id=?1",
            [source_id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    let destination_generation: i64 = transaction
        .query_row(
            "SELECT counts_generation FROM mailboxes WHERE id=?1",
            [mailbox_id],
            |row| row.get(0),
        )
        .map_err(db_error)?;
    match current_pending {
        None => {
            adjust_mailbox_counts(transaction, source_id, -1, (!is_read).then_some(-1))?;
            adjust_mailbox_counts(transaction, mailbox_id, 1, (!is_read).then_some(1))?;
        }
        Some(previous_id) if previous_id != mailbox_id => {
            let previous_generation: i64 = transaction
                .query_row(
                    "SELECT counts_generation FROM mailboxes WHERE id=?1",
                    [previous_id],
                    |row| row.get(0),
                )
                .map_err(db_error)?;
            if destination_overlay == Some(previous_generation) {
                adjust_mailbox_counts(transaction, previous_id, -1, (!is_read).then_some(-1))?;
            }
            adjust_mailbox_counts(transaction, mailbox_id, 1, (!is_read).then_some(1))?;
        }
        Some(_) => {}
    }
    let next_source_overlay = if current_pending.is_none() {
        Some(source_generation)
    } else {
        source_overlay
    };
    let next_destination_overlay = if current_pending == Some(mailbox_id) {
        destination_overlay
    } else {
        Some(destination_generation)
    };
    transaction.execute(
        "UPDATE messages SET pending_move_to=?2,pending_source_generation=?3,pending_destination_generation=?4 WHERE id=?1",
        params![id, mailbox_id, next_source_overlay, next_destination_overlay],
    ).map_err(db_error)?;
    Ok(())
}

fn trash_row(conn: &rusqlite::Connection, id: i64) -> Result<Option<TrashRow>, String> {
    let effective_role = crate::db::mailboxes::effective_role_sql("f");
    conn.query_row(
        &format!(
            "SELECT m.account_id, m.mailbox_id, f.name, {effective_role}, m.uid, m.pending_move_to, f.uid_validity
             FROM messages m JOIN mailboxes f ON f.id = m.mailbox_id WHERE m.id=?1"
        ),
        [id],
        |row| {
            Ok(TrashRow {
                account_id: row.get(0)?,
                mailbox_id: row.get(1)?,
                name: row.get(2)?,
                role: row.get(3)?,
                uid: row.get(4)?,
                pending_move_to: row.get(5)?,
                uid_validity: row.get(6)?,
            })
        },
    )
    .optional()
    .map_err(db_error)
}

fn reconcile_flag_colors_tx(
    transaction: &rusqlite::Transaction<'_>,
    mailbox_id: i64,
    colors: &[(u32, u8)],
) -> Result<(), String> {
    if colors.is_empty() {
        return Ok(());
    }
    let mut stmt = transaction
        .prepare_cached(
            "UPDATE messages SET flag_color=?3 WHERE mailbox_id=?1 AND uid=?2 AND flag_color<>?3",
        )
        .map_err(db_error)?;
    for (uid, color) in colors {
        stmt.execute(params![mailbox_id, uid, i64::from(*color)])
            .map_err(db_error)?;
    }
    Ok(())
}

fn reconcile_flags_tx(
    transaction: &rusqlite::Transaction<'_>,
    mailbox_id: i64,
    seen: &[(u32, bool, bool)],
    requested: &[u32],
) -> Result<(), String> {
    let mut select_overlay = transaction
        .prepare_cached(
            "SELECT m.is_read != 0,m.pending_move_to,
                    COALESCE(m.pending_move_to IS NOT NULL AND m.pending_destination_generation=d.counts_generation,0)
             FROM messages m LEFT JOIN mailboxes d ON d.id=m.pending_move_to
             WHERE m.mailbox_id=?1 AND m.uid=?2",
        )
        .map_err(db_error)?;
    let mut update_flags = transaction
        .prepare_cached(
            "UPDATE messages SET is_read=?3,is_starred=?4 WHERE mailbox_id=?1 AND uid=?2 AND (is_read<>?3 OR is_starred<>?4)",
        )
        .map_err(db_error)?;
    for (uid, is_read, is_starred) in seen {
        let overlay: Option<(bool, Option<i64>, bool)> = select_overlay
            .query_row(params![mailbox_id, uid], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()
            .map_err(db_error)?;
        if let Some((was_read, Some(destination_id), true)) = overlay {
            if was_read != *is_read {
                let delta = if *is_read { -1 } else { 1 };
                adjust_mailbox_counts(transaction, destination_id, 0, Some(delta))?;
            }
        }
        update_flags
            .execute(params![
                mailbox_id,
                uid,
                *is_read as i32,
                *is_starred as i32
            ])
            .map_err(db_error)?;
    }
    let returned = seen
        .iter()
        .map(|item| item.0)
        .collect::<std::collections::HashSet<_>>();
    let mut delete_missing = transaction
        .prepare_cached(
            "DELETE FROM messages WHERE mailbox_id=?1 AND uid=?2 AND pending_move_to IS NULL",
        )
        .map_err(db_error)?;
    for uid in requested.iter().filter(|uid| !returned.contains(uid)) {
        delete_missing
            .execute(params![mailbox_id, uid])
            .map_err(db_error)?;
    }
    Ok(())
}

fn reconcile_reply_flags_tx(
    transaction: &rusqlite::Transaction<'_>,
    mailbox_id: i64,
    seen: &[(u32, bool, bool)],
) -> Result<(), String> {
    if seen.is_empty() {
        return Ok(());
    }
    let mut stmt = transaction
        .prepare_cached(
            "UPDATE messages SET is_answered=?3,is_forwarded=?4 WHERE mailbox_id=?1 AND uid=?2 AND (is_answered<>?3 OR is_forwarded<>?4)",
        )
        .map_err(db_error)?;
    for (uid, answered, forwarded) in seen {
        stmt.execute(params![
            mailbox_id,
            uid,
            *answered as i32,
            *forwarded as i32
        ])
        .map_err(db_error)?;
    }
    Ok(())
}

#[derive(Debug)]
pub struct TrashExpungePlan {
    pub mailbox_name: String,
    pub uid_validity: u32,
    pub uids: Vec<u32>,
}

fn record_new_mail_arrival_in_connection(
    connection: &rusqlite::Connection,
    account_id: &str,
    message_id: i64,
) -> Result<(), String> {
    connection
        .execute(
            "UPDATE messages SET notification_state=notification_state | ?3
             WHERE account_id=?1 AND id=?2 AND (notification_state & ?4)=0",
            params![
                account_id,
                message_id,
                ARRIVAL_RULE_PENDING | ARRIVAL_NOTICE_PENDING,
                RULE_NOTICE_CLAIMED | NEW_MAIL_NOTICE_CLAIMED,
            ],
        )
        .map_err(db_error)?;
    Ok(())
}

#[derive(Clone, Copy)]
enum EnvelopeArrival {
    None,
    All,
    UidAtOrAbove(u32),
}

fn upsert_envelopes_inner(
    db: &Database,
    account_id: &str,
    mailbox_id: i64,
    messages: &[CachedMessage],
    arrival: EnvelopeArrival,
) -> Result<(), String> {
    if messages.is_empty() {
        return Ok(());
    }
    let mut conn = db.conn()?;
    let transaction = conn.transaction().map_err(db_error)?;
    for message in messages {
        let id = write_envelope(&transaction, account_id, mailbox_id, message)?;
        let records_arrival = match arrival {
            EnvelopeArrival::None => false,
            EnvelopeArrival::All => true,
            EnvelopeArrival::UidAtOrAbove(floor) => message.uid >= floor,
        };
        if records_arrival {
            record_new_mail_arrival_in_connection(&transaction, account_id, id)?;
        }
    }
    super::snooze_transfers::apply_in_transaction(&transaction, account_id, mailbox_id)?;
    transaction.commit().map_err(db_error)
}

// IDs may outlive cache rows in an open reader or composer.
fn stable_message_id(
    transaction: &rusqlite::Transaction<'_>,
    mailbox_id: i64,
    uid: u32,
) -> Result<i64, String> {
    let existing = transaction
        .prepare_cached("SELECT id FROM messages WHERE mailbox_id=?1 AND uid=?2")
        .map_err(db_error)?
        .query_row(params![mailbox_id, uid], |row| row.get(0))
        .optional()
        .map_err(db_error)?;
    if let Some(id) = existing {
        return Ok(id);
    }
    transaction
        .prepare_cached("UPDATE message_id_sequence SET last_id=MAX(last_id,(SELECT COALESCE(MAX(id),0) FROM messages))+1 WHERE singleton=1 RETURNING last_id")
        .map_err(db_error)?
        .query_row([], |row| row.get(0))
        .map_err(db_error)
}

fn write_full_message(
    transaction: &rusqlite::Transaction,
    account_id: &str,
    mailbox_id: i64,
    message: &CachedMessage,
    body_partial: bool,
) -> Result<i64, String> {
    let attachments = serde_json::to_string(&message.attachments)
        .map_err(|_| "Could not index attachments.".to_string())?;
    let to_json = serde_json::to_string(&message.to)
        .map_err(|_| "Could not index recipients.".to_string())?;
    let cc_json = serde_json::to_string(&message.cc)
        .map_err(|_| "Could not index recipients.".to_string())?;
    let bcc_json = serde_json::to_string(&message.bcc)
        .map_err(|_| "Could not index recipients.".to_string())?;
    // Bodies are cached as a unit with the raw MIME; without it nothing counts
    // toward the cache and the row stays a prefetch candidate.
    let body_bytes = if message.raw_message.is_empty() && !body_partial {
        0
    } else {
        message.raw_message.len()
            + message.text_body.len()
            + message.html_body.as_deref().map_or(0, str::len)
    };
    let (thread_parent, thread_root) =
        provisional_thread_root(transaction, account_id, mailbox_id, message)?;
    let stable_id = stable_message_id(transaction, mailbox_id, message.uid)?;
    transaction.prepare_cached(
        "INSERT INTO messages (
            id, account_id, mailbox_id, uid, message_id, subject, sender_name, sender_address, recipients,
            received_at, preview, is_read, is_starred, has_attachments, size, to_json, cc_json, bcc_json,
            reply_to, thread_parent, thread_root, text_body, html_body, attachments_json, raw_message, accessed_at,
            internal_at, body_bytes, prefetch_failures, prefetch_retry_at,
            has_calendar, calendar_json, list_unsubscribe, list_unsubscribe_post, importance,
            disposition_to, body_partial
         ) VALUES (?30,?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?33,?17,?18,?19,?20,?21,?22,?23,'1970-01-01 00:00:00',
            COALESCE(?24,?9),?25,0,NULL,?26,?27,?28,?29,?31,?32,?34)
         ON CONFLICT(mailbox_id, uid) DO UPDATE SET
            message_id=excluded.message_id, subject=excluded.subject, sender_name=excluded.sender_name,
            sender_address=excluded.sender_address, recipients=excluded.recipients, received_at=excluded.received_at,
            preview=excluded.preview, is_read=excluded.is_read, is_starred=excluded.is_starred,
            has_attachments=CASE WHEN excluded.body_partial<>0 THEN MAX(messages.has_attachments, excluded.has_attachments) ELSE excluded.has_attachments END,
            size=excluded.size, to_json=excluded.to_json,
            cc_json=excluded.cc_json,
            bcc_json=CASE WHEN excluded.bcc_json != '[]' THEN excluded.bcc_json ELSE messages.bcc_json END,
            reply_to=excluded.reply_to, thread_parent=excluded.thread_parent,
            thread_root=excluded.thread_root, text_body=excluded.text_body,
            html_body=excluded.html_body, attachments_json=excluded.attachments_json, raw_message=excluded.raw_message,
            internal_at=COALESCE(?24, messages.internal_at, excluded.received_at),
            body_bytes=excluded.body_bytes, prefetch_failures=0, prefetch_retry_at=NULL,
            has_calendar=excluded.has_calendar, calendar_json=excluded.calendar_json,
            list_unsubscribe=excluded.list_unsubscribe, list_unsubscribe_post=excluded.list_unsubscribe_post,
            importance=excluded.importance, disposition_to=excluded.disposition_to,
            body_partial=excluded.body_partial",
        )
        .map_err(db_error)?
        .execute(params![
            account_id, mailbox_id, message.uid, message.message_id, message.subject, message.sender_name,
            message.sender_address, message.recipients, message.received_at, message.preview,
            message.is_read as i32, message.is_starred as i32, (!message.attachments.is_empty()) as i32,
            message.size.min(i64::MAX as u64) as i64, to_json, cc_json, message.reply_to, thread_parent, thread_root,
            message.text_body, message.html_body,
            attachments, message.raw_message, message.internal_at,
            body_bytes.min(i64::MAX as usize) as i64,
            message.has_calendar as i32, message.calendar_json, message.list_unsubscribe,
            message.list_unsubscribe_post, stable_id,
            crate::models::canonical_importance(&message.importance),
            crate::models::receipt_mailbox(&message.disposition_to).unwrap_or_default(),
            bcc_json,
            body_partial as i32,
        ],
    ).map_err(db_error)?;
    let id: i64 = transaction
        .prepare_cached("SELECT id FROM messages WHERE mailbox_id = ?1 AND uid = ?2")
        .map_err(db_error)?
        .query_row(params![mailbox_id, message.uid], |row| row.get(0))
        .map_err(db_error)?;
    transaction
        .prepare_cached("DELETE FROM message_fts WHERE rowid = ?1")
        .map_err(db_error)?
        .execute([id])
        .map_err(db_error)?;
    transaction.prepare_cached(
        "INSERT INTO message_fts(rowid, subject, sender, recipients, body)
         SELECT id, subject, sender_name || ' ' || sender_address,
            recipients || ' ' || IFNULL((SELECT group_concat(j.value, ' ') FROM json_each(messages.bcc_json) AS j), ''),
            text_body
         FROM messages WHERE id=?1",
    ).map_err(db_error)?.execute([id]).map_err(db_error)?;
    super::refresh_list_columns(transaction, "id=?1", [id])?;
    Ok(id)
}

/// Delete one row and fix its folder counts. Snoozes cascade with the row.
pub(crate) fn remove_message_in_transaction(
    transaction: &rusqlite::Transaction<'_>,
    id: i64,
) -> Result<(), String> {
    let row: Option<(i64, bool, Option<i64>)> = transaction
        .query_row(
            "SELECT mailbox_id,is_read != 0,pending_move_to FROM messages WHERE id=?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(db_error)?;
    transaction
        .execute("DELETE FROM messages WHERE id=?1", [id])
        .map_err(db_error)?;
    if let Some((mailbox_id, is_read, None)) = row {
        adjust_mailbox_counts(transaction, mailbox_id, -1, (!is_read).then_some(-1))?;
    }
    Ok(())
}

fn write_envelope(
    transaction: &rusqlite::Transaction,
    account_id: &str,
    mailbox_id: i64,
    message: &CachedMessage,
) -> Result<i64, String> {
    let to_json = serde_json::to_string(&message.to)
        .map_err(|_| "Could not index recipients.".to_string())?;
    let cc_json = serde_json::to_string(&message.cc)
        .map_err(|_| "Could not index recipients.".to_string())?;
    let bcc_json = serde_json::to_string(&message.bcc)
        .map_err(|_| "Could not index recipients.".to_string())?;
    let (thread_parent, thread_root) =
        provisional_thread_root(transaction, account_id, mailbox_id, message)?;
    let stable_id = stable_message_id(transaction, mailbox_id, message.uid)?;
    transaction.prepare_cached(
        "INSERT INTO messages (
            id, account_id, mailbox_id, uid, message_id, subject, sender_name, sender_address, recipients,
            received_at, preview, is_read, is_starred, has_attachments, size, to_json, cc_json, bcc_json,
            reply_to, thread_parent, thread_root, text_body, html_body, attachments_json, raw_message, accessed_at,
            internal_at, is_answered, is_forwarded, importance
         ) VALUES (?22,?1,?2,?3,?4,?5,?6,?7,?8,?9,'',?10,?11,?12,?13,?14,?15,?24,?16,?17,?18,'',NULL,'[]',X'','1970-01-01 00:00:00',
            COALESCE(?19,?9),?20,?21,?23)
         ON CONFLICT(mailbox_id, uid) DO UPDATE SET
            message_id=excluded.message_id, subject=excluded.subject, sender_name=excluded.sender_name,
            sender_address=excluded.sender_address, recipients=excluded.recipients, received_at=excluded.received_at,
            is_read=excluded.is_read, is_starred=excluded.is_starred, size=excluded.size,
            is_answered=excluded.is_answered, is_forwarded=excluded.is_forwarded,
            to_json=excluded.to_json, cc_json=excluded.cc_json,
            bcc_json=CASE WHEN excluded.bcc_json != '[]' THEN excluded.bcc_json ELSE messages.bcc_json END,
            reply_to=excluded.reply_to,
            thread_parent=excluded.thread_parent, thread_root=excluded.thread_root,
            internal_at=COALESCE(?19, messages.internal_at, excluded.received_at),
            importance=CASE WHEN excluded.importance != '' THEN excluded.importance ELSE messages.importance END,
            has_attachments=CASE WHEN excluded.has_attachments=1 THEN 1 ELSE has_attachments END",
        )
        .map_err(db_error)?
        .execute(params![
            account_id,
            mailbox_id,
            message.uid,
            message.message_id,
            message.subject,
            message.sender_name,
            message.sender_address,
            message.recipients,
            message.received_at,
            message.is_read as i32,
            message.is_starred as i32,
            i32::from(message.has_attachments || !message.attachments.is_empty()),
            message.size.min(i64::MAX as u64) as i64,
            to_json,
            cc_json,
            message.reply_to,
            thread_parent,
            thread_root,
            message.internal_at,
            message.is_answered as i32,
            message.is_forwarded as i32,
            stable_id,
            crate::models::canonical_importance(&message.importance),
            bcc_json,
        ],
    ).map_err(db_error)?;
    let id: i64 = transaction
        .prepare_cached("SELECT id FROM messages WHERE mailbox_id=?1 AND uid=?2")
        .map_err(db_error)?
        .query_row(params![mailbox_id, message.uid], |row| row.get(0))
        .map_err(db_error)?;
    transaction
        .prepare_cached("DELETE FROM message_fts WHERE rowid=?1")
        .map_err(db_error)?
        .execute([id])
        .map_err(db_error)?;
    transaction.prepare_cached(
        "INSERT INTO message_fts(rowid,subject,sender,recipients,body)
         SELECT id,subject,sender_name || ' ' || sender_address,
            recipients || ' ' || IFNULL((SELECT group_concat(j.value, ' ') FROM json_each(messages.bcc_json) AS j), ''),
            text_body
         FROM messages WHERE id=?1",
    ).map_err(db_error)?.execute([id]).map_err(db_error)?;
    super::refresh_list_columns(transaction, "id=?1", [id])?;
    Ok(id)
}

fn acceptable_mute_id(value: &str) -> Option<&str> {
    let id = value.trim();
    if id.is_empty() || id.len() > 998 || id.chars().any(char::is_control) {
        None
    } else {
        Some(id)
    }
}

fn push_mute_id(ids: &mut Vec<String>, value: Option<&str>) {
    let Some(value) = value.and_then(acceptable_mute_id) else {
        return;
    };
    if !ids.iter().any(|id| id == value) {
        ids.push(value.to_string());
    }
}

struct MuteSeed {
    owner: String,
    message_id: Option<String>,
    thread_parent: Option<String>,
    thread_root: Option<String>,
}

fn conversation_mute_ids(
    transaction: &rusqlite::Transaction,
    account_id: &str,
    message_id: i64,
) -> Result<Vec<String>, String> {
    let row = transaction
        .query_row(
            "SELECT account_id, message_id, thread_parent, thread_root FROM messages WHERE id=?1",
            [message_id],
            |row| {
                Ok(MuteSeed {
                    owner: row.get(0)?,
                    message_id: row.get(1)?,
                    thread_parent: row.get(2)?,
                    thread_root: row.get(3)?,
                })
            },
        )
        .optional()
        .map_err(db_error)?;
    let Some(MuteSeed {
        owner,
        message_id: rfc_id,
        thread_parent: parent,
        thread_root: root,
    }) = row
    else {
        return Err("Message not found.".into());
    };
    if owner != account_id {
        return Err("Message does not belong to this account.".into());
    }
    let mut ids = Vec::new();
    push_mute_id(&mut ids, rfc_id.as_deref());
    push_mute_id(&mut ids, parent.as_deref());
    if let Some(root) = root.as_deref().and_then(acceptable_mute_id) {
        let mut statement = transaction
            .prepare(
                "SELECT message_id, thread_parent FROM messages WHERE account_id=?1 AND thread_root=?2",
            )
            .map_err(db_error)?;
        let pairs = statement
            .query_map(params![account_id, root], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            })
            .map_err(db_error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_error)?;
        drop(statement);
        for (id, parent) in pairs {
            push_mute_id(&mut ids, id.as_deref());
            push_mute_id(&mut ids, parent.as_deref());
        }
    }
    if ids.is_empty() {
        return Err("This message cannot be muted.".into());
    }
    Ok(ids)
}

struct MuteHit {
    id: i64,
    uid: u32,
    message_id: Option<String>,
    thread_parent: Option<String>,
    mailbox: String,
}

fn muted_inbox_hits(db: &Database, account_id: &str) -> Result<Vec<MuteHit>, String> {
    let conn = db.read_conn()?;
    let effective_role = effective_role_sql("box");
    let mut statement = conn
        .prepare(&format!(
            "SELECT m.id, m.uid, m.message_id, m.thread_parent, box.name
             FROM messages m
             JOIN mailboxes box ON box.id = m.mailbox_id
             WHERE m.account_id=?1 AND {effective_role}='inbox' AND box.server_available=1
               AND m.pending_move_to IS NULL
               AND (
                 m.message_id IN (SELECT message_id FROM muted_ids WHERE account_id=?1)
                 OR m.thread_parent IN (SELECT message_id FROM muted_ids WHERE account_id=?1)
               )
             LIMIT 100"
        ))
        .map_err(db_error)?;
    let rows = statement
        .query_map(params![account_id], |row| {
            Ok(MuteHit {
                id: row.get(0)?,
                uid: row.get(1)?,
                message_id: row.get(2)?,
                thread_parent: row.get(3)?,
                mailbox: row.get(4)?,
            })
        })
        .map_err(db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_error)?;
    Ok(rows)
}

fn remember_reply_id(
    db: &Database,
    account_id: &str,
    message_id: &str,
    parent: Option<&str>,
) -> Result<(), String> {
    let Some(id) = acceptable_mute_id(message_id) else {
        return Ok(());
    };
    let conn = db.conn()?;
    let mut group: Option<String> = conn
        .query_row(
            "SELECT group_id FROM muted_ids WHERE account_id=?1 AND message_id=?2",
            params![account_id, id],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    if group.is_none() {
        if let Some(parent) = parent.and_then(acceptable_mute_id) {
            group = conn
                .query_row(
                    "SELECT group_id FROM muted_ids WHERE account_id=?1 AND message_id=?2",
                    params![account_id, parent],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)?;
        }
    }
    let Some(group) = group else {
        return Ok(());
    };
    conn.execute(
        "INSERT OR IGNORE INTO muted_ids(account_id,message_id,group_id) VALUES(?1,?2,?3)",
        params![account_id, id, group],
    )
    .map_err(db_error)?;
    Ok(())
}

fn list_cursor(sort: MessageListSort, last: &MessageSummary) -> MessageCursor {
    let key = match sort {
        MessageListSort::Date | MessageListSort::DateOldest => String::new(),
        MessageListSort::Sender | MessageListSort::SenderDesc => {
            if last.sender_name.is_empty() {
                last.sender_address.clone()
            } else {
                last.sender_name.clone()
            }
        }
        MessageListSort::Subject | MessageListSort::SubjectDesc => last.subject.clone(),
        MessageListSort::Size | MessageListSort::SizeAsc => last.size.to_string(),
    };
    MessageCursor {
        received_at: last.received_at.clone(),
        uid: last.uid,
        sort,
        key,
        pinned: last.pinned,
    }
}

#[cfg(test)]
mod tests {
    use crate::db::{CachedMessage, Database};
    use crate::models::{
        AccountRecord, AccountSummary, MailboxRole, ProviderKind, SearchQuery, ServerConfig,
        TlsMode,
    };
    use rusqlite::{Connection, StatementStatus};

    use super::{
        consume_new_mail_arrival_clear_sql, consume_new_mail_arrival_select_sql,
        pending_rule_arrival_sql, ARRIVAL_NOTICE_PENDING, ARRIVAL_RULE_PENDING,
        NEW_MAIL_NOTICE_CLAIMED, RULE_NOTICE_CLAIMED,
    };

    fn with_account() -> (Database, String, i64) {
        let database = Database::memory();
        let account = AccountRecord {
            summary: AccountSummary {
                notify_new_mail: true,
                default_body_format: crate::models::BodyFormat::Html,
                id: "account-1".into(),
                provider: ProviderKind::Manual,
                provider_id: None,
                app_password_policy: None,
                app_password_url: None,
                password_format: None,
                email: "sam@example.com".into(),
                display_name: "Sam".into(),
                sync_state: "idle".into(),
                error: None,
                aliases: vec![],
                auth_method: "password".into(),
                signature: String::new(),
                signature_html: String::new(),
                reply_to: String::new(),
                color: None,
            },
            imap: ServerConfig {
                trusted_certificate: None,
                host: "imap.example.com".into(),
                port: 993,
                tls_mode: TlsMode::Tls,
                username: "sam@example.com".into(),
            },
            smtp: ServerConfig {
                trusted_certificate: None,
                host: "smtp.example.com".into(),
                port: 587,
                tls_mode: TlsMode::StartTls,
                username: "sam@example.com".into(),
            },
        };
        database.insert_account(&account).unwrap();
        let account_id = account.summary.id;
        let inbox = database
            .upsert_mailbox(
                &account_id,
                "INBOX",
                &MailboxRole::Inbox,
                Some(1),
                Some(2),
                None,
                0,
            )
            .unwrap();
        (database, account_id, inbox)
    }

    fn dictionary_email(uid: u32) -> CachedMessage {
        CachedMessage {
            uid,
            internal_at: None,
            message_id: Some(format!("<dictionary-{uid}@example.com>")),
            subject: "Discount dictionary offer".into(),
            sender_name: "Jane".into(),
            sender_address: "jane@example.com".into(),
            recipients: "sam@example.com".into(),
            received_at: format!("2026-08-{uid:02}T12:00:00Z"),
            preview: "Hello".into(),
            is_read: false,
            is_starred: false,
            size: 32,
            to: vec!["sam@example.com".into()],
            cc: vec![],
            bcc: vec![],
            reply_to: None,
            thread_parent: None,
            text_body: "Hello".into(),
            html_body: None,
            attachments: vec![],
            raw_message: b"Subject: Discount dictionary offer\r\n\r\nHello".to_vec(),
            has_attachments: false,
            is_answered: false,
            is_forwarded: false,
            has_calendar: false,
            calendar_json: None,
            list_unsubscribe: None,
            list_unsubscribe_post: None,
            importance: String::new(),
            disposition_to: String::new(),
        }
    }

    fn seed_arrival_query_rows(db: &Database, account_id: &str, mailbox_id: i64) {
        let conn = db.conn().unwrap();
        conn.execute(
            "WITH digits(x) AS (VALUES(0),(1),(2),(3),(4),(5),(6),(7),(8),(9))
             INSERT INTO messages(account_id,mailbox_id,uid,received_at,notification_state)
             SELECT ?1,?2,
                    1 + a.x*10000 + b.x*1000 + c.x*100 + d.x*10 + e.x,
                    '2026-01-01T00:00:00+00:00',0
             FROM digits a,digits b,digits c,digits d,digits e",
            rusqlite::params![account_id, mailbox_id],
        )
        .unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id=?1",
                [account_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 100_000);
    }

    fn measured_ids<P: rusqlite::Params>(
        connection: &Connection,
        sql: &str,
        parameters: P,
    ) -> (Vec<i64>, i32) {
        let mut statement = connection.prepare(sql).unwrap();
        let ids = statement
            .query_map(parameters, |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let vm_steps = statement.get_status(StatementStatus::VmStep);
        (ids, vm_steps)
    }

    fn measured_update<P: rusqlite::Params>(
        connection: &Connection,
        sql: &str,
        parameters: P,
    ) -> (usize, i32) {
        let mut statement = connection.prepare(sql).unwrap();
        let changed = statement.execute(parameters).unwrap();
        let vm_steps = statement.get_status(StatementStatus::VmStep);
        (changed, vm_steps)
    }

    fn query_plan<P: rusqlite::Params>(
        connection: &Connection,
        sql: &str,
        parameters: P,
    ) -> String {
        let mut statement = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        statement
            .query_map(parameters, |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" | ")
    }

    // Failure-first actual-query fixture: the page and notice selects retain
    // their runtime-bound masks and production joins/order/limits. A 100K-row
    // no-match or sparse queue must not walk the account's unrelated mail.
    #[test]
    fn arrival_page_and_notice_claim_queries_use_bounded_work_at_100k() {
        let (db, account_id, inbox) = with_account();
        seed_arrival_query_rows(&db, &account_id, inbox);
        let conn = db.conn().unwrap();

        let rule_sql = pending_rule_arrival_sql();
        let rule_plan = query_plan(&conn, &rule_sql, rusqlite::params![account_id, 100]);
        let (ids, steps) = measured_ids(&conn, &rule_sql, rusqlite::params![account_id, 100]);
        assert!(ids.is_empty());
        let rule_no_match_steps = steps;

        conn.execute(
            "UPDATE messages SET notification_state=?1 WHERE id=100000",
            [ARRIVAL_RULE_PENDING],
        )
        .unwrap();
        let (ids, steps) = measured_ids(&conn, &rule_sql, rusqlite::params![account_id, 100]);
        assert_eq!(ids, vec![100000]);
        let rule_sparse_steps = steps;

        conn.execute(
            "UPDATE messages SET notification_state=?1 WHERE account_id=?2",
            rusqlite::params![ARRIVAL_RULE_PENDING, account_id],
        )
        .unwrap();
        drop(conn);
        assert_eq!(
            db.pending_rule_arrival_ids(&account_id).unwrap(),
            (1..=100).collect::<Vec<_>>(),
            "the production page remains capped and oldest-first"
        );

        let conn = db.conn().unwrap();
        let notice_sql = consume_new_mail_arrival_select_sql();
        let clear_sql = consume_new_mail_arrival_clear_sql();
        let notice_plan = query_plan(
            &conn,
            &notice_sql,
            rusqlite::params![account_id, RULE_NOTICE_CLAIMED | NEW_MAIL_NOTICE_CLAIMED],
        );
        let (ids, steps) = measured_ids(
            &conn,
            &notice_sql,
            rusqlite::params![account_id, RULE_NOTICE_CLAIMED | NEW_MAIL_NOTICE_CLAIMED],
        );
        assert!(ids.is_empty());
        let notice_no_match_steps = steps;
        let (no_match_updates, notice_update_no_match_steps) = measured_update(
            &conn,
            &clear_sql,
            rusqlite::params![
                account_id,
                ARRIVAL_NOTICE_PENDING,
                RULE_NOTICE_CLAIMED | NEW_MAIL_NOTICE_CLAIMED,
                NEW_MAIL_NOTICE_CLAIMED
            ],
        );
        assert_eq!(no_match_updates, 0);

        conn.execute(
            "UPDATE messages SET notification_state=?1 WHERE id=1",
            [ARRIVAL_NOTICE_PENDING],
        )
        .unwrap();
        conn.execute(
            "UPDATE messages SET notification_state=?1 WHERE id=2",
            [ARRIVAL_NOTICE_PENDING | RULE_NOTICE_CLAIMED],
        )
        .unwrap();
        let (ids, steps) = measured_ids(
            &conn,
            &notice_sql,
            rusqlite::params![account_id, RULE_NOTICE_CLAIMED | NEW_MAIL_NOTICE_CLAIMED],
        );
        assert_eq!(ids, vec![1]);
        let notice_sparse_steps = steps;

        let (changed, steps) = measured_update(
            &conn,
            &clear_sql,
            rusqlite::params![
                account_id,
                ARRIVAL_NOTICE_PENDING,
                RULE_NOTICE_CLAIMED | NEW_MAIL_NOTICE_CLAIMED,
                NEW_MAIL_NOTICE_CLAIMED
            ],
        );
        assert_eq!(changed, 2);
        let notice_update_sparse_steps = steps;
        let states: (i64, i64) = conn
            .query_row(
                "SELECT (SELECT notification_state FROM messages WHERE id=1),
                        (SELECT notification_state FROM messages WHERE id=2)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(states, (NEW_MAIL_NOTICE_CLAIMED, RULE_NOTICE_CLAIMED));
        drop(conn);

        db.conn()
            .unwrap()
            .execute(
                "UPDATE messages SET notification_state=?1 WHERE id=3",
                [ARRIVAL_NOTICE_PENDING],
            )
            .unwrap();
        let claimed = db.consume_new_mail_arrival(&account_id).unwrap().unwrap();
        assert_eq!(claimed.id, 3);
        let state: i64 = db
            .conn()
            .unwrap()
            .query_row(
                "SELECT notification_state FROM messages WHERE id=3",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state, NEW_MAIL_NOTICE_CLAIMED);

        assert!(
            rule_no_match_steps < 5_000
                && rule_sparse_steps < 5_000
                && notice_no_match_steps < 5_000
                && notice_sparse_steps < 5_000
                && notice_update_no_match_steps < 5_000
                && notice_update_sparse_steps < 5_000,
            "100K-row query VM steps: rule no-match={rule_no_match_steps}, rule sparse={rule_sparse_steps}, notice no-match={notice_no_match_steps}, notice sparse={notice_sparse_steps}, notice update no-match={notice_update_no_match_steps}, notice update sparse={notice_update_sparse_steps}"
        );
        assert!(
            rule_plan.contains("messages_pending_rule_arrival"),
            "production-shaped rule page missed its partial index: {rule_plan}"
        );
        assert!(
            notice_plan.contains("messages_pending_notice_arrival"),
            "production-shaped notice select missed its partial index: {notice_plan}"
        );
    }

    /// Search must match what lists show: a snoozed row answers nothing until
    /// it surfaces again.
    #[test]
    fn search_hides_snoozed_messages_until_they_return() {
        let (db, account_id, inbox) = with_account();
        db.upsert_message(&account_id, inbox, &dictionary_email(18))
            .unwrap();
        let message_id = db.list_messages(inbox, None, 10).unwrap().items[0].id;
        let query = SearchQuery {
            account_id: account_id.clone(),
            mailbox_id: None,
            text: "dictionary".into(),
            limit: 10,
            all_folders: true,
            resume_after_mailbox_id: None,
        };
        assert_eq!(db.search(&query).unwrap().len(), 1);

        db.snooze_message(&account_id, message_id, "2999-01-01T00:00:00+00:00")
            .unwrap();
        assert_eq!(db.search(&query).unwrap().len(), 0);

        db.unsnooze_message(&account_id, message_id).unwrap();
        assert_eq!(db.search(&query).unwrap().len(), 1);
    }

    /// Server search answers for any account; the snooze filter rides along.
    #[test]
    fn all_account_search_skips_snoozed_messages() {
        let (db, _account_id, inbox) = with_account();
        db.upsert_message("account-1", inbox, &dictionary_email(21))
            .unwrap();
        let message_id = db.list_messages(inbox, None, 10).unwrap().items[0].id;
        assert_eq!(db.search_all_accounts("dictionary", 10).unwrap().len(), 1);
        db.snooze_message("account-1", message_id, "2999-01-01T00:00:00+00:00")
            .unwrap();
        assert!(db.search_all_accounts("dictionary", 10).unwrap().is_empty());
    }
}
