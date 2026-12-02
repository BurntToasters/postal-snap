import type { MailboxRole, MailboxSummary } from "../types";

export const roleLabels: Record<MailboxRole, string> = {
  inbox: "Inbox",
  sent: "Sent",
  drafts: "Drafts",
  archive: "Archive",
  trash: "Trash",
  junk: "Junk",
  other: "",
};

/** Localized display label for a mailbox. Role folders get the i18n name;
 *  custom folders get the leaf segment after the last delimiter. */
export function folderLabel(mailbox: MailboxSummary): string {
  const label = roleLabels[mailbox.role];
  if (label) return label;
  const name = mailbox.displayName || mailbox.name;
  if (mailbox.delimiter && name.includes(mailbox.delimiter)) {
    return name.slice(name.lastIndexOf(mailbox.delimiter) + 1);
  }
  return name;
}

// Flat lists (move menus) need the parent path so "Work/Receipts" and
// "Personal/Receipts" stay distinguishable.
export function folderPathLabel(mailbox: MailboxSummary): string {
  const name = mailbox.displayName || mailbox.name;
  const segments = mailbox.delimiter
    ? name.split(mailbox.delimiter).filter(Boolean)
    : [name];
  const roleLabel = roleLabels[mailbox.role];
  if (roleLabel) {
    return segments.length > 1
      ? [...segments.slice(0, -1), roleLabel].join(" / ")
      : roleLabel;
  }
  return mailbox.delimiter ? segments.join(" / ") : name;
}

/** The folders above this one, when the visible name is only the last part. */
export function folderParentLabel(mailbox: MailboxSummary): string | undefined {
  const path = folderPathLabel(mailbox);
  const label = folderLabel(mailbox);
  const suffix = ` / ${label}`;
  if (path === label || !path.endsWith(suffix)) return undefined;
  return path.slice(0, -suffix.length);
}

// English source catalog namespace: mail section.
// Split from src/i18n.ts with zero text changes.
export const mail = {
  outboxReasons: {
    waitingConnection: "Waiting for a secure mail connection.",
    scheduled: "Scheduled to send.",
    heldForReview: "Held for review. Undo anytime before it sends.",
    sentCopyPending:
      "Message sent. Its Sent-folder copy is waiting for a safe retry.",
    archivePending:
      "Message sent. The archive status needs attention. Retry archive or dismiss this warning.",
    archiveSourceUnavailable:
      "Message sent. The original is moving or no longer in its recorded folder. Check its location, then dismiss this warning.",
    archiveFailed: "Message sent, but the original could not be archived.",
    preparationFailed:
      "The message was not sent. Check its attachments and account, then try again.",
    retryPending:
      "Not sent yet. The mail server could not take it right now. Postal Snap will try again automatically.",
    retryExhausted:
      "Not sent. The mail server kept asking to try later. Check the message and account, then try again.",
    retryUnavailable:
      "Not sent. Postal Snap could not schedule an automatic retry. Check the message and account, then try again.",
    sendRefused:
      "Not sent. The mail server refused this message. Check the recipients and the account, then try again.",
    deliveryUncertain:
      "Delivery of this message could not be confirmed. Postal Snap will not resend automatically.",
    interruptedSend:
      "Delivery of this message could not be confirmed. Postal Snap closed during sending and will not resend automatically.",
  },
  compose: "Compose",
  getMail: "Get Mail",
  search: "Search mail",
  recentSearches: "Recent searches",
  clearRecentSearches: "Clear recent searches",
  forgetThisSearch: "Forget this search",
  forgetRecentSearch: (query: string) =>
    `Remove “${query}” from recent searches`,
  searchMailboxOnly: "Search this list",
  searchTips: "Search tips",
  searchTipsTitle: "Search tips",
  searchTipsIntro:
    "Type words, or add filters. Put quotes around values with spaces.",
  searchTipsClose: "Close search tips",
  searchTipsItems: [
    { syntax: "from:jane", meaning: "Sender name or address" },
    { syntax: "from:me", meaning: "Mail sent from this account" },
    { syntax: "to:sam@example.com", meaning: "Recipient name or address" },
    { syntax: "to:me", meaning: "Mail addressed to this account" },
    { syntax: "cc:lee@example.com", meaning: "Copied on this message" },
    { syntax: "cc:me", meaning: "You are copied on the message" },
    { syntax: 'subject:"trip plans"', meaning: "Words in the subject" },
    { syntax: "body:invoice", meaning: "Words in the message text" },
    { syntax: "has:attachment", meaning: "Has an attachment" },
    { syntax: "filename:plan.pdf", meaning: "Attachment file name" },
    { syntax: "larger:5M", meaning: "Larger than this size" },
    { syntax: "smaller:1M", meaning: "Smaller than this size" },
    { syntax: "is:unread", meaning: "Not read yet (or is:read)" },
    { syntax: "is:flagged", meaning: "Flagged messages (or is:starred)" },
    { syntax: "is:muted", meaning: "Muted conversations" },
    { syntax: "is:pinned", meaning: "Pinned on this computer" },
    { syntax: "is:important", meaning: "High importance (or is:low)" },
    { syntax: "is:replied", meaning: "You replied to the message" },
    { syntax: "is:forwarded", meaning: "You forwarded the message" },
    { syntax: "after:2026-08-01", meaning: "On or after this date" },
    { syntax: "before:2026-09-01", meaning: "Before this date" },
    { syntax: "on:2026-08-18", meaning: "On this date" },
    { syntax: "in:inbox", meaning: "In this folder" },
  ],
  searchAllFolders: "All folders",
  searchScopeCurrent: "This mailbox",
  searchScopeMenu: "Search scope",
  searchTipsMenuItem: "Search tips…",
  inFolder: (name: string) => `In ${name}`,
  settings: "Settings",
  noMessage: "Choose a message to read it.",
  emptyMailbox: "No messages here.",
  emptyMailboxHint: "Messages you receive or move here appear in this list.",
  showMessages: "Show",
  filterAll: "All",
  filterMore: "More",
  moreFilters: "More filters",
  moreFiltersActive: (label: string) => `More filters: ${label}`,
  sortDate: "Date",
  sortOldest: "Oldest first",
  sortDescending: "Z to A",
  sortSmallest: "Smallest first",
  sortFrom: "From",
  sortSubject: "Subject",
  sortSize: "Size",
  noUnread: "No unread messages.",
  noStarred: "No flagged messages.",
  noAttachments: "No messages with attachments.",
  noPinned: "No pinned messages.",
  toMe: "To me",
  noToMe: "No messages addressed to you.",
  invitations: "Invitations",
  noInvitations: "No calendar invitations.",
  mail: "Mail",
  drafts: "Drafts",
  duplicate: "Duplicate",
  outbox: "Outbox",
  account: "Account",
  emailAccounts: "Email accounts",
  accountSettings: "Account settings",
  getMailAllAccounts: "Get mail for all accounts",
  getMailAllHint: (chord: string) =>
    `Shift-click or ${chord} gets mail for all accounts`,
  unreadCount: (count: number) => `${count} unread`,
  unreadInside: (count: number) =>
    count === 1 ? "1 unread in a subfolder" : `${count} unread in subfolders`,
  unreadInOtherAccounts: (count: number) => `${count} unread in other accounts`,
  refreshAllPartial: (failed: number) =>
    failed === 1
      ? "1 account could not be refreshed. Check its status in the account list."
      : `${failed} accounts could not be refreshed. Check their status in the account list.`,
  accountReady: "Ready",
  accountSyncing: "Syncing",
  accountOffline: "Offline",
  accountSignInNeeded: "Sign-in needed",
  addAccount: "Add account",
  mailboxes: "Mailboxes",
  unreadFolders: "Unread folders",
  unreadFoldersShort: "Unread",
  pinnedFolders: "Pinned",
  hiddenFolders: "Hidden",
  findMailbox: "Find a mailbox",
  noMailboxMatch: "No mailboxes match.",
  accountsAndMailboxes: "Accounts and mailboxes",
  showMailboxes: "Show mailboxes",
  hideMailboxes: "Hide mailboxes",
  closeMailboxes: "Close mailboxes",
  localFolders: "On this computer",
  checkingMail: "Checking mail…",
  downloadingMail: (done: number, total: number) =>
    `Downloading ${done.toLocaleString()} of ${total.toLocaleString()}`,
  mailUpToDate: "Mail is up to date",
  quietHoursUntil: (time: string) => `Quiet hours until ${time}.`,
  checkedAt: (when: string) => `Checked ${when}.`,
  mailSyncError: "Mail could not sync",
  clearSearch: "Clear search",
  searchAllMailboxes: "Search all mailboxes",
  messages: "Messages",
  newMessages: "New messages",
  loadingMessages: "Loading messages…",
  downloadingMessage: "Downloading message…",
  openToDownload: "Open to download message",
  messageTooLarge:
    "This message is too large to download safely. You can still move, archive, or delete it from the list.",
  emptyBody: "This message has no readable text.",
  bodyUnreadable:
    "Postal Snap could not read this message safely, so it will not open it again. Read it in another mail app or delete it.",
  bodyOffline:
    "This message has not downloaded yet. Check your internet connection, then open it again.",
  bodySignInNeeded:
    "This message could not download because the mail server did not accept your sign-in. Update the password in Settings, then open it again.",
  loadOlder: "Load older mail",
  loadOlderFromServer: "Download older mail",
  loadingOlder: "Loading older mail…",
  read: "Read",
  unread: "Unread",
  starred: "Flagged",
  flaggedAs: (color: string) => `Flagged, ${color}`,
  you: "You",
  peopleAndMore: (first: string, second: string, extra: number) =>
    extra === 1
      ? `${first}, ${second}, and 1 other`
      : `${first}, ${second}, and ${extra} others`,
  pinned: "Pinned",
  hasAttachments: "Has attachments",
  replied: "Replied",
  forwarded: "Forwarded",
  muted: "Muted",
  arrivedLater: "Arrived later",
  hasInvitation: "Calendar invitation",
  highImportance: "High importance",
  lowImportance: "Low importance",
  resizeFolders: "Resize mailbox sidebar",
  resizeMessages: "Resize message list",
  resizeReader: "Resize reading pane",
  closeAddAccount: "Close add account",
  addEmailAccount: "Add email account",
  mailboxFallback: "Mailbox",
  noDrafts: "No saved drafts on this device.",
  noDraftsHint: "Drafts you save appear here until you send them.",
  noDraftMatch: "No drafts match this search.",
  draftFiles: (count: number) => (count === 1 ? "1 file" : `${count} files`),
  draftFrom: (address: string) => `From: ${address}`,
  draftReply: "Unsent reply",
  draftForward: "Unsent forward",
  draftRedirect: "Unsent redirect",
  noQueued: "No queued messages.",
  noQueuedHint: "Mail you send while offline or on a schedule waits here.",
  noOutboxMatch: "No queued messages match this search.",
  outboxEmptyBody: "This message has no text yet.",
  offlineChangesDropped:
    "Some offline changes could not be applied. Review the affected mail before trying again.",
  noSnoozed: "Nothing snoozed.",
  noSnoozedHint: "Snoozed messages return to your inbox when their time comes.",
  noSnoozedMatch: "No snoozed messages match this search.",
  snoozed: "Snoozed",
  unsnooze: "Bring back",
  snoozedUntil: (when: string) => `Snoozed until ${when}`,
  noRecipientYet: "No recipient yet",
  noRecipient: "No recipient",
  toPeople: (people: string) => `To ${people}`,
  savedServer: "Saved here and on mail server",
  recoveredConflict: "Recovered conflict copy",
  savedLocal: "Saved here — server sync pending",
  savingServer: "Saving to mail server…",
  queuedAt: (when: string) => `Queued ${when}`,
  waitingSend: "Waiting to send",
  sending: "Sending",
  sentCopyPending: "Sent — copy pending",
  archivePending: "Sent — archive incomplete",
  needsAttention: "Needs attention",
  retrySending: "Retry sending",
  retryArchive: "Retry archive",
  editQueued: "Edit",
  editUncertainTitle: "Edit this message?",
  editUncertainDetail:
    "Delivery of this message could not be confirmed. Editing it removes it from the Outbox, and sending it again may deliver another copy.",
  saveSentCopy: "Save Sent copy",
  retryWarning:
    "Retry this message? Delivery may already have happened. Retrying could send a duplicate.",
  retryAll: "Retry all",
  retryAllWarning: (count: number) =>
    `Retry ${count} messages? Delivery may already have happened. Retrying could send duplicates.`,
  retryAllFailed: (count: number) =>
    count === 1
      ? "1 message could not be retried. It is still in Outbox."
      : `${count} messages could not be retried. They are still in Outbox.`,
  scheduledWaiting: "Held before sending",
  sendIn: (seconds: number) =>
    seconds <= 0 ? "Sending…" : `Sending in ${seconds}s`,
  sendInMinutes: (minutes: number) =>
    minutes === 1 ? "Sending in 1 minute" : `Sending in ${minutes} minutes`,
  sendsAt: (when: string) => `Sends ${when}`,
  sendNow: "Send now",
  sendingNow: (subject: string) => `Sending "${subject}" now`,
  messageScheduled: "Send scheduled",
  viewOutbox: "View Outbox",
  dismissNotice: "Dismiss",
  undoSend: "Undo",
  undoSendQuestion: "Stop this message before it sends?",
  undoSendWindow: "Undo send window",
  undoSendHelp:
    "Hold sent messages briefly so you can undo. Off sends immediately.",
  undoSendOff: "Off",
  undoSendSeconds: (count: number) =>
    `After ${count} second${count === 1 ? "" : "s"}`,
  discardQueued: "Remove this unsent message from Outbox?",
  dismissSentCopy:
    "Stop trying to save a Sent copy? The message was already sent.",
  dismissWarning: "Dismiss warning",
  dismissArchiveWarning:
    "The message was sent. Dismiss this warning and stop retrying to file the original?",
  today: "Today",
  yesterday: "Yesterday",
  justNow: "just now",
  minutesAgo: (count: number) => `${count}m ago`,
  hoursAgo: (count: number) => `${count}h ago`,
  daysAgo: (count: number) => `${count}d ago`,
  updateReadyBadge: "Update Ready · Click to Restart",
  updateReadyBadgeShort: "Restart to Update",
  updateReadyBadgeTiny: "Update",
  updateReadyTooltip: (version: string) =>
    `Version ${version} is downloaded and ready to install. Click to restart.`,
  itemCount: (count: number) => (count === 1 ? "1 item" : `${count} items`),
  loadedOfTotal: (shown: number, total: number) => `${shown} of ${total}`,
  // The detail is server text: keep only its first sentence.
  partialSearch: (detail: string) =>
    `Server search unavailable. Showing cached results. ${detail.split(/(?<=[.!?])\s/)[0] ?? ""}`.trimEnd(),
  serverSearchStopped:
    "Server search stopped early. Some folders were not fully searched.",
  searchMoreFolders: "Search more folders",
  noSearchResultsHint: "Check the spelling, or search all mailboxes.",
  noSearchResults: (query: string) =>
    `No messages matching "${query}". Check your spelling or try All Folders.`,
  newFolder: "New folder",
  newFolderInside: (name: string) => `New folder inside ${name}`,
  renameFolderInside: (name: string) => `Inside ${name}`,
  moveFolder: "Move folder",
  moveFolderDetail: (name: string) => `Choose where to put ${name}.`,
  topLevel: "Top level",
  folderName: "Folder name",
  createFolder: "Create folder",
  rename: "Rename",
  deleteFolder: "Delete folder",
  renameFolderNamed: (name: string) => `Rename folder ${name}`,
  deleteFolderNamed: (name: string) => `Delete folder ${name}`,
  collapseFolder: (name: string) => `Collapse ${name}`,
  expandFolder: (name: string) => `Expand ${name}`,
  unsnoozeMessage: (subject: string) => `Bring back ${subject}`,
  forgetRecentHint: "Right-click or press Delete to forget this search",
  deleteFolderQuestion: (name: string) =>
    `Delete "${name}" and all messages in it? This cannot be undone.`,
  emptyTrash: "Empty trash",
  emptyTrashQuestion:
    "Permanently delete every message in Trash? This cannot be undone.",
  deleteForever: "Delete",
  deleteForeverQuestion: (count: number) =>
    count === 1
      ? "Permanently delete this message? This cannot be undone."
      : `Permanently delete ${count} messages? This cannot be undone.`,
  emptyJunk: "Empty junk",
  emptyJunkQuestion:
    "Permanently delete every message in Junk? This cannot be undone.",
  select: "Select",
  doneSelecting: "Done",
  selectedCount: (count: number) =>
    count === 1 ? "1 selected" : `${count} selected`,
  selectMessage: (subject: string) => `Select ${subject}`,
  selectDay: (label: string) => `Select ${label}`,
  paneSize: (pixels: number) => `${pixels} pixels`,
  markAllRead: "Mark all read",
  collapseFolders: "Collapse folders",
  expandFolders: "Expand folders",
  expandConversations: "Expand conversations",
  collapseConversations: "Collapse conversations",
  nextUnread: "Next unread",
  goToInbox: "Go to Inbox",
  noInbox: "This account does not have an Inbox.",
  goToSent: "Go to Sent",
  noSent: "This account does not have a Sent mailbox.",
  nextUnreadMailbox: "Next unread mailbox",
  previousUnreadMailbox: "Previous unread mailbox",
  noOtherUnreadMailbox: "No other mailbox has unread mail.",
  moreMailboxActions: "More mailbox actions",
  snoozeSelected: "Snooze selected",
  pinSelected: "Pin selected",
  unpinSelected: "Unpin selected",
  conversation: "Conversation",
  threadMessages: (count: number) =>
    count === 1 ? "1 message" : `${count} messages`,
  threadUnread: (count: number) =>
    count === 1 ? "1 unread" : `${count} unread`,
  copyQueued:
    "Some copies will finish when this account reconnects. The originals stay here.",
  bulkPartial: (failed: number) =>
    `${failed} message${failed === 1 ? " could" : "s could"} not be updated. The rest succeeded.`,
  bulkTooMany: "Select up to 200 messages at a time.",
  dragMessageCount: (count: number) => `${count} messages`,
  noTargetFolder: "This account does not have that folder.",
  flagColor: "Flag color",
  clearFlag: "Clear Flag",
  flagColors: {
    red: "Red",
    orange: "Orange",
    yellow: "Yellow",
    green: "Green",
    blue: "Blue",
    purple: "Purple",
    gray: "Gray",
  },
  flagKeywordsUnsupported: "Flags need server keyword support in this mailbox.",
  exportMailbox: "Export mailbox…",
  importMessages: "Import messages…",
  mboxExporting: (done: number, total: number) =>
    `Exporting ${done} of ${total} messages…`,
  mboxImporting: (done: number, total: number) =>
    `Importing ${done} of ${total} messages…`,
  mboxCancel: "Cancel",
  mboxCancelling: "Cancelling…",
  mboxCancelled: "Cancelled.",
  mboxFailed: "The mailbox file could not be finished. Try again.",
  mboxExportedCount: (count: number) =>
    count === 1 ? "Exported 1 message." : `Exported ${count} messages.`,
  mboxImportedCount: (count: number) =>
    count === 1 ? "Imported 1 message." : `Imported ${count} messages.`,
  mboxSkippedCount: (count: number) =>
    count === 1 ? "1 message was skipped." : `${count} messages were skipped.`,
  mboxExportIncomplete: (exported: number, skipped: number) =>
    `No file was saved because a complete mailbox snapshot could not be verified. ${exported} messages were read; ${skipped} could not be included. Sync all mail and try again; any earlier archive was left unchanged.`,
  mboxImportInterrupted: (
    confirmed: number,
    skipped: number,
    uncertain: number,
    cancelled: boolean,
  ) =>
    `Import ${cancelled ? "cancelled" : "stopped after a failure"}. Confirmed: ${confirmed}; skipped: ${skipped}; uncertain: ${uncertain}. ${uncertain > 0 ? "Check the mailbox before importing again; an uncertain message may have arrived." : confirmed > 0 ? "Confirmed messages remain; check the mailbox before repeating." : "No messages were confirmed."}`,
} as const;
