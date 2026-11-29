import type { Page } from "@playwright/test";
import type { MockShared, MockState } from "./context";

// Remote-image fetching, external-link inspection/opening, inline images,
// and native dialogs. The init script below is stringified into the page,
// so keep it self-contained: type-only imports, locals, and browser globals
// only.
export async function registerMockRemoteSecurity(page: Page): Promise<void> {
  await page.addInitScript(() => {
    Object.defineProperty(window, "print", {
      configurable: true,
      value: () => {
        const state = (
          window.top as Window & { __POSTAL_SNAP_TEST__?: MockState }
        )?.__POSTAL_SNAP_TEST__;
        if (state) state.printCalls += 1;
      },
    });
  });
  await page.addInitScript(() => {
    const mock = window.__POSTAL_SNAP_MOCK__ as MockShared;
    const state = window.__POSTAL_SNAP_TEST__ as MockState;
    function inspectExternalUrl(raw: string) {
      if (raw.length > 16 * 1024) {
        throw mock.mockError("invalidInput", "That link is too long.");
      }
      let parsed: URL;
      try {
        parsed = new URL(raw);
      } catch {
        throw mock.mockError(
          "invalidInput",
          "That link is not a valid web address.",
        );
      }
      if (
        parsed.username ||
        parsed.password ||
        !/^https?:$/.test(parsed.protocol)
      ) {
        throw mock.mockError(
          "invalidInput",
          "Postal Snap can only open ordinary web links.",
        );
      }
      return parsed;
    }
    Object.assign(mock.handlers, {
      fetch_remote_image() {
        state.remoteFetches += 1;
        if (location.search.includes("filterBlocked"))
          return { status: "blocked" };
        if (location.search.includes("threatBlocked"))
          return { status: "reportedThreat" };
        if (location.search.includes("nonImageData"))
          return {
            status: "loaded",
            dataUrl:
              "data:text/html;base64,PHNjcmlwdD5hbGVydCgxKTwvc2NyaXB0Pg==",
            byteCount: 28,
            pixelCount: 1,
          };
        if (location.search.includes("imageFailed"))
          throw mock.mockError("operationFailed", "Image unavailable.");
        return {
          status: "loaded",
          dataUrl: "data:image/png;base64,iVBORw0KGgo=",
          byteCount: 8,
          pixelCount: 1,
        };
      },
      inspect_external_url(args: Record<string, unknown>) {
        const parsed = inspectExternalUrl(String(args.url));
        return {
          url: parsed.href,
          hostname: parsed.hostname,
          reportedThreat: location.search.includes("threatLink"),
        };
      },
      open_external_url(args: Record<string, unknown>) {
        const parsed = inspectExternalUrl(String(args.url));
        const reportedThreat = location.search.includes("threatLink");
        if (
          location.search.includes("unsubFail") &&
          parsed.hostname === "lists.example.test"
        ) {
          throw mock.mockError(
            "operationFailed",
            "The unsubscribe page could not be opened.",
          );
        }
        if (reportedThreat && args.openAnyway !== true) {
          throw new Error(
            "That address was reported as potentially dangerous. Confirm again if you still want to open it.",
          );
        }
        state.openedUrls.push(parsed.href);
        return undefined;
      },
      open_help_url() {
        return undefined;
      },
      read_message_inline_image() {
        state.inlineReads += 1;
        return { dataUrl: "data:image/png;base64,iVBORw0KGgo=", pixelCount: 1 };
      },
      show_native_confirm(args: Record<string, unknown>) {
        return window.confirm(
          `${String(args.title)}\n\n${String(args.message)}`,
        );
      },
      print_webview() {
        state.printCalls += 1;
        return undefined;
      },
      show_native_message(args: Record<string, unknown>) {
        window.alert(`${String(args.title)}\n\n${String(args.message)}`);
        return undefined;
      },
    });
  });
}
