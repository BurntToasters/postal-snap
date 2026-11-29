> [!IMPORTANT]
> Unstable releases (like this one) are released rapidly one after another to test new features. You should never install the unstable releases unless you know what you're doing.

# ⬇️ Downloads

| <img height="20" src="https://raw.githubusercontent.com/BurntToasters/bcls/main/media/windows.png" /> Windows                                                                                                                                                                                      | <img height="20" src="https://raw.githubusercontent.com/BurntToasters/bcls/main/media/mac.png" /> macOS                           | <img height="20" src="https://raw.githubusercontent.com/BurntToasters/bcls/main/media/linux.png" /> Linux                                                                                                                                                                       |
| :------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | :-------------------------------------------------------------------------------------------------------------------------------- | :----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **EXE:** [x64](https://github.com/BurntToasters/postal-snap/releases/download/v0.5.4-beta.4/Postal-Snap-Windows-x64.exe) / [arm64](https://github.com/BurntToasters/postal-snap/releases/download/v0.5.4-beta.4/Postal-Snap-Windows-arm64.exe)                                                                   | **[Universal DMG](https://github.com/BurntToasters/postal-snap/releases/download/v0.5.4-beta.4/Postal-Snap-macOS.dmg)**                  | **AppImage:** [x64](https://github.com/BurntToasters/postal-snap/releases/download/v0.5.4-beta.4/Postal-Snap-Linux-x64.AppImage)                                                                                                                                                     |
| <!-- <div align="center"><a href="https://apps.microsoft.com/detail/<MS_STORE_ID>?referrer=appbadge&mode=full"><img src="https://get.microsoft.com/images/en-us%20light.svg" width="150"/></a></div> -->                                                                                           | **[Universal ZIP](https://github.com/BurntToasters/postal-snap/releases/download/v0.5.4-beta.4/Postal-Snap-macOS.zip)**                  | **Flatpak:** [x64](https://github.com/BurntToasters/postal-snap/releases/download/v0.5.4-beta.4/Postal-Snap-Linux-x64.flatpak)                                                                                                                                                          |

> [!IMPORTANT]
> The `.sig` files in this repo are NOT normal gpg signatures — they are for Tauri V2's
> updater to verify the integrity of updates before downloading and installing.
>
> The `.asc` files are my normal GPG signatures which you can verify using my GPG Public
> Key: https://tuxedo.rosie.run/GPG/BurntToasters_0xF2FBC20F_public.asc
>

### ℹ️ Enjoying Postal Snap? Consider [❤️ Supporting Me! ❤️](https://rosie.run/support)

Postal Snap is a calm, accessible desktop email client. Mail stays on your computer. There is no Postal Snap cloud, telemetry, or account of mine to log into.

## Changes in `v0.5.4-beta.4:`

- **FIX - Mail sync after sign-in.** Beta 3 could sign in successfully and then stop before loading folders when an IMAP reply arrived in pieces. This affected iCloud Mail and could affect other IMAP accounts. Test connection now reports whether incoming and outgoing sign-in succeeded.

## Changes in `v0.5.4-beta.3:`

- **FIX - Empty Trash and Junk.** Emptying either folder preserves messages with pending moves. If the mail server cannot delete just the selected messages, Postal Snap stops before marking anything for deletion.
- **FIX - Mailbox import and export.** Exports include snoozed messages and stop if the full mailbox is unavailable. If an import stops partway through, Postal Snap reports how many messages the server confirmed.
- **FIX - Saving files.** Saving an attachment, an `.eml` message, or a mailbox export over an existing file preserves the original if the replacement write fails. Replacing a private mailbox archive also preserves its access restrictions.
- **FIX - Windows profile migration.** Postal Snap can resume an interrupted migration of an older profile, keeping recent drafts and queued mail with their database.
- **FIX - Account setup.** The cache policy you choose during setup is now saved together with the account.
- **IMPROVED - Large messages and drafts.** Repeated copies of the same inline image share a single fetch. The reader limits inline-image memory use, and draft sync limits downloads per pass so large drafts can’t monopolize a sync.
- **SECURITY - Network filtering and account requests.** Refreshed the bundled blocking lists and capped the size of responses accepted during iCloud and OAuth requests.

## Changes in `v0.5.4-beta.2:`

- **FIX - Windows updates:** Windows updates no longer fail with "Failed to download the update." The Windows update signature now records the version it was signed for, which Postal Snap 0.5.2 and later require. Windows users on 0.5.2, 0.5.3, or 0.5.4-beta.1 can update to this release.
- **IMPROVED - Release tooling:** Publishing a beta now syncs its update manifests to the beta channel by default, and release finalization refuses any update signature that is not bound to the release version.

## Changes in `v0.5.4-beta.1:`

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
- **IMPROVED - Storage, query plans & diagnostics:** Database schema is now v47, after the v46 provider identity and watermark backfills. Replaced table-scanning mailbox queries, avoided `julianday()` blocking SQLite indexes, zeroized temporary credential wrappers, and tightened MIME/pixel-bomb image checks.
- **FIX - Mailbox refresh:** A count-only refresh no longer cancels an in-flight full load or drops delayed draft data.
- **FIX - Undo moves:** Expired held moves resume after reconnect or restart, and canceled Undo work stays out of the replay queue.
- **FIX - Refused moves:** If a move fails, the message returns to the current list. Later read or flag changes, the current selection, and unfinished search edits are preserved.
- **FIX - Inline images:** Removing an attachment from a draft also removes copies of that image from the editor. Separately pasted images can still be removed individually after reopening the draft.
- **FIX - Open email files:** OS-opened `.eml` files reach the viewer across startup races, multiple opens stay ordered, and Flatpak advertises email-file support. Remote images remain blocked in the viewer.
- **FIX - Links in opened email:** Clicking linked text or an image inside a link now reaches the viewer’s link confirmation or mail composer.
- **FIX - Folder roles:** Personal subfolders such as `Work/Inbox` no longer claim system roles, and `\All` no longer beats `\Archive`. Servers without SPECIAL-USE that use a non-INBOX personal prefix may need folder assignments set manually.
- **FIX - Sync, search, sending & UI polish:** Fixed CONDSTORE `HIGHESTMODSEQ 0` flag scans, search watermarks, non-ASCII IMAP literals, Rules v2 non-move ordering, Apple Mail multi-segment parsing, SMTP DATA timeouts, transient IMAP refusal classification, active account re-selection blanking, autosave Send button responsiveness, direct right-click triage under delayed mark-read, pagination preservation, and opaque narrow Mica drawers.

## Changes in `v0.5.3:`
- **Filters:** Updated filers.

## Changes in `v0.5.2:`

- **NEW - Mac-style look:** Postal Snap uses macOS-style controls, popup menus, and a Spotlight-style command palette on every system. Settings follows the System Settings layout, with search above the sections and tinted icons.
- **NEW - Normal density:** A space-efficient default layout. Comfortable (larger controls) and Compact remain in Settings > Appearance and first-run setup.
- **NEW - Colored flags:** Flag a message in one of seven colors. Colors use the same keywords as Apple Mail, so they match on iCloud. Servers that do not store those keywords keep a plain flag.
- **NEW - Junk training:** Moving a message to Junk, or back to the Inbox, tells servers that support it to learn from the move.
- **NEW - Rules v2:** A rule can match all or any of up to 10 conditions and run up to five actions: a flag color, pin, notify, or one move.
- **NEW - New-mail notifications:** Click a notification to open that message. Turn notifications off for each account in Settings > Notifications.
- **NEW - Mailbox export and import:** Export a folder to an mbox file, or import an mbox file into a folder. Both show progress and can be canceled.
- **NEW - Open email files:** Double-click a `.eml` file to read it in a separate viewer. Remote images stay blocked there.
- **NEW - Attached messages:** Open an email attached to another message.
- **NEW - PDF preview:** Preview the first 20 pages of a PDF attachment before you save it.
- **IMPROVED - Window glass:** The sidebar uses macOS vibrancy in the direct download, and Windows uses Mica. Other builds keep solid backgrounds.
- **IMPROVED - Reader:** The letter gets the room: single-line header, inline attachments, capped conversation index, a toolbar that no longer wraps, and a compact quick reply.
- **IMPROVED - Message list and sidebar:** Shorter day bands, one-line previews, and tighter rows show more messages at once. Sidebar sections collapse.
- **IMPROVED - Composer, dialogs, and setup:** Flatter controls and smaller windows. The formatting toggle moves to the composer footer, and importance and read receipt move to the Message options menu.
- **IMPROVED - Text and focus:** The system font is used on each platform, focus rings are a clear accent outline, and keyboard shortcuts work while a letter has focus.
- **IMPROVED - Opening and typing:** Messages open faster, and the composer no longer rechecks its HTML on every keystroke. Sync causes fewer redraws.
- **FIX - Links:** The warning for links whose text differs from their address now appears on macOS and Linux too.
- **FIX - Printing:** The printed letter is shown in a sandboxed frame. Mod+Shift+P no longer prints.
- **FIX - Error messages:** Errors never show file paths or internal details. Unexpected background errors show a plain message.
- **FIX - Limits:** Rules are capped at 200, aliases at 50, and reorder requests at 500 items.
- **FIX - Theme:** The chosen light or dark theme applies before the first frame, so the window does not flash.

## Changes in `v0.5.1:`

- **FIX - macOS updates:** Later updates preserve the installed app's identity and avoid an extra Gatekeeper prompt. Updating to 0.5.1 from an older version still uses that version's updater.
- **FIX - macOS restart:** Restarting after an update or Erase All Data reopens Postal Snap in its existing Dock icon instead of adding a second one.
- **FIX - Update reliability:** Changing update channels during installation no longer causes a restart without installing. Failed downloads release their resources.
- **FIX - Mail state:** A refused IMAP flag or keyword write now stays queued instead of being reported as success and discarded. The pinned `async-imap` parser is patched locally to surface the server's tagged response.
- **FIX - Cached mail:** A refused or interrupted folder list, folder status, or message search reply no longer clears cached folders or messages. Empty Folder reports a refused server search instead of claiming success.
- **FIX - Sync:** Folder sync clamps impossible unread counts from STATUS instead of failing the folder forever.
- **FIX - Server search:** Search refuses folders whose EXAMINE reply omits UIDVALIDITY instead of purging cached mail.
- **FIX - Plain text:** A large plain-text message no longer freezes the reader while it looks for links and addresses.
- **FIX - Sending:** A server that accepts the connection and then stops answering no longer holds that account until quit. The message stays in Needs attention.
- **FIX - macOS close:** Closing the window quits when the menu bar icon is not there, instead of hiding the app with no way to see it.
- **FIX - Rules:** When two rules would move the same message, the earlier rule keeps its destination.
- **FIX - Rules:** A To rule for a complete address matches that address only.
- **FIX - Attachments:** Save all downloads the whole message before the risky-file warning. Saving one file does not follow a shortcut onto another file. A few more installer and script extensions get the same warning.
- **FIX - Server search:** Several words match mail that contains each word. Attachment search keeps looking until it fills the list, and snoozed mail stays hidden.
- **FIX - Sign-in:** Waking the computer does not try a rejected password again.
- **FIX - New mail:** Mail that arrives while an inbox check is starting or stopping is picked up right away.
- **FIX - Empty folders:** Refreshing a folder the server reports as empty removes the cached messages.
- **FIX - Unreadable mail:** A message whose preview cannot be parsed still stops being opened automatically after repeated failures.
- **FIX - Rules:** A pending rule save no longer clears newer text in the form, and a second click while the save is pending does not create a duplicate rule.
- **FIX - Drafts and snoozed mail:** Queued drafts cannot be restored by stale saves, and snooze transfers stay tied to the correct destination mailbox.
- **IMPROVED - Settings and accessibility:** Settings, composer, reader, message list, and folder controls have clearer layouts, keyboard focus, and behavior at larger text sizes and narrow widths.
- **IMPROVED - Attachments and releases:** Attachment reads are bounded, and update manifests and release assets receive stricter validation.

## Changes in `v0.5.0:`

- **NEW - Message downloads:** Mail opens with a partial body and fetches the full message when needed. The reader offers a clear download action, and attachments can optionally stay available offline.
- **NEW - Undo notices:** Move and archive actions offer a short Undo window with status notices that remain available while focused.
- **NEW - Command palette:** Use Mod+K to find and run available mailbox actions, with shortcut help from the keyboard overlay.
- **NEW - Rich signatures:** Set a formatted account signature with a plain-text alternative.
- **NEW - Inbox badge scope:** Choose the Active account Inbox or All account Inboxes; the latter sums existing Inbox unread counts without combining mail views.
- **NEW - Received-sender suggestions:** Find addresses from the active account's received mail; suggestions exclude your addresses and aliases, muted threads, blocked senders, Junk, Trash, and no-reply addresses.
- **IMPROVED - Sync:** A read-only INBOX watcher wakes the serialized account worker when servers allow another connection; folder status and queued move work are handled in batches.
- **IMPROVED - Large mailboxes:** Message lists handle long folders with virtualized rows and preserve keyboard and screen-reader list navigation.
- **IMPROVED - Recovery and resilience:** Reader or composer render failures can recover in place, while mail parsing and local operations remain isolated to the affected message or task.

## Changes in `v0.4.3:`

- **NEW - Update channel:** Settings > Advanced has an Update channel choice: Auto, Stable, or Beta. Auto follows the build you installed. It is hidden in Microsoft Store, Mac App Store, and Flatpak builds. Switching channels discards an update that was already downloaded.
- **IMPROVED - Beta to Stable:** Choosing Stable on a beta build never downgrades. Postal Snap waits for a newer stable release.
- **IMPROVED - Settings tab name:** "Privacy & Security" is now "Advanced".
- **IMPROVED - Large text and density:** Switches, checkboxes, radio buttons, folder indents, and recipient suggestions scale with text size in comfortable and compact density.
- **IMPROVED - Keyboard and screen readers:** Dialogs keep focus inside, including summaries and the composer body. Recent searches support full keyboard use. The account switcher announces the selected account. Setup announces completed steps. The search scope label stays stable and shows its state in forced-colors mode.
- **IMPROVED - Folder list:** The expand button is a full-size target and reports whether it is expanded. Folder action names are consistent.
- **IMPROVED - Truncated text:** Cut-off text and icon buttons show their full name on hover.
- **FIX - Wording:** Uses "Canceled" and "On this computer" consistently.

## ℹ️ Release Info

- **GPG Signed:** My public key is attached to every release to ensure authenticity.
- **GPG Key:** You can get my public GPG key here: [https://tuxedo.rosie.run/GPG/BurntToasters_0xF2FBC20F_public.asc](https://tuxedo.rosie.run/GPG/BurntToasters_0xF2FBC20F_public.asc)
- **Code Signing:** macOS releases are signed and notarized. Windows binaries are Authenticode-signed with Azure Artifact Signing. Linux release files include GPG signatures.
- **Windows Binaries:** Windows installers are published separately for x64 and arm64; choose the installer matching your system architecture.

### This changelog is made using the BCLS standard: https://github.com/BurntToasters/BCLS
