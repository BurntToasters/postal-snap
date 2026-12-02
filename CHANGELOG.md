<!-- > [!IMPORTANT]
> Unstable releases (like this one) are released rapidly one after another to test new features. You should never install the unstable releases unless you know what you're doing.
-->

# ⬇️ Downloads

| <img height="20" src="https://raw.githubusercontent.com/BurntToasters/bcls/main/media/windows.png" /> Windows                                                                                                                                                                                      | <img height="20" src="https://raw.githubusercontent.com/BurntToasters/bcls/main/media/mac.png" /> macOS                           | <img height="20" src="https://raw.githubusercontent.com/BurntToasters/bcls/main/media/linux.png" /> Linux                                                                                                                                                                       |
| :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | :-------------------------------------------------------------------------------------------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **EXE:** [x64](https://github.com/BurntToasters/postal-snap/releases/download/v0.5.4/Postal-Snap-Windows-x64.exe) / [arm64](https://github.com/BurntToasters/postal-snap/releases/download/v0.5.4/Postal-Snap-Windows-arm64.exe)                                                                   | **[Universal DMG](https://github.com/BurntToasters/postal-snap/releases/download/v0.5.4/Postal-Snap-macOS.dmg)**                  | **AppImage:** [x64](https://github.com/BurntToasters/postal-snap/releases/download/v0.5.4/Postal-Snap-Linux-x64.AppImage)                                                                                                                                                     |
| <!-- <div align="center"><a href="https://apps.microsoft.com/detail/<MS_STORE_ID>?referrer=appbadge&mode=full"><img src="https://get.microsoft.com/images/en-us%20light.svg" width="150"/></a></div> -->                                                                                           | **[Universal ZIP](https://github.com/BurntToasters/postal-snap/releases/download/v0.5.4/Postal-Snap-macOS.zip)**                  | **Flatpak:** [x64](https://github.com/BurntToasters/postal-snap/releases/download/v0.5.4/Postal-Snap-Linux-x64.flatpak)                                                                                                                                                          |

> [!IMPORTANT]
> The `.sig` files in this repo are NOT normal gpg signatures — they are for Tauri V2's
> updater to verify the integrity of updates before downloading and installing.
>
> The `.asc` files are my normal GPG signatures which you can verify using my GPG Public
> Key: https://tuxedo.rosie.run/GPG/BurntToasters_0xF2FBC20F_public.asc
>

### ℹ️ Enjoying Postal Snap? Consider [❤️ Supporting Me! ❤️](https://rosie.run/support)

Postal Snap is a calm, accessible desktop email client. Mail stays on your computer. There is no Postal Snap cloud, telemetry, or account of mine to log into.

## Changes in `v0.5.4:`

- **NEW - Offline recovery:** Review failed local mail changes for each account in Settings > Accounts, then confirm which reviewed changes to dismiss.
- **NEW - App-specific passwords & discovery:** Gmail now uses guided App Password setup alongside iCloud Mail, with provider presets, RFC 6186 SRV discovery, custom-domain iCloud+/Fastmail hints, Outlook OAuth-only rejection, normalized app passwords, and Settings > Accounts re-auth recovery.
- **NEW - Editable rules & PDF zoom:** Edit existing Filter Rules in Settings, and inspect PDF attachment previews with zoom controls and total page counts.
- **IMPROVED - Automatic rules:** Evaluate every rule against the same bounded page of arrivals so overlapping rules can act on the same message.
- **IMPROVED - Large mailboxes:** Opening folder lists avoids counting every cached message when the server already provides mailbox totals.
- **IMPROVED - Server search:** Continue an all-folder search with a keyboard-accessible action while keeping partial-result status and selection accurate; changing the query clears stale continuation.
- **IMPROVED - Window glass:** Splitter gutters stay opaque and readable over native window materials, including reduced-transparency and high-contrast modes.
- **IMPROVED - Inbox assignments:** The assigned Inbox now drives the read-only watcher and arrival sync, with a safe INBOX fallback before folder discovery.
- **IMPROVED - Provider presets:** Setup includes presets for many more mail providers, each with its IMAP and SMTP settings filled in.
- **IMPROVED - Keyboard, navigation & viewers:** Added `j`/`k` list navigation, `Mod+Alt+Arrow` pane switching from the message list, iframe `Shift+Arrow` text selection preservation, layered `Escape` handling for Find and Settings search, Command Palette jumps for Drafts/Outbox/Snoozed, Search clear on folder switch, and full-height `.eml` viewer layout with `Cc` headers.
- **IMPROVED - Large messages and drafts:** Repeated copies of the same inline image share a single fetch. The reader limits inline-image memory use, and draft sync limits downloads per pass so large drafts can’t monopolize a sync.
- **IMPROVED - Storage, query plans & diagnostics:** Database schema is now v49, adding provider identity, notification-state, watermark and sync-repair backfills. Replaced table-scanning mailbox queries, avoided `julianday()` blocking SQLite indexes, zeroized temporary credential wrappers, and tightened MIME/pixel-bomb image checks.
- **SECURITY - Network filtering and account requests:** Refreshed the bundled blocking lists and capped the size of responses accepted during iCloud and OAuth requests.
- **FIX - Mailbox refresh:** A count-only refresh no longer cancels an in-flight full load or drops delayed draft data.
- **FIX - Empty Trash and Junk:** Emptying either folder preserves messages with pending moves. If the mail server cannot delete just the selected messages, Postal Snap stops before marking anything for deletion.
- **FIX - Mail sync after sign-in:** Sign-in no longer stops before loading folders when an IMAP reply arrives in pieces. Test connection reports whether incoming and outgoing sign-in succeeded.
- **FIX - Mailbox import and export:** Exports include snoozed messages and stop if the full mailbox is unavailable. If an import stops partway through, Postal Snap reports how many messages the server confirmed.
- **FIX - Saving files:** Saving an attachment, an `.eml` message, or a mailbox export over an existing file preserves the original if the replacement write fails. Replacing a private mailbox archive also preserves its access restrictions.
- **FIX - Windows profile migration:** Postal Snap can resume an interrupted migration of an older profile, keeping recent drafts and queued mail with their database.
- **FIX - Account setup:** The cache policy you choose during setup is now saved together with the account.
- **FIX - Undo moves:** Expired held moves resume after reconnect or restart, and canceled Undo work stays out of the replay queue.
- **FIX - Refused moves:** If a move fails, the message returns to the current list. Later read or flag changes, the current selection, and unfinished search edits are preserved.
- **FIX - Inline images:** Removing an attachment from a draft also removes copies of that image from the editor. Separately pasted images can still be removed individually after reopening the draft.
- **FIX - Open email files:** OS-opened `.eml` files reach the viewer across startup races, multiple opens stay ordered, and Flatpak advertises email-file support. Remote images remain blocked in the viewer.
- **FIX - Links in opened email:** Clicking linked text or an image inside a link now reaches the viewer’s link confirmation or mail composer.
- **FIX - Folder roles:** Personal subfolders such as `Work/Inbox` no longer claim system roles, and `\All` no longer beats `\Archive`. Servers without SPECIAL-USE that use a non-INBOX personal prefix may need folder assignments set manually.
- **FIX - Sync, search, sending & UI polish:** Fixed CONDSTORE `HIGHESTMODSEQ 0` flag scans, search watermarks, non-ASCII IMAP literals, Rules v2 non-move ordering, Apple Mail multi-segment parsing, SMTP DATA timeouts, transient IMAP refusal classification, active account re-selection blanking, autosave Send button responsiveness, direct right-click triage under delayed mark-read, pagination preservation, and opaque narrow Mica drawers.

## ℹ️ Release Info

- **GPG Signed:** My public key is attached to every release to ensure authenticity.
- **GPG Key:** You can get my public GPG key here: [https://tuxedo.rosie.run/GPG/BurntToasters_0xF2FBC20F_public.asc](https://tuxedo.rosie.run/GPG/BurntToasters_0xF2FBC20F_public.asc)
- **Code Signing:** macOS releases are signed and notarized. Windows binaries are Authenticode-signed with Azure Artifact Signing. Linux release files include GPG signatures.
- **Windows Binaries:** Windows installers are published separately for x64 and arm64; choose the installer matching your system architecture.

### This changelog is made using the BCLS standard: https://github.com/BurntToasters/BCLS
