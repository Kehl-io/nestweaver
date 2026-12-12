import { expect, test, type Page } from "@playwright/test";

// nw-1133: one selection used to fire the same read two or three times, once
// per component that wanted the node (detail panel, breadcrumb, preview card,
// two source previews). The API is mocked so the test counts requests per
// node without a backend.

const NOTE_UID = "note:fixture:alpha";
const SYMBOL = {
  uid: "sym:fixture:greet",
  name: "greet",
  kind: "Function",
  repo_uid: "repo:fixture",
  file_path: "src/greet.ts",
  start_line: 3,
  signature: "function greet()",
  summary: null,
  pagerank_score: 0,
};

function json(body: unknown, status = 200) {
  return { status, contentType: "application/json", body: JSON.stringify(body) };
}

async function mockApi(page: Page) {
  const seen: string[] = [];
  await page.route((url) => url.pathname.startsWith("/api/"), async (route) => {
    const url = new URL(route.request().url());
    const path = url.pathname;
    if (path === "/api/v1/events") return route.abort();
    seen.push(`${route.request().method()} ${path}${url.search}`);
    // Slow the reads a little so overlapping consumers really overlap.
    await new Promise((resolve) => setTimeout(resolve, 150));
    if (path.startsWith("/api/v1/brain/note/")) {
      return route.fulfill(json({
        note: { uid: NOTE_UID, vault_uid: "vlt:fixture", file_path: "alpha.md", title: "Alpha note", note_kind: "General", word_count: 3, pagerank_score: 0 },
        headings: [],
        sections: [],
        body: "Alpha body",
      }));
    }
    if (path.startsWith("/api/v1/symbol/")) {
      return route.fulfill(json({ symbol: SYMBOL, callers: [], callees: [] }));
    }
    if (path === "/api/v1/source") {
      return route.fulfill(json({ file: SYMBOL.file_path, start_line: 1, end_line: 3, lines: ["a", "b", "c"], language: "typescript" }));
    }
    if (path === "/api/v1/brain/context") {
      return route.fulfill(json({ seeds: [], connected: [], unresolved_seeds: [] }));
    }
    if (path === "/api/v1/brain/vaults" || path === "/api/v1/repos" || path === "/api/v1/perspectives" || path.startsWith("/api/v1/symbols/") || path === "/api/v1/services" || path === "/api/v1/search" || path.endsWith("/tags") || path.includes("/backlinks/") || path.includes("/unlinked-mentions/")) {
      return route.fulfill(json([]));
    }
    return route.fulfill(json({}));
  });
  return seen;
}

function count(seen: string[], prefix: string) {
  return seen.filter((entry) => entry.startsWith(prefix)).length;
}

test.use({ viewport: { width: 1440, height: 900 } });

test("a deep link to a note reads the note once (nw-1133)", async ({ page }) => {
  const seen = await mockApi(page);
  await page.goto(`/?node=${encodeURIComponent(NOTE_UID)}&kind=note`);
  await expect(page.getByTestId("detail-panel").getByText("Alpha body")).toBeVisible({ timeout: 15_000 });
  await expect(page.getByRole("navigation", { name: "Scene breadcrumbs" })).toContainText("Alpha note");
  await page.waitForTimeout(1000);
  expect(seen.filter((s) => s.includes("/brain/note/"))).toHaveLength(1);
});

test("a deep link to a symbol reads each source window once (nw-1133)", async ({ page }) => {
  const seen = await mockApi(page);
  await page.goto(`/?node=${encodeURIComponent(SYMBOL.uid)}&kind=${SYMBOL.kind}`);
  await expect(page.getByTestId("detail-panel").getByText("greet").first()).toBeVisible({ timeout: 15_000 });
  await page.waitForTimeout(1500);
  const sources = seen.filter((s) => s.includes("/api/v1/source"));
  const windows = sources.map((s) => new URL(s.split(" ")[1], "http://x").searchParams.get("context"));
  expect(sources.length, `source requests: ${sources.join(" | ")}`).toBeGreaterThan(0);
  expect(windows.filter((w) => w === "10"), `source requests: ${sources.join(" | ")}`).toHaveLength(1);
  expect(windows.filter((w) => w === "5"), `source requests: ${sources.join(" | ")}`).toHaveLength(1);
  expect(new Set(windows).size, `source requests: ${sources.join(" | ")}`).toBe(windows.length);
  expect(count(seen, "GET /api/v1/symbol/")).toBe(1);
});

test("a deep link to a tag resolves it with one catalog read (nw-1133)", async ({ page }) => {
  const seen = await mockApi(page);
  await page.route((url) => url.pathname === "/api/v1/brain/tags", async (route) => {
    seen.push("GET /api/v1/brain/tags");
    await new Promise((resolve) => setTimeout(resolve, 150));
    return route.fulfill(json([{ uid: "tag:fixture:topic", name: "topic", note_count: 0 }]));
  });
  await page.goto(`/?node=${encodeURIComponent("tag:fixture:topic")}&kind=tag`);
  await expect(page.getByTestId("detail-panel").getByText("topic").first()).toBeVisible({ timeout: 15_000 });
  await page.waitForTimeout(1000);
  expect(seen.filter((s) => s.startsWith("GET /api/v1/brain/tags"))).toHaveLength(1);
  expect(seen.filter((s) => s.includes("/api/v1/symbol/"))).toHaveLength(0);
});
