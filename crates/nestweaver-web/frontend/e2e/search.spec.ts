import { test, expect } from "@playwright/test";
import { execFile } from "node:child_process";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { promisify } from "node:util";
import { clickSearchAction } from "./searchActions";
import { decodedReplyCount, installDeliveryReceipts, waitForDecodedReply } from "./deliveryBarriers";

function symbolPayload(hit: {
  uid: string;
  name: string;
  kind: string;
  file_path: string;
  start_line: number;
}) {
  return {
    symbol: {
      uid: hit.uid,
      name: hit.name,
      kind: hit.kind,
      repo_uid: "repo:test",
      file_path: hit.file_path,
      start_line: hit.start_line,
      signature: null,
      summary: null,
      pagerank_score: 0,
    },
    callers: [],
    callees: [],
  };
}

test.describe("Search Flow", () => {
  test("real title fallback opens the note and search recovers (nw-935)", async ({ page, request }) => {
    test.setTimeout(90_000);
    const fixture = JSON.parse(process.env.NESTWEAVER_UI_SOURCE_FIXTURE ?? "null") as {
      binary: string; db: string; pidfile: string; pid: number;
    } | null;
    if (!fixture) throw new Error("missing owned release_ui.py fixture");
    const run = promisify(execFile);
    const assertOwner = async () => {
      expect(Number(await readFile(fixture.pidfile, "utf8"))).toBe(fixture.pid);
    };
    await assertOwner();
    const vault = await mkdtemp(join(dirname(fixture.db), "nw935-vault-"));
    const file = "fallback-query-witness.md";
    const body = "Indexed search fallback witness.";
    let added = false;
    try {
      await writeFile(join(vault, file), `---\ntitle: "title:*"\n---\n\n${body}\n`);
      await run(fixture.binary, ["brain", "add", vault, "--db", fixture.db], { timeout: 30_000 });
      added = true;
      await assertOwner();

      const query = new URLSearchParams({ q: "title:*", limit: "1" });
      const reply = await request.get(`/api/v1/brain/search?${query}`);
      expect(reply.ok(), await reply.text()).toBe(true);
      const rows = await reply.json();
      expect(rows).toEqual([{
        uid: expect.stringMatching(/^note:/),
        kind: "Note",
        title: "title:*",
        vault_uid: expect.stringMatching(/^vlt:/),
        file_path: file,
        score: expect.any(Number),
      }]);
      const errors: string[] = [];
      page.on("pageerror", (error) => errors.push(error.message));
      await page.goto("/?workspace=all&representation=table");
      await expect(page.getByRole("table").getByRole("row").nth(1)).toBeVisible({ timeout: 15_000 });
      const input = page.getByTestId("search-input");
      const dropdown = page.getByRole("listbox", { name: "Search results" });
      await input.fill("title:*");
      const row = dropdown.getByRole("option").filter({ hasText: file });
      await expect(row.getByRole("img", { name: "Note", exact: true })).toBeVisible();
      await expect(row).toContainText(rows[0].score.toFixed(2));
      await clickSearchAction(page, row, "Detail");
      await expect(page.getByRole("complementary", { name: "Source and note evidence" })).toContainText(body);
      await expect(input).toHaveValue("title:*");
      await expect(dropdown).toBeHidden();
      await input.fill("greet");
      await expect(dropdown.getByRole("option").filter({ hasText: "greet" }).first()).toBeVisible();
      expect(errors).toEqual([]);
    } finally {
      if (added) {
        await assertOwner();
        await run(fixture.binary, ["brain", "remove", vault, "--db", fixture.db], { timeout: 30_000 });
        await assertOwner();
      }
      await rm(vault, { recursive: true, force: true });
    }
  });

  test("note search omits malformed peer scores without losing the result (nw-935)", async ({ page }) => {
    const errors: string[] = [];
    page.on("pageerror", (error) => errors.push(error.message));
    await page.route("**/api/v1/search?**", (route) => route.fulfill({ json: [] }));
    await page.route("**/api/v1/brain/search?**", (route) => route.fulfill({
      json: ["missing", "string", "numeric"].map((key) => ({
        uid: `note:test:${key}`,
        kind: "Note",
        title: `Peer note ${key}`,
        file_path: `${key}.md`,
        vault_uid: "vlt:test",
        ...(key === "string" ? { score: "badscore" } : key === "numeric" ? { score: 1.25 } : {}),
      })),
    }));
    await page.goto("/?workspace=all&representation=table");
    await expect(page.getByRole("table").getByRole("row").nth(1)).toBeVisible({ timeout: 15_000 });
    await page.getByTestId("search-input").fill("peer note");
    const dropdown = page.getByRole("listbox", { name: "Search results" });
    for (const key of ["missing", "string", "numeric"]) {
      const row = dropdown.getByRole("option").filter({ hasText: `${key}.md` });
      await expect(row).toContainText(`Peer note ${key}`);
      if (key === "numeric") {
        await expect(row).toContainText("1.25");
      } else {
        await expect(row).not.toContainText(/0\.00|NaN|badscore/);
      }
    }
    expect(errors).toEqual([]);
  });

  test("search exposes readable kind names and duplicate note paths (nw-536)", async ({ page }) => {
    const kinds = ["Constant", "struct", "type_alias", "FutureKind", null];
    await page.route("**/api/v1/search?**", (route) => route.fulfill({
      json: kinds.map((kind, index) => ({
        uid: `sym:test:kind-${index}`, name: `kindHit${index}`, kind,
        file_path: `src/file-${index}.ts`, start_line: 1,
      })),
    }));
    await page.route("**/api/v1/brain/search?**", (route) => route.fulfill({
      json: ["north", "south"].map((folder) => ({
        uid: `note:test:${folder}`, kind: "note", title: "Shared decision",
        vault_uid: "vlt:test", file_path: `${folder}/decision.md`, score: 1.25,
      })),
    }));
    await page.goto("/?workspace=all&representation=table");
    await expect(page.getByRole("table").getByRole("row").nth(1)).toBeVisible({ timeout: 15_000 });
    await page.getByTestId("search-input").fill("kindHit");
    const dropdown = page.getByRole("listbox");
    await expect(dropdown.getByRole("option").filter({ hasText: "kindHit0" })).toBeVisible({ timeout: 15_000 });
    for (const [index, label] of ["Constant", "Struct", "Type alias", "Future Kind", "Unknown kind"].entries()) {
      const row = dropdown.getByRole("option").filter({ hasText: `kindHit${index}` });
      await expect(row.getByRole("img", { name: label, exact: true })).toBeVisible();
    }
    for (const folder of ["north", "south"]) {
      const row = dropdown.getByRole("option").filter({ hasText: `${folder}/decision.md` });
      await expect(row.getByRole("img", { name: "Note", exact: true })).toBeVisible();
      await expect(row).toMatchAriaSnapshot(`- option /Shared decision.*1[.]25.*${folder}[/]decision[.]md/`);
    }
  });

  test("search via API returns results for known symbol", async ({ request }) => {
    const response = await request.get("/api/v1/search?q=greet");
    expect(response.ok()).toBeTruthy();
    const body = await response.json();
    expect(body.length).toBeGreaterThan(0);
    expect(body.some((r: { name: string }) => r.name.toLowerCase().includes("greet"))).toBe(true);
  });

  test("search via UI shows results", async ({ page }) => {
    await page.goto("/");
    await expect(page.getByTestId("control-dock")).toBeVisible({
      timeout: 15_000,
    });

    const searchInput = page.getByTestId("search-input");
    await searchInput.fill("greet");
    await expect(
      page.getByRole("listbox").getByRole("option").filter({ hasText: "greet" }).first(),
    ).toBeVisible({ timeout: 10_000 });
  });

  test("search with no results shows empty state", async ({ request }) => {
    const response = await request.get("/api/v1/search?q=zzz_nonexistent_symbol_zzz");
    expect(response.ok()).toBeTruthy();
    const body = await response.json();
    expect(body).toEqual([]);
  });

  test("symbol detail loads when clicking a result", async ({ page }) => {
    await page.goto("/");
    const dock = page.getByTestId("control-dock");
    await expect(dock).toBeVisible({ timeout: 15_000 });

    // Panels mode is the default; the detail panel is already visible

    const searchInput = page.locator('[data-testid="search-input"]');
    await searchInput.waitFor({ timeout: 10_000 });
    await searchInput.fill("greet");
    const dropdown = page.locator('[role="listbox"]');
    const firstResult = dropdown.locator('[role="option"]').first();
    await firstResult.waitFor({ timeout: 10_000 });
    await firstResult.dblclick();
    await expect(
      page.locator('[data-testid="detail-panel"]')
    ).toBeVisible({ timeout: 10_000 });
  });

  test("Code only omits brain search and Notes only omits code search", async ({ page }) => {
    const codeUrls: string[] = [];
    const brainUrls: string[] = [];
    await page.route("**/api/v1/search?**", async (route) => {
      codeUrls.push(route.request().url());
      await route.continue();
    });
    await page.route("**/api/v1/brain/search?**", async (route) => {
      brainUrls.push(route.request().url());
      await route.continue();
    });

    await page.goto("/");
    await expect(page.getByTestId("control-dock")).toBeVisible({ timeout: 15_000 });

    await page.getByLabel("Search filter").click();
    await page.getByRole("option", { name: "Code only" }).click();
    await page.getByTestId("search-input").fill("greet");
    await expect(
      page.getByRole("listbox").getByRole("option").first(),
    ).toBeVisible({ timeout: 10_000 });
    await expect.poll(() => codeUrls.length).toBeGreaterThan(0);
    expect(brainUrls).toEqual([]);

    codeUrls.length = 0;
    brainUrls.length = 0;
    await page.getByLabel("Search filter").click();
    await page.getByRole("option", { name: "All" }).click();
    await expect.poll(() => codeUrls.length).toBeGreaterThan(0);
    await expect.poll(() => brainUrls.length).toBeGreaterThan(0);

    codeUrls.length = 0;
    brainUrls.length = 0;
    await page.getByLabel("Search filter").click();
    await page.getByRole("option", { name: "Notes only" }).click();
    await expect.poll(() => brainUrls.length).toBeGreaterThan(0);
    expect(codeUrls).toEqual([]);
  });

  test("rapid Detail follows the newly selected symbol", async ({ page }) => {
  // nw-irf1: selecting an option and sweeping the pointer to the toolbar costs
  // about a dozen frame-gated round trips; the animated e2e graph renders at a
  // few frames per second in headless software GL on a loaded host.
  test.setTimeout(60_000);
    const first = {
      uid: "sym:a.ts:First",
      name: "First",
      kind: "Function",
      file_path: "a.ts",
      start_line: 14,
    };
    const second = {
      uid: "sym:b.ts:Second",
      name: "Second",
      kind: "Function",
      file_path: "b.ts",
      start_line: 22,
    };

    await page.route("**/api/v1/search?**", async (route) => {
      const q = new URL(route.request().url()).searchParams.get("q") ?? "";
      const hit = q.toLowerCase().includes("second") ? second : first;
      await route.fulfill({ json: [hit] });
    });
    await page.route("**/api/v1/brain/search?**", async (route) => {
      await route.fulfill({ json: [] });
    });
    await page.route("**/api/v1/symbol/**", async (route) => {
      const uid = decodeURIComponent(route.request().url().split("/symbol/")[1] ?? "");
      const hit = uid.includes("Second") ? second : first;
      if (hit === first) {
        await new Promise((resolve) => setTimeout(resolve, 750));
      }
      await route.fulfill({ json: symbolPayload(hit) });
    });

    await page.goto("/");
    await expect(page.getByTestId("control-dock")).toBeVisible({ timeout: 15_000 });

    const searchInput = page.getByTestId("search-input");
    await searchInput.fill("First");
    const firstOption = page.getByRole("listbox").getByRole("option").filter({ hasText: "First" });
    await expect(firstOption).toBeVisible({ timeout: 10_000 });
    await clickSearchAction(page, firstOption, "Detail");

    await searchInput.fill("Second");
    const secondOption = page.getByRole("listbox").getByRole("option").filter({ hasText: "Second" });
    await expect(secondOption).toBeVisible({ timeout: 10_000 });
    await clickSearchAction(page, secondOption, "Detail");

    await expect
      .poll(() => new URL(page.url()).searchParams.get("node"))
      .toBe(second.uid);
    await expect(page.getByRole("complementary", { name: "Source and note evidence" })).toContainText(
      "Second",
    );
  });

  test("clicking Detail dismisses the search dropdown (nw-532)", async ({ page }) => {
    await page.goto("/");
    await expect(page.getByTestId("control-dock")).toBeVisible({ timeout: 15_000 });

    const searchInput = page.getByTestId("search-input");
    await searchInput.fill("greet");
    const dropdown = page.getByRole("listbox");
    const firstOption = dropdown.getByRole("option").first();
    await expect(firstOption).toBeVisible({ timeout: 10_000 });
    await clickSearchAction(page, firstOption, "Detail");

    // Detail should dismiss the dropdown immediately, not leave it open
    // intercepting clicks on the Graph/Table/Matrix/JSON views underneath.
    await expect(dropdown).toBeHidden();
  });

  test("Escape closes the search overlay without clearing the selection; a second Escape then clears it (nw-532)", async ({
    page,
  }) => {
    await page.goto("/");
    await expect(page.getByTestId("control-dock")).toBeVisible({ timeout: 15_000 });

    const searchInput = page.getByTestId("search-input");
    const dropdown = page.getByRole("listbox");
    const evidencePanel = page.getByRole("complementary", { name: "Source and note evidence" });

    // Select a node via search (this closes the dropdown, same as clicking
    // "Explore" or a result row does today).
    await searchInput.fill("greet");
    const firstOption = dropdown.getByRole("option").first();
    await expect(firstOption).toBeVisible({ timeout: 10_000 });
    await firstOption.dblclick();
    await expect
      .poll(() => new URL(page.url()).searchParams.get("node"))
      .not.toBeNull();
    const selectedUid = new URL(page.url()).searchParams.get("node");
    await expect(evidencePanel).not.toContainText("No selection");

    // Reopen the search dropdown (e.g. looking something else up) without
    // picking a result from it — a node stays selected underneath an open
    // search overlay, the exact state the bug report reproduced from.
    await searchInput.fill("greet");
    await expect(dropdown).toBeVisible({ timeout: 10_000 });

    // Escape must close the overlay, not the selection underneath it.
    await page.keyboard.press("Escape");
    await expect(dropdown).toBeHidden();
    await expect(evidencePanel).not.toContainText("No selection");
    expect(new URL(page.url()).searchParams.get("node")).toBe(selectedUid);

    // Counterweight: Escape still clears the selection once nothing else
    // (search, perspectives, etc.) is open to consume it.
    await page.keyboard.press("Escape");
    await expect(evidencePanel).toContainText("No selection");
  });

  test("Escape closes the dropdown left open by Add without clearing the selection it made (nw-532)", async ({
    page,
  }) => {
    await page.goto("/");
    await expect(page.getByTestId("control-dock")).toBeVisible({ timeout: 15_000 });

    const searchInput = page.getByTestId("search-input");
    const dropdown = page.getByRole("listbox");
    const evidencePanel = page.getByRole("complementary", { name: "Source and note evidence" });

    // "Add" (unlike "Detail") selects the result and deliberately leaves the
    // dropdown open — the exact repro from the bug report: focus lands on a
    // non-form "Add" button while the dropdown, and the selection it just
    // made, both stay live.
    await searchInput.fill("greet");
    const firstOption = dropdown.getByRole("option").first();
    await expect(firstOption).toBeVisible({ timeout: 10_000 });
    await clickSearchAction(page, firstOption, "Add");

    await expect
      .poll(() => new URL(page.url()).searchParams.get("node"))
      .not.toBeNull();
    const selectedUid = new URL(page.url()).searchParams.get("node");
    await expect(evidencePanel).not.toContainText("No selection");
    await expect(dropdown).toBeVisible();

    // Escape must close the dropdown left open by Add without dropping the
    // selection Add just made — this is the path a render-cycle-later state
    // gate cannot reliably cover, because both the overlay-close handler and
    // the global deselect handler fire on this same keypress.
    await page.keyboard.press("Escape");
    await expect(dropdown).toBeHidden();
    await expect(evidencePanel).not.toContainText("No selection");
    expect(new URL(page.url()).searchParams.get("node")).toBe(selectedUid);
  });

  test("Escape with nothing selected still closes the search dropdown (nw-532 counterweight)", async ({
    page,
  }) => {
    await page.goto("/");
    await expect(page.getByTestId("control-dock")).toBeVisible({ timeout: 15_000 });

    const searchInput = page.getByTestId("search-input");
    await searchInput.fill("greet");
    const dropdown = page.getByRole("listbox");
    await expect(dropdown).toBeVisible({ timeout: 10_000 });

    await page.keyboard.press("Escape");
    await expect(dropdown).toBeHidden();
  });

  test("Escape closes the Perspectives popover without clearing the selection (nw-532)", async ({
    page,
  }) => {
    await page.goto("/");
    await expect(page.getByTestId("control-dock")).toBeVisible({ timeout: 15_000 });

    const searchInput = page.getByTestId("search-input");
    const dropdown = page.getByRole("listbox");
    const evidencePanel = page.getByRole("complementary", { name: "Source and note evidence" });

    // Select a node first (search closes itself on Explore).
    await searchInput.fill("greet");
    const firstOption = dropdown.getByRole("option").first();
    await expect(firstOption).toBeVisible({ timeout: 10_000 });
    await firstOption.dblclick();
    await expect
      .poll(() => new URL(page.url()).searchParams.get("node"))
      .not.toBeNull();
    const selectedUid = new URL(page.url()).searchParams.get("node");
    await expect(evidencePanel).not.toContainText("No selection");

    // Open the Perspectives popover — focus lands on its toggle button, a
    // non-form element, the same shape of repro the bug report described
    // ("Same when dismissing Perspectives").
    const perspectivesButton = page.getByRole("button", { name: "Perspectives" });
    await perspectivesButton.click();
    const saveCurrentView = page.getByRole("button", { name: "Save current view" });
    await expect(saveCurrentView).toBeVisible();

    // Escape must close the popover, not the selection underneath it.
    await page.keyboard.press("Escape");
    await expect(saveCurrentView).toBeHidden();
    await expect(evidencePanel).not.toContainText("No selection");
    expect(new URL(page.url()).searchParams.get("node")).toBe(selectedUid);

    // Counterweight: with no overlay open, Escape still clears the selection.
    await page.keyboard.press("Escape");
    await expect(evidencePanel).toContainText("No selection");
  });
});

// nw-021: selecting evidence must not replace the current analysis scene.
test("Detail preserves scene identities, lens and representation while Explore and Add navigate", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto("/?representation=json");
  const json = page.getByRole("region", { name: "JSON result", exact: true }).locator("code");
  await expect(json).toBeVisible({ timeout: 15_000 });
  const read = async () => JSON.parse((await json.textContent()) ?? "{}");
  await expect.poll(async () => (await read()).graph.nodes.length).toBeGreaterThan(0);
  const before = await read();
  await page.getByTestId("search-input").fill("greet");
  const results = page.getByRole("listbox", { name: "Search results" });
  const option = results.getByRole("option").first();
  await expect(option).toBeVisible();
  await clickSearchAction(page, option, "Detail");
  await expect(results).toBeHidden();
  await expect.poll(async () => (await read()).selected_node.uid).not.toBeNull();
  const after = await read();
  expect(after.graph.nodes.map((n: { uid: string }) => n.uid).sort()).toEqual(
    before.graph.nodes.map((n: { uid: string }) => n.uid).sort(),
  );
  expect(after.graph.edges).toEqual(before.graph.edges);
  expect(after.active_lens).toEqual(before.active_lens);
  expect(after.representation).toBe("json");
  await expect(page.getByRole("complementary", { name: "Source and note evidence" })).toContainText("greet");

  // The input kept focus through Detail, so refocus it afresh to reopen.
  await page.getByTestId("search-input").blur();
  await page.getByTestId("search-input").focus();
  await expect(results).toBeVisible();
  await clickSearchAction(page, option, "Explore");
  await expect(results).toBeHidden();
  await expect.poll(() => new URL(page.url()).searchParams.get("mode")).toBe("context");
  await expect.poll(async () => (await read()).active_lens.lens).toBe("context");
  await page.getByTestId("search-input").fill("releaseA");
  await expect(option).toContainText("releaseA");
  await clickSearchAction(page, option, "Add");
  await expect(results).toBeVisible();
  await expect.poll(async () => (await read()).active_lens.lens).toBe("search");
  await expect.poll(async () => (await read()).graph.nodes.some((n: { label: string }) => n.label === "releaseA")).toBe(true);
});

test("Enter, Shift+Enter and Alt+Enter act on the active option while focus stays in the input (nw-irf1)", async ({ page }) => {
  await page.goto("/?representation=json");
  const json = page.getByRole("region", { name: "JSON result", exact: true }).locator("code");
  const read = async () => JSON.parse((await json.textContent()) ?? "{}");
  await expect.poll(async () => (await read()).graph.nodes.length).toBeGreaterThan(0);
  const before = await read();
  const input = page.getByTestId("search-input");
  const results = page.getByRole("listbox", { name: "Search results" });
  const option = results.getByRole("option").filter({ hasText: "releaseA" }).first();
  const seeds = () => new URL(page.url()).searchParams.get("seeds")?.split(",") ?? [];
  await input.fill("releaseA");
  await expect(option).toBeVisible();
  // A click selects the option (hover only highlights).
  await option.click();
  await expect(option).toHaveAttribute("aria-selected", "true");

  await input.press("Shift+Enter");
  await expect(results).toBeHidden();
  await expect(input).toHaveValue("releaseA");
  await expect(input).toBeFocused();
  await expect(page.getByRole("complementary", { name: "Source and note evidence" })).toContainText("releaseA");
  expect((await read()).active_lens).toEqual(before.active_lens);

  await input.blur();
  await input.focus();
  await expect(option).toBeVisible();
  // A click selects the option (hover only highlights).
  await option.click();
  await expect(option).toHaveAttribute("aria-selected", "true");
  const addedUid = (await option.getAttribute("data-uid"))!;
  expect(seeds()).not.toContain(addedUid);
  await input.press("Alt+Enter");
  await expect(results).toBeVisible();
  await expect(input).toHaveValue("releaseA");
  await expect(input).toBeFocused();
  await expect.poll(seeds).toContain(addedUid);

  await input.fill("releaseB");
  const nextOption = results.getByRole("option").filter({ hasText: "releaseB" }).first();
  await expect(nextOption).toBeVisible();
  const exploredUid = (await nextOption.getAttribute("data-uid"))!;
  await nextOption.click();
  await expect(nextOption).toHaveAttribute("aria-selected", "true");
  await input.press("Enter");
  await expect(results).toBeHidden();
  await expect(input).toHaveValue("");
  await expect.poll(seeds).toEqual([exploredUid]);
});

test("committed refresh updates held evidence and search without reopening a dismissed dropdown", async ({ page }) => {
  let committed = false;
  const events = { pending: "" };
  await page.route("**/api/v1/events", (route) => {
    const body = `retry: 200\n${events.pending}\n`;
    events.pending = "";
    return route.fulfill({ contentType: "text/event-stream", body });
  });
  const hit = () => ({ uid: "sym:held:identity", name: committed ? "Held committed name" : "Held previous name",
    kind: "Function", file_path: "held.ts", start_line: 12 });
  await page.route("**/api/v1/search?**", (route) => route.fulfill({ json: [hit()] }));
  await page.route("**/api/v1/brain/search?**", (route) => route.fulfill({ json: [] }));
  await page.route("**/api/v1/symbol/**", (route) => route.fulfill({ json: symbolPayload(hit()) }));
  await page.goto("/?representation=json");
  const json = page.getByRole("region", { name: "JSON result", exact: true }).locator("code");
  await expect(json).toBeVisible({ timeout: 15_000 });
  await expect.poll(async () => JSON.parse((await json.textContent()) ?? "{}").graph.nodes.length).toBeGreaterThan(0);
  await page.getByTestId("search-input").fill("Held");
  const dropdown = page.getByRole("listbox", { name: "Search results" });
  await expect(dropdown).toContainText("Held previous name");
  await clickSearchAction(page, dropdown.getByRole("option").first(), "Detail");
  const evidence = page.getByRole("complementary", { name: "Source and note evidence" });
  await expect(evidence).toContainText("Held previous name");
  committed = true;
  events.pending = "event: graph:updated\ndata: {}\n\nevent: full_refresh\ndata: {}\n\n";
  await expect(evidence).toContainText("Held committed name");
  await expect(dropdown).toBeHidden();
  await expect.poll(() => new URL(page.url()).searchParams.get("node")).toBe("sym:held:identity");
  await expect(page.getByRole("tab", { name: "JSON representation", exact: true })).toHaveAttribute("aria-selected", "true");
  await page.getByTestId("search-input").blur();
  await page.getByTestId("search-input").focus();
  await expect(dropdown).toContainText("Held committed name");
  await expect(dropdown).not.toContainText("Held previous name");
});


for (const mode of ["local", "impact"] as const) {
  test(`Detail inspects evidence without reanchoring a held ${mode} scene`, async ({ page, request }) => {
    const lookup = async (name: string) => {
      const response = await request.get(`/api/v1/search?q=${name}&limit=8`);
      expect(response.ok()).toBe(true);
      const rows = await response.json() as { uid: string; name: string; kind: string }[];
      const hit = rows.find((row) => row.name === name);
      expect(hit, `real fixture has ${name}`).toBeDefined();
      return hit!;
    };
    const anchor = await lookup("releaseA");
    const inspected = await lookup("releaseB");
    const added = await lookup("releaseC");
    expect(inspected.uid).not.toBe(anchor.uid);
    const detailResponse = await request.get(`/api/v1/symbol/${encodeURIComponent(inspected.uid)}`);
    expect(detailResponse.ok()).toBe(true);
    const detail = await detailResponse.json() as { symbol: { repo_uid: string } };
    const catalogResponse = await request.get("/api/v1/workspaces");
    expect(catalogResponse.ok()).toBe(true);
    const catalog = await catalogResponse.json() as { workspaces: { id: string; uid?: string; type: string; label: string }[] };
    const repo = catalog.workspaces.find((entry) => entry.type === "repo" && entry.uid === detail.symbol.repo_uid);
    const all = catalog.workspaces.find((entry) => entry.id === "all");
    expect(repo, "real workspace catalog contains the inspected symbol's repository").toBeDefined();
    expect(all).toBeDefined();
    const events = { pending: "" };
    await page.route("**/api/v1/events", (route) => {
      const body = `retry: 200\n${events.pending}\n`;
      events.pending = "";
      return route.fulfill({ status: 200, contentType: "text/event-stream", body });
    });
    const sceneCalls: { target: string; depth?: string | null; confidence?: string | null }[] = [];
    await page.route("**/api/v1/brain/context", async (route) => {
      if (mode === "local") sceneCalls.push({ target: (route.request().postDataJSON() as { seeds: string[] }).seeds[0] });
      await route.continue();
    });
    await page.route("**/api/v1/impact/**", async (route) => {
      const url = new URL(route.request().url());
      if (mode === "impact") sceneCalls.push({ target: decodeURIComponent(url.pathname.slice("/api/v1/impact/".length)),
        depth: url.searchParams.get("depth"), confidence: url.searchParams.get("confidence") });
      await route.continue();
    });
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.goto(`/?mode=${mode}&node=${encodeURIComponent(anchor.uid)}&kind=${anchor.kind}&seeds=${encodeURIComponent(anchor.uid)}&representation=json&depth=2&confidence=0.5`);
    const json = page.getByRole("region", { name: "JSON result", exact: true }).locator("code");
    await expect(json).toBeVisible({ timeout: 15_000 });
    const read = async () => JSON.parse((await json.textContent()) ?? "{}");
    await expect.poll(async () => {
      const scene = await read();
      return scene.active_lens.targetUid === anchor.uid && scene.graph.nodes.some((n: { uid: string }) => n.uid === anchor.uid);
    }, { timeout: 15_000 }).toBe(true);
    if (mode === "local") await expect(page.getByRole("status", { name: "Local result state", exact: true })).toContainText(/nodes/);
    if (mode === "impact") expect(sceneCalls.at(-1)).toMatchObject({ target: anchor.uid, depth: "2", confidence: "0.5" });
    const before = await read();
    const initialCalls = sceneCalls.length;
    await page.getByTestId("search-input").fill(inspected.name);
    const results = page.getByRole("listbox", { name: "Search results" });
    const option = results.getByRole("option").filter({ hasText: inspected.name }).first();
    await expect(option).toBeVisible();
    await clickSearchAction(page, option, "Detail");
    await expect(results).toBeHidden();
    await expect(page.getByRole("complementary", { name: "Source and note evidence" })).toContainText(inspected.name);
    await expect.poll(async () => (await read()).selected_node.uid).toBe(inspected.uid);
    const after = await read();
    expect(after.graph.nodes.map((n: { uid: string }) => n.uid).sort()).toEqual(before.graph.nodes.map((n: { uid: string }) => n.uid).sort());
    expect(after.graph.edges).toEqual(before.graph.edges);
    expect(after.active_lens).toEqual(before.active_lens);
    expect(after.representation).toBe("json");
    expect(sceneCalls.slice(initialCalls).some((call) => call.target === inspected.uid)).toBe(false);

    const refreshStart = sceneCalls.length;
    const refreshed = page.waitForResponse((response) => mode === "local"
      ? new URL(response.url()).pathname === "/api/v1/brain/context" && (response.request().postDataJSON() as { seeds: string[] }).seeds[0] === anchor.uid
      : new URL(response.url()).pathname === `/api/v1/impact/${encodeURIComponent(anchor.uid)}`);
    events.pending = "event: graph:updated\ndata: {}\n\n";
    const refreshResponse = await refreshed;
    expect(refreshResponse.ok()).toBe(true);
    await refreshResponse.finished();
    await expect.poll(async () => (await read()).graph.nodes.length).toBeGreaterThan(0);
    const committed = await read();
    expect(committed.active_lens).toEqual(before.active_lens);
    expect(committed.selected_node.uid).toBe(inspected.uid);
    expect(committed.graph.nodes.map((n: { uid: string }) => n.uid).sort()).toEqual(before.graph.nodes.map((n: { uid: string }) => n.uid).sort());
    expect(sceneCalls.slice(refreshStart).every((call) => call.target === anchor.uid)).toBe(true);
    if (mode === "impact") expect(sceneCalls.at(-1)).toMatchObject({ depth: "2", confidence: "0.5" });
    await expect(results).toBeHidden();

    // Workspace navigation discards the inspection exception, including on return to All.
    for (const workspace of [repo!, all!]) {
      await page.getByLabel("Workspace", { exact: true }).click();
      await page.getByRole("option").filter({ has: page.getByText(workspace.label, { exact: true }) }).click();
      await expect.poll(async () => {
        const scene = await read();
        return scene._meta.workspace_id === workspace.id && scene.active_lens.targetUid === inspected.uid &&
          scene.graph.nodes.some((n: { uid: string }) => n.uid === inspected.uid);
      }, { timeout: 15_000 }).toBe(true);
      expect((await read()).selected_node.uid).toBe(inspected.uid);
      expect(sceneCalls.at(-1)?.target).toBe(inspected.uid);
    }

    // Counterweights: navigation actions still replace or extend the context seeds.
    await page.getByTestId("search-input").focus();
    await expect(option).toBeVisible();
    await clickSearchAction(page, option, "Explore");
    await expect(results).toBeHidden();
    await expect.poll(() => new URL(page.url()).searchParams.get("mode")).toBe("context");
    await expect.poll(async () => (await read()).active_lens.targetUid).toBe(inspected.uid);
    await page.getByTestId("search-input").fill(added.name);
    await clickSearchAction(page, results.getByRole("option").filter({ hasText: added.name }).first(), "Add");
    await expect.poll(() => new URL(page.url()).searchParams.get("seeds")?.split(",")).toEqual([inspected.uid, added.uid]);
    await expect.poll(async () => (await read()).graph.nodes.some((n: { uid: string }) => n.uid === added.uid)).toBe(true);

    if (mode === "impact") {
      // A fresh deep link must still apply the full target/depth/confidence query.
      await page.goto(`/?mode=impact&node=${encodeURIComponent(inspected.uid)}&kind=${inspected.kind}&representation=json&depth=4&confidence=0.7`);
      await expect(json).toBeVisible();
      await expect.poll(async () => (await read()).active_lens.targetUid).toBe(inspected.uid);
      await expect.poll(() => sceneCalls.at(-1)).toMatchObject({ target: inspected.uid, depth: "4", confidence: "0.7" });
      await expect.poll(async () => (await read()).graph.nodes.some((n: { uid: string }) => n.uid === inspected.uid)).toBe(true);
    }
  });
}

test("committed Impact refresh publishes graph data while preserving the Related lens", async ({ page, request }) => {
  const response = await request.get("/api/v1/search?q=releaseA&limit=8");
  expect(response.ok()).toBe(true);
  const rows = await response.json() as { uid: string; name: string; kind: string }[];
  const anchor = rows.find((row) => row.name === "releaseA");
  expect(anchor, "real fixture has the Impact target").toBeDefined();
  let committed = false;
  let deliveredRefreshes = 0;
  const refreshedName = "releaseA committed Impact publication";
  await page.route("**/api/v1/impact/**", async (route) => {
    const actual = await route.fetch();
    expect(actual.ok()).toBe(true);
    const body = await actual.json() as { target: { uid: string; name: string }; nodes: { uid: string; name: string }[]; _meta: { trust: unknown } };
    expect(body.target.uid).toBe(anchor!.uid);
    expect(body._meta.trust, "real Impact reply carries trust that Related must not restore").toEqual(expect.any(Object));
    if (committed) {
      // Keep the real backend topology; the marker proves the refreshed reply was published.
      body.target.name = refreshedName;
      body.nodes = body.nodes.map((node) => node.uid === anchor!.uid ? { ...node, name: refreshedName } : node);
      await route.fulfill({ response: actual, json: body });
      deliveredRefreshes += 1;
    } else {
      await route.fulfill({ response: actual });
    }
  });
  const events = { pending: "" };
  await page.route("**/api/v1/events", (route) => {
    const body = `retry: 200\n${events.pending}\n`;
    events.pending = "";
    return route.fulfill({ status: 200, contentType: "text/event-stream", body });
  });
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto(`/?mode=impact&node=${encodeURIComponent(anchor!.uid)}&kind=${anchor!.kind}&representation=json&depth=2&confidence=0.5`);
  const json = page.getByRole("region", { name: "JSON result", exact: true }).locator("code");
  await expect(json).toBeVisible({ timeout: 15_000 });
  const read = async () => JSON.parse((await json.textContent()) ?? "{}");
  await expect.poll(async () => {
    const scene = await read();
    return scene.active_lens.lens === "impact" && scene.active_lens.targetUid === anchor!.uid &&
      scene.graph.nodes.some((node: { uid: string }) => node.uid === anchor!.uid);
  }, { timeout: 15_000 }).toBe(true);
  const impact = await read();
  await page.getByTestId("detail-panel").getByRole("group", { name: "Node actions", exact: true }).first().getByRole("button", { name: "Related", exact: true }).click();
  await expect.poll(async () => (await read()).active_lens.label).toMatch(/^Related to /);
  const related = await read();
  expect(related.active_lens.lens).toBe("search");
  expect(related._meta.trust).toBeNull();
  expect(related._meta.unavailable_reason).toBe("No scene metadata is available; showing current client-side scene state.");
  expect(related.selected_node.uid).toBe(anchor!.uid);
  expect(related.graph.nodes.map((node: { uid: string }) => node.uid).sort()).toEqual(impact.graph.nodes.map((node: { uid: string }) => node.uid).sort());
  expect(related.graph.edges).toEqual(impact.graph.edges);
  expect(new URL(page.url()).searchParams.get("mode")).toBe("impact");

  committed = true;
  events.pending = "event: graph:updated\ndata: {}\n\n";
  await expect.poll(() => deliveredRefreshes).toBeGreaterThan(0);
  await expect.poll(async () => (await read()).graph.nodes.some((node: { uid: string; label: string }) =>
    node.uid === anchor!.uid && node.label === refreshedName), { timeout: 15_000 }).toBe(true);
  const after = await read();
  expect(after.active_lens).toEqual(related.active_lens);
  expect(after._meta.trust).toBe(related._meta.trust);
  expect(after._meta.unavailable_reason).toBe(related._meta.unavailable_reason);
  expect(after.selected_node).toEqual(related.selected_node);
  expect(after.representation).toBe(related.representation);
  expect(after.graph.nodes.map((node: { uid: string }) => node.uid).sort()).toEqual(related.graph.nodes.map((node: { uid: string }) => node.uid).sort());
  expect(after.graph.edges).toEqual(related.graph.edges);
  expect(new URL(page.url()).searchParams.get("mode")).toBe("impact");
});

for (const lens of ["impact", "related"] as const) {
  test(`Impact refresh HTTP errors belong only to the active Impact lens (${lens})`, async ({ page, request }) => {
    const response = await request.get("/api/v1/search?q=releaseA&limit=8");
    expect(response.ok()).toBe(true);
    const rows = await response.json() as { uid: string; name: string; kind: string }[];
    const anchor = rows.find((row) => row.name === "releaseA");
    expect(anchor).toBeDefined();
    await installDeliveryReceipts(page);
    let fail = false;
    let deliveredErrors = 0;
    const message = "Impact ownership regression witness: temporary HTTP failure";
    await page.route("**/api/v1/impact/**", async (route) => {
      if (fail) {
        await route.fulfill({ status: 503, json: { error: "route_capability", message } });
        deliveredErrors += 1;
      } else {
        const actual = await route.fetch();
        expect(actual.ok()).toBe(true);
        const body = await actual.json() as { _meta: { trust: unknown } };
        expect(body._meta.trust).toEqual(expect.any(Object));
        await route.fulfill({ response: actual });
      }
    });
    const events = { pending: "" };
    await page.route("**/api/v1/events", (route) => {
      const body = `retry: 200\n${events.pending}\n`;
      events.pending = "";
      return route.fulfill({ status: 200, contentType: "text/event-stream", body });
    });
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.goto(`/?mode=impact&node=${encodeURIComponent(anchor!.uid)}&kind=${anchor!.kind}&representation=json&depth=2&confidence=0.5`);
    const json = page.getByRole("region", { name: "JSON result", exact: true }).locator("code");
    const read = async () => JSON.parse((await json.textContent()) ?? "{}");
    await expect.poll(async () => {
      const scene = await read();
      return scene.active_lens?.lens === "impact" && scene.graph.nodes.some((node: { uid: string }) => node.uid === anchor!.uid);
    }, { timeout: 15_000 }).toBe(true);
    if (lens === "related") {
      await page.getByTestId("detail-panel").getByRole("group", { name: "Node actions", exact: true }).first().getByRole("button", { name: "Related", exact: true }).click();
      await expect.poll(async () => (await read()).active_lens.lens).toBe("search");
    }
    const before = await read();
    const path = `/api/v1/impact/${encodeURIComponent(anchor!.uid)}`;
    const decoded = await decodedReplyCount(page, path);
    fail = true;
    events.pending = "event: graph:updated\ndata: {}\n\n";
    await expect.poll(() => deliveredErrors).toBeGreaterThan(0);
    await waitForDecodedReply(page, path, {}, decoded);
    const notifications = page.getByRole("region", { name: "Notifications", exact: true });
    if (lens === "impact") {
      await expect(notifications.getByText(message, { exact: true })).toBeVisible();
      expect((await read())._meta.trust.result).toBe("error");
    } else {
      expect(before._meta.trust).toBeNull();
      await expect(notifications.getByText(message, { exact: true })).toHaveCount(0);
      expect((await read())._meta).toEqual(before._meta);
    }
    const after = await read();
    expect(after.active_lens).toEqual(before.active_lens);
    expect(after.selected_node).toEqual(before.selected_node);
    expect(after.graph.nodes).toEqual(before.graph.nodes);
    expect(after.graph.edges).toEqual(before.graph.edges);
  });
}
