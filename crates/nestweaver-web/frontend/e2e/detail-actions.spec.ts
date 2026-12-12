import { expect, test, type Page } from "@playwright/test";

// nw-531 slice 2: the Details pane showed the node-action strip twice for a
// symbol, note or file (one in DetailPanel, one in the kind detail), and the
// outer one ignored the federation filter. Exactly one strip must show in
// every state, including loading, missing and error.

test.use({ viewport: { width: 1440, height: 900 } });

const FED = { source: "org", freshness: "unknown", read_only: true, source_available: false };
const sym = (uid: string, name: string) => ({
  uid, name, kind: "Function", repo_uid: "repo:fx:r", file_path: "src/a.rs",
  start_line: 1, signature: `fn ${name}()`, summary: null, pagerank_score: 0,
});
const note = (uid: string) => ({
  uid, vault_uid: "vlt:fx:b", file_path: "Tasks/Open.md", title: "Open Tasks",
  note_kind: "General", word_count: 3, pagerank_score: 0,
});

const META = {
  workspace_id: "all",
  workspace_type: "all",
  trust: {
    data_scope: "local-only", federation: "local-only", freshness: "current",
    capability: "local-index", result: "complete", source_confidence: "extracted",
    partial: false, unsupported: [], message: "",
  },
  provenance: [{ source: "fixture", detail: "detail actions fixture" }],
  truncation: { truncated: false },
  continuation: { has_more: false },
};

async function mockApi(page: Page, extra: (page: Page) => Promise<void>) {
  await page.addInitScript(() => {
    window.localStorage.setItem(
      "nestweaver-ui",
      JSON.stringify({ state: { layoutMode: "panels", representationMode: "graph", viewMode: "graph" }, version: 6 }),
    );
  });
  await page.route("**/api/v1/**", (route) =>
    route.fulfill({ json: [] }),
  );
  await page.route("**/api/v1/workspaces", (route) =>
    route.fulfill({
      json: {
        workspaces: [{
          id: "all", type: "all", label: "All workspaces", uid: "all", _meta: META,
          counts: { project_count: 0, repo_count: 1, service_count: 0, vault_count: 1, note_count: 1, symbol_count: 2 },
        }],
        _meta: META,
      },
    }),
  );
  await extra(page);
}

const strips = (page: Page) => page.getByTestId("detail-panel").getByRole("group", { name: "Node actions" });

// Button names in the strip, e.g. "Open source", "Compare" (names carry a label suffix for some).
const names = async (page: Page) =>
  (await strips(page).getByRole("button").evaluateAll((els) => els.map((e) => e.getAttribute("aria-label") ?? ""))).sort();

test("a loaded local symbol shows one strip with every action", async ({ page }) => {
  await mockApi(page, async (p) => {
    await p.route("**/api/v1/symbol/**", (r) =>
      r.fulfill({ json: { symbol: sym("sym:fx:local", "LocalFn"), callers: [], callees: [] } }));
  });
  await page.goto("/?mode=context&node=sym%3Afx%3Alocal&kind=Function");
  await expect(page.getByTestId("detail-panel").getByText("Refs: 0")).toBeVisible({ timeout: 15_000 });
  await expect(strips(page)).toHaveCount(1);
  expect(await names(page)).toEqual(["Ask", "Compare", "Copy link", "Explore", "Impact", "Open source", "Path", "Related", "Trace"]);
  await expect(strips(page).getByRole("button", { name: /^Trace/ })).toBeVisible();
});

test("a missing symbol shows exactly one strip", async ({ page }) => {
  await mockApi(page, async (p) => {
    await p.route("**/api/v1/symbol/**", (r) =>
      r.fulfill({ status: 404, json: { error: "not_found", message: "symbol not found" } }));
  });
  await page.goto("/?mode=context&node=sym%3Afx%3Amissing&kind=Function");
  await expect(page.getByTestId("detail-panel").getByRole("heading", { name: "Node not found" })).toBeVisible({ timeout: 15_000 });
  await expect(strips(page)).toHaveCount(1);
  const all = await strips(page).getByRole("button").all();
  expect(all).toHaveLength(9);
  for (const b of all) await expect(b).toHaveAttribute("aria-disabled", "true");
  const compare = strips(page).getByRole("button", { name: /^Compare/ });
  await expect(compare).toHaveAttribute("aria-disabled", "true");
});

test("a federated symbol shows one strip offering only Impact and Copy link", async ({ page }) => {
  await mockApi(page, async (p) => {
    await p.route("**/api/v1/symbol/**", (r) =>
      r.fulfill({ json: { symbol: sym("sym:org:remote", "RemoteFn"), callers: [], callees: [], _federation: FED } }));
  });
  await page.goto("/?mode=context&node=sym%3Aorg%3Aremote&kind=Function");
  await expect(page.getByTestId("detail-panel").getByText(/Upstream result/)).toBeVisible({ timeout: 15_000 });
  await expect(strips(page)).toHaveCount(1);
  expect(await names(page)).toEqual(["Copy link", "Impact"]);
  const buttons = strips(page).getByRole("button");
  await expect(buttons).toHaveCount(2);
  await expect(strips(page).getByRole("button", { name: /^Impact/ })).toBeVisible();
  await expect(strips(page).getByRole("button", { name: /^Copy link/ })).toBeVisible();
  await expect(strips(page).getByRole("button", { name: /^Open/ })).toHaveCount(0);
});

for (const federated of [false, true]) {
  test(`a ${federated ? "federated " : ""}note shows one strip`, async ({ page }) => {
    const uid = "note:fx:open";
    await mockApi(page, async (p) => {
      await p.route("**/api/v1/brain/note/**", (r) =>
        r.fulfill({
          json: { note: note(uid), headings: [], sections: [], body: "hello", ...(federated ? { _federation: FED } : {}) },
        }));
      await p.route("**/api/v1/brain/backlinks/**", (r) => r.fulfill({ json: [] }));
      await p.route("**/api/v1/brain/unlinked-mentions/**", (r) => r.fulfill({ json: [] }));
    });
    await page.goto(`/?mode=context&node=${encodeURIComponent(uid)}&kind=note`);
    await expect(page.getByTestId("detail-panel").getByText("0 headings")).toBeVisible({ timeout: 15_000 });
    await expect(strips(page)).toHaveCount(1);
  expect(await names(page)).toEqual(federated ? ["Copy link"] : ["Ask", "Compare", "Copy link", "Explore", "Impact, unavailable: Impact requires a symbol node.", "Open note", "Path", "Related", "Trace, unavailable: Trace requires a symbol node."]);
    if (federated) {
      await expect(strips(page).getByRole("button")).toHaveCount(1);
      await expect(strips(page).getByRole("button", { name: /^Copy link/ })).toBeVisible();
    } else {
      await expect(strips(page).getByRole("button", { name: /^Open/ })).toBeVisible();
    }
  });
}

test("a file shows one strip", async ({ page }) => {
  await mockApi(page, async (p) => {
    await p.route("**/api/v1/source?**", (r) =>
      r.fulfill({ json: { file: "src/a.rs", repo: "repo:fx:r", lines: ["fn a() {}"], total_lines: 1 } }));
    await p.route("**/api/v1/symbols/file?**", (r) => r.fulfill({ json: [] }));
  });
  await page.goto("/?mode=context&node=src%2Fa.rs&kind=file");
  await expect(page.getByTestId("detail-panel").getByText("0 symbols")).toBeVisible({ timeout: 15_000 });
  await expect(strips(page)).toHaveCount(1);
  expect(await names(page)).toEqual(["Ask", "Compare", "Copy link", "Explore", "Impact, unavailable: Impact requires a symbol node.", "Open detail", "Path", "Related", "Trace, unavailable: Trace requires a symbol node."]);
});

test("a tag shows one strip", async ({ page }) => {
  await mockApi(page, async () => {});
  await page.goto("/?mode=context&node=tag%3Afx%3Adocs&kind=tag");
  await expect(page.getByTestId("detail-panel")).toBeVisible({ timeout: 15_000 });
  await expect(strips(page)).toHaveCount(1);
  expect(await names(page)).toEqual(["Ask", "Compare", "Copy link", "Explore", "Impact, unavailable: Impact requires a symbol node.", "Open detail", "Path", "Related", "Trace, unavailable: Trace requires a symbol node."]);
});
