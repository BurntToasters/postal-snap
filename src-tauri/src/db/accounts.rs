use super::{db_error, parse_provider, parse_tls, Database};
use rusqlite::{params, OptionalExtension};

use crate::models::{AccountRecord, AccountSummary, BodyFormat, CachePolicy, ServerConfig};

fn normalized_signature(signature: &str) -> Result<String, String> {
    let normalized = signature.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim();
    if trimmed.chars().count() > 2000
        || trimmed
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
    {
        return Err("Keep the signature under 2000 characters of plain text.".into());
    }
    Ok(trimmed.to_string())
}

database_operations! {
impl Database {
    /// Keep account creation and attachment deletion under the same writer lock.
    pub(crate) fn remove_unowned_account_dir(&self, path: &std::path::Path) -> Result<(), String> {
        let id = path.file_name().and_then(|name| name.to_str())
            .ok_or_else(|| "Could not inspect unused attachments.".to_string())?;
        let conn = self.conn()?;
        let owned: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE id = ?1)",
            [id], |row| row.get(0),
        ).map_err(db_error)?;
        if !owned {
            match std::fs::remove_dir_all(path) {
                Ok(()) => {},
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
                    && !path.try_exists().unwrap_or(true) => {},
                Err(_) => return Err("Could not remove unused attachments.".into()),
            }
        }
        Ok(())
    }

    pub fn list_accounts(&self) -> Result<Vec<AccountSummary>, String> {
        let conn = self.read_conn()?;
        let mut statement = conn.prepare(
            "SELECT id, provider, email, display_name, sync_state, error, aliases_json, auth_method, signature, signature_html, color, default_body_format, reply_to, notify_new_mail, provider_id, imap_host FROM accounts ORDER BY sort_order, created_at",
        ).map_err(db_error)?;
        let rows = statement
            .query_map([], |row| {
                let aliases_json: String = row.get(6).unwrap_or_else(|_| "[]".into());
                let aliases: Vec<String> = serde_json::from_str(&aliases_json).unwrap_or_default();
                let imap_host: String = row.get(15)?;
                Ok(AccountSummary {
                    id: row.get(0)?,
                    provider: parse_provider(&row.get::<_, String>(1)?),
                    provider_id: row.get(14)?,
                    app_password_policy: None,
                    app_password_url: None,
                    password_format: None,
                    email: row.get(2)?,
                    display_name: row.get(3)?,
                    sync_state: row.get(4)?,
                    error: row.get(5)?,
                    aliases,
                    auth_method: row
                        .get::<_, Option<String>>(7)?
                        .unwrap_or_else(|| "password".into()),
                    signature: row.get::<_, Option<String>>(8)?.unwrap_or_default(),
                    signature_html: row.get::<_, Option<String>>(9)?.unwrap_or_default(),
                    reply_to: row.get::<_, Option<String>>(12)?.unwrap_or_default(),
                    color: row.get(10)?,
                    default_body_format: BodyFormat::from_db(&row.get::<_, String>(11)?),
                    notify_new_mail: row.get::<_, i64>(13)? != 0,
                }
                .with_provider_meta(&imap_host))
            })
            .map_err(db_error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(db_error)
    }

    pub fn account(&self, id: &str) -> Result<AccountRecord, String> {
        let conn = self.read_conn()?;
        conn.query_row(
            "SELECT id, provider, email, display_name, sync_state, error,
                    imap_host, imap_port, imap_tls, imap_username,
                    smtp_host, smtp_port, smtp_tls, smtp_username,
                    aliases_json, auth_method, signature, signature_html, color, default_body_format, bridge_certificate, reply_to, notify_new_mail, provider_id
             FROM accounts WHERE id = ?1",
            [id],
            |row| {
                let aliases_json: String = row.get(14).unwrap_or_else(|_| "[]".into());
                let aliases: Vec<String> = serde_json::from_str(&aliases_json).unwrap_or_default();
                let imap_host: String = row.get(6)?;
                Ok(AccountRecord {
                    summary: AccountSummary {
                        id: row.get(0)?,
                        provider: parse_provider(&row.get::<_, String>(1)?),
                        provider_id: row.get(23)?,
                        app_password_policy: None,
                        app_password_url: None,
                        password_format: None,
                        email: row.get(2)?,
                        display_name: row.get(3)?,
                        sync_state: row.get(4)?,
                        error: row.get(5)?,
                        aliases,
                        auth_method: row
                            .get::<_, Option<String>>(15)?
                            .unwrap_or_else(|| "password".into()),
                        signature: row.get::<_, Option<String>>(16)?.unwrap_or_default(),
                        signature_html: row.get::<_, Option<String>>(17)?.unwrap_or_default(),
                        reply_to: row.get::<_, Option<String>>(21)?.unwrap_or_default(),
                        color: row.get(18)?,
                        default_body_format: BodyFormat::from_db(&row.get::<_, String>(19)?),
                        notify_new_mail: row.get::<_, i64>(22)? != 0,
                    }
                    .with_provider_meta(&imap_host),
                    imap: ServerConfig {
                        trusted_certificate: row.get(20)?,
                        host: imap_host,
                        port: row.get::<_, u16>(7)?,
                        tls_mode: parse_tls(&row.get::<_, String>(8)?),
                        username: row.get(9)?,
                    },
                    smtp: ServerConfig {
                        trusted_certificate: row.get(20)?,
                        host: row.get(10)?,
                        port: row.get::<_, u16>(11)?,
                        tls_mode: parse_tls(&row.get::<_, String>(12)?),
                        username: row.get(13)?,
                    },
                })
            },
        )
        .optional()
        .map_err(db_error)?
        .ok_or_else(|| "Account not found.".into())
    }

    #[cfg(test)]
    pub fn insert_account(&self, account: &AccountRecord) -> Result<(), String> {
        self.insert_account_inner(account, None)
    }

    pub fn insert_account_with_policy(
        &self,
        account: &AccountRecord,
        cache_policy: &CachePolicy,
    ) -> Result<(), String> {
        if !cache_policy.is_valid() {
            return Err("Choose a valid download setting.".into());
        }
        self.insert_account_inner(account, Some(cache_policy))
    }

    fn insert_account_inner(
        &self,
        account: &AccountRecord,
        cache_policy: Option<&CachePolicy>,
    ) -> Result<(), String> {
        let conn = self.conn()?;
        let aliases_json =
            serde_json::to_string(&account.summary.aliases).unwrap_or_else(|_| "[]".into());
        let provider_id = account.summary.provider_id.clone().or_else(|| {
            crate::providers::infer_provider_id(&account.summary.provider, &account.imap.host)
        });
        let cache_mode = cache_policy.map(|policy| policy.mode.as_str());
        let cache_days = cache_policy.map(|policy| policy.days);
        let cache_max_bytes =
            cache_policy.map(|policy| policy.max_bytes.min(i64::MAX as u64) as i64);
        conn.execute(
            "INSERT INTO accounts (
                id, provider, email, display_name, sync_state,
                imap_host, imap_port, imap_tls, imap_username,
                smtp_host, smtp_port, smtp_tls, smtp_username,
                aliases_json, auth_method, signature, signature_html, color, default_body_format, bridge_certificate, provider_id,
                cache_mode, cache_days, cache_max_bytes, sort_order
             ) VALUES (?1, ?2, ?3, ?4, 'idle', ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23,
                (SELECT COALESCE(MAX(sort_order), -1) + 1 FROM accounts))",
            params![
                account.summary.id,
                account.summary.provider.as_str(),
                account.summary.email,
                account.summary.display_name,
                account.imap.host,
                account.imap.port,
                account.imap.tls_mode.as_str(),
                account.imap.username,
                account.smtp.host,
                account.smtp.port,
                account.smtp.tls_mode.as_str(),
                account.smtp.username,
                aliases_json,
                account.summary.auth_method,
                account.summary.signature,
                account.summary.signature_html,
                account.summary.color,
                account.summary.default_body_format.as_str(),
                account.imap.trusted_certificate,
                provider_id,
                cache_mode,
                cache_days,
                cache_max_bytes,
            ],
        )
        .map_err(|error| {
            if is_duplicate_account_email(&error) {
                "An account with this email address is already set up.".to_string()
            } else {
                db_error(error)
            }
        })?;
        Ok(())
    }

    pub fn email_taken(&self, email: &str) -> Result<bool, String> {
        let found: Option<i64> = self
            .read_conn()?
            .query_row(
                "SELECT 1 FROM accounts WHERE email = ?1 LIMIT 1",
                [email],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?;
        Ok(found.is_some())
    }

    pub fn update_account_servers(
        &self,
        id: &str,
        imap: &ServerConfig,
        smtp: &ServerConfig,
    ) -> Result<(), String> {
        let updated = self
            .conn()?
            .execute(
                "UPDATE accounts SET imap_host=?2, imap_port=?3, imap_tls=?4, imap_username=?5,
                 smtp_host=?6, smtp_port=?7, smtp_tls=?8, smtp_username=?9 WHERE id=?1",
                params![
                    id,
                    imap.host,
                    imap.port,
                    imap.tls_mode.as_str(),
                    imap.username,
                    smtp.host,
                    smtp.port,
                    smtp.tls_mode.as_str(),
                    smtp.username,
                ],
            )
            .map_err(db_error)?;
        if updated != 1 {
            return Err("Account not found.".into());
        }
        Ok(())
    }

    pub fn update_account_aliases(
        &self,
        id: &str,
        aliases: &[String],
    ) -> Result<AccountSummary, String> {
        let aliases_json = serde_json::to_string(aliases)
            .map_err(|_| "Failed to serialize aliases.".to_string())?;
        {
            let mut conn = self.conn()?;
            let transaction = conn.transaction().map_err(db_error)?;
            transaction
                .execute(
                    "UPDATE accounts SET aliases_json = ?2 WHERE id = ?1",
                    params![id, aliases_json],
                )
                .map_err(db_error)?;
            // "To me" depends on the aliases.
            super::refresh_list_columns(&transaction, "account_id=?1", [id])?;
            transaction.commit().map_err(db_error)?;
        }
        let record = self.account(id)?;
        Ok(record.summary)
    }

    pub fn update_account_reply_to(
        &self,
        id: &str,
        reply_to: &str,
    ) -> Result<AccountSummary, String> {
        let updated = self
            .conn()?
            .execute(
                "UPDATE accounts SET reply_to = ?1 WHERE id = ?2",
                params![reply_to, id],
            )
            .map_err(db_error)?;
        if updated != 1 {
            return Err("Account not found.".into());
        }
        Ok(self.account(id)?.summary)
    }

    pub fn update_account_display_name(&self, id: &str, display_name: &str) -> Result<(), String> {
        let conn = self.conn()?;
        let updated = conn
            .execute(
                "UPDATE accounts SET display_name = ?1 WHERE id = ?2",
                params![display_name.trim(), id],
            )
            .map_err(db_error)?;
        if updated != 1 {
            return Err("Account not found.".into());
        }
        Ok(())
    }

    pub fn update_account_signature(
        &self,
        id: &str,
        signature: &str,
    ) -> Result<AccountSummary, String> {
        let normalized = normalized_signature(signature)?;
        {
            let conn = self.conn()?;
            let updated = conn
                .execute(
                    "UPDATE accounts SET signature = ?1, signature_html = '' WHERE id = ?2",
                    params![normalized, id],
                )
                .map_err(db_error)?;
            if updated != 1 {
                return Err("Account not found.".into());
            }
        }
        let record = self.account(id)?;
        Ok(record.summary)
    }

    pub fn update_account_signatures(
        &self,
        id: &str,
        signature: &str,
        signature_html: &str,
    ) -> Result<AccountSummary, String> {
        let normalized = normalized_signature(signature)?;
        if signature_html.chars().count() > 20_000 {
            return Err("Keep the rich signature under 20000 characters.".into());
        }
        let sanitized_html = crate::mail::send::sanitize_signature_html(signature_html);
        {
            let conn = self.conn()?;
            let updated = conn
                .execute(
                    "UPDATE accounts SET signature = ?1, signature_html = ?2 WHERE id = ?3",
                    params![normalized, sanitized_html, id],
                )
                .map_err(db_error)?;
            if updated != 1 {
                return Err("Account not found.".into());
            }
        }
        Ok(self.account(id)?.summary)
    }

    /// Per-account arrival notices. Returns the updated summary.
    pub fn set_account_notifications(
        &self,
        id: &str,
        enabled: bool,
    ) -> Result<AccountSummary, String> {
        {
            let conn = self.conn()?;
            let updated = conn
                .execute(
                    "UPDATE accounts SET notify_new_mail = ?1 WHERE id = ?2",
                    params![i64::from(enabled), id],
                )
                .map_err(db_error)?;
            if updated != 1 {
                return Err("Account not found.".into());
            }
        }
        Ok(self.account(id)?.summary)
    }

    pub fn set_account_default_body_format(
        &self,
        id: &str,
        format: BodyFormat,
    ) -> Result<AccountSummary, String> {
        {
            let conn = self.conn()?;
            let updated = conn
                .execute(
                    "UPDATE accounts SET default_body_format = ?1 WHERE id = ?2",
                    params![format.as_str(), id],
                )
                .map_err(db_error)?;
            if updated != 1 {
                return Err("Account not found.".into());
            }
        }
        Ok(self.account(id)?.summary)
    }

    pub fn remove_account(&self, id: &str) -> Result<(), String> {
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(db_error)?;
        tx.execute(
            "DELETE FROM message_fts WHERE rowid IN (SELECT id FROM messages WHERE account_id=?1)",
            [id],
        )
        .map_err(db_error)?;
        let removed = tx
            .execute("DELETE FROM accounts WHERE id = ?1", [id])
            .map_err(db_error)?;
        if removed != 1 {
            return Err("Account not found.".into());
        }
        // Removing the last duplicate lets the database enforce uniqueness
        // again. While other duplicates remain this fails and is retried by
        // the next startup or account removal.
        let _ = super::ensure_account_email_unique_index(&tx);
        tx.commit().map_err(db_error)
    }

    /// Rule mark left by a failed sync pass, if any.
    pub fn rules_pending_from(&self, account_id: &str) -> Result<Option<i64>, String> {
        self.read_conn()?
            .query_row(
                "SELECT rules_pending_from FROM accounts WHERE id=?1",
                [account_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)
            .map(Option::flatten)
    }

    /// Keep the oldest mark so every failed pass's mail stays covered.
    pub fn keep_rules_pending_from(&self, account_id: &str, mark: i64) -> Result<(), String> {
        self.conn()?
            .execute(
                "UPDATE accounts SET rules_pending_from=COALESCE(rules_pending_from, ?2) WHERE id=?1",
                params![account_id, mark],
            )
            .map_err(db_error)?;
        Ok(())
    }

    pub fn clear_rules_pending_from(&self, account_id: &str) -> Result<(), String> {
        self.conn()?
            .execute(
                "UPDATE accounts SET rules_pending_from=NULL WHERE id=?1",
                [account_id],
            )
            .map_err(db_error)?;
        Ok(())
    }

    pub fn account_count(&self) -> Result<usize, String> {
        let count: i64 = self
            .read_conn()?
            .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
            .map_err(db_error)?;
        Ok(count.max(0) as usize)
    }

    pub fn set_account_state(
        &self,
        id: &str,
        state: &str,
        error: Option<&str>,
    ) -> Result<(), String> {
        self.conn()?
            .execute(
                "UPDATE accounts SET sync_state = ?2, error = ?3 WHERE id = ?1",
                params![id, state, error],
            )
            .map_err(db_error)?;
        Ok(())
    }

    pub fn update_account_color(&self, id: &str, color: Option<&str>) -> Result<(), String> {
        let changed = self
            .conn()?
            .execute(
                "UPDATE accounts SET color=?2 WHERE id=?1",
                params![id, color],
            )
            .map_err(db_error)?;
        if changed == 0 {
            return Err("Account not found.".into());
        }
        Ok(())
    }

    /// Persist the user's account order. `ordered_ids` must list every
    /// account exactly once.
    pub fn reorder_accounts(&self, ordered_ids: &[String]) -> Result<(), String> {
        let mut conn = self.conn()?;
        let transaction = conn.transaction().map_err(db_error)?;
        let existing: std::collections::HashSet<String> = {
            let mut statement = transaction
                .prepare("SELECT id FROM accounts")
                .map_err(db_error)?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(db_error)?
                .collect::<Result<_, _>>()
                .map_err(db_error)?;
            rows
        };
        let requested: std::collections::HashSet<String> = ordered_ids.iter().cloned().collect();
        if requested.len() != ordered_ids.len() || requested != existing {
            return Err("Account order is invalid.".into());
        }
        for (position, id) in ordered_ids.iter().enumerate() {
            transaction
                .execute(
                    "UPDATE accounts SET sort_order=?2 WHERE id=?1",
                    params![id, position as i64],
                )
                .map_err(db_error)?;
        }
        transaction.commit().map_err(db_error)
    }

    pub fn account_removal_impact(
        &self,
        account_id: &str,
    ) -> Result<crate::models::AccountRemovalImpact, String> {
        self.read_conn()?
            .query_row(
                "SELECT
                   (SELECT COUNT(*) FROM outbox WHERE account_id=?1),
                   (SELECT COUNT(*) FROM drafts WHERE account_id=?1 AND sync_state<>'synced' AND deleted_at IS NULL),
                   (SELECT COUNT(*) FROM offline_ops WHERE account_id=?1)",
                [account_id],
                |row| {
                    Ok(crate::models::AccountRemovalImpact {
                        unsent_messages: row.get(0)?,
                        unsynced_drafts: row.get(1)?,
                        queued_changes: row.get(2)?,
                    })
                },
            )
            .map_err(db_error)
    }
}
}

/// SQLite reports the `accounts_email_unique` index as a generic constraint
/// violation. Treat it as the friendly duplicate-account error so a race
/// between the command's `email_taken` check and the insert cannot surface a
/// raw database failure.
fn is_duplicate_account_email(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, Some(message))
            if code.code == rusqlite::ErrorCode::ConstraintViolation
                && code.extended_code == 2067
                && (message.contains("accounts.email")
                    || message.contains("accounts_email_unique"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{CachePolicy, ProviderKind, TlsMode};

    fn account() -> AccountRecord {
        let server = ServerConfig {
            host: "imap.example.test".into(),
            port: 993,
            tls_mode: TlsMode::Tls,
            username: "sam@example.test".into(),
            trusted_certificate: None,
        };
        AccountRecord {
            summary: AccountSummary {
                id: "00000000-0000-4000-8000-000000000001".into(),
                provider: ProviderKind::Manual,
                provider_id: None,
                app_password_policy: None,
                app_password_url: None,
                password_format: None,
                email: "sam@example.test".into(),
                display_name: "Sam".into(),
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
            imap: server.clone(),
            smtp: ServerConfig {
                host: "smtp.example.test".into(),
                port: 465,
                ..server
            },
        }
    }

    #[test]
    fn account_insert_persists_the_chosen_download_policy_atomically() {
        // Failure modes: setup reports success but uses the permissive global
        // default, loses the selected days, or leaves nullable policy fields.
        let db = Database::memory();
        let account = account();
        let permissive_default = CachePolicy {
            mode: "full".into(),
            days: 0,
            max_bytes: 0,
        };
        let chosen = CachePolicy {
            mode: "recent".into(),
            days: 30,
            max_bytes: 0,
        };

        db.insert_account_with_policy(&account, &chosen).unwrap();

        assert_eq!(
            db.account_cache_policy(&account.summary.id, &permissive_default)
                .unwrap()
                .mode,
            "recent"
        );
        assert_eq!(
            db.account_cache_policy(&account.summary.id, &permissive_default)
                .unwrap()
                .days,
            30
        );
    }

    #[test]
    fn invalid_download_policy_does_not_insert_an_account() {
        // Failure mode: a malformed policy creates an account that silently
        // inherits the global download setting.
        let db = Database::memory();
        let account = account();
        let invalid = CachePolicy {
            mode: "recent".into(),
            days: 0,
            max_bytes: 0,
        };

        assert!(db.insert_account_with_policy(&account, &invalid).is_err());
        assert!(db.list_accounts().unwrap().is_empty());
    }
}
