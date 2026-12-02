//! Failure-first coverage for the stable-readiness findings.

use crate::{
    db::Database,
    models::{
        AccountRecord, AccountSummary, BodyFormat, MailboxRole, ProviderKind, ServerConfig, TlsMode,
    },
};

fn account() -> AccountRecord {
    let server = ServerConfig {
        host: "imap.example.test".into(),
        port: 993,
        tls_mode: TlsMode::Tls,
        username: "fixture@example.test".into(),
        trusted_certificate: None,
    };
    AccountRecord {
        summary: AccountSummary {
            id: uuid::Uuid::new_v4().to_string(),
            provider: ProviderKind::Manual,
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
            notify_new_mail: true,
        },
        smtp: server.clone(),
        imap: server,
    }
}

// Failure modes: search-polluted legacy watermarks skip mail; beta databases
// stay polluted; repair re-notifies history, drops raw mail, or repeats on reopen.
#[test]
fn audit_migration_repairs_legacy_and_beta_watermarks_without_erasing_mail() {
    for version in [46, 47, 48] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mail.sqlite3");
        let original = account();
        let mailbox_id;
        {
            let db = Database::open(&path).unwrap();
            db.insert_account(&original).unwrap();
            mailbox_id = db
                .upsert_mailbox(
                    &original.summary.id,
                    "INBOX",
                    &MailboxRole::Inbox,
                    Some(7),
                    Some(101),
                    Some(2),
                    100,
                )
                .unwrap();
            let conn = db.conn().unwrap();
            conn.execute(
                "INSERT INTO messages(account_id,mailbox_id,uid,received_at,raw_message)
                 VALUES(?1,?2,100,'2026-11-01T00:00:00Z',x'6d61696c'),
                       (?1,?2,500,'2026-11-02T00:00:00Z',x'686974')",
                rusqlite::params![original.summary.id, mailbox_id],
            )
            .unwrap();
            conn.execute(
                "UPDATE mailboxes SET synced_max_uid=500 WHERE id=?1",
                [mailbox_id],
            )
            .unwrap();
            // Build a real prior-schema shape, not merely a version label.
            conn.execute_batch("ALTER TABLE mailboxes DROP COLUMN sync_repair_uid_next;")
                .unwrap();
            if version == 46 {
                conn.execute_batch(
                    "ALTER TABLE mailboxes DROP COLUMN synced_max_uid;
                    ALTER TABLE mailboxes DROP COLUMN is_all_mail;
                    ALTER TABLE accounts DROP COLUMN provider_id;",
                )
                .unwrap();
            }
            conn.pragma_update(None, "user_version", version).unwrap();
        }
        {
            let db = Database::open(&path).unwrap();
            assert_eq!(db.synced_max_uid(mailbox_id).unwrap(), 0);
            assert_eq!(db.sync_repair_uid_next(mailbox_id).unwrap(), Some(101));
            let conn = db.conn().unwrap();
            let bytes: Vec<u8> = conn
                .query_row(
                    "SELECT raw_message FROM messages WHERE uid=100",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(bytes, b"mail");
            drop(conn);
            db.advance_synced_max_uid(mailbox_id, 500).unwrap();
            db.finish_sync_repair(mailbox_id).unwrap();
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(db.synced_max_uid(mailbox_id).unwrap(), 500);
        assert_eq!(db.sync_repair_uid_next(mailbox_id).unwrap(), None);
    }
}

// Failure modes: a rename/reused name or connection edit between APPEND batches
// redirects mail; another account's mailbox passes validation.
#[test]
fn audit_import_revalidates_account_and_mailbox_before_every_batch() {
    let db = Database::memory();
    let original = account();
    db.insert_account(&original).unwrap();
    let id = db
        .upsert_mailbox(
            &original.summary.id,
            "Import",
            &MailboxRole::Other,
            Some(7),
            Some(1),
            Some(0),
            0,
        )
        .unwrap();
    let validate =
        || crate::commands::import_export::validate_import_target(&db, &original, id, "Import");
    assert!(validate().is_ok());
    db.rename_mailbox_local(&original.summary.id, "Import", "Renamed")
        .unwrap();
    assert!(validate().is_err());
    db.upsert_mailbox(
        &original.summary.id,
        "Import",
        &MailboxRole::Other,
        Some(8),
        Some(1),
        Some(0),
        0,
    )
    .unwrap();
    assert!(validate().is_err());
    db.rename_mailbox_local(&original.summary.id, "Renamed", "Restored")
        .unwrap();
    let mut changed = original.imap.clone();
    changed.port = 1993;
    db.save_account_connection(&original.summary.id, &changed, &original.smtp, false)
        .unwrap();
    assert!(
        crate::commands::import_export::validate_import_target(&db, &original, id, "Restored")
            .is_err()
    );
    let mut other = account();
    other.summary.email = "other@example.test".into();
    db.insert_account(&other).unwrap();
    assert!(
        crate::commands::import_export::validate_import_target(&db, &other, id, "Restored")
            .is_err()
    );
}

// Failure modes: the first real arrival in an empty Inbox is treated as
// history; repair skips gaps or marks old search hits as new arrivals.
#[tokio::test]
async fn audit_sync_empty_inbox_and_repair_record_only_real_arrivals() {
    use crate::mail::{self, sync::SyncScope};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let delivered = Arc::new(AtomicBool::new(false));
    let marker = delivered.clone();
    let (port, _, server) = mail::test_tls::spawn_imap_server(move |tag, verb, _args| {
        let count = if marker.load(Ordering::SeqCst) { 3 } else { 0 };
        let reply = match verb {
            "CAPABILITY" => format!("* CAPABILITY IMAP4rev1\r\n{tag} OK done\r\n"),
            "STATUS" => format!("* STATUS INBOX (MESSAGES {count} UNSEEN {count} UIDNEXT {} UIDVALIDITY 7)\r\n{tag} OK done\r\n", if count == 0 { 1 } else { 502 }),
            "EXAMINE" | "SELECT" => format!("* {count} EXISTS\r\n* OK [UIDVALIDITY 7] valid\r\n* OK [UIDNEXT {}] next\r\n* FLAGS (\\Seen \\Flagged)\r\n{tag} OK done\r\n", if count == 0 { 1 } else { 502 }),
            "UID" => {
                let args = _args.to_ascii_uppercase();
                if args.starts_with("UID SEARCH") {
                    format!("* SEARCH{}\r\n{tag} OK done\r\n", if count == 0 { "" } else { " 101 500 501" })
                } else if args.starts_with("UID FETCH") {
                    let mut response = String::new();
                    for (seq, uid) in [(1, 101), (2, 500), (3, 501)] {
                        response.push_str(&format!("* {seq} FETCH (UID {uid} FLAGS () RFC822.SIZE 80 INTERNALDATE \"01-Dec-2026 00:00:00 +0000\" ENVELOPE (\"Tue, 1 Dec 2026 00:00:00 +0000\" \"Fixture\" ((NIL NIL \"sender\" \"example.test\")) NIL NIL ((NIL NIL \"fixture\" \"example.test\")) NIL NIL NIL \"<m{uid}@example.test>\"))\r\n"));
                    }
                    response + &format!("{tag} OK done\r\n")
                } else { format!("{tag} OK done\r\n") }
            }
            _ => format!("{tag} OK done\r\n"),
        };
        Box::pin(async move { Some(reply.into_bytes()) })
    }).await;
    let mut original = account();
    original.summary.provider = ProviderKind::ProtonBridge;
    original.imap.host = "127.0.0.1".into();
    original.imap.port = port;
    original.imap.trusted_certificate = Some(mail::test_tls::CERT_PEM.into());
    let db = Database::memory();
    db.insert_account(&original).unwrap();
    let id = db
        .upsert_mailbox(
            &original.summary.id,
            "INBOX",
            &MailboxRole::Inbox,
            Some(7),
            None,
            None,
            0,
        )
        .unwrap();
    struct Quick;
    impl mail::sync::SyncHooks for Quick {
        fn quick(&self) -> bool {
            true
        }
        fn contended(&self) -> bool {
            false
        }
        async fn yield_account(&mut self) {}
        fn progress(&mut self, _folder: &str) {}
    }
    let policy = crate::models::CachePolicy::default();
    mail::sync::sync_account_scoped(
        &db,
        &original,
        "fixture",
        &policy,
        SyncScope::Folders(vec!["INBOX".into()]),
        &mut Quick,
    )
    .await
    .unwrap();
    delivered.store(true, Ordering::SeqCst);
    mail::sync::sync_account_scoped(
        &db,
        &original,
        "fixture",
        &policy,
        SyncScope::Folders(vec!["INBOX".into()]),
        &mut Quick,
    )
    .await
    .unwrap();
    assert_eq!(
        db.pending_rule_arrival_ids(&original.summary.id)
            .unwrap()
            .len(),
        3
    );
    assert!(db
        .consume_new_mail_arrival(&original.summary.id)
        .unwrap()
        .is_some());
    assert!(db
        .consume_new_mail_arrival(&original.summary.id)
        .unwrap()
        .is_none());
    db.conn()
        .unwrap()
        .execute_batch(&format!(
            "DELETE FROM messages; UPDATE mailboxes SET synced_max_uid=0,
         sync_repair_uid_next=501, uid_next=NULL WHERE id={id};"
        ))
        .unwrap();
    mail::sync::sync_account_scoped(
        &db,
        &original,
        "fixture",
        &policy,
        SyncScope::Folders(vec!["INBOX".into()]),
        &mut Quick,
    )
    .await
    .unwrap();
    assert_eq!(db.list_messages(id, None, 10).unwrap().items.len(), 3);
    assert_eq!(
        db.pending_rule_arrival_ids(&original.summary.id)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(db.synced_max_uid(id).unwrap(), 501);
    assert_eq!(db.sync_repair_uid_next(id).unwrap(), None);
    mail::pool::forget(&original.summary.id);
    server.abort();
}
