import { expect, test, type Page } from "@playwright/test";

// nw-1130 slice 2: scrollable source and JSON regions must be keyboard-focusable
// (axe `scrollable-region-focusable`). The API is mocked, so no indexed repo is needed.

const UID = "sym-long";
const LONG_LINE = `const wide = ${"x".repeat(400)};`;
const SYMBOL = {
  uid: UID,
  name: "longFn",
  kind: "Function",
  repo_uid: "repo-a",
  file_path: "app.py",
  start_line: 4,
  signature: `def longFn(${Array.from({ length: 60 }, (_, i) => `argument_${i}`).join(", ")}):`,
  summary: null,
  pagerank_score: 0.1,
};
const NODE = { uid: UID, name: "longFn", kind: "Function", file_path: "app.py", start_line: 4, signature: SYMBOL.signature, relevance: 1 };

async function mockApi(page: Page) {
  await page.route(/^[^?]*\/api\/v1\//, async (route) => {
    const url = new URL(route.request().url());
    const json = (body: unknown) => route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(body) });
    if (url.pathname.startsWith("/api/v1/symbol/")) return json({ symbol: SYMBOL, callers: [], callees: [] });
    if (url.pathname === "/api/v1/source") {
      return json({ file: "app.py", repo: "repo-a", start_line: 1, end_line: 7, total_lines: 7, lines: ["a", "b", "c", LONG_LINE, "e", "f", "g"] });
    }
    if (url.pathname === "/api/v1/context") return json({ seeds: [NODE], connected: [], cross_repo_links: [] });
    if (url.pathname === "/api/v1/repos") return json([{ uid: "repo-a", url: "https://example.invalid/repo-a.git", name: "repo-a", indexed_sha: null, staleness_commits_behind: 0, instance_id: "i1" }]);
    if (url.pathname === "/api/v1/perspectives") return json([]);
    if (url.pathname === "/api/v1/search") return json([{ uid: UID, name: "longFn", kind: "Function", file_path: "app.py", start_line: 4, repo_uid: "repo-a" }]);
    if (url.pathname.startsWith("/api/v1/workspaces")) return json({ workspaces: [] });
    return json([]);
  });
}

async function open(page: Page, representation?: string) {
  await mockApi(page);
  await page.setViewportSize({ width: 1600, height: 1000 });
  await page.goto("/");
  await page.getByTestId("search-input").fill("longFn");
  await page.getByRole("listbox", { name: "Search results" }).getByRole("option", { name: /longFn/ }).first().dblclick();
  if (representation) await page.getByRole("tab", { name: `${representation} representation`, exact: true }).click();
}

test("symbol evidence: the source preview and signature are keyboard-focusable and scroll", async ({ page }) => {
  await open(page);
  const detail = page.getByRole("complementary", { name: "Source and note evidence" });
  const preview = detail.getByRole("region", { name: /Source preview for/ });
  await expect(preview).toContainText("const wide");
  await expect(preview).toHaveAttribute("tabindex", "0");
  await preview.focus();
  await expect(preview).toBeFocused();
  const before = await preview.evaluate((el) => el.scrollLeft);
  await page.keyboard.press("ArrowRight");
  await expect.poll(() => preview.evaluate((el) => el.scrollLeft)).toBeGreaterThan(before);

  const signature = detail.getByRole("region", { name: "Evidence signature" });
  await expect(signature).toHaveAttribute("tabindex", "0");

  // Each scrollable region added for keyboard access needs its own name, or a
  // screen reader lists two identical landmarks.
  const added = ["Symbol signature", "Evidence signature", "Note excerpt", "Source excerpt", "JSON content", "JSON evidence excerpt"];
  const names = (await page.getByRole("region").evaluateAll((els) =>
    els.filter((el) => (el as HTMLElement).offsetParent !== null).map((el) => el.getAttribute("aria-label") ?? ""),
  )).filter((name) => added.includes(name));
  expect(new Set(names).size, `duplicate region names: ${names.join(" | ")}`).toBe(names.length);
});

test("json representation: the JSON region is keyboard-focusable", async ({ page }) => {
  await open(page, "JSON");
  const json = page.getByRole("region", { name: "JSON result", exact: true });
  await expect(json).toBeVisible();
  const pre = json.getByRole("region", { name: "JSON content" });
  await expect(pre).toHaveAttribute("tabindex", "0");
  await pre.focus();
  await expect(pre).toBeFocused();
});

// The axe rule's own condition: an element that overflows and scrolls must be
// focusable itself or contain a focusable descendant.
test("symbol evidence: every overflowing scroll container is focusable", async ({ page }) => {
  await open(page);
  const detail = page.getByRole("complementary", { name: "Source and note evidence" });
  await expect(detail.getByRole("region", { name: /Source preview for/ })).toContainText("const wide");
  const offenders = await page.evaluate(() => {
    const focusable = "a[href],button,input,select,textarea,[tabindex]:not([tabindex='-1'])";
    const bad: string[] = [];
    for (const el of Array.from(document.querySelectorAll<HTMLElement>("body *"))) {
      const style = getComputedStyle(el);
      const scrollsX = ["auto", "scroll"].includes(style.overflowX) && el.scrollWidth > el.clientWidth;
      const scrollsY = ["auto", "scroll"].includes(style.overflowY) && el.scrollHeight > el.clientHeight;
      if (!scrollsX && !scrollsY) continue;
      if (el.matches(focusable) && el.tabIndex >= 0) continue;
      if (el.querySelector(focusable)) continue;
      bad.push(`${el.tagName.toLowerCase()}.${String(el.className).slice(0, 60)}`);
    }
    return bad;
  });
  expect(offenders).toEqual([]);
});
