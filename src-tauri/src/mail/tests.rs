use super::connect::connect_imap;
use super::icloud::{extract_tag_value, icloud_follow_up_url, is_allowed_icloud_principal_host};
use super::parse::{
    attachment_id, decode_imap_text, normalize_rfc_message_id, parse_message,
    validate_mime_resource_shape,
};
use super::remote_drafts::parse_remote_draft;
use super::send::{build_message, message_envelope};
use super::*;
use crate::db::{CachedMessage, Database};
use crate::models::{
    AccountRecord, AccountSetupRequest, AccountSummary, CachePolicy, ComposeAttachment,
    ComposeDraft, MailboxRole, ProviderKind, RuleAction, SearchQuery, ServerConfig, TlsMode,
};
use futures_util::TryStreamExt;
use std::time::Duration;
use tokio::sync::Notify;

#[test]
fn expunge_reconciliation_uses_authoritative_uids_without_a_saved_modseq() {
    use super::qresync::VanishedPlan;
    use super::sync::should_reconcile_expunges;

    // Failure modes: CONDSTORE without a prior MODSEQ skips removal, a
    // complete VANISHED result causes needless fallback, or a purged UID
    // generation deletes rows from the new mailbox identity.
    assert!(should_reconcile_expunges(true, false, None, None, true));
    assert!(should_reconcile_expunges(
        true,
        false,
        Some(10),
        Some(&VanishedPlan::Fallback),
        true
    ));
    assert!(!should_reconcile_expunges(
        true,
        false,
        Some(10),
        Some(&VanishedPlan::Apply(vec![2, 3])),
        true
    ));
    assert!(!should_reconcile_expunges(true, false, None, None, false));
    assert!(!should_reconcile_expunges(true, true, None, None, true));
}

// Failure scenarios for the populated recovery fixture:
// - nested and modified-UTF-7 folder names disappear or are decoded incorrectly
// - advertised UTF8=ACCEPT is enabled before quoted UTF-8 responses parse safely
// - prior-version encoded names orphan IDs, roles, drafts, UIDs, or queued operations
// - hierarchical rename fails to encode decoded non-ASCII mailbox names
// - a reconnect reuses stale UIDs after the server changes UIDVALIDITY
// - a non-ASCII move commits its COPY but drops the tagged response
// - a draft APPEND commits but drops its tagged response, so retry uploads another copy
// - an interrupted COPY leaves newer source flags that must reach the destination before expunge
// - stale destination identity, failed STORE, or untrusted full-body FETCH must keep the source
#[tokio::test]
#[ignore = "requires npm run test:mail-integration"]
async fn bridge_recovery_protocol_integration() {
    let mut recovery_findings = Vec::<(&'static str, bool)>::new();
    let certificate = std::fs::read_to_string(
        std::env::var("POSTAL_SNAP_MAIL_TEST_CA_CERT").expect("fixture certificate required"),
    )
    .unwrap();
    let server = |name: &str| ServerConfig {
        host: "127.0.0.1".into(),
        port: std::env::var(name)
            .unwrap_or_else(|_| panic!("missing fixture port {name}"))
            .parse()
            .unwrap(),
        tls_mode: TlsMode::Tls,
        username: "fixture@example.test".into(),
        trusted_certificate: Some(certificate.clone()),
    };
    let account = AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            id: "bridge-recovery-fixture".into(),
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
            default_body_format: crate::models::BodyFormat::Plain,
        },
        imap: server("POSTAL_SNAP_BRIDGE_IMAP_RECOVERY"),
        smtp: server("POSTAL_SNAP_BRIDGE_SMTP_RECOVERY"),
    };
    let password = "fixture-password";
    let db = Database::memory();
    db.insert_account(&account).unwrap();

    sync_account(
        &db,
        &account,
        password,
        &CachePolicy::default(),
        &mut Uncontended,
    )
    .await
    .unwrap();
    let folders = db.list_mailboxes(&account.summary.id).unwrap();
    let localized = folders
        .iter()
        .find(|folder| folder.name == "Projects/日本語")
        .unwrap_or_else(|| {
            panic!(
                "nested modified-UTF-7 folder should keep its Unicode name: {:?}",
                folders
                    .iter()
                    .map(|folder| &folder.name)
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(localized.total_count, 1);
    let localized_rows = db.list_messages(localized.id, None, 10).unwrap().items;
    assert_eq!(localized_rows.len(), 1);
    assert_eq!(localized_rows[0].subject, "Project fixture");

    let mut legacy_account = account.clone();
    legacy_account.summary.id = "bridge-legacy-cache-fixture".into();
    legacy_account.summary.email = "legacy@example.test".into();
    let legacy_dir = tempfile::tempdir().unwrap();
    let legacy_path = legacy_dir.path().join("legacy-mail.sqlite");
    let legacy_db = Database::open(&legacy_path).unwrap();
    legacy_db.insert_account(&legacy_account).unwrap();
    let legacy_japanese_wire = super::utf7::encode("Projects/日本語");
    let legacy_ampersand_wire = super::utf7::encode("&ZeVnLIqe-");
    let legacy_japanese_id = legacy_db
        .upsert_mailbox_with_source(
            &legacy_account.summary.id,
            &legacy_japanese_wire,
            &MailboxRole::Other,
            "name",
            Some(1),
            Some(2),
            Some(0),
            1,
        )
        .unwrap();
    let legacy_ampersand_id = legacy_db
        .upsert_mailbox_with_source(
            &legacy_account.summary.id,
            &legacy_ampersand_wire,
            &MailboxRole::Other,
            "name",
            Some(1),
            Some(2),
            Some(0),
            1,
        )
        .unwrap();
    legacy_db
        .set_mailbox_listing(legacy_japanese_id, Some("/"))
        .unwrap();
    legacy_db
        .set_mailbox_listing(legacy_ampersand_id, Some("/"))
        .unwrap();
    let legacy_message = |uid, subject: &str| CachedMessage {
        uid,
        internal_at: None,
        message_id: Some(format!("<legacy-{uid}@example.test>")),
        subject: subject.into(),
        sender_name: "Fixture".into(),
        sender_address: "fixture@example.test".into(),
        recipients: "legacy@example.test".into(),
        received_at: "2026-01-01T12:00:00Z".into(),
        preview: "Legacy cached message".into(),
        is_read: false,
        is_starred: false,
        size: 48,
        to: vec!["legacy@example.test".into()],
        cc: vec![],
        bcc: vec![],
        reply_to: None,
        thread_parent: None,
        text_body: "Legacy cached message".into(),
        html_body: None,
        attachments: vec![],
        raw_message: format!("Subject: {subject}\\r\\n\\r\\nLegacy cached message").into_bytes(),
        has_attachments: false,
        is_answered: false,
        is_forwarded: false,
        has_calendar: false,
        calendar_json: None,
        list_unsubscribe: None,
        list_unsubscribe_post: None,
        importance: String::new(),
        disposition_to: String::new(),
    };
    legacy_db
        .upsert_message(
            &legacy_account.summary.id,
            legacy_japanese_id,
            &legacy_message(1, "Legacy Japanese cache"),
        )
        .unwrap();
    legacy_db
        .upsert_message(
            &legacy_account.summary.id,
            legacy_ampersand_id,
            &legacy_message(1, "Legacy ampersand cache"),
        )
        .unwrap();
    let legacy_japanese_message_id = legacy_db
        .message_summary_by_uid(legacy_japanese_id, 1)
        .unwrap()
        .unwrap()
        .id;
    let legacy_ampersand_message_id = legacy_db
        .message_summary_by_uid(legacy_ampersand_id, 1)
        .unwrap()
        .unwrap()
        .id;
    legacy_db
        .set_folder_assignment(
            &legacy_account.summary.id,
            "sent",
            Some(legacy_ampersand_id),
        )
        .unwrap();
    let legacy_draft = ComposeDraft {
        id: None,
        account_id: legacy_account.summary.id.clone(),
        from: None,
        to: vec![legacy_account.summary.email.clone()],
        cc: vec![],
        bcc: vec![],
        subject: "Legacy remote draft".into(),
        html_body: String::new(),
        text_body: "Legacy remote draft body".into(),
        attachments: vec![],
        in_reply_to: None,
        references: None,
        send_at: None,
        body_format: crate::models::BodyFormat::Plain,
        source_message_id: None,
        source_kind: None,
        include_signature: true,
        importance: String::new(),
        request_receipt: false,
        reply_to: None,
    };
    let legacy_draft_id = legacy_db.save_draft(&legacy_draft).unwrap();
    legacy_db
            .conn()
            .unwrap()
            .execute(
                "UPDATE drafts SET remote_mailbox=?2,remote_uid=9,remote_uid_validity=1,sync_state='synced' WHERE id=?1",
                rusqlite::params![legacy_draft_id, legacy_japanese_wire],
            )
            .unwrap();
    legacy_db
        .queue_operation(
            &legacy_account.summary.id,
            "flags",
            &serde_json::json!({"mailbox": legacy_japanese_wire, "uid": 1, "read": true}),
            Some("legacy-utf7-flags"),
        )
        .unwrap();
    legacy_db
            .queue_operation(
                &legacy_account.summary.id,
                "move",
                &serde_json::json!({"source": legacy_japanese_wire, "destination": legacy_ampersand_wire, "uid": 1}),
                Some("legacy-utf7-move"),
            )
            .unwrap();
    legacy_db
        .queue_operation(
            &legacy_account.summary.id,
            "keyword",
            &serde_json::json!({"mailbox": legacy_japanese_wire, "uid": 1, "keyword": "fixture"}),
            Some("legacy-utf7-keyword"),
        )
        .unwrap();
    legacy_db
        .conn()
        .unwrap()
        .execute(
            "INSERT INTO filter_rules(id,account_id,name,field,contains,action,target_mailbox,enabled,position)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            rusqlite::params![
                "legacy-folder-target",
                legacy_account.summary.id,
                "Legacy folder target",
                "subject",
                "fixture",
                "move_mailbox",
                legacy_japanese_wire,
                1,
                0
            ],
        )
        .unwrap();
    drop(legacy_db);
    let old_connection = rusqlite::Connection::open(&legacy_path).unwrap();
    old_connection
        .pragma_update(None, "user_version", 22)
        .unwrap();
    drop(old_connection);
    let legacy_db = Database::open(&legacy_path).unwrap();
    let migrated_schema_version: u32 = legacy_db
        .conn()
        .unwrap()
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    recovery_findings.push((
        "legacy mailbox cache migration runs before mailbox sync",
        migrated_schema_version == crate::db::CURRENT_SCHEMA_VERSION
            && legacy_db
                .mailbox_id_for_name(&legacy_account.summary.id, "Projects/日本語")
                .unwrap()
                == Some(legacy_japanese_id)
            && legacy_db
                .mailbox_id_for_name(&legacy_account.summary.id, "&ZeVnLIqe-")
                .unwrap()
                == Some(legacy_ampersand_id),
    ));
    recovery_findings.push((
        "legacy message IDs survive startup migration before sync",
        legacy_db
            .message_summary_by_uid(legacy_japanese_id, 1)
            .unwrap()
            .is_some_and(|message| message.id == legacy_japanese_message_id)
            && legacy_db
                .message_summary_by_uid(legacy_ampersand_id, 1)
                .unwrap()
                .is_some_and(|message| message.id == legacy_ampersand_message_id),
    ));
    recovery_findings.push((
        "legacy UID generation survives while startup schedules gap repair",
        legacy_db
            .mailbox_sync_meta(legacy_japanese_id)
            .unwrap()
            .uid_validity
            == Some(1)
            && legacy_db
                .mailbox_sync_meta(legacy_japanese_id)
                .unwrap()
                .uid_next
                .is_none()
            && legacy_db.sync_repair_uid_next(legacy_japanese_id).unwrap() == Some(2),
    ));
    recovery_findings.push((
        "legacy folder assignment survives startup migration before sync",
        legacy_db
            .folder_assignments(&legacy_account.summary.id)
            .unwrap()
            .iter()
            .any(|assignment| {
                assignment.role == "sent" && assignment.mailbox_id == Some(legacy_ampersand_id)
            }),
    ));
    recovery_findings.push((
        "legacy remote draft target is decoded before sync",
        legacy_db
            .conn()
            .unwrap()
            .query_row(
                "SELECT remote_mailbox FROM drafts WHERE id=?1",
                [&legacy_draft_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .unwrap()
            .as_deref()
            == Some("Projects/日本語"),
    ));
    recovery_findings.push((
        "legacy filter target is decoded before sync",
        legacy_db
            .list_filter_rules(&legacy_account.summary.id)
            .unwrap()
            .iter()
            .find(|rule| rule.id == "legacy-folder-target")
            .is_some_and(|rule| {
                rule.field == "subject"
                    && rule.contains == "fixture"
                    && rule.action == "move_mailbox"
                    && rule.target_mailbox.as_deref() == Some("Projects/日本語")
                    && rule.actions
                        == vec![RuleAction {
                            kind: "move_mailbox".into(),
                            target_mailbox: Some("Projects/日本語".into()),
                            flag_color: None,
                        }]
            }),
    ));
    let startup_queued = legacy_db
        .queued_operations(&legacy_account.summary.id)
        .unwrap()
        .into_iter()
        .map(|(_, kind, payload)| {
            (
                kind,
                serde_json::from_str::<serde_json::Value>(&payload).unwrap(),
            )
        })
        .collect::<Vec<_>>();
    recovery_findings.push((
        "legacy queued move and flag targets are decoded before sync",
        startup_queued.len() == 3
            && startup_queued
                .iter()
                .all(|(kind, value)| match kind.as_str() {
                    "flags" => value["mailbox"] == "Projects/日本語",
                    "keyword" => value["mailbox"] == "Projects/日本語",
                    "move" => {
                        value["source"] == "Projects/日本語" && value["destination"] == "&ZeVnLIqe-"
                    }
                    _ => false,
                }),
    ));
    let legacy_sync = sync_account(
        &legacy_db,
        &legacy_account,
        password,
        &CachePolicy::default(),
        &mut Uncontended,
    )
    .await;
    recovery_findings.push(("legacy cache sync completes", legacy_sync.is_ok()));
    let legacy_japanese_canonical = legacy_db
        .mailbox_id_for_name(&legacy_account.summary.id, "Projects/日本語")
        .unwrap();
    let legacy_ampersand_canonical = legacy_db
        .mailbox_id_for_name(&legacy_account.summary.id, "&ZeVnLIqe-")
        .unwrap();
    recovery_findings.push((
        "legacy non-ASCII mailbox ID survives name normalization",
        legacy_japanese_canonical == Some(legacy_japanese_id),
    ));
    recovery_findings.push((
        "legacy escaped-ampersand mailbox ID survives name normalization",
        legacy_ampersand_canonical == Some(legacy_ampersand_id),
    ));
    let canonical_japanese_message = legacy_japanese_canonical
        .and_then(|id| legacy_db.message_summary_by_uid(id, 1).ok().flatten());
    let canonical_ampersand_message = legacy_ampersand_canonical
        .and_then(|id| legacy_db.message_summary_by_uid(id, 1).ok().flatten());
    recovery_findings.push((
        "legacy cached message remains attached to its mailbox",
        canonical_japanese_message
            .as_ref()
            .is_some_and(|message| message.id == legacy_japanese_message_id),
    ));
    recovery_findings.push((
        "legacy escaped-ampersand message remains attached to its mailbox",
        canonical_ampersand_message
            .as_ref()
            .is_some_and(|message| message.id == legacy_ampersand_message_id),
    ));
    let legacy_uid_state =
        legacy_japanese_canonical.and_then(|id| legacy_db.mailbox_sync_meta(id).ok());
    recovery_findings.push((
        "legacy UIDVALIDITY and UIDNEXT remain attached to the mailbox",
        legacy_uid_state
            .as_ref()
            .is_some_and(|meta| meta.uid_validity == Some(1) && meta.uid_next == Some(2)),
    ));
    let legacy_assignment = legacy_db
        .folder_assignments(&legacy_account.summary.id)
        .unwrap()
        .into_iter()
        .find(|assignment| assignment.role == "sent");
    recovery_findings.push((
        "legacy folder override retains its mailbox ID",
        legacy_assignment
            .as_ref()
            .is_some_and(|assignment| assignment.mailbox_id == legacy_ampersand_canonical),
    ));
    let legacy_draft_mailbox = legacy_db
        .conn()
        .unwrap()
        .query_row(
            "SELECT remote_mailbox FROM drafts WHERE id=?1",
            [&legacy_draft_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .unwrap();
    recovery_findings.push((
        "legacy remote draft tracking uses normalized mailbox name",
        legacy_draft_mailbox.as_deref() == Some("Projects/日本語"),
    ));
    let queued = legacy_db
        .queued_operations(&legacy_account.summary.id)
        .unwrap()
        .into_iter()
        .map(|(_, kind, payload)| {
            (
                kind,
                serde_json::from_str::<serde_json::Value>(&payload).unwrap(),
            )
        })
        .collect::<Vec<_>>();
    let queued_names_preserved = queued.len() == 3
        && queued.iter().all(|(kind, value)| match kind.as_str() {
            "flags" => value["mailbox"] == "Projects/日本語",
            "keyword" => value["mailbox"] == "Projects/日本語",
            "move" => value["source"] == "Projects/日本語" && value["destination"] == "&ZeVnLIqe-",
            _ => false,
        });
    recovery_findings.push((
        "legacy queued move and flag targets are normalized, not dropped",
        queued_names_preserved,
    ));

    let mut utf8_account = account.clone();
    utf8_account.summary.id = "bridge-utf8-fixture".into();
    utf8_account.imap = server("POSTAL_SNAP_BRIDGE_IMAP_UTF8");
    utf8_account.smtp = server("POSTAL_SNAP_BRIDGE_SMTP_UTF8");
    let utf8_db = Database::memory();
    utf8_db.insert_account(&utf8_account).unwrap();
    sync_account(
        &utf8_db,
        &utf8_account,
        password,
        &CachePolicy::default(),
        &mut Uncontended,
    )
    .await
    .unwrap();
    let advertised_folders = utf8_db.list_mailboxes(&utf8_account.summary.id).unwrap();
    let utf8_folder = advertised_folders
        .iter()
        .find(|folder| folder.name == "Projects/日本語");
    let ampersand_folder = advertised_folders
        .iter()
        .find(|folder| folder.name == "&ZeVnLIqe-");
    recovery_findings.push((
        "advertised UTF8=ACCEPT falls back to modified UTF-7 without name corruption",
        utf8_folder.is_some()
            && ampersand_folder.is_some()
            && utf8_folder.map(|folder| folder.id) != ampersand_folder.map(|folder| folder.id),
    ));
    if let Some(utf8_folder) = utf8_folder {
        assert_eq!(utf8_folder.total_count, 1);
        assert_eq!(
            utf8_db
                .list_messages(utf8_folder.id, None, 10)
                .unwrap()
                .items[0]
                .subject,
            "UTF8 fixture"
        );
    }
    if let Some(ampersand_folder) = ampersand_folder {
        assert_eq!(ampersand_folder.total_count, 1);
        assert_eq!(
            utf8_db
                .list_messages(ampersand_folder.id, None, 10)
                .unwrap()
                .items[0]
                .subject,
            "Literal ampersand fixture"
        );
    }
    pool::forget(&utf8_account.summary.id);
    let parent_folder = db
        .mailbox_id_for_name(&account.summary.id, "Projects")
        .unwrap()
        .expect("parent folder should be cached");
    assert_eq!(
        db.server_folder_role(parent_folder).unwrap(),
        crate::models::MailboxRole::Other
    );
    super::rename_folder(&account, password, "Projects", "Plan & Roadmap")
        .await
        .expect("hierarchical rename should encode both mailbox names");
    db.rename_mailbox_local(&account.summary.id, "Projects", "Plan & Roadmap")
        .unwrap();
    pool::forget(&account.summary.id);
    sync_account(
        &db,
        &account,
        password,
        &CachePolicy::default(),
        &mut Uncontended,
    )
    .await
    .unwrap();
    let renamed = db
        .list_mailboxes(&account.summary.id)
        .unwrap()
        .into_iter()
        .find(|folder| folder.name == "Plan & Roadmap/日本語")
        .unwrap_or_else(|| {
            panic!(
                "renamed subtree should retain its non-ASCII child: {:?}",
                db.list_mailboxes(&account.summary.id)
                    .unwrap()
                    .iter()
                    .map(|folder| &folder.name)
                    .collect::<Vec<_>>()
            )
        });
    let renamed_rows = db.list_messages(renamed.id, None, 10).unwrap().items;
    assert_eq!(renamed_rows.len(), 1);
    assert_eq!(renamed_rows[0].subject, "Project fixture");
    let search = server_search(
        &db,
        &account,
        password,
        &SearchQuery {
            account_id: account.summary.id.clone(),
            mailbox_id: Some(renamed.id),
            text: "subject:Project".into(),
            all_folders: false,
            resume_after_mailbox_id: None,
            limit: 10,
        },
        &mut Uncontended,
    )
    .await
    .unwrap();
    assert_eq!(
        search.messages.len(),
        1,
        "search should select the renamed wire name"
    );
    let inbox = folders
        .iter()
        .find(|folder| folder.name == "INBOX")
        .unwrap();
    let original = db.list_messages(inbox.id, None, 10).unwrap().items[0].clone();
    assert_eq!(
        db.mailbox_uid_validity(&account.summary.id, "INBOX")
            .unwrap(),
        Some(1)
    );

    pool::forget(&account.summary.id);
    let mut session = connect_imap(&account.imap, password).await.unwrap();
    session
        .run_command_and_check_ok("XFIXTURERESTART")
        .await
        .unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if session.noop().await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok());
    let mut reconnected = false;
    for _ in 0..40 {
        if let Ok(mut fresh) = connect_imap(&account.imap, password).await {
            fresh.logout().await.unwrap();
            reconnected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        reconnected,
        "fixture should accept a fresh connection after restart"
    );

    sync_account(
        &db,
        &account,
        password,
        &CachePolicy::default(),
        &mut Uncontended,
    )
    .await
    .unwrap();
    assert_eq!(
        db.mailbox_uid_validity(&account.summary.id, "INBOX")
            .unwrap(),
        Some(2)
    );
    let inbox = db
        .mailbox_id_for_name(&account.summary.id, "INBOX")
        .unwrap()
        .unwrap();
    let refreshed = db.list_messages(inbox, None, 10).unwrap().items;
    assert_eq!(refreshed.len(), 1, "old-generation cache must be purged");
    assert_eq!(refreshed[0].uid, original.uid);
    assert_eq!(refreshed[0].subject, "After reconnect");

    let renamed = db
        .mailbox_id_for_name(&account.summary.id, "Plan & Roadmap/日本語")
        .unwrap()
        .unwrap();
    let renamed_message = db.list_messages(renamed, None, 10).unwrap().items[0].clone();
    super::set_remote_flags(
        &account,
        password,
        "Plan & Roadmap/日本語",
        renamed_message.uid,
        Some(2),
        Some(true),
        Some(true),
        None,
    )
    .await
    .expect("fixture source flags should be set before the interrupted copy");
    let moved = super::move_remote(
        &account,
        password,
        "Plan & Roadmap/日本語",
        "Archive/受信",
        renamed_message.uid,
        Some(2),
        super::MoveOptions {
            message_id: renamed_message.message_id.as_deref(),
            dedupe_existing: false,
            replay_flags: None,
            junk_keyword: None,
        },
    )
    .await
    .expect_err("the fixture commits COPY then interrupts its reply");
    assert!(
        !moved.terminal,
        "an ambiguous disconnect must remain retryable"
    );
    super::set_remote_flags(
        &account,
        password,
        "Plan & Roadmap/日本語",
        renamed_message.uid,
        Some(2),
        Some(false),
        Some(false),
        None,
    )
    .await
    .expect("newer source flags should be applied after the interrupted copy");
    super::move_remote(
        &account,
        password,
        "Plan & Roadmap/日本語",
        "Archive/受信",
        renamed_message.uid,
        Some(2),
        super::MoveOptions {
            message_id: renamed_message.message_id.as_deref(),
            dedupe_existing: true,
            replay_flags: Some(super::MoveReplayFlags {
                is_read: Some(false),
                is_starred: Some(false),
                ..Default::default()
            }),
            junk_keyword: None,
        },
    )
    .await
    .expect("replay should recognize the already-copied message");

    let mut replay_session = connect_imap(&account.imap, password).await.unwrap();
    replay_session
        .run_command_and_check_ok("XFIXTUREARMREPLAY")
        .await
        .unwrap();
    replay_session.logout().await.unwrap();

    super::copy_remote(
        &account,
        password,
        "ReplayCopySource",
        "ReplayCopyDestination",
        1,
        Some(2),
        super::CopyOptions {
            message_id: Some("<replay-copy-collision@example.test>"),
            dedupe_existing: true,
        },
    )
    .await
    .expect("a reused Message-ID with different content must still be copied");
    super::move_remote(
        &account,
        password,
        "ReplayDistinctSource",
        "ReplayDistinctDestination",
        1,
        Some(2),
        super::MoveOptions {
            message_id: Some("<replay-move-collision@example.test>"),
            dedupe_existing: true,
            replay_flags: None,
            junk_keyword: None,
        },
    )
    .await
    .expect("a reused Message-ID with different content must still be moved");
    assert!(
        super::move_remote(
            &account,
            password,
            "ReplayFailureSource",
            "ReplayFailureDestination",
            1,
            Some(2),
            super::MoveOptions {
                message_id: Some("<replay-flag-failure@example.test>"),
                dedupe_existing: true,
                replay_flags: Some(super::MoveReplayFlags {
                    is_read: Some(false),
                    is_starred: Some(false),
                    ..Default::default()
                }),
                junk_keyword: None,
            },
        )
        .await
        .is_err(),
        "a failed destination flag update must prevent source expunge"
    );
    for (source, destination, message_id, flags) in [
        (
            "ReplaySizeSource",
            "ReplaySizeDestination",
            "<replay-size-mismatch@example.test>",
            None,
        ),
        (
            "ReplayUidSource",
            "ReplayUidDestination",
            "<replay-uid-mismatch@example.test>",
            None,
        ),
        (
            "ReplayGenerationSource",
            "ReplayGenerationDestination",
            "<replay-generation-change@example.test>",
            Some(super::MoveReplayFlags {
                is_read: Some(true),
                is_starred: Some(true),
                ..Default::default()
            }),
        ),
    ] {
        let error = super::move_remote(
            &account,
            password,
            source,
            destination,
            1,
            Some(2),
            super::MoveOptions {
                message_id: Some(message_id),
                dedupe_existing: true,
                replay_flags: flags,
                junk_keyword: None,
            },
        )
        .await
        .expect_err("untrusted content or changed destination identity must keep the source");
        assert!(
            !error.terminal,
            "uncertain destination evidence must remain retryable"
        );
    }

    super::move_remote(
        &account,
        password,
        "INBOX",
        "Archive",
        refreshed[0].uid,
        Some(2),
        super::MoveOptions {
            message_id: refreshed[0].message_id.as_deref(),
            dedupe_existing: false,
            replay_flags: None,
            junk_keyword: None,
        },
    )
    .await
    .expect("unrelated move should still complete");
    pool::forget(&account.summary.id);
    let mut session = connect_imap(&account.imap, password).await.unwrap();
    assert_eq!(
        session.status("INBOX", "(MESSAGES)").await.unwrap().exists,
        0
    );
    assert_eq!(
        session
            .status("Archive", "(MESSAGES)")
            .await
            .unwrap()
            .exists,
        1
    );
    assert_eq!(
        session
            .status(&super::utf7::encode("Plan & Roadmap/日本語"), "(MESSAGES)")
            .await
            .unwrap()
            .exists,
        0
    );
    assert_eq!(
        session
            .status(&super::utf7::encode("Archive/受信"), "(MESSAGES)")
            .await
            .unwrap()
            .exists,
        1
    );
    for (mailbox, expected) in [
        ("ReplayCopySource", 1),
        ("ReplayCopyDestination", 2),
        ("ReplayDistinctSource", 0),
        ("ReplayDistinctDestination", 2),
        ("ReplayFailureSource", 1),
        ("ReplayFailureDestination", 1),
        ("ReplaySizeSource", 1),
        ("ReplaySizeDestination", 1),
        ("ReplayUidSource", 1),
        ("ReplayUidDestination", 1),
        ("ReplayGenerationSource", 1),
        ("ReplayGenerationDestination", 1),
    ] {
        assert_eq!(
            session.status(mailbox, "(MESSAGES)").await.unwrap().exists,
            expected,
            "unexpected conservative replay result for {mailbox}"
        );
    }
    let destination_selected = session.select("Archive/受信").await.unwrap();
    assert_eq!(destination_selected.uid_validity, Some(2));
    let moved_flags = session
        .uid_fetch("1:*", "(UID FLAGS)")
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(moved_flags.len(), 1);
    assert_eq!(moved_flags[0].uid, Some(1));
    let (seen, flagged) = super::parse::system_flags(&moved_flags[0]);
    let (answered, forwarded) = super::parse::reply_flags(&moved_flags[0]);
    assert!(
        !seen && !flagged,
        "destination must receive newer read/star values"
    );
    assert!(
        answered && forwarded,
        "replayed flags must preserve unrelated flags"
    );
    assert!(moved_flags[0].flags().any(|flag| matches!(
        flag,
        async_imap::types::Flag::Custom(name) if name.eq_ignore_ascii_case("$Label1")
    )));
    session.logout().await.unwrap();

    let draft_message_id = "<draft-recovery@example.test>";
    let draft = ComposeDraft {
        id: None,
        account_id: account.summary.id.clone(),
        from: None,
        to: vec![account.summary.email.clone()],
        cc: vec![],
        bcc: vec![],
        subject: "Interrupted draft fixture".into(),
        html_body: String::new(),
        text_body: "Draft survived the interrupted upload".into(),
        attachments: vec![],
        in_reply_to: None,
        references: None,
        send_at: None,
        body_format: crate::models::BodyFormat::Plain,
        source_message_id: None,
        source_kind: None,
        include_signature: true,
        importance: String::new(),
        request_receipt: false,
        reply_to: None,
    };
    let bytes = prepare_draft_message(&account, &draft, draft_message_id)
        .await
        .unwrap();
    assert!(
        upsert_remote_draft(
            &account,
            password,
            "Plan & Roadmap/日本語",
            draft_message_id,
            &bytes,
            None,
            None,
        )
        .await
        .is_err(),
        "the first APPEND commits but loses its tagged response"
    );
    let saved = upsert_remote_draft(
        &account,
        password,
        "Plan & Roadmap/日本語",
        draft_message_id,
        &bytes,
        None,
        None,
    )
    .await
    .expect("retry should find the committed draft by Message-ID");
    let snapshot = fetch_remote_drafts(
        &account,
        password,
        "Plan & Roadmap/日本語",
        &std::collections::HashSet::new(),
    )
    .await
    .unwrap();
    assert_eq!(snapshot.uids, vec![saved.uid]);
    assert_eq!(
        snapshot.drafts.len(),
        1,
        "draft retry must not create a duplicate"
    );
    assert_eq!(
        snapshot.drafts[0].message_id.as_deref(),
        Some(draft_message_id)
    );
    let failures = recovery_findings
        .into_iter()
        .filter_map(|(scenario, passed)| (!passed).then_some(scenario))
        .collect::<Vec<_>>();
    assert!(
        failures.is_empty(),
        "IMAP compatibility regressions: {failures:?}"
    );
}

// A rejected STORE must surface as an error. Otherwise replay discards the
// keyword and the server never records the reply mark.
#[tokio::test]
#[ignore = "requires npm run test:mail-integration"]
async fn bridge_rejected_keyword_store_is_not_silent_success() {
    let certificate = std::fs::read_to_string(
        std::env::var("POSTAL_SNAP_MAIL_TEST_CA_CERT").expect("fixture certificate required"),
    )
    .unwrap();
    let server = |name: &str| ServerConfig {
        host: "127.0.0.1".into(),
        port: std::env::var(name)
            .unwrap_or_else(|_| panic!("missing fixture port {name}"))
            .parse()
            .unwrap(),
        tls_mode: TlsMode::Tls,
        username: "fixture@example.test".into(),
        trusted_certificate: Some(certificate.clone()),
    };
    let account = AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            id: "bridge-keyword-reject-fixture".into(),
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
            default_body_format: crate::models::BodyFormat::Plain,
        },
        imap: server("POSTAL_SNAP_BRIDGE_IMAP_KEYWORD_REJECT"),
        smtp: server("POSTAL_SNAP_BRIDGE_SMTP_KEYWORD_REJECT"),
    };
    let password = "fixture-password";
    let mut session = connect_imap(&account.imap, password).await.unwrap();
    let selected = session.select("KeywordReject").await.unwrap();
    let uid = *session
        .uid_search("ALL")
        .await
        .unwrap()
        .iter()
        .next()
        .unwrap();
    let validity = selected.uid_validity;
    session.logout().await.unwrap();

    let error = super::set_remote_keyword(
        &account,
        password,
        "KeywordReject",
        uid,
        validity,
        super::SourceKeyword::Answered,
    )
    .await
    .expect_err("a rejected STORE must not be reported as success");
    assert!(
        !error.terminal,
        "a tagged NO must remain retryable: {error}"
    );

    let mut verify = connect_imap(&account.imap, password).await.unwrap();
    let selected = verify.select("KeywordReject").await.unwrap();
    assert_eq!(selected.uid_validity, validity);
    let rows = verify
        .uid_fetch(uid.to_string(), "(UID FLAGS)")
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    verify.logout().await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(
        !rows[0]
            .flags()
            .any(|flag| matches!(flag, async_imap::types::Flag::Answered)),
        "the fixture must not store the rejected keyword"
    );
}

#[test]
fn parses_and_decodes_mime_message() {
    let raw = b"From: Jane <jane@example.com>\r\nTo: Sam <sam@example.com>\r\nSubject: Hello\r\nMessage-ID: <one@example.com>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello from Postal Snap";
    let parsed = parse_message(7, raw, false, true, None).unwrap();
    assert_eq!(parsed.uid, 7);
    assert_eq!(parsed.sender_address, "jane@example.com");
    assert_eq!(parsed.subject, "Hello");
    assert!(parsed.text_body.contains("Hello from Postal Snap"));
    assert_eq!(parsed.message_id.as_deref(), Some("<one@example.com>"));
}

// parse_message glue failure modes, written before the glue:
// - List-Unsubscribe is missed when the header name is not lower-case
// - List-Unsubscribe-Post is read from the wrong header
// - unsafe URIs (http:, javascript:) reach the stored value
// - a text/calendar part (alternative or attachment) is not detected
// - a calendar that fails to parse hides the fact that one exists
// - the .ics stops being listed as a saveable attachment
// - a message with neither header nor calendar reports either
#[test]
fn stores_bounded_list_unsubscribe_headers() {
    let raw = b"From: a@example.com\r\nSubject: News\r\nLIST-UNSUBSCRIBE: <https://a.example/u>,\r\n <http://a.example/plain>, <javascript:x>\r\nList-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\nbody";
    let parsed = parse_message(1, raw, false, false, None).unwrap();
    assert_eq!(
        parsed.list_unsubscribe.as_deref(),
        Some("<https://a.example/u>")
    );
    assert_eq!(
        parsed.list_unsubscribe_post.as_deref(),
        Some("List-Unsubscribe=One-Click")
    );
    let plain = b"From: a@example.com\r\nSubject: Hi\r\n\r\nbody";
    let parsed = parse_message(2, plain, false, false, None).unwrap();
    assert!(parsed.list_unsubscribe.is_none() && parsed.list_unsubscribe_post.is_none());
    assert!(!parsed.has_calendar && parsed.calendar_json.is_none());
}

#[test]
fn detects_calendar_parts_inline_and_attached() {
    let ics = "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nSUMMARY:Lunch\r\nDTSTART:20261001T120000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let inline = format!(
            "From: a@example.com\r\nSubject: Invite\r\nContent-Type: multipart/alternative; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nLunch\r\n--b\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\n{ics}--b--\r\n"
        );
    let parsed = parse_message(3, inline.as_bytes(), false, false, None).unwrap();
    assert!(parsed.has_calendar);
    let invite: crate::mail::ics::CalendarInvite =
        serde_json::from_str(parsed.calendar_json.as_deref().unwrap()).unwrap();
    assert_eq!(invite.summary.as_deref(), Some("Lunch"));
    assert_eq!(invite.method.as_deref(), Some("REQUEST"));
    let attached = format!(
            "From: a@example.com\r\nSubject: Invite\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nLunch\r\n--b\r\nContent-Type: text/calendar; name=invite.ics\r\nContent-Disposition: attachment; filename=invite.ics\r\n\r\n{ics}--b--\r\n"
        );
    let parsed = parse_message(4, attached.as_bytes(), false, false, None).unwrap();
    assert!(parsed.has_calendar && parsed.calendar_json.is_some());
    assert!(parsed
        .attachments
        .iter()
        .any(|item| item.filename == "invite.ics"));
    let broken = "From: a@example.com\r\nSubject: Invite\r\nContent-Type: text/calendar\r\n\r\nnot a calendar";
    let parsed = parse_message(5, broken.as_bytes(), false, false, None).unwrap();
    assert!(parsed.has_calendar && parsed.calendar_json.is_none());
}

#[test]
fn normalizes_message_ids_with_or_without_brackets() {
    assert_eq!(
        normalize_rfc_message_id("<one@example.com>").as_deref(),
        Some("<one@example.com>")
    );
    assert_eq!(
        normalize_rfc_message_id("one@example.com").as_deref(),
        Some("<one@example.com>")
    );
    assert_eq!(normalize_rfc_message_id("  "), None);
}

#[tokio::test]
async fn parsed_drafts_keep_the_prepared_message_id() {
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
    let draft = ComposeDraft {
        body_format: crate::models::BodyFormat::Html,
        source_message_id: None,
        source_kind: None,
        include_signature: true,
        importance: String::new(),
        request_receipt: false,
        reply_to: None,
        id: None,
        account_id: account.summary.id.clone(),
        from: None,
        to: vec!["jane@example.com".into()],
        cc: vec![],
        bcc: vec![],
        subject: "Draft identity".into(),
        html_body: "<p>Draft</p>".into(),
        text_body: "Draft".into(),
        attachments: vec![],
        in_reply_to: None,
        references: None,
        send_at: None,
    };
    let message_id = "<draft-22222222-2222-4222-8222-222222222222-1@run.rosie.snap>";
    let bytes = prepare_draft_message(&account, &draft, message_id)
        .await
        .unwrap();
    let parsed = parse_remote_draft(1, &bytes, "2026-08-27T00:00:00Z".into()).unwrap();
    assert_eq!(parsed.message_id.as_deref(), Some(message_id));
    assert_eq!(parsed.from.as_deref(), Some("sam@example.com"));
}

#[test]
fn builds_stable_opaque_attachment_ids() {
    let first = attachment_id("photo.jpg", None, 1024, 0);
    assert_eq!(first, attachment_id("photo.jpg", None, 1024, 0));
    assert_ne!(first, attachment_id("photo.jpg", None, 1024, 1));
    assert_ne!(
        first,
        attachment_id("photo.jpg", Some("cid@example.com"), 1024, 0)
    );
    assert_ne!(first, attachment_id("photo.jpg", None, 2048, 0));
}

fn blank_draft() -> ComposeDraft {
    ComposeDraft {
        body_format: crate::models::BodyFormat::Html,
        source_message_id: None,
        source_kind: None,
        include_signature: true,
        importance: String::new(),
        request_receipt: false,
        reply_to: None,
        id: None,
        account_id: "account-1".into(),
        from: None,
        to: vec!["jane@example.com".into()],
        cc: vec![],
        bcc: vec![],
        subject: "Hello".into(),
        html_body: "<p>Hello</p>".into(),
        text_body: "Hello".into(),
        attachments: vec![],
        in_reply_to: None,
        references: None,
        send_at: None,
    }
}

fn loopback_smtp_account() -> AccountRecord {
    AccountRecord {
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
            host: "127.0.0.1".into(),
            port: 1,
            tls_mode: TlsMode::Tls,
            username: "sam@example.com".into(),
        },
        smtp: ServerConfig {
            trusted_certificate: None,
            host: "127.0.0.1".into(),
            port: 1,
            tls_mode: TlsMode::Tls,
            username: "sam@example.com".into(),
        },
    }
}

#[test]
fn smtp_failures_split_into_not_sent_and_uncertain() {
    use super::send::{classify_send_failure, SendFailure, SmtpErrorTraits};
    let traits = SmtpErrorTraits::default();
    // A 4xx reply or a connection that never opened: nothing was accepted.
    assert_eq!(
        classify_send_failure(SmtpErrorTraits {
            transient: true,
            ..traits
        }),
        SendFailure::NotSentRetry
    );
    assert_eq!(
        classify_send_failure(SmtpErrorTraits {
            connect_failed: true,
            ..traits
        }),
        SendFailure::NotSentRetry
    );
    // A 5xx reply or failed TLS: not sent, and a retry will not help.
    assert_eq!(
        classify_send_failure(SmtpErrorTraits {
            permanent: true,
            ..traits
        }),
        SendFailure::NotSentRefused
    );
    assert_eq!(
        classify_send_failure(SmtpErrorTraits {
            tls: true,
            ..traits
        }),
        SendFailure::NotSentRefused
    );
    // A client-side check (no STARTTLS, no usable sign-in method, no
    // SMTPUTF8/8BITMIME) fails before MAIL FROM, so nothing was sent.
    assert_eq!(
        classify_send_failure(SmtpErrorTraits {
            client: true,
            ..traits
        }),
        SendFailure::NotSentRefused
    );
    // Anything else may have dropped after the body: never resend.
    assert_eq!(classify_send_failure(traits), SendFailure::Uncertain);
}

#[tokio::test]
async fn refused_smtp_connection_is_not_sent() {
    use super::send::SendFailure;
    // Port 1 on loopback refuses before any SMTP session exists.
    let failure = send_prepared(
        &loopback_smtp_account(),
        "unused",
        &blank_draft(),
        b"Subject: Hello\r\n\r\nHello",
    )
    .await
    .unwrap_err();
    assert_eq!(failure.kind, SendFailure::NotSentRetry);
}

#[test]
fn signatures_append_once_with_escaping() {
    let plain = apply_signature(blank_draft(), "", true);
    assert_eq!(plain.text_body, "Hello");
    let signed = apply_signature(blank_draft(), "Best,\nSam <sam>", true);
    assert!(signed.text_body.ends_with("\n\n-- \nBest,\nSam <sam>"));
    assert!(signed.html_body.contains("-- <br>Best,<br>Sam &lt;sam&gt;"));
    let twice = apply_signature(signed.clone(), "Best,\nSam <sam>", true);
    assert_eq!(twice.text_body, signed.text_body);
    assert_eq!(twice.html_body, signed.html_body);
}

#[test]
fn preserves_inline_part_content_type_and_content_id() {
    let raw = b"From: Jane <jane@example.com>\r\nTo: Sam <sam@example.com>\r\nSubject: Photo\r\nContent-Type: multipart/related; boundary=postal\r\n\r\n--postal\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Photo</p><img src=\"cid:family-photo@example.com\">\r\n--postal\r\nContent-Type: image/png\r\nContent-Disposition: inline; filename=\"family\"\r\nContent-ID: <family-photo@example.com>\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n--postal--\r\n";
    let parsed = parse_message(8, raw, true, false, None).unwrap();
    assert!(parsed
        .html_body
        .as_deref()
        .unwrap_or_default()
        .contains("data-inline-cid=\"family-photo@example.com\""));
    assert!(!parsed
        .html_body
        .as_deref()
        .unwrap_or_default()
        .contains("<img src=\"cid:"));
    let inline = parsed.attachments.first().unwrap();
    assert_eq!(inline.content_type, "image/png");
    assert_eq!(
        inline.content_id.as_deref(),
        Some("family-photo@example.com")
    );
    assert!(inline.inline);
    let (_, bytes) = extract_attachment(raw, &inline.id).unwrap();
    assert_eq!(bytes, b"hello");
}

#[test]
fn content_disposition_attachment_is_not_inline() {
    let raw = b"From: Jane <jane@example.com>\r\nTo: Sam <sam@example.com>\r\nSubject: File\r\nContent-Type: multipart/mixed; boundary=postal\r\n\r\n--postal\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nSee attached\r\n--postal\r\nContent-Type: image/png\r\nContent-Disposition: attachment; filename=\"photo.png\"\r\nContent-ID: <photo@example.com>\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n--postal--\r\n";
    let parsed = parse_message(9, raw, true, false, None).unwrap();
    let part = parsed.attachments.first().unwrap();
    assert_eq!(part.content_id.as_deref(), Some("photo@example.com"));
    assert!(!part.inline);
}

#[test]
fn rejects_excessive_multipart_nesting_before_parsing() {
    let mut raw = String::from("Content-Type: multipart/mixed; boundary=b0\r\n\r\n");
    for index in 0..=MAX_MULTIPART_DECLARATIONS {
        raw.push_str(&format!(
            "--b{index}\r\nContent-Type: multipart/mixed; boundary=b{}\r\n\r\n",
            index + 1
        ));
    }
    assert!(validate_mime_resource_shape(raw.as_bytes()).is_err());
}

#[test]
fn accepts_mime_source_quoted_in_body_text() {
    let body = "multipart/ encountered in quoted source or a digest. ".repeat(200);
    let raw = format!("From: jane@example.com\r\nSubject: digest\r\n\r\n{body}");
    assert!(validate_mime_resource_shape(raw.as_bytes()).is_ok());
}

proptest::proptest! {
    #[test]
    fn mime_shape_scan_never_panics(input in proptest::collection::vec(0u8..=255, 0..4096)) {
        let _ = validate_mime_resource_shape(&input);
    }
}

#[test]
fn body_budget_rejects_oversized_items_and_caps_cumulative_bytes() {
    let mut budget = BodyBudget::default();
    assert!(budget.admit(400, 1_000, 1_000));
    assert!(budget.admit(400, 1_000, 1_000));
    assert!(!budget.admit(400, 1_000, 1_000));
    assert!(!budget.admit(201, 1_000, 1_000));
    assert!(budget.admit(200, 1_000, 1_000));

    let mut budget = BodyBudget::default();
    assert!(!budget.admit(1_001, 1_000, 10_000));
    assert!(budget.admit(1_000, 1_000, 10_000));
}

#[tokio::test]
async fn uid_operations_fail_closed_without_mailbox_identity() {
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
            host: "127.0.0.1".into(),
            port: 1,
            tls_mode: TlsMode::Tls,
            username: "sam".into(),
        },
        smtp: ServerConfig {
            trusted_certificate: None,
            host: "127.0.0.1".into(),
            port: 1,
            tls_mode: TlsMode::Tls,
            username: "sam".into(),
        },
    };

    assert!(
        set_remote_flags(&account, "secret", "INBOX", 1, None, Some(true), None, None)
            .await
            .unwrap_err()
            .message
            .contains("identity is unavailable")
    );
    assert!(move_remote(
        &account,
        "secret",
        "INBOX",
        "Archive",
        1,
        None,
        MoveOptions::default(),
    )
    .await
    .unwrap_err()
    .message
    .contains("identity is unavailable"));
    assert!(empty_folder(&account, "secret", "Trash", None, &[])
        .await
        .unwrap_err()
        .contains("identity is unavailable"));
    assert!(
        download_message(&account, "secret", "INBOX", 1, 10, None, None, || Ok(()))
            .await
            .unwrap_err()
            .message
            .contains("identity is unavailable")
    );
    assert!(delete_remote_draft(&account, "secret", "Drafts", 1, None)
        .await
        .unwrap_err()
        .contains("identity is unavailable"));
}

#[tokio::test]
async fn builds_multipart_plain_and_html_mail() {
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
            username: "sam".into(),
        },
        smtp: ServerConfig {
            trusted_certificate: None,
            host: "smtp.example.com".into(),
            port: 587,
            tls_mode: TlsMode::StartTls,
            username: "sam".into(),
        },
    };
    let draft = ComposeDraft {
        body_format: crate::models::BodyFormat::Html,
        source_message_id: None,
        source_kind: None,
        include_signature: true,
        importance: String::new(),
        request_receipt: false,
        reply_to: None,
        id: None,
        account_id: account.summary.id.clone(),
        from: None,
        to: vec!["jane@example.com".into()],
        cc: vec![],
        bcc: vec![],
        subject: "Hello".into(),
        html_body: "<p>Hello Jane</p>".into(),
        text_body: "Hello Jane".into(),
        attachments: Vec::<ComposeAttachment>::new(),
        in_reply_to: None,
        references: None,
        send_at: None,
    };

    let rendered =
        String::from_utf8(build_message(&account, &draft).await.unwrap().formatted()).unwrap();
    assert!(rendered.contains("multipart/alternative"));
    assert!(rendered.contains("text/plain"));
    assert!(rendered.contains("text/html"));
}

#[tokio::test]
async fn outgoing_mime_hides_bcc_but_envelope_keeps_recipient() {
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
    let draft = ComposeDraft {
        body_format: crate::models::BodyFormat::Html,
        source_message_id: None,
        source_kind: None,
        include_signature: true,
        importance: String::new(),
        request_receipt: false,
        reply_to: None,
        id: None,
        account_id: account.summary.id.clone(),
        from: None,
        to: vec!["jane@example.com".into()],
        cc: vec![],
        bcc: vec!["hidden@example.com".into()],
        subject: "Private copy".into(),
        html_body: "<p>Hello</p>".into(),
        text_body: "Hello".into(),
        attachments: vec![],
        in_reply_to: None,
        references: None,
        send_at: None,
    };
    let prepared = prepare_message(&account, &draft).await.unwrap();
    let rendered = String::from_utf8(prepared.bytes).unwrap();
    assert!(!rendered.to_ascii_lowercase().contains("bcc:"));
    assert!(!rendered.contains("hidden@example.com"));
    let envelope = message_envelope(&account, &draft).unwrap();
    assert!(envelope
        .to()
        .iter()
        .any(|address| address.to_string() == "hidden@example.com"));
}

// The TLS fixture advertises LIST-STATUS and ID. A real checkout must see
// both, and one LIST-STATUS reply must carry every folder's STATUS.
#[tokio::test]
#[ignore = "requires npm run test:mail-integration"]
async fn bridge_list_status_protocol_integration() {
    let pem = std::fs::read_to_string(
        std::env::var("POSTAL_SNAP_MAIL_TEST_CA_CERT").expect("fixture certificate required"),
    )
    .unwrap();
    let endpoint = |name: &str| ServerConfig {
        host: "127.0.0.1".into(),
        port: std::env::var(name)
            .unwrap_or_else(|_| panic!("missing fixture port {name}"))
            .parse()
            .unwrap(),
        tls_mode: TlsMode::Tls,
        username: "fixture@example.test".into(),
        trusted_certificate: Some(pem.clone()),
    };
    let account = AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            id: "bridge-list-status-fixture".into(),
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
            default_body_format: crate::models::BodyFormat::Plain,
        },
        imap: endpoint("POSTAL_SNAP_BRIDGE_IMAP_TLS"),
        smtp: endpoint("POSTAL_SNAP_BRIDGE_SMTP_TLS"),
    };
    let mut lease = super::pool::checkout(&account, "fixture-password")
        .await
        .expect("fixture checkout");
    assert!(
        lease.capabilities.list_status,
        "fixture must advertise LIST-STATUS"
    );
    assert!(lease.capabilities.id, "fixture must advertise ID");
    let special_use = lease.capabilities.special_use;
    let reply = super::list_status::fetch(
        &mut lease,
        "(MESSAGES UNSEEN UIDNEXT UIDVALIDITY)",
        special_use,
    )
    .await
    .expect("LIST-STATUS reply");
    assert!(reply.names.iter().any(|name| name.wire_name == "INBOX"));
    assert_eq!(
        reply.statuses.len(),
        reply.names.len(),
        "every selectable folder needs a STATUS"
    );
    let inbox = &reply.statuses["INBOX"];
    assert!(inbox.uid_validity.is_some() && inbox.uid_next.is_some());
    assert!(inbox.unseen.is_some());
    lease.release();
}

// LIST and STATUS are authoritative only after a matching successful tag
// and complete mailbox data. The fixtures are synthetic and TLS-pinned.
#[tokio::test]
#[ignore = "requires npm run test:mail-integration"]
async fn bridge_sync_refusals_preserve_cached_mail_integration() {
    let certificate = std::fs::read_to_string(
        std::env::var("POSTAL_SNAP_MAIL_TEST_CA_CERT").expect("fixture certificate required"),
    )
    .unwrap();
    let server = |port_name: &str| ServerConfig {
        host: "127.0.0.1".into(),
        port: std::env::var(port_name)
            .unwrap_or_else(|_| panic!("missing fixture port {port_name}"))
            .parse()
            .unwrap(),
        tls_mode: TlsMode::Tls,
        username: "fixture@example.test".into(),
        trusted_certificate: Some(certificate.clone()),
    };
    let make_account = |id: &str, imap: &str, smtp: &str| AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            id: id.into(),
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
            default_body_format: crate::models::BodyFormat::Plain,
        },
        imap: server(imap),
        smtp: server(smtp),
    };
    let seed_cache = |db: &Database, account: &AccountRecord| {
        db.insert_account(account).unwrap();
        let received_at =
            crate::date_time::format_rfc3339(crate::date_time::now_utc() - time::Duration::days(1));
        let mut message_ids = std::collections::HashMap::new();
        for (name, role) in [
            ("INBOX", MailboxRole::Inbox),
            ("Archive", MailboxRole::Archive),
        ] {
            let mailbox_id = db
                .upsert_mailbox_with_source(
                    &account.summary.id,
                    name,
                    &role,
                    "name",
                    Some(1),
                    Some(2),
                    Some(0),
                    1,
                )
                .unwrap();
            db.set_mailbox_listing(mailbox_id, Some("/")).unwrap();
            let message = CachedMessage {
                uid: 1,
                internal_at: None,
                // Keep the UID identity aligned with cachedMessages in the
                // integration runner so the server can refresh this envelope.
                message_id: Some(format!("<{name}@example.test>")),
                subject: format!("Cached {name}"),
                sender_name: "Fixture".into(),
                sender_address: "sender@example.test".into(),
                recipients: "fixture@example.test".into(),
                received_at: received_at.clone(),
                preview: "Synthetic cached message".into(),
                is_read: false,
                is_starred: false,
                size: 38,
                to: vec!["fixture@example.test".into()],
                cc: vec![],
                bcc: vec![],
                reply_to: None,
                thread_parent: None,
                text_body: "Synthetic cached message".into(),
                html_body: None,
                attachments: vec![],
                raw_message: b"Subject: Cached fixture\r\n\r\nSynthetic cached message".to_vec(),
                has_attachments: false,
                is_answered: false,
                is_forwarded: false,
                has_calendar: false,
                calendar_json: None,
                list_unsubscribe: None,
                list_unsubscribe_post: None,
                importance: String::new(),
                disposition_to: String::new(),
            };
            db.upsert_message(&account.summary.id, mailbox_id, &message)
                .unwrap();
            let row = db
                .list_messages(mailbox_id, None, 10)
                .unwrap()
                .items
                .pop()
                .expect("seeded cache message");
            message_ids.insert(name.to_string(), row.id);
            // This fixture represents a completed sync, not a search-only hit.
            db.advance_synced_max_uid(mailbox_id, 1).unwrap();
        }
        let flag_payload = serde_json::json!({
            "messageId": message_ids["INBOX"],
            "uid": 1,
            "mailbox": "INBOX",
            "uidValidity": 1,
            "isRead": true,
            "isStarred": null
        });
        db.queue_operation(
            &account.summary.id,
            "flags",
            &flag_payload,
            Some(&format!("flags:{}:true:false", message_ids["INBOX"])),
        )
        .unwrap();
        (message_ids, flag_payload)
    };
    let cache_failures =
        |db: &Database,
         account_id: &str,
         seeded: &(std::collections::HashMap<String, i64>, serde_json::Value)| {
            let mut failures = Vec::new();
            let folders = db.list_mailboxes(account_id).unwrap();
            let names: std::collections::HashSet<_> =
                folders.iter().map(|folder| folder.name.as_str()).collect();
            if names != ["INBOX", "Archive"].into_iter().collect() {
                failures.push("cached folder set changed".to_string());
            }
            for name in ["INBOX", "Archive"] {
                match folders.iter().find(|folder| folder.name == name) {
                    Some(folder) => {
                        let rows = db.list_messages(folder.id, None, 10).unwrap().items;
                        let expected_id = seeded.0[name];
                        if rows.len() != 1
                            || rows[0].id != expected_id
                            || rows[0].uid != 1
                            || rows[0].message_id.as_deref()
                                != Some(format!("<{name}@example.test>").as_str())
                            || rows[0].subject != format!("Cached {name}")
                        {
                            failures.push(format!("cached message identity in {name} changed"));
                        }
                        match db.message_detail(expected_id, account_id) {
                            Ok(detail)
                                if detail.summary.id == expected_id
                                    && detail.summary.uid == 1
                                    && detail.summary.message_id.as_deref()
                                        == Some(format!("<{name}@example.test>").as_str())
                                    && detail.text_body == "Synthetic cached message" => {}
                            Ok(_) => {
                                failures.push(format!("cached message body in {name} changed"))
                            }
                            Err(_) => {
                                failures.push(format!("cached message in {name} disappeared"))
                            }
                        }
                    }
                    None => failures.push(format!("cached folder {name} disappeared")),
                }
            }
            let queued = db.queued_operations(account_id).unwrap();
            if queued.len() != 1 {
                failures.push("queued flag intent count changed".to_string());
            } else if let Some((_, kind, payload)) = queued.first() {
                let actual_payload = serde_json::from_str::<serde_json::Value>(payload).ok();
                if kind != "flags" || actual_payload.as_ref() != Some(&seeded.1) {
                    failures.push("queued flag intent payload changed".to_string());
                }
            }
            failures
        };

    let mut failures = Vec::new();
    let list_account = make_account(
        "bridge-list-refusal-fixture",
        "POSTAL_SNAP_PROTOCOL_LIST_IMAP",
        "POSTAL_SNAP_PROTOCOL_LIST_SMTP",
    );
    for (index, scenario) in ["NO", "BAD", "EOF_PARTIAL", "MISMATCHED_TAG"]
        .into_iter()
        .enumerate()
    {
        let account = AccountRecord {
            summary: AccountSummary {
                provider_id: None,
                app_password_policy: None,
                app_password_url: None,
                password_format: None,

                notify_new_mail: true,
                id: format!("bridge-list-refusal-{index}"),
                ..list_account.summary.clone()
            },
            ..list_account.clone()
        };
        let db = Database::memory();
        let seeded = seed_cache(&db, &account);
        let result = sync_account(
            &db,
            &account,
            "fixture-password",
            &CachePolicy::default(),
            &mut Uncontended,
        )
        .await;
        if result.is_ok() {
            failures.push(format!("LIST {scenario} was accepted"));
        }
        failures.extend(
            cache_failures(&db, &account.summary.id, &seeded)
                .into_iter()
                .map(|failure| format!("LIST {scenario}: {failure}")),
        );
    }

    let fallback_account = make_account(
        "bridge-list-status-fallback-fixture",
        "POSTAL_SNAP_PROTOCOL_FALLBACK_IMAP",
        "POSTAL_SNAP_PROTOCOL_FALLBACK_SMTP",
    );
    let db = Database::memory();
    let seeded = seed_cache(&db, &fallback_account);
    let fallback_result = sync_account(
        &db,
        &fallback_account,
        "fixture-password",
        &CachePolicy::default(),
        &mut Uncontended,
    )
    .await;
    if fallback_result.is_ok() {
        failures.push("refused LIST-STATUS and ordinary LIST were accepted".into());
    }
    failures.extend(
        cache_failures(&db, &fallback_account.summary.id, &seeded)
            .into_iter()
            .map(|failure| format!("LIST-STATUS fallback: {failure}")),
    );

    let status_account = make_account(
        "bridge-status-refusal-fixture",
        "POSTAL_SNAP_PROTOCOL_STATUS_IMAP",
        "POSTAL_SNAP_PROTOCOL_STATUS_SMTP",
    );
    for scenario in [
        "NO_DATA",
        "WRONG_MAILBOX",
        "MISSING_MESSAGES",
        "MISSING_UNSEEN",
        "MISSING_UIDNEXT",
        "MISSING_UIDVALIDITY",
        "EOF_BEFORE_DATA",
        "EOF_AFTER_DATA",
        "MISMATCHED_TAG",
        "NO",
        "BAD",
        "INVALID_UNSEEN",
        "UIDNEXT_ZERO",
        "UIDVALIDITY_ZERO",
        "UIDVALIDITY_MISMATCH",
    ] {
        let account = AccountRecord {
            summary: AccountSummary {
                provider_id: None,
                app_password_policy: None,
                app_password_url: None,
                password_format: None,

                notify_new_mail: true,
                id: format!("bridge-status-{}", scenario.to_ascii_lowercase()),
                ..status_account.summary.clone()
            },
            ..status_account.clone()
        };
        let db = Database::memory();
        let seeded = seed_cache(&db, &account);
        let result = sync_account(
            &db,
            &account,
            "fixture-password",
            &CachePolicy::default(),
            &mut Uncontended,
        )
        .await;
        match (scenario, result) {
            ("INVALID_UNSEEN", Ok(outcome)) if outcome.folder_errors == 0 => {
                let folders = db.list_mailboxes(&account.summary.id).unwrap();
                let inbox = folders
                    .iter()
                    .find(|folder| folder.name == "INBOX")
                    .expect("INBOX after INVALID_UNSEEN sync");
                if inbox.unread_count != inbox.total_count || inbox.total_count != 1 {
                    failures.push(format!(
                        "STATUS {scenario}: unread {} total {} expected 1/1",
                        inbox.unread_count, inbox.total_count
                    ));
                }
            }
            (_, Ok(outcome)) if outcome.folder_errors == 1 => {}
            (_, Ok(_)) => failures.push(format!("STATUS {scenario} was accepted")),
            (_, Err(_)) => failures.push(format!("STATUS {scenario} failed the whole pass")),
        }
        failures.extend(
            cache_failures(&db, &account.summary.id, &seeded)
                .into_iter()
                .map(|failure| format!("STATUS {scenario}: {failure}")),
        );
    }

    let refresh_account = AccountRecord {
        summary: AccountSummary {
            provider_id: None,
            app_password_policy: None,
            app_password_url: None,
            password_format: None,

            notify_new_mail: true,
            id: "bridge-status-refresh-fixture".into(),
            ..status_account.summary.clone()
        },
        ..status_account.clone()
    };
    let refresh_db = Database::memory();
    let refresh_seeded = seed_cache(&refresh_db, &refresh_account);
    let refresh_result = refresh_mailbox_envelopes(
        &refresh_account,
        "fixture-password",
        "INBOX",
        &refresh_db,
        &CachePolicy::default(),
    )
    .await;
    if refresh_result.is_ok() {
        failures.push("envelope refresh accepted STATUS with no data".into());
    }
    failures.extend(
        cache_failures(&refresh_db, &refresh_account.summary.id, &refresh_seeded)
            .into_iter()
            .map(|failure| format!("STATUS envelope refresh: {failure}")),
    );

    let partial_account = AccountRecord {
        summary: AccountSummary {
            provider_id: None,
            app_password_policy: None,
            app_password_url: None,
            password_format: None,

            notify_new_mail: true,
            id: "bridge-status-partial-query-fixture".into(),
            ..status_account.summary.clone()
        },
        ..status_account.clone()
    };
    match pool::checkout(&partial_account, "fixture-password").await {
        Ok(mut lease) => match lease.status("INBOX", "(MESSAGES)").await {
            Ok(partial) if partial.exists == 1 && partial.uid_next.is_none() => {
                lease.release();
            }
            Ok(_) => failures.push("partial MESSAGES STATUS lost its requested value".into()),
            Err(_) => failures.push("valid partial MESSAGES STATUS was rejected".into()),
        },
        Err(_) => failures.push("partial STATUS fixture checkout failed".into()),
    }

    let empty_account = make_account(
        "bridge-empty-mailbox-fixture",
        "POSTAL_SNAP_PROTOCOL_EMPTY_IMAP",
        "POSTAL_SNAP_PROTOCOL_EMPTY_SMTP",
    );
    let empty_db = Database::memory();
    let empty_seeded = seed_cache(&empty_db, &empty_account);
    let outcome = sync_account(
        &empty_db,
        &empty_account,
        "fixture-password",
        &CachePolicy::default(),
        &mut Uncontended,
    )
    .await
    .expect("a valid empty mailbox remains authoritative");
    assert_eq!(outcome.folder_errors, 0);
    let folders = empty_db.list_mailboxes(&empty_account.summary.id).unwrap();
    let inbox = folders
        .iter()
        .find(|folder| folder.name == "INBOX")
        .unwrap();
    let archive = folders
        .iter()
        .find(|folder| folder.name == "Archive")
        .unwrap();
    assert!(empty_db
        .list_messages(inbox.id, None, 10)
        .unwrap()
        .items
        .is_empty());
    assert_eq!(
        empty_db
            .list_messages(archive.id, None, 10)
            .unwrap()
            .items
            .len(),
        1
    );
    assert_eq!(
        empty_db
            .queued_operations(&empty_account.summary.id)
            .unwrap()
            .len(),
        1
    );
    let archive_message = empty_db
        .message_detail(empty_seeded.0["Archive"], &empty_account.summary.id)
        .unwrap();
    assert_eq!(archive_message.summary.uid, 1);
    assert_eq!(
        archive_message.summary.message_id.as_deref(),
        Some("<Archive@example.test>")
    );
    assert_eq!(archive_message.text_body, "Synthetic cached message");
    let queued = empty_db
        .queued_operations(&empty_account.summary.id)
        .unwrap();
    assert_eq!(queued[0].1, "flags");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&queued[0].2).unwrap(),
        empty_seeded.1
    );
    assert!(
        failures.is_empty(),
        "protocol regression failures: {failures:?}"
    );
}

#[tokio::test]
#[ignore = "requires npm run test:mail-integration"]
async fn bridge_server_search_refuses_missing_examine_uid_validity_integration() {
    let certificate = std::fs::read_to_string(
        std::env::var("POSTAL_SNAP_MAIL_TEST_CA_CERT").expect("fixture certificate required"),
    )
    .unwrap();
    let server = |port_name: &str| ServerConfig {
        host: "127.0.0.1".into(),
        port: std::env::var(port_name)
            .unwrap_or_else(|_| panic!("missing fixture port {port_name}"))
            .parse()
            .unwrap(),
        tls_mode: TlsMode::Tls,
        username: "fixture@example.test".into(),
        trusted_certificate: Some(certificate.clone()),
    };
    let account = AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            id: "bridge-search-examine-fixture".into(),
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
            default_body_format: crate::models::BodyFormat::Plain,
        },
        imap: server("POSTAL_SNAP_PROTOCOL_SEARCH_IMAP"),
        smtp: server("POSTAL_SNAP_PROTOCOL_SEARCH_SMTP"),
    };
    let db = Database::memory();
    db.insert_account(&account).unwrap();
    let mailbox_id = db
        .upsert_mailbox_with_source(
            &account.summary.id,
            "INBOX",
            &MailboxRole::Inbox,
            "name",
            Some(1),
            Some(2),
            Some(0),
            1,
        )
        .unwrap();
    db.set_mailbox_listing(mailbox_id, Some("/")).unwrap();
    let received_at =
        crate::date_time::format_rfc3339(crate::date_time::now_utc() - time::Duration::days(1));
    let message = CachedMessage {
        uid: 1,
        internal_at: None,
        message_id: Some("<inbox@example.test>".into()),
        subject: "Cached INBOX".into(),
        sender_name: "Fixture".into(),
        sender_address: "sender@example.test".into(),
        recipients: "fixture@example.test".into(),
        received_at: received_at.clone(),
        preview: "Synthetic cached message".into(),
        is_read: false,
        is_starred: false,
        size: 38,
        to: vec!["fixture@example.test".into()],
        cc: vec![],
        bcc: vec![],
        reply_to: None,
        thread_parent: None,
        text_body: "Synthetic cached message".into(),
        html_body: None,
        attachments: vec![],
        raw_message: b"Subject: Cached fixture\r\n\r\nSynthetic cached message".to_vec(),
        has_attachments: false,
        is_answered: false,
        is_forwarded: false,
        has_calendar: false,
        calendar_json: None,
        list_unsubscribe: None,
        list_unsubscribe_post: None,
        importance: String::new(),
        disposition_to: String::new(),
    };
    db.upsert_message(&account.summary.id, mailbox_id, &message)
        .unwrap();
    let cached_id = db
        .list_messages(mailbox_id, None, 10)
        .unwrap()
        .items
        .pop()
        .expect("seeded cache message")
        .id;

    let search = server_search(
        &db,
        &account,
        "fixture-password",
        &SearchQuery {
            account_id: account.summary.id.clone(),
            mailbox_id: Some(mailbox_id),
            text: "Synthetic".into(),
            all_folders: false,
            resume_after_mailbox_id: None,
            limit: 25,
        },
        &mut Uncontended,
    )
    .await;
    match search {
        Err(error) if error == "Server search is unavailable for this folder." => {}
        Ok(_) => panic!("missing EXAMINE UIDVALIDITY search was accepted"),
        Err(error) => panic!("unexpected search error: {error}"),
    }
    let rows = db.list_messages(mailbox_id, None, 10).unwrap().items;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, cached_id);
    assert_eq!(rows[0].uid, 1);
    let detail = db.message_detail(cached_id, &account.summary.id).unwrap();
    assert_eq!(detail.text_body, "Synthetic cached message");
}

#[tokio::test]
#[ignore = "requires npm run test:mail-integration"]
async fn bridge_empty_folder_search_refusals_integration() {
    let certificate = std::fs::read_to_string(
        std::env::var("POSTAL_SNAP_MAIL_TEST_CA_CERT").expect("fixture certificate required"),
    )
    .unwrap();
    let server = |port_name: &str| ServerConfig {
        host: "127.0.0.1".into(),
        port: std::env::var(port_name)
            .unwrap_or_else(|_| panic!("missing fixture port {port_name}"))
            .parse()
            .unwrap(),
        tls_mode: TlsMode::Tls,
        username: "fixture@example.test".into(),
        trusted_certificate: Some(certificate.clone()),
    };
    let base = AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            id: "bridge-empty-folder-search-fixture".into(),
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
            default_body_format: crate::models::BodyFormat::Plain,
        },
        imap: server("POSTAL_SNAP_PROTOCOL_EMPTYFOLDER_IMAP"),
        smtp: server("POSTAL_SNAP_PROTOCOL_EMPTYFOLDER_SMTP"),
    };
    let mut failures = Vec::new();
    for (index, scenario) in ["NO", "BAD", "EOF", "EOF_AFTER_DATA", "MISMATCHED_TAG"]
        .into_iter()
        .enumerate()
    {
        let account = AccountRecord {
            summary: AccountSummary {
                provider_id: None,
                app_password_policy: None,
                app_password_url: None,
                password_format: None,

                notify_new_mail: true,
                id: format!("bridge-empty-search-{index}"),
                ..base.summary.clone()
            },
            ..base.clone()
        };
        if empty_folder(&account, "fixture-password", "Archive", Some(1), &[])
            .await
            .is_ok()
        {
            failures.push(format!("UID SEARCH {scenario} empty folder succeeded"));
        }
        match pool::checkout(&account, "fixture-password").await {
            Ok(mut session) => {
                let wire = session.mailbox_name("Archive");
                match session.select(&wire).await {
                    Ok(selected) if selected.exists == 1 => session.release(),
                    Ok(selected) => {
                        session.release();
                        failures.push(format!(
                            "UID SEARCH {scenario}: Archive expected 1 message, got {}",
                            selected.exists
                        ));
                    }
                    Err(_) => {
                        session.release();
                        failures.push(format!(
                            "UID SEARCH {scenario}: could not re-select Archive"
                        ));
                    }
                }
            }
            Err(_) => failures.push(format!("UID SEARCH {scenario}: checkout failed")),
        }
    }
    let control = AccountRecord {
        summary: AccountSummary {
            provider_id: None,
            app_password_policy: None,
            app_password_url: None,
            password_format: None,

            notify_new_mail: true,
            id: "bridge-empty-search-ok".into(),
            ..base.summary.clone()
        },
        ..base.clone()
    };
    match empty_folder(&control, "fixture-password", "Archive", Some(1), &[]).await {
        Ok(()) => {}
        Err(error) => failures.push(format!("UID SEARCH OK empty folder failed: {error}")),
    }
    match pool::checkout(&control, "fixture-password").await {
        Ok(mut session) => {
            let wire = session.mailbox_name("Archive");
            match session.select(&wire).await {
                Ok(selected) if selected.exists == 0 => session.release(),
                Ok(selected) => {
                    session.release();
                    failures.push(format!(
                        "UID SEARCH OK: Archive should be empty, still has {}",
                        selected.exists
                    ));
                }
                Err(_) => {
                    session.release();
                    failures.push("UID SEARCH OK: could not re-select Archive".into());
                }
            }
        }
        Err(_) => failures.push("UID SEARCH OK: checkout failed".into()),
    }
    assert!(
        failures.is_empty(),
        "empty-folder SEARCH refusals: {failures:?}"
    );
}

// Live protocol scenarios: matching pins, TLS modes, rejected auth,
// replacement/hostname mismatch before credentials, required STARTTLS,
// missing/rejected extensions, expired/private-key imports, hierarchy,
// delivery, and reconnect after restart.
#[tokio::test]
#[ignore = "requires canonical compatibility fixtures"]
async fn bridge_tls_protocol_integration() {
    use super::send::{test_smtp, SendFailure};
    let pem = std::fs::read_to_string(
        std::env::var("POSTAL_SNAP_MAIL_TEST_CA_CERT").expect("fixture certificate required"),
    )
    .unwrap();
    let endpoint = |name: &str, mode: TlsMode| ServerConfig {
        host: "127.0.0.1".into(),
        port: std::env::var(name)
            .unwrap_or_else(|_| panic!("missing fixture port {name}"))
            .parse()
            .unwrap(),
        tls_mode: mode,
        username: "fixture@example.test".into(),
        trusted_certificate: Some(pem.clone()),
    };
    let mut account = AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            id: "bridge-protocol-fixture".into(),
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
            default_body_format: crate::models::BodyFormat::Plain,
        },
        imap: endpoint("POSTAL_SNAP_BRIDGE_IMAP_TLS", TlsMode::Tls),
        smtp: endpoint("POSTAL_SNAP_BRIDGE_SMTP_TLS", TlsMode::Tls),
    };
    let draft = ComposeDraft {
        id: None,
        account_id: account.summary.id.clone(),
        from: None,
        to: vec!["recipient@example.test".into()],
        cc: vec![],
        bcc: vec![],
        subject: "Synthetic compatibility fixture".into(),
        html_body: String::new(),
        text_body: "Synthetic protocol body".into(),
        attachments: vec![],
        in_reply_to: None,
        references: None,
        send_at: None,
        body_format: crate::models::BodyFormat::Plain,
        source_message_id: None,
        source_kind: None,
        include_signature: true,
        importance: String::new(),
        request_receipt: false,
        reply_to: None,
    };
    for variable in [
        "POSTAL_SNAP_BRIDGE_EXPIRED_CERT",
        "POSTAL_SNAP_BRIDGE_PRIVATE_KEY",
    ] {
        let pem = std::fs::read_to_string(
            std::env::var(variable).expect("rejected import fixture required"),
        )
        .unwrap();
        assert!(
            crate::bridge::stage_certificate(pem).is_err(),
            "{variable} must reject before approval"
        );
    }
    let password = "fixture-password";
    for (imap_name, smtp_name, mode) in [
        (
            "POSTAL_SNAP_BRIDGE_IMAP_TLS",
            "POSTAL_SNAP_BRIDGE_SMTP_TLS",
            TlsMode::Tls,
        ),
        (
            "POSTAL_SNAP_BRIDGE_IMAP_STARTTLS",
            "POSTAL_SNAP_BRIDGE_SMTP_STARTTLS",
            TlsMode::StartTls,
        ),
    ] {
        account.imap = endpoint(imap_name, mode.clone());
        account.smtp = endpoint(smtp_name, mode);
        pool::forget(&account.summary.id);
        let lease = pool::checkout(&account, password)
            .await
            .expect("verified pooled fixture connection");
        assert!(!lease.capabilities.idle && !lease.capabilities.mv && !lease.capabilities.uidplus);
        assert!(
            !lease.capabilities.qresync,
            "rejected ENABLE must retain legacy sync"
        );
        let advertises_condstore = imap_name.ends_with("STARTTLS");
        assert_eq!(lease.capabilities.condstore, advertises_condstore);
        lease.release();
        let reused = pool::checkout(&account, password)
            .await
            .expect("pooled fixture reuse");
        assert!(!reused.capabilities.qresync);
        assert_eq!(reused.capabilities.condstore, advertises_condstore);
        reused.release();
        pool::forget(&account.summary.id);
        let mut session = connect_imap(&account.imap, password)
            .await
            .expect("matching IMAP pin");
        let capabilities = session.capabilities().await.unwrap();
        assert!(!capabilities.has_str("IDLE"));
        let names = session
            .list(None, Some("*"))
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert!(names.iter().any(|name| name.name() == "Labels/Project"));
        assert!(session
            .run_command_and_check_ok("ENABLE QRESYNC")
            .await
            .is_err());
        session.logout().await.unwrap();
        // Bridge labels/All Mail must not take special folder roles.
        let db = Database::memory();
        db.insert_account(&account).unwrap();
        let outcome = sync_account(
            &db,
            &account,
            password,
            &CachePolicy::default(),
            &mut Uncontended,
        )
        .await
        .unwrap();
        assert_eq!(outcome.folder_errors, 0);
        let folders = db.list_mailboxes(&account.summary.id).unwrap();
        for name in ["Labels", "Labels/Project", "Labels/Sent", "All Mail"] {
            let folder = folders
                .iter()
                .find(|folder| folder.name == name)
                .expect("original Bridge hierarchy name");
            assert_eq!(
                folder.role,
                crate::models::MailboxRole::Other,
                "Bridge folder {name} must remain personal"
            );
        }
        assert_eq!(
            folders
                .iter()
                .find(|folder| folder.name == "Archive")
                .unwrap()
                .role,
            crate::models::MailboxRole::Archive
        );
        assert_eq!(
            db.mailbox_for_role(&account.summary.id, "archive")
                .unwrap()
                .unwrap()
                .1,
            "Archive"
        );
        let mut manual = account.clone();
        manual.summary.id = "manual-protocol-fixture".into();
        manual.summary.provider = ProviderKind::Manual;
        let generic_db = Database::memory();
        generic_db.insert_account(&manual).unwrap();
        let outcome = sync_account(
            &generic_db,
            &manual,
            password,
            &CachePolicy::default(),
            &mut Uncontended,
        )
        .await
        .unwrap();
        assert_eq!(outcome.folder_errors, 0);
        let generic_folders = generic_db.list_mailboxes(&manual.summary.id).unwrap();
        assert_eq!(
            generic_folders
                .iter()
                .find(|folder| folder.name == "All Mail")
                .unwrap()
                .role,
            crate::models::MailboxRole::Archive
        );
        assert_eq!(
            generic_folders
                .iter()
                .find(|folder| folder.name == "Labels/Sent")
                .unwrap()
                .role,
            crate::models::MailboxRole::Sent
        );
        pool::forget(&manual.summary.id);
        pool::forget(&account.summary.id);

        assert!(connect_imap(&account.imap, "wrong-password").await.is_err());
        test_smtp(&account.smtp, &account.summary.email, password)
            .await
            .expect("matching SMTP pin");
        assert!(
            test_smtp(&account.smtp, &account.summary.email, "wrong-password")
                .await
                .is_err()
        );
        let prepared = prepare_message(&account, &draft).await.unwrap();
        send_prepared(&account, password, &draft, &prepared.bytes)
            .await
            .expect("same-connection pinned send");
    }
    for (imap_name, smtp_name, mode) in [
        (
            "POSTAL_SNAP_BRIDGE_IMAP_MISMATCH",
            "POSTAL_SNAP_BRIDGE_SMTP_MISMATCH",
            TlsMode::Tls,
        ),
        (
            "POSTAL_SNAP_BRIDGE_IMAP_WRONG_HOST",
            "POSTAL_SNAP_BRIDGE_SMTP_WRONG_HOST",
            TlsMode::Tls,
        ),
        (
            "POSTAL_SNAP_BRIDGE_IMAP_NO_STARTTLS",
            "POSTAL_SNAP_BRIDGE_SMTP_NO_STARTTLS",
            TlsMode::StartTls,
        ),
    ] {
        account.imap = endpoint(imap_name, mode.clone());
        account.smtp = endpoint(smtp_name, mode);
        assert!(
            connect_imap(&account.imap, password).await.is_err(),
            "{imap_name} must fail before LOGIN"
        );
        assert!(
            test_smtp(&account.smtp, &account.summary.email, password)
                .await
                .is_err(),
            "{smtp_name} must fail before AUTH"
        );
        let prepared = prepare_message(&account, &draft).await.unwrap();
        let error = send_prepared(&account, password, &draft, &prepared.bytes)
            .await
            .expect_err("negative fixture must refuse send");
        assert_ne!(error.kind, SendFailure::Uncertain);
    }
    account.imap = endpoint("POSTAL_SNAP_BRIDGE_IMAP_STARTTLS", TlsMode::StartTls);
    let mut session = connect_imap(&account.imap, password).await.unwrap();
    session
        .run_command_and_check_ok("XFIXTURERESTART")
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if session.noop().await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .is_ok(),
        "restart must close the old session"
    );
    let mut reconnected = false;
    for _ in 0..40 {
        if let Ok(mut fresh) = connect_imap(&account.imap, password).await {
            fresh.logout().await.unwrap();
            reconnected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        reconnected,
        "Bridge must reconnect after controlled restart"
    );
}

#[tokio::test]
#[ignore = "requires npm run test:mail-integration"]
async fn greenmail_protocol_integration() {
    assert_eq!(
        std::env::var("POSTAL_SNAP_MAIL_INTEGRATION").as_deref(),
        Ok("1")
    );
    let password = "mail-test-password";
    let account = AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            default_body_format: crate::models::BodyFormat::Html,
            id: "11111111-1111-4111-8111-111111111111".into(),
            provider: ProviderKind::Manual,
            provider_id: None,
            app_password_policy: None,
            app_password_url: None,
            password_format: None,
            email: "user@example.test".into(),
            display_name: "Postal Snap Test".into(),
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
            host: "localhost".into(),
            port: 3993,
            tls_mode: TlsMode::Tls,
            username: "user@example.test".into(),
        },
        smtp: ServerConfig {
            trusted_certificate: None,
            host: "localhost".into(),
            port: 3465,
            tls_mode: TlsMode::Tls,
            username: "user@example.test".into(),
        },
    };
    let setup = AccountSetupRequest {
        certificate_reference: None,
        provider: ProviderKind::Manual,
        provider_id: None,
        email: account.summary.email.clone(),
        display_name: account.summary.display_name.clone(),
        password: password.into(),
        imap: Some(account.imap.clone()),
        smtp: Some(account.smtp.clone()),
        cache_policy: None,
    };
    test_account(&setup, &account.imap, &account.smtp, password)
        .await
        .unwrap();
    assert!(connect_imap(&account.imap, "wrong-password").await.is_err());

    let mut session = connect_imap(&account.imap, password).await.unwrap();
    for mailbox in ["Drafts", "Sent", "Archive", "Trash", "Junk"] {
        let _ = session.create(mailbox).await;
    }
    session.logout().await.unwrap();

    let attachment_dir = tempfile::tempdir().unwrap();
    let attachment_path = attachment_dir.path().join("family-note.txt");
    std::fs::write(&attachment_path, b"attachment body").unwrap();
    let draft = ComposeDraft {
        body_format: crate::models::BodyFormat::Html,
        source_message_id: None,
        source_kind: None,
        include_signature: true,
        importance: String::new(),
        request_receipt: false,
        reply_to: None,
        id: None,
        account_id: account.summary.id.clone(),
        from: None,
        to: vec![account.summary.email.clone()],
        cc: vec![],
        bcc: vec![],
        subject: "GreenMail protocol check".into(),
        html_body: "<p>Protocol integration body</p>".into(),
        text_body: "Protocol integration body".into(),
        attachments: vec![ComposeAttachment {
            token: attachment_path.to_string_lossy().into(),
            filename: "family-note.txt".into(),
            content_type: Some("text/plain".into()),
            inline: false,
            content_id: None,
            size: None,
        }],
        in_reply_to: None,
        references: None,
        send_at: None,
    };
    let prepared = prepare_message(&account, &draft).await.unwrap();
    send_prepared(&account, password, &draft, &prepared.bytes)
        .await
        .unwrap();

    let db = Database::memory();
    db.insert_account(&account).unwrap();
    let mut inbox_message = None;
    let mut inbox_counts = None;
    for _ in 0..20 {
        sync_account(
            &db,
            &account,
            password,
            &CachePolicy::default(),
            &mut Uncontended,
        )
        .await
        .unwrap();
        let inbox = db
            .list_mailboxes(&account.summary.id)
            .unwrap()
            .into_iter()
            .find(|mailbox| mailbox.role == crate::models::MailboxRole::Inbox)
            .unwrap();
        inbox_message = db.list_messages(inbox.id, None, 10).unwrap().items.pop();
        inbox_counts = Some((inbox.total_count, inbox.unread_count));
        if inbox_message.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let summary = inbox_message.expect("SMTP delivery reached Inbox");
    assert_eq!(inbox_counts, Some((1, 1)));

    // Get Mail quick pass. Failure modes: (1) it downloads bodies or
    // backfill before returning, so Get Mail takes minutes; (2) it skips
    // new envelopes; (3) it reports no remaining work, so the worker
    // never downloads the skipped bodies.
    let quick_db = Database::memory();
    quick_db.insert_account(&account).unwrap();
    let quick = sync_account(
        &quick_db,
        &account,
        password,
        &CachePolicy::default(),
        &mut QuickPass,
    )
    .await
    .unwrap();
    let quick_inbox = quick_db
        .mailbox_id_for_name(&account.summary.id, "INBOX")
        .unwrap()
        .unwrap();
    assert_eq!(quick_db.cached_message_count(quick_inbox).unwrap(), 1);
    let progress = quick_db
        .account_sync_progress(&account.summary.id, &CachePolicy::default())
        .unwrap();
    assert_eq!(progress.bodies_done, 0);
    assert!(quick.more_work);
    run_until_settled(&quick_db, &account, password, &CachePolicy::default()).await;
    let progress = quick_db
        .account_sync_progress(&account.summary.id, &CachePolicy::default())
        .unwrap();
    assert_eq!(progress.bodies_done, 1);
    let downloaded = download_message(
        &account,
        password,
        "INBOX",
        summary.uid,
        summary.size,
        db.mailbox_uid_validity(&account.summary.id, "INBOX")
            .unwrap(),
        Some(summary.received_at.as_str()),
        || Ok(()),
    )
    .await
    .unwrap();
    assert!(downloaded.text_body.contains("Protocol integration body"));
    let attachment = downloaded.attachments.first().unwrap();
    let (_, bytes) = extract_attachment(&downloaded.raw_message, &attachment.id).unwrap();
    assert_eq!(bytes, b"attachment body");

    set_remote_flags(
        &account,
        password,
        "INBOX",
        summary.uid,
        db.mailbox_uid_validity(&account.summary.id, "INBOX")
            .unwrap(),
        Some(true),
        Some(true),
        None,
    )
    .await
    .unwrap();
    sync_account(
        &db,
        &account,
        password,
        &CachePolicy::default(),
        &mut Uncontended,
    )
    .await
    .unwrap();
    let inbox = db
        .list_mailboxes(&account.summary.id)
        .unwrap()
        .into_iter()
        .find(|mailbox| mailbox.role == crate::models::MailboxRole::Inbox)
        .unwrap();
    assert_eq!((inbox.total_count, inbox.unread_count), (1, 0));
    let search = server_search(
        &db,
        &account,
        password,
        &SearchQuery {
            account_id: account.summary.id.clone(),
            mailbox_id: Some(summary.mailbox_id),
            text: "protocol check".into(),
            all_folders: false,
            resume_after_mailbox_id: None,
            limit: 25,
        },
        &mut Uncontended,
    )
    .await
    .unwrap();
    assert!(!search.messages.is_empty());

    let draft_message_id = "<draft-22222222-2222-4222-8222-222222222222-1@run.rosie.snap>";
    let draft_bytes = prepare_draft_message(&account, &draft, draft_message_id)
        .await
        .unwrap();
    let remote = upsert_remote_draft(
        &account,
        password,
        "Drafts",
        draft_message_id,
        &draft_bytes,
        None,
        None,
    )
    .await
    .unwrap();
    let snapshot = fetch_remote_drafts(
        &account,
        password,
        "Drafts",
        &std::collections::HashSet::new(),
    )
    .await
    .unwrap();
    assert!(snapshot.uids.contains(&remote.uid));
    assert!(snapshot
        .drafts
        .iter()
        .any(|item| item.message_id.as_deref() == Some(draft_message_id)));

    ensure_sent_copy(
        &account,
        password,
        "Sent",
        &prepared.message_id,
        &prepared.bytes,
    )
    .await
    .unwrap();
    ensure_sent_copy(
        &account,
        password,
        "Sent",
        &prepared.message_id,
        &prepared.bytes,
    )
    .await
    .unwrap();

    let mut session = connect_imap(&account.imap, password).await.unwrap();
    let sent_status = session.status("Sent", "(MESSAGES)").await.unwrap();
    assert_eq!(sent_status.exists, 1);
    session.logout().await.unwrap();

    let wake = Notify::new();
    wake.notify_one();
    tokio::time::timeout(
        Duration::from_secs(5),
        idle_inbox(&db, &account, password, &wake, Duration::from_secs(120)),
    )
    .await
    .expect("IDLE interruption timed out")
    .unwrap();
    move_remote(
        &account,
        password,
        "INBOX",
        "Archive",
        summary.uid,
        db.mailbox_uid_validity(&account.summary.id, "INBOX")
            .unwrap(),
        MoveOptions::default(),
    )
    .await
    .unwrap();
    let mut reconnected = connect_imap(&account.imap, password).await.unwrap();
    let inbox_status = reconnected.status("INBOX", "(MESSAGES)").await.unwrap();
    let archive_status = reconnected.status("Archive", "(MESSAGES)").await.unwrap();
    assert_eq!(inbox_status.exists, 0);
    assert_eq!(archive_status.exists, 1);
    reconnected.logout().await.unwrap();
}

/// Hooks that delete a folder on the server at the first yield point, after
/// LIST but before that folder's STATUS, to prove one missing folder does
/// not end the pass (S4) and that yielding reacquires the account (W1).
struct DeleteFolderAtFirstYield {
    account: AccountRecord,
    password: &'static str,
    folder: &'static str,
    pending: bool,
    visited: Vec<String>,
}

impl SyncHooks for DeleteFolderAtFirstYield {
    fn contended(&self) -> bool {
        self.pending
    }

    async fn yield_account(&mut self) {
        self.pending = false;
        let mut session = connect_imap(&self.account.imap, self.password)
            .await
            .unwrap();
        session.delete(self.folder).await.unwrap();
        session.logout().await.unwrap();
    }

    fn progress(&mut self, folder: &str) {
        self.visited.push(folder.to_string());
    }

    // The test account has no vault entry; CI runners have no keyring.
    fn current_password(&self, _account_id: &str) -> Result<zeroize::Zeroizing<String>, String> {
        Ok(zeroize::Zeroizing::new(self.password.to_string()))
    }
}

/// Hooks for a user-started Get Mail pass.
struct QuickPass;

impl SyncHooks for QuickPass {
    fn contended(&self) -> bool {
        false
    }

    async fn yield_account(&mut self) {}

    fn progress(&mut self, _folder: &str) {}

    fn quick(&self) -> bool {
        true
    }
}

fn imap_date(days_ago: i64, offset_minutes: i64) -> String {
    let stamp = crate::date_time::now_utc() - time::Duration::days(days_ago)
        + time::Duration::minutes(offset_minutes);
    let month = match stamp.month() {
        time::Month::January => "Jan",
        time::Month::February => "Feb",
        time::Month::March => "Mar",
        time::Month::April => "Apr",
        time::Month::May => "May",
        time::Month::June => "Jun",
        time::Month::July => "Jul",
        time::Month::August => "Aug",
        time::Month::September => "Sep",
        time::Month::October => "Oct",
        time::Month::November => "Nov",
        time::Month::December => "Dec",
    };
    format!(
        "\"{:02}-{month}-{:04} {:02}:{:02}:{:02} +0000\"",
        stamp.day(),
        stamp.year(),
        stamp.hour(),
        stamp.minute(),
        stamp.second()
    )
}

async fn run_until_settled(
    db: &Database,
    account: &AccountRecord,
    password: &str,
    policy: &CachePolicy,
) {
    for _ in 0..60 {
        let outcome = sync_account(db, account, password, policy, &mut Uncontended)
            .await
            .unwrap();
        if !outcome.more_work {
            return;
        }
    }
    panic!("sync never settled");
}

/// Download policy, backfill, prefetch, expunge and pool behaviour against
/// a real IMAP server. Covers E2, E3, E5, S2, S4, S5, S8, W1, W6 and W10
/// from docs/SYNC_FAILURE_MODES.md.
// Watcher failure mode: a second client's APPEND never reaches the actor,
// so new mail waits for the IDLE refresh instead of a prompt INBOX pass.
#[tokio::test]
#[ignore = "requires npm run test:mail-integration"]
async fn greenmail_watcher_requests_inbox_wake_on_append() {
    use super::watch::{run_with_secret, SecretSource};
    use crate::commands::{wait_for, wake, AccountActor};
    use std::sync::Arc;
    assert_eq!(
        std::env::var("POSTAL_SNAP_MAIL_INTEGRATION").as_deref(),
        Ok("1")
    );
    let password = "mail-test-password";
    let account = AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            default_body_format: crate::models::BodyFormat::Html,
            id: "77777777-7777-4777-8777-777777777777".into(),
            provider: ProviderKind::Manual,
            provider_id: None,
            app_password_policy: None,
            app_password_url: None,
            password_format: None,
            email: "user@example.test".into(),
            display_name: "Watcher".into(),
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
            host: "localhost".into(),
            port: 3993,
            tls_mode: TlsMode::Tls,
            username: "user@example.test".into(),
        },
        smtp: ServerConfig {
            trusted_certificate: None,
            host: "localhost".into(),
            port: 3465,
            tls_mode: TlsMode::Tls,
            username: "user@example.test".into(),
        },
    };
    let db = Database::memory();
    db.insert_account(&account).unwrap();
    let actor = Arc::new(AccountActor::new());
    let watcher = tokio::spawn(run_with_secret(
        account.summary.id.clone(),
        db.clone(),
        actor.clone(),
        SecretSource::Fixed(password.into()),
    ));
    // Activation requests a catch-up INBOX pass; drop it before the append.
    let mut active = false;
    for _ in 0..200 {
        if actor.watch().active() {
            active = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(active, "watcher never reached IDLE");
    // Active is set just before IDLE starts; let the session settle.
    tokio::time::sleep(Duration::from_millis(500)).await;
    actor.take_reasons();

    let mut second = connect_imap(&account.imap, password).await.unwrap();
    second
            .append(
                "INBOX",
                None,
                None,
                "From: sender@example.test\r\nTo: user@example.test\r\nSubject: watch\r\nMessage-ID: <watch-1@example.test>\r\n\r\nWatcher body\r\n",
            )
            .await
            .unwrap();
    second.logout().await.unwrap();

    let woke = tokio::time::timeout(Duration::from_secs(10), wait_for(&actor, wake::INBOX)).await;
    watcher.abort();
    assert!(woke.is_ok(), "watcher did not request an INBOX wake");
    assert_ne!(actor.take_reasons() & wake::INBOX, 0);

    // Remove the probe so the shared fixture mailbox keeps its counts.
    let mut cleaner = connect_imap(&account.imap, password).await.unwrap();
    cleaner.select("INBOX").await.unwrap();
    let uids = cleaner
        .uid_search("HEADER Message-ID <watch-1@example.test>")
        .await
        .unwrap();
    if !uids.is_empty() {
        let set = uids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let _: Vec<_> = cleaner
            .uid_store(&set, "+FLAGS.SILENT (\\Deleted)")
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        let _: Vec<_> = cleaner
            .expunge()
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
    }
    cleaner.logout().await.ok();
}

#[tokio::test]
#[ignore = "requires npm run test:mail-integration"]
async fn greenmail_protocol_integration_history() {
    assert_eq!(
        std::env::var("POSTAL_SNAP_MAIL_INTEGRATION").as_deref(),
        Ok("1")
    );
    let password = "mail-test-password";
    let account = AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            default_body_format: crate::models::BodyFormat::Html,
            id: "44444444-4444-4444-8444-444444444444".into(),
            provider: ProviderKind::Manual,
            provider_id: None,
            app_password_policy: None,
            app_password_url: None,
            password_format: None,
            email: "history@example.test".into(),
            display_name: "History".into(),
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
            host: "localhost".into(),
            port: 3993,
            tls_mode: TlsMode::Tls,
            username: "history@example.test".into(),
        },
        smtp: ServerConfig {
            trusted_certificate: None,
            host: "localhost".into(),
            port: 3465,
            tls_mode: TlsMode::Tls,
            username: "history@example.test".into(),
        },
    };

    // W6: a rejected password is an authentication failure, not a
    // connection problem, so the worker parks instead of retrying.
    let mut wrong = account.clone();
    wrong.summary.id = "55555555-5555-4555-8555-555555555555".into();
    let rejected = sync_account(
        &Database::memory(),
        &wrong,
        "wrong-password",
        &CachePolicy::default(),
        &mut Uncontended,
    )
    .await
    .unwrap_err();
    // The worker parks on the kind, not on the wording.
    assert_eq!(rejected.kind, super::failure::FailureKind::SignInRejected);
    assert_eq!(
        crate::models::IpcError::from(rejected.message.as_str()).code,
        "authenticationFailed"
    );

    // 300 messages older than a year, then 100 from the last ten days,
    // appended oldest first so UID order matches arrival order.
    let mut session = connect_imap(&account.imap, password).await.unwrap();
    for folder in ["Doomed", "Zeta"] {
        let _ = session.create(folder).await;
    }
    for index in 0..400i64 {
        let (days, label) = if index < 300 {
            (400 - index / 10, "old")
        } else {
            (10 - (index - 300) / 10, "recent")
        };
        let body = format!(
                "From: Sender <sender@example.test>\r\nTo: history@example.test\r\nSubject: {label} {index}\r\nMessage-ID: <history-{index}@example.test>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nBody {index}\r\n"
            );
        session
            .append(
                "INBOX",
                Some("(\\Seen)"),
                Some(&imap_date(days, index)),
                body,
            )
            .await
            .unwrap();
    }
    // S8: a message whose MIME exceeds safe limits always fails to parse.
    let mut poison = String::from(
            "From: Sender <sender@example.test>\r\nTo: history@example.test\r\nSubject: poison\r\nMessage-ID: <poison@example.test>\r\n",
        );
    for depth in 0..70 {
        poison.push_str(&format!(
            "Content-Type: multipart/mixed; boundary=\"b{depth}\"\r\n\r\n--b{depth}\r\n"
        ));
    }
    session
        .append("INBOX", None, Some(&imap_date(1, 0)), poison)
        .await
        .unwrap();
    session
        .append(
            "Zeta",
            None,
            Some(&imap_date(1, 0)),
            "From: a@example.test\r\nSubject: zeta\r\n\r\nzeta\r\n",
        )
        .await
        .unwrap();
    let capabilities = session.capabilities().await.unwrap();
    println!(
        "GreenMail CONDSTORE advertised: {}",
        capabilities.has_str("CONDSTORE")
    );
    session.logout().await.unwrap();

    let db = Database::memory();
    db.insert_account(&account).unwrap();
    let account_id = account.summary.id.clone();
    let recent = CachePolicy {
        mode: "recent".into(),
        days: 90,
        max_bytes: 0,
    };
    db.set_account_cache_policy(&account_id, &recent, &CachePolicy::default())
        .unwrap();

    // S4 and W1: the first pass yields before INBOX; "Doomed" vanishes in
    // between. The pass records one folder error and still syncs Zeta.
    let mut hooks = DeleteFolderAtFirstYield {
        account: account.clone(),
        password,
        folder: "Doomed",
        pending: true,
        visited: Vec::new(),
    };
    let first = sync_account(&db, &account, password, &recent, &mut hooks)
        .await
        .unwrap();
    assert_eq!(first.folder_errors, 1);
    assert!(hooks.visited.iter().any(|folder| folder == "Zeta"));
    let zeta = db
        .mailbox_id_for_name(&account_id, "Zeta")
        .unwrap()
        .unwrap();
    assert_eq!(db.cached_message_count(zeta).unwrap(), 1);

    // E5 and S5: Recent mode stops backfill at the cutoff and downloads
    // bodies only inside it.
    run_until_settled(&db, &account, password, &recent).await;
    let inbox = db
        .mailbox_id_for_name(&account_id, "INBOX")
        .unwrap()
        .unwrap();
    let meta = db.mailbox_sync_meta(inbox).unwrap();
    assert_eq!(meta.backfill_state, "cutoff");
    let cached_recent = db.cached_message_count(inbox).unwrap();
    assert!(
        (101..300).contains(&cached_recent),
        "cached {cached_recent} envelopes"
    );
    let progress = db.account_sync_progress(&account_id, &recent).unwrap();
    assert_eq!(progress.bodies_done, 101, "100 recent bodies plus Zeta");

    // S8: the poison message failed once and is not retried every pass.
    let failures = || -> i64 {
        db.conn()
            .unwrap()
            .query_row(
                "SELECT prefetch_failures FROM messages WHERE subject='poison'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    };
    assert_eq!(failures(), 1);
    sync_account(&db, &account, password, &recent, &mut Uncontended)
        .await
        .unwrap();
    assert_eq!(failures(), 1);

    // "Load older messages" reaches past the cutoff without changing it.
    let (added, has_more) = load_older_messages(&db, &account, password, "INBOX")
        .await
        .unwrap();
    assert!(added > 0 && has_more);
    assert_eq!(
        db.mailbox_sync_meta(inbox).unwrap().backfill_state,
        "cutoff"
    );

    // E2: switching to Download all resumes backfill to the first message
    // and downloads every body.
    assert!(db
        .set_account_cache_policy(
            &account_id,
            &CachePolicy {
                mode: "full".into(),
                days: 0,
                max_bytes: 0,
            },
            &CachePolicy::default()
        )
        .unwrap());
    let full = db
        .account_cache_policy(&account_id, &CachePolicy::default())
        .unwrap();
    run_until_settled(&db, &account, password, &full).await;
    assert_eq!(db.cached_message_count(inbox).unwrap(), 401);
    assert_eq!(
        db.mailbox_sync_meta(inbox).unwrap().backfill_state,
        "complete"
    );
    let progress = db.account_sync_progress(&account_id, &full).unwrap();
    assert_eq!(progress.envelopes_done, progress.envelopes_total);
    assert_eq!(progress.bodies_done, 401, "every parseable body");

    // S2: a lower EXISTS count only suspects expunges. UID SEARCH must remove
    // absent cached UIDs even when CONDSTORE has no saved MODSEQ to compare.
    let mut other = connect_imap(&account.imap, password).await.unwrap();
    other.select("INBOX").await.unwrap();
    other
        .store("1:5", "+FLAGS.SILENT (\\Deleted)")
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    other
        .expunge()
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    other.logout().await.unwrap();
    sync_account(&db, &account, password, &full, &mut Uncontended)
        .await
        .unwrap();
    assert_eq!(db.cached_message_count(inbox).unwrap(), 396);

    // W10: after forgetting the pooled session, a changed password is
    // really used; the parked login is not silently reused.
    pool::checkout(&account, password).await.unwrap().release();
    pool::forget(&account_id);
    assert!(pool::checkout(&account, "wrong-password").await.is_err());
}

/// Get Mail timing against a real iCloud account. Prints step timings and
/// capability names only; no addresses, subjects, or server text.
#[tokio::test]
#[ignore = "requires POSTAL_SNAP_TEST_ICLOUD_EMAIL and POSTAL_SNAP_TEST_ICLOUD_PASSWORD"]
async fn icloud_live_sync_timing() {
    use std::time::Instant;
    let email = std::env::var("POSTAL_SNAP_TEST_ICLOUD_EMAIL").unwrap();
    let password = std::env::var("POSTAL_SNAP_TEST_ICLOUD_PASSWORD").unwrap();
    let request = AccountSetupRequest {
        certificate_reference: None,
        provider: ProviderKind::Icloud,
        provider_id: None,
        email: email.clone(),
        display_name: "Timing".into(),
        password: password.clone(),
        imap: None,
        smtp: None,
        cache_policy: None,
    };
    let (imap, smtp) = crate::models::validated_setup(&request).unwrap();
    let (imap, smtp) = test_account(&request, &imap, &smtp, &password)
        .await
        .unwrap();

    let started = Instant::now();
    let mut session = connect_imap(&imap, &password).await.unwrap();
    eprintln!("login: {:?}", started.elapsed());
    let step = Instant::now();
    let caps = session.capabilities().await.unwrap();
    let mut names: Vec<String> = caps.iter().map(|cap| format!("{cap:?}")).collect();
    names.sort();
    eprintln!("capability: {:?} -> {}", step.elapsed(), names.join(" "));
    if caps.has_str("QRESYNC") {
        let step = Instant::now();
        let enabled = session.run_command_and_check_ok("ENABLE QRESYNC").await;
        eprintln!(
            "enable qresync: {:?} ok={}",
            step.elapsed(),
            enabled.is_ok()
        );
        let step = Instant::now();
        let selected = session.examine("INBOX").await.unwrap();
        eprintln!("examine: {:?}", step.elapsed());
        let step = Instant::now();
        let since = selected
            .highest_modseq
            .unwrap_or(1)
            .saturating_sub(1)
            .max(1);
        let rows = tokio::time::timeout(
            IMAP_COMMAND_TIMEOUT,
            session
                .uid_fetch(
                    "1:*",
                    format!("(UID FLAGS) (CHANGEDSINCE {since} VANISHED)"),
                )
                .await
                .unwrap()
                .try_collect::<Vec<_>>(),
        )
        .await;
        eprintln!(
            "changedsince+vanished: {:?} result={}",
            step.elapsed(),
            match &rows {
                Ok(Ok(rows)) => format!("{} rows", rows.len()),
                Ok(Err(_)) => "error".into(),
                Err(_) => "TIMEOUT".into(),
            }
        );
    }
    let _ = session.logout().await;

    let account = AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            default_body_format: crate::models::BodyFormat::Html,
            id: "66666666-6666-4666-8666-666666666666".into(),
            provider: ProviderKind::Icloud,
            provider_id: None,
            app_password_policy: None,
            app_password_url: None,
            password_format: None,
            email,
            display_name: "Timing".into(),
            sync_state: "idle".into(),
            error: None,
            aliases: vec![],
            auth_method: "password".into(),
            signature: String::new(),
            signature_html: String::new(),
            reply_to: String::new(),
            color: None,
        },
        imap,
        smtp,
    };
    let db = Database::memory();
    db.insert_account(&account).unwrap();
    for pass in 1..=3 {
        let step = Instant::now();
        let result = sync_account(
            &db,
            &account,
            &password,
            &CachePolicy::default(),
            &mut Uncontended,
        )
        .await;
        eprintln!(
            "sync pass {pass}: {:?} ok={}",
            step.elapsed(),
            result.is_ok()
        );
    }
    // An instant `Changed` with no new mail means IDLE wakes itself and
    // the worker loops full passes (the "Checking mail…" spinner).
    let wake = tokio::sync::Notify::new();
    for round in 1..=3 {
        let step = Instant::now();
        let outcome = idle_inbox(&db, &account, &password, &wake, Duration::from_secs(15)).await;
        eprintln!("idle {round}: {:?} -> {outcome:?}", step.elapsed());
    }
    // Get Mail interrupts IDLE; this is how long it waits for the lock.
    let step = Instant::now();
    let (outcome, ()) = tokio::join!(
        idle_inbox(&db, &account, &password, &wake, Duration::from_secs(60)),
        async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            wake.notify_one();
        }
    );
    eprintln!("idle interrupt: {:?} -> {outcome:?}", step.elapsed());
}

#[tokio::test]
#[ignore = "requires POSTAL_SNAP_TEST_ICLOUD_EMAIL and POSTAL_SNAP_TEST_ICLOUD_PASSWORD"]
async fn icloud_live_connection_smoke() {
    let email = std::env::var("POSTAL_SNAP_TEST_ICLOUD_EMAIL")
        .expect("set POSTAL_SNAP_TEST_ICLOUD_EMAIL outside the repository");
    let password = std::env::var("POSTAL_SNAP_TEST_ICLOUD_PASSWORD")
        .expect("set POSTAL_SNAP_TEST_ICLOUD_PASSWORD outside the repository");
    let request = AccountSetupRequest {
        certificate_reference: None,
        provider: ProviderKind::Icloud,
        provider_id: None,
        email,
        display_name: "Postal Snap Test".into(),
        password,
        imap: None,
        smtp: None,
        cache_policy: None,
    };
    let (imap, smtp) = crate::models::validated_setup(&request).unwrap();
    test_account(&request, &imap, &smtp, &request.password)
        .await
        .unwrap();
}

#[test]
fn extracts_xml_tag_values_with_namespaces() {
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:propstat>
      <D:prop>
        <D:current-user-principal>
          <D:href>/12345/principal/</D:href>
        </D:current-user-principal>
      </D:prop>
    </D:propstat>
  </D:response>
</D:multistatus>"#;
    let principal = extract_tag_value(xml, "current-user-principal").unwrap();
    assert!(principal.contains("/12345/principal/"));
    let href = extract_tag_value(&principal, "href").unwrap();
    assert_eq!(href, "/12345/principal/");
}

#[test]
fn decodes_rfc2047_encoded_imap_text() {
    // "Hello World" encoded in Base64 UTF-8
    let encoded = b"=?UTF-8?B?SGVsbG8gV29ybGQ=?=";
    assert_eq!(decode_imap_text(encoded), "Hello World");

    // Plain text passes through untouched
    let plain = b"Standard English Subject";
    assert_eq!(decode_imap_text(plain), "Standard English Subject");
}

#[test]
fn icloud_principal_host_allowlist_blocks_redirect_targets() {
    assert!(is_allowed_icloud_principal_host("caldav.icloud.com"));
    assert!(is_allowed_icloud_principal_host("p123-caldav.icloud.com"));
    assert!(is_allowed_icloud_principal_host("caldav.apple.com"));
    assert!(!is_allowed_icloud_principal_host("www.icloud.com"));
    assert!(!is_allowed_icloud_principal_host("apple.com"));
    assert!(!is_allowed_icloud_principal_host("evil.example.com"));
    assert!(!is_allowed_icloud_principal_host(
        "icloud.com.evil.example.com"
    ));
    assert!(!is_allowed_icloud_principal_host(""));
    assert_eq!(
        icloud_follow_up_url("/12345/principal/").as_deref(),
        Some("https://caldav.icloud.com/12345/principal/")
    );
    assert_eq!(
        icloud_follow_up_url("https://p123-caldav.icloud.com/principal/").as_deref(),
        Some("https://p123-caldav.icloud.com/principal/")
    );
    assert!(icloud_follow_up_url("http://caldav.icloud.com/principal/").is_none());
    assert!(icloud_follow_up_url("https://www.icloud.com/principal/").is_none());
    assert!(icloud_follow_up_url("https://user:pass@caldav.icloud.com/").is_none());
}

#[tokio::test]
#[ignore = "requires npm run test:mail-integration"]
async fn greenmail_replay_rejects_incomplete_full_body_evidence() {
    let password = "mail-test-password";
    let account = AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            default_body_format: crate::models::BodyFormat::Html,
            id: "77777777-7777-4777-8777-777777777777".into(),
            provider: ProviderKind::Manual,
            provider_id: None,
            app_password_policy: None,
            app_password_url: None,
            password_format: None,
            email: "user@example.test".into(),
            display_name: "Postal Snap Test".into(),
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
            host: "localhost".into(),
            port: 3993,
            tls_mode: TlsMode::Tls,
            username: "user@example.test".into(),
        },
        smtp: ServerConfig {
            trusted_certificate: None,
            host: "localhost".into(),
            port: 3465,
            tls_mode: TlsMode::Tls,
            username: "user@example.test".into(),
        },
    };
    let mut session = connect_imap(&account.imap, password).await.unwrap();
    for folder in [
        "AuditCopySource",
        "AuditCopyDestination",
        "AuditMoveSource",
        "AuditMoveDestination",
    ] {
        let _ = session.create(folder).await;
    }
    let copy_id = "<audit-copy-collision@example.test>";
    session
        .append(
            "AuditCopySource",
            None,
            None,
            format!("Message-ID: {copy_id}\r\n\r\nCOPY-SOURCE-CONTENT\r\n"),
        )
        .await
        .unwrap();
    session
        .append(
            "AuditCopyDestination",
            None,
            None,
            format!("Message-ID: {copy_id}\r\n\r\nCOPY-EXISTING-CONTENT\r\n"),
        )
        .await
        .unwrap();
    let selected = session.select("AuditCopySource").await.unwrap();
    let copy_uid = *session
        .uid_search("ALL")
        .await
        .unwrap()
        .iter()
        .next()
        .unwrap();
    let copy_validity = selected.uid_validity;

    let move_id = "<audit-move-collision@example.test>";
    session
        .append(
            "AuditMoveSource",
            None,
            None,
            format!("Message-ID: {move_id}\r\n\r\nMOVE-SOURCE-CONTENT\r\n"),
        )
        .await
        .unwrap();
    session
        .append(
            "AuditMoveDestination",
            None,
            None,
            format!("Message-ID: {move_id}\r\n\r\nMOVE-EXISTING-CONTENT\r\n"),
        )
        .await
        .unwrap();
    let selected = session.select("AuditMoveSource").await.unwrap();
    let move_uid = *session
        .uid_search("ALL")
        .await
        .unwrap()
        .iter()
        .next()
        .unwrap();
    let move_validity = selected.uid_validity;
    session.logout().await.unwrap();

    super::copy_remote(
        &account,
        password,
        "AuditCopySource",
        "AuditCopyDestination",
        copy_uid,
        copy_validity,
        super::CopyOptions {
            message_id: Some(copy_id),
            dedupe_existing: true,
        },
    )
    .await
    .expect_err("a partial RFC822.SIZE response must not confirm copy identity");
    super::move_remote(
        &account,
        password,
        "AuditMoveSource",
        "AuditMoveDestination",
        move_uid,
        move_validity,
        super::MoveOptions {
            message_id: Some(move_id),
            dedupe_existing: true,
            replay_flags: None,
            junk_keyword: None,
        },
    )
    .await
    .expect_err("a partial RFC822.SIZE response must not confirm move identity");
    pool::forget(&account.summary.id);

    let mut verify = connect_imap(&account.imap, password).await.unwrap();
    assert_eq!(
        verify
            .status("AuditCopyDestination", "(MESSAGES)")
            .await
            .unwrap()
            .exists,
        1,
        "incomplete content evidence must not copy or suppress a message"
    );
    assert_eq!(
        verify
            .status("AuditMoveSource", "(MESSAGES)")
            .await
            .unwrap()
            .exists,
        1,
        "incomplete content evidence must keep the move source"
    );
    assert_eq!(
        verify
            .status("AuditMoveDestination", "(MESSAGES)")
            .await
            .unwrap()
            .exists,
        1,
        "incomplete content evidence must not move or deduplicate"
    );
    verify.logout().await.unwrap();
}

// Archive writes the queued \Answered first, then moves. The archive copy
// must keep it, or the reply mark is lost on the server.
#[tokio::test]
#[ignore = "requires npm run test:mail-integration"]
async fn greenmail_archive_keeps_answered_set_before_move() {
    let password = "mail-test-password";
    let account = AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            default_body_format: crate::models::BodyFormat::Html,
            id: "88888888-8888-4888-8888-888888888888".into(),
            provider: ProviderKind::Manual,
            provider_id: None,
            app_password_policy: None,
            app_password_url: None,
            password_format: None,
            email: "user@example.test".into(),
            display_name: "Postal Snap Test".into(),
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
            host: "localhost".into(),
            port: 3993,
            tls_mode: TlsMode::Tls,
            username: "user@example.test".into(),
        },
        smtp: ServerConfig {
            trusted_certificate: None,
            host: "localhost".into(),
            port: 3465,
            tls_mode: TlsMode::Tls,
            username: "user@example.test".into(),
        },
    };
    let mut session = connect_imap(&account.imap, password).await.unwrap();
    for folder in ["AuditKeywordSource", "AuditKeywordArchive"] {
        let _ = session.create(folder).await;
    }
    let message_id = "<audit-keyword-archive@example.test>";
    session
        .append(
            "AuditKeywordSource",
            None,
            None,
            format!("Message-ID: {message_id}\r\n\r\nKEYWORD-CONTENT\r\n"),
        )
        .await
        .unwrap();
    let selected = session.select("AuditKeywordSource").await.unwrap();
    let uid = *session
        .uid_search("ALL")
        .await
        .unwrap()
        .iter()
        .next()
        .unwrap();
    let validity = selected.uid_validity;
    session.logout().await.unwrap();

    super::set_remote_keyword(
        &account,
        password,
        "AuditKeywordSource",
        uid,
        validity,
        super::SourceKeyword::Answered,
    )
    .await
    .unwrap();
    super::move_remote(
        &account,
        password,
        "AuditKeywordSource",
        "AuditKeywordArchive",
        uid,
        validity,
        super::MoveOptions {
            message_id: Some(message_id),
            dedupe_existing: false,
            replay_flags: None,
            junk_keyword: None,
        },
    )
    .await
    .unwrap();

    let mut verify = connect_imap(&account.imap, password).await.unwrap();
    let destination = verify.select("AuditKeywordArchive").await.unwrap();
    assert_eq!(destination.exists, 1);
    let archived = verify
        .uid_fetch("1:*", "(UID FLAGS)")
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let (answered, forwarded) = super::parse::reply_flags(&archived[0]);
    assert!(answered, "archive copy lost the queued \\Answered");
    assert!(!forwarded);
    verify.logout().await.unwrap();
}

// Batched replay moves a whole UID set with one MOVE. Each message must
// land in the destination exactly once and leave the source.
#[tokio::test]
#[ignore = "requires npm run test:mail-integration"]
async fn greenmail_batch_move_lands_every_message_once() {
    assert_eq!(
        std::env::var("POSTAL_SNAP_MAIL_INTEGRATION").as_deref(),
        Ok("1")
    );
    let password = "mail-test-password";
    let account = AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            default_body_format: crate::models::BodyFormat::Html,
            id: "99999999-9999-4999-8999-999999999999".into(),
            provider: ProviderKind::Manual,
            provider_id: None,
            app_password_policy: None,
            app_password_url: None,
            password_format: None,
            email: "user@example.test".into(),
            display_name: "Postal Snap Test".into(),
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
            host: "localhost".into(),
            port: 3993,
            tls_mode: TlsMode::Tls,
            username: "user@example.test".into(),
        },
        smtp: ServerConfig {
            trusted_certificate: None,
            host: "localhost".into(),
            port: 3465,
            tls_mode: TlsMode::Tls,
            username: "user@example.test".into(),
        },
    };
    // A unique suffix keeps reruns against a persistent server independent.
    let suffix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let source = format!("AuditBatchSource{suffix}");
    let destination = format!("AuditBatchDestination{suffix}");
    let count = 50usize;
    let mut session = connect_imap(&account.imap, password).await.unwrap();
    session.create(&source).await.unwrap();
    session.create(&destination).await.unwrap();
    for index in 0..count {
        session
            .append(
                &source,
                None,
                None,
                format!(
                    "Message-ID: <batch-{index}-{suffix}@example.test>\r\n\r\nBATCH-{index}\r\n"
                ),
            )
            .await
            .unwrap();
    }
    let selected = session.select(&source).await.unwrap();
    let validity = selected.uid_validity;
    let mut uids: Vec<u32> = session
        .uid_search("ALL")
        .await
        .unwrap()
        .into_iter()
        .collect();
    uids.sort_unstable();
    assert_eq!(uids.len(), count);
    assert!(
        session.capabilities().await.unwrap().has_str("MOVE"),
        "batched replay needs the MOVE capability on this server"
    );
    session.logout().await.unwrap();

    super::move_remote_uids_with_junk(
        &account,
        password,
        &source,
        &destination,
        &uids,
        validity,
        None,
    )
    .await
    .expect("batch move should succeed");
    pool::forget(&account.summary.id);

    let mut verify = connect_imap(&account.imap, password).await.unwrap();
    assert_eq!(
        verify.status(&source, "(MESSAGES)").await.unwrap().exists,
        0,
        "the batch move must remove every source message"
    );
    assert_eq!(
        verify
            .status(&destination, "(MESSAGES)")
            .await
            .unwrap()
            .exists,
        count as u32,
        "the batch move must land every message"
    );
    verify.select(&destination).await.unwrap();
    for index in 0..count {
        let found = verify
            .uid_search(&format!(
                "HEADER Message-ID \"<batch-{index}-{suffix}@example.test>\""
            ))
            .await
            .unwrap();
        assert_eq!(found.len(), 1, "message {index} must land exactly once");
    }
    verify.logout().await.unwrap();
}

fn loopback_bridge_account(id: &str, port: u16) -> AccountRecord {
    let server = ServerConfig {
        host: "127.0.0.1".into(),
        port,
        tls_mode: TlsMode::Tls,
        username: "fixture@example.test".into(),
        trusted_certificate: Some(super::test_tls::CERT_PEM.into()),
    };
    AccountRecord {
        summary: AccountSummary {
            notify_new_mail: true,
            id: id.into(),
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
            default_body_format: crate::models::BodyFormat::Plain,
        },
        imap: server.clone(),
        smtp: server,
    }
}

fn imap_line_ok(tag: &str, msg: &str) -> Vec<u8> {
    format!("{tag} OK {msg}\r\n").into_bytes()
}

fn imap_literal_fetch(uid: u32, flags: &str, size: u64, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "* 1 FETCH (UID {uid} FLAGS ({flags}) RFC822.SIZE {size} INTERNALDATE \"18-Aug-2026 12:00:00 +0000\" BODY[] {{{}}}\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out.extend_from_slice(b")\r\n");
    out
}

#[tokio::test]
async fn sync_folder_failure_does_not_commit_uid_next_and_recovers_on_retry() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    let fail_fetch = Arc::new(AtomicBool::new(true));
    let fail_flag = fail_fetch.clone();
    let (port, _, server) = super::test_tls::spawn_imap_server(move |tag, verb, rest| {
        let fail = fail_flag.load(Ordering::SeqCst);
        let tag = tag.to_string();
        let verb = verb.to_string();
        let rest = rest.to_string();
        Box::pin(async move {
            let reply = match verb.as_str() {
                "CAPABILITY" => format!("* CAPABILITY IMAP4rev1 UIDPLUS\r\n{tag} OK done\r\n").into_bytes(),
                "LOGIN" | "NOOP" | "LOGOUT" => imap_line_ok(&tag, "ok"),
                "LIST" => format!("* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK list\r\n").into_bytes(),
                "STATUS" => format!("* STATUS \"INBOX\" (MESSAGES 1 UNSEEN 1 UIDNEXT 2 UIDVALIDITY 10)\r\n{tag} OK status\r\n").into_bytes(),
                "EXAMINE" | "SELECT" => format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 10]\r\n* OK [UIDNEXT 2]\r\n* OK [PERMANENTFLAGS (\\Seen \\Flagged \\*)]\r\n{tag} OK selected\r\n").into_bytes(),
                "UID" if rest.to_ascii_uppercase().starts_with("UID SEARCH") => {
                    format!("* SEARCH 1\r\n{tag} OK search\r\n").into_bytes()
                }
                "FETCH" => {
                    if fail {
                        format!("{tag} NO transient envelope fetch failure\r\n").into_bytes()
                    } else {
                        let header = b"Message-ID: <recover-1@example.test>\r\nFrom: Jane <jane@example.test>\r\nSubject: Recovered\r\nDate: Tue, 18 Aug 2026 12:00:00 +0000\r\nContent-Type: text/plain\r\n\r\n";
                        let mut out = format!(
                            "* 1 FETCH (UID 1 FLAGS () RFC822.SIZE 120 INTERNALDATE \"18-Aug-2026 12:00:00 +0000\" ENVELOPE (\"Tue, 18 Aug 2026 12:00:00 +0000\" \"Recovered\" ((\"Jane\" NIL \"jane\" \"example.test\")) NIL NIL ((\"Fixture\" NIL \"fixture\" \"example.test\")) NIL NIL NIL \"<recover-1@example.test>\") BODY[HEADER.FIELDS (MESSAGE-ID IN-REPLY-TO REFERENCES CONTENT-TYPE)]<0> {{{}}}\r\n",
                            header.len()
                        )
                        .into_bytes();
                        out.extend_from_slice(header);
                        out.extend_from_slice(format!(")\r\n{tag} OK fetch\r\n").as_bytes());
                        out
                    }
                }
                "UID" if rest.to_ascii_uppercase().starts_with("UID FETCH") => {
                    if fail {
                        format!("{tag} NO transient envelope fetch failure\r\n").into_bytes()
                    } else {
                        let header = b"Message-ID: <recover-1@example.test>\r\nFrom: Jane <jane@example.test>\r\nSubject: Recovered\r\nDate: Tue, 18 Aug 2026 12:00:00 +0000\r\nContent-Type: text/plain\r\n\r\n";
                        let mut out = format!(
                            "* 1 FETCH (UID 1 FLAGS () RFC822.SIZE 120 INTERNALDATE \"18-Aug-2026 12:00:00 +0000\" ENVELOPE (\"Tue, 18 Aug 2026 12:00:00 +0000\" \"Recovered\" ((\"Jane\" NIL \"jane\" \"example.test\")) NIL NIL ((\"Fixture\" NIL \"fixture\" \"example.test\")) NIL NIL NIL \"<recover-1@example.test>\") BODY[HEADER.FIELDS (MESSAGE-ID IN-REPLY-TO REFERENCES CONTENT-TYPE)]<0> {{{}}}\r\n",
                            header.len()
                        )
                        .into_bytes();
                        out.extend_from_slice(header);
                        out.extend_from_slice(format!(")\r\n{tag} OK fetch\r\n").as_bytes());
                        out
                    }
                }
                _ => imap_line_ok(&tag, "ignored"),
            };
            Some(reply)
        })
    })
    .await;

    let account_id = format!("b1-sync-{}", uuid::Uuid::new_v4());
    let account = loopback_bridge_account(&account_id, port);
    pool::forget(&account_id);
    let db = Database::memory();
    db.insert_account(&account).unwrap();

    let _ = sync_account(
        &db,
        &account,
        "pw",
        &CachePolicy::default(),
        &mut Uncontended,
    )
    .await;
    let inbox = db
        .mailbox_id_for_name(&account_id, "INBOX")
        .unwrap()
        .unwrap();
    let meta = db.mailbox_sync_meta(inbox).unwrap();
    assert_eq!(
        meta.uid_next, None,
        "failed sync_folder must not advance uid_next before envelopes cache"
    );

    fail_fetch.store(false, Ordering::SeqCst);
    sync_account(
        &db,
        &account,
        "pw",
        &CachePolicy::default(),
        &mut Uncontended,
    )
    .await
    .unwrap();
    assert_eq!(
        db.cached_message_count(inbox).unwrap(),
        1,
        "retry sync must fetch the message once uid_next was not prematurely committed"
    );
    pool::forget(&account_id);
    server.abort();
}

#[tokio::test]
async fn refresh_mailbox_envelopes_failure_does_not_commit_uid_next() {
    let (port, _, server) = super::test_tls::spawn_imap_server(|tag, verb, rest| {
        let tag = tag.to_string();
        let verb = verb.to_string();
        let rest = rest.to_string();
        Box::pin(async move {
            let reply = match verb.as_str() {
                "CAPABILITY" => format!("* CAPABILITY IMAP4rev1\r\n{tag} OK done\r\n").into_bytes(),
                "LOGIN" | "LOGOUT" => imap_line_ok(&tag, "ok"),
                "STATUS" => format!("* STATUS \"INBOX\" (MESSAGES 1 UNSEEN 1 UIDNEXT 5 UIDVALIDITY 10)\r\n{tag} OK status\r\n").into_bytes(),
                "EXAMINE" | "SELECT" => format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 10]\r\n* OK [UIDNEXT 5]\r\n* OK [PERMANENTFLAGS (\\Seen)]\r\n{tag} OK selected\r\n").into_bytes(),
                "FETCH" => format!("{tag} NO failed refresh\r\n").into_bytes(),
                "UID" if rest.to_ascii_uppercase().starts_with("UID FETCH") => {
                    format!("{tag} NO failed refresh\r\n").into_bytes()
                }
                _ => imap_line_ok(&tag, "ok"),
            };
            Some(reply)
        })
    })
    .await;

    let account_id = format!("b1-refresh-{}", uuid::Uuid::new_v4());
    let account = loopback_bridge_account(&account_id, port);
    pool::forget(&account_id);
    let db = Database::memory();
    db.insert_account(&account).unwrap();
    let inbox = db
        .upsert_mailbox(
            &account_id,
            "INBOX",
            &MailboxRole::Inbox,
            Some(10),
            Some(1),
            Some(0),
            0,
        )
        .unwrap();

    let err =
        refresh_mailbox_envelopes(&account, "pw", "INBOX", &db, &CachePolicy::default()).await;
    assert!(err.is_err());
    assert_eq!(db.mailbox_sync_meta(inbox).unwrap().uid_next, Some(1));
    pool::forget(&account_id);
    server.abort();
}

#[tokio::test]
async fn download_body_batch_omitted_full_clears_parse_pending() {
    let body_raw = b"Message-ID: <large-1@example.test>\r\nSubject: Large\r\nContent-Type: text/plain\r\n\r\nPartial non-mixed";
    let header_raw =
        b"Message-ID: <large-1@example.test>\r\nSubject: Large\r\nContent-Type: text/plain\r\n\r\n";
    let (port, cmd_log, server) = super::test_tls::spawn_imap_server(move |tag, verb, rest| {
        let tag = tag.to_string();
        let verb = verb.to_string();
        let rest = rest.to_string();
        let body_bytes = body_raw.to_vec();
        let header_bytes = header_raw.to_vec();
        Box::pin(async move {
            let upper = rest.to_ascii_uppercase();
            let reply = match verb.as_str() {
                "CAPABILITY" => format!("* CAPABILITY IMAP4rev1 UIDPLUS\r\n{tag} OK done\r\n").into_bytes(),
                "LOGIN" | "LOGOUT" => imap_line_ok(&tag, "ok"),
                "LIST" => format!("* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK list\r\n").into_bytes(),
                "STATUS" => format!("* STATUS \"INBOX\" (MESSAGES 1 UNSEEN 1 UIDNEXT 2 UIDVALIDITY 10)\r\n{tag} OK status\r\n").into_bytes(),
                "EXAMINE" | "SELECT" => format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 10]\r\n* OK [UIDNEXT 2]\r\n* OK [PERMANENTFLAGS (\\Seen)]\r\n{tag} OK selected\r\n").into_bytes(),
                "UID" if upper.starts_with("UID SEARCH") => {
                    format!("* SEARCH 1\r\n{tag} OK search\r\n").into_bytes()
                }
                "FETCH" => {
                    let mut out = format!(
                        "* 1 FETCH (UID 1 FLAGS () RFC822.SIZE 2000000 INTERNALDATE \"18-Aug-2026 12:00:00 +0000\" ENVELOPE (\"Tue, 18 Aug 2026 12:00:00 +0000\" \"Large\" ((\"Jane\" NIL \"jane\" \"example.test\")) NIL NIL ((\"Fixture\" NIL \"fixture\" \"example.test\")) NIL NIL NIL \"<large-1@example.test>\") BODY[HEADER.FIELDS (MESSAGE-ID IN-REPLY-TO REFERENCES CONTENT-TYPE)]<0> {{{}}}\r\n",
                        header_bytes.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(&header_bytes);
                    out.extend_from_slice(format!(")\r\n{tag} OK fetch\r\n").as_bytes());
                    out
                }
                "UID" if upper.starts_with("UID FETCH") && upper.contains("(UID FLAGS)") => {
                    format!("* 1 FETCH (UID 1 FLAGS ())\r\n{tag} OK flags\r\n").into_bytes()
                }
                "UID" if upper.starts_with("UID FETCH") && upper.contains("ENVELOPE") => {
                    let mut out = format!(
                        "* 1 FETCH (UID 1 FLAGS () RFC822.SIZE 2000000 INTERNALDATE \"18-Aug-2026 12:00:00 +0000\" ENVELOPE (\"Tue, 18 Aug 2026 12:00:00 +0000\" \"Large\" ((\"Jane\" NIL \"jane\" \"example.test\")) NIL NIL ((\"Fixture\" NIL \"fixture\" \"example.test\")) NIL NIL NIL \"<large-1@example.test>\") BODY[HEADER.FIELDS (MESSAGE-ID IN-REPLY-TO REFERENCES CONTENT-TYPE)]<0> {{{}}}\r\n",
                        header_bytes.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(&header_bytes);
                    out.extend_from_slice(format!(")\r\n{tag} OK fetch\r\n").as_bytes());
                    out
                }
                "UID" if upper.starts_with("UID FETCH") && upper.contains("BODY.PEEK[]<0.262144>") => {
                    let mut out = format!(
                        "* 1 FETCH (UID 1 FLAGS () RFC822.SIZE 2000000 INTERNALDATE \"18-Aug-2026 12:00:00 +0000\" BODY[]<0> {{{}}}\r\n",
                        body_bytes.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(&body_bytes);
                    out.extend_from_slice(format!(")\r\n{tag} OK partial\r\n").as_bytes());
                    out
                }
                "UID" if upper.starts_with("UID FETCH") => {
                    // Simulate full-fetch response omitting UID 1 so continuing_parse settles.
                    imap_line_ok(&tag, "empty full fetch")
                }
                _ => imap_line_ok(&tag, "ok"),
            };
            Some(reply)
        })
    })
    .await;

    let account_id = format!("b2-partial-{}", uuid::Uuid::new_v4());
    let account = loopback_bridge_account(&account_id, port);
    pool::forget(&account_id);
    let db = Database::memory();
    db.insert_account(&account).unwrap();
    db.set_keep_attachments_offline(false);
    sync_account(
        &db,
        &account,
        "pw",
        &CachePolicy::default(),
        &mut Uncontended,
    )
    .await
    .unwrap();
    let inbox = db.mailbox_id_for_name(&account_id, "INBOX").unwrap();
    let count = inbox.map(|id| db.cached_message_count(id).unwrap_or(0));
    let pending: i64 = db
        .conn()
        .unwrap()
        .query_row(
            "SELECT parse_pending FROM messages WHERE uid=1",
            [],
            |row| row.get(0),
        )
        .unwrap_or_else(|e| {
            panic!(
                "missing uid=1 ({e}); inbox={inbox:?} count={count:?} cmds={:?}",
                cmd_log.lock().unwrap()
            )
        });
    assert_eq!(
        pending, 0,
        "omitted full fetch must clear open parse_pending"
    );
    let _ = imap_literal_fetch;
    pool::forget(&account_id);
    server.abort();
}

#[tokio::test]
async fn search_mailbox_reconciles_flag_colors() {
    let header_raw = b"Message-ID: <color-5@example.test>\r\nSubject: Flagged color\r\nContent-Type: text/plain\r\n\r\n";
    let (port, _, server) = super::test_tls::spawn_imap_server(move |tag, verb, rest| {
        let tag = tag.to_string();
        let verb = verb.to_string();
        let rest = rest.to_string();
        let header_bytes = header_raw.to_vec();
        Box::pin(async move {
            let upper = rest.to_ascii_uppercase();
            let reply = match verb.as_str() {
                "CAPABILITY" => format!("* CAPABILITY IMAP4rev1\r\n{tag} OK done\r\n").into_bytes(),
                "LOGIN" | "LOGOUT" => imap_line_ok(&tag, "ok"),
                "EXAMINE" | "SELECT" => format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 10]\r\n* OK [UIDNEXT 6]\r\n* OK [PERMANENTFLAGS (\\Seen \\Flagged $MailFlagBit1)]\r\n{tag} OK selected\r\n").into_bytes(),
                "UID" if upper.starts_with("UID SEARCH") => {
                    format!("* SEARCH 5\r\n{tag} OK search\r\n").into_bytes()
                }
                "UID" if upper.starts_with("UID FETCH") => {
                    let mut out = format!(
                        "* 1 FETCH (UID 5 FLAGS (\\Seen \\Flagged $MailFlagBit1) RFC822.SIZE 120 INTERNALDATE \"18-Aug-2026 12:00:00 +0000\" ENVELOPE (\"Tue, 18 Aug 2026 12:00:00 +0000\" \"Flagged color\" ((\"Jane\" NIL \"jane\" \"example.test\")) NIL NIL ((\"Fixture\" NIL \"fixture\" \"example.test\")) NIL NIL NIL \"<color-5@example.test>\") BODY[HEADER.FIELDS (MESSAGE-ID IN-REPLY-TO REFERENCES CONTENT-TYPE)]<0> {{{}}}\r\n",
                        header_bytes.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(&header_bytes);
                    out.extend_from_slice(format!(")\r\n{tag} OK fetch\r\n").as_bytes());
                    out
                }
                _ => imap_line_ok(&tag, "ok"),
            };
            Some(reply)
        })
    })
    .await;

    let account_id = format!("b11-search-{}", uuid::Uuid::new_v4());
    let account = loopback_bridge_account(&account_id, port);
    pool::forget(&account_id);
    let db = Database::memory();
    db.insert_account(&account).unwrap();
    let inbox = db
        .upsert_mailbox(
            &account_id,
            "INBOX",
            &MailboxRole::Inbox,
            Some(10),
            None,
            None,
            0,
        )
        .unwrap();
    let hits = server_search(
        &db,
        &account,
        "pw",
        &SearchQuery {
            account_id: account_id.clone(),
            mailbox_id: Some(inbox),
            text: "Flagged".into(),
            all_folders: false,
            resume_after_mailbox_id: None,
            limit: 20,
        },
        &mut Uncontended,
    )
    .await
    .unwrap();
    assert_eq!(hits.messages.len(), 1);
    assert_eq!(hits.messages[0].flag_color, 2);
    pool::forget(&account_id);
    server.abort();
}
