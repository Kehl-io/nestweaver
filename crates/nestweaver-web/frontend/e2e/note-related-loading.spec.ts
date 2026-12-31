import { expect, test, type Page } from "@playwright/test";

const FIRST = "note:fixture:first";
const NEXT = "note:fixture:next";
const FIRST_BODY = "First note evidence.";
const NEXT_BODY = "Next note evidence.";
const MENTION = { note_uid: "note:fixture:mention", title: "Related fixture", path: "related.md", snippet: "Mentions the source note." };

test.use({ viewport: { width: 1440, height: 900 } });

async function mockNotes(page: Page) {
  await page.route("**/api/v1/brain/note/**", (route) => {
    const uid = decodeURIComponent(new URL(route.request().url()).pathname.split("/note/")[1]);
    const first = uid === FIRST;
    return route.fulfill({
      json: {
        note: {
          uid, vault_uid: "vlt:fixture:notes", file_path: first ? "first.md" : "next.md",
          title: first ? "First fixture note" : "Next fixture note", note_kind: "General",
          word_count: 3, pagerank_score: 0,
        },
        headings: [], sections: [],
        body: first ? FIRST_BODY + "\n\n[[Next|Open next fixture]]" : NEXT_BODY,
      },
    });
  });
  await page.route("**/api/v1/brain/backlinks/**", (route) => route.fulfill({ json: [] }));
  await page.route("**/api/v1/brain/wikilink", (route) => route.fulfill({ json: {
    note_uid: NEXT, heading_uid: null, heading_slug: null,
  } }));
}

async function openFirstNote(page: Page) {
  await page.goto(`/?node=${encodeURIComponent(FIRST)}&kind=note`);
  return page.getByTestId("detail-panel");
}

function holdResponse() {
  let release!: () => void;
  const wait = new Promise<void>((resolve) => { release = resolve; });
  return { wait, release };
}

test("note title and body render before held unlinked mentions", async ({ page }) => {
  await mockNotes(page);
  const held = holdResponse();
  await page.route("**/api/v1/brain/unlinked-mentions/**", async (route) => {
    await held.wait;
    await route.fulfill({ json: [MENTION] });
  });
  try {
    const detail = await openFirstNote(page);
    await expect(detail.getByText("First fixture note", { exact: true })).toBeVisible();
    await expect(detail.getByText(FIRST_BODY)).toBeVisible();
    await expect(detail.getByText(MENTION.title)).toHaveCount(0);
    held.release();
    await expect(detail.getByText(MENTION.title)).toBeVisible();
  } finally {
    held.release();
  }
});

test("switching notes drops late unlinked mentions and isolates optional errors", async ({ page }) => {
  await mockNotes(page);
  const held = holdResponse();
  const receivedFirst = holdResponse();
  await page.route("**/api/v1/brain/unlinked-mentions/**", async (route) => {
    if (decodeURIComponent(route.request().url()).endsWith(FIRST)) {
      receivedFirst.release();
      await held.wait;
      // The old fetch may have been aborted on selection change.
      await route.fulfill({ json: [MENTION] }).catch(() => {});
      return;
    }
    await route.fulfill({ status: 500, json: { error: "Optional query failed" } });
  });
  try {
    const detail = await openFirstNote(page);
    await receivedFirst.wait;
    await expect(detail.getByText(FIRST_BODY)).toBeVisible();
    const optionalFailure = page.waitForResponse((response) =>
      decodeURIComponent(response.url()).endsWith(`/unlinked-mentions/${NEXT}`),
    );
    await detail.getByRole("button", { name: "Open next fixture" }).click();
    await expect(detail.getByText(NEXT_BODY)).toBeVisible();
    expect((await optionalFailure).status()).toBe(500);
    held.release();
    await expect(detail.getByText(MENTION.title)).toHaveCount(0);
    await expect(detail.getByText("Optional query failed")).toHaveCount(0);
    await expect(detail.getByText(FIRST_BODY)).toHaveCount(0);
  } finally {
    held.release();
  }
});

test("note failure is visible when optional results are empty", async ({ page }) => {
  await mockNotes(page);
  await page.route("**/api/v1/brain/note/**", (route) =>
    route.fulfill({ status: 404, json: { error: "Fixture note missing" } }),
  );
  await page.route("**/api/v1/brain/unlinked-mentions/**", (route) => route.fulfill({ json: [] }));
  const detail = await openFirstNote(page);
  await expect(detail.getByText("Fixture note missing")).toBeVisible();
  await expect(detail.getByText(FIRST_BODY)).toHaveCount(0);
});
