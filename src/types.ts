export type ProviderKind =
  "icloud" | "manual" | "protonBridge" | "gmail" | "outlook";
export type TlsMode = "tls" | "startTls";
export type MailboxRole =
  "inbox" | "sent" | "drafts" | "archive" | "trash" | "junk" | "other";
export type ReadingPane = "right" | "bottom" | "hidden";
export type UiDensity = "normal" | "comfortable" | "compact";
export type SyncPhase =
  "idle" | "connecting" | "syncing" | "offline" | "authFailed" | "error";

export interface ServerConfig {
  host: string;
  port: number;
  tlsMode: TlsMode;
  username: string;
}

export type AppPasswordPolicy = "required" | "requiredWith2fa" | "none";
export type PasswordFormat = "appleHyphenated" | "groupedSpaces" | "standard";

export interface AccountSetupRequest {
  provider: ProviderKind;
  providerId?: string;
  email: string;
  displayName: string;
  password: string;
  imap?: ServerConfig;
  smtp?: ServerConfig;
  cachePolicy?: CachePolicy;
  certificateReference?: string;
}

export type MailSettingsDiscovery =
  | {
      status: "found";
      providerId: string;
      providerName: string;
      accountProvider: ProviderKind;
      source: "preset" | "mx" | "autoconfig" | "srv";
      imap: ServerConfig;
      smtp: ServerConfig;
      appPasswordUrl?: string | null;
      appPasswordPolicy?: AppPasswordPolicy;
      passwordFormat?: PasswordFormat;
      setupHintKey?: string | null;
    }
  | {
      status: "unsupported";
      providerId: string;
      providerName: string;
      message: string;
    }
  | { status: "notFound"; domain: string };

export type BodyFormat = "html" | "plain";
export type DraftSourceKind = "reply" | "reply_all" | "forward" | "redirect";

export interface AccountSummary {
  id: string;
  provider: ProviderKind;
  providerId?: string | null;
  appPasswordPolicy?: AppPasswordPolicy | null;
  appPasswordUrl?: string | null;
  passwordFormat?: PasswordFormat | null;
  email: string;
  displayName: string;
  syncState: SyncPhase;
  error?: string | null;
  aliases?: string[];
  authMethod?: string;
  signature?: string;
  signatureHtml?: string;
  /** Where replies to mail from this account should go. Blank uses From. */
  replyTo?: string;
  color?: string | null;
  defaultBodyFormat?: BodyFormat;
  /** Desktop notifications for new mail in this account. */
  notifyNewMail?: boolean;
}

export interface AccountRemovalOutcome {
  cleanupPending: boolean;
  /** Removed mail stays on disk until Postal Snap next opens. */
  diskSpacePending?: boolean;
}

export interface AccountRemovalImpact {
  unsentMessages: number;
  unsyncedDrafts: number;
  queuedChanges: number;
}

export interface AccountInboxCount {
  accountId: string;
  unreadCount: number;
  totalCount: number;
}

export interface MailboxSummary {
  id: number;
  accountId: string;
  name: string;
  displayName: string;
  role: MailboxRole;
  unreadCount: number;
  totalCount: number;
  delimiter?: string | null;
  /** False when the server cannot store keyword flags, so colors fall back to Flagged. */
  allowsKeywords?: boolean;
}

/** Colored flag index: 0 red, 1 orange, 2 yellow, 3 green, 4 blue, 5 purple, 6 gray. */
export type FlagColor = 0 | 1 | 2 | 3 | 4 | 5 | 6;

export interface MessageSummary {
  id: number;
  accountId: string;
  mailboxId: number;
  uid: number;
  messageId?: string | null;
  subject: string;
  senderName: string;
  senderAddress: string;
  recipients: string;
  receivedAt: string;
  preview: string;
  isRead: boolean;
  isStarred: boolean;
  hasAttachments: boolean;
  size: number;
  threadRoot?: string | null;
  hasCalendar?: boolean;
  isAnswered?: boolean;
  isForwarded?: boolean;
  /** Later Inbox mail in this conversation is filed to Archive. */
  conversationMuted?: boolean;
  /** `high`, `low`, or empty for a normal message. */
  importance?: string;
  /** Local pin. Mail sync leaves it in place. */
  pinned?: boolean;
  /** The account address or an alias is in the To header. */
  toMe?: boolean;
  /** Server arrival time. Empty when the mailbox has not reported one. */
  arrivedAt?: string;
  /** Regular files. A picture in the letter stays out. */
  attachmentCount?: number;
  /** Color index 0 to 6. Only meaningful while isStarred is true. */
  flagColor?: number;
}

export interface MessageCursor {
  receivedAt: string;
  uid: number;
  sort?: "date" | "sender" | "subject" | "size";
  key?: string;
  pinned?: boolean;
}

export interface BulkOutcome {
  updated: number;
  queued: number;
  failed: number;
}

export interface RecipientSuggestion {
  address: string;
  name: string;
  useCount: number;
}

export interface MessagePage {
  items: MessageSummary[];
  nextCursor?: MessageCursor | null;
  hasMore: boolean;
}

export interface Attachment {
  id: string;
  filename: string;
  contentType: string;
  size: number;
  contentId?: string | null;
  inline: boolean;
}

export interface AttachmentPreview {
  filename: string;
  contentType: string;
  size: number;
  text?: string | null;
  imageDataUrl?: string | null;
  /** PDF page images as data URLs, in page order. */
  pages?: string[] | null;
  pageCount?: number | null;
  /** True when the document has more pages than were rendered. */
  pagesTruncated?: boolean;
}

/** A message opened from a file outside the mailbox. Paths never reach the webview. */
export interface OpenedMessage {
  token: string;
  message: MessageDetail;
}

export interface MessageDetail extends MessageSummary {
  to: string[];
  cc: string[];
  /** People who received a hidden copy. Empty when the message has none. */
  bcc?: string[];
  replyTo?: string | null;
  textBody: string;
  htmlBody?: string | null;
  remoteImagesBlocked: boolean;
  attachments: Attachment[];
  references?: string[];
  /** Attachment bodies are not stored yet; see downloadFullMessage. */
  bodyPartial?: boolean;
  /** Why the body is missing when it could not be downloaded. */
  bodyStatus?:
    "available" | "offline" | "signInNeeded" | "tooLarge" | "unreadable";
  /** Raw bounded header values; parsed later. */
  listUnsubscribe?: string | null;
  listUnsubscribePost?: string | null;
  /** Derived in Rust from the stored headers. */
  unsubscribe?: UnsubscribeOptions | null;
  /** List-Post address when the list allows posting. */
  listPost?: string | null;
  invite?: CalendarInvite | null;
  /** Mailbox that asked for a read receipt. */
  dispositionTo?: string;
  /** `sent`, `declined`, or empty when you have not chosen. */
  receiptChoice?: string;
}

export interface UnsubscribeOptions {
  oneClick: boolean;
  httpsUrl?: string | null;
  httpsHost?: string | null;
  mailto?: string | null;
}

export interface IcsTime {
  /** `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM:SS`, or the same with a trailing `Z`. */
  iso: string;
  allDay: boolean;
  utc: boolean;
  tzid?: string | null;
}

export interface CalendarInvite {
  method?: string | null;
  status?: string | null;
  summary?: string | null;
  start?: IcsTime | null;
  end?: IcsTime | null;
  location?: string | null;
  organizerName?: string | null;
  organizerEmail?: string | null;
}

export interface SourceHeader {
  name: string;
  value: string;
}

export interface MessageSource {
  headers: SourceHeader[];
  source: string;
  truncated: boolean;
  size: number;
}

export interface ComposeAttachment {
  token: string;
  filename: string;
  contentType?: string;
  inline: boolean;
  contentId?: string;
  size?: number;
}

export interface ArchiveSource {
  messageId: number;
  mailboxId: number;
}

export interface ComposeDraft {
  id?: string;
  accountId: string;
  from?: string;
  to: string[];
  cc: string[];
  bcc: string[];
  subject: string;
  htmlBody: string;
  textBody: string;
  attachments: ComposeAttachment[];
  inReplyTo?: string;
  references?: string[];
  sendAt?: string | null;
  bodyFormat?: BodyFormat;
  sourceMessageId?: number | null;
  sourceKind?: DraftSourceKind | null;
  includeSignature?: boolean;
  /** `high` marks the outgoing message important. Empty sends it as normal. */
  importance?: string;
  /** Ask recipients to tell you when they open this message. */
  requestReceipt?: boolean;
  /** Overrides the account Reply-To. An empty string sends no Reply-To header. */
  replyTo?: string;
}

export interface DraftSummary {
  id: string;
  accountId: string;
  recipients: string;
  subject: string;
  updatedAt: string;
  syncState: "localPending" | "synced" | "localOnly" | "conflict";
  syncDetail?: string | null;
  /** First line of the draft. Empty when the draft has no message yet. */
  preview?: string;
  /** Files attached to the draft. Pictures inside the letter are left out. */
  attachmentCount?: number;
  /** Saved From address. Empty when the draft uses the account address. */
  fromAddress?: string;
  /** Message this draft answers, forwards, or redirects. */
  sourceMessageId?: number | null;
  sourceKind?: DraftSourceKind | null;
}

export interface DraftSaveOutcome {
  id: string;
  syncState: DraftSummary["syncState"];
}

export interface OutboxSummary {
  id: string;
  accountId: string;
  recipients: string;
  subject: string;
  state:
    | "queued"
    | "sending"
    | "sent_copy_pending"
    | "archive_pending"
    | "needs_attention"
    | "scheduled";
  detail?: string | null;
  reasonCode?: string | null;
  createdAt: string;
  sendAt?: string | null;
  /** First line of the queued message. Empty when the message has no text yet. */
  preview?: string;
  /** Files on the queued message. Pictures inside the letter are left out. */
  attachmentCount?: number;
}

export interface SnoozedSummary {
  message: MessageSummary;
  snoozedUntil: string;
}

export interface FilterRule {
  id: string;
  accountId: string;
  name: string;
  field: "from" | "to" | "subject" | "domain";
  contains: string;
  action:
    "mark_read" | "move_archive" | "move_trash" | "move_junk" | "move_mailbox";
  targetMailbox?: string | null;
  enabled: boolean;
  /** `all` needs every condition; `any` needs one. Legacy rules read as `all`. */
  matchMode?: "all" | "any";
  conditions?: RuleCondition[];
  actions?: RuleAction[];
}

export interface RuleCondition {
  field: FilterRule["field"];
  value: string;
}

export interface RuleAction {
  kind:
    | "mark_read"
    | "move_archive"
    | "move_trash"
    | "move_junk"
    | "move_mailbox"
    | "flag"
    | "pin"
    | "notify";
  targetMailbox?: string | null;
  /** Required when kind is `flag`. */
  flagColor?: FlagColor | null;
}

export interface MboxExportResult {
  /** Absent when the save dialog was dismissed; nothing ran. */
  operationId?: string | null;
  exported: number;
  skipped: number;
  /** False means no archive was saved because it could not be complete. */
  committed: boolean;
}

export interface MboxImportResult {
  /** Absent when the open dialog was dismissed; nothing ran. */
  operationId?: string | null;
  /** APPEND commands with a confirmed successful server response. */
  confirmed: number;
  skipped: number;
  /** APPEND commands whose server outcome could not be confirmed. */
  uncertain: number;
  cancelled: boolean;
  partialFailure: boolean;
}

export interface MboxProgressEvent {
  operationId: string;
  done: number;
  total: number;
}

export interface NotificationOpenEvent {
  accountId: string;
  messageId: number;
}

export interface EmlOpenedEvent {
  token: string;
}

export interface FilterMatchPreview {
  matched: number;
  capped: boolean;
  subjects: string[];
}

export interface SendOutcome {
  id: string;
  state:
    | "queued"
    | "sent"
    | "sent_copy_pending"
    | "archive_pending"
    | "needs_attention"
    | "scheduled"
    | "sending"
    | "removed";
  detail?: string | null;
}

export interface SearchQuery {
  accountId: string;
  mailboxId?: number;
  text: string;
  allFolders: boolean;
  limit: number;
  /** Continue an all-folder server search after this mailbox. */
  resumeAfterMailboxId?: number;
}

export interface ServerSearchResult {
  messages: MessageSummary[];
  complete: boolean;
  partial?: boolean;
  resumeAfterMailboxId?: number | null;
}

export interface SyncState {
  accountId: string;
  phase: SyncPhase;
  detail?: string;
  lastSuccessAt?: string;
}

export interface AccountChangeEvent {
  accountId: string;
}

export interface MessageChangeEvent extends AccountChangeEvent {
  messageId?: number | null;
  kind: "flags" | "moved" | "synced";
}

/** Window drag-drop from Rust. Positions are CSS pixels; no paths. */
export interface ComposeDragEvent {
  phase: "over" | "drop" | "leave";
  x: number;
  y: number;
  count: number;
}

export interface DraftSyncEvent extends AccountChangeEvent {
  draftId?: string | null;
  syncState?: DraftSummary["syncState"] | "deletePending" | null;
}

export interface OutboxChangeEvent extends AccountChangeEvent {
  outboxId?: string | null;
  state?: SendOutcome["state"] | "removed" | null;
}

export interface CachePolicy {
  mode: "recent" | "full";
  days: number;
  maxBytes: number;
}

export interface SyncProgress {
  accountId: string;
  folder?: string | null;
  envelopesDone: number;
  envelopesTotal: number;
  bodiesDone: number;
  bodiesTotal: number;
  backfilling: boolean;
}

export type SettingsPatch = Partial<Omit<AppSettings, "cachePolicy">> & {
  cachePolicy?: Partial<CachePolicy>;
};

export type SetupStep = "welcome" | "appearance" | "comfort" | "account";

export type UpdateChannel = "auto" | "stable" | "beta";

export type UpdateCheckInterval =
  "startupAnd6h" | "startupAnd12h" | "startupAnd24h" | "startup" | "manual";

export interface LastFromAddress {
  accountId: string;
  address: string;
}

export interface PinnedMailbox {
  accountId: string;
  mailboxId: number;
}

/** List order and filter remembered for one folder. */
export interface MailboxView {
  accountId: string;
  mailboxId: number;
  sort: AppSettings["mailboxSort"];
  filter: AppSettings["mailboxFilter"];
}

export interface AppSettings {
  schemaVersion: 2;
  readingPane: ReadingPane;
  textScale: number;
  privateNotifications: boolean;
  theme: "system" | "light" | "dark";
  density: UiDensity;
  cachePolicy: CachePolicy;
  lastAccountId?: string | null;
  lastMailboxId?: number | null;
  folderPaneWidth: number;
  messagePaneWidth: number;
  readerPaneHeight: number;
  windowEffects: boolean;
  sidebarVisible: boolean;
  undoSendSeconds: number;
  blockAdvertisingAndTracking: boolean;
  blockReportedThreats: boolean;
  /** Senders whose pictures load when a message opens. Checks still apply. */
  /** Legacy allow-list retained for settings compatibility; the reader ignores it. */
  imageSenders: string[];
  groupThreads: boolean;
  /** Put this account's address on Bcc for a new message. */
  bccSelf: boolean;
  /** Keep the signature above a trailing reply or forward quote. */
  signatureAboveQuote: boolean;
  /** The Reply button and the R key write to everyone on the message. */
  replyToAll: boolean;
  /** The folder list shows Inbox, the open folder, and folders with unread mail. */
  unreadFoldersOnly: boolean;
  /** Which account Inboxes contribute to the operating-system unread badge. */
  badgeScope?: "activeInbox" | "allInboxes";
  /** Floating compose window size. Zero uses the default layout. */
  composerWidth: number;
  composerHeight: number;
  /** From address last chosen for each account. */
  lastFromAddresses: LastFromAddress[];
  /** Mailbox order kept for the next launch. */
  mailboxSort:
    | "date"
    | "dateOldest"
    | "sender"
    | "senderDesc"
    | "subject"
    | "subjectDesc"
    | "size"
    | "sizeAsc";
  /** Mailbox filter kept for the next launch. */
  mailboxFilter:
    | "all"
    | "unread"
    | "starred"
    | "attachments"
    | "pinned"
    | "toMe"
    | "invitations";
  /** List order and filter for folders that differ from the saved default. */
  mailboxViews: MailboxView[];
  /** Mailboxes kept at the top of each account's folder list. */
  pinnedMailboxes: PinnedMailbox[];
  /** Mailboxes left out of the folder list. */
  hiddenMailboxes: PinnedMailbox[];
  /** Nested folders kept closed. */
  collapsedMailboxes: PinnedMailbox[];
  /** Last folder chosen from Move to. */
  recentMoveMailboxId: number | null;
  /** List rows include the first line of each message. */
  showMessagePreviews: boolean;
  /** Play the system mail sound with a new-mail alert. */
  newMailSound: boolean;
  /** Local HH:MM when new-mail alerts go quiet. Blank stays off. */
  quietHoursStart: string;
  /** Local HH:MM when new-mail alerts resume. Blank stays off. */
  quietHoursEnd: string;
  /** When an opened message becomes read. */
  markRead: "open" | "after2s" | "manual";
  notifyNewMail: boolean;
  closeToTray: boolean;
  /** Download attachments with new mail so they open offline. */
  keepAttachmentsOffline?: boolean;
  updateCheckInterval: UpdateCheckInterval;
  updateChannel: UpdateChannel;
  setupCompleted: boolean;
  setupStep?: SetupStep | null;
}

export interface DistributionChannel {
  kind: "direct" | "macAppStore" | "microsoftStore" | "flatpak";
  updatesManagedBy: "postalSnap" | "store" | "githubDownload";
}

export interface LicenseCredit {
  id: string;
  title: string;
  body: string;
}

export interface LicensePackage {
  id: string;
  licenses: string;
  repository?: string | null;
  licenseText?: string | null;
  licenseTextStatus?: string | null;
}

export interface LicenseCredits {
  notices: LicenseCredit[];
  packages: LicensePackage[];
}

export interface OfflineOperationsDroppedEvent {
  accountId: string;
  count: number;
}

export type IpcErrorCode =
  | "accessDenied"
  | "notFound"
  | "limitExceeded"
  | "settingsNotFound"
  | "settingsTooLarge"
  | "settingsInvalid"
  | "settingsMigrationFailed"
  | "settingsReadFailed"
  | "settingsWriteFailed"
  | "authenticationFailed"
  | "certificateInvalid"
  | "pendingOperations"
  | "folderAttention"
  | "identityConfirmation"
  | "certificateFailed"
  | "connectionFailed"
  | "localStorageFailed"
  | "invalidInput"
  | "operationFailed";

export interface IpcErrorPayload {
  code: IpcErrorCode;
  message: string;
  retryable: boolean;
  stage?: "imap" | "smtp";
}

export interface CacheUsage {
  bytes: number;
  maxBytes: number;
  messageCount: number;
  attachmentLeftovers?: boolean;
}
export type RemoteImageResult =
  | {
      status: "loaded";
      dataUrl: string;
      byteCount: number;
      pixelCount: number;
    }
  | { status: "blocked" }
  | { status: "reportedThreat" };

export interface InlineImageResult {
  dataUrl: string;
  pixelCount: number;
}

export interface ExternalLinkCheck {
  url: string;
  hostname: string;
  reportedThreat: boolean;
}

export interface BridgeCertificate {
  reference: string;
  fingerprint: string;
  expiresAt: string;
}
export type FailedOfflineKind = "move" | "copy" | "flags" | "keyword" | "other";
export interface FailedOfflineOperation {
  id: number;
  kind: FailedOfflineKind;
  reviewToken: string;
}
export interface FailedOfflineOperationRef {
  id: number;
  reviewToken: string;
}
export interface FailedOfflineOperations {
  items: FailedOfflineOperation[];
  totalCount: number;
}
export interface ConnectionBlockers {
  queuedChanges: number;
  unsentMessages: number;
}
export interface FailedOfflineDismissal {
  dismissedCount: number;
  blockers: ConnectionBlockers;
}
export interface AccountConnection {
  imap: ServerConfig;
  smtp: ServerConfig;
  certificate?: BridgeCertificate | null;
  blockers?: ConnectionBlockers;
}
export interface FolderAssignment {
  role: "inbox" | "sent" | "drafts" | "archive" | "junk" | "trash";
  mailboxId: number | null;
  missing: boolean;
}
