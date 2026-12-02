import { useEffect, useMemo, useRef, useState, type FormEvent } from "react";
import {
  ArrowLeft,
  Check,
  ChevronRight,
  Cloud,
  ExternalLink,
  Eye,
  EyeOff,
  LoaderCircle,
  Server,
  ShieldCheck,
  TriangleAlert,
} from "lucide-react";
import { api } from "../api";
import { describeSetupError } from "../errors";
import { strings } from "../i18n";
import type {
  AccountSetupRequest,
  AccountSummary,
  MailSettingsDiscovery,
  ProviderKind,
  ServerConfig,
  SyncProgress,
} from "../types";
import { AppMark } from "./AppMark";
import {
  APPLE_APP_PASSWORD_GUIDE_URL,
  inspectAndOpenExternalLink,
} from "./externalLink";
import {
  defaultPort,
  emptyManualImap,
  emptyManualSmtp,
  isStandardPort,
  preparePassword,
  trimServer,
} from "./setup/request";
import { BridgeCertificateControl } from "./settings/bridgeCertificate";
import { ServerFields } from "./setup/serverFields";
import { SetupDisplaySection } from "./setup/displayOptions";

interface Props {
  onComplete: () => Promise<void>;
  onOpenSettings?: () => void;
  embedded?: boolean;
  onAccountSaved?: () => void;
}

function emailDomain(address: string) {
  const at = address.lastIndexOf("@");
  return at < 0
    ? ""
    : address
        .slice(at + 1)
        .trim()
        .toLowerCase();
}

function normalizedDomain(address: string) {
  return (
    address.includes("@") ? emailDomain(address) : address.trim().toLowerCase()
  ).replace(/\.$/, "");
}

function serverPairKey(domain: string, imap: ServerConfig, smtp: ServerConfig) {
  const endpoint = (server: ServerConfig) => [
    server.host.trim().replace(/\.$/, "").toLowerCase(),
    server.port,
    server.tlsMode,
  ];
  return JSON.stringify([
    normalizedDomain(domain),
    endpoint(imap),
    endpoint(smtp),
  ]);
}

function serverSummary(server: ServerConfig) {
  const security =
    server.tlsMode === "tls" ? strings.setup.tls : strings.setup.startTls;
  return `${server.host} · ${server.port} · ${security}`;
}

function emailLocalPart(address: string) {
  const at = address.indexOf("@");
  return at < 0 ? address.trim() : address.slice(0, at).trim();
}

function setupHintText(key: string | null | undefined): string | undefined {
  switch (key) {
    case "gmail2sv":
      return strings.setup.gmail2svHint;
    case "imapEnable":
      return strings.setup.imapEnableHint;
    case "icloudCustomDomain":
      return strings.setup.icloudCustomDomainHint;
    case "fastmailCustomDomain":
      return strings.setup.fastmailCustomDomainHint;
    default:
      return undefined;
  }
}

const iCloudImapSummary = {
  host: "imap.mail.me.com",
  port: 993,
  security: strings.setup.tls,
};

const iCloudSmtpSummary = {
  host: "smtp.mail.me.com",
  port: 587,
  security: strings.setup.startTls,
};

export function SetupWizard({
  onComplete,
  onOpenSettings,
  embedded,
  onAccountSaved,
}: Props) {
  const [provider, setProvider] = useState<ProviderKind>();
  const [displayName, setDisplayName] = useState("");
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [certificateReference, setCertificateReference] = useState<string>();
  const [showPassword, setShowPassword] = useState(false);
  const [imap, setImap] = useState(emptyManualImap);
  const [smtp, setSmtp] = useState(emptyManualSmtp);
  const [discovery, setDiscovery] = useState<MailSettingsDiscovery>();
  // Domain associated with the current discovery result.
  const [discoveredDomain, setDiscoveredDomain] = useState<string>();
  const [approvedSrvEndpointKey, setApprovedSrvEndpointKey] =
    useState<string>();
  const [discovering, setDiscovering] = useState(false);
  const [serversExpanded, setServersExpanded] = useState(false);
  const emailRef = useRef(email);
  const discoverySeqRef = useRef(0);
  const [cacheMode, setCacheMode] = useState<"recent" | "full">("recent");
  const [savedAccount, setSavedAccount] = useState<AccountSummary>();
  const [syncProgress, setSyncProgress] = useState<SyncProgress>();
  const [openingMailbox, setOpeningMailbox] = useState(false);
  const [testing, setTesting] = useState(false);
  const wizardRef = useRef<HTMLDivElement>(null);
  const previousProviderRef = useRef(provider);
  const [status, setStatus] = useState<{
    kind: "working" | "success" | "error";
    text: string;
    hint?: string;
    showAppPasswordLink?: boolean;
    appPasswordUrl?: string;
  }>();
  const [helpLinkNotice, setHelpLinkNotice] = useState<string>();

  const normalizedEmail = useMemo(() => {
    const trimmed = email.trim();
    if (provider === "icloud" && trimmed && !trimmed.includes("@")) {
      return `${trimmed}@icloud.com`;
    }
    return trimmed;
  }, [email, provider]);

  const srvDiscovery =
    discovery?.status === "found" && discovery.source === "srv"
      ? discovery
      : undefined;
  const srvExpectedEndpointKey = srvDiscovery
    ? serverPairKey(
        discoveredDomain ?? normalizedEmail,
        srvDiscovery.imap,
        srvDiscovery.smtp,
      )
    : undefined;
  const srvCurrentEndpointKey = srvDiscovery
    ? serverPairKey(normalizedEmail, imap, smtp)
    : undefined;
  const srvApprovalCurrent = Boolean(
    srvExpectedEndpointKey &&
    srvExpectedEndpointKey === srvCurrentEndpointKey &&
    approvedSrvEndpointKey === srvExpectedEndpointKey &&
    normalizedDomain(normalizedEmail) ===
      normalizedDomain(discoveredDomain ?? ""),
  );

  const request = useMemo<AccountSetupRequest>(() => {
    const foundProvider = discovery?.status === "found" ? discovery : undefined;
    const accountProvider = foundProvider
      ? foundProvider.accountProvider
      : (provider ?? "icloud");
    return {
      provider: accountProvider,
      ...(foundProvider?.providerId
        ? { providerId: foundProvider.providerId }
        : {}),
      certificateReference:
        accountProvider === "protonBridge" ? certificateReference : undefined,
      displayName: displayName.trim(),
      email: normalizedEmail,
      password: preparePassword(provider ?? "icloud", password, {
        providerId: foundProvider?.providerId,
        passwordFormat: foundProvider?.passwordFormat,
      }),
      imap: accountProvider !== "icloud" ? trimServer(imap) : undefined,
      smtp: accountProvider !== "icloud" ? trimServer(smtp) : undefined,
      cachePolicy: {
        mode: cacheMode,
        days: 90,
        maxBytes: cacheMode === "full" ? 0 : 1_073_741_824,
      },
    };
  }, [
    cacheMode,
    certificateReference,
    discovery,
    displayName,
    imap,
    normalizedEmail,
    password,
    provider,
    smtp,
  ]);

  useEffect(() => {
    emailRef.current = email;
  }, [email]);

  useEffect(() => {
    if (!savedAccount) return;
    let disposed = false;
    let unlisten: () => void = () => undefined;
    void api
      .getSyncProgress(savedAccount.id)
      .then((progress) => {
        if (!disposed) setSyncProgress(progress);
      })
      .catch(() => undefined);
    void api
      .onSyncProgress((progress) => {
        if (!disposed && progress.accountId === savedAccount.id)
          setSyncProgress(progress);
      })
      .then((stop) => {
        if (disposed) stop();
        else unlisten = stop;
      });
    return () => {
      disposed = true;
      unlisten();
    };
  }, [savedAccount]);

  useEffect(() => {
    const wizard = wizardRef.current;
    if (!wizard) return;
    const host = wizard.closest<HTMLElement>(".setup-host");
    if (host) host.scrollTop = 0;
    if (previousProviderRef.current !== provider) {
      wizard
        .querySelector<HTMLElement>("#setup-title, #setup-form-title")
        ?.focus({ preventScroll: true });
    }
    previousProviderRef.current = provider;
  }, [provider]);

  function forgetDiscoveredServers(username: string) {
    setDiscovery(undefined);
    setApprovedSrvEndpointKey(undefined);
    setServersExpanded(false);
    if (discoveredDomain === undefined) return;
    setDiscoveredDomain(undefined);
    setImap(emptyManualImap(username));
    setSmtp(emptyManualSmtp(username));
  }

  function chooseProvider(next: ProviderKind) {
    discoverySeqRef.current++;
    setDiscovering(false);
    const username = email.trim();
    setProvider(next);
    setCertificateReference(undefined);
    setPassword("");
    setShowPassword(false);
    setStatus(undefined);
    setHelpLinkNotice(undefined);
    setDiscovery(undefined);
    setDiscoveredDomain(undefined);
    setApprovedSrvEndpointKey(undefined);
    setServersExpanded(false);
    if (next === "protonBridge") {
      setImap({ host: "127.0.0.1", port: 1143, tlsMode: "startTls", username });
      setSmtp({ host: "127.0.0.1", port: 1025, tlsMode: "startTls", username });
    } else {
      setImap(emptyManualImap(username));
      setSmtp(emptyManualSmtp(username));
    }
  }

  function returnToProviderPicker() {
    discoverySeqRef.current++;
    setDiscovering(false);
    setProvider(undefined);
    setCertificateReference(undefined);
    setDiscovery(undefined);
    setDiscoveredDomain(undefined);
    setApprovedSrvEndpointKey(undefined);
    setServersExpanded(false);
    setImap(emptyManualImap(""));
    setSmtp(emptyManualSmtp(""));
    setPassword("");
    setShowPassword(false);
    setStatus(undefined);
    setHelpLinkNotice(undefined);
  }

  async function discoverSettings() {
    const query = email.trim();
    if (!query || !query.includes("@")) return false;
    const seq = ++discoverySeqRef.current;
    setDiscovering(true);
    setStatus(undefined);
    setDiscovery(undefined);
    setApprovedSrvEndpointKey(undefined);
    try {
      if (/@(proton\.me|protonmail\.com|protonmail\.ch|pm\.me)$/i.test(query)) {
        chooseProvider("protonBridge");
        return false;
      }
      const found = await api.discoverMailSettings(query);
      if (!found) return false;
      if (seq !== discoverySeqRef.current || emailRef.current.trim() !== query)
        return false;
      setDiscovery(found);
      if (found.status === "found") {
        setDiscoveredDomain(emailDomain(query));
        if (found.source === "srv") {
          if (discoveredDomain !== undefined) {
            setImap(emptyManualImap(query));
            setSmtp(emptyManualSmtp(query));
          }
          setServersExpanded(false);
          return true;
        }
        setImap(found.imap);
        setSmtp(found.smtp);
        const expandForCustomDomain =
          found.setupHintKey === "icloudCustomDomain" ||
          found.setupHintKey === "fastmailCustomDomain";
        setServersExpanded(expandForCustomDomain);
        return true;
      }
      setDiscoveredDomain(undefined);
      setServersExpanded(false);
      setImap(emptyManualImap(query));
      setSmtp(emptyManualSmtp(query));
      return false;
    } catch (cause) {
      if (seq !== discoverySeqRef.current || emailRef.current.trim() !== query)
        return false;
      const described = describeSetupError(cause, "manual");
      setStatus({
        kind: "error",
        text: described.text,
        hint: described.hint,
      });
      return false;
    } finally {
      if (seq === discoverySeqRef.current) setDiscovering(false);
    }
  }

  function updateEmail(value: string) {
    const previous = email.trim();
    const prevLocal = emailLocalPart(previous);
    setEmail(value);
    if (provider !== "manual" && provider !== "protonBridge") return;
    const next = value.trim();
    const nextLocal = emailLocalPart(next);
    if (
      discoveredDomain !== undefined &&
      emailDomain(next) !== discoveredDomain
    ) {
      forgetDiscoveredServers(next);
      return;
    }
    const syncUsername = (username: string) => {
      if (!username || username === previous) return next;
      if (prevLocal && username === prevLocal) return nextLocal;
      return username;
    };
    setImap((server) => ({
      ...server,
      username: syncUsername(server.username),
    }));
    setSmtp((server) => ({
      ...server,
      username: syncUsername(server.username),
    }));
  }

  function updateServer(kind: "imap" | "smtp", patch: Partial<ServerConfig>) {
    const apply = (server: ServerConfig) => {
      const next = { ...server, ...patch };
      if (
        patch.tlsMode &&
        patch.tlsMode !== server.tlsMode &&
        provider !== "protonBridge" &&
        isStandardPort(kind, server.port)
      ) {
        next.port = defaultPort(kind, patch.tlsMode);
      }
      return next;
    };
    if (srvDiscovery) setApprovedSrvEndpointKey(undefined);
    if (kind === "imap") setImap(apply);
    else setSmtp(apply);
  }

  function chooseSrvDiscovery(approve: boolean) {
    if (!srvDiscovery) return;
    if (!approve) {
      setApprovedSrvEndpointKey(undefined);
      return;
    }
    const domain = normalizedDomain(normalizedEmail);
    setImap(srvDiscovery.imap);
    setSmtp(srvDiscovery.smtp);
    setApprovedSrvEndpointKey(
      serverPairKey(domain, srvDiscovery.imap, srvDiscovery.smtp),
    );
    setServersExpanded(true);
  }

  function enterManualServerSettings() {
    const domain = normalizedDomain(normalizedEmail);
    const selectedSrvPair =
      srvDiscovery &&
      serverPairKey(domain, imap, smtp) ===
        serverPairKey(domain, srvDiscovery.imap, srvDiscovery.smtp);
    setDiscovery({ status: "notFound", domain });
    setDiscoveredDomain(undefined);
    setApprovedSrvEndpointKey(undefined);
    setServersExpanded(false);
    if (selectedSrvPair) {
      const username = normalizedEmail.trim();
      setImap(emptyManualImap(username));
      setSmtp(emptyManualSmtp(username));
    }
  }

  async function submit(event: FormEvent) {
    event.preventDefault();
    if (!provider || testing) return;
    if (srvDiscovery && !srvApprovalCurrent) {
      setStatus({ kind: "error", text: strings.setup.srvApprovalRequired });
      return;
    }
    if (
      provider === "manual" &&
      !imap.host.trim() &&
      normalizedEmail.includes("@") &&
      discovery?.status !== "notFound"
    ) {
      await discoverSettings();
      return;
    }
    if (
      discovery?.status === "found" &&
      emailDomain(normalizedEmail) !== discoveredDomain
    ) {
      forgetDiscoveredServers(normalizedEmail);
      return;
    }
    setTesting(true);
    setStatus({
      kind: "working",
      text: strings.setup.testing,
    });
    const foundProvider = discovery?.status === "found" ? discovery : undefined;
    try {
      const account = await api.addAccount(request);
      setStatus({ kind: "success", text: strings.setup.connected });
      setPassword("");
      setSavedAccount(account);
      onAccountSaved?.();
    } catch (cause) {
      const described = describeSetupError(cause, provider, {
        providerId: foundProvider?.providerId,
        providerName: foundProvider?.providerName,
        appPasswordPolicy: foundProvider?.appPasswordPolicy,
        appPasswordUrl: foundProvider?.appPasswordUrl,
      });
      setStatus({
        kind: "error",
        text: described.text,
        hint: described.hint,
        showAppPasswordLink: described.showAppPasswordLink,
        appPasswordUrl: described.appPasswordUrl,
      });
    } finally {
      setTesting(false);
    }
  }

  async function openHelpLink() {
    setHelpLinkNotice(undefined);
    const url =
      status?.appPasswordUrl ??
      (discovery?.status === "found" && discovery.appPasswordUrl
        ? discovery.appPasswordUrl
        : APPLE_APP_PASSWORD_GUIDE_URL);
    const outcome = await inspectAndOpenExternalLink(url);
    if (outcome === "failed")
      setHelpLinkNotice(
        provider === "icloud"
          ? strings.setup.helpLinkFailed
          : strings.setup.providerHelpLinkFailed,
      );
    else if (outcome === "declined")
      setHelpLinkNotice(strings.setup.helpLinkDeclined);
  }

  if (savedAccount) {
    const total = Math.max(
      1,
      syncProgress?.envelopesTotal ?? syncProgress?.bodiesTotal ?? 1,
    );
    const done = Math.min(
      total,
      syncProgress?.envelopesTotal
        ? syncProgress.envelopesDone
        : (syncProgress?.bodiesDone ?? 0),
    );
    return (
      <div
        className={embedded ? "setup-wizard-embedded" : "setup-page"}
        ref={wizardRef}
      >
        <section
          className={`setup-card first-sync${embedded ? " first-sync-embedded" : ""}`}
          aria-labelledby="first-sync-title"
        >
          {!embedded ? <AppMark className="setup-mark" /> : null}
          <LoaderCircle className="first-sync-spinner" aria-hidden="true" />
          <h2 id="first-sync-title" tabIndex={-1}>
            {strings.setup.gettingMail}
          </h2>
          <p className="setup-intro">{strings.setup.gettingMailIntro}</p>
          <progress
            aria-label={strings.setup.mailDownloadProgress}
            value={done}
            max={total}
          />
          <button
            type="button"
            className="primary-button full-button"
            disabled={openingMailbox}
            onClick={() => {
              setOpeningMailbox(true);
              void onComplete().catch(() => setOpeningMailbox(false));
            }}
          >
            {strings.setup.openMailbox}
          </button>
        </section>
      </div>
    );
  }

  if (!provider) {
    return (
      <div
        className={embedded ? "setup-wizard-embedded" : "setup-page"}
        ref={wizardRef}
      >
        <section
          className={`setup-card provider-picker${
            embedded ? " provider-picker-embedded" : ""
          }`}
          aria-labelledby="setup-title"
        >
          {!embedded ? (
            <>
              <header className="setup-brand" data-tauri-drag-region="deep">
                <AppMark className="setup-mark" />
                <span>
                  <p>{strings.appName}</p>
                  <h1 id="setup-title" tabIndex={-1}>
                    {strings.setup.title}
                  </h1>
                </span>
              </header>
              <p className="setup-intro">{strings.setup.intro}</p>
              <div
                className="setup-progress"
                role="list"
                aria-label={strings.setup.progress}
              >
                <span
                  className="setup-progress-step active"
                  role="listitem"
                  aria-current="step"
                >
                  <span>1</span>
                  <small>{strings.setup.chooseAccount}</small>
                </span>
                <i aria-hidden="true" />
                <span className="setup-progress-step" role="listitem">
                  <span>2</span>
                  <small>{strings.setup.signIn}</small>
                </span>
              </div>
            </>
          ) : (
            <h2
              id="setup-title"
              className="provider-picker-title"
              tabIndex={-1}
            >
              {strings.setup.chooseAccount}
            </h2>
          )}
          <div className="provider-list">
            <button
              type="button"
              className="provider-button"
              onClick={() => chooseProvider("protonBridge")}
            >
              <span className="provider-symbol" aria-hidden="true">
                <ShieldCheck aria-hidden="true" />
              </span>
              <span className="provider-copy">
                <strong>{strings.setup.bridge}</strong>
                <small>{strings.setup.bridgeDetail}</small>
              </span>
              <span className="provider-arrow" aria-hidden="true">
                <ChevronRight aria-hidden="true" />
              </span>
            </button>
            <button
              type="button"
              className="provider-button provider-primary"
              onClick={() => chooseProvider("icloud")}
            >
              <span className="provider-symbol" aria-hidden="true">
                <Cloud aria-hidden="true" />
              </span>
              <span className="provider-copy">
                <span className="provider-title">
                  <strong>{strings.setup.icloud}</strong>
                  <small className="provider-badge">
                    {strings.setup.recommended}
                  </small>
                </span>
                <small>{strings.setup.icloudRecommended}</small>
              </span>
              <span className="provider-arrow" aria-hidden="true">
                <ChevronRight aria-hidden="true" />
              </span>
            </button>
            <button
              type="button"
              className="provider-button"
              onClick={() => chooseProvider("manual")}
            >
              <span className="provider-symbol" aria-hidden="true">
                <Server aria-hidden="true" />
              </span>
              <span className="provider-copy">
                <strong>{strings.setup.other}</strong>
                <small>{strings.setup.otherDetail}</small>
                <small>{strings.setup.supportedProviders}</small>
              </span>
              <span className="provider-arrow" aria-hidden="true">
                <ChevronRight aria-hidden="true" />
              </span>
            </button>
          </div>
          {!embedded ? <SetupDisplaySection /> : null}
          <div className="privacy-note">
            <ShieldCheck aria-hidden="true" />
            <span>{strings.setup.privacy}</span>
          </div>
          {onOpenSettings ? (
            <button
              type="button"
              className="secondary-button full-button setup-settings-button"
              onClick={onOpenSettings}
            >
              {strings.setup.openSettings}
            </button>
          ) : null}
        </section>
      </div>
    );
  }

  const FormTitle = embedded ? "h2" : "h1";
  const foundProvider = discovery?.status === "found" ? discovery : undefined;
  const requiresAppPassword =
    provider === "icloud" ||
    Boolean(
      foundProvider?.appPasswordUrl &&
      foundProvider.appPasswordPolicy !== "none",
    );
  const setupHint = setupHintText(foundProvider?.setupHintKey);
  const passwordPlaceholder =
    provider === "icloud" || foundProvider?.passwordFormat === "appleHyphenated"
      ? strings.setup.appPasswordPlaceholder
      : foundProvider?.passwordFormat === "groupedSpaces"
        ? strings.setup.gmailPlaceholder
        : undefined;

  if (provider === "manual" && discovery?.status === "unsupported") {
    return (
      <div
        className={embedded ? "setup-wizard-embedded" : "setup-page"}
        ref={wizardRef}
      >
        <form
          className={`setup-card account-form${
            embedded ? " account-form-embedded" : ""
          }`}
          onSubmit={(event) => {
            event.preventDefault();
            void discoverSettings();
          }}
          aria-labelledby="setup-form-title"
        >
          <header className="setup-form-header" data-tauri-drag-region="deep">
            <button
              className="back-button"
              type="button"
              onClick={returnToProviderPicker}
            >
              <ArrowLeft aria-hidden="true" /> {strings.common.back}
            </button>
          </header>
          <div>
            <FormTitle id="setup-form-title" tabIndex={-1}>
              {strings.setup.connectOther}
            </FormTitle>
            <p className="setup-intro">{strings.setup.discoverIntro}</p>
          </div>
          <label>
            {strings.setup.email}
            <input
              required
              type="email"
              autoComplete="email"
              value={email}
              onChange={(event) => setEmail(event.target.value)}
              placeholder={strings.setup.emailPlaceholder}
            />
          </label>
          {discovery?.status === "unsupported" ? (
            <div className="connection-status error" role="alert">
              <TriangleAlert aria-hidden="true" />
              <span>
                <strong>{discovery.providerName}</strong>
                <small>{discovery.message}</small>
              </span>
            </div>
          ) : null}
          {status?.kind === "error" ? (
            <div className="connection-status error" role="alert">
              <TriangleAlert aria-hidden="true" />
              <span>
                {status.text}
                {status.hint ? <small>{status.hint}</small> : null}
              </span>
            </div>
          ) : null}
          <button
            className="primary-button full-button"
            type="submit"
            disabled={discovering}
          >
            {discovering
              ? strings.setup.findingSettings
              : strings.setup.findSettings}
          </button>
        </form>
      </div>
    );
  }

  return (
    <div
      className={embedded ? "setup-wizard-embedded" : "setup-page"}
      ref={wizardRef}
    >
      <form
        className={`setup-card account-form${
          embedded ? " account-form-embedded" : ""
        }`}
        onSubmit={submit}
        aria-labelledby="setup-form-title"
      >
        <header className="setup-form-header" data-tauri-drag-region="deep">
          <button
            className="back-button"
            type="button"
            onClick={returnToProviderPicker}
          >
            <ArrowLeft aria-hidden="true" /> {strings.common.back}
          </button>
          {onOpenSettings ? (
            <button
              type="button"
              className="secondary-button setup-settings-button"
              onClick={onOpenSettings}
            >
              {strings.setup.openSettings}
            </button>
          ) : null}
          {!embedded ? (
            <div
              className="setup-progress compact"
              role="list"
              aria-label={strings.setup.progress}
            >
              <span className="setup-progress-step done" role="listitem">
                <span>
                  <Check aria-hidden="true" />
                </span>
              </span>
              <i aria-hidden="true" />
              <span
                className="setup-progress-step active"
                role="listitem"
                aria-current="step"
              >
                <span>2</span>
              </span>
            </div>
          ) : null}
        </header>
        <div>
          <FormTitle id="setup-form-title" tabIndex={-1}>
            {provider === "icloud"
              ? strings.setup.connectIcloud
              : provider === "protonBridge"
                ? strings.setup.bridge
                : foundProvider
                  ? strings.setup.connectProvider(foundProvider.providerName)
                  : strings.setup.connectOther}
          </FormTitle>
          <p className="setup-intro">
            {provider === "icloud"
              ? strings.setup.icloudIntro
              : provider === "protonBridge"
                ? strings.setup.bridgeIntro
                : foundProvider
                  ? strings.setup.settingsFound(foundProvider.providerName)
                  : discovery?.status === "notFound"
                    ? strings.setup.settingsNotFound
                    : strings.setup.discoverIntro}
          </p>
        </div>
        {requiresAppPassword ? (
          <div className="setup-help">
            <span>
              {provider === "icloud"
                ? strings.setup.normalPasswordWarning
                : strings.setup.providerPasswordWarning(
                    foundProvider?.providerName ??
                      strings.setup.unnamedProvider,
                  )}
            </span>
            <button
              type="button"
              className="text-button"
              onClick={() => void openHelpLink()}
            >
              {strings.setup.createAppPassword}{" "}
              <ExternalLink aria-hidden="true" />
            </button>
          </div>
        ) : null}
        {setupHint ? (
          <p className="setup-field-hint" role="note">
            {setupHint}
          </p>
        ) : null}
        {srvDiscovery ? (
          <div className="server-summary srv-discovery-summary">
            <p>
              {strings.setup.srvDiscoveryWarning(
                normalizedDomain(normalizedEmail),
              )}
            </p>
            <dl>
              <div>
                <dt>{strings.setup.incoming}</dt>
                <dd>{serverSummary(srvDiscovery.imap)}</dd>
              </div>
              <div>
                <dt>{strings.setup.outgoing}</dt>
                <dd>{serverSummary(srvDiscovery.smtp)}</dd>
              </div>
            </dl>
            <label className="srv-approval-label">
              <input
                type="checkbox"
                checked={srvApprovalCurrent}
                onChange={(event) => chooseSrvDiscovery(event.target.checked)}
              />
              <span>{strings.setup.srvApprovalLabel}</span>
            </label>
            <button
              className="text-button srv-manual-entry"
              type="button"
              onClick={enterManualServerSettings}
            >
              {strings.setup.srvManualEntry}
            </button>
          </div>
        ) : null}
        <div className="form-grid two-columns">
          <label>
            {strings.setup.yourName}
            <input
              required
              autoComplete="name"
              value={displayName}
              onChange={(event) => setDisplayName(event.target.value)}
              placeholder={strings.setup.namePlaceholder}
            />
          </label>
          <label>
            {strings.setup.email}
            <input
              required
              type="text"
              inputMode="email"
              autoComplete="email"
              value={email}
              aria-describedby={
                provider === "icloud" ? "setup-email-hint" : undefined
              }
              onChange={(event) => updateEmail(event.target.value)}
              onBlur={() => {
                if (
                  provider === "icloud" &&
                  email.trim() &&
                  !email.includes("@")
                ) {
                  setEmail(`${email.trim()}@icloud.com`);
                } else if (
                  provider === "manual" &&
                  email.trim().includes("@") &&
                  discoveredDomain !== emailDomain(email.trim()) &&
                  !discovering
                ) {
                  void discoverSettings();
                }
              }}
              placeholder={
                provider === "icloud"
                  ? strings.setup.icloudEmailPlaceholder
                  : strings.setup.emailPlaceholder
              }
            />
          </label>
        </div>
        {provider === "manual" ? (
          <button
            type="button"
            className="secondary-button setup-discover-button"
            disabled={discovering || !email.trim()}
            onClick={() => void discoverSettings()}
          >
            {discovering
              ? strings.setup.findingSettings
              : strings.setup.findSettings}
          </button>
        ) : null}
        {provider === "icloud" ? (
          <p className="setup-field-hint" id="setup-email-hint">
            {strings.setup.icloudEmailHint}
          </p>
        ) : null}
        <div className="field-label">
          <label htmlFor="setup-password">
            {provider === "protonBridge"
              ? strings.setup.bridgePassword
              : requiresAppPassword
                ? strings.setup.appPassword
                : strings.setup.emailPassword}
          </label>
          <span className="password-field">
            <input
              id="setup-password"
              required
              type={showPassword ? "text" : "password"}
              autoComplete="new-password"
              spellCheck={false}
              value={password}
              aria-describedby={
                requiresAppPassword ? "setup-password-hint" : undefined
              }
              onChange={(event) => setPassword(event.target.value)}
              placeholder={passwordPlaceholder}
            />
            <button
              type="button"
              onClick={() => setShowPassword((value) => !value)}
              aria-label={
                showPassword
                  ? strings.setup.hidePassword
                  : strings.setup.showPassword
              }
            >
              {showPassword ? (
                <EyeOff aria-hidden="true" />
              ) : (
                <Eye aria-hidden="true" />
              )}
            </button>
          </span>
        </div>
        {requiresAppPassword ? (
          <p className="setup-field-hint" id="setup-password-hint">
            {provider === "icloud"
              ? strings.setup.appPasswordHint
              : strings.setup.providerAppPasswordHint(
                  foundProvider?.providerName ?? "provider",
                )}
          </p>
        ) : null}
        {provider === "icloud" ||
        foundProvider?.accountProvider === "icloud" ? (
          <div
            className="server-summary"
            aria-label={strings.setup.icloudServers}
          >
            <p>{strings.setup.icloudServers}</p>
            <dl>
              <div>
                <dt>{strings.setup.incoming}</dt>
                <dd>
                  {`${iCloudImapSummary.host} · ${iCloudImapSummary.port} · ${iCloudImapSummary.security}`}
                </dd>
              </div>
              <div>
                <dt>{strings.setup.outgoing}</dt>
                <dd>
                  {`${iCloudSmtpSummary.host} · ${iCloudSmtpSummary.port} · ${iCloudSmtpSummary.security}`}
                </dd>
              </div>
            </dl>
          </div>
        ) : foundProvider ? (
          <details
            className="server-settings-details"
            open={serversExpanded}
            onToggle={(event) =>
              setServersExpanded(
                (event.currentTarget as HTMLDetailsElement).open,
              )
            }
          >
            <summary>{strings.setup.reviewServerSettings}</summary>
            <div className="server-settings">
              <ServerFields
                title={strings.setup.incoming}
                value={imap}
                onChange={(patch) => updateServer("imap", patch)}
              />
              <ServerFields
                title={strings.setup.outgoing}
                value={smtp}
                onChange={(patch) => updateServer("smtp", patch)}
              />
            </div>
          </details>
        ) : (
          <div className="server-settings">
            <ServerFields
              title={strings.setup.incoming}
              value={imap}
              onChange={(patch) => updateServer("imap", patch)}
            />
            <ServerFields
              title={strings.setup.outgoing}
              value={smtp}
              onChange={(patch) => updateServer("smtp", patch)}
            />
          </div>
        )}
        {provider === "protonBridge" ? (
          <BridgeCertificateControl onApproved={setCertificateReference} />
        ) : null}
        <fieldset className="download-choice">
          <legend>{strings.setup.downloadMail}</legend>
          <label>
            <input
              type="radio"
              name="setup-cache-mode"
              value="recent"
              checked={cacheMode === "recent"}
              onChange={() => setCacheMode("recent")}
            />
            <span>
              <strong>{strings.setup.downloadRecent}</strong>
              <small>{strings.setup.downloadRecentHelp}</small>
            </span>
          </label>
          <label>
            <input
              type="radio"
              name="setup-cache-mode"
              value="full"
              checked={cacheMode === "full"}
              onChange={() => setCacheMode("full")}
              aria-label={strings.setup.downloadAll}
            />
            <span>
              <strong>{strings.setup.downloadAll}</strong>
              <small>{strings.setup.downloadAllHelp}</small>
            </span>
          </label>
        </fieldset>
        {status ? (
          <div
            className={`connection-status ${status.kind}`}
            role={status.kind === "error" ? "alert" : "status"}
            aria-live={status.kind === "error" ? "assertive" : "polite"}
          >
            {status.kind === "error" ? (
              <TriangleAlert aria-hidden="true" />
            ) : status.kind === "success" ? (
              <Check aria-hidden="true" />
            ) : (
              <ShieldCheck aria-hidden="true" />
            )}
            <span>
              {status.text}
              {status.hint ? <small>{status.hint}</small> : null}
              {status.showAppPasswordLink ? (
                <button
                  type="button"
                  className="text-button"
                  onClick={() => void openHelpLink()}
                >
                  {strings.setup.createAppPassword}{" "}
                  <ExternalLink aria-hidden="true" />
                </button>
              ) : null}
            </span>
          </div>
        ) : null}
        {helpLinkNotice ? (
          <p className="setup-field-hint" role="status">
            {helpLinkNotice}
          </p>
        ) : null}
        <button
          className="primary-button full-button"
          type="submit"
          disabled={testing || Boolean(srvDiscovery && !srvApprovalCurrent)}
        >
          {testing ? strings.setup.connecting : strings.setup.connect}
        </button>
      </form>
    </div>
  );
}
