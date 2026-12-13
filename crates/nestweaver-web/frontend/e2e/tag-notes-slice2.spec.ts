import { expect, test, type Page, type Route } from "@playwright/test";

// nw-1139 slice 2: the tag view's Load more, focus, live region, epoch key
// and Retry. The API is mocked; the cursor logic here is the test's own.

const TAG_UID = "tag:vlt:fixture:small:5f2a9c1e";
const VAULT = { uid: "vlt:fixture:small", name: "small", total: 2 };

function tagNote(i: number, label = "Tagged note") {
  const id = String(i).padStart(4, "0");
  return {
    uid: `note:vlt:fixture:small:t${id}`,
    vault_uid: VAULT.uid,
    file_path: `t${id}.md`,
    title: `${label} ${id}`,
    note_kind: "General",
    word_count: 0,
    content_hash: `h${id}`,
    frontmatter: null,
    created_at: null,
    modified_at: null,
    pagerank_score: null,
  };
}

interface Options {
  total: number;
  pageSize: number;
  // Always send a cursor on a full page, even at the total.
  cursorAtTotal?: boolean;
  tagCatalogFailures?: number;
  listFailures?: number;
  // Fail this many cursor (later-page) reads before serving them.
  afterFailures?: number;
  onAfterPage?: (route: Route) => Promise<void>;
  onFirstPage?: (route: Route, attempt: number) => Promise<void>;
}

async function mock(page: Page, options: Options) {
  const events = { pending: "" };
  let firstPages = 0;
  let catalogFailures = options.tagCatalogFailures ?? 0;
  let listFailures = options.listFailures ?? 0;
  let afterFailures = options.afterFailures ?? 0;
  const counts = { tags: 0, firstPages: 0 };
  await page.route("**/api/v1/events", (route) => {
    const body = `retry: 200\n${events.pending}\n`;
    events.pending = "";
    return route.fulfill({ status: 200, contentType: "text/event-stream", body });
  });
  await page.route("**/api/v1/symbol/**", (route) =>
    route.fulfill({ status: 404, json: { error: "not_found", message: "Symbol not found" } }),
  );
  await page.route("**/api/v1/brain/vaults", (route) =>
    route.fulfill({
      json: [{ uid: VAULT.uid, name: VAULT.name, note_count: VAULT.total, template_count: 0 }],
    }),
  );
  await page.route("**/api/v1/brain/tags", (route) => {
    counts.tags += 1;
    if (catalogFailures > 0) {
      catalogFailures -= 1;
      return route.fulfill({ status: 500, json: { error: "internal", message: "catalog unavailable" } });
    }
    return route.fulfill({ json: [{ uid: TAG_UID, vault_uid: VAULT.uid, name: "alpha" }] });
  });
  await page.route("**/api/v1/brain/notes?**", async (route) => {
    const url = new URL(route.request().url());
    if (url.searchParams.get("tag") === null) {
      return route.fulfill({ json: [], headers: { "x-total-count": "0" } });
    }
    const after = url.searchParams.get("after");
    if (after === null) counts.firstPages += 1;
    if (after !== null && afterFailures > 0) {
      afterFailures -= 1;
      return route.fulfill({ status: 504, json: { error: "context_timeout", message: "timed out" } });
    }
    if (after !== null && options.onAfterPage) await options.onAfterPage(route);
    if (after === null && options.onFirstPage) {
      await options.onFirstPage(route, firstPages++);
      return;
    }
    if (listFailures > 0) {
      listFailures -= 1;
      return route.fulfill({ status: 504, json: { error: "context_timeout", message: "timed out" } });
    }
    const all = Array.from({ length: options.total }, (_, i) => tagNote(i));
    const start = after === null ? 0 : all.findIndex((n) => n.uid > after);
    const rows = start < 0 ? [] : all.slice(start, start + options.pageSize);
    // Like the server, only the first page (no `after`) carries the total;
    // the client keeps that total across cursor pages.
    const headers: Record<string, string> =
      after === null ? { "x-total-count": String(options.total) } : {};
    const last = rows.at(-1);
    const more = last !== undefined && last.uid !== all.at(-1)?.uid;
    if (last && (more || options.cursorAtTotal)) {
      headers["x-next-after"] = encodeURIComponent(last.uid);
    }
    return route.fulfill({ json: rows, headers });
  });
  return { events, counts };
}

async function openDeepLink(page: Page) {
  await page.goto(`/?node=${encodeURIComponent(TAG_UID)}&kind=tag`);
  return page.getByTestId("detail-panel");
}

test("Load more is hidden once the shown notes reach the total, even with a cursor", async ({ page }) => {
  await mock(page, { total: 2, pageSize: 2, cursorAtTotal: true });
  const detail = await openDeepLink(page);
  await expect(detail.getByRole("list", { name: "Tagged notes" }).getByRole("listitem")).toHaveCount(2);
  await expect(detail.getByTestId("tag-notes-status")).toContainText("2 notes.");
  await expect(detail.getByRole("button", { name: "Load more" })).toHaveCount(0);
});

test("focus lands on the status line after the last page, not on the body", async ({ page }) => {
  await mock(page, { total: 4, pageSize: 2 });
  const detail = await openDeepLink(page);
  const list = detail.getByRole("list", { name: "Tagged notes" });
  await expect(list.getByRole("listitem")).toHaveCount(2);
  const more = detail.getByRole("button", { name: "Load more" });
  await more.focus();
  await more.click();
  await expect(list.getByRole("listitem")).toHaveCount(4);
  await expect(detail.getByRole("button", { name: "Load more" })).toHaveCount(0);
  await expect(detail.getByTestId("tag-notes-status")).toBeFocused();
  expect(await page.evaluate(() => document.activeElement?.getAttribute("data-testid"))).toBe("tag-notes-status");
});

test("the loading line is a live region", async ({ page }) => {
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  await mock(page, {
    total: 2,
    pageSize: 2,
    onFirstPage: async (route) => {
      await held;
      await route.fulfill({ json: [tagNote(0), tagNote(1)], headers: { "x-total-count": "2" } });
    },
  });
  const detail = await openDeepLink(page);
  await expect(detail.getByRole("status").filter({ hasText: "Loading notes..." })).toBeVisible();
  release();
  await expect(detail.getByRole("list", { name: "Tagged notes" }).getByRole("listitem")).toHaveCount(2);
});

test("a first page started before a graph epoch is not joined by the post-epoch fetch", async ({ page }) => {
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  let staleDelivered = false;
  const seen: number[] = [];
  const { events } = await mock(page, {
    total: 2,
    pageSize: 2,
    onFirstPage: async (route, attempt) => {
      seen.push(attempt);
      if (attempt === 0) {
        await held;
        await route.fulfill({ json: [tagNote(0, "Stale"), tagNote(1, "Stale")], headers: { "x-total-count": "2" } });
        staleDelivered = true;
        return;
      }
      await route.fulfill({ json: [tagNote(0, "Fresh"), tagNote(1, "Fresh")], headers: { "x-total-count": "2" } });
    },
  });
  const detail = await openDeepLink(page);
  await expect.poll(() => seen.length).toBe(1);
  events.pending = "event: graph:updated\ndata: {}\n\n";
  const list = detail.getByRole("list", { name: "Tagged notes" });
  await expect(list.getByRole("button", { name: "Fresh 0000" })).toBeVisible({ timeout: 10_000 });
  expect(seen).toHaveLength(2);
  release();
  await expect.poll(() => staleDelivered).toBe(true);
  await page.waitForTimeout(300);
  await expect(list.getByRole("button", { name: "Fresh 0000" })).toBeVisible();
  await expect(list.getByRole("button", { name: /Stale/ })).toHaveCount(0);
});

test("Retry after a failed catalog lookup and list read shows the tag name", async ({ page }) => {
  const { counts } = await mock(page, { total: 2, pageSize: 2, tagCatalogFailures: 1, listFailures: 1 });
  const detail = await openDeepLink(page);
  await expect(detail.getByRole("alert")).toContainText("could not be loaded");
  await expect(detail.getByRole("heading", { name: "alpha" })).toHaveCount(0);
  expect(counts).toEqual({ tags: 1, firstPages: 1 });
  await detail.getByRole("button", { name: "Retry", exact: true }).click();
  await expect(detail.getByRole("heading", { name: "alpha" })).toBeVisible();
  await expect(detail.getByRole("list", { name: "Tagged notes" }).getByRole("listitem")).toHaveCount(2);
  // One Retry click re-runs each lookup exactly once.
  expect(counts).toEqual({ tags: 2, firstPages: 2 });
});

test("Retry tag name re-runs only the name lookup when the list loaded", async ({ page }) => {
  const { counts } = await mock(page, { total: 2, pageSize: 2, tagCatalogFailures: 1 });
  const detail = await openDeepLink(page);
  await expect(detail.getByRole("list", { name: "Tagged notes" }).getByRole("listitem")).toHaveCount(2);
  await expect(detail.getByRole("heading", { name: "alpha" })).toHaveCount(0);
  const retry = detail.getByRole("button", { name: "Retry tag name" });
  await expect(retry).toBeVisible();
  expect(counts.tags).toBe(1);
  await retry.click();
  await expect(detail.getByRole("heading", { name: "alpha" })).toBeVisible();
  expect(counts.tags).toBe(2);
});

test("focus lands on the status line after Retry loads the last page", async ({ page }) => {
  await mock(page, { total: 4, pageSize: 2, afterFailures: 1 });
  const detail = await openDeepLink(page);
  const list = detail.getByRole("list", { name: "Tagged notes" });
  await expect(list.getByRole("listitem")).toHaveCount(2);
  await detail.getByRole("button", { name: "Load more" }).click();
  const retry = detail.getByRole("button", { name: "Retry", exact: true });
  await expect(retry).toBeVisible();
  await retry.focus();
  await retry.click();
  await expect(list.getByRole("listitem")).toHaveCount(4);
  await expect(detail.getByTestId("tag-notes-status")).toBeFocused();
});

test("focus is left alone when the user moved elsewhere before the last page", async ({ page }) => {
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  await mock(page, { total: 4, pageSize: 2, onAfterPage: async () => { await held; } });
  const detail = await openDeepLink(page);
  const list = detail.getByRole("list", { name: "Tagged notes" });
  await expect(list.getByRole("listitem")).toHaveCount(2);
  await detail.getByRole("button", { name: "Load more" }).click();
  const first = list.getByRole("button", { name: "Tagged note 0000" });
  await first.focus();
  await expect(first).toBeFocused();
  release();
  await expect(list.getByRole("listitem")).toHaveCount(4);
  await expect(detail.getByRole("button", { name: "Load more" })).toHaveCount(0);
  await expect(first).toBeFocused();
  await expect(detail.getByTestId("tag-notes-status")).not.toBeFocused();
});
