import { mkdir, readdir, readFile, rename, writeFile } from "node:fs/promises";
import { join } from "node:path";
import type { Locator, Page } from "@playwright/test";
import { expect, test } from "./coverage-fixture";
import { installMockIpc } from "./mock-ipc";
import { attachArtifactsAfterEach } from "./ipc";

test.afterEach(attachArtifactsAfterEach);
test.beforeEach(async ({ page }) => installMockIpc(page));

// S1. "Mailboxes" title truncates at a 210px folder pane (Unread pill takes its width).
// S2. Title and Unread pill do not share one row at minimum width.
// S3. At 200% text the pill overflows the heading, or the folder pane scrolls sideways.
// S4. Unread pill shows "Unread folders" text and no title (fix: "Unread" plus title).
// W1. Windows caption strip pushes the account switcher about 44px down.
// W2. macOS drag strip stops matching --toolbar-height (should stay green).
// W3. Linux gains a drag strip or the switcher offset changes (should stay green).
// A1. "Add account" / "New folder" text sits right of folder labels.
// M1. Row menu scrolls at 1920x1034 although it fits (cap measured, not natural height).
// M2. Row menu does not flip above the pointer near the bottom edge.
// M3. Tall row menu does not pin to top 8 with a scroll cue (should stay green).
// C1. Windows trash chord reads Ctrl+⌫ instead of Ctrl+Backspace.

const ARTIFACT_DIR = "artifacts/0.5.4/beta5-ui-fixes";
const SHOT_DIR = "test-results/beta5-ui-fixes";
const PARTS_DIR = `${SHOT_DIR}/parts`;
const VIEWPORT = { width: 1920, height: 1034 };
const DENSITIES = ["normal", "comfortable", "compact"] as const;
const UA = {
  macos: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15",
  windows: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
  linux: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36",
};

test.use({ viewport: VIEWPORT });

test.afterEach(async ({ page }, testInfo) => {
  const slug = testInfo.title.replace(/[^a-z0-9]+/gi, "-").toLowerCase();
  const path = `${SHOT_DIR}/${slug}.png`;
  await mkdir(SHOT_DIR, { recursive: true });
  await page.screenshot({ path, fullPage: true });
  await testInfo.attach(slug, { path, contentType: "image/png" });
});

/** One file per measurement, written atomically, so parallel workers never clash. */
async function record(key: string, value: unknown) {
  await mkdir(PARTS_DIR, { recursive: true });
  const name = key.replace(/[^a-z0-9]+/gi, "-").toLowerCase();
  const tmp = `${PARTS_DIR}/${name}.json.tmp`;
  await writeFile(tmp, `${JSON.stringify({ key, value }, null, 2)}\n`);
  await rename(tmp, `${PARTS_DIR}/${name}.json`);
}

test.afterAll(async () => {
  const summary: Record<string, unknown> = {};
  const files = await readdir(PARTS_DIR).catch(() => []);
  for (const file of files.filter((name) => name.endsWith(".json")).sort()) {
    const part = JSON.parse(await readFile(join(PARTS_DIR, file), "utf8")) as {
      key: string;
      value: unknown;
    };
    summary[part.key] = part.value;
  }
  await mkdir(ARTIFACT_DIR, { recursive: true });
  await writeFile(
    `${ARTIFACT_DIR}/summary.json`,
    `${JSON.stringify(summary, null, 2)}\n`,
  );
});

type Box = { x: number; y: number; width: number; height: number };

async function boxOf(locator: Locator): Promise<Box> {
  const box = await locator.boundingBox();
  if (!box) throw new Error("element has no bounding box");
  return box;
}

async function openShell(page: Page, query = "") {
  await page.goto(query ? `/?${query}` : "/");
  await page.locator(".mail-shell").waitFor();
}

/** Left edge of the first visible glyph in an element's own text. */
function glyphLeft(el: Element): number {
  const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    const text = node as Text;
    const at = text.data.search(/\S/);
    if (at < 0) continue;
    const range = document.createRange();
    range.setStart(text, at);
    range.setEnd(text, at + 1);
    return range.getBoundingClientRect().left;
  }
  return Number.NaN;
}

function mailboxesHeading(page: Page) {
  return page.locator(".sidebar-section-heading", {
    has: page.locator(".unread-folders-toggle"),
  });
}

function messageRows(page: Page) {
  return page.locator('[data-context="message"]');
}

async function openRowMenu(page: Page, index: number) {
  await messageRows(page).nth(index).click({ button: "right" });
  await expect(page.locator(".context-menu")).toBeVisible();
}

async function menuBox(page: Page) {
  return page.locator(".context-menu").evaluate((el) => {
    const r = el.getBoundingClientRect();
    return {
      top: r.top,
      bottom: r.bottom,
      height: r.height,
      scrollHeight: el.scrollHeight,
      clientHeight: el.clientHeight,
      scrollCue: el.getAttribute("data-scroll-cue"),
      viewportHeight: window.innerHeight,
    };
  });
}

test.describe("sidebar Mailboxes heading (Windows)", () => {
  test.use({ userAgent: UA.windows });

  for (const density of DENSITIES) {
    for (const scale of [1, 2]) {
      test(`S1 Mailboxes title does not truncate (${density}, ${scale}x)`, async ({
        page,
      }) => {
        await openShell(
          page,
          `density=${density}&scale=${scale}&folderPaneWidth=210`,
        );
        const title = mailboxesHeading(page).locator(
          ".sidebar-section-title > span",
        );
        const m = await title.evaluate((el) => ({
          text: el.textContent?.trim() ?? "",
          scrollWidth: el.scrollWidth,
          clientWidth: el.clientWidth,
        }));
        await record(`S1|${density}|${scale}x`, m);
        expect(m.text).toBe("Mailboxes");
        expect(m.scrollWidth, "title scrollWidth").toBeLessThanOrEqual(
          m.clientWidth,
        );
      });
    }
  }

  for (const density of DENSITIES) {
    test(`S2 title and Unread pill share one row at minimum width (${density})`, async ({
      page,
    }) => {
      await openShell(page, `density=${density}&folderPaneWidth=210`);
      const title = await boxOf(
        mailboxesHeading(page).locator(".sidebar-section-toggle"),
      );
      const pill = await boxOf(
        mailboxesHeading(page).locator(".unread-folders-toggle"),
      );
      await record(`S2|${density}`, { title, pill });
      expect(Math.abs(pill.y - title.y), "row top offset").toBeLessThanOrEqual(
        2,
      );
    });
  }

  for (const density of DENSITIES) {
    test(`S3 at 200% text the pill stays inside the heading (${density})`, async ({
      page,
    }) => {
      await openShell(page, `density=${density}&scale=2&folderPaneWidth=210`);
      const heading = await boxOf(mailboxesHeading(page));
      const pill = await boxOf(
        mailboxesHeading(page).locator(".unread-folders-toggle"),
      );
      const pane = await page.locator(".folder-pane").evaluate((el) => ({
        scrollWidth: el.scrollWidth,
        clientWidth: el.clientWidth,
      }));
      await record(`S3|${density}`, { heading, pill, pane });
      expect(pill.x + pill.width, "pill right edge").toBeLessThanOrEqual(
        heading.x + heading.width + 0.5,
      );
      expect(pane.scrollWidth, "folder pane scrollWidth").toBeLessThanOrEqual(
        pane.clientWidth,
      );
    });
  }

  test("S4 Unread pill keeps the name Unread folders with a short visible label", async ({
    page,
  }) => {
    await openShell(page);
    const pill = page.getByRole("button", {
      name: "Unread folders",
      exact: true,
    });
    await expect(pill).toBeVisible();
    const text = (await pill.innerText()).trim();
    const title = await pill.getAttribute("title");
    await record("S4", { text, title });
    expect(text, "visible label").toBe("Unread");
    expect(title, "title attribute").toBe("Unread folders");
  });
});

test.describe("Windows caption strip", () => {
  test.use({ userAgent: UA.windows });

  for (const density of DENSITIES) {
    test(`W1 account switcher clears the Windows strip (${density})`, async ({
      page,
    }) => {
      await openShell(page, `density=${density}`);
      const switcher = await boxOf(page.locator(".account-switcher"));
      const strip = await boxOf(page.locator(".sidebar-titlebar-drag"));
      await record(`W1|${density}`, { switcher, strip });
      expect(switcher.y, "switcher top").toBeLessThanOrEqual(12);
      expect(strip.height, "strip height").toBeGreaterThan(0);
    });
  }
});

test.describe("macOS caption strip", () => {
  test.use({ userAgent: UA.macos });

  for (const density of DENSITIES) {
    test(`W2 macOS drag strip matches --toolbar-height (${density})`, async ({
      page,
    }) => {
      await openShell(page, `density=${density}`);
      const strip = await boxOf(page.locator(".sidebar-titlebar-drag"));
      const token = await page.evaluate(() => {
        const probe = document.createElement("div");
        probe.style.height = "var(--toolbar-height)";
        document.body.append(probe);
        const height = probe.getBoundingClientRect().height;
        probe.remove();
        return height;
      });
      await record(`W2|${density}`, { strip: strip.height, token });
      expect(
        Math.abs(strip.height - token),
        "strip vs token",
      ).toBeLessThanOrEqual(1);
    });
  }
});

test.describe("Linux caption strip", () => {
  test.use({ userAgent: UA.linux });

  for (const density of DENSITIES) {
    test(`W3 Linux has no strip and keeps the switcher at the pane padding (${density})`, async ({
      page,
    }) => {
      await openShell(page, `density=${density}`);
      const strip = page.locator(".sidebar-titlebar-drag");
      const display = await strip.evaluate(
        (el) => getComputedStyle(el).display,
      );
      const pane = await boxOf(page.locator(".folder-pane"));
      const padTop = await page
        .locator(".folder-pane")
        .evaluate((el) => parseFloat(getComputedStyle(el).paddingTop));
      const switcher = await boxOf(page.locator(".account-switcher"));
      const offset = switcher.y - pane.y;
      await record(`W3|${density}`, { display, padTop, offset });
      expect(display, "strip display").toBe("none");
      expect(
        Math.abs(offset - padTop),
        "switcher offset vs padding",
      ).toBeLessThanOrEqual(1);
    });
  }
});

test.describe("sidebar action labels (Windows)", () => {
  test.use({ userAgent: UA.windows });

  for (const density of DENSITIES) {
    test(`A1 Add account and New folder align with folder labels (${density})`, async ({
      page,
    }) => {
      await openShell(page, `density=${density}`);
      const folder = await page
        .locator(".folder > span")
        .first()
        .evaluate(glyphLeft);
      const addAccount = await page
        .locator(".folder-pane .add-account-button", { hasText: "Add account" })
        .evaluate(glyphLeft);
      const newFolder = await page
        .locator(".folder-pane .add-account-button", { hasText: "New folder" })
        .evaluate(glyphLeft);
      await record(`A1|${density}`, { folder, addAccount, newFolder });
      expect(
        Math.abs(addAccount - folder),
        "Add account offset",
      ).toBeLessThanOrEqual(1);
      expect(
        Math.abs(newFolder - folder),
        "New folder offset",
      ).toBeLessThanOrEqual(1);
    });
  }
});

test.describe("row menu placement (Windows)", () => {
  test.use({ userAgent: UA.windows });

  test("M1 row menu fits at 1920x1034 without scrolling", async ({ page }) => {
    await openShell(page, "longList=1");
    await openRowMenu(page, 1);
    const m = await menuBox(page);
    await record("M1", m);
    expect(m.scrollHeight, "menu scrollHeight").toBeLessThanOrEqual(
      m.clientHeight + 1,
    );
    expect(m.bottom, "menu bottom").toBeLessThanOrEqual(m.viewportHeight - 8);
    expect(m.top, "menu top").toBeGreaterThanOrEqual(8);
  });

  test("M2 row menu flips above the pointer when it does not fit below", async ({
    page,
  }) => {
    await openShell(page, "longList=1");
    await openRowMenu(page, 1);
    const natural = (await menuBox(page)).scrollHeight;
    await page.keyboard.press("Escape");
    await expect(page.locator(".context-menu")).toHaveCount(0);

    // Lowest row with room above for the natural height, then shrink the window to that row.
    let target: { index: number; y: number } | null = null;
    const count = await messageRows(page).count();
    for (let i = 0; i < count; i++) {
      const box = await boxOf(messageRows(page).nth(i));
      const y = box.y + box.height / 2;
      if (y >= natural + 40 && y <= VIEWPORT.height - 60) {
        if (!target || y > target.y) target = { index: i, y };
      }
    }
    if (!target) throw new Error("no row low enough to test a flip above");
    await page.setViewportSize({
      width: VIEWPORT.width,
      height: Math.round(target.y + 40),
    });
    const row = messageRows(page).nth(target.index);
    const box = await boxOf(row);
    const pointerY = box.y + box.height / 2;
    const innerHeight = await page.evaluate(() => window.innerHeight);
    expect(innerHeight - pointerY, "room below pointer").toBeLessThan(natural);
    expect(pointerY - 8, "room above pointer").toBeGreaterThanOrEqual(natural);

    await row.click({ button: "right" });
    await expect(page.locator(".context-menu")).toBeVisible();
    const m = await menuBox(page);
    await record("M2", { ...m, natural, pointerY });
    expect(
      Math.abs(m.bottom - pointerY),
      "menu bottom vs pointer",
    ).toBeLessThanOrEqual(2);
    expect(
      m.scrollHeight,
      "menu fits above without scrolling",
    ).toBeLessThanOrEqual(m.clientHeight + 1);
  });

  test("M3 a row menu taller than the viewport pins to the top with a scroll cue", async ({
    page,
  }) => {
    await openShell(page, "longList=1");
    await openRowMenu(page, 1);
    const natural = (await menuBox(page)).scrollHeight;
    await page.keyboard.press("Escape");
    await expect(page.locator(".context-menu")).toHaveCount(0);

    await page.setViewportSize({ width: VIEWPORT.width, height: 560 });
    expect(natural, "natural menu height").toBeGreaterThan(560 - 16);
    await openRowMenu(page, 1);
    const m = await menuBox(page);
    await record("M3", { ...m, natural });
    expect(Math.abs(m.top - 8), "menu top").toBeLessThanOrEqual(1);
    expect(m.height, "menu height").toBeLessThanOrEqual(m.viewportHeight - 16);
    expect(m.scrollCue, "scroll cue").toBe("more");
  });
});

test.describe("trash chord label", () => {
  for (const [platform, userAgent, chord] of [
    ["Windows", UA.windows, "Ctrl+Backspace"],
    ["macOS", UA.macos, "⌘⌫"],
  ] as const) {
    test.describe(platform, () => {
      test.use({ userAgent });

      test(`C1 row menu trash shortcut reads ${chord}`, async ({ page }) => {
        await openShell(page, "threadGap=1");
        await openRowMenu(page, 1);
        const kbd = page
          .locator(".context-menu [role='menuitem']", {
            hasText: "Move to trash",
          })
          .locator("kbd");
        const text = (await kbd.innerText()).trim();
        await record(`C1|${platform}`, { text });
        expect(text, "trash chord").toBe(chord);
      });
    });
  }
});
