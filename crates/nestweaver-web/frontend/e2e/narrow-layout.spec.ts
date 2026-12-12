import { expect, test, type Page } from "@playwright/test";

// nw-566: at 390px the header gave the search input ~18px and the footer was a
// single clipped h-6 row whose chips overlapped. These checks pin the phone
// layout and that 768/1280 keep their single-row header and footer.

interface Box {
  x: number;
  y: number;
  width: number;
  height: number;
}

interface CatalogOptions {
  label?: string;
  counts?: Partial<Record<"repo_count" | "vault_count" | "note_count", number>>;
}

// Static workspace catalog: the spec needs no backend for this route.
async function mockWorkspaces(page: Page, options: CatalogOptions = {}) {
  const counts = {
    project_count: 0,
    repo_count: 2,
    service_count: 0,
    vault_count: 1,
    note_count: 12,
    symbol_count: 40,
    ...options.counts,
  };
  const _meta = {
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
    provenance: [{ source: "fixture", detail: "narrow layout fixture" }],
    truncation: { truncated: false },
    continuation: { has_more: false },
  };
  const workspaces = [
    { id: "all", type: "all", label: options.label ?? "All workspaces", uid: "all", counts, _meta },
  ];
  await page.route("**/api/v1/workspaces", (route) =>
    route.fulfill({ json: { workspaces, _meta } }),
  );
}

async function open(
  page: Page,
  width: number,
  height: number,
  catalog: CatalogOptions = {},
  path = "/",
) {
  await mockWorkspaces(page, catalog);
  await page.setViewportSize({ width, height });
  await page.addInitScript(() => {
    window.localStorage.setItem(
      "nestweaver-ui",
      JSON.stringify({
        state: { layoutMode: "panels", representationMode: "graph", viewMode: "graph" },
        version: 6,
      }),
    );
  });
  await page.goto(path);
  await expect(page.getByTestId("graph-panel")).toBeVisible({ timeout: 15_000 });
  await expect(page.getByTestId("status-bar")).toBeVisible();
}

function intersects(a: Box, b: Box): boolean {
  return (
    a.x < b.x + b.width - 0.5 &&
    b.x < a.x + a.width - 0.5 &&
    a.y < b.y + b.height - 0.5 &&
    b.y < a.y + a.height - 0.5
  );
}

/** Bounding boxes of the visible direct children of a test-id element. */
async function childBoxes(page: Page, testId: string): Promise<Box[]> {
  return page.evaluate((id) => {
    const root = document.querySelector(`[data-testid="${id}"]`);
    if (!root) return [];
    return Array.from(root.children)
      .map((el) => {
        const rect = el.getBoundingClientRect();
        const style = getComputedStyle(el);
        return {
          visible:
            rect.width > 0 && rect.height > 0 && style.display !== "none" && style.visibility !== "hidden",
          x: rect.x,
          y: rect.y,
          width: rect.width,
          height: rect.height,
        };
      })
      .filter((box) => box.visible)
      .map(({ x, y, width, height }) => ({ x, y, width, height }));
  }, testId);
}

function expectPairwiseDisjoint(boxes: Box[], width: number) {
  expect(boxes.length).toBeGreaterThan(1);
  for (const box of boxes) {
    expect(box.x).toBeGreaterThanOrEqual(0);
    expect(box.x + box.width).toBeLessThanOrEqual(width + 0.5);
  }
  for (let i = 0; i < boxes.length; i += 1) {
    for (let j = i + 1; j < boxes.length; j += 1) {
      expect(intersects(boxes[i], boxes[j]), `boxes ${i} and ${j} overlap`).toBe(false);
    }
  }
}

async function expectNoOverflow(page: Page, testId: string) {
  const size = await page.getByTestId(testId).evaluate((el) => ({
    scrollWidth: el.scrollWidth,
    clientWidth: el.clientWidth,
  }));
  expect(size.scrollWidth, `${testId} overflows horizontally`).toBeLessThanOrEqual(size.clientWidth);
}

interface HeaderControls {
  logo: Box;
  workspace: Box;
  search: Box;
  scope: Box;
  perspective: Box;
  theme: Box;
}

/** Boxes of the six header controls, measured by locator so display:contents wrappers do not hide them. */
async function headerControls(page: Page, width: number): Promise<HeaderControls> {
  const bar = page.getByTestId("top-bar");
  const locators = {
    logo: bar.locator("img:visible"),
    workspace: bar.getByRole("combobox", { name: "Workspace" }),
    search: bar.getByTestId("search-input"),
    scope: bar.getByRole("combobox", { name: "Search filter" }),
    perspective: bar.getByRole("button", { name: width < 640 ? "View" : "Perspectives", exact: true }),
    theme: bar.getByRole("button", { name: /^Theme:/ }),
  };
  const out: Partial<HeaderControls> = {};
  for (const [name, locator] of Object.entries(locators)) {
    await expect(locator, `${name} is visible`).toBeVisible();
    const box = await locator.boundingBox();
    expect(box, `${name} has a box`).not.toBeNull();
    out[name as keyof HeaderControls] = box!;
  }
  return out as HeaderControls;
}

test.describe("Narrow layout (nw-566)", () => {
  test("phone width keeps search usable and footer unclipped (nw-566)", async ({ page }) => {
    const name = "VeryLongWorkspaceSymbolIdentity".repeat(5);
    const path = `src/${"long-folder-name/".repeat(9)}${name}.ts`;
    await page.route("**/api/v1/search?**", (route) =>
      route.fulfill({
        json: [
          { uid: "sym:narrow:greet", name: "greet", kind: "Function", file_path: "src/a.rs", start_line: 1 },
          { uid: "sym:narrow:long", name, kind: "Function", file_path: path, start_line: 42 },
        ],
      }),
    );
    await page.route("**/api/v1/brain/search?**", (route) => route.fulfill({ json: [] }));
    await open(page, 390, 844, {
      label: "VeryLongWorkspaceIdentity".repeat(3),
      counts: { repo_count: 1234, vault_count: 56, note_count: 123456 },
    });

    const search = page.getByTestId("search-input");
    const searchBox = await search.boundingBox();
    expect(searchBox).not.toBeNull();
    expect(searchBox!.width).toBeGreaterThanOrEqual(160);
    expect(searchBox!.x).toBeGreaterThanOrEqual(0);
    expect(searchBox!.x + searchBox!.width).toBeLessThanOrEqual(390);

    const headerBox = (await page.getByTestId("top-bar").boundingBox())!;
    await search.fill("greet");
    const listbox = page.getByRole("listbox", { name: "Search results" });
    await expect(listbox).toBeVisible();
    await expect(listbox.getByRole("option")).toHaveCount(2);
    await expect(listbox.getByRole("option").first()).toContainText("greet");
    const listBox = (await listbox.boundingBox())!;
    expect(listBox.x).toBeGreaterThanOrEqual(0);
    expect(listBox.x).toBeLessThanOrEqual(8.5);
    expect(listBox.x + listBox.width).toBeGreaterThanOrEqual(381.5);
    expect(listBox.x + listBox.width).toBeLessThanOrEqual(390);
    expect(listBox.y).toBeGreaterThanOrEqual(headerBox.y + headerBox.height - 0.5);
    const longOption = listbox.getByRole("option").nth(1);
    for (const action of ["Detail", "Explore", "Add"]) {
      const button = longOption.getByRole("button", { name: action, exact: true });
      await expect(button).toBeVisible();
      const box = (await button.boundingBox())!;
      expect(box.x).toBeGreaterThanOrEqual(listBox.x);
      expect(box.x + box.width).toBeLessThanOrEqual(listBox.x + listBox.width + 0.5);
    }
    await search.fill("");
    await page.keyboard.press("Escape");

    const controls = await headerControls(page, 390);
    expectPairwiseDisjoint(Object.values(controls), 390);
    const rowOneBottom = Math.max(
      controls.workspace.y + controls.workspace.height,
      controls.perspective.y + controls.perspective.height,
      controls.theme.y + controls.theme.height,
    );
    expect(controls.search.y).toBeGreaterThanOrEqual(rowOneBottom - 0.5);
    expect(Math.abs(controls.scope.y - controls.search.y)).toBeLessThanOrEqual(4);
    await expectNoOverflow(page, "top-bar");

    const footerBox = (await page.getByTestId("status-bar").boundingBox())!;
    const footer = await childBoxes(page, "status-bar");
    expect(footer.length).toBeGreaterThanOrEqual(6);
    expectPairwiseDisjoint(footer, 390);
    expect(footerBox.height).toBeGreaterThan(24);
    for (const chip of footer) {
      expect(chip.y).toBeGreaterThanOrEqual(footerBox.y - 0.5);
      expect(chip.y + chip.height).toBeLessThanOrEqual(footerBox.y + footerBox.height + 0.5);
      expect(chip.height).toBeLessThanOrEqual(24);
    }
    const clipped = await page.getByTestId("status-bar").evaluate((el) => ({
      scrollHeight: el.scrollHeight,
      clientHeight: el.clientHeight,
    }));
    expect(clipped.scrollHeight).toBeLessThanOrEqual(clipped.clientHeight);
    await expectNoOverflow(page, "status-bar");
  });

  test("the Inspector toggle stays reachable by keyboard at 390px", async ({ page }) => {
    await open(page, 390, 844);
    const toggle = page.getByRole("button", { name: "Inspector", exact: true });
    await expect(toggle).toBeVisible();
    const box = await toggle.boundingBox();
    expect(box).not.toBeNull();
    expect(box!.x + box!.width).toBeLessThanOrEqual(390);

    await page.getByTestId("search-input").focus();
    for (let i = 0; i < 40; i += 1) {
      await page.keyboard.press("Tab");
      if (await toggle.evaluate((el) => el === document.activeElement)) break;
    }
    await expect(toggle).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(toggle).toHaveAttribute("aria-expanded", "true");
    await expect(page.getByRole("complementary", { name: "Inspector" })).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(page.getByRole("complementary", { name: "Inspector" })).toBeHidden();
    await expect(toggle).toBeFocused();
  });

  for (const [width, height] of [
    [768, 1024],
    [1280, 800],
  ] as const) {
    test(`${width}px keeps a single-row header, a 24px footer and a wide search`, async ({ page }) => {
      await open(page, width, height);
      const header = await page.getByTestId("top-bar").boundingBox();
      expect(header!.height).toBe(48);
      const footer = await page.getByTestId("status-bar").boundingBox();
      expect(footer!.height).toBe(24);
      const controls = await headerControls(page, width);
      expect(controls.search.width).toBeGreaterThanOrEqual(150);
      expectPairwiseDisjoint(Object.values(controls), width);
      const centre = header!.y + header!.height / 2;
      for (const [name, box] of Object.entries(controls)) {
        expect(Math.abs(box.y + box.height / 2 - centre), `${name} shares the header row`).toBeLessThanOrEqual(4);
      }
      expectPairwiseDisjoint(await childBoxes(page, "status-bar"), width);
      await expectNoOverflow(page, "top-bar");
      await expectNoOverflow(page, "status-bar");
    });
  }
});

// nw-1127: with a symbol selected the breadcrumb collapsed into a stack of
// one-word lines at 390/414px and the Inspector toggle clipped at 360px.
test.describe("Narrow layout with a selected symbol (nw-1127)", () => {
  for (const width of [360, 390, 414]) {
    test(`${width}px keeps the breadcrumb on one line clear of the toolbar`, async ({ page }) => {
      await page.route("**/api/v1/search?**", (route) => route.fulfill({ json: [] }));
      await open(page, width, 844, {}, "/?mode=context&node=sym%3Anarrow%3Agreet&kind=Function");
      const nav = page.getByRole("navigation", { name: "Scene breadcrumbs" });
      await expect(nav).toBeVisible();
      // The selection crumb proves a symbol is selected.
      await expect(nav.locator("button")).toHaveCount(2);
      await expect(nav.locator("span.truncate")).toHaveCount(1);
      await page.evaluate(() =>
        Promise.race([document.fonts.ready, new Promise((resolve) => setTimeout(resolve, 3000))]),
      );

      const crumbs = await nav.evaluate((el) =>
        Array.from(el.children).map((c) => {
          const r = c.getBoundingClientRect();
          return { x: r.x, y: r.y, width: r.width, height: r.height };
        }),
      );
      const navBox = (await nav.boundingBox())!;
      // One crumb row is 28px tall (h-7); a stack would be several rows.
      expect(navBox.height, "breadcrumb is a single row").toBeLessThanOrEqual(30);
      const toolbar = nav.locator("xpath=ancestor::header[1]");
      const buttons = await toolbar.getByRole("button").evaluateAll((els) =>
        els
          .filter((el) => !el.closest('nav[aria-label="Scene breadcrumbs"]'))
          .map((el) => {
            const r = el.getBoundingClientRect();
            return { x: r.x, y: r.y, width: r.width, height: r.height };
          }),
      );
      expect(buttons.length).toBeGreaterThanOrEqual(6);
      expectPairwiseDisjoint([...crumbs, ...buttons], width);

      const toggle = page.getByRole("button", { name: "Inspector", exact: true });
      await expect(toggle).toBeVisible();
      const toggleBox = (await toggle.boundingBox())!;
      expect(toggleBox.x + toggleBox.width).toBeLessThanOrEqual(width);
      await expectNoOverflow(page, "top-bar");
    });
  }
});
