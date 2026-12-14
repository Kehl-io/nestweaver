import { expect, test, type Page } from "@playwright/test";

// nw-565: Tab walked the whole Files tree (~192 stops on a real index)
// before reaching the graph chrome, and there was no skip link.

async function openPanels(page: Page) {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.addInitScript(() => {
    window.localStorage.setItem(
      "nestweaver-ui",
      JSON.stringify({
        state: {
          layoutMode: "panels",
          representationMode: "graph",
          viewMode: "graph",
          explorerTab: "files",
        },
        version: 6,
      }),
    );
  });
  await page.goto("/");
  await expect(page.getByTestId("graph-panel")).toBeVisible({ timeout: 15_000 });
  await expect(page.getByRole("tree", { name: "Files" })).toBeVisible();
}

function focusedIsInside(page: Page, testId: string) {
  return page.evaluate(
    (id) => Boolean(document.activeElement?.closest(`[data-testid="${id}"]`)),
    testId,
  );
}

test.describe("Keyboard navigation (nw-565)", () => {
  test("the first Tab stop is a skip link that lands on the graph chrome", async ({ page }) => {
    await openPanels(page);
    await page.locator("body").focus();
    await page.keyboard.press("Tab");
    const skip = page.getByRole("link", { name: "Skip to graph" });
    await expect(skip).toBeFocused();
    await expect(skip).toBeVisible();

    await page.keyboard.press("Enter");
    await expect(page.getByRole("main")).toBeFocused();
    await page.keyboard.press("Tab");
    expect(await focusedIsInside(page, "graph-panel")).toBe(true);
  });

  test("the Files tree is a single Tab stop", async ({ page }) => {
    await openPanels(page);
    const tree = page.getByRole("tree", { name: "Files" });
    const items = tree.getByRole("treeitem");
    expect(await items.count()).toBeGreaterThan(1);
    // Exactly one item is in the Tab sequence; nothing else inside is.
    await expect(tree.locator('[tabindex="0"]')).toHaveCount(1);
    await expect(tree.locator("button, a[href], input")).toHaveCount(0);

    await page.getByRole("tab", { name: "Files", exact: true }).focus();
    await page.keyboard.press("Tab");
    await expect(items.first()).toBeFocused();
    await page.keyboard.press("Tab");
    expect(await focusedIsInside(page, "explorer-panel")).toBe(false);
  });

  test("counterweight: arrow keys walk, expand, collapse and open files", async ({ page }) => {
    await openPanels(page);
    const tree = page.getByRole("tree", { name: "Files" });
    const repo = tree.getByRole("treeitem").first();
    await repo.focus();
    await expect(repo).toHaveAttribute("aria-expanded", "true");

    // Left collapses the repo; Right expands it again.
    await page.keyboard.press("ArrowLeft");
    await expect(repo).toHaveAttribute("aria-expanded", "false");
    await expect(tree.getByRole("treeitem")).toHaveCount(1);
    await page.keyboard.press("ArrowRight");
    await expect(repo).toHaveAttribute("aria-expanded", "true");

    // Right on an open node moves to its first child; Down walks on.
    await page.keyboard.press("ArrowRight");
    const second = tree.getByRole("treeitem").nth(1);
    await expect(second).toBeFocused();
    await expect(second).toHaveAttribute("tabindex", "0");
    await expect(repo).toHaveAttribute("tabindex", "-1");

    // End reaches the last visible item; Enter on a file selects it.
    await page.keyboard.press("End");
    const last = tree.getByRole("treeitem").last();
    await expect(last).toBeFocused();
    const lastExpandable = await last.getAttribute("aria-expanded");
    expect(lastExpandable, "the last visible item is a file").toBeNull();
    await page.keyboard.press("Enter");
    await expect.poll(() => new URL(page.url()).searchParams.get("kind")).toBe("file");
    await expect(last).toHaveAttribute("aria-selected", "true");

    // Home returns to the first item.
    await page.keyboard.press("Home");
    await expect(repo).toBeFocused();
  });

  test("tree type-ahead leaves global shortcuts working (c, m, t, /)", async ({ page }) => {
    await openPanels(page);
    const tree = page.getByRole("tree", { name: "Files" });
    const items = tree.getByRole("treeitem");
    await items.first().focus();

    const minimap = page.getByRole("button", { name: /minimap$/ });
    const before = await minimap.getAttribute("aria-pressed");
    await page.keyboard.press("m");
    await expect(minimap).not.toHaveAttribute("aria-pressed", before ?? "");

    // A letter with no app binding is the tree's type-ahead.
    const reserved = new Set(["1", "2", "3", "4", "5", "6", "c", "m", "t", "i", "p"]);
    const firsts = (await items.allTextContents()).map((label) => label.replace(/^[^A-Za-z0-9]+/, "").charAt(0).toLowerCase());
    // The first item (after the focused one) whose letter no earlier item shares.
    const target = firsts.findIndex(
      (ch, i) => i > 0 && /[a-z0-9]/.test(ch) && !reserved.has(ch) && !firsts.slice(1, i).includes(ch),
    );
    expect(target, `fixture tree has a type-ahead target in ${firsts.join("")}`).toBeGreaterThan(0);
    const letter = firsts[target];
    await items.first().focus();
    await page.keyboard.press(letter);
    await expect(items.nth(target)).toBeFocused();

    // Modified letters are not type-ahead.
    await items.first().focus();
    await page.keyboard.press(`Alt+${letter}`);
    await expect(items.first()).toBeFocused();
    await items.nth(target).focus();
    await expect(items.nth(target)).toBeFocused();

    // "/" still jumps to search.
    await page.keyboard.press("/");
    await expect(page.getByTestId("search-input")).toBeFocused();
  });
});

// nw-755: the header search input is a combobox that owns the popup state and
// the active option; Tab into the options keeps working.
async function openSearchFixture(page: Page) {
  const meta = {
    workspace_id: "all",
    workspace_type: "all",
    trust: {
      data_scope: "local-only",
      federation: "local-only",
      freshness: "current",
      capability: "local-index",
      result: "complete",
      source_confidence: "extracted",
      partial: false,
      unsupported: [],
      message: "",
    },
    provenance: [{ source: "fixture", detail: "combobox fixture" }],
    truncation: { truncated: false },
    continuation: { has_more: false },
  };
  const counts = {
    project_count: 0,
    repo_count: 1,
    service_count: 0,
    vault_count: 0,
    note_count: 0,
    symbol_count: 3,
  };
  const hit = (n: string) => ({
    uid: `sym:combobox:${n}`,
    name: n,
    kind: "Function",
    file_path: `src/${n}.rs`,
    start_line: 1,
  });
  await page.route("**/api/v1/**", (route) => {
    const url = new URL(route.request().url());
    if (url.pathname === "/api/v1/workspaces") {
      return route.fulfill({
        json: {
          workspaces: [
            { id: "all", type: "all", label: "All workspaces", uid: "all", counts, _meta: meta },
          ],
          _meta: meta,
        },
      });
    }
    if (url.pathname === "/api/v1/search") {
      // A query for a missing symbol returns nothing, so the popup can show
      // its No results state.
      if ((url.searchParams.get("q") ?? "").includes("nonexistent")) {
        return route.fulfill({ json: [] });
      }
      return route.fulfill({ json: [hit("greetOne"), hit("greetTwo"), hit("greet three")] });
    }
    return route.fulfill({ json: [] });
  });
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.addInitScript(() => {
    window.localStorage.setItem(
      "nestweaver-ui",
      JSON.stringify({
        state: { layoutMode: "panels", representationMode: "graph", viewMode: "graph" },
        version: 6,
      }),
    );
  });
  await page.goto("/");
  await expect(page.getByTestId("graph-panel")).toBeVisible({ timeout: 15_000 });
  const input = page.getByTestId("search-input");
  await input.fill("greet");
  const listbox = page.getByRole("listbox", { name: "Search results" });
  await expect(listbox.getByRole("option")).toHaveCount(3);
  return { input, listbox, options: listbox.getByRole("option") };
}

test.describe("Search combobox (nw-755)", () => {
  test("the search input announces the popup and closes it on Escape", async ({ page }) => {
    const { input, listbox } = await openSearchFixture(page);
    await expect(input).toHaveAttribute("role", "combobox");
    await expect(input).toHaveAttribute("aria-autocomplete", "list");
    await expect(input).toHaveAttribute("aria-expanded", "true");
    const listboxId = await listbox.getAttribute("id");
    expect(listboxId).toBeTruthy();
    await expect(input).toHaveAttribute("aria-controls", listboxId!);
    await expect(listbox).not.toHaveAttribute("aria-activedescendant");

    await page.keyboard.press("Escape");
    await expect(listbox).toBeHidden();
    await expect(input).toHaveAttribute("aria-expanded", "false");
    await expect(input).not.toHaveAttribute("aria-controls");
  });

  test("ArrowDown and ArrowUp move the active option while focus stays in the input", async ({ page }) => {
    const { input, options } = await openSearchFixture(page);
    await expect(input).not.toHaveAttribute("aria-activedescendant");

    await input.press("ArrowDown");
    const first = await options.nth(0).getAttribute("id");
    await expect(input).toHaveAttribute("aria-activedescendant", first!);
    await expect(options.nth(0)).toHaveAttribute("aria-selected", "true");
    await expect(options.nth(1)).toHaveAttribute("aria-selected", "false");
    await expect(input).toBeFocused();

    await input.press("ArrowDown");
    const second = await options.nth(1).getAttribute("id");
    await expect(input).toHaveAttribute("aria-activedescendant", second!);
    await expect(options.nth(1)).toHaveAttribute("aria-selected", "true");
    await expect(options.nth(0)).toHaveAttribute("aria-selected", "false");

    await input.press("ArrowUp");
    await expect(input).toHaveAttribute("aria-activedescendant", first!);
  });

  test("Enter explores the active option like a double-click", async ({ page }) => {
    const { input, listbox, options } = await openSearchFixture(page);
    await input.press("ArrowDown");
    await input.press("ArrowDown");
    const uid = (await options.nth(1).getAttribute("data-uid"))!;
    await input.press("Enter");
    await expect(listbox).toBeHidden();
    await expect(input).toHaveValue("");
    await expect
      .poll(() => new URL(page.url()).searchParams.get("seeds")?.split(",") ?? [])
      .toEqual([uid]);
  });

  test("Tab leaves the search widget in one step when only results are shown (nw-irf1)", async ({ page }) => {
    const { input, options } = await openSearchFixture(page);
    await input.focus();
    await page.keyboard.press("Tab");
    // Options and the action toolbar are not tab stops; focus is out of the popup.
    await expect(input).not.toBeFocused();
    const insidePopup = await page.evaluate(() =>
      Boolean(document.activeElement?.closest('[data-testid="search-popup"]')),
    );
    expect(insidePopup).toBe(false);
    for (let i = 0; i < 3; i += 1) {
      await expect(options.nth(i)).toHaveAttribute("tabindex", "-1");
      await expect(options.nth(i).getByRole("button")).toHaveCount(0);
    }
  });

  test("Tab reaches the Show gaps command before leaving the widget (nw-irf1)", async ({ page }) => {
    const { input } = await openSearchFixture(page);
    await input.fill("show gaps");
    const showGaps = page.getByTestId("search-popup").getByRole("button", { name: /Show gaps/ });
    await expect(showGaps).toBeVisible();
    await input.focus();
    // Commands outside the listbox stay tabbable; only options are not tab stops.
    await page.keyboard.press("Tab");
    await expect(showGaps).toBeFocused();
    await page.keyboard.press("Tab");
    const insidePopup = await page.evaluate(() =>
      Boolean(document.activeElement?.closest('[data-testid="search-popup"]')),
    );
    expect(insidePopup).toBe(false);
  });

  test("clicking an option selects it and keeps focus in the input (nw-irf1)", async ({ page }) => {
    const { input, listbox, options } = await openSearchFixture(page);
    await input.focus();
    await options.nth(1).click();
    await expect(listbox).toBeVisible();
    await expect(options.nth(1)).toHaveAttribute("aria-selected", "true");
    await expect(input).toHaveAttribute("aria-activedescendant", (await options.nth(1).getAttribute("id"))!);
    const focusedTestId = await page.evaluate(() =>
      document.activeElement?.getAttribute("data-testid"),
    );
    expect(focusedTestId).toBe("search-input");
    const uid = (await options.nth(1).getAttribute("data-uid"))!;
    await input.press("Shift+Enter");
    await expect.poll(() => new URL(page.url()).searchParams.get("node")).toBe(uid);
  });

  test("crossing other options on the way to the toolbar does not retarget the action (nw-irf1)", async ({ page }) => {
    const { input, options } = await openSearchFixture(page);
    await input.focus();
    await options.nth(0).click();
    const firstId = await options.nth(0).getAttribute("id");
    const firstUid = (await options.nth(0).getAttribute("data-uid"))!;
    await expect(options.nth(0)).toHaveAttribute("aria-selected", "true");
    const detail = page
      .getByRole("toolbar", { name: "Search result actions" })
      .getByRole("button", { name: "Detail", exact: true });
    const from = (await options.nth(0).boundingBox())!;
    const to = (await detail.boundingBox())!;
    await page.mouse.move(from.x + from.width / 2, from.y + from.height / 2);
    await page.mouse.move(to.x + to.width / 2, to.y + to.height / 2, { steps: 20 });
    await expect(input).toHaveAttribute("aria-activedescendant", firstId!);
    await detail.click();
    await expect.poll(() => new URL(page.url()).searchParams.get("node")).toBe(firstUid);
  });

  test("double-click explores (nw-irf1)", async ({ page }) => {
    const { listbox, options } = await openSearchFixture(page);
    const uid = (await options.nth(1).getAttribute("data-uid"))!;
    await options.nth(1).dblclick();
    await expect(listbox).toBeHidden();
    await expect
      .poll(() => new URL(page.url()).searchParams.get("seeds")?.split(",") ?? [])
      .toEqual([uid]);
  });

  test("aria-expanded is false while the popup shows only No results (nw-irf1)", async ({ page }) => {
    const { input } = await openSearchFixture(page);
    await expect(input).toHaveAttribute("aria-expanded", "true");
    await input.fill("zzz_nonexistent_symbol_zzz");
    await expect(page.getByTestId("search-popup")).toContainText("No results");
    await expect(page.getByRole("listbox", { name: "Search results" })).toHaveCount(0);
    await expect(input).toHaveAttribute("aria-expanded", "false");
    await expect(input).not.toHaveAttribute("aria-controls");
  });

  test("the active option is visibly distinct from an inactive one", async ({ page }) => {
    const { input, options } = await openSearchFixture(page);
    const paint = (i: number) =>
      options.nth(i).evaluate((el) => {
        const cs = getComputedStyle(el);
        return `${cs.backgroundColor}|${cs.boxShadow}`;
      });
    const inactive = await paint(1);
    await input.press("ArrowDown");
    await expect.poll(() => paint(0)).not.toBe(inactive);
    expect(await paint(1)).toBe(inactive);
  });

  test("wraps around at both ends", async ({ page }) => {
    const { input, options } = await openSearchFixture(page);
    const last = await options.nth(2).getAttribute("id");
    const first = await options.nth(0).getAttribute("id");
    await input.press("ArrowUp");
    await expect(input).toHaveAttribute("aria-activedescendant", last!);
    await input.press("ArrowDown");
    await expect(input).toHaveAttribute("aria-activedescendant", first!);
    await input.press("ArrowUp");
    await expect(input).toHaveAttribute("aria-activedescendant", last!);
  });

  test("Enter with no active option does nothing", async ({ page }) => {
    const { input, listbox } = await openSearchFixture(page);
    await input.press("Enter");
    await expect(listbox).toBeVisible();
    await expect(input).toHaveValue("greet");
    expect(new URL(page.url()).searchParams.get("seeds")).toBeNull();
  });

  test("editing the query clears the active option before Enter", async ({ page }) => {
    const { input } = await openSearchFixture(page);
    await input.press("ArrowDown");
    await expect(input).toHaveAttribute("aria-activedescendant", /.+/);
    await input.press("x");
    await input.press("Enter");
    await expect(input).not.toHaveAttribute("aria-activedescendant");
    await page.waitForTimeout(500);
    expect(new URL(page.url()).searchParams.get("seeds")).toBeNull();
  });

  test("Control+Enter does not select the active option", async ({ page }) => {
    const { input, listbox } = await openSearchFixture(page);
    await input.press("ArrowDown");
    await input.press("Control+Enter");
    await expect(listbox).toBeVisible();
    expect(new URL(page.url()).searchParams.get("seeds")).toBeNull();
  });

  test("a uid containing a space still yields a valid single-token option id", async ({ page }) => {
    const { input, listbox, options } = await openSearchFixture(page);
    const ids = await options.evaluateAll((els) => els.map((el) => el.id));
    expect(new Set(ids).size).toBe(3);
    for (const id of ids) expect(id).toMatch(/^[A-Za-z0-9_-]+$/);
    await input.press("ArrowUp");
    await expect(input).toHaveAttribute("aria-activedescendant", ids[2]);
    await input.press("Enter");
    await expect(listbox).toBeHidden();
    await expect
      .poll(() => new URL(page.url()).searchParams.get("seeds")?.split(",") ?? [])
      .toEqual(["sym:combobox:greet three"]);
  });
});
