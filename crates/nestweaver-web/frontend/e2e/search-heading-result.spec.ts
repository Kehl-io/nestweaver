import { expect, test, type Page } from "@playwright/test";

// nw-f5v6: a heading or section search hit (and a deep link naming one) opens
// the note that owns it. Before the fix the detail view named the uid's last
// segment (a line number), the breadcrumb read "Not found", and the UI asked
// /api/v1/symbol/head:... and got a 404. The API is mocked.

const NOTE_UID = "note:vlt:test:0f6f5dc386e9";
const HEADING_UID = `head:${NOTE_UID}:8e0e6a32c62a:4`;
const SECTION_UID = `sec:${NOTE_UID}:6:1a2b3c4d5e6f`;
const TITLE = "Weird tags";

const note = {
  uid: NOTE_UID,
  vault_uid: "vlt:test",
  file_path: "weird.md",
  title: TITLE,
  note_kind: "General",
  word_count: 6,
  content_hash: "fixture",
  frontmatter: null,
  created_at: null,
  modified_at: null,
  pagerank_score: 0,
};

function hit(kind: "heading" | "section") {
  return {
    uid: kind === "heading" ? HEADING_UID : SECTION_UID,
    kind,
    title: kind === "heading" ? TITLE : "Section",
    file_path: "weird.md",
    vault_uid: "vlt:test",
    note_uid: NOTE_UID,
    score: 1.5,
  };
}

async function mockApi(page: Page, searchHit?: ReturnType<typeof hit>) {
  const symbolRequests: string[] = [];
  await page.route(/^[^?]*\/api\/v1\//, async (route) => {
    const json = (body: unknown) => route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(body) });
    const url = new URL(route.request().url());
    if (url.pathname.startsWith("/api/v1/symbol/")) {
      symbolRequests.push(decodeURIComponent(url.pathname));
      return route.fulfill({ status: 404, contentType: "application/json", body: JSON.stringify({ error: "not found" }) });
    }
    if (url.pathname === "/api/v1/brain/search") return json(searchHit ? [searchHit] : []);
    if (url.pathname.startsWith("/api/v1/brain/note/")) {
      return json({
        note,
        headings: [{ uid: HEADING_UID, note_uid: NOTE_UID, level: 1, text: TITLE, slug: "weird-tags", start_line: 4, end_line: 4 }],
        sections: [],
        body: `# ${TITLE}\n\nBody.\n`,
      });
    }
    if (url.pathname === "/api/v1/brain/vaults") {
      return json([{ uid: note.vault_uid, name: "test", root_path: "/fixture", instance_id: "fixture", note_count: 1 }]);
    }
    if (url.pathname === "/api/v1/brain/notes") {
      return route.fulfill({ status: 200, contentType: "application/json", headers: { "x-total-count": "1" }, body: JSON.stringify([note]) });
    }
    if (url.pathname.startsWith("/api/v1/workspaces")) return json({ workspaces: [] });
    return json([]);
  });
  return symbolRequests;
}

async function expectNoteOpened(page: Page, symbolRequests: string[]) {
  const detail = page.getByTestId("detail-panel");
  await expect(detail).toContainText(TITLE, { timeout: 15_000 });
  await expect(page.getByRole("navigation", { name: "Scene breadcrumbs" })).not.toContainText("Not found");
  expect(symbolRequests.filter((path) => /\/api\/v1\/symbol\/(head|sec):/.test(path))).toEqual([]);
}

for (const kind of ["heading", "section"] as const) {
  test(`choosing a ${kind} search result with the keyboard opens its note (nw-f5v6)`, async ({ page }) => {
    const symbolRequests = await mockApi(page, hit(kind));
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.goto("/");
    await expect(page.getByTestId("top-bar")).toBeVisible({ timeout: 15_000 });
    const input = page.getByTestId("search-input");
    await input.fill("Weird");
    await expect(page.getByRole("listbox", { name: "Search results" }).getByRole("option")).toHaveCount(1);
    await input.press("ArrowDown");
    await input.press("Enter");
    await expectNoteOpened(page, symbolRequests);
    await expect.poll(() => new URL(page.url()).searchParams.get("node")).toBe(NOTE_UID);
  });

  test(`choosing a ${kind} search result with the pointer opens its note (nw-f5v6)`, async ({ page }) => {
    const symbolRequests = await mockApi(page, hit(kind));
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.goto("/");
    await expect(page.getByTestId("top-bar")).toBeVisible({ timeout: 15_000 });
    await page.getByTestId("search-input").fill("Weird");
    await page.getByRole("listbox", { name: "Search results" }).getByRole("option").first().dblclick();
    await expectNoteOpened(page, symbolRequests);
  });
}

for (const [kind, uid] of [["heading", HEADING_UID], ["section", SECTION_UID]] as const) {
  test(`a deep link naming a ${kind} uid opens its note (nw-f5v6)`, async ({ page }) => {
    const symbolRequests = await mockApi(page);
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.goto(`/?node=${encodeURIComponent(uid)}&kind=${kind}`);
    await expectNoteOpened(page, symbolRequests);
  });
}
