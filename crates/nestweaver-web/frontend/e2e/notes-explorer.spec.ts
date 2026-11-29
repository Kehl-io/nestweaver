import { expect, test, type Route } from "@playwright/test";
import { decodedReplyCount, eventCount, installDeliveryReceipts, waitForDecodedReply } from "./deliveryBarriers";

// nw-648: the live brain had two vaults and ~1918 notes, but the Notes
// explorer showed "BRAIN 991" and never listed the second vault — it loaded
// one unfiltered 1000-row page and counted rows per vault. The API is mocked
// so the fixture can hold a vault larger than one page beside a second vault.

const PAGE = 1000;
// Past the old offset ceiling (offset <= 1000 + one 1000-row page): the
// review found the live main vault at ~1960 notes, right at that edge.
const BRAIN = { uid: "vlt:fixture:brain", name: "brain", total: 2 * PAGE + 3 };
const DOCS = { uid: "vlt:fixture:docs", name: "kehl-craft-docs", total: 4 };

function note(vault: { uid: string; name: string }, i: number) {
  const id = String(i).padStart(4, "0");
  // The docs vault's first note is a template, hidden and disclosed as such.
  const template = vault.uid === DOCS.uid && i === 0;
  return {
    uid: `note:${vault.name}:${id}`,
    vault_uid: vault.uid,
    file_path: template ? `_templates/t${id}.md` : `n${id}.md`,
    title: template ? "{{title}}" : `${vault.name} note ${id}`,
    note_kind: "General",
    word_count: 0,
    content_hash: `h${id}`,
    frontmatter: null,
    created_at: null,
    modified_at: null,
    pagerank_score: null,
  };
}

/**
 * Answers like the server: a FULL scan sends the next cursor in
 * `x-next-after` (form-urlencoded); a short one is the end and sends none.
 * `drop` names uids the server "scanned" but dropped as corrupt — the page
 * comes back short, yet the cursor still points past them.
 */
function fulfillNotes(route: Route, drop: ReadonlySet<string> = new Set()) {
  const url = new URL(route.request().url());
  const vaultUid = url.searchParams.get("vault");
  const after = url.searchParams.get("after");
  const limit = Number(url.searchParams.get("limit") ?? "20");
  // An unfiltered request is answered the way the old server did: one page,
  // all from the first vault. `offset` is deliberately not honoured: the
  // explorer must page by cursor.
  const vault = vaultUid === DOCS.uid ? DOCS : BRAIN;
  const total = vaultUid ? vault.total : BRAIN.total + DOCS.total;
  const all = Array.from({ length: vault.total }, (_, i) => note(vault, i));
  const start = after === null ? 0 : all.findIndex((n) => n.uid > after);
  const scanned = start < 0 ? [] : all.slice(start, start + limit);
  const headers: Record<string, string> = { "x-total-count": String(total) };
  const last = scanned.at(-1);
  if (last && scanned.length === limit) headers["x-next-after"] = encodeURIComponent(last.uid);
  return route.fulfill({
    status: 200,
    contentType: "application/json",
    headers,
    body: JSON.stringify(scanned.filter((n) => !drop.has(n.uid))),
  });
}

function fulfillVaults(route: Route, vaults: { uid: string; name: string; total: number }[]) {
  return route.fulfill({
    status: 200,
    contentType: "application/json",
    body: JSON.stringify(
      vaults.map((v) => ({
        uid: v.uid,
        name: v.name,
        root_path: `/fixture/${v.name}`,
        instance_id: "fixture",
        note_count: v.total,
      })),
    ),
  });
}

test.use({ viewport: { width: 1440, height: 900 } });

test("notes explorer lists every vault with its true count and pages the rest", async ({ page }) => {
  await page.route("**/api/v1/brain/vaults", (route) => fulfillVaults(route, [BRAIN, DOCS]));
  await page.route("**/api/v1/brain/tags", (route) =>
    route.fulfill({ status: 200, contentType: "application/json", body: "[]" }),
  );
  await page.route("**/api/v1/brain/notes?**", (route) => fulfillNotes(route));

  await page.goto("/");
  const explorer = page.getByTestId("explorer-panel");
  await explorer.getByRole("tab", { name: "Notes", exact: true }).click();

  const brainHeader = explorer.getByRole("button", { name: /^▾\s*brain[\s\d]/ });
  const docsHeader = explorer.getByRole("button", { name: /^▾\s*kehl-craft-docs[\s\d]/ });
  await expect(brainHeader).toContainText(String(BRAIN.total));
  await expect(docsHeader).toContainText(String(DOCS.total));
  const docs = explorer.getByTestId("notes-vault-kehl-craft-docs");
  await expect(docs.getByText("kehl-craft-docs note 0003")).toBeVisible();
  await expect(docs.getByTestId("notes-vault-status")).toHaveText("1 template hidden.");

  // The larger vault discloses what is not listed yet, then pages it in by
  // cursor all the way past the old 2000-note ceiling.
  const brain = explorer.getByTestId("notes-vault-brain");
  const status = brain.getByTestId("notes-vault-status");
  await expect(status).toHaveAttribute("aria-live", "polite");
  await expect(status).toContainText(`Showing ${PAGE} of ${BRAIN.total} notes.`);
  // Only the status text is live — the button is not inside the region.
  await expect(status.getByRole("button")).toHaveCount(0);
  const loadMore = brain.getByRole("button", { name: "Load more" });
  await loadMore.click();
  await expect(status).toContainText(`Showing ${2 * PAGE} of ${BRAIN.total} notes.`);
  await loadMore.click();
  await expect(brain.getByText("brain note 2002")).toBeAttached();
  await expect(brain.getByRole("button", { name: "Load more" })).toHaveCount(0);
  await expect(status).toHaveText("");
  await expect(brain.getByRole("listitem")).toHaveCount(BRAIN.total);
  // Focus moved to the first note the last page added, not lost to <body>.
  await expect(brain.locator('[data-note-uid="note:brain:2000"]')).toBeFocused();

  // A title filter reads "matches / total" rather than posing as the size.
  await explorer.getByPlaceholder("Filter notes...").fill("note 0003");
  await expect(docsHeader).toContainText(`1 / ${DOCS.total}`);
  await expect(brainHeader).toContainText(`1 / ${BRAIN.total}`);
});

test("one vault failing to load is shown on that vault, not the whole tab", async ({ page }) => {
  const BROKEN = { uid: "vlt:fixture:broken", name: "broken", total: 7 };
  await page.route("**/api/v1/brain/vaults", (route) => fulfillVaults(route, [DOCS, BROKEN]));
  await page.route("**/api/v1/brain/tags", (route) =>
    route.fulfill({ status: 200, contentType: "application/json", body: "[]" }),
  );
  await page.route("**/api/v1/brain/notes?**", (route) => {
    if (new URL(route.request().url()).searchParams.get("vault") === BROKEN.uid) {
      return route.fulfill({
        status: 500,
        contentType: "application/json",
        body: JSON.stringify({ error: "fixture store failure" }),
      });
    }
    return fulfillNotes(route);
  });

  await page.goto("/");
  const explorer = page.getByTestId("explorer-panel");
  await explorer.getByRole("tab", { name: "Notes", exact: true }).click();
  await expect(
    explorer.getByTestId("notes-vault-kehl-craft-docs").getByText("kehl-craft-docs note 0003"),
  ).toBeVisible();
  const broken = explorer.getByTestId("notes-vault-broken");
  await expect(broken.getByRole("alert")).toContainText("fixture store failure");
  await expect(explorer.getByRole("button", { name: /^▾\s*broken[\s\d]/ })).toContainText("7");
});

// nw-648 review: a failed page used to hide "Load more", so one transient
// error left the rest of the vault unreachable until a reload — and a failed
// FIRST page left the vault with no way to load at all. Both now retry.
test("a failed page can be retried, including a failed first page", async ({ page }) => {
  const FLAKY = { uid: "vlt:fixture:flaky", name: "flaky", total: 5 };
  await page.route("**/api/v1/brain/vaults", (route) => fulfillVaults(route, [BRAIN, FLAKY]));
  await page.route("**/api/v1/brain/tags", (route) =>
    route.fulfill({ status: 200, contentType: "application/json", body: "[]" }),
  );
  // FLAKY's first page fails once; BRAIN's first cursor page fails once.
  const failed = new Set<string>();
  const failOnce = (key: string, route: Route) => {
    if (failed.has(key)) return false;
    failed.add(key);
    void route.fulfill({
      status: 503,
      contentType: "application/json",
      body: JSON.stringify({ error: `fixture transient failure (${key})` }),
    });
    return true;
  };
  await page.route("**/api/v1/brain/notes?**", (route) => {
    const params = new URL(route.request().url()).searchParams;
    const vaultUid = params.get("vault");
    if (vaultUid === FLAKY.uid) {
      if (failOnce("flaky-first", route)) return;
      const rows = Array.from({ length: FLAKY.total }, (_, i) => note(FLAKY, i));
      return route.fulfill({
        status: 200,
        contentType: "application/json",
        headers: { "x-total-count": String(FLAKY.total) },
        body: JSON.stringify(rows),
      });
    }
    if (params.get("after") !== null && failOnce("brain-more", route)) return;
    return fulfillNotes(route);
  });

  await page.goto("/");
  const explorer = page.getByTestId("explorer-panel");
  await explorer.getByRole("tab", { name: "Notes", exact: true }).click();

  const flaky = explorer.getByTestId("notes-vault-flaky");
  await expect(flaky.getByRole("alert")).toContainText("fixture transient failure (flaky-first)");
  await flaky.getByRole("button", { name: "Retry" }).click();
  await expect(flaky.getByRole("listitem")).toHaveCount(FLAKY.total);
  await expect(flaky.getByRole("alert")).toHaveCount(0);
  await expect(flaky.getByRole("button", { name: /Retry|Load more/ })).toHaveCount(0);

  const brain = explorer.getByTestId("notes-vault-brain");
  await brain.getByRole("button", { name: "Load more" }).click();
  await expect(brain.getByRole("alert")).toContainText("fixture transient failure (brain-more)");
  await brain.getByRole("button", { name: "Retry" }).click();
  await expect(brain.getByTestId("notes-vault-status")).toContainText(
    `Showing ${2 * PAGE} of ${BRAIN.total} notes.`,
  );
  await expect(brain.getByRole("alert")).toHaveCount(0);
  // Retry resumed from the cursor: no page was skipped or repeated.
  await expect(brain.locator('[data-note-uid="note:brain:1000"]')).toHaveCount(1);
  await expect(brain.locator('[data-note-uid="note:brain:1999"]')).toHaveCount(1);
});

// nw-648 review: the server drops a corrupt row from a page, so a full scan
// can come back one row short. The explorer used to read a short page as the
// end of the vault; it now follows the server's cursor instead.
test("a page shortened by a dropped corrupt row is not the end of the vault", async ({
  page,
}) => {
  // This fixture models a stable vault cursor scan. Committed refresh and
  // reconnect races have separate tests; no publication occurs during paging.
  await page.route("**/api/v1/events", (route) => route.fulfill({
    status: 200, contentType: "text/event-stream", body: "retry: 200\n\n",
  }));
  const dropped = new Set(["note:brain:0500"]);
  await page.route("**/api/v1/brain/vaults", (route) => fulfillVaults(route, [BRAIN]));
  await page.route("**/api/v1/brain/tags", (route) =>
    route.fulfill({ status: 200, contentType: "application/json", body: "[]" }),
  );
  await page.route("**/api/v1/brain/notes?**", (route) => fulfillNotes(route, dropped));

  await page.goto("/");
  const explorer = page.getByTestId("explorer-panel");
  await explorer.getByRole("tab", { name: "Notes", exact: true }).click();
  const brain = explorer.getByTestId("notes-vault-brain");
  await expect(brain.getByTestId("notes-vault-status")).toContainText(
    `Showing ${PAGE - 1} of ${BRAIN.total} notes.`,
  );
  await brain.getByRole("button", { name: "Load more" }).click();
  await expect(brain.locator('[data-note-uid="note:brain:1000"]')).toHaveCount(1);
  await brain.getByRole("button", { name: "Load more" }).click();
  await expect(brain.getByText("brain note 2002")).toBeAttached();
  await expect(brain.getByRole("listitem")).toHaveCount(BRAIN.total - 1);
});

// Counterweight: a single vault under one page looks as it always did — its
// count, its notes, and no truncation line.
test("a single small vault lists all its notes with no truncation disclosure", async ({ page }) => {
  const SMALL = { uid: "vlt:fixture:small", name: "small", total: 5 };
  await page.route("**/api/v1/brain/vaults", (route) => fulfillVaults(route, [SMALL]));
  await page.route("**/api/v1/brain/tags", (route) =>
    route.fulfill({ status: 200, contentType: "application/json", body: "[]" }),
  );
  await page.route("**/api/v1/brain/notes?**", (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      headers: { "x-total-count": String(SMALL.total) },
      body: JSON.stringify(Array.from({ length: SMALL.total }, (_, i) => note(SMALL, i))),
    }),
  );

  await page.goto("/");
  const explorer = page.getByTestId("explorer-panel");
  await explorer.getByRole("tab", { name: "Notes", exact: true }).click();
  await expect(explorer.getByRole("button", { name: /^▾\s*small\s*\d+$/ })).toContainText("5");
  const small = explorer.getByTestId("notes-vault-small");
  await expect(small.getByRole("listitem")).toHaveCount(SMALL.total);
  await expect(small.getByTestId("notes-vault-status")).toHaveText("");
  await expect(small.getByRole("button", { name: "Load more" })).toHaveCount(0);
});

// nw-968: a tag selected from Notes > Tags has no symbol record. It used to
// fall through useNodePreview into /api/v1/symbol/<tag-uid>, whose 404 made
// the breadcrumb read "Not found". The /brain/context mock mirrors the real
// server: `connected` is a ranked neighbourhood (including an untagged
// neighbour, a heading and sections); tag membership is only in the edges.
async function mockTagFixture(
  page: import("@playwright/test").Page,
  symbolRequests: string[],
  options: { truncated?: boolean } = {},
) {
  const SMALL = { uid: "vlt:fixture:small", name: "small", total: 2 };
  const tagUid = "tag:vlt:fixture:small:5f2a9c1e";
  const fm = "note:vlt:fixture:small:aa01";
  const inline = "note:vlt:fixture:small:aa02";
  const neighbour = "note:vlt:fixture:small:aa03";
  const secInline = `sec:${inline}:4:c0ffee`;
  const secFm = `sec:${fm}:3:beef01`;
  const headFm = `head:${fm}:overview:2`;
  const contextBodies: unknown[] = [];
  page.on("request", (request) => {
    if (request.url().includes("/api/v1/symbol/")) symbolRequests.push(request.url());
  });
  await page.route("**/api/v1/symbol/**", (route) =>
    route.fulfill({ status: 404, json: { error: "not_found", message: "Symbol not found" } }),
  );
  await page.route("**/api/v1/brain/vaults", (route) => fulfillVaults(route, [SMALL]));
  await page.route("**/api/v1/brain/tags", (route) =>
    route.fulfill({ json: [{ uid: tagUid, vault_uid: SMALL.uid, name: "alpha" }] }),
  );
  await page.route("**/api/v1/brain/notes?**", (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      headers: { "x-total-count": String(SMALL.total) },
      body: JSON.stringify(Array.from({ length: SMALL.total }, (_, i) => note(SMALL, i))),
    }),
  );
  await page.route("**/api/v1/brain/context", (route) => {
    const body = route.request().postDataJSON();
    contextBodies.push(body);
    const seeds: string[] = body?.seeds ?? [];
    const tagged = seeds.includes(tagUid);
    const edge = (source: string, target: string, edge_type: string, confidence: number | null = null) => ({
      source, target, edge_type, confidence, evidence: null,
    });
    return route.fulfill({
      json: {
        seeds: tagged
          ? [{ uid: tagUid, kind: "Tag", title: "alpha", location: "", relevance: 1 }]
          : [],
        connected: tagged
          ? [
              { uid: fm, kind: "Note/note", title: "Frontmatter tagged note", location: "fm.md", relevance: 0.9 },
              { uid: inline, kind: "Note/note", title: "Inline tagged note", location: "inline.md", relevance: 0.8 },
              { uid: neighbour, kind: "Note/note", title: "Untagged neighbour note", location: "neighbour.md", relevance: 0.7 },
              { uid: headFm, kind: "Heading", title: "Overview", location: "fm.md:2", relevance: 0.6 },
              { uid: secFm, kind: "Section", title: "Overview", location: "fm.md:3", relevance: 0.5 },
              { uid: secInline, kind: "Section", title: "Inline tagged note \u2014 body #alpha", location: "inline.md:4", relevance: 0.4 },
            ]
          : [],
        edges: tagged
          ? [
              edge(fm, tagUid, "NOTE_TAGGED_WITH"),
              edge(fm, headFm, "NOTE_HAS_HEADING"),
              edge(fm, secFm, "NOTE_HAS_SECTION"),
              edge(inline, secInline, "NOTE_HAS_SECTION"),
              edge(secInline, tagUid, "SECTION_TAGGED_WITH"),
              edge(secFm, neighbour, "WIKILINK_TO_NOTE", 1),
            ]
          : [],
        graph_meta: {
          generation: 1,
          node_limit: 500,
          edge_limit: 2000,
          omitted_nodes: options.truncated ? 120 : 0,
          omitted_edges: 0,
          edge_count_relation: "eq",
          truncated: options.truncated === true,
          edge_scope: "returned_nodes",
        },
      },
    });
  });
  return { tagUid, contextBodies };
}

async function openAlphaTag(page: import("@playwright/test").Page) {
  await page.goto("/");
  const explorer = page.getByTestId("explorer-panel");
  await explorer.getByRole("tab", { name: "Notes", exact: true }).click();
  await explorer.getByRole("button", { name: /Tags/ }).click();
  await explorer.getByRole("button", { name: "# alpha", exact: true }).click();
}

test("selecting a tag outside the visible graph resolves its label and tagged notes without a symbol request", async ({ page }) => {
  const symbolRequests: string[] = [];
  const { tagUid, contextBodies } = await mockTagFixture(page, symbolRequests);
  await openAlphaTag(page);

  const crumbs = page.getByRole("navigation", { name: "Scene breadcrumbs" });
  await expect(crumbs).toContainText("alpha");
  await expect(crumbs).not.toContainText("Not found");
  const detail = page.getByTestId("detail-panel");
  await expect(detail).toContainText("alpha");
  const list = detail.getByRole("list", { name: "Tagged notes" });
  await expect(list.getByRole("button", { name: "Frontmatter tagged note" })).toBeVisible();
  await expect(list.getByRole("button", { name: "Inline tagged note" })).toBeVisible();
  await expect(list.getByRole("button", { name: "Untagged neighbour note" })).toHaveCount(0);
  await expect(list.getByRole("button", { name: "Overview" })).toHaveCount(0);
  await expect(list.getByRole("listitem")).toHaveCount(2);
  await expect(detail.getByTestId("tag-notes-incomplete")).toHaveCount(0);
  expect(symbolRequests.filter((url) => url.includes(encodeURIComponent(tagUid)) || url.includes(tagUid))).toEqual([]);
  const tagBody = contextBodies.find((body) => ((body as { seeds?: string[] })?.seeds ?? []).includes(tagUid)) as
    | { workspace?: unknown }
    | undefined;
  expect(tagBody).toBeDefined();
  expect(tagBody?.workspace).toBeUndefined();
});

test("a tag uid missing from the tag catalog still reports Not found", async ({ page }) => {
  const symbolRequests: string[] = [];
  await mockTagFixture(page, symbolRequests);
  await page.goto(`/?node=${encodeURIComponent("tag:vlt:deleted")}&kind=tag`);
  const crumbs = page.getByRole("navigation", { name: "Scene breadcrumbs" });
  await expect(crumbs).toContainText("Not found");
  expect(symbolRequests).toEqual([]);
});

test("a tag whose context hit the graph limit says the list may be incomplete", async ({ page }) => {
  await mockTagFixture(page, [], { truncated: true });
  await openAlphaTag(page);
  const detail = page.getByTestId("detail-panel");
  const notice = detail.getByTestId("tag-notes-incomplete");
  await expect(notice).toBeVisible();
  await expect(notice).toHaveText("Tagged notes beyond the context limit are not shown.");
  await expect(detail.getByRole("button", { name: "Frontmatter tagged note" })).toBeVisible();
});

// nw-751: only markdown text wikilinks become navigation controls. Resolution
// is mocked here: these tests cover UI request encoding, refusal, and focus.
// release-wikilinks.spec.ts separately exercises the owned real backend.
test("UI handles mocked wikilink resolution with encoded punctuation and heading focus", async ({ page }) => {
  const source = note(BRAIN, 0);
  const target = { ...note(BRAIN, 1), title: "Destination", file_path: "team/A & B %20.md", pagerank_score: 0 };
  let resolvedTarget = "";
  await page.route("**/api/v1/brain/note/**", (route) => {
    const uid = decodeURIComponent(new URL(route.request().url()).pathname.split("/note/")[1]);
    return route.fulfill({ json: { note: uid === target.uid ? target : { ...source, pagerank_score: 0 },
      headings: uid === target.uid ? [{ uid: "head:brain:usage", note_uid: target.uid, level: 2,
        text: "Usage & examples", slug: "usage-examples", start_line: 1, end_line: 1 }] : [], sections: [],
      body: uid === target.uid ? "## Usage & examples\n\nReached destination." :
        "[[team/A & B %20#Usage & examples|Read usage]]\n\n`[[literal inline]]`\n\n```md\n[[literal fence]]\n```\n\n[unsafe](javascript:alert(1))" } });
  });
  await page.route("**/api/v1/brain/backlinks/**", (route) => route.fulfill({ json: [] }));
  await page.route("**/api/v1/brain/unlinked-mentions/**", (route) => route.fulfill({ json: [] }));
  await page.route("**/api/v1/brain/wikilink", (route) => {
    const body = route.request().postDataJSON();
    resolvedTarget = body.target;
    if (body.source_uid !== source.uid || body.target !== "team/A & B %20#Usage & examples") {
      return route.fulfill({ status: 404, json: { error: "wikilink_unresolved", message: "Wrong origin or target" } });
    }
    return route.fulfill({ json: { note_uid: target.uid, heading_uid: "head:brain:usage", heading_slug: "usage-examples" } });
  });
  await page.goto(`/?node=${encodeURIComponent(source.uid)}&kind=note`);
  const detail = page.getByTestId("detail-panel");
  await expect(detail).toContainText("[[literal inline]]");
  await expect(detail).toContainText("[[literal fence]]");
  await expect(detail.getByRole("button", { name: /literal/ })).toHaveCount(0);
  await expect(detail.locator('a[href^="javascript:"]')).toHaveCount(0);
  await detail.getByRole("button", { name: "Read usage", exact: true }).click();
  await expect.poll(() => new URL(page.url()).searchParams.get("node")).toBe(target.uid);
  expect(resolvedTarget).toBe("team/A & B %20#Usage & examples"); // decoded once, literal %20 survives
  await expect(detail.getByRole("heading", { name: "Usage & examples", exact: true })).toBeFocused();
  await expect(detail).toContainText("Reached destination.");
});

test("UI handles mocked wikilink refusal and preserves the selected source note", async ({ page }) => {
  const source = { ...note(DOCS, 1), pagerank_score: 0 };
  await page.route("**/api/v1/brain/note/**", (route) => route.fulfill({ json: {
    note: source, headings: [], sections: [], body: "[[Missing]] [[Shared alias]] [[Target#Missing heading]]",
  } }));
  await page.route("**/api/v1/brain/backlinks/**", (route) => route.fulfill({ json: [] }));
  await page.route("**/api/v1/brain/unlinked-mentions/**", (route) => route.fulfill({ json: [] }));
  await page.route("**/api/v1/brain/wikilink", (route) => route.fulfill({ status: 409,
    json: { error: "wikilink_unresolved", message: `Cannot resolve ${route.request().postDataJSON().target}` } }));
  await page.goto(`/?node=${encodeURIComponent(source.uid)}&kind=note`);
  for (const target of ["Missing", "Shared alias", "Target#Missing heading"]) {
    await page.getByTestId("detail-panel").getByRole("button", { name: target, exact: true }).click();
    await expect(page.getByRole("alert").filter({ hasText: `Cannot resolve ${target}` })).toBeVisible();
    expect(new URL(page.url()).searchParams.get("node")).toBe(source.uid);
  }
});

test("committed catalog refresh discards a delayed load-more cursor response", async ({ page }) => {
  await installDeliveryReceipts(page);
  // This is an epoch/cursor race, not the separate >2000-note scale test.
  // A short scanned page may still carry a next cursor (see fulfillNotes).
  const raceVault = { ...BRAIN, total: 3 };
  const oldCursor = note(BRAIN, 1).uid;
  let refreshed = false;
  let releaseMore: (() => void) | undefined;
  let morePending = false;
  let obsoleteDelivered = false;
  const events = { pending: "" };
  await page.route("**/api/v1/events", (route) => {
    const body = `retry: 200\n${events.pending}\n`;
    events.pending = "";
    return route.fulfill({ status: 200, contentType: "text/event-stream", body });
  });
  await page.route("**/api/v1/brain/vaults", (route) => fulfillVaults(route, [{ ...raceVault, total: refreshed ? 1 : raceVault.total }]));
  await page.route("**/api/v1/brain/tags", (route) => route.fulfill({ json: [] }));
  await page.route("**/api/v1/brain/notes?**", async (route) => {
    if (new URL(route.request().url()).searchParams.has("after")) {
      morePending = true;
      await new Promise<void>((resolve) => { releaseMore = resolve; });
      await route.fulfill({ json: [note(BRAIN, 2)], headers: { "x-total-count": "3" } });
      obsoleteDelivered = true;
      return;
    }
    return refreshed ? route.fulfill({ json: [{ ...note(BRAIN, 0), title: "Committed catalog note" }], headers: { "x-total-count": "1" } })
      : route.fulfill({ json: [note(BRAIN, 0), note(BRAIN, 1)], headers: { "x-total-count": "3", "x-next-after": encodeURIComponent(oldCursor) } });
  });
  await page.goto("/");
  const explorer = page.getByTestId("explorer-panel");
  await explorer.getByRole("tab", { name: "Notes", exact: true }).click();
  const brain = explorer.getByTestId("notes-vault-brain");
  await brain.getByRole("button", { name: "Load more" }).click();
  await expect.poll(() => morePending).toBe(true);
  const beforeEvent = await eventCount(page, "graph:updated");
  const committedParams = { vault: BRAIN.uid };
  const beforeCommit = await decodedReplyCount(page, "/api/v1/brain/notes", committedParams);
  refreshed = true;
  events.pending = "event: graph:updated\ndata: {}\n\n";
  // This tests stale cursor delivery AFTER committed refresh, not a five-second
  // SLA covering SSE reconnect, quiet-window scheduling and response decoding.
  // Observe the native event and the new epoch's decoded catalogue before the
  // unchanged DOM deadline. The old cursor remains blocked throughout.
  await expect.poll(() => eventCount(page, "graph:updated")).toBeGreaterThan(beforeEvent);
  await waitForDecodedReply(page, "/api/v1/brain/notes", committedParams, beforeCommit);
  await expect(brain).toContainText("Committed catalog note");
  const params = { vault: BRAIN.uid, after: oldCursor };
  const beforeRelease = await decodedReplyCount(page, "/api/v1/brain/notes", params);
  releaseMore!();
  await expect.poll(() => obsoleteDelivered).toBe(true);
  await waitForDecodedReply(page, "/api/v1/brain/notes", params, beforeRelease);
  await expect(brain.getByRole("listitem")).toHaveCount(1);
  await expect(brain.locator('[data-note-uid="note:brain:0002"]')).toHaveCount(0);
});


test("committed refresh keeps loaded note extent and focused filter while pages revalidate", async ({ page }) => {
  const events = { pending: "" };
  await page.route("**/api/v1/events", (route) => {
    const body = `retry: 200\n${events.pending}\n`;
    events.pending = "";
    return route.fulfill({ status: 200, contentType: "text/event-stream", body });
  });
  await page.route("**/api/v1/brain/vaults", (route) => fulfillVaults(route, [BRAIN]));
  await page.route("**/api/v1/brain/tags", (route) => route.fulfill({ json: [] }));
  let hold = false;
  let pending = false;
  let release: (() => void) | undefined;
  let restoredPage = false;
  await page.route("**/api/v1/brain/notes?**", async (route) => {
    const after = new URL(route.request().url()).searchParams.get("after");
    if (hold && after === null) {
      pending = true;
      await new Promise<void>((resolve) => { release = resolve; });
    }
    if (hold && after !== null) restoredPage = true;
    await fulfillNotes(route);
  });
  await page.goto("/");
  const explorer = page.getByTestId("explorer-panel");
  await explorer.getByRole("tab", { name: "Notes", exact: true }).click();
  const brain = explorer.getByTestId("notes-vault-brain");
  await brain.getByRole("button", { name: "Load more" }).click();
  await expect(brain.getByRole("listitem")).toHaveCount(2 * PAGE);
  const filter = explorer.getByPlaceholder("Filter notes...");
  await filter.focus();
  hold = true;
  events.pending = "event: graph:updated\ndata: {}\n\n";
  await expect.poll(() => pending).toBe(true);
  await expect(filter).toBeFocused();
  await expect(brain.getByRole("listitem")).toHaveCount(2 * PAGE);
  release!();
  await expect.poll(() => restoredPage).toBe(true);
  await expect(brain.getByRole("listitem")).toHaveCount(2 * PAGE);
  await expect(filter).toBeFocused();
  await expect(brain.locator('[data-note-uid="note:brain:1999"]')).toHaveCount(1);
});


test("an epoch interrupt before the first note response keeps an honest loading state", async ({ page }) => {
  let committed = false;
  await page.route("**/api/v1/workspaces", async (route) => {
    const committedRequest = committed;
    const response = await route.fetch();
    const body = await response.json();
    body.workspaces = body.workspaces.map((workspace: { id: string; label: string }) => ({ ...workspace,
      label: committedRequest && workspace.id === "all" ? "Epoch loading witness" : workspace.label }));
    await route.fulfill({ response, json: body });
  });
  const events = { pending: "" };
  await page.route("**/api/v1/events", (route) => {
    const body = `retry: 200\n${events.pending}\n`;
    events.pending = "";
    return route.fulfill({ status: 200, contentType: "text/event-stream", body });
  });
  await page.route("**/api/v1/brain/vaults", (route) => fulfillVaults(route, [DOCS]));
  await page.route("**/api/v1/brain/tags", (route) => route.fulfill({ json: [] }));
  await page.route("**/api/v1/brain/notes?**", (route) => fulfillNotes(route));
  const chosen = { ...note(DOCS, 1), pagerank_score: 0 };
  let phase = 0;
  const requests = [0, 0];
  const released = [false, false];
  const releases: (() => void)[][] = [[], []];
  await page.route("**/api/v1/brain/note/**", async (route) => {
    const requestPhase = phase;
    requests[requestPhase] += 1;
    if (!released[requestPhase]) await new Promise<void>((resolve) => { releases[requestPhase].push(resolve); });
    await route.fulfill({ json: { note: chosen, headings: [], sections: [], body: "Loading witness completed" } }).catch(() => {});
  });
  await page.goto("/");
  const explorer = page.getByTestId("explorer-panel");
  await explorer.getByRole("tab", { name: "Notes", exact: true }).click();
  await explorer.getByText(chosen.title, { exact: true }).click();
  const detail = page.getByTestId("detail-panel");
  await expect.poll(() => requests[0]).toBeGreaterThan(0);
  await expect(detail).toContainText("Loading note...");
  phase = 1;
  committed = true;
  events.pending = "event: graph:updated\ndata: {}\n\n";
  await expect(page.getByLabel("Workspace", { exact: true })).toContainText("Epoch loading witness");
  await expect.poll(() => requests[1]).toBeGreaterThan(0);
  await expect(detail).toContainText("Loading note...");
  await expect(detail).not.toContainText("Note not found.");
  released[1] = true;
  for (const release of releases[1]) release();
  await expect(detail).toContainText("Loading witness completed");
  released[0] = true;
  for (const release of releases[0]) release(); // Include hover/preview/context consumers in the obsolete batch.
  await expect(detail).toContainText("Loading witness completed");
});


test("catalogue failure after an epoch interrupts load-more retains rows and allows retry", async ({ page }) => {
  await installDeliveryReceipts(page);
  let failCatalog = false;
  let heldMore = false;
  let releaseMore: (() => void) | undefined;
  let moreRequests = 0;
  const events = { pending: "" };
  await page.route("**/api/v1/events", (route) => {
    const body = `retry: 200\n${events.pending}\n`;
    events.pending = "";
    return route.fulfill({ status: 200, contentType: "text/event-stream", body });
  });
  await page.route("**/api/v1/brain/vaults", (route) => failCatalog
    ? route.fulfill({ status: 503, json: { error: "catalogue_fixture_failure", message: "Catalogue retry witness" } })
    : fulfillVaults(route, [BRAIN]));
  await page.route("**/api/v1/brain/tags", (route) => route.fulfill({ json: [] }));
  await page.route("**/api/v1/brain/notes?**", async (route) => {
    if (new URL(route.request().url()).searchParams.has("after")) {
      moreRequests += 1;
      if (moreRequests === 1) {
        heldMore = true;
        await new Promise<void>((resolve) => { releaseMore = resolve; });
      }
    }
    return fulfillNotes(route);
  });
  await page.goto("/");
  const explorer = page.getByTestId("explorer-panel");
  await explorer.getByRole("tab", { name: "Notes", exact: true }).click();
  const brain = explorer.getByTestId("notes-vault-brain");
  await expect(brain.getByRole("listitem")).toHaveCount(PAGE);
  await brain.getByRole("button", { name: "Load more", exact: true }).click();
  await expect.poll(() => heldMore).toBe(true);
  failCatalog = true;
  events.pending = "event: graph:updated\ndata: {}\n\n";
  await expect(explorer.getByRole("alert")).toContainText("Catalogue retry witness");
  await expect(brain.getByRole("listitem")).toHaveCount(PAGE);
  const params = { vault: BRAIN.uid, after: note(BRAIN, PAGE - 1).uid };
  const beforeRelease = await decodedReplyCount(page, "/api/v1/brain/notes", params);
  releaseMore!();
  await waitForDecodedReply(page, "/api/v1/brain/notes", params, beforeRelease);
  await expect(brain.getByRole("listitem")).toHaveCount(PAGE);
  const retry = brain.getByRole("button", { name: "Load more", exact: true });
  await expect(retry).toHaveAttribute("aria-disabled", "false");
  await retry.click();
  await expect.poll(() => moreRequests).toBe(2);
  await expect(brain.getByRole("listitem")).toHaveCount(2 * PAGE);
  await expect(brain.locator('[data-note-uid="note:brain:1999"]')).toHaveCount(1);
});
