// The documentation site's script, site/assets/site.js, in a browser against the built site:
// the theme toggle, the sidebar on narrow screens, copying a heading's link, the table of
// contents, the search box, and the layout of the column and its tables.
import { test, expect } from "./fixtures.js";

const PAGE = "/guide/network.html";

test.describe("theme", () => {
  test("the toggle switches the theme, says what it does next and is remembered", async ({
    page,
  }) => {
    await page.emulateMedia({ colorScheme: "light" });
    await page.goto(PAGE);
    const toggle = page.locator(".theme-toggle");
    await expect(toggle).toHaveAttribute("aria-label", "Switch to dark theme");
    await toggle.click();
    await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
    await expect(toggle).toHaveAttribute("aria-label", "Switch to light theme");
    await page.reload();
    await expect(page.locator("html")).toHaveAttribute("data-theme", "dark");
    await toggle.click();
    await expect(page.locator("html")).toHaveAttribute("data-theme", "light");
  });

  test("without a choice the label follows the system theme", async ({ page }) => {
    await page.emulateMedia({ colorScheme: "dark" });
    await page.goto(PAGE);
    await expect(page.locator(".theme-toggle")).toHaveAttribute(
      "aria-label",
      "Switch to light theme",
    );
  });

  test("a blocked storage keeps the choice for the page", async ({ page }) => {
    await page.addInitScript(() => {
      Object.defineProperty(window, "localStorage", {
        get() {
          throw new Error("blocked");
        },
      });
    });
    await page.goto(PAGE);
    await page.locator(".theme-toggle").click();
    await expect(page.locator("html")).toHaveAttribute("data-theme", /^(dark|light)$/);
  });
});

test.describe("sidebar on a narrow screen", () => {
  test.use({ viewport: { width: 480, height: 800 } });

  test("opens, keeps Tab inside, and closes on Escape and outside clicks", async ({ page }) => {
    await page.goto(PAGE);
    const toggle = page.locator(".nav-toggle");
    const sidebar = page.locator("#sidebar");
    await toggle.click();
    await expect(sidebar).toHaveClass(/is-open/);
    await expect(toggle).toHaveAttribute("aria-expanded", "true");
    await expect(toggle).toHaveAttribute("aria-label", "Close navigation");
    const links = sidebar.locator("a[href]");
    await expect(links.first()).toBeFocused();

    // Shift+Tab from the toggle goes round to the last link, Tab from there back to the toggle.
    await toggle.focus();
    await page.keyboard.press("Shift+Tab");
    await expect(links.last()).toBeFocused();
    await page.keyboard.press("Tab");
    await expect(toggle).toBeFocused();

    // Focus outside the panel is pulled back in.
    await page.locator("#search").focus();
    await page.keyboard.press("Tab");
    await expect(toggle).toBeFocused();

    await page.keyboard.press("Escape");
    await expect(sidebar).not.toHaveClass(/is-open/);
    await expect(toggle).toBeFocused();
    await expect(toggle).toHaveAttribute("aria-label", "Open navigation");

    await toggle.click();
    await expect(sidebar).toHaveClass(/is-open/);
    // A click inside the panel keeps it open, one outside closes it. The open panel covers the
    // page on a narrow screen, so the clicks are dispatched where a reader's would land.
    await sidebar.dispatchEvent("click");
    await expect(sidebar).toHaveClass(/is-open/);
    await page.locator("main h1").dispatchEvent("click");
    await expect(sidebar).not.toHaveClass(/is-open/);
  });

  test("keys and clicks do nothing while it is closed", async ({ page }) => {
    await page.goto(PAGE);
    await page.keyboard.press("Escape");
    await page.locator("main h1").click();
    await expect(page.locator("#sidebar")).not.toHaveClass(/is-open/);
  });
});

test.describe("copying a heading's link", () => {
  test("puts the section's URL on the clipboard and says so", async ({ page, context }) => {
    await context.grantPermissions(["clipboard-read", "clipboard-write"]);
    await page.goto(PAGE);
    const anchor = page.locator("h2#recording a.anchor");
    await anchor.click();
    await expect(anchor).toHaveAttribute("data-copied", "");
    await expect(page.locator("#live")).toHaveText("Link copied");
    const copied = await page.evaluate(() => navigator.clipboard.readText());
    expect(copied).toMatch(/\/guide\/network\.html#recording$/);
    await expect(anchor).not.toHaveAttribute("data-copied", "", { timeout: 5000 });
  });

  test("falls back to a selection copy without the async clipboard", async ({ page }) => {
    await page.addInitScript(() => {
      Object.defineProperty(navigator, "clipboard", { value: undefined });
      // The fallback path of site.js; defined, not called, so no deprecated API is used here.
      Object.defineProperty(document, "execCommand", { value: () => true });
    });
    await page.goto(PAGE);
    const anchor = page.locator("h2#recording a.anchor");
    await anchor.click();
    await expect(anchor).toHaveAttribute("data-copied", "");
  });

  test("falls back when the clipboard refuses", async ({ page }) => {
    await page.addInitScript(() => {
      Object.defineProperty(navigator, "clipboard", {
        value: { writeText: () => Promise.reject(new Error("denied")) },
      });
      // The fallback path of site.js; defined, not called, so no deprecated API is used here.
      Object.defineProperty(document, "execCommand", { value: () => true });
    });
    await page.goto(PAGE);
    const anchor = page.locator("h2#recording a.anchor");
    await anchor.click();
    await expect(anchor).toHaveAttribute("data-copied", "");
  });

  test("selects the heading when no copy works", async ({ page }) => {
    await page.addInitScript(() => {
      Object.defineProperty(navigator, "clipboard", { value: undefined });
      Object.defineProperty(document, "execCommand", {
        value: () => {
          throw new Error("not supported");
        },
      });
    });
    await page.goto(PAGE);
    await page.locator("h2#recording a.anchor").click();
    await expect(page.locator("#live")).toHaveText(
      "Could not copy automatically; the heading is selected",
    );
    const selected = await page.evaluate(() => String(window.getSelection()));
    expect(selected.trim()).toBe("Recording");
  });
});

test("the table of contents marks the section in view", async ({ page }) => {
  await page.goto(PAGE);
  await page.locator("h2#recording").scrollIntoViewIfNeeded();
  await page.evaluate(() => {
    const heading = document.getElementById("recording");
    if (heading) window.scrollTo(0, heading.offsetTop - 80);
  });
  await expect(page.locator('.toc a[href="#recording"]')).toHaveAttribute("aria-current", "true");
});

test.describe("search", () => {
  test("slash focuses the box; results come in score order and open with Enter", async ({
    page,
  }) => {
    await page.goto(PAGE);
    await page.locator("main h1").click();
    await page.keyboard.press("/");
    const input = page.locator("#search");
    await expect(input).toBeFocused();
    await input.fill("kata");
    const hits = page.locator("#search-results li[role='option']");
    await expect(hits.first()).toContainText("Kata microVM runtime");
    await expect(page.locator("#search-results mark").first()).toHaveText(/kata/i);
    await expect(input).toHaveAttribute("aria-expanded", "true");
    await expect(page.locator("#live")).toHaveText(/\d+ results?/);

    await page.keyboard.press("ArrowDown");
    await expect(hits.first()).toHaveAttribute("aria-selected", "true");
    await expect(input).toHaveAttribute("aria-activedescendant", "search-hit-0");
    await page.keyboard.press("ArrowDown");
    await expect(hits.nth(1)).toHaveAttribute("aria-selected", "true");
    await page.keyboard.press("ArrowUp");
    await page.keyboard.press("ArrowUp");
    await expect(hits.last()).toHaveAttribute("aria-selected", "true");
    await page.keyboard.press("ArrowDown");
    await expect(hits.first()).toHaveAttribute("aria-selected", "true");
    await page.keyboard.press("Enter");
    await expect(page).toHaveURL(/\/guide\/kata\.html$/);
  });

  test("finds words in a page's text and in a section's body", async ({ page }) => {
    await page.goto(PAGE);
    const input = page.locator("#search");
    await input.fill("virtiofs");
    await expect(page.locator("#search-results li[role='option']").first()).toContainText(
      "What changes",
    );
    await input.fill("copilot_here");
    await expect(page.locator("#search-results li[role='option']").first()).toContainText(
      "mistral_here",
    );
  });

  test("says when nothing matches, and closes on Escape, short queries and outside clicks", async ({
    page,
  }) => {
    await page.goto(PAGE);
    const input = page.locator("#search");
    const results = page.locator("#search-results");
    await input.fill("zzqqxxnothing");
    await expect(results).toContainText("No matches");
    await expect(page.locator("#live")).toHaveText("No matches");
    await page.keyboard.press("Enter");
    await expect(page).toHaveURL(new RegExp(`${PAGE}$`));

    await page.keyboard.press("Escape");
    await expect(results).toBeHidden();
    await page.keyboard.press("Escape");
    await expect(input).not.toBeFocused();

    await input.fill("git");
    await expect(results).toBeVisible();
    await input.fill("g");
    await expect(results).toBeHidden();

    await input.fill("git");
    await expect(results).toBeVisible();
    await page.locator("main h1").click();
    await expect(results).toBeHidden();
  });

  test("a slash typed into a field stays there", async ({ page }) => {
    await page.goto(PAGE);
    const input = page.locator("#search");
    await input.focus();
    await page.keyboard.type("a/b");
    await expect(input).toHaveValue("a/b");
  });

  test("an unreachable index says so and is tried again", async ({ page }) => {
    let fail = true;
    await page.route("**/search-index.json", async (route) => {
      if (fail) await route.fulfill({ status: 503, body: "" });
      else await route.continue();
    });
    await page.goto(PAGE);
    const input = page.locator("#search");
    await input.focus();
    await input.fill("kata");
    await expect(page.locator("#search-results")).toContainText("Search unavailable");
    await expect(page.locator("#live")).toHaveText("Search unavailable");
    fail = false;
    await input.fill("kata ");
    await expect(page.locator("#search-results li[role='option']").first()).toBeVisible();
  });
});

test.describe("layout on a wide screen", () => {
  test.use({ viewport: { width: 2400, height: 1000 } });

  test("the column takes the width, text keeps its measure and tables fill the column", async ({
    page,
  }) => {
    await page.goto("/reference/flags.html");
    /** @param {string} selector */
    const width = (selector) =>
      page
        .locator(selector)
        .first()
        .evaluate((e) => e.getBoundingClientRect().width);
    const column = await width(".content");
    expect(column).toBeGreaterThan(1500);
    expect(await width(".content p")).toBeLessThan(column * 0.6);
    expect(Math.round(await width(".content table"))).toBe(Math.round(column));
  });
});

test.describe("layout on a medium screen", () => {
  test.use({ viewport: { width: 900, height: 800 } });

  test("a table whose columns cannot keep their minimum scrolls instead of squeezing", async ({
    page,
  }) => {
    await page.goto("/reference/flags.html");
    await page.locator(".content").evaluate((content) => {
      /** @param {string} tag */
      const row = (tag) =>
        `<tr>${Array.from({ length: 12 }, (_, i) => `<${tag}>cell ${String(i)}</${tag}>`).join("")}</tr>`;
      content.insertAdjacentHTML(
        "beforeend",
        `<div class="table-wrap" id="wide"><table>${row("th")}${row("td")}</table></div>`,
      );
    });
    const wrap = page.locator("#wide");
    const sizes = await wrap.evaluate((e) => ({ client: e.clientWidth, scroll: e.scrollWidth }));
    expect(sizes.scroll).toBeGreaterThan(sizes.client);
    const cell = await wrap
      .locator("td")
      .first()
      .evaluate((e) => ({
        width: e.getBoundingClientRect().width,
        font: parseFloat(getComputedStyle(e).fontSize),
      }));
    expect(cell.width).toBeGreaterThanOrEqual(cell.font * 5);
  });
});
