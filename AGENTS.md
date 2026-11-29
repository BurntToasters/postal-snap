# Critical Information - Do not modify this section, sections below this one may be modified.

- NEVER write unit tests after you write code.
- Highly prefer E2E tests as the sole testing mechanism. Use them to verify complex features work. At the end of E2E tests, produce a verifiable and repeatable artifact.
- If you must test a system in isolation, FIRST write all the ways it could fail, THEN write the code.
- Code comments may be included within edits, however they must remain concise. Long sentences or paragraphs are discouraged.
- Don't add agent co-authors to commits or PRs.

# Postal Snap agent guide

## Product

Postal Snap is an open-source, MPL-2.0-licensed desktop email client with a calm, minimal interface. Package name: `postal-snap`. Application identifier: `run.rosie.snap`. The root `LICENSE` is authoritative; paid distribution remains possible.

The default density is Normal: a space-efficient professional layout. Comfortable (large controls, 44 px targets) and adjustable text up to 200% are accessibility features for low vision and eye strain, not an age-branded tier. Never use "senior" in UI copy, docs, or fixtures.

The current (0.5.x) scope is deliberately focused:

- Guided iCloud Mail setup using an app-specific password.
- Secure manual IMAP/SMTP setup, with provider presets, HTTPS autoconfig, and RFC 6186 SRV discovery. Gmail works with a Google App Password over the manual preset (`imap.gmail.com:993`, `smtp.gmail.com:465`).
- Proton Bridge accounts over loopback with a pinned, user-approved certificate (experimental until the release checklist smoke passes).
- Multiple isolated accounts; no unified inbox.
- Familiar folders, message list, reader, search, drafts, outbox, attachments, and rich compose.
- Shipped extras already in the tree: per-account signatures, filter rules (v2: any/all matching, flag, pin, and notify actions), optional thread grouping, undo-send / scheduled outbox, snooze, iCloud aliases, recipient suggestions, optional window glass, close-to-tray on Windows/macOS, colored flags (Apple Mail-compatible keywords), junk training, per-account new-mail notifications with tap-to-open, mbox import/export of a mailbox, `.eml` file viewer, attached-message view, and in-app PDF page preview.
- Drag-out of attachments to Finder/Explorer is deferred to a later release. The `start_attachment_drag` and `start_message_drag` commands are registered stubs that return "Not available yet."
- No telemetry, analytics, licensing server, trial logic, or Postal Snap cloud.
- English-US first, with UI strings kept central for later localization.

Do not add Gmail/Outlook OAuth setup UI, POP, plaintext transport, contacts, templates, calendar, or a cloud backend unless the user expands scope. OAuth sign-in is wired in Rust (loopback `http://127.0.0.1`, PKCE, keychain, XOAUTH2) and hidden from setup. User-facing OAuth is deferred to 0.6.0. Do not register `run.rosie.snap://oauth/callback`. Client IDs come from the build, never a client secret. Registration steps are in `docs/OAUTH.md`. Parked cross-account search APIs stay unused by the mailbox UI.

## Stack and layout

- Tauri 2 desktop shell.
- React 19 + TypeScript + Vite frontend in `src/`.
- Rust/Tokio backend in `src-tauri/src/`.
- SQLite + FTS5 local storage.
- `async-imap` over verified TLS for IMAP.
- `lettre` for SMTP and MIME submission.
- `mail-parser` for received MIME.
- `hayro` (pure Rust) for in-memory PDF page previews.
- `window-vibrancy` for native Mica (Windows) and sidebar vibrancy (direct macOS builds only).
- Tiptap React for rich compose.
- Vitest/Testing Library tests in `src/tests/`.
- Playwright mocked-IPC flows in `e2e/`.
- Packaging and release orchestration lives in `package.json` and `scripts/`.

Important files:

- `src/components/MailShell.tsx`: mailbox shell; sidebar, list, selection, and toolbar modules live in `src/components/mail/`.
- `src/components/ContextMenu.tsx`: HTML product context menus (Windows has no native app menubar).
- `src/components/MessageReader.tsx`: reader composition and safe received-mail display; reader actions and notices live in `src/components/reader/`.
- `src/components/Composer.tsx`: composer shell; editor extensions and draft, attachment, and send hooks live in `src/components/composer/`.
- `src/components/SetupWizard.tsx`: iCloud/manual account setup.
- `src/root.css`: stylesheet import hub; design tokens and modular rules live in `src/styles/`.
- `src-tauri/src/commands.rs`: typed IPC boundary and account serialization.
- `src-tauri/src/mail.rs`: IMAP/SMTP facade; connection, parsing, pooling, sync, and watcher modules live in `src-tauri/src/mail/`.
- `src-tauri/src/db.rs`: SQLite, FTS, offline queue, drafts, and outbox.
- `src-tauri/src/html_sanitize.rs`: ammonia first-pass sanitizer for received and draft HTML.
- `src-tauri/src/security.rs`: remote-image SSRF defenses, redaction, and shared external-link inspection.
- `src-tauri/src/content_blocking.rs`: Brave `adblock` network-rule checks for remote images.
- `src-tauri/src/threat_blocking.rs`: local TweetFeed domain/URL reported-threat checks.
- `src-tauri/src/settings.rs`: validated atomic `settings.json` storage, including the direct-edition `updateCheckInterval` cadence, `updateChannel`, and `closeToTray`.
- `src-tauri/src/tray.rs`: Windows notification-area / macOS menu bar extra for close-to-tray.
- `src-tauri/src/bridge.rs`: Proton Bridge certificate staging, approval, and fingerprint pinning.
- `src-tauri/src/providers.rs`: provider presets, app-password metadata, MX matching, HTTPS autoconfig, and RFC 6186 SRV discovery.
- `src-tauri/src/strings.rs`: user-facing text shown by native code (menus, tray, notifications, dialogs).
- `src-tauri/src/window_fx.rs`: Mica on Windows, sidebar vibrancy with `macos-vibrancy`, and opaque fallbacks.
- `src-tauri/src/notify.rs`: new-mail notifications, bounded notice-to-message map, and tap routing (ids only).
- `src-tauri/src/opened_mail.rs`: opened `.eml` files held in a bounded token store (LRU, ≤ 8 tokens, ≤ 128 MiB).
- `src-tauri/src/mbox.rs`: mboxrd reader/writer for mailbox import and export.
- `src-tauri/src/pdf_preview.rs`: in-memory PDF page rendering to PNG data for attachment preview.
- `src-tauri/src/mail/keywords.rs`: pure helpers for Apple flag-color bits and `$Junk`/`$NotJunk` keywords.
- `src/errors.ts`: maps IPC error codes to safe, redacted UI text (`errorText`).
- `src/components/EmlViewer.tsx`: read-only viewer for opened `.eml` files; same sanitize and sandbox path as the reader.
- `src/components/ErrorBoundary.tsx`: contains render failures to one view instead of blanking the window.
- `docs/ARCHITECTURE.md`: architecture overview.
- `docs/CONTENT_BLOCKING.md`: official EasyList/EasyPrivacy verification and snapshot updates.
- `docs/THREAT_BLOCKING.md`: official TweetFeed snapshot verification and reported-threat policy.
- `docs/RELEASING.md`: release process.
- `docs/RELEASE_CHECKLIST.md`: final manual go/no-go checks.

## Product and UI rules

- Keep the UI minimalist but recognizably an email client.
- Optimize for low cognitive load: large labels, clear hierarchy, plain errors, and obvious primary actions.
- The UI follows macOS conventions on every OS (system font per OS, macOS-style palette, radii, popups, and Settings layout). Windows keeps its HTML caption buttons and Snap overlay; Linux keeps GTK decorations.
- Window glass: Windows uses Mica with an opaque fallback (no Acrylic). macOS sidebar vibrancy is compiled only with the `macos-vibrancy` Cargo feature, which enables Tauri's private API. Only direct (DMG/ZIP) macOS builds enable it. Mac App Store, Microsoft Store, and Flatpak builds never do. `macOSPrivateApi` stays `false` in every Tauri config. Linux is opaque.
- User-facing wording is "Flag", not "Star" (Mail-style). Internal names such as `is_starred` and `toggle-star` stay, and `is:starred` remains a search alias.
- Interactive targets: at least 36px rows and controls and 32px inline targets in Normal (default); at least 44px in Comfortable. Popup menu rows (`.app-menu`) are 2.25rem in every density; they still scale with text size and support full keyboard use.
- Compact is a traditional mail density (macOS Mail-like 2rem rows). It must stay as polished as the default.
- Size UI with the density tokens in `src/styles/variables.css` (`--target-size`, `--control-height`, `--bar-height-*`, `--*-pad-block`, row heights). Never hard-code sizes. `:root` is Normal; `[data-density="comfortable"]` and `[data-density="compact"]` override the tokens. `src/styles/density.css` holds only layout changes tokens cannot express.
- Verify every UI change in all three densities (Normal, Comfortable, Compact), including 200% text.
- Preserve keyboard navigation, visible focus, screen-reader names, reduced motion, forced-colors support, and 200% text scaling.
- Preserve right, bottom, and hidden reading-pane modes plus narrow-window mailbox drawer/back navigation.
- System light/dark mode is the default. Postal blue is the restrained accent.
- Avoid icon-only actions unless they have an accessible name and tooltip where useful.
- Keep destructive and uncertain-send states explicit. Never imply delivery when SMTP outcome is uncertain.
- Windows uses a frameless custom caption plus the Snap maximize overlay. Do not attach a native Win32 menubar (`app.set_menu` / muda `SetMenu`); activation would paint File/Edit/Message/View through the transparent WebView2. Mail shortcuts on Windows live in the frontend. macOS keeps the system menu bar; Linux keeps a decorated GTK menu. Product right-click menus are HTML portals, not a native app menubar. Closing the window on Windows and macOS hides to the notification area / menu bar extra when `closeToTray` is on (default). Linux still quits on close.

## Security invariants

These are release blockers. Do not weaken them for convenience.

- Accept only implicit TLS or required STARTTLS. Reject plaintext, invalid certificates, POP, and OAuth-only manual configurations.
- Credentials cross IPC only during setup, are cleared by the frontend, wrapped/zeroized in Rust, stored only in the native credential vault, and never returned or logged.
- Never log addresses, subjects, bodies, credentials, attachment names, local paths, or raw server responses.
- Received HTML must remain sanitized and displayed in a scriptless, networkless sandboxed iframe. Rust sanitizes received and draft HTML with ammonia before SQLite/IPC; DOMPurify remains the second pass. Draft, reply, forward, and paste HTML must be sanitized before Tiptap in the privileged webview.
- Block scripts, forms, frames, active objects, event handlers, unsafe URLs, remote CSS resources, and automatic remote images.
- Remote images load only after consent through the Rust proxy. Revalidate every redirect, pin validated DNS addresses, reject credentials in URLs, and block loopback/private/link-local/reserved destinations.
- Check remote images and every redirect with bundled official TweetFeed domain/URL snapshots and Brave's official `adblock` crate plus EasyList/EasyPrivacy network rules before DNS/network access, unless the matching Advanced preference is off. A reported-threat match overrides an EasyList exception when both checks are on. Preserve consent and SSRF defenses even when a list check is off. See `docs/CONTENT_BLOCKING.md` and `docs/THREAT_BLOCKING.md`.
- Received CID images may be exposed only as bounded data URLs through opaque attachment IDs. Never expose raw paths.
- External HTTP(S) links require native URL validation, a local TweetFeed check when that Advanced preference is on, deliberate confirmation (hostname first; reported-threat default deny plus explicit Open anyway), then open through Rust. `open_external_url` must refuse a reported-threat URL unless `openAnyway` is true. Do not call the frontend opener plugin for mail or help links. UI may say reported / potentially dangerous, never confirmed malicious or an unqualified Safe. Turning the reported-threat preference off requires typing `CONFIRM`.
- No broad filesystem permissions. Attachments write only to explicit user-selected destinations.
- Preserve strict CSP and separate capabilities: `default.json` is direct distribution; `store.json` excludes updater/process permissions.
- Store builds must not initialize or expose the Tauri updater.
- Do not automatically retry an uncertain SMTP send. Keep it in `needs_attention` for an explicit user retry.
- Preserve message/MIME/recipient/attachment/remote-image size and nesting limits.
- Keep the parse quarantine: `messages.parse_pending` counts parses that started but never returned. It is committed just before the parse (never during the download) and reset after. Two unfinished parses in a row, or one caught parser panic, quarantine the message; one is forgiven because the app may simply have quit. Release builds unwind on panic; keep it that way so one bad message fails one task, not the app.
- Route only pure reads through `Database::read_conn` (read-only WAL connection). Anything that writes uses `conn`; skippable housekeeping writes on read paths use `try_conn`.
- Keep `secure_delete` on and compact the database after clearing downloads or removing accounts, so removed mail is not recoverable from the file.
- Opened `.eml` files and `message/rfc822` parts come only from OS open events, first-launch or single-instance argv, or Rust file dialogs. Paths never cross IPC; events and commands carry opaque ids only. Opened messages use the reader's ammonia, DOMPurify, and sandbox pipeline. Remote images never load there, and nested messages are listed, not rendered automatically.
- PDF previews render in Rust, in memory, through `hayro`. Limits: ≤ 10 MiB input, 20 pages, ≤ 1600 px wide, ≤ 4 MP per page, and a 10 s timeout. Rendering runs off the async runtime and catches panics. Each PNG must pass `detect_image_mime`. Nothing is written to disk, and PDF content never reaches the privileged webview.
- mbox import and export run only after Rust file dialogs. Limits: import ≤ 1 GiB and ≤ 10,000 messages, export ≤ 4 GiB and ≤ 10,000 messages, each message ≤ 50 MiB. Imported messages are appended as read (`\Seen`). Errors never include names or paths.
- The print frame stays sandboxed. Windows and Linux use `allow-same-origin allow-modals` with no scripts. macOS prints the window natively and shows only a sandboxed host frame under `@media print`. Never add `allow-scripts` to a print or preview frame.
- Notification taps resolve through a bounded map of recent notices (32 entries). Notification payloads and events carry ids only. Accounts with new-mail notifications off never notify.

## Mail and storage behavior

- One async serialized actor/lock per account owns all mutations and the pooled session. An optional read-only watcher session may EXAMINE and IDLE on INBOX and only wakes the actor; without it, interrupt in-actor IMAP IDLE for operations, then resume.
- Sync by UID and UIDVALIDITY. UIDs are mailbox-scoped; never reuse a moved source UID as the destination UID.
- Database schema changes use transactional `PRAGMA user_version` migrations. Preserve referenced managed attachments when upgrading legacy databases.
- IMAP `STATUS` totals/unread are authoritative; optimistic local count deltas must reset on the next successful status refresh.
- Fetch envelopes first and full message bodies on demand. Background backfill is latest-first.
- Default cache policy is recent mail: 90 days and 1 GiB. Eviction must preserve envelopes, drafts, and unsent mail.
- Queue offline flag/move/delete/draft operations and replay safely after reconnect.
- Colored flags use `$MailFlagBit0/1/2` (1, 2, 4) with `\Flagged`, matching Apple Mail and iCloud. Keyword writes happen only when PERMANENTFLAGS allows them. Otherwise only `\Flagged` is written. Junk training writes `$Junk`/`$NotJunk` on user moves into or out of Junk, never on rule moves. Keyword writes are best-effort and never block a move.
- Rules v2: 1 to 10 conditions joined by any or all, 1 to 5 actions, at most one move per rule. Actions may flag (with a color), pin, or notify. A notify action fires at most once per account per sync pass, only for new mail.
- Search returns cached FTS results first and may fall back to IMAP server search. Server body-only matches must be returned directly, not filtered through local FTS afterward.
- Folder roles prefer IMAP SPECIAL-USE and then conservative provider/name fallbacks.
- iCloud IMAP tries the address local part first, then the full address; SMTP always uses the full address.
- Account setup must test both IMAP and SMTP before saving the account or credential. `add_account` already performs this test; do not double-submit setup from the UI.

## Distribution

- Direct downloads use GitHub Releases only: `BurntToasters/postal-snap`.
- Direct updater endpoint:
  `https://github.com/BurntToasters/postal-snap/releases/latest/download/latest-{{target}}-{{arch}}.json`
- Stable manifests: `latest-<target>-<arch>.json`.
- Beta manifests: `latest-<target>-beta-<arch>.json`.
- The update channel is chosen at runtime (`updateChannel`: auto, stable, or beta; Settings > Advanced, direct builds only). Stable releases publish both stable and beta manifests.
- Never reintroduce `prod.rosie.run` or S3 updater assumptions.
- Direct Windows: signed x64/arm64 NSIS `.exe` plus signed updater payloads.
- Direct macOS: universal Developer ID signed/notarized DMG and ZIP.
- Linux: x64 AppImage and Flatpak are required. arm64 scripts exist (`build:linux:arm64`, Flatpak arm64) and are optional until an arm64 signing host ships them. No DEB/RPM.
- GitHub Releases remain the only current distribution. Microsoft Store and Mac App Store packaging scripts exist for a later train; they are not a GitHub-train ship gate.
- Microsoft Store (later): x64/arm64 MSIX bundle, Store-managed updates, Windows 10 22H2 floor.
- Mac App Store (later): universal sandboxed app and signed installer PKG, Store-managed updates.
- Mac Store and direct Mac builds use separate configuration/entitlements.
- All packages include generated npm and Cargo third-party notices.

The package scripts intentionally mirror the sibling IYERIS workflow conventions. Extend `package.json` scripts instead of creating a second release entry point. Remove/avoid IYERIS-specific vendor or file-manager behavior.

## Commands

Use package scripts as the canonical interface:

```sh
npm run tauri:dev
npm run test:all
npm run test:e2e
npm run test:rust
npm run test:mail-integration
npm run lint
npm run lint:rust
npm run typecheck
npm run format:check
npm run audit
npm run licenses
npm run filters:check
npm run filters:update
npm run tweetfeed:update
```

Useful packaging commands include `build:win:*`, `build:mac:universal`, `build:mas`, `build:msstore`, `build:linux:*`, and `flatpak:bundle*`. See `package.json` and `docs/RELEASING.md` before changing release flow.

`npm run audit:cargo` uses an explicit list of acknowledged advisories from the current Tauri GTK3/urlpattern graph. It denies every new RustSec warning. Do not broaden the list; review dependency paths and document the reason for every addition.

The `b` and `r` package scripts intentionally perform destructive branch cleanup. Never run them unless the user explicitly requests that workflow and the exact target is verified.

## Working rules

- Preserve user changes and unrelated dirty-worktree content.
- Prefer small typed IPC commands over plugin permissions or frontend-native access.
- Validate ownership at account/mailbox/message/draft/outbox boundaries.
- Keep errors actionable but redacted. `IpcError` passes authored text through only for `operationFailed`, `invalidInput`, and `limitExceeded`, and only when it carries no quotes, addresses, paths, or dotted names; other codes use the frontend catalog.
- Add regression coverage for every security, sync, draft/outbox, and release-tooling fix.
- Run focused tests while editing, then `npm run test:all` before handoff when possible.
- Never use real mailbox credentials in fixtures, logs, commits, screenshots, or issue text.
- Do not claim release readiness from mocked tests alone.

## Release status and manual gates

Automated frontend, Playwright, Rust, lint, clippy, type, config, and production-build gates are established. They do not make a release ready. Final GitHub release approval still requires external systems and real credentials:

- Online npm and RustSec audits.
- Pinned GreenMail 2.1.11 TLS integration run (requires Docker and OpenSSL).
- Dedicated iCloud smoke test via `npm run test:icloud` on a signing host (not CI).
- Signed GitHub builds on every target architecture.
- Authenticode, Gatekeeper, notarization, updater-signature, entitlement, and manifest verification.
- Clean install, update, `mailto:`, offline restart, and uninstall testing.

Windows App Certification Kit, Mac App Store Connect, and store metadata are later store-train gates.

Use `docs/RELEASE_CHECKLIST.md` as the authoritative final checklist. Prefer a signed GitHub release candidate before publishing the next stable tag.
