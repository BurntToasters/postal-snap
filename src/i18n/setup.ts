// English source catalog namespace: setup section.
// Split from src/i18n.ts with zero text changes.
export const setup = {
  bridge: "Proton Bridge",
  bridgeDetail:
    "Experimental · Connect through Proton Mail Bridge on this computer",
  bridgeIntro:
    "Install and sign in to Proton Mail Bridge, then copy its email client settings below. Bridge must remain running. Use the Bridge password, not your Proton account password.",
  bridgePassword: "Bridge password",
  bridgePasswordHint:
    "Copy the username and Bridge password shown in Proton Mail Bridge. Your Proton account password will not work here.",
  bridgeCertificateHint:
    "Export the public TLS certificate from Bridge settings, then import and approve it here. Do not select its private key.",
  imapCertificateFailed: "Incoming IMAP certificate verification failed.",
  smtpCertificateFailed: "Outgoing SMTP certificate verification failed.",
  bridgeUnavailableHint:
    "Open Proton Mail Bridge and check its displayed ports and connection modes. Bridge must remain running.",
  title: "Add your email",
  intro: "Choose an account. Password stays in your computer’s secure vault.",
  progress: "Setup progress",
  stepCompleted: "completed",
  chooseAccount: "Choose account",
  signIn: "Sign in securely",
  recommended: "Recommended",
  gmail: "Gmail",
  icloud: "iCloud Mail",
  outlook: "Outlook",
  icloudRecommended: "iCloud Mail address and app-specific password",
  other: "Other email account",
  otherDetail: "Find secure settings or enter IMAP and SMTP yourself",
  supportedProviders:
    "Built-in presets for Gmail, Fastmail, Yahoo, AOL, Zoho, mailbox.org, GMX, WEB.DE, Posteo, Purelymail, and custom-domain hosts.",
  privacy: "No tracking. No Postal Snap cloud.",
  displayTitle: "Display",
  displayHint: "Updates right away. Change it anytime in Settings.",
  saveFailed: "Could not save that change, so it was undone. Try again.",
  openSettings: "Open Settings",
  connectIcloud: "Connect iCloud Mail",
  connectOther: "Connect another account",
  connectProvider: (name: string) => `Connect ${name}`,
  icloudIntro:
    "Sign in with your iCloud Mail address and an app-specific password.",
  discoverIntro:
    "Enter your email address. Postal Snap checks built-in providers, your domain’s mail records, and your domain’s own secure settings file.",
  findSettings: "Find settings",
  findingSettings: "Finding secure settings…",
  settingsFound: (name: string) =>
    `Secure settings found for ${name}. Review them below.`,
  settingsFoundCompact: (name: string) => `Secure settings found for ${name}.`,
  reviewServerSettings: "Review or edit server settings",
  settingsNotFound:
    "Postal Snap could not verify secure server settings. Enter them manually.",
  srvDiscoveryWarning: (domain: string) =>
    `DNS suggested these mail servers for ${domain}. Review both exact hostnames. If you approve, your password will be sent to these servers.`,
  srvApprovalLabel:
    "I approve sending my password to these incoming and outgoing servers.",
  srvApprovalRequired:
    "Review and approve both server hosts before connecting.",
  srvManualEntry: "Enter server settings manually",
  gmail2svHint:
    "Turn on 2-Step Verification on your Google Account, then create a 16-character App Password. Google Workspace accounts may need an administrator to allow App Passwords.",
  imapEnableHint:
    "Make sure IMAP access is enabled in your webmail settings before connecting.",
  icloudCustomDomainHint:
    "This custom domain uses iCloud+. For server username, enter your primary @icloud.com address (or its local part) — not your custom-domain address.",
  fastmailCustomDomainHint:
    "This custom domain uses Fastmail. For server username, enter your primary Fastmail login address if different from your alias.",
  gmailPlaceholder: "xxxx xxxx xxxx xxxx",
  standardPasswordPlaceholder: "Enter your password",
  serverCertificateHint:
    "Check that the server hostname is correct and not intercepted on your network.",
  authHintAppPassword: (name: string) =>
    `Create an app-specific password in your ${name} account, then paste it here. Your normal account password will not work.`,
  authHintAppPassword2fa: (name: string) =>
    `Check the username, server settings, and password. If two-factor authentication is on in ${name}, create and use an app-specific password.`,
  normalPasswordWarning:
    "Do not use your normal Apple Account password. iCloud Mail needs an app-specific password.",
  providerPasswordWarning: (name: string) =>
    `${name} needs an app-specific password when a mail app connects.`,
  unnamedProvider: "This provider",
  createAppPassword: "Create app-specific password",
  helpLinkDeclined: "Help page not opened.",
  helpLinkFailed:
    "Postal Snap could not open that help page. Open support.apple.com in your browser.",
  providerHelpLinkFailed:
    "Postal Snap could not open the provider’s app-password help page.",
  icloudEmailHint:
    "Use the iCloud Mail address (@icloud.com, @me.com, or @mac.com), even if your Apple ID is different.",
  appPasswordHint:
    "Apple shows this as 16 characters, often in four groups. Spaces are removed automatically.",
  providerAppPasswordHint: (name: string) =>
    `Create an app-specific password in your ${name} account, then paste it here.`,
  appPasswordPlaceholder: "xxxx-xxxx-xxxx-xxxx",
  icloudServers: "Postal Snap uses Apple’s iCloud mail servers.",
  yourName: "Your name",
  namePlaceholder: "Jane Smith",
  email: "Email address",
  icloudEmailPlaceholder: "jane@icloud.com",
  emailPlaceholder: "jane@example.com",
  appPassword: "App-specific password",
  emailPassword: "Email password",
  showPassword: "Show password",
  hidePassword: "Hide password",
  incoming: "Incoming IMAP",
  outgoing: "Outgoing SMTP",
  server: "Server",
  serverPlaceholder: "mail.example.com",
  port: "Port",
  security: "Security",
  tls: "TLS",
  username: "Username",
  usernamePlaceholder: "Usually your full email address",
  startTls: "STARTTLS required",
  connecting: "Connecting…",
  connect: "Connect securely",
  testing: "Testing secure incoming and outgoing connections…",
  connected: "Connected securely. Your mail is ready.",
  downloadMail: "Mail to keep downloaded",
  downloadRecent: "Recent mail",
  downloadRecentHelp: "Keep message bodies from the last 90 days, up to 1 GB.",
  downloadAll: "Download all mail",
  downloadAllHelp:
    "Keep every message body. Storage use can grow without a limit.",
  gettingMail: "Getting your mail…",
  gettingMailIntro:
    "Your account is connected. Postal Snap is downloading mail in the background.",
  mailDownloadProgress: "Mail download progress",
  openMailbox: "Open mailbox",
  authHintIcloud:
    "Create a new app-specific password at appleid.apple.com, then paste it here. Your regular Apple Account password will not work.",
  authHintManual:
    "Check the username, password, server names, ports, and TLS settings. Usernames are often the full email address.",
  connectionHint:
    "Check the server name, port, and that this computer can reach the internet.",
  imapConnectionFailed: "Incoming IMAP connection test failed.",
  smtpConnectionFailed: "Outgoing SMTP connection test failed.",
  imapSignInFailed: "Incoming IMAP sign-in failed.",
  smtpSignInFailed: "Outgoing SMTP sign-in failed.",
  imapConnectionHint:
    "Check the incoming server, port, TLS mode, username, and password.",
  smtpConnectionHint:
    "Check the outgoing server, port, TLS mode, username, and password.",
  icloudImapConnectionHint:
    "Check imap.mail.me.com, port 993, TLS, your iCloud Mail address, and app-specific password.",
  icloudSmtpConnectionHint:
    "Check smtp.mail.me.com, port 587, required STARTTLS, your full iCloud Mail address, and app-specific password.",
  bridgeImapConnectionHint:
    "Keep Bridge running. Check its displayed IMAP port, TLS mode, username, and Bridge password.",
  bridgeSmtpConnectionHint:
    "Keep Bridge running. Check its displayed SMTP port, TLS mode, username, and Bridge password.",
  welcomeTitle: "Welcome to Postal Snap",
  welcomeIntro:
    "A calm email app with no tracking and no cloud. First choose how Postal Snap looks and feels, then add your email.",
  welcomeComfort:
    "Normal is the default. Comfortable is larger and easier to read. You can change this later in Settings.",
  steps: "Setup steps",
  stepWelcome: "Welcome",
  stepAppearance: "Appearance",
  stepComfort: "Options",
  stepAccount: "Account",
  continue: "Continue",
  backToSetup: "Back to setup",
  appearanceTitle: "Choose how mail looks",
  appearanceIntro:
    "Pick Auto to follow your system, or lock Light or Dark. Pick Normal for most screens, Comfortable for larger controls, or Compact for a denser list. The whole window and the preview below update right away.",
  comfortTitle: "Choose your options",
  comfortIntro:
    "These stay in Settings too. Reported-threat checks stay on for safety and are changed only in Advanced.",
  accountTitle: "Add your email",
  accountIntro:
    "Add one account now. You can add more later. Password stays in your computer’s secure vault.",
  settingsRestored:
    "Damaged settings were restored to safe defaults. Review the choices below, then continue.",
  previewInbox: "Inbox preview",
  previewSubject: "Lunch on Friday?",
  previewSender: "Sam Rivera",
  previewLive:
    "Live preview. It follows your theme, spacing, text size, and reading pane.",
  previewFolders: "Mailboxes",
  previewReadingBottom: "Reading pane below",
  previewReadingHidden: "Message opens over the list",
  previewReadingRight: "Reading pane on the right",
  comfortLargeText:
    "Large text with Compact needs more room. Try the over-list reader below.",
} as const;
