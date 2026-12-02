use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::{LazyLock, Mutex},
    time::Duration,
};

use futures_util::TryStreamExt;
use time::{Duration as TimeDuration, OffsetDateTime, UtcOffset};
use tokio::sync::Notify;

use async_imap::types::Mailbox;

use super::connect::connect_imap;
use super::failure::{FailureKind, MailError};
use super::keywords::keywords_allowed;
use super::list_status::{self, ListStatusError, ListedName};
use super::parse::{
    flag_color_of, internal_date, parse_envelope, parse_message, parse_partial_message,
    received_at_fallback, reply_flags, system_flags,
};
use super::pool::{self, Lease};
use super::qresync::{
    decide_expunge_path, drain_vanished, plan_vanished, ExpungePath, VanishedPlan,
};
use super::send::test_smtp;
use super::{
    BodyBudget, BACKFILL_MESSAGE_BATCH, IMAP_COMMAND_TIMEOUT, INITIAL_MESSAGE_BATCH,
    MAX_MESSAGE_BYTES,
};
use crate::{
    date_time::{now_utc, parse_rfc3339},
    db::{mailboxes::effective_inbox_name, parse_role, CachedMessage, Database},
    models::{
        mailbox_role_assignment, AccountRecord, AccountSetupRequest, CachePolicy, MailboxRole,
        MessageSummary, ProviderKind, SearchQuery, ServerConfig, ServerSearchResult,
        ROLE_SOURCE_NAME, ROLE_SOURCE_SPECIAL_USE,
    },
    security::redact_error,
};

/// Cumulative body bytes one sync pass may download across all folders. Each
/// item is also capped by `MAX_MESSAGE_BYTES`; the watcher runs further passes
/// while more work remains, yielding to user actions in between.
const PREFETCH_TOTAL_BYTES: u64 = MAX_MESSAGE_BYTES as u64;

/// Unrequested FETCH rows are normally flags or mailbox updates. Bound their
/// count and any body bytes before continuing to drain a requested fetch.
const MAX_UNSOLICITED_FETCH_BYTES: usize = 1024 * 1024;
const MAX_UNSOLICITED_FETCH_ROWS: usize = 256;
const PREFETCH_TOTAL_WIRE_BYTES: u64 = PREFETCH_TOTAL_BYTES + MAX_UNSOLICITED_FETCH_BYTES as u64;

#[derive(Default)]
struct UnsolicitedFetchBudget {
    rows: usize,
    bytes: usize,
}

impl UnsolicitedFetchBudget {
    fn admit(&mut self, bytes: usize) -> bool {
        let Some(rows) = self.rows.checked_add(1) else {
            return false;
        };
        let Some(total) = self.bytes.checked_add(bytes) else {
            return false;
        };
        if rows > MAX_UNSOLICITED_FETCH_ROWS || total > MAX_UNSOLICITED_FETCH_BYTES {
            return false;
        }
        self.rows = rows;
        self.bytes = total;
        true
    }
}

/// Bodies requested per prefetch command, so each round trip stays short and
/// the pass can yield to waiting user actions between batches.
const PREFETCH_BATCH: u32 = 10;

/// Messages above this size prefetch only their first bytes, unless the user
/// keeps attachments offline. The full body downloads when it is needed.
pub(crate) const PARTIAL_BODY_THRESHOLD: u64 = 1024 * 1024;

/// Bytes requested for a partial body.
pub(crate) const PARTIAL_BODY_BYTES: usize = 256 * 1024;

/// Whether a body request asks for the whole message or its first bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BodyFetch {
    Full,
    Partial,
}

pub(crate) fn body_fetch_for(size: u64, keep_attachments_offline: bool) -> BodyFetch {
    if keep_attachments_offline || size <= PARTIAL_BODY_THRESHOLD {
        BodyFetch::Full
    } else {
        BodyFetch::Partial
    }
}

/// A server that ignores the range sends the whole message, which is longer
/// than the prefix and must be handled as a full body.
pub(crate) fn response_is_partial(requested: BodyFetch, raw_len: usize) -> bool {
    requested == BodyFetch::Partial && raw_len <= PARTIAL_BODY_BYTES
}

/// Upper bound on new-mail chunks pulled in a single sync pass.
const MAX_NEW_MAIL_CHUNKS: u32 = 200;

/// Backfill batches per folder per pass before moving on to other folders.
const BACKFILL_BATCHES_PER_PASS: u32 = 4;

/// Without CONDSTORE, flag changes that do not move UNSEEN (stars) are only
/// visible to a full flag scan, so rescan at least this often.
const FLAG_SCAN_INTERVAL: TimeDuration = TimeDuration::minutes(15);

/// Without CONDSTORE, a full flag scan runs at most this often per folder.
const FULL_FLAG_SCAN_INTERVAL: TimeDuration = TimeDuration::hours(24);

/// Newest cached UIDs refreshed by an interval or unread-change flag scan.
pub(crate) const FLAG_WINDOW_UIDS: usize = 5_000;

/// How a folder without CONDSTORE refreshes flags in one pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FlagScan {
    Skip,
    /// Only the newest `FLAG_WINDOW_UIDS` cached UIDs.
    Window,
    /// Every cached UID.
    Full,
}

/// `due` means the scan interval elapsed or the unread count changed.
/// `explicit` means the user asked for Get Mail.
pub(crate) fn plan_flag_scan(
    due: bool,
    explicit: bool,
    last_full: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> FlagScan {
    if explicit {
        return FlagScan::Full;
    }
    if !due {
        return FlagScan::Skip;
    }
    let full_due = last_full.is_none_or(|last| now - last >= FULL_FLAG_SCAN_INTERVAL);
    if full_due {
        FlagScan::Full
    } else {
        FlagScan::Window
    }
}

/// The newest `limit` UIDs of an ascending list.
pub(crate) fn flag_scan_window(uids: &[u32], limit: usize) -> &[u32] {
    &uids[uids.len().saturating_sub(limit)..]
}

/// Last full flag scan per (account, folder). Memory only: a restart costs one
/// extra full scan per folder.
type FullScanMap = HashMap<(String, String), OffsetDateTime>;

static FULL_FLAG_SCANS: LazyLock<Mutex<FullScanMap>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn last_full_flag_scan(account_id: &str, folder: &str) -> Option<OffsetDateTime> {
    let scans = FULL_FLAG_SCANS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    scans
        .get(&(account_id.to_string(), folder.to_string()))
        .copied()
}

fn record_full_flag_scan(account_id: &str, folder: &str, at: OffsetDateTime) {
    let mut scans = FULL_FLAG_SCANS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    scans.insert((account_id.to_string(), folder.to_string()), at);
}

/// Hooks the account worker gives a sync pass: it lets user actions preempt
/// background work between folders and batches, and reports progress.
pub trait SyncHooks: Send {
    /// True when a user action is waiting for this account.
    fn contended(&self) -> bool;
    /// Hand the account to waiting callers, then take it back.
    fn yield_account(&mut self) -> impl Future<Output = ()> + Send;
    /// Called when the pass moves to a folder or finishes a batch.
    fn progress(&mut self, folder: &str);

    /// Get Mail: fetch new envelopes and flags only. Backfill and body
    /// downloads are left to the worker's next pass.
    fn quick(&self) -> bool {
        false
    }

    /// An explicit user Get Mail: refresh every flag on servers without
    /// CONDSTORE instead of the bounded window.
    fn explicit_refresh(&self) -> bool {
        false
    }

    /// New envelopes were cached in one folder.
    fn folder_changed(&mut self) {}
    fn validate_connection(&self, _account: &AccountRecord) -> Result<(), String> {
        Ok(())
    }

    /// Password to reconnect with after a yield. Removal and password changes
    /// run under the account lock while we yielded, so re-read the vault.
    fn current_password(&self, account_id: &str) -> Result<zeroize::Zeroizing<String>, String> {
        crate::credentials::load(account_id)
            .map_err(|_| "This account is no longer available.".to_string())
    }
}

/// Hooks for passes run without a worker (integration tests).
#[cfg(test)]
pub struct Uncontended;

#[cfg(test)]
impl SyncHooks for Uncontended {
    fn contended(&self) -> bool {
        false
    }

    async fn yield_account(&mut self) {}

    fn progress(&mut self, _folder: &str) {}
}

#[derive(Debug, Default)]
pub struct SyncOutcome {
    /// Backfill or body downloads remain; the worker should run another pass
    /// soon instead of waiting in IDLE.
    pub more_work: bool,
    /// Folders that failed this pass. Their errors are stored per folder.
    pub folder_errors: u32,
}

pub async fn probe_mail_login(
    imap: &ServerConfig,
    smtp: &ServerConfig,
    email: &str,
    secret: &str,
    xoauth2: bool,
) -> Result<(), String> {
    let mut session = super::connect::connect_imap_auth(imap, secret, xoauth2)
        .await
        .map_err(|error| format!("IMAP connection test failed: {error}"))?;
    let _ = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.logout()).await;
    super::send::test_smtp_auth(smtp, email, secret, xoauth2)
        .await
        .map_err(|error| format!("SMTP connection test failed: {error}"))?;
    Ok(())
}

pub async fn test_account(
    request: &AccountSetupRequest,
    imap: &ServerConfig,
    smtp: &ServerConfig,
    password: &str,
) -> Result<(ServerConfig, ServerConfig), String> {
    let tested_imap = test_imap_with_icloud_fallback(request, imap, password)
        .await
        .map_err(|error| format!("IMAP connection test failed: {error}"))?;
    test_smtp(smtp, &request.email, password)
        .await
        .map_err(|error| format!("SMTP connection test failed: {error}"))?;
    Ok((tested_imap, smtp.clone()))
}

async fn test_imap_with_icloud_fallback(
    request: &AccountSetupRequest,
    imap: &ServerConfig,
    password: &str,
) -> Result<ServerConfig, String> {
    match connect_imap(imap, password).await {
        Ok(mut session) => {
            let _ = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.logout()).await;
            Ok(imap.clone())
        }
        Err(first_error)
            if first_error.kind == FailureKind::SignInRejected
                && request.provider == ProviderKind::Icloud
                && !imap.username.eq_ignore_ascii_case(&request.email) =>
        {
            let mut fallback = imap.clone();
            fallback.username = request.email.trim().to_lowercase();
            match connect_imap(&fallback, password).await {
                Ok(mut session) => {
                    let _ = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, session.logout()).await;
                    Ok(fallback)
                }
                Err(_) => Err(first_error.into()),
            }
        }
        Err(error) => Err(error.into()),
    }
}

struct ListedFolder {
    name: String,
    delimiter: Option<String>,
    role: MailboxRole,
    role_source: &'static str,
    is_all_mail: bool,
    /// Junk, Trash and `\All` bodies are never prefetched: they are either
    /// unwanted or duplicate every other folder (Gmail-style All Mail).
    skip_prefetch: bool,
    /// STATUS from a LIST-STATUS reply; None means ask the server.
    prefetched: Option<Mailbox>,
}

fn folder_rank(role: &MailboxRole) -> u8 {
    match role {
        MailboxRole::Inbox => 0,
        MailboxRole::Sent => 1,
        MailboxRole::Drafts => 2,
        MailboxRole::Archive => 3,
        MailboxRole::Other => 4,
        MailboxRole::Junk => 5,
        MailboxRole::Trash => 6,
    }
}

async fn list_folders(
    lease: &mut Lease,
    provider: &ProviderKind,
) -> Result<Vec<ListedFolder>, String> {
    let list_stream = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, lease.list(None, Some("*")))
        .await
        .map_err(|_| "Mailbox discovery timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Mailbox discovery"))?;
    let names = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, list_stream.try_collect::<Vec<_>>())
        .await
        .map_err(|_| "Mailbox discovery timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Mailbox discovery"))?;
    let listed: Vec<ListedName> = names
        .iter()
        .map(|name| ListedName {
            wire_name: name.name().to_string(),
            delimiter: name.delimiter().map(ToOwned::to_owned),
            attributes: list_status::attribute_names(name.attributes()),
        })
        .collect();
    Ok(folders_from_listing(&listed, HashMap::new(), provider))
}

/// Selectable folders from LIST entries. A STATUS from the same reply is
/// attached to the folder it names. Every STATUS is consumed here, so a
/// NoSelect or unknown name's STATUS is dropped.
fn folders_from_listing(
    names: &[ListedName],
    mut statuses: HashMap<String, Mailbox>,
    provider: &ProviderKind,
) -> Vec<ListedFolder> {
    let mut folders: Vec<ListedFolder> = names
        .iter()
        .filter_map(|listed| {
            let mut folder = build_folder(listed, provider)?;
            folder.prefetched = statuses.remove(&listed.wire_name).or_else(|| {
                listed
                    .wire_name
                    .eq_ignore_ascii_case("INBOX")
                    .then(|| {
                        statuses
                            .keys()
                            .find(|k| k.eq_ignore_ascii_case("INBOX"))
                            .cloned()
                    })?
                    .and_then(|key| statuses.remove(&key))
            });
            Some(folder)
        })
        .collect();
    folders.sort_by_key(|folder| folder_rank(&folder.role));
    folders
}

/// A folder from one LIST entry, or None for NoSelect and NonExistent names.
fn build_folder(listed: &ListedName, provider: &ProviderKind) -> Option<ListedFolder> {
    let attributes = &listed.attributes;
    let has = |expected: &str| {
        attributes.iter().any(|attribute| {
            attribute
                .trim_start_matches('\\')
                .eq_ignore_ascii_case(expected)
        })
    };
    if has("NoSelect") || has("NonExistent") {
        return None;
    }
    let mailbox_name = super::utf7::decode(&listed.wire_name);
    let lower_name = mailbox_name.to_ascii_lowercase();
    let delimiter = listed.delimiter.as_deref();
    let bridge_all = *provider == ProviderKind::ProtonBridge
        && (has("All") || matches!(lower_name.as_str(), "all mail" | "allmail" | "all"));
    let bridge_label = *provider == ProviderKind::ProtonBridge
        && (lower_name == "labels"
            || delimiter
                .filter(|delimiter| !delimiter.is_empty())
                .is_some_and(|delimiter| lower_name.starts_with(&format!("labels{delimiter}"))));
    // Bridge labels and All Mail retain their hierarchy and names.
    let (role, role_source) = if bridge_all || bridge_label {
        (MailboxRole::Other, ROLE_SOURCE_NAME)
    } else {
        mailbox_role_assignment(&mailbox_name, attributes)
    };
    let is_all_mail = crate::models::is_all_mail_folder(&mailbox_name, attributes);
    let skip_prefetch =
        matches!(role, MailboxRole::Junk | MailboxRole::Trash) || is_all_mail || bridge_all;
    Some(ListedFolder {
        delimiter: listed.delimiter.clone(),
        name: mailbox_name,
        role,
        role_source,
        is_all_mail,
        skip_prefetch,
        prefetched: None,
    })
}

fn effective_condstore_modseq(condstore: bool, modseq: Option<u64>) -> Option<u64> {
    if condstore {
        modseq.filter(|&value| value > 0)
    } else {
        None
    }
}

/// STATUS items for a pass. HIGHESTMODSEQ only with CONDSTORE.
fn status_items(condstore: bool) -> &'static str {
    if condstore {
        "(MESSAGES UNSEEN UIDNEXT UIDVALIDITY HIGHESTMODSEQ)"
    } else {
        "(MESSAGES UNSEEN UIDNEXT UIDVALIDITY)"
    }
}

fn validate_sync_status(status: &mut Mailbox) -> Result<(), String> {
    let unseen = status
        .unseen
        .ok_or_else(|| "Mailbox status is incomplete.".to_string())?;
    let uid_next = status
        .uid_next
        .ok_or_else(|| "Mailbox status is incomplete.".to_string())?;
    let uid_validity = status
        .uid_validity
        .ok_or_else(|| "Mailbox status is incomplete.".to_string())?;
    if uid_next == 0 || uid_validity == 0 {
        return Err("Mailbox status is invalid.".into());
    }
    if unseen > status.exists {
        status.unseen = Some(status.exists);
    }
    Ok(())
}

/// Park the session, let waiting user actions run, then take the account and
/// a session back.
async fn yield_point<H: SyncHooks>(
    lease: Lease,
    hooks: &mut H,
    account: &AccountRecord,
    _password: &str,
) -> Result<Lease, MailError> {
    if !hooks.contended() {
        return Ok(lease);
    }
    lease.release();
    hooks.yield_account().await;
    // Never reconnect with a secret the user just deleted or replaced.
    hooks.validate_connection(account)?;
    let current = if account.summary.auth_method == "oauth" {
        crate::oauth::session_secret(account).await?
    } else {
        hooks.current_password(&account.summary.id)?
    };
    pool::checkout(account, &current).await
}

/// Per-pass download allowance shared by every folder.
struct PassBudget {
    remaining: u64,
    wire_remaining: u64,
    /// Bytes the account may still add before reaching 90% of its cap.
    cap_room: Option<u64>,
}

impl PassBudget {
    fn available(&self) -> u64 {
        self.cap_room
            .map_or(self.remaining, |room| self.remaining.min(room))
            .min(self.wire_remaining)
    }

    fn consume(&mut self, bytes: u64) {
        self.remaining = self.remaining.saturating_sub(bytes);
        if let Some(room) = self.cap_room.as_mut() {
            *room = room.saturating_sub(bytes);
        }
    }

    fn consume_wire(&mut self, bytes: u64) {
        self.wire_remaining = self.wire_remaining.saturating_sub(bytes);
    }
}

/// Which folders a pass covers. Scoped variants take names from the cache, so
/// they never reconcile the folder list or evict. `Inbox` resolves the
/// account's effective Inbox at pass time; `also` adds extra cached folders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncScope {
    All,
    Inbox { also: Vec<String> },
    Folders(Vec<String>),
}

/// One full sync pass for tests. A folder that fails is recorded and skipped;
/// only losing the connection itself fails the pass.
#[cfg(test)]
pub async fn sync_account<H: SyncHooks>(
    db: &Database,
    account: &AccountRecord,
    password: &str,
    policy: &CachePolicy,
    hooks: &mut H,
) -> Result<SyncOutcome, MailError> {
    sync_account_scoped(db, account, password, policy, SyncScope::All, hooks).await
}

/// A sync pass over `scope`. Folder-scoped passes skip LIST, folder
/// reconciliation and cache eviction; the full pass owns those.
pub async fn sync_account_scoped<H: SyncHooks>(
    db: &Database,
    account: &AccountRecord,
    password: &str,
    policy: &CachePolicy,
    scope: SyncScope,
    hooks: &mut H,
) -> Result<SyncOutcome, MailError> {
    let account_id = &account.summary.id;
    let mut lease = pool::checkout(account, password).await?;
    let folders = match &scope {
        SyncScope::All => {
            // One LIST-STATUS round trip when offered. Any refusal or bad
            // reply uses the legacy LIST plus per-folder STATUS path.
            let condstore = lease.capabilities.condstore;
            let special_use = lease.capabilities.special_use;
            let answered = if lease.capabilities.list_status {
                match list_status::fetch(&mut lease, status_items(condstore), special_use).await {
                    Ok(reply) => Some(reply),
                    Err(ListStatusError::Broken) => {
                        lease.discard();
                        lease = pool::checkout(account, password).await?;
                        None
                    }
                    Err(ListStatusError::Refused | ListStatusError::Rejected) => None,
                }
            } else {
                None
            };
            match answered {
                Some(reply) => {
                    folders_from_listing(&reply.names, reply.statuses, &account.summary.provider)
                }
                None => match list_folders(&mut lease, &account.summary.provider).await {
                    Ok(folders) => folders,
                    Err(error) => {
                        lease.discard();
                        return Err(MailError::connection(error));
                    }
                },
            }
        }
        SyncScope::Inbox { also } => folders_in_scope(db, account_id, also, true)?,
        SyncScope::Folders(names) => folders_in_scope(db, account_id, names, false)?,
    };
    let usage = db.account_cache_usage(account_id, policy.max_bytes)?;
    let mut budget = PassBudget {
        remaining: PREFETCH_TOTAL_BYTES,
        wire_remaining: PREFETCH_TOTAL_WIRE_BYTES,
        cap_room: (policy.max_bytes > 0)
            .then(|| (policy.max_bytes / 10 * 9).saturating_sub(usage.bytes)),
    };
    let mut outcome = SyncOutcome::default();
    let mut server_mailboxes = HashSet::new();
    for folder in &folders {
        server_mailboxes.insert(folder.name.clone());
        lease = yield_point(lease, hooks, account, password).await?;
        hooks.progress(&folder.name);
        match sync_folder(&mut lease, db, account, policy, folder, &mut budget, hooks).await {
            Ok((more, changed)) => {
                outcome.more_work |= more;
                if changed {
                    hooks.folder_changed();
                }
                let _ = db.set_mailbox_sync_error(account_id, &folder.name, None);
            }
            Err(_) => {
                outcome.folder_errors += 1;
                let _ = db.set_mailbox_sync_error(
                    account_id,
                    &folder.name,
                    Some("This folder could not be checked. It will be retried automatically."),
                );
                // The failed command may have left unread data on the wire;
                // never reuse that session. A reconnect failure means the
                // connection itself is gone and ends the pass.
                lease.discard();
                lease = pool::checkout(account, password).await?;
            }
        }
    }
    reconcile_scope(db, account_id, &scope, &server_mailboxes)?;
    lease.release();
    if scope == SyncScope::All {
        let db = db.clone();
        let account_id = account_id.clone();
        let policy = policy.clone();
        tokio::task::spawn_blocking(move || db.evict_account_to_policy(&account_id, &policy))
            .await
            .map_err(|_| "Local mail cleanup stopped unexpectedly.".to_string())??;
    }
    Ok(outcome)
}

/// Only a full pass saw every server folder, so only it may delete local
/// folders that the server no longer lists.
pub(crate) fn reconcile_scope(
    db: &Database,
    account_id: &str,
    scope: &SyncScope,
    server_names: &HashSet<String>,
) -> Result<(), String> {
    match scope {
        SyncScope::All => db.reconcile_mailboxes(account_id, server_names),
        SyncScope::Inbox { .. } | SyncScope::Folders(_) => Ok(()),
    }
}

/// Folders named by a scoped pass, read from the cache. Unknown names are
/// skipped: the next full pass creates them. `inbox` resolves the effective
/// Inbox name, so an assignment and a raw role never both join one pass. The
/// stored raw role and source are kept, because the upsert writes them back.
fn folders_in_scope(
    db: &Database,
    account_id: &str,
    names: &[String],
    inbox: bool,
) -> Result<Vec<ListedFolder>, String> {
    let inbox_name = inbox.then(|| effective_inbox_name(db, account_id));
    let cached = db.list_mailboxes(account_id)?;
    let raw_roles: std::collections::HashMap<String, (MailboxRole, String, bool)> = {
        let conn = db.read_conn()?;
        let mut statement = conn
            .prepare(
                "SELECT name, role, role_source, is_all_mail FROM mailboxes WHERE account_id=?1",
            )
            .map_err(|_| "Mail folders could not be read.".to_string())?;
        let rows = statement
            .query_map([account_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    parse_role(&row.get::<_, String>(1)?),
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)? != 0,
                ))
            })
            .map_err(|_| "Mail folders could not be read.".to_string())?
            .collect::<Result<Vec<(String, MailboxRole, String, bool)>, _>>()
            .map_err(|_| "Mail folders could not be read.".to_string())?;
        rows.into_iter()
            .map(|(name, role, source, all_mail)| (name, (role, source, all_mail)))
            .collect()
    };
    Ok(cached
        .into_iter()
        .filter(|folder| {
            names.contains(&folder.name) || inbox_name.as_deref() == Some(folder.name.as_str())
        })
        .map(|folder| {
            let raw = raw_roles.get(&folder.name);
            let role_source = match raw.map(|(_, source, _)| source.as_str()) {
                Some(ROLE_SOURCE_SPECIAL_USE) => ROLE_SOURCE_SPECIAL_USE,
                _ => ROLE_SOURCE_NAME,
            };
            let is_all_mail = raw.is_some_and(|(_, _, all_mail)| *all_mail);
            ListedFolder {
                skip_prefetch: matches!(folder.role, MailboxRole::Junk | MailboxRole::Trash)
                    || is_all_mail,
                name: folder.name,
                delimiter: folder.delimiter,
                role: raw.map_or(folder.role, |(role, _, _)| role.clone()),
                role_source,
                is_all_mail,
                prefetched: None,
            }
        })
        .collect())
}

async fn sync_folder<H: SyncHooks>(
    lease: &mut Lease,
    db: &Database,
    account: &AccountRecord,
    policy: &CachePolicy,
    folder: &ListedFolder,
    budget: &mut PassBudget,
    hooks: &mut H,
) -> Result<(bool, bool), String> {
    let account_id = &account.summary.id;
    let quick = hooks.quick();
    let condstore = lease.capabilities.condstore;
    let wire_name = lease.mailbox_name(&folder.name);
    let mut status = match &folder.prefetched {
        Some(status) => status.clone(),
        None => tokio::time::timeout(
            IMAP_COMMAND_TIMEOUT,
            lease.status(&wire_name, status_items(condstore)),
        )
        .await
        .map_err(|_| "Mailbox status timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Mailbox status"))?,
    };
    validate_sync_status(&mut status)?;
    let previous = match db.mailbox_id_for_name(account_id, &folder.name)? {
        Some(id) => Some(db.mailbox_sync_meta(id)?),
        None => None,
    };
    let confirm_identity = previous.as_ref().is_none_or(|meta| {
        meta.uid_validity != status.uid_validity || meta.server_total != Some(status.exists)
    });
    let selected_before_write = if confirm_identity {
        Some(
            tokio::time::timeout(IMAP_COMMAND_TIMEOUT, lease.examine(&wire_name))
                .await
                .map_err(|_| "Mailbox sync timed out.".to_string())?
                .map_err(|error| redact_error(&error, "Mailbox sync"))?,
        )
    } else {
        None
    };
    if let Some(selected) = &selected_before_write {
        if selected.uid_validity != status.uid_validity
            || (status.exists == 0 && selected.exists != 0)
        {
            return Err("Mailbox changed during sync.".into());
        }
    }
    let mailbox_id = db.prepare_mailbox_for_sync(
        account_id,
        &folder.name,
        &folder.role,
        folder.role_source,
        status.uid_validity,
    )?;
    db.set_mailbox_listing(mailbox_id, folder.delimiter.as_deref())?;
    db.set_mailbox_all_mail(mailbox_id, folder.is_all_mail)?;
    let purged = previous.as_ref().is_some_and(|meta| {
        meta.uid_validity.is_some() && meta.uid_validity != status.uid_validity
    });
    let meta = db.mailbox_sync_meta(mailbox_id)?;
    let cutoff = policy.cutoff();
    let backfill_active = meta.backfill_state == "active"
        || (meta.backfill_state == "cutoff" && policy.mode == "full");
    let flag_interval_due = previous
        .as_ref()
        .is_none_or(|meta| meta.server_unread != status.unseen)
        || meta
            .last_flag_scan_at
            .as_deref()
            .and_then(|value| parse_rfc3339(value).ok())
            .is_none_or(|last| {
                last.checked_to_offset(UtcOffset::UTC)
                    .is_none_or(|last| now_utc() - last > FLAG_SCAN_INTERVAL)
            });
    let modseq_before_fetch = effective_condstore_modseq(condstore, status.highest_modseq);
    let folder_condstore = modseq_before_fetch.is_some();
    let meta_modseq = effective_condstore_modseq(condstore, meta.highest_modseq);
    let flag_scan = if folder_condstore {
        FlagScan::Skip
    } else {
        plan_flag_scan(
            flag_interval_due,
            hooks.explicit_refresh(),
            last_full_flag_scan(account_id, &folder.name),
            now_utc(),
        )
    };
    let unchanged = !purged
        && previous.as_ref().is_some_and(|meta| {
            meta.uid_next == status.uid_next
                && meta.server_total == Some(status.exists)
                && meta.server_unread == status.unseen
                && (!folder_condstore
                    || effective_condstore_modseq(condstore, meta.highest_modseq)
                        == modseq_before_fetch)
        });
    let wants_prefetch = !folder.skip_prefetch
        && budget.available() > 0
        && !db
            .prefetch_candidates(mailbox_id, policy, 1, u64::MAX, MAX_MESSAGE_BYTES as u64)?
            .is_empty();
    // Work a quick pass leaves for the worker.
    let deferred = quick && (backfill_active || wants_prefetch);
    if unchanged && flag_scan == FlagScan::Skip && (quick || (!backfill_active && !wants_prefetch))
    {
        db.update_mailbox_status(
            mailbox_id,
            status.uid_validity,
            status.uid_next,
            status.unseen,
            status.exists,
        )?;
        return Ok((deferred, false));
    }
    if status.exists == 0 {
        let changed = previous
            .as_ref()
            .is_some_and(|meta| meta.server_total.is_some_and(|total| total > 0));
        reconcile_empty_mailbox(db, mailbox_id)?;
        db.update_mailbox_status(
            mailbox_id,
            status.uid_validity,
            status.uid_next,
            status.unseen,
            0,
        )?;
        db.set_highest_modseq(mailbox_id, modseq_before_fetch)?;
        db.finish_sync_repair(mailbox_id)?;
        return Ok((false, changed));
    }
    let selected = match selected_before_write {
        Some(selected) => selected,
        None => tokio::time::timeout(IMAP_COMMAND_TIMEOUT, lease.examine(&wire_name))
            .await
            .map_err(|_| "Mailbox sync timed out.".to_string())?
            .map_err(|error| redact_error(&error, "Mailbox sync"))?,
    };
    if selected.uid_validity != status.uid_validity {
        return Err("Mailbox changed during sync.".into());
    }
    db.set_mailbox_allows_keywords(mailbox_id, keywords_allowed(&selected.permanent_flags))?;
    let Some(uid_validity) = selected.uid_validity else {
        return Err("Mailbox identity is unavailable.".into());
    };
    let record_arrivals = db.mailbox_effective_role(account_id, &folder.name)? == "inbox";
    let repair_floor = db.sync_repair_uid_next(mailbox_id)?;
    let previously_empty = !purged
        && previous.as_ref().is_some_and(|meta| {
            meta.uid_validity == status.uid_validity && meta.server_total == Some(0)
        });

    let max_uid = db.synced_max_uid(mailbox_id)?;
    let mut new_fetched = 0u32;
    let mut catch_up_incomplete = false;
    if max_uid == 0 && repair_floor.is_none() && !previously_empty {
        let start = selected
            .exists
            .saturating_sub(INITIAL_MESSAGE_BATCH.saturating_sub(1))
            .max(1);
        let fetched = cache_envelopes(
            lease,
            db,
            account_id,
            mailbox_id,
            EnvelopeRange::Sequence(start, selected.exists),
            cutoff.as_ref(),
            None,
        )
        .await?;
        db.advance_synced_max_uid(mailbox_id, fetched.max_uid)?;
        new_fetched = fetched.count;
        let state = if start == 1 {
            "complete"
        } else if fetched.older_than_cutoff && policy.mode == "recent" {
            "cutoff"
        } else {
            "active"
        };
        db.set_backfill(mailbox_id, db.min_uid(mailbox_id)?, state)?;
    } else if status
        .uid_next
        .is_none_or(|next| next > max_uid.saturating_add(1))
    {
        // List the UIDs that exist, so a wide gap costs nothing.
        let found = tokio::time::timeout(
            IMAP_COMMAND_TIMEOUT,
            lease.uid_search(format!("UID {}:*", max_uid.saturating_add(1))),
        )
        .await
        .map_err(|_| "Message list download timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Message list download"))?
        .into_iter()
        .collect::<Vec<_>>();
        let (chunks, capped) = plan_new_uid_chunks(
            &found,
            max_uid,
            INITIAL_MESSAGE_BATCH as usize,
            MAX_NEW_MAIL_CHUNKS as usize,
        );
        catch_up_incomplete = capped;
        for (index, chunk) in chunks.iter().enumerate() {
            // Let user actions run; the next pass resumes from synced_max_uid.
            if index > 0 && hooks.contended() {
                catch_up_incomplete = true;
                break;
            }
            let fetched = cache_envelopes(
                lease,
                db,
                account_id,
                mailbox_id,
                EnvelopeRange::UidSet(super::folders::uid_set(chunk)?),
                cutoff.as_ref(),
                record_arrivals.then_some(repair_floor.unwrap_or(0)),
            )
            .await?;
            let chunk_high = chunk
                .iter()
                .copied()
                .max()
                .unwrap_or(0)
                .max(fetched.max_uid);
            db.advance_synced_max_uid(mailbox_id, chunk_high)?;
            new_fetched = new_fetched.saturating_add(fetched.count);
        }
    }
    if catch_up_incomplete {
        // Without this the next pass sees an unchanged UIDNEXT and skips the gap.
        db.forget_uid_next(mailbox_id)?;
    }
    // This pass's envelopes are stored; land snoozes moved in from elsewhere.
    db.apply_pending_snooze_transfers(account_id, mailbox_id)?;

    let expunge_suspected = !purged
        && previous.as_ref().is_some_and(|meta| {
            meta.server_total
                .is_some_and(|total| status.exists < total.saturating_add(new_fetched))
        });
    if folder_condstore && !purged && meta_modseq.is_some() {
        let known = meta_modseq.unwrap_or_default();
        let mut vanished = None;
        if modseq_before_fetch != Some(known) {
            if let Some(low) = db.min_uid(mailbox_id)? {
                vanished = sync_changed_flags(lease, db, mailbox_id, low, known).await?;
            }
        }
        if should_reconcile_expunges(
            folder_condstore,
            purged,
            meta_modseq,
            vanished.as_ref(),
            expunge_suspected,
        ) {
            reconcile_expunges(lease, db, mailbox_id).await?;
        }
        db.set_highest_modseq(mailbox_id, modseq_before_fetch)?;
    } else if folder_condstore {
        full_flag_scan(
            lease,
            db,
            account_id,
            &folder.name,
            mailbox_id,
            FlagScan::Full,
        )
        .await?;
        if should_reconcile_expunges(
            folder_condstore,
            purged,
            meta_modseq,
            None,
            expunge_suspected,
        ) {
            reconcile_expunges(lease, db, mailbox_id).await?;
        }
        db.set_highest_modseq(mailbox_id, modseq_before_fetch)?;
    } else if flag_scan != FlagScan::Skip || expunge_suspected {
        // Only a full scan can find an expunge anywhere in the folder.
        let scope = if expunge_suspected {
            FlagScan::Full
        } else {
            flag_scan
        };
        full_flag_scan(lease, db, account_id, &folder.name, mailbox_id, scope).await?;
        if should_reconcile_expunges(
            folder_condstore,
            purged,
            meta_modseq,
            None,
            expunge_suspected,
        ) {
            reconcile_expunges(lease, db, mailbox_id).await?;
        }
        db.set_highest_modseq(mailbox_id, None)?;
    }
    let committed_uid_next = if catch_up_incomplete {
        None
    } else {
        status.uid_next
    };
    db.update_mailbox_status(
        mailbox_id,
        Some(uid_validity),
        committed_uid_next,
        status.unseen,
        status.exists,
    )?;
    if !catch_up_incomplete {
        db.finish_sync_repair(mailbox_id)?;
    }

    let changed = new_fetched > 0 || !unchanged;
    if quick {
        return Ok((
            deferred || catch_up_incomplete || (new_fetched > 0 && !folder.skip_prefetch),
            changed,
        ));
    }
    let mut more_work = catch_up_incomplete;
    if backfill_active {
        let mut state = "active";
        for _ in 0..BACKFILL_BATCHES_PER_PASS {
            if hooks.contended() {
                break;
            }
            let step = backfill_batch(lease, db, account_id, mailbox_id, cutoff.as_ref()).await?;
            state = match step {
                BackfillStep::Complete => "complete",
                BackfillStep::ReachedCutoff if policy.mode == "recent" => "cutoff",
                _ => "active",
            };
            db.set_backfill(mailbox_id, db.min_uid(mailbox_id)?, state)?;
            if state != "active" {
                break;
            }
        }
        more_work |= state == "active";
    }

    if !folder.skip_prefetch {
        more_work |=
            prefetch_bodies(lease, db, mailbox_id, uid_validity, policy, budget, hooks).await?;
    }
    Ok((more_work, changed))
}

enum EnvelopeRange {
    Uid(u32, u32),
    UidOpen(u32),
    UidSet(String),
    Sequence(u32, u32),
}

/// New UIDs above `max_uid`, oldest first, in fetch chunks. True when the
/// per-pass chunk cap left some for the next pass.
pub(crate) fn plan_new_uid_chunks(
    found: &[u32],
    max_uid: u32,
    batch: usize,
    max_chunks: usize,
) -> (Vec<Vec<u32>>, bool) {
    let mut uids: Vec<u32> = found.iter().copied().filter(|uid| *uid > max_uid).collect();
    uids.sort_unstable();
    uids.dedup();
    let batch = batch.max(1);
    let chunks: Vec<Vec<u32>> = uids
        .chunks(batch)
        .take(max_chunks)
        .map(<[u32]>::to_vec)
        .collect();
    let capped = uids.len() > batch.saturating_mul(max_chunks);
    (chunks, capped)
}

struct EnvelopeBatch {
    count: u32,
    max_uid: u32,
    older_than_cutoff: bool,
}

/// No BODYSTRUCTURE: one hostile, deeply nested message would make the whole
/// batch unparseable and stall the folder. The attachment hint comes from the
/// top-level Content-Type instead.
const ENVELOPE_QUERY_PREFIX: &str =
    "(UID FLAGS RFC822.SIZE INTERNALDATE ENVELOPE BODY.PEEK[HEADER.FIELDS (MESSAGE-ID IN-REPLY-TO REFERENCES CONTENT-TYPE IMPORTANCE X-PRIORITY X-MSMAIL-PRIORITY PRIORITY DISPOSITION-NOTIFICATION-TO)]";

/// Fetch one chunk of envelopes and store it in a single transaction.
async fn cache_envelopes(
    lease: &mut Lease,
    db: &Database,
    account_id: &str,
    mailbox_id: i64,
    range: EnvelopeRange,
    cutoff: Option<&OffsetDateTime>,
    arrival_floor: Option<u32>,
) -> Result<EnvelopeBatch, String> {
    let query = format!("{ENVELOPE_QUERY_PREFIX}<0.{}>)", MAX_MESSAGE_BYTES + 1);
    let mut fetched = match range {
        EnvelopeRange::Uid(start, end) => tokio::time::timeout(
            IMAP_COMMAND_TIMEOUT,
            lease.uid_fetch(format!("{start}:{end}"), &query),
        )
        .await
        .map(|result| result.map(futures_util::future::Either::Left)),
        EnvelopeRange::UidOpen(start) => tokio::time::timeout(
            IMAP_COMMAND_TIMEOUT,
            lease.uid_fetch(format!("{start}:*"), &query),
        )
        .await
        .map(|result| result.map(futures_util::future::Either::Left)),
        EnvelopeRange::UidSet(set) => {
            tokio::time::timeout(IMAP_COMMAND_TIMEOUT, lease.uid_fetch(set, &query))
                .await
                .map(|result| result.map(futures_util::future::Either::Left))
        }
        EnvelopeRange::Sequence(start, end) => tokio::time::timeout(
            IMAP_COMMAND_TIMEOUT,
            lease.fetch(format!("{start}:{end}"), &query),
        )
        .await
        .map(|result| result.map(futures_util::future::Either::Right)),
    }
    .map_err(|_| "Message list download timed out.".to_string())?
    .map_err(|error| redact_error(&error, "Message list download"))?;
    let mut parsed_rows = Vec::new();
    let mut colors: Vec<(u32, u8)> = Vec::new();
    let mut age_marks: Vec<(u32, bool)> = Vec::new();
    loop {
        let next = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, fetched.try_next())
            .await
            .map_err(|_| "Message list download timed out.".to_string())?
            .map_err(|error| redact_error(&error, "Message list download"))?;
        let Some(item) = next else {
            break;
        };
        let (seen, flagged) = system_flags(&item);
        let Ok(mut parsed) = parse_envelope(&item, seen, flagged) else {
            continue;
        };
        (parsed.is_answered, parsed.is_forwarded) = reply_flags(&item);
        colors.push((parsed.uid, flag_color_of(&item)));
        let is_old = cutoff.is_some_and(|cutoff| {
            item.internal_date()
                .map(|date| date < *cutoff)
                .unwrap_or_else(|| {
                    parse_rfc3339(&parsed.received_at)
                        .ok()
                        .and_then(|received| received.checked_to_offset(UtcOffset::UTC))
                        .is_some_and(|received| received < *cutoff)
                })
        });
        age_marks.push((parsed.uid, is_old));
        parsed_rows.push(parsed);
    }
    drop(fetched);
    let threaded = parsed_rows
        .iter()
        .map(|parsed| {
            parsed
                .message_id
                .clone()
                .unwrap_or_else(|| crate::db::synthetic_thread_id(mailbox_id, parsed.uid))
        })
        .collect::<Vec<_>>();
    let count = parsed_rows.len() as u32;
    let max_uid = parsed_rows.iter().map(|p| p.uid).max().unwrap_or(0);
    let writer = db.clone();
    let owner = account_id.to_string();
    tokio::task::spawn_blocking(move || {
        match arrival_floor {
            Some(0) => writer.upsert_arrival_envelopes(&owner, mailbox_id, &parsed_rows)?,
            Some(floor) => {
                writer.upsert_search_arrival_envelopes(&owner, mailbox_id, &parsed_rows, floor)?
            }
            None => writer.upsert_envelopes(&owner, mailbox_id, &parsed_rows)?,
        }
        writer.reconcile_flag_colors(mailbox_id, &colors)?;
        let _ = writer.repair_thread_roots(&owner, &threaded);
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| "Saving the message list stopped unexpectedly.".to_string())??;
    Ok(EnvelopeBatch {
        count,
        max_uid,
        older_than_cutoff: crossed_cutoff(age_marks),
    })
}

/// A batch crossed the Recent cutoff when its three lowest UIDs are all older
/// than the cutoff; a single misdated message does not end backfill.
fn crossed_cutoff(mut age_marks: Vec<(u32, bool)>) -> bool {
    age_marks.sort_unstable_by_key(|(uid, _)| *uid);
    let mut consecutive_old = 0u32;
    for (_, is_old) in age_marks {
        if !is_old {
            break;
        }
        consecutive_old += 1;
        if consecutive_old >= 3 {
            return true;
        }
    }
    false
}

enum BackfillStep {
    Continue,
    ReachedCutoff,
    Complete,
}

/// Fetch the batch of envelopes directly below the oldest cached message.
/// Sequence numbers make the step independent of UID gaps, so a mailbox whose
/// UIDs start in the millions still backfills in `BACKFILL_MESSAGE_BATCH`
/// messages per round trip.
async fn backfill_batch(
    lease: &mut Lease,
    db: &Database,
    account_id: &str,
    mailbox_id: i64,
    cutoff: Option<&OffsetDateTime>,
) -> Result<BackfillStep, String> {
    let Some(oldest) = db.min_uid(mailbox_id)? else {
        return Ok(BackfillStep::Complete);
    };
    if oldest <= 1 {
        return Ok(BackfillStep::Complete);
    }
    let rows = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
        lease
            .uid_fetch(oldest.to_string(), "(UID)")
            .await?
            .try_collect::<Vec<_>>()
            .await
    })
    .await
    .map_err(|_| "Older mail download timed out.".to_string())?
    .map_err(|error| redact_error(&error, "Older mail download"))?;
    let sequence = rows
        .iter()
        .find(|row| row.uid == Some(oldest))
        .map(|row| row.message);
    let batch = match sequence {
        Some(sequence) if sequence <= 1 => return Ok(BackfillStep::Complete),
        Some(sequence) => {
            let start = sequence.saturating_sub(BACKFILL_MESSAGE_BATCH).max(1);
            let batch = cache_envelopes(
                lease,
                db,
                account_id,
                mailbox_id,
                EnvelopeRange::Sequence(start, sequence - 1),
                cutoff,
                None,
            )
            .await?;
            if start == 1 {
                return Ok(BackfillStep::Complete);
            }
            batch
        }
        None => {
            // The oldest cached message was expunged; find what is below it.
            let mut below = tokio::time::timeout(
                IMAP_COMMAND_TIMEOUT,
                lease.uid_search(format!("UID 1:{}", oldest - 1)),
            )
            .await
            .map_err(|_| "Older mail download timed out.".to_string())?
            .map_err(|error| redact_error(&error, "Older mail download"))?
            .into_iter()
            .collect::<Vec<_>>();
            if below.is_empty() {
                return Ok(BackfillStep::Complete);
            }
            below.sort_unstable();
            let start = below[below.len().saturating_sub(BACKFILL_MESSAGE_BATCH as usize)];
            cache_envelopes(
                lease,
                db,
                account_id,
                mailbox_id,
                EnvelopeRange::Uid(start, oldest - 1),
                cutoff,
                None,
            )
            .await?
        }
    };
    Ok(if batch.older_than_cutoff {
        BackfillStep::ReachedCutoff
    } else {
        BackfillStep::Continue
    })
}

/// (uid, first flag, second flag) for `reconcile_flags` and `reconcile_reply_flags`.
type FlagRow = (u32, bool, bool);

/// Seen/flagged rows and answered/forwarded rows for one UID FLAGS batch.
fn flag_rows(rows: &[async_imap::types::Fetch]) -> (Vec<FlagRow>, Vec<FlagRow>) {
    let changed = rows
        .iter()
        .filter_map(|item| {
            let (seen, flagged) = system_flags(item);
            item.uid.map(|uid| (uid, seen, flagged))
        })
        .collect::<Vec<_>>();
    let replies = rows
        .iter()
        .filter_map(|item| {
            let (answered, forwarded) = reply_flags(item);
            item.uid.map(|uid| (uid, answered, forwarded))
        })
        .collect::<Vec<_>>();
    (changed, replies)
}

/// Flag color per UID for one UID FLAGS batch.
fn flag_colors(rows: &[async_imap::types::Fetch]) -> Vec<(u32, u8)> {
    rows.iter()
        .filter_map(|item| item.uid.map(|uid| (uid, flag_color_of(item))))
        .collect()
}

/// Fetch flag changes since `since`. With QRESYNC, the same command reports
/// expunged UIDs (VANISHED) and they are applied here; the returned plan tells
/// the caller whether `reconcile_expunges` can be skipped.
async fn sync_changed_flags(
    lease: &mut Lease,
    db: &Database,
    mailbox_id: i64,
    low: u32,
    since: u64,
) -> Result<Option<VanishedPlan>, String> {
    let qresync = lease.capabilities.qresync;
    let modifier = if qresync {
        format!("(CHANGEDSINCE {since} VANISHED)")
    } else {
        format!("(CHANGEDSINCE {since})")
    };
    if qresync {
        // Stale lines from earlier commands must not read as this fetch's.
        drain_vanished(lease);
    }
    let rows = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
        lease
            .uid_fetch(format!("{low}:*"), format!("(UID FLAGS) {modifier}"))
            .await?
            .try_collect::<Vec<_>>()
            .await
    })
    .await
    .map_err(|_| "Flag sync timed out.".to_string())?
    .map_err(|error| redact_error(&error, "Flag sync"))?;
    let plan = qresync.then(|| {
        let (ranges, drained) = drain_vanished(lease);
        plan_vanished(&ranges, drained)
    });
    let (changed, replies) = flag_rows(&rows);
    let colors = flag_colors(&rows);
    db.reconcile_flag_batch(mailbox_id, &changed, &replies, &colors, &[])?;
    if let Some(VanishedPlan::Apply(uids)) = &plan {
        db.apply_vanished(mailbox_id, uids)?;
    }
    Ok(plan)
}

/// Refresh flags for cached UIDs (all, or the newest window) and drop rows the
/// server no longer has within the scanned UIDs.
async fn full_flag_scan(
    lease: &mut Lease,
    db: &Database,
    account_id: &str,
    folder: &str,
    mailbox_id: i64,
    scope: FlagScan,
) -> Result<(), String> {
    let cached = db.cached_uids(mailbox_id)?;
    let uids = match scope {
        FlagScan::Window => flag_scan_window(&cached, FLAG_WINDOW_UIDS),
        _ => &cached[..],
    };
    for chunk in uids.chunks(250) {
        let Ok(set) = crate::mail::folders::uid_set(chunk) else {
            continue;
        };
        let rows = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
            lease
                .uid_fetch(set, "(UID FLAGS)")
                .await?
                .try_collect::<Vec<_>>()
                .await
        })
        .await
        .map_err(|_| "Flag sync timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Flag sync"))?;
        let (seen, replies) = flag_rows(&rows);
        let colors = flag_colors(&rows);
        db.reconcile_flag_batch(mailbox_id, &seen, &replies, &colors, chunk)?;
    }
    db.mark_flag_scan(mailbox_id)?;
    if scope == FlagScan::Full {
        record_full_flag_scan(account_id, folder, now_utc());
    }
    Ok(())
}

/// Remove cached rows that were expunged on the server, using the server's
/// UID list for the cached range rather than trusting message counts alone.
async fn reconcile_expunges(
    lease: &mut Lease,
    db: &Database,
    mailbox_id: i64,
) -> Result<(), String> {
    let (Some(low), high) = (db.min_uid(mailbox_id)?, db.max_uid(mailbox_id)?) else {
        return Ok(());
    };
    let server = tokio::time::timeout(
        IMAP_COMMAND_TIMEOUT,
        lease.uid_search(format!("UID {low}:{high}")),
    )
    .await
    .map_err(|_| "Mailbox check timed out.".to_string())?
    .map_err(|error| redact_error(&error, "Mailbox check"))?;
    db.reconcile_expunged(mailbox_id, low, high, &server)?;
    Ok(())
}

/// Use VANISHED only when its plan is complete. Otherwise reconcile against
/// UID SEARCH when the server count suggests cached rows may have disappeared.
pub(super) fn should_reconcile_expunges(
    folder_condstore: bool,
    purged: bool,
    meta_modseq: Option<u64>,
    vanished: Option<&VanishedPlan>,
    expunge_suspected: bool,
) -> bool {
    if purged {
        return false;
    }
    if folder_condstore && meta_modseq.is_some() {
        decide_expunge_path(vanished, expunge_suspected) == ExpungePath::Reconcile
    } else {
        expunge_suspected
    }
}

/// Download bodies for the next candidates in this folder. Returns whether
/// candidates remain after this pass.
async fn prefetch_bodies<H: SyncHooks>(
    lease: &mut Lease,
    db: &Database,
    mailbox_id: i64,
    uid_validity: u32,
    policy: &CachePolicy,
    budget: &mut PassBudget,
    hooks: &mut H,
) -> Result<bool, String> {
    loop {
        if hooks.contended() {
            return Ok(true);
        }
        let available = budget.available();
        if available == 0 {
            return Ok(!db
                .prefetch_candidates(mailbox_id, policy, 1, u64::MAX, MAX_MESSAGE_BYTES as u64)?
                .is_empty());
        }
        let candidates = db.prefetch_candidate_rows(
            mailbox_id,
            policy,
            PREFETCH_BATCH,
            available,
            MAX_MESSAGE_BYTES as u64,
        )?;
        if candidates.is_empty() {
            return Ok(false);
        }
        let fetched = download_body_batch(lease, db, mailbox_id, uid_validity, &candidates).await?;
        budget.consume(fetched.consumed.max(1));
        budget.consume_wire(fetched.response_bytes);
    }
}

/// Parse on the blocking pool so a hostile MIME body cannot stall a runtime
/// worker while the account lock is held.
async fn parse_full_off_runtime(
    uid: u32,
    raw: &[u8],
    seen: bool,
    flagged: bool,
    fallback: Option<String>,
) -> Result<CachedMessage, MailError> {
    let raw = raw.to_vec();
    // A panic in the parser is Unreadable: the message stays quarantined.
    tokio::task::spawn_blocking(move || {
        parse_message(uid, &raw, seen, flagged, fallback.as_deref())
    })
    .await
    .map_err(|_| MailError::new(FailureKind::Unreadable, "Message parsing was interrupted."))?
    .map_err(MailError::from)
}

/// Like `parse_full_off_runtime` for a prefix. `None` means the prefix cannot
/// stand alone and the whole message must be fetched.
async fn parse_partial_off_runtime(
    uid: u32,
    raw: &[u8],
    declared_size: u64,
    seen: bool,
    flagged: bool,
    fallback: Option<String>,
) -> Result<Option<CachedMessage>, MailError> {
    let raw = raw.to_vec();
    tokio::task::spawn_blocking(move || {
        parse_partial_message(uid, &raw, declared_size, seen, flagged, fallback.as_deref())
    })
    .await
    .map_err(|_| MailError::new(FailureKind::Unreadable, "Message parsing was interrupted."))?
    .map_err(MailError::from)
}

/// What to do with `parse_pending` after one parser phase finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParseSettleAction {
    EndAttempt,
    LeaveOpen,
    Quarantine,
}

/// Prefix parse outcomes: a rejected prefix continues in the following full fetch.
pub(crate) fn prefix_parse_action<T>(result: &Result<Option<T>, MailError>) -> ParseSettleAction {
    match result {
        Ok(Some(_)) => ParseSettleAction::EndAttempt,
        Ok(None) => ParseSettleAction::LeaveOpen,
        Err(error) if error.kind == FailureKind::Unreadable => ParseSettleAction::Quarantine,
        Err(_) => ParseSettleAction::EndAttempt,
    }
}

pub(crate) fn apply_parse_settle_action(
    db: &Database,
    mailbox_id: i64,
    uid: u32,
    action: ParseSettleAction,
) -> Result<(), MailError> {
    match action {
        ParseSettleAction::LeaveOpen => Ok(()),
        ParseSettleAction::EndAttempt => db
            .end_parse(mailbox_id, uid)
            .map_err(MailError::local_storage),
        ParseSettleAction::Quarantine => db
            .quarantine_parse(mailbox_id, uid)
            .map_err(MailError::local_storage),
    }
}

pub(crate) fn full_parse_action<T>(result: &Result<T, MailError>) -> ParseSettleAction {
    match result {
        Err(error) if error.kind == FailureKind::Unreadable => ParseSettleAction::Quarantine,
        _ => ParseSettleAction::EndAttempt,
    }
}

/// Finish a parse attempt that already called `begin_parse` (prefix continuation).
pub(crate) async fn finish_open_parse<T>(
    db: &Database,
    mailbox_id: i64,
    uid: u32,
    parse: impl Future<Output = Result<T, MailError>>,
) -> Result<T, MailError> {
    let parsed = parse.await;
    apply_parse_settle_action(db, mailbox_id, uid, full_parse_action(&parsed))?;
    parsed
}

/// Runs one parse under the quarantine count. The attempt is counted before
/// the parser starts, so an attempt that never returns still counts.
pub(crate) async fn guard_parse<T>(
    db: &Database,
    mailbox_id: i64,
    uid: u32,
    parse: impl Future<Output = Result<T, MailError>>,
) -> Result<T, MailError> {
    db.begin_parse(mailbox_id, uid)
        .map_err(MailError::local_storage)?;
    let parsed = parse.await;
    apply_parse_settle_action(db, mailbox_id, uid, full_parse_action(&parsed))?;
    parsed
}

pub(crate) fn resolve_idle_outcome(
    response: &async_imap::extensions::idle::IdleResponse,
    mailbox_changed: bool,
) -> IdleOutcome {
    use async_imap::extensions::idle::IdleResponse;
    match response {
        IdleResponse::NewData(_) => IdleOutcome::Changed,
        IdleResponse::Timeout if mailbox_changed => IdleOutcome::Changed,
        IdleResponse::Timeout => IdleOutcome::Timeout,
        IdleResponse::ManualInterrupt if mailbox_changed => IdleOutcome::Changed,
        IdleResponse::ManualInterrupt => IdleOutcome::Interrupted,
    }
}

fn reconcile_empty_mailbox(db: &Database, mailbox_id: i64) -> Result<(), String> {
    db.reconcile_expunged(mailbox_id, 0, u32::MAX, &HashSet::new())?;
    db.set_backfill(mailbox_id, None, "complete")?;
    Ok(())
}

#[derive(Default)]
struct BatchState {
    budget: BodyBudget,
    delivered: HashSet<u32>,
    repair_ids: Vec<String>,
    consumed: u64,
    response_bytes: u64,
    response_rows: usize,
    max_response_rows: usize,
}

struct BodyBatchResult {
    consumed: u64,
    response_bytes: u64,
}

/// Candidate rows for one prefetch batch, keyed by UID.
struct BatchRow {
    received_at: String,
    size: u64,
}

async fn download_body_batch(
    lease: &mut Lease,
    db: &Database,
    mailbox_id: i64,
    uid_validity: u32,
    candidates: &[(u32, String, u64)],
) -> Result<BodyBatchResult, String> {
    let keep_offline = db.keep_attachments_offline();
    let rows: HashMap<u32, BatchRow> = candidates
        .iter()
        .map(|(uid, received_at, size)| {
            (
                *uid,
                BatchRow {
                    received_at: received_at.clone(),
                    size: *size,
                },
            )
        })
        .collect();
    let (partial, full): (Vec<u32>, Vec<u32>) =
        candidates.iter().map(|(uid, _, _)| *uid).partition(|uid| {
            let size = rows.get(uid).map_or(0, |row| row.size);
            body_fetch_for(size, keep_offline) == BodyFetch::Partial
        });
    let mut state = BatchState {
        max_response_rows: candidates
            .len()
            .saturating_mul(2)
            .saturating_add(MAX_UNSOLICITED_FETCH_ROWS),
        ..BatchState::default()
    };
    let mut whole = full;
    let mut continuing_parse = HashSet::new();
    if !partial.is_empty() {
        // A rejected prefix is fetched whole in the same batch.
        match fetch_body_group(
            lease,
            db,
            mailbox_id,
            uid_validity,
            &partial,
            BodyFetch::Partial,
            &rows,
            &mut state,
            &mut continuing_parse,
        )
        .await
        {
            Ok(rejected) => whole.extend(rejected),
            Err(error) => {
                let _ = settle_abandoned_continuing_parses(db, mailbox_id, &mut continuing_parse);
                return Err(error);
            }
        }
    }
    if !whole.is_empty() {
        if let Err(error) = fetch_body_group(
            lease,
            db,
            mailbox_id,
            uid_validity,
            &whole,
            BodyFetch::Full,
            &rows,
            &mut state,
            &mut continuing_parse,
        )
        .await
        {
            let _ = settle_abandoned_continuing_parses(db, mailbox_id, &mut continuing_parse);
            return Err(error);
        }
    }
    settle_abandoned_continuing_parses(db, mailbox_id, &mut continuing_parse)?;
    if !state.repair_ids.is_empty() {
        let _ = db.repair_thread_roots_batch(&parsed_account(db, mailbox_id)?, &state.repair_ids);
    }
    for (uid, _, _) in candidates {
        if !state.delivered.contains(uid) {
            db.record_prefetch_failure(mailbox_id, *uid)?;
        }
    }
    Ok(BodyBatchResult {
        consumed: state.consumed,
        response_bytes: state.response_bytes,
    })
}

fn settle_abandoned_continuing_parses(
    db: &Database,
    mailbox_id: i64,
    continuing_parse: &mut HashSet<u32>,
) -> Result<(), String> {
    for uid in continuing_parse.drain() {
        db.end_parse(mailbox_id, uid)?;
    }
    Ok(())
}

/// Fetch and store one group of bodies. Returns the UIDs whose prefix was
/// rejected, which the caller must fetch whole.
#[allow(clippy::too_many_arguments)]
async fn fetch_body_group(
    lease: &mut Lease,
    db: &Database,
    mailbox_id: i64,
    uid_validity: u32,
    uids: &[u32],
    fetch: BodyFetch,
    rows: &HashMap<u32, BatchRow>,
    state: &mut BatchState,
    continuing_parse: &mut HashSet<u32>,
) -> Result<Vec<u32>, String> {
    let range = uids
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let body_query = body_fetch_query_for("UID FLAGS RFC822.SIZE INTERNALDATE", fetch);
    let mut fetched =
        tokio::time::timeout(IMAP_COMMAND_TIMEOUT, lease.uid_fetch(range, body_query))
            .await
            .map_err(|_| "Message prefetch timed out.".to_string())?
            .map_err(|error| redact_error(&error, "Message prefetch"))?;
    let mut rejected = Vec::new();
    loop {
        let next = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, fetched.try_next())
            .await
            .map_err(|_| "Message prefetch timed out.".to_string())?
            .map_err(|error| redact_error(&error, "Message prefetch"))?;
        let Some(item) = next else {
            break;
        };
        state.response_rows = state.response_rows.saturating_add(1);
        if state.response_rows > state.max_response_rows {
            return Err("Message prefetch returned too many response rows.".into());
        }
        let uid = item.uid;
        let raw = item.body();
        let expected_uid = uid.is_some_and(|uid| rows.contains_key(&uid));
        let row_bytes = raw.map_or(0, |bytes| bytes.len());
        let row_limit = if expected_uid {
            MAX_MESSAGE_BYTES
        } else {
            MAX_UNSOLICITED_FETCH_BYTES
        };
        if row_bytes > row_limit {
            return Err("Message prefetch exceeded its response limit.".into());
        }
        state.response_bytes = state
            .response_bytes
            .checked_add(row_bytes as u64)
            .filter(|total| *total <= PREFETCH_TOTAL_WIRE_BYTES)
            .ok_or_else(|| "Message prefetch exceeded its response limit.".to_string())?;
        if !expected_uid {
            continue;
        }
        let Some((uid, raw)) = uid.zip(raw) else {
            continue;
        };
        // The delivered length decides, never the declared RFC822.SIZE.
        // Over-budget data stops this command and its session is discarded.
        if !state
            .budget
            .admit(raw.len(), MAX_MESSAGE_BYTES, PREFETCH_TOTAL_BYTES as usize)
        {
            return Err("Message prefetch exceeded its body limit.".into());
        }
        let partial = response_is_partial(fetch, raw.len());
        let (seen, flagged) = system_flags(&item);
        let cached_received_at = rows.get(&uid).map(|row| row.received_at.as_str());
        let fallback = received_at_fallback(&item, cached_received_at);
        let internal_at = internal_date(&item);
        let declared_size = item
            .size
            .map(u64::from)
            .or_else(|| rows.get(&uid).map(|row| row.size))
            .unwrap_or(raw.len() as u64);
        let parsed = if partial {
            db.begin_parse(mailbox_id, uid)
                .map_err(|error| error.to_string())?;
            let parsed =
                parse_partial_off_runtime(uid, raw, declared_size, seen, flagged, fallback).await;
            let action = prefix_parse_action(&parsed);
            apply_parse_settle_action(db, mailbox_id, uid, action)
                .map_err(|error| error.to_string())?;
            if action == ParseSettleAction::LeaveOpen {
                continuing_parse.insert(uid);
            }
            parsed
        } else if continuing_parse.contains(&uid) {
            continuing_parse.remove(&uid);
            finish_open_parse(db, mailbox_id, uid, async {
                parse_full_off_runtime(uid, raw, seen, flagged, fallback)
                    .await
                    .map(Some)
            })
            .await
        } else {
            guard_parse(db, mailbox_id, uid, async {
                parse_full_off_runtime(uid, raw, seen, flagged, fallback)
                    .await
                    .map(Some)
            })
            .await
        };
        match parsed {
            Ok(Some(mut parsed)) => {
                parsed.internal_at = internal_at;
                state.consumed = state.consumed.saturating_add(raw.len() as u64);
                state.delivered.insert(uid);
                let stored = if partial {
                    db.attach_partial_body_if_current(mailbox_id, uid_validity, &parsed)?
                } else {
                    db.attach_body_if_current(mailbox_id, uid_validity, &parsed)?
                };
                if stored {
                    state.repair_ids.push(
                        parsed.message_id.clone().unwrap_or_else(|| {
                            crate::db::synthetic_thread_id(mailbox_id, parsed.uid)
                        }),
                    );
                }
            }
            Ok(None) if partial => rejected.push(uid),
            Ok(None) => {
                state.delivered.insert(uid);
                db.record_prefetch_failure(mailbox_id, uid)?;
            }
            Err(_) => {
                state.delivered.insert(uid);
                db.record_prefetch_failure(mailbox_id, uid)?;
            }
        }
    }
    Ok(rejected)
}

fn parsed_account(db: &Database, mailbox_id: i64) -> Result<String, String> {
    db.mailbox(mailbox_id).map(|(account_id, _)| account_id)
}

/// Fetch one batch of envelopes older than everything cached, ignoring the
/// Recent cutoff. Used by "Load older messages" in the message list.
pub async fn load_older_messages(
    db: &Database,
    account: &AccountRecord,
    password: &str,
    mailbox: &str,
) -> Result<(u32, bool), String> {
    let account_id = &account.summary.id;
    let Some(mailbox_id) = db.mailbox_id_for_name(account_id, mailbox)? else {
        return Err("That folder is no longer available.".into());
    };
    let mut lease = pool::checkout(account, password).await?;
    let result = async {
        let wire_mailbox = lease.mailbox_name(mailbox);
        let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, lease.examine(&wire_mailbox))
            .await
            .map_err(|_| "Older mail download timed out.".to_string())?
            .map_err(|error| redact_error(&error, "Older mail download"))?;
        if selected.uid_validity != db.mailbox_uid_validity(account_id, mailbox)? {
            return Err("This mailbox changed; refresh mail and try again.".to_string());
        }
        let before = db.cached_message_count(mailbox_id)?;
        let step = backfill_batch(&mut lease, db, account_id, mailbox_id, None).await?;
        let after = db.cached_message_count(mailbox_id)?;
        let meta = db.mailbox_sync_meta(mailbox_id)?;
        let has_more = !matches!(step, BackfillStep::Complete);
        let state = if has_more {
            if meta.backfill_state == "active" {
                "active"
            } else {
                "cutoff"
            }
        } else {
            "complete"
        };
        db.set_backfill(mailbox_id, db.min_uid(mailbox_id)?, state)?;
        Ok((after.saturating_sub(before), has_more))
    }
    .await;
    match result {
        Ok(value) => {
            lease.release();
            Ok(value)
        }
        Err(error) => {
            lease.discard();
            Err(error)
        }
    }
}

/// Bring one folder's newest envelopes and counts up to date after a local
/// action (move destination, draft save).
pub async fn refresh_mailbox_envelopes(
    account: &AccountRecord,
    password: &str,
    mailbox: &str,
    db: &Database,
    policy: &CachePolicy,
) -> Result<(), String> {
    let Some(mailbox_id) = db.mailbox_id_for_name(&account.summary.id, mailbox)? else {
        return Ok(());
    };
    let cutoff = policy.cutoff();
    let mut lease = pool::checkout(account, password).await?;
    let refresh = async {
        let wire_mailbox = lease.mailbox_name(mailbox);
        let mut status = tokio::time::timeout(
            IMAP_COMMAND_TIMEOUT,
            lease.status(&wire_mailbox, "(MESSAGES UNSEEN UIDNEXT UIDVALIDITY)"),
        )
        .await
        .map_err(|_| "Mailbox status timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Mailbox status"))?;
        validate_sync_status(&mut status)?;
        let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, lease.examine(&wire_mailbox))
            .await
            .map_err(|_| "Mailbox sync timed out.".to_string())?
            .map_err(|error| redact_error(&error, "Mailbox sync"))?;
        if selected.uid_validity != status.uid_validity
            || (status.exists == 0 && selected.exists != 0)
        {
            return Err("Mailbox changed during sync.".into());
        }
        db.set_mailbox_allows_keywords(mailbox_id, keywords_allowed(&selected.permanent_flags))?;
        if let Some((previous_validity, ..)) =
            db.mailbox_sync_state(&account.summary.id, mailbox)?
        {
            if should_purge_stale_generation(previous_validity, selected.uid_validity) {
                db.purge_stale_mailbox(&account.summary.id, mailbox, mailbox_id)?;
            }
        }
        let max_uid = db.max_uid(mailbox_id)?;
        if selected.exists == 0 {
            reconcile_empty_mailbox(db, mailbox_id)?;
            db.update_mailbox_status(
                mailbox_id,
                selected.uid_validity,
                selected.uid_next,
                status.unseen,
                0,
            )?;
            return Ok(());
        }
        if max_uid == 0 {
            // Treat a purged (or never synced) folder like an initial sync so
            // backfill does not resume against stale UIDs.
            let start = refresh_window_start(0, selected.exists, INITIAL_MESSAGE_BATCH);
            let fetched = cache_envelopes(
                &mut lease,
                db,
                &account.summary.id,
                mailbox_id,
                EnvelopeRange::Sequence(start, selected.exists),
                cutoff.as_ref(),
                None,
            )
            .await?;
            let state = if start == 1 {
                "complete"
            } else if fetched.older_than_cutoff && policy.mode == "recent" {
                "cutoff"
            } else {
                "active"
            };
            db.set_backfill(mailbox_id, db.min_uid(mailbox_id)?, state)?;
        } else if selected
            .uid_next
            .is_none_or(|next| next > max_uid.saturating_add(1))
        {
            let start = refresh_window_start(max_uid, 0, INITIAL_MESSAGE_BATCH);
            cache_envelopes(
                &mut lease,
                db,
                &account.summary.id,
                mailbox_id,
                EnvelopeRange::UidOpen(start),
                cutoff.as_ref(),
                None,
            )
            .await?;
        }
        db.update_mailbox_status(
            mailbox_id,
            selected.uid_validity,
            selected.uid_next,
            status.unseen,
            status.exists,
        )?;
        Ok::<(), String>(())
    }
    .await;
    match refresh {
        Ok(()) => {
            lease.release();
            db.apply_pending_snooze_transfers(&account.summary.id, mailbox_id)
        }
        Err(error) => {
            lease.discard();
            Err(error)
        }
    }
}

/// Bound a post-refresh fetch the same way initial sync does: when nothing is
/// cached (including after a UIDVALIDITY purge) fetch only the newest
/// `INITIAL_MESSAGE_BATCH` messages, by sequence number, instead of `1:*`.
fn refresh_window_start(max_uid: u32, newest: u32, batch: u32) -> u32 {
    if max_uid == 0 {
        newest.saturating_sub(batch.saturating_sub(1)).max(1)
    } else {
        max_uid.saturating_add(1)
    }
}

/// Purge cached rows whenever a previously known UIDVALIDITY differs from the
/// currently selected one, including when the server stops reporting validity.
fn should_purge_stale_generation(previous: Option<u32>, selected: Option<u32>) -> bool {
    previous.is_some() && previous != selected
}

#[derive(Debug, PartialEq, Eq)]
pub enum IdleOutcome {
    /// The server reported a change in the effective Inbox.
    Changed,
    /// Nothing happened before the refresh interval.
    Timeout,
    /// A local wake-up (user action, outbox timer, settings) ended the wait.
    Interrupted,
}

/// Wait in IDLE on the effective Inbox using the account's pooled session.
/// A custom assignment keeps push when the dedicated watcher is unavailable;
/// servers without IDLE are polled for `limit` (capped at two minutes).
pub async fn idle_inbox(
    db: &Database,
    account: &AccountRecord,
    password: &str,
    wake: &Notify,
    limit: Duration,
) -> Result<IdleOutcome, MailError> {
    let target = effective_inbox_name(db, &account.summary.id);
    let mut lease = pool::checkout(account, password).await?;
    if !lease.capabilities.idle {
        lease.release();
        return Ok(tokio::select! {
            _ = tokio::time::sleep(limit.min(Duration::from_secs(120))) => IdleOutcome::Timeout,
            _ = wake.notified() => IdleOutcome::Interrupted,
        });
    }
    let wire_target = lease.mailbox_name(&target);
    if let Err(error) = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, lease.examine(&wire_target))
        .await
        .map_err(|_| MailError::connection("Inbox monitoring timed out."))
        .and_then(|result| {
            result.map_err(|error| MailError::connection(redact_error(&error, "Inbox monitoring")))
        })
    {
        lease.discard();
        return Err(error);
    }
    let Some(session) = lease.take_session() else {
        return Err(MailError::connection("Inbox monitoring is unavailable."));
    };
    let mut idle = session.idle();
    tokio::time::timeout(IMAP_COMMAND_TIMEOUT, idle.init())
        .await
        .map_err(|_| MailError::connection("Inbox monitoring initialization timed out."))?
        .map_err(|error| MailError::connection(redact_error(&error, "Inbox monitoring")))?;
    if idle.take_mailbox_change() {
        match tokio::time::timeout(Duration::from_secs(5), idle.done()).await {
            Ok(Ok(session)) => {
                lease.restore_session(session);
                lease.release();
            }
            _ => lease.discard(),
        }
        return Ok(IdleOutcome::Changed);
    }
    let response = {
        let (wait, interrupt) = idle.wait_with_timeout(limit);
        tokio::pin!(wait);
        tokio::select! {
            result = &mut wait => result.map_err(|error| MailError::connection(redact_error(&error, "Inbox monitoring")))?,
            _ = wake.notified() => {
                drop(interrupt);
                wait.as_mut().await.map_err(|error| MailError::connection(redact_error(&error, "Inbox monitoring")))?
            },
        }
    };
    let mut mailbox_changed = false;
    match tokio::time::timeout(Duration::from_secs(5), idle.done()).await {
        Ok(Ok(mut session)) => {
            mailbox_changed = session.take_mailbox_change();
            lease.restore_session(session);
            lease.release();
        }
        _ => lease.discard(),
    }
    Ok(resolve_idle_outcome(&response, mailbox_changed))
}

/// Search the server. Between mailboxes the account goes to any waiting user
/// action, so a slow search never blocks opening or flagging mail.
pub async fn server_search<H: SyncHooks>(
    db: &Database,
    account: &AccountRecord,
    password: &str,
    query: &SearchQuery,
    hooks: &mut H,
) -> Result<ServerSearchResult, String> {
    let parsed = crate::search_query::parse(&query.text);
    let mut mailboxes = if query.all_folders {
        db.list_mailboxes(&account.summary.id)?
    } else if let Some(id) = query.mailbox_id {
        let (account_id, _) = db.mailbox(id)?;
        if account_id != account.summary.id {
            return Err("Mailbox does not belong to this account.".into());
        }
        db.list_mailboxes(&account.summary.id)?
            .into_iter()
            .filter(|mailbox| mailbox.id == id)
            .collect()
    } else {
        Vec::new()
    };
    if !parsed.folders.is_empty() {
        mailboxes.retain(|mailbox| {
            parsed.folders.iter().any(|needle| {
                crate::search_query::folder_needle_matches(
                    needle,
                    mailbox.role.as_str(),
                    &mailbox.name,
                    &mailbox.display_name,
                    mailbox.delimiter.as_deref(),
                )
            })
        });
        if mailboxes.is_empty() {
            return Ok(complete_search(Vec::new()));
        }
    }
    let mailboxes = mailboxes
        .into_iter()
        .map(|mailbox| (mailbox.id, mailbox.name))
        .collect::<Vec<_>>();
    let mailboxes = folders_after_resume(&mailboxes, query.resume_after_mailbox_id)?.to_vec();
    let identities =
        crate::search_query::search_identities(&account.summary.email, &account.summary.aliases);
    if parsed.imap_criteria_with(&identities).is_none() {
        return Ok(complete_search(Vec::new()));
    }
    let mut lease = pool::checkout(account, password).await?;
    let Some(criteria) =
        parsed.imap_criteria_with_options(&identities, lease.capabilities.literal_plus)
    else {
        lease.release();
        return Ok(complete_search(Vec::new()));
    };
    let filter = ServerHitFilter {
        require_attachment: parsed.has_attachment,
        filenames: parsed.filenames,
        larger_than: parsed.larger_than,
        smaller_than: parsed.smaller_than,
    };
    let mut results = Vec::new();
    // Bound the call; a later call resumes after the last finished folder.
    let budget = tokio::time::Instant::now() + SERVER_SEARCH_BUDGET;
    let ceiling = tokio::time::Instant::now() + SERVER_SEARCH_FIRST_FOLDER_CEILING;
    let mut complete = true;
    let mut partial = false;
    let mut last_finished = None;
    for (index, (mailbox_id, name)) in mailboxes.iter().enumerate() {
        let first = index == 0;
        let limit = folder_limit(query.all_folders, first, budget, ceiling);
        if tokio::time::Instant::now() >= limit {
            complete = false;
            break;
        }
        if index > 0 {
            lease = yield_point(lease, hooks, account, password).await?;
        }
        let mut cut_short = false;
        match search_mailbox(
            &mut lease,
            db,
            account,
            query,
            &criteria,
            &filter,
            *mailbox_id,
            name,
            limit,
            &mut cut_short,
        )
        .await
        {
            Ok(mut hits) => results.append(&mut hits),
            Err(error) => {
                lease.discard();
                return Err(error);
            }
        }
        if cut_short {
            complete = false;
            let cutoff = cutoff_after_folder(
                query.all_folders,
                first,
                *mailbox_id,
                last_finished,
                index + 1 < mailboxes.len(),
            );
            partial |= cutoff.partial;
            last_finished = cutoff.resume_after_mailbox_id;
            break;
        }
        last_finished = Some(*mailbox_id);
    }
    lease.release();
    results.sort_by(|left, right| {
        right
            .received_at
            .cmp(&left.received_at)
            .then_with(|| right.uid.cmp(&left.uid))
    });
    results.dedup_by_key(|message| (message.mailbox_id, message.uid));
    results.truncate(query.limit.min(500) as usize);
    Ok(ServerSearchResult {
        messages: results,
        complete,
        partial,
        resume_after_mailbox_id: resume_point(query.all_folders, complete, last_finished),
    })
}

fn complete_search(messages: Vec<MessageSummary>) -> ServerSearchResult {
    ServerSearchResult {
        messages,
        complete: true,
        partial: false,
        resume_after_mailbox_id: None,
    }
}

/// Folders after the resume point, in list order. A missing id is an error,
/// because restarting from the top would repeat results without progress.
fn folders_after_resume(
    mailboxes: &[(i64, String)],
    resume_after: Option<i64>,
) -> Result<&[(i64, String)], String> {
    let Some(id) = resume_after else {
        return Ok(mailboxes);
    };
    let position = mailboxes
        .iter()
        .position(|(mailbox_id, _)| *mailbox_id == id)
        .ok_or_else(|| {
            "Server search position is no longer available. Search again.".to_string()
        })?;
    Ok(&mailboxes[position + 1..])
}

const SERVER_SEARCH_BUDGET: Duration = Duration::from_secs(30);
/// Longer than the budget, so one large first folder still finishes or advances.
const SERVER_SEARCH_FIRST_FOLDER_CEILING: Duration = Duration::from_secs(120);

/// Deadline for one folder. Only the first folder of an all-folder call gets the ceiling.
fn folder_limit(
    all_folders: bool,
    first: bool,
    budget: tokio::time::Instant,
    ceiling: tokio::time::Instant,
) -> tokio::time::Instant {
    if all_folders && first {
        ceiling
    } else {
        budget
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SearchCutoff {
    resume_after_mailbox_id: Option<i64>,
    partial: bool,
}

/// A first-folder ceiling skips that folder. Return a cursor only when a later
/// folder remains; ordinary cuts resume from the last finished folder.
fn cutoff_after_folder(
    all_folders: bool,
    first: bool,
    mailbox_id: i64,
    last_finished: Option<i64>,
    has_remaining_folder: bool,
) -> SearchCutoff {
    let skipped = all_folders && first;
    let resume_after_mailbox_id = if skipped {
        cut_resume_point(all_folders, first, mailbox_id).filter(|_| has_remaining_folder)
    } else {
        last_finished
    };
    SearchCutoff {
        resume_after_mailbox_id,
        partial: skipped,
    }
}

/// A first folder cut by its ceiling can be skipped past when later folders remain.
fn cut_resume_point(all_folders: bool, first: bool, mailbox_id: i64) -> Option<i64> {
    (all_folders && first).then_some(mailbox_id)
}

/// The resume point is only useful for all-folder searches that stopped early.
fn resume_point(all_folders: bool, complete: bool, last_finished: Option<i64>) -> Option<i64> {
    if all_folders && !complete {
        last_finished
    } else {
        None
    }
}

struct ServerHitFilter {
    require_attachment: bool,
    filenames: Vec<String>,
    larger_than: Option<i64>,
    smaller_than: Option<i64>,
}

impl ServerHitFilter {
    fn matches(
        &self,
        summary: &MessageSummary,
        names: &[String],
        attachment_uncertain: bool,
    ) -> bool {
        if self.require_attachment && !summary.has_attachments && !attachment_uncertain {
            return false;
        }
        if self
            .larger_than
            .is_some_and(|min| summary.size <= min as u64)
        {
            return false;
        }
        if self
            .smaller_than
            .is_some_and(|max| summary.size >= max as u64)
        {
            return false;
        }
        // Names are empty when the body is not cached; keep the hit then.
        if names.is_empty() && (summary.has_attachments || attachment_uncertain) {
            return true;
        }
        self.filenames.iter().all(|needle| {
            names
                .iter()
                .any(|name| crate::search_query::filename_matches(name, needle))
        })
    }
}

const SERVER_SEARCH_UID_CHUNK: usize = 50;

fn search_arrival_uid(effective_inbox: bool, previous_uid_next: Option<u32>, uid: u32) -> bool {
    effective_inbox && previous_uid_next.is_some_and(|floor| uid >= floor)
}

#[allow(clippy::too_many_arguments)]
async fn search_mailbox(
    lease: &mut Lease,
    db: &Database,
    account: &AccountRecord,
    query: &SearchQuery,
    criteria: &str,
    filter: &ServerHitFilter,
    mailbox_id: i64,
    name: &str,
    deadline: tokio::time::Instant,
    cut_short: &mut bool,
) -> Result<Vec<MessageSummary>, String> {
    let mut results = Vec::new();
    let hit_limit = query.limit.min(500) as usize;
    let wire_name = lease.mailbox_name(name);
    let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, lease.examine(&wire_name))
        .await
        .map_err(|_| "Server search timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Server search"))?;
    let effective_inbox = db.mailbox_effective_role(&account.summary.id, name)? == "inbox";
    let previous_uid_next = db
        .mailbox_sync_state(&account.summary.id, name)?
        .and_then(|state| state.1);
    if let Some(expected_uid_validity) = db.mailbox_uid_validity(&account.summary.id, name)? {
        match selected.uid_validity {
            None => {
                return Err("Server search is unavailable for this folder.".into());
            }
            Some(actual) if actual != expected_uid_validity => {
                // The cached generation is stale; caching new-generation UIDs
                // against it would corrupt the mailbox. Purge and let the
                // next sync repopulate instead.
                let _ = db.purge_stale_mailbox(&account.summary.id, name, mailbox_id);
                return Ok(results);
            }
            Some(_) => {}
        }
    }
    let mut uids =
        match tokio::time::timeout(IMAP_COMMAND_TIMEOUT, lease.uid_search(criteria)).await {
            Ok(Ok(uids)) => uids.into_iter().collect::<Vec<_>>(),
            Ok(Err(async_imap::error::Error::No(_) | async_imap::error::Error::Bad(_)))
                if criteria.starts_with("CHARSET UTF-8 ") =>
            {
                // Server refused UTF-8 search; preserve local FTS hits instead of aborting.
                return Ok(results);
            }
            Ok(Err(error)) => return Err(redact_error(&error, "Server search")),
            Err(_) => return Err("Server search timed out.".to_string()),
        };
    uids.sort_unstable_by(|left, right| right.cmp(left));
    if uids.is_empty() {
        return Ok(results);
    }
    let header_query = format!(
        "(UID FLAGS RFC822.SIZE INTERNALDATE ENVELOPE BODY.PEEK[HEADER.FIELDS (MESSAGE-ID IN-REPLY-TO REFERENCES CONTENT-TYPE)]<0.{}>)",
        MAX_MESSAGE_BYTES + 1
    );
    let mut threaded = Vec::new();
    for chunk in uids.chunks(SERVER_SEARCH_UID_CHUNK) {
        if results.len() >= hit_limit {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            *cut_short = true;
            break;
        }
        let set = chunk
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let fetched = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, async {
            lease
                .uid_fetch(set, header_query.clone())
                .await?
                .try_collect::<Vec<_>>()
                .await
        })
        .await
        .map_err(|_| "Server search timed out.".to_string())?
        .map_err(|error| redact_error(&error, "Server search"))?;
        let mut colors = Vec::with_capacity(fetched.len());
        let parsed = fetched
            .iter()
            .filter_map(|item| {
                let (seen, flagged) = system_flags(item);
                parse_envelope(item, seen, flagged).ok().map(|mut parsed| {
                    (parsed.is_answered, parsed.is_forwarded) = reply_flags(item);
                    colors.push((parsed.uid, flag_color_of(item)));
                    parsed
                })
            })
            .collect::<Vec<_>>();
        if let Some(floor) = previous_uid_next.filter(|floor| {
            parsed
                .iter()
                .any(|message| search_arrival_uid(effective_inbox, Some(*floor), message.uid))
        }) {
            db.upsert_search_arrival_envelopes(&account.summary.id, mailbox_id, &parsed, floor)?;
        } else {
            db.upsert_envelopes(&account.summary.id, mailbox_id, &parsed)?;
        }
        db.reconcile_flag_colors(mailbox_id, &colors)?;
        for item in &fetched {
            let Some(uid) = item.uid else {
                continue;
            };
            let header_media = item
                .header()
                .and_then(crate::mail::parse::header_bytes_top_media_type);
            let body_cached = db.message_body_cached_by_uid(mailbox_id, uid)?;
            let attachment_uncertain = crate::mail::parse::header_attachment_uncertain_for_search(
                header_media.as_deref(),
                body_cached,
            );
            if let Some(summary) = db.message_summary_by_uid(mailbox_id, uid)? {
                if db.message_still_snoozed(&account.summary.id, summary.id)? {
                    continue;
                }
                let names = if filter.filenames.is_empty() {
                    Vec::new()
                } else {
                    db.attachment_filenames(mailbox_id, uid)?
                };
                if filter.matches(&summary, &names, attachment_uncertain) {
                    results.push(summary);
                    if results.len() >= hit_limit {
                        break;
                    }
                }
            }
        }
        threaded.extend(parsed.iter().map(|message| {
            message
                .message_id
                .clone()
                .unwrap_or_else(|| crate::db::synthetic_thread_id(mailbox_id, message.uid))
        }));
    }
    let _ = db.repair_thread_roots(&account.summary.id, &threaded);
    Ok(results)
}

/// Time allowed to receive one on-demand message body: the normal command
/// timeout plus one second per 100 KB declared, at most ten minutes, so a
/// large message on a slow link can still open.
pub(crate) fn download_timeout(expected_size: u64) -> Duration {
    (IMAP_COMMAND_TIMEOUT + Duration::from_secs(expected_size / 100_000))
        .min(Duration::from_secs(600))
}

#[allow(clippy::too_many_arguments)]
pub async fn download_message(
    account: &AccountRecord,
    password: &str,
    mailbox: &str,
    uid: u32,
    expected_size: u64,
    expected_uid_validity: Option<u32>,
    cached_received_at: Option<&str>,
    before_parse: impl FnOnce() -> Result<(), String>,
) -> Result<CachedMessage, MailError> {
    if expected_size > MAX_MESSAGE_BYTES as u64 {
        return Err(MailError::new(
            FailureKind::TooLarge,
            "This message is too large to download safely.",
        ));
    }
    let expected_uid_validity = expected_uid_validity.ok_or_else(|| {
        MailError::from("Mailbox identity is unavailable; refresh mail and try again.".to_string())
    })?;
    let mut lease = pool::checkout(account, password).await?;
    let result = async {
        let wire_mailbox = lease.mailbox_name(mailbox);
        let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, lease.examine(&wire_mailbox))
            .await
            .map_err(|_| MailError::connection("Message download timed out."))?
            .map_err(|error| MailError::from(redact_error(&error, "Message download")))?;
        if selected.uid_validity != Some(expected_uid_validity) {
            return Err(MailError::from(
                "This mailbox changed; refresh mail and try again.".to_string(),
            ));
        }
        let body_query = body_fetch_query("UID FLAGS RFC822.SIZE INTERNALDATE");
        let item = fetch_one_body(&mut lease, uid, body_query, expected_size).await?;
        let raw = item.body().ok_or_else(|| {
            MailError::from("The mail server did not return this message.".to_string())
        })?;
        if raw.len() > MAX_MESSAGE_BYTES {
            return Err(MailError::new(
                FailureKind::TooLarge,
                "This message is too large to download safely.",
            ));
        }
        let (seen, flagged) = system_flags(&item);
        let fallback = received_at_fallback(&item, cached_received_at);
        // Only the parse itself is counted, never the network download.
        before_parse().map_err(MailError::local_storage)?;
        let mut parsed = parse_full_off_runtime(uid, raw, seen, flagged, fallback).await?;
        parsed.internal_at = internal_date(&item);
        Ok(parsed)
    }
    .await;
    match result {
        Ok(parsed) => {
            lease.discard();
            Ok(parsed)
        }
        Err(error) => {
            lease.discard();
            Err(error)
        }
    }
}

/// Result of a prefix download. `Fallback` means the prefix cannot stand
/// alone, so the caller must fetch the whole message.
pub(crate) enum FetchedBody {
    Partial(CachedMessage),
    Full(CachedMessage),
    Fallback,
}

pub(crate) fn prefix_download_action(result: &Result<FetchedBody, MailError>) -> ParseSettleAction {
    match result {
        Ok(FetchedBody::Fallback) => ParseSettleAction::LeaveOpen,
        Ok(FetchedBody::Partial(_) | FetchedBody::Full(_)) => ParseSettleAction::EndAttempt,
        Err(error) if error.kind == FailureKind::Unreadable => ParseSettleAction::Quarantine,
        Err(_) => ParseSettleAction::EndAttempt,
    }
}

/// Download the first bytes of a large message. A server that ignores the
/// range and sends the whole message is parsed as a full body.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn download_partial_message(
    account: &AccountRecord,
    password: &str,
    mailbox: &str,
    uid: u32,
    expected_size: u64,
    expected_uid_validity: Option<u32>,
    cached_received_at: Option<&str>,
    before_parse: impl FnOnce() -> Result<(), String>,
) -> Result<FetchedBody, MailError> {
    if expected_size > MAX_MESSAGE_BYTES as u64 {
        return Err(MailError::new(
            FailureKind::TooLarge,
            "This message is too large to download safely.",
        ));
    }
    let expected_uid_validity = expected_uid_validity.ok_or_else(|| {
        MailError::from("Mailbox identity is unavailable; refresh mail and try again.".to_string())
    })?;
    let mut lease = pool::checkout(account, password).await?;
    let result = async {
        let wire_mailbox = lease.mailbox_name(mailbox);
        let selected = tokio::time::timeout(IMAP_COMMAND_TIMEOUT, lease.examine(&wire_mailbox))
            .await
            .map_err(|_| MailError::connection("Message download timed out."))?
            .map_err(|error| MailError::from(redact_error(&error, "Message download")))?;
        if selected.uid_validity != Some(expected_uid_validity) {
            return Err(MailError::from(
                "This mailbox changed; refresh mail and try again.".to_string(),
            ));
        }
        let query = body_fetch_query_for("UID FLAGS RFC822.SIZE INTERNALDATE", BodyFetch::Partial);
        let item = fetch_one_body(&mut lease, uid, query, expected_size).await?;
        let raw = item.body().ok_or_else(|| {
            MailError::from("The mail server did not return this message.".to_string())
        })?;
        let (seen, flagged) = system_flags(&item);
        let fallback = received_at_fallback(&item, cached_received_at);
        let internal_at = internal_date(&item);
        let declared_size = item.size.map_or(expected_size, u64::from);
        if !response_is_partial(BodyFetch::Partial, raw.len()) {
            if raw.len() > MAX_MESSAGE_BYTES {
                return Err(MailError::new(
                    FailureKind::TooLarge,
                    "This message is too large to download safely.",
                ));
            }
            before_parse().map_err(MailError::local_storage)?;
            let mut parsed = parse_full_off_runtime(uid, raw, seen, flagged, fallback).await?;
            parsed.internal_at = internal_at;
            return Ok(FetchedBody::Full(parsed));
        }
        before_parse().map_err(MailError::local_storage)?;
        let parsed =
            parse_partial_off_runtime(uid, raw, declared_size, seen, flagged, fallback).await?;
        Ok(match parsed {
            Some(mut parsed) => {
                parsed.internal_at = internal_at;
                FetchedBody::Partial(parsed)
            }
            None => FetchedBody::Fallback,
        })
    }
    .await;
    match result {
        Ok(fetched) => {
            lease.discard();
            Ok(fetched)
        }
        Err(error) => {
            lease.discard();
            Err(error)
        }
    }
}

/// Fetch one message's body item on an open session, with the download timeout.
async fn fetch_one_body(
    lease: &mut Lease,
    uid: u32,
    query: String,
    expected_size: u64,
) -> Result<async_imap::types::Fetch, MailError> {
    let fetch = async {
        let mut fetched = lease
            .uid_fetch(uid.to_string(), query)
            .await
            .map_err(|error| redact_error(&error, "Message download"))?;
        let mut unsolicited = UnsolicitedFetchBudget::default();
        loop {
            let Some(item) = fetched
                .try_next()
                .await
                .map_err(|error| redact_error(&error, "Message download"))?
            else {
                return Err(MailError::from(
                    "This message is no longer available on the server.".to_string(),
                ));
            };
            if item.uid == Some(uid) {
                if let Some(raw) = item.body() {
                    if raw.len() > MAX_MESSAGE_BYTES {
                        return Err(MailError::new(
                            FailureKind::TooLarge,
                            "This message is too large to download safely.",
                        ));
                    }
                    // Stop after the requested row. The caller discards this
                    // connection because the tagged completion is unread.
                    return Ok(item);
                }
            }
            if !unsolicited.admit(item.body().map_or(0, |bytes| bytes.len())) {
                return Err(MailError::connection(
                    "The mail server returned too many unrelated responses.",
                ));
            }
        }
    };
    tokio::time::timeout(download_timeout(expected_size), fetch)
        .await
        .map_err(|_| MailError::connection("Message download timed out."))?
}

/// Body request for a message. A partial request asks for the first
/// `PARTIAL_BODY_BYTES`; the integration override always asks for the whole message.
pub(crate) fn body_fetch_query_for(prefix: &str, fetch: BodyFetch) -> String {
    #[cfg(test)]
    if std::env::var_os("POSTAL_SNAP_MAIL_INTEGRATION").is_some() {
        return format!("({prefix} BODY.PEEK[])");
    }
    match fetch {
        BodyFetch::Full => format!("({prefix} BODY.PEEK[]<0.{}>)", MAX_MESSAGE_BYTES + 1),
        BodyFetch::Partial => format!("({prefix} BODY.PEEK[]<0.{PARTIAL_BODY_BYTES}>)"),
    }
}

pub(crate) fn body_fetch_query(prefix: &str) -> String {
    body_fetch_query_for(prefix, BodyFetch::Full)
}

#[cfg(test)]
mod tests {
    use super::{
        folders_from_listing, plan_new_uid_chunks, refresh_window_start,
        should_purge_stale_generation, validate_sync_status, ServerHitFilter,
        UnsolicitedFetchBudget, INITIAL_MESSAGE_BATCH, MAX_UNSOLICITED_FETCH_BYTES,
        MAX_UNSOLICITED_FETCH_ROWS,
    };
    use crate::mail::list_status::ListedName;
    use crate::models::ProviderKind;
    use async_imap::types::Mailbox;
    use std::collections::HashMap;

    #[test]
    fn unsolicited_fetch_rows_have_cumulative_byte_and_row_limits() {
        let mut bytes = UnsolicitedFetchBudget::default();
        assert!(bytes.admit(MAX_UNSOLICITED_FETCH_BYTES / 2));
        assert!(bytes.admit(MAX_UNSOLICITED_FETCH_BYTES / 2));
        assert!(!bytes.admit(1));

        let mut rows = UnsolicitedFetchBudget::default();
        for _ in 0..MAX_UNSOLICITED_FETCH_ROWS {
            assert!(rows.admit(0));
        }
        assert!(!rows.admit(0));
    }

    fn listed(name: &str, attributes: &[&str]) -> ListedName {
        ListedName {
            wire_name: name.to_string(),
            delimiter: Some("/".to_string()),
            attributes: attributes.iter().map(|value| value.to_string()).collect(),
        }
    }

    fn status(uid_next: u32) -> Mailbox {
        Mailbox {
            exists: 1,
            unseen: Some(0),
            uid_next: Some(uid_next),
            uid_validity: Some(7),
            ..Default::default()
        }
    }

    #[test]
    fn listed_status_attaches_only_to_the_selectable_folder_it_names() {
        let names = [
            listed("INBOX", &[]),
            listed("Hidden", &["NoSelect"]),
            listed("Archive", &[]),
        ];
        let statuses = HashMap::from([
            ("INBOX".to_string(), status(2)),
            ("Hidden".to_string(), status(3)),
            ("Stray".to_string(), status(4)),
        ]);
        let folders = folders_from_listing(&names, statuses, &ProviderKind::Manual);
        let names: Vec<_> = folders.iter().map(|folder| folder.name.as_str()).collect();
        assert_eq!(names, ["INBOX", "Archive"]);
        assert_eq!(
            folders[0].prefetched.as_ref().map(|s| s.uid_next),
            Some(Some(2))
        );
        assert!(
            folders[1].prefetched.is_none(),
            "missing STATUS is asked for later"
        );
    }

    // Failure modes:
    // 1. Server search envelope inserts bump max_uid so subsequent sync skips intermediate mail.
    // 2. HIGHESTMODSEQ 0 is persisted and skips future flag scans.
    #[test]
    fn search_watermark_pollution_does_not_skip_unsynced_uids() {
        use crate::db::{CachedMessage, Database};
        use crate::models::{
            AccountRecord, AccountSummary, BodyFormat, MailboxRole, ProviderKind, ServerConfig,
            TlsMode,
        };

        let db = Database::memory();
        let account = AccountRecord {
            summary: AccountSummary {
                id: uuid::Uuid::new_v4().to_string(),
                provider: ProviderKind::Manual,
                provider_id: None,
                app_password_policy: None,
                app_password_url: None,
                password_format: None,
                email: "wm@example.test".into(),
                display_name: "WM".into(),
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
                host: "imap.example.test".into(),
                port: 993,
                tls_mode: TlsMode::Tls,
                username: "wm@example.test".into(),
                trusted_certificate: None,
            },
            smtp: ServerConfig {
                host: "smtp.example.test".into(),
                port: 465,
                tls_mode: TlsMode::Tls,
                username: "wm@example.test".into(),
                trusted_certificate: None,
            },
        };
        db.insert_account(&account).unwrap();
        let mailbox_id = db
            .upsert_mailbox(
                &account.summary.id,
                "INBOX",
                &MailboxRole::Inbox,
                Some(7),
                Some(101),
                Some(0),
                100,
            )
            .unwrap();
        db.advance_synced_max_uid(mailbox_id, 100).unwrap();
        let hit = CachedMessage {
            uid: 500,
            internal_at: None,
            message_id: Some("<hit500@example.test>".into()),
            thread_parent: None,
            subject: "Hit".into(),
            sender_name: "S".into(),
            sender_address: "s@example.test".into(),
            recipients: "wm@example.test".into(),
            to: vec!["wm@example.test".into()],
            cc: Vec::new(),
            bcc: Vec::new(),
            reply_to: None,
            received_at: "2026-10-01T00:00:00+00:00".into(),
            preview: String::new(),
            is_read: false,
            is_starred: false,
            is_answered: false,
            is_forwarded: false,
            size: 100,
            text_body: String::new(),
            html_body: None,
            attachments: Vec::new(),
            raw_message: Vec::new(),
            has_attachments: false,
            has_calendar: false,
            calendar_json: None,
            list_unsubscribe: None,
            list_unsubscribe_post: None,
            importance: String::new(),
            disposition_to: String::new(),
        };
        db.upsert_envelopes(&account.summary.id, mailbox_id, &[hit])
            .unwrap();
        assert_eq!(db.max_uid(mailbox_id).unwrap(), 500);
        assert_eq!(
            db.synced_max_uid(mailbox_id).unwrap(),
            100,
            "server search must not advance incremental sync watermark"
        );
        db.advance_synced_max_uid(mailbox_id, 500).unwrap();
        assert_eq!(db.synced_max_uid(mailbox_id).unwrap(), 500);
    }

    #[test]
    fn condstore_zero_modseq_is_treated_as_unavailable() {
        assert_eq!(super::effective_condstore_modseq(true, None), None);
        assert_eq!(super::effective_condstore_modseq(true, Some(0)), None);
        assert_eq!(super::effective_condstore_modseq(false, Some(42)), None);
        assert_eq!(super::effective_condstore_modseq(true, Some(42)), Some(42));
    }

    // New-mail catch-up failure modes:
    // 1. A wide UID gap costs one round trip per empty range.
    // 2. `UID n:*` answers with the newest UID even when it is not above n,
    //    so an already cached message is fetched again.
    // 3. Unsorted or repeated search results fetch a UID twice or out of order.
    // 4. Hitting the per-pass cap is not reported, so the rest is skipped.
    #[test]
    fn new_mail_chunks_skip_uid_gaps() {
        let found = [4_000_000, 10, 4_000_001, 12, 4_000_000, 9];
        let (chunks, incomplete) = plan_new_uid_chunks(&found, 10, 2, 10);
        assert_eq!(chunks, vec![vec![12, 4_000_000], vec![4_000_001]]);
        assert!(!incomplete);

        let many: Vec<u32> = (100..110).collect();
        let (chunks, incomplete) = plan_new_uid_chunks(&many, 99, 3, 2);
        assert_eq!(chunks, vec![vec![100, 101, 102], vec![103, 104, 105]]);
        assert!(incomplete);

        let (chunks, incomplete) = plan_new_uid_chunks(&[7], 7, 3, 2);
        assert!(chunks.is_empty());
        assert!(!incomplete);
    }

    fn summary(has_attachments: bool) -> crate::models::MessageSummary {
        crate::models::MessageSummary {
            flag_color: 0,
            id: 1,
            account_id: "account-1".into(),
            mailbox_id: 1,
            uid: 1,
            message_id: None,
            subject: "Invoice".into(),
            sender_name: String::new(),
            sender_address: "billing@example.test".into(),
            recipients: String::new(),
            received_at: "2026-08-18T12:00:00Z".into(),
            preview: String::new(),
            is_read: true,
            is_starred: false,
            has_attachments,
            size: 4096,
            thread_root: None,
            has_calendar: false,
            is_answered: false,
            is_forwarded: false,
            conversation_muted: false,
            importance: String::new(),
            pinned: false,
            to_me: false,
            arrived_at: String::new(),
            attachment_count: 0,
        }
    }

    #[test]
    fn server_filename_hits_keep_uncached_names_and_drop_mismatches() {
        // Ways this can fail: an uncached attachment hit is dropped, a cached
        // mismatch is kept, or a matching name is dropped.
        let filter = ServerHitFilter {
            require_attachment: false,
            filenames: vec!["invoice".into()],
            larger_than: None,
            smaller_than: None,
        };
        assert!(filter.matches(&summary(true), &[], false));
        assert!(!filter.matches(&summary(true), &["notes.txt".into()], false));
        assert!(filter.matches(&summary(true), &["Invoice-2026.pdf".into()], false));
        assert!(filter.matches(&summary(false), &[], true));
        assert!(!filter.matches(&summary(false), &[], false));
    }

    #[test]
    fn prefix_parse_settlement_keeps_one_attempt_open() {
        use super::{full_parse_action, prefix_parse_action, ParseSettleAction};
        use crate::mail::failure::{FailureKind, MailError};
        let ok: Result<Option<()>, MailError> = Ok(Some(()));
        assert_eq!(prefix_parse_action(&ok), ParseSettleAction::EndAttempt);
        let rejected: Result<Option<()>, MailError> = Ok(None);
        assert_eq!(prefix_parse_action(&rejected), ParseSettleAction::LeaveOpen);
        let unreadable: Result<Option<()>, MailError> =
            Err(MailError::new(FailureKind::Unreadable, "bad"));
        assert_eq!(
            prefix_parse_action(&unreadable),
            ParseSettleAction::Quarantine
        );
        let stored: Result<Option<()>, MailError> = Ok(Some(()));
        assert_eq!(prefix_parse_action(&stored), ParseSettleAction::EndAttempt);
        let later: Result<(), MailError> = Ok(());
        assert_eq!(full_parse_action(&later), ParseSettleAction::EndAttempt);
    }

    #[test]
    fn idle_mailbox_change_overrides_timeout() {
        use super::resolve_idle_outcome;
        use async_imap::extensions::idle::IdleResponse;
        assert_eq!(
            resolve_idle_outcome(&IdleResponse::Timeout, true),
            super::IdleOutcome::Changed
        );
        assert_eq!(
            resolve_idle_outcome(&IdleResponse::Timeout, false),
            super::IdleOutcome::Timeout
        );
    }

    #[test]
    fn refresh_window_bounds_post_purge_fetch_to_initial_batch() {
        assert_eq!(
            refresh_window_start(0, 10_000, INITIAL_MESSAGE_BATCH),
            9_851
        );
        assert_eq!(refresh_window_start(0, 1, INITIAL_MESSAGE_BATCH), 1);
        assert_eq!(refresh_window_start(0, 150, INITIAL_MESSAGE_BATCH), 1);
        assert_eq!(
            refresh_window_start(151, 10_000, INITIAL_MESSAGE_BATCH),
            152
        );
        assert_eq!(
            refresh_window_start(u32::MAX, u32::MAX, INITIAL_MESSAGE_BATCH),
            u32::MAX
        );
    }

    #[test]
    fn validate_sync_status_clamps_unseen_above_exists() {
        let mut status = Mailbox {
            exists: 3,
            unseen: Some(9),
            uid_next: Some(4),
            uid_validity: Some(1),
            ..Mailbox::default()
        };
        validate_sync_status(&mut status).expect("clamp instead of refuse");
        assert_eq!(status.unseen, Some(3));
        status.unseen = Some(2);
        validate_sync_status(&mut status).expect("valid unseen");
        assert_eq!(status.unseen, Some(2));
        status.uid_next = Some(0);
        assert!(validate_sync_status(&mut status).is_err());
    }

    #[test]
    fn stale_generation_purge_covers_lost_uid_validity() {
        assert!(should_purge_stale_generation(Some(7), None));
        assert!(should_purge_stale_generation(Some(7), Some(8)));
        assert!(!should_purge_stale_generation(Some(7), Some(7)));
        assert!(!should_purge_stale_generation(None, Some(7)));
        assert!(!should_purge_stale_generation(None, None));
    }
}

#[cfg(test)]
mod scope_tests {
    use super::{folders_in_scope, reconcile_scope, SyncScope};
    use crate::db::Database;
    use crate::models::{
        AccountRecord, AccountSummary, BodyFormat, MailboxRole, ProviderKind, ServerConfig,
        TlsMode, ROLE_SOURCE_NAME,
    };
    use std::collections::HashSet;

    fn account() -> AccountRecord {
        let server = ServerConfig {
            trusted_certificate: None,
            host: "imap.example.test".into(),
            port: 993,
            tls_mode: TlsMode::Tls,
            username: "sam@example.test".into(),
        };
        AccountRecord {
            summary: AccountSummary {
                notify_new_mail: true,
                default_body_format: BodyFormat::Html,
                id: "scope-account".into(),
                provider: ProviderKind::Manual,
                provider_id: None,
                app_password_policy: None,
                app_password_url: None,
                password_format: None,
                email: "sam@example.test".into(),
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
            imap: server.clone(),
            smtp: server,
        }
    }

    // Scoped-pass failure modes (D6):
    // 1. A pass over INBOX alone deletes every other folder from the local list.
    // 2. A scoped pass reads its folder list from the server instead of the cache.
    // 3. A full pass stops reconciling, so folders removed on the server linger.
    #[test]
    fn folder_scoped_pass_never_reconciles_mailboxes() {
        let db = Database::memory();
        let account = account();
        db.insert_account(&account).unwrap();
        let id = account.summary.id.clone();
        db.upsert_mailbox_with_source(
            &id,
            "INBOX",
            &MailboxRole::Inbox,
            ROLE_SOURCE_NAME,
            Some(1),
            Some(1),
            Some(0),
            0,
        )
        .unwrap();
        db.upsert_mailbox_with_source(
            &id,
            "Archive",
            &MailboxRole::Archive,
            ROLE_SOURCE_NAME,
            Some(1),
            Some(1),
            Some(0),
            0,
        )
        .unwrap();
        let server: HashSet<String> = ["INBOX".to_string()].into();

        reconcile_scope(&db, &id, &SyncScope::Folders(vec!["INBOX".into()]), &server).unwrap();
        assert_eq!(db.list_mailboxes(&id).unwrap().len(), 2);

        reconcile_scope(&db, &id, &SyncScope::All, &server).unwrap();
        assert_eq!(db.list_mailboxes(&id).unwrap().len(), 1);
    }

    #[test]
    fn scoped_folders_come_from_the_cache_and_skip_unknown_names() {
        let db = Database::memory();
        let account = account();
        db.insert_account(&account).unwrap();
        let id = account.summary.id.clone();
        db.upsert_mailbox_with_source(
            &id,
            "Archive",
            &MailboxRole::Archive,
            ROLE_SOURCE_NAME,
            Some(1),
            Some(1),
            Some(0),
            0,
        )
        .unwrap();
        let folders =
            folders_in_scope(&db, &id, &["Archive".into(), "Missing".into()], false).unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].name, "Archive");
        assert_eq!(folders[0].role, MailboxRole::Archive);
    }

    // Effective Inbox scope failure modes:
    // 1. A scoped wake scans literal INBOX while Settings assigns another folder.
    // 2. The raw INBOX joins the same pass as the assigned folder.
    #[test]
    fn inbox_scope_preserves_the_raw_role_of_the_effective_assignment() {
        let db = Database::memory();
        let account = account();
        db.insert_account(&account).unwrap();
        let id = account.summary.id.clone();
        let receipts = db
            .upsert_mailbox_with_source(
                &id,
                "Receipts",
                &MailboxRole::Other,
                ROLE_SOURCE_NAME,
                Some(1),
                Some(1),
                Some(0),
                0,
            )
            .unwrap();
        db.upsert_mailbox_with_source(
            &id,
            "INBOX",
            &MailboxRole::Inbox,
            ROLE_SOURCE_NAME,
            Some(1),
            Some(1),
            Some(0),
            0,
        )
        .unwrap();
        db.set_folder_assignment(&id, "inbox", Some(receipts))
            .unwrap();

        let scoped = folders_in_scope(&db, &id, &[], true).unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].name, "Receipts");
        assert_eq!(scoped[0].role, MailboxRole::Other);
        db.prepare_mailbox_for_sync(
            &id,
            &scoped[0].name,
            &scoped[0].role,
            scoped[0].role_source,
            Some(1),
        )
        .unwrap();
        db.set_folder_assignment(&id, "inbox", None).unwrap();
        assert_eq!(db.mailbox_effective_role(&id, "Receipts").unwrap(), "other");
        assert_eq!(db.mailbox_effective_role(&id, "INBOX").unwrap(), "inbox");
    }

    #[test]
    fn server_search_marks_only_new_uids_in_the_effective_inbox_as_arrivals() {
        use super::search_arrival_uid;
        assert!(!search_arrival_uid(false, Some(50), 51));
        assert!(!search_arrival_uid(true, None, 51));
        assert!(!search_arrival_uid(true, Some(50), 49));
        assert!(search_arrival_uid(true, Some(50), 50));
    }

    // Failure cases for resume selection:
    // 1. A resume id missing from the folder list must error, not restart.
    // 2. Resuming at the last folder leaves nothing to search.
    // 3. No resume id searches every folder.
    // 4. An empty folder list has nothing to resume.
    // 5. A cut-short search never records a resume point.
    #[test]
    fn server_search_resume_skips_only_finished_folders() {
        use super::{folders_after_resume, resume_point};
        let folders = vec![
            (1, "INBOX".to_string()),
            (2, "Archive".to_string()),
            (3, "Sent".to_string()),
        ];
        let ids = |slice: &[(i64, String)]| slice.iter().map(|(id, _)| *id).collect::<Vec<_>>();
        assert_eq!(
            ids(folders_after_resume(&folders, None).unwrap()),
            [1, 2, 3]
        );
        assert_eq!(
            ids(folders_after_resume(&folders, Some(1)).unwrap()),
            [2, 3]
        );
        assert!(folders_after_resume(&folders, Some(3)).unwrap().is_empty());
        assert!(folders_after_resume(&folders, Some(99)).is_err());
        assert!(folders_after_resume(&[], None).unwrap().is_empty());
        assert!(folders_after_resume(&[], Some(1)).is_err());
        assert_eq!(resume_point(true, false, Some(2)), Some(2));
        assert_eq!(resume_point(true, true, Some(3)), None);
        assert_eq!(resume_point(false, false, Some(1)), None);
        assert_eq!(resume_point(true, false, None), None);
    }

    // Failure cases for the time budget:
    // 1. A single-mailbox search must keep the 30 s budget, not the ceiling.
    // 2. The first folder of an all-folder call gets the ceiling.
    // 3. Later folders of an all-folder call keep the 30 s budget.
    // 4. A single-mailbox cut must not record a resume point.
    // 5. A first-folder ceiling cut records that folder, so calls advance.
    // 6. A later-folder cut keeps the earlier resume point.
    #[test]
    fn server_search_time_budget_always_advances() {
        use super::{cut_resume_point, folder_limit};
        let now = tokio::time::Instant::now();
        let budget = now + std::time::Duration::from_secs(30);
        let ceiling = now + std::time::Duration::from_secs(120);
        assert_eq!(folder_limit(false, true, budget, ceiling), budget);
        assert_eq!(folder_limit(true, true, budget, ceiling), ceiling);
        assert_eq!(folder_limit(true, false, budget, ceiling), budget);
        assert_eq!(cut_resume_point(false, true, 7), None);
        assert_eq!(cut_resume_point(true, true, 7), Some(7));
        assert_eq!(cut_resume_point(true, false, 7), None);
    }

    // Synthetic deadline cases: no wall-clock sleep or 120-second wait.
    // A first-folder ceiling cut skips that folder; ordinary later cuts resume
    // from the last finished folder so the clipped folder is retried.
    #[test]
    fn server_search_cutoff_decisions_keep_skips_and_terminal_status() {
        use super::{cutoff_after_folder, SearchCutoff};

        assert_eq!(
            cutoff_after_folder(true, true, 1, None, true),
            SearchCutoff {
                resume_after_mailbox_id: Some(1),
                partial: true,
            }
        );
        assert_eq!(
            cutoff_after_folder(true, true, 3, Some(2), false),
            SearchCutoff {
                resume_after_mailbox_id: None,
                partial: true,
            },
            "a skipped final folder is terminal but remains partial"
        );
        assert_eq!(
            cutoff_after_folder(true, false, 3, Some(2), true),
            SearchCutoff {
                resume_after_mailbox_id: Some(2),
                partial: false,
            },
            "a normal budget cut retries the unfinished folder"
        );
        assert_eq!(
            cutoff_after_folder(false, true, 1, None, false),
            SearchCutoff {
                resume_after_mailbox_id: None,
                partial: false,
            }
        );
    }

    // Failure modes for the prefetch rule:
    // 1. A message just over 1 MiB is fetched whole instead of as a prefix.
    // 2. "Keep attachments offline" still fetches prefixes.
    // 3. A server that ignores the prefix request is parsed as partial (E5).
    #[test]
    fn partial_fetch_applies_only_above_one_mib_and_only_when_not_kept_offline() {
        use super::{body_fetch_for, response_is_partial, BodyFetch, PARTIAL_BODY_BYTES};
        const MIB: u64 = 1024 * 1024;
        assert_eq!(PARTIAL_BODY_BYTES, 256 * 1024);
        assert_eq!(body_fetch_for(MIB, false), BodyFetch::Full);
        assert_eq!(body_fetch_for(MIB + 1, false), BodyFetch::Partial);
        assert_eq!(body_fetch_for(MIB + 1, true), BodyFetch::Full);
        assert!(response_is_partial(BodyFetch::Partial, PARTIAL_BODY_BYTES));
        assert!(!response_is_partial(
            BodyFetch::Partial,
            PARTIAL_BODY_BYTES + 1
        ));
        assert!(!response_is_partial(BodyFetch::Full, 100));
    }

    // Failure modes for the body request:
    // 1. A partial request asks for the whole message.
    // 2. A full request is truncated below the message limit.
    #[test]
    fn body_query_requests_the_prefix_or_the_whole_message() {
        use super::{body_fetch_query_for, BodyFetch};
        assert_eq!(
            body_fetch_query_for("UID", BodyFetch::Partial),
            "(UID BODY.PEEK[]<0.262144>)"
        );
        assert_eq!(
            body_fetch_query_for("UID", BodyFetch::Full),
            format!(
                "(UID BODY.PEEK[]<0.{}>)",
                crate::mail::MAX_MESSAGE_BYTES + 1
            )
        );
    }
}

#[cfg(test)]
mod flag_scan_tests {
    use super::{flag_scan_window, plan_flag_scan, FlagScan, FLAG_WINDOW_UIDS};
    use time::{Duration, OffsetDateTime};

    fn now() -> OffsetDateTime {
        crate::date_time::parse_rfc3339("2026-11-08T12:00:00+00:00").unwrap()
    }

    #[test]
    fn nothing_due_skips_the_flag_scan() {
        let last_full = Some(now() - Duration::hours(1));
        assert_eq!(
            plan_flag_scan(false, false, last_full, now()),
            FlagScan::Skip
        );
    }

    #[test]
    fn first_due_scan_of_a_folder_is_full() {
        assert_eq!(plan_flag_scan(true, false, None, now()), FlagScan::Full);
    }

    #[test]
    fn due_scan_inside_a_day_is_windowed() {
        let last_full = Some(now() - Duration::hours(1));
        assert_eq!(
            plan_flag_scan(true, false, last_full, now()),
            FlagScan::Window
        );
        let just_under = Some(now() - Duration::hours(24) + Duration::seconds(1));
        assert_eq!(
            plan_flag_scan(true, false, just_under, now()),
            FlagScan::Window
        );
    }

    #[test]
    fn due_scan_after_a_day_is_full() {
        let exactly = Some(now() - Duration::hours(24));
        assert_eq!(plan_flag_scan(true, false, exactly, now()), FlagScan::Full);
        let old = Some(now() - Duration::hours(25));
        assert_eq!(plan_flag_scan(true, false, old, now()), FlagScan::Full);
    }

    #[test]
    fn explicit_get_mail_is_full_even_when_nothing_else_is_due() {
        let last_full = Some(now() - Duration::minutes(1));
        assert_eq!(
            plan_flag_scan(false, true, last_full, now()),
            FlagScan::Full
        );
        assert_eq!(plan_flag_scan(true, true, last_full, now()), FlagScan::Full);
    }

    #[test]
    fn future_full_scan_stamp_from_clock_skew_does_not_force_full_scans() {
        let future = Some(now() + Duration::hours(3));
        assert_eq!(plan_flag_scan(true, false, future, now()), FlagScan::Window);
    }

    #[test]
    fn window_keeps_the_newest_uids_in_ascending_order() {
        let uids: Vec<u32> = (1..=10).collect();
        assert_eq!(flag_scan_window(&uids, 3), &[8, 9, 10]);
    }

    #[test]
    fn window_returns_everything_when_the_folder_is_small() {
        let uids: Vec<u32> = (1..=5).collect();
        assert_eq!(flag_scan_window(&uids, 5), &[1, 2, 3, 4, 5]);
        assert_eq!(flag_scan_window(&uids, 50), &[1, 2, 3, 4, 5]);
    }

    #[test]
    fn window_is_empty_for_an_empty_folder_or_zero_limit() {
        assert!(flag_scan_window(&[], 10).is_empty());
        assert!(flag_scan_window(&[1, 2, 3], 0).is_empty());
    }

    #[test]
    fn default_window_matches_the_documented_size() {
        let uids: Vec<u32> = (1..=(FLAG_WINDOW_UIDS as u32 + 7)).collect();
        let window = flag_scan_window(&uids, FLAG_WINDOW_UIDS);
        assert_eq!(window.len(), FLAG_WINDOW_UIDS);
        assert_eq!(window.first(), Some(&8));
    }
}
