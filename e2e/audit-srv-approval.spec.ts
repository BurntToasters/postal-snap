import { expect, test } from "./coverage-fixture";
import { installMockIpc } from "./mock-ipc";
import { attachArtifactsAfterEach, ipcCommands } from "./ipc";

test.afterEach(attachArtifactsAfterEach);

// Failures: approval never enables Connect; a domain/endpoint edit retains
// approval; a secure setup submits twice. Exercise every density at 200%.
for (const density of ["normal", "comfortable", "compact"] as const) {
  for (const scale of [1, 2]) {
    test(`SRV approval completes secure setup (${density}, ${scale * 100}%)`, async ({
      page,
    }, info) => {
      await installMockIpc(page);
      await page.goto(`/?firstRun=1&density=${density}&scale=${scale}`);
      await page.evaluate(() => {
        const native = (
          window as typeof window & {
            __TAURI_INTERNALS__: {
              invoke: (command: string, args?: unknown) => Promise<unknown>;
            };
          }
        ).__TAURI_INTERNALS__;
        const invoke = native.invoke.bind(native);
        native.invoke = (command, args) =>
          command === "discover_mail_settings"
            ? Promise.resolve({
                status: "found",
                providerId: "srv",
                providerName: "Fixture",
                accountProvider: "manual",
                source: "srv",
                imap: {
                  host: "imap.example.test",
                  port: 993,
                  tlsMode: "tls",
                  username: "fixture@example.test",
                },
                smtp: {
                  host: "smtp.example.test",
                  port: 465,
                  tlsMode: "tls",
                  username: "fixture@example.test",
                },
                appPasswordPolicy: "none",
                passwordFormat: "standard",
              })
            : invoke(command, args);
      });
      for (let step = 0; step < 3; step++) {
        await page
          .getByRole("button", { name: "Continue", exact: true })
          .click();
      }
      await page.getByRole("button", { name: /Other email/i }).click();
      await page.getByLabel("Your name").fill("Fixture");
      await page.getByLabel("Email address").fill("fixture@example.test");
      await page.getByRole("button", { name: "Find settings" }).click();
      const approval = page.getByRole("checkbox", {
        name: /I approve sending my password/,
      });
      const connect = page.getByRole("button", { name: "Connect securely" });
      await expect(connect).toBeDisabled();
      await approval.check();
      await expect(approval).toBeChecked();
      await expect(connect).toBeEnabled();
      await page
        .getByLabel("Server", { exact: true })
        .first()
        .fill("changed.example.test");
      await expect(connect).toBeDisabled();
      await approval.check();
      await expect(connect).toBeEnabled();
      await page.getByLabel("Email address").fill("fixture@other.test");
      await expect(approval).toHaveCount(0);
      await expect(
        page.locator('input[value="imap.example.test"]'),
      ).toHaveCount(0);
      await page.getByLabel("Email address").fill("fixture@example.test");
      await page.getByRole("button", { name: "Find settings" }).click();
      await approval.check();
      await page
        .getByLabel("Email password", { exact: true })
        .fill("synthetic-password");
      await connect.click();
      await expect(
        page.getByRole("heading", { name: "Getting your mail…" }),
      ).toBeVisible();
      expect(
        (await ipcCommands(page)).filter((name) => name === "add_account"),
      ).toHaveLength(1);
      await info.attach("srv-approval", {
        body: await page.screenshot({ fullPage: true }),
        contentType: "image/png",
      });
    });
  }
}
