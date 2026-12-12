import { expect, test, type Page } from "@playwright/test";

// nw-755 slice 2: the main shell has a document h1, and task-list checkboxes
// in the note preview carry an accessible name. The API is mocked.

const note = {
  uid: "note:a11y-basics",
  vault_uid: "vlt:a11y",
  file_path: "tasks.md",
  title: "A11yTasksNote",
  note_kind: "General",
  word_count: 6,
  content_hash: "fixture",
  frontmatter: null,
  created_at: null,
  modified_at: null,
  pagerank_score: 0,
};

const heading = {
  uid: "heading:a11y-title",
  note_uid: note.uid,
  level: 1,
  text: "Task Title",
  slug: "task-title",
  start_line: 1,
  end_line: 1,
};

async function openNote(page: Page): Promise<void> {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.route("**/api/v1/brain/vaults", (route) =>
    route.fulfill({ json: [{ uid: note.vault_uid, name: "a11y", root_path: "/fixture", instance_id: "fixture", note_count: 1 }] }),
  );
  await page.route("**/api/v1/brain/tags", (route) => route.fulfill({ json: [] }));
  await page.route("**/api/v1/brain/notes?**", (route) =>
    route.fulfill({ json: [note], headers: { "x-total-count": "1" } }),
  );
  await page.route("**/api/v1/brain/note/**", (route) =>
    route.fulfill({
      json: { note, headings: [heading], sections: [], body: "# Task Title\n\n- [ ] a\n- [x] b\n" },
    }),
  );
  await page.goto("/");
  await expect(page.getByTestId("top-bar")).toBeVisible({ timeout: 15_000 });
}

test("the main shell exposes exactly one document h1", async ({ page }) => {
  await openNote(page);
  await expect(page.getByRole("heading", { level: 1 })).toHaveCount(1);
});

test("note preview task-list checkboxes have accessible names and headings keep their uid", async ({ page }) => {
  await openNote(page);
  const explorer = page.getByTestId("explorer-panel");
  await explorer.getByRole("tab", { name: "Notes", exact: true }).click();
  await explorer.getByText(note.title, { exact: true }).click();
  const detail = page.getByTestId("detail-panel");
  await expect(detail).toContainText("Note Evidence");
  await expect(detail.getByRole("checkbox", { name: "Open task" })).toHaveCount(1);
  await expect(detail.getByRole("checkbox", { name: "Completed task" })).toHaveCount(1);
  await expect(detail.getByRole("checkbox", { name: "Completed task" })).toBeChecked();
  await expect(detail.getByRole("checkbox", { name: "Open task" })).toBeDisabled();
  // Control: the note's own h1 keeps its heading uid.
  await expect(detail.locator(`h1[data-heading-uid="${heading.uid}"]`)).toHaveText("Task Title");
});
