import { expect, test } from "@playwright/test";

// nw-531 slice 1: the Notes row put the folder inside the title span with only
// a CSS margin, so its text and accessible name read "Open TasksTasks".

const VAULT = { uid: "vlt:fixture:brain", name: "brain" };

test.use({ viewport: { width: 1440, height: 900 } });

test("note row names title and folder separately", async ({ page }) => {
  await page.route("**/api/v1/brain/vaults", (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify([
        { uid: VAULT.uid, name: VAULT.name, root_path: "/fixture/brain", instance_id: "fixture", note_count: 2 },
      ]),
    }),
  );
  await page.route("**/api/v1/brain/tags", (route) =>
    route.fulfill({ status: 200, contentType: "application/json", body: "[]" }),
  );
  await page.route("**/api/v1/brain/notes?**", (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      headers: { "x-total-count": "2" },
      body: JSON.stringify([
        {
          uid: "note:brain:plain",
          vault_uid: VAULT.uid,
          file_path: "plain.md",
          title: "Plain Note",
          note_kind: "General",
          word_count: 7,
          content_hash: "h0",
          frontmatter: null,
          created_at: null,
          modified_at: null,
          pagerank_score: null,
        },
        {
          uid: "note:brain:open-tasks",
          vault_uid: VAULT.uid,
          file_path: "Tasks/Open Tasks.md",
          title: "Open Tasks",
          note_kind: "General",
          word_count: 123,
          content_hash: "h1",
          frontmatter: null,
          created_at: null,
          modified_at: null,
          pagerank_score: null,
        },
      ]),
    }),
  );

  await page.goto("/");
  const explorer = page.getByTestId("explorer-panel");
  await explorer.getByRole("tab", { name: "Notes", exact: true }).click();

  const row = explorer.locator('[data-note-uid="note:brain:open-tasks"]');
  await expect(row).toBeVisible();
  await expect(explorer.getByRole("button", { name: /^Open Tasks, in (folder )?Tasks/ })).toBeVisible();
  const text = (await row.textContent()) ?? "";
  expect(text).not.toContain("Open TasksTasks");
  expect(text).toContain("Open Tasks");
  // The name keeps the kind and word count the visible row shows.
  await expect(explorer.getByRole("button", { name: /^Open Tasks, in folder Tasks.*General.*123w/ })).toBeVisible();
  // A folderless row's name is unchanged: content-derived title, kind, count.
  await expect(explorer.getByRole("button", { name: /^Plain Note\s*General\s*7w$/ })).toBeVisible();
});
