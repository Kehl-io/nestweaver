import { expect, test, type Page } from "@playwright/test";

// nw-1013: on a read-only snapshot replica (capabilities `read_only: true`)
// the perspective Save and Delete controls are disabled and explain why, in
// the server's own refusal words. With `read_only: false` they work.

const READ_ONLY_MESSAGE =
  "this daemon serves a read-only snapshot replica; perspective writes are not available";

const PERSPECTIVES = [{ id: "p-1", name: "view-one", config: { mode: "context" } }];

async function openPerspectives(page: Page, readOnly: boolean) {
  const writes: string[] = [];
  await page.route("**/api/v1/capabilities", (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify({ federated: false, read_only: readOnly }),
    }),
  );
  await page.route("**/api/v1/perspectives", async (route) => {
    const method = route.request().method();
    if (method === "GET") {
      return route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(PERSPECTIVES) });
    }
    if (method === "POST") {
      writes.push("POST");
      const { name, config } = route.request().postDataJSON() as { name: string; config: unknown };
      return route.fulfill({
        status: 201,
        contentType: "application/json",
        body: JSON.stringify({ id: "p-new", name, config }),
      });
    }
    return route.fallback();
  });
  await page.route("**/api/v1/perspectives/p-1", async (route) => {
    if (route.request().method() !== "DELETE") return route.fallback();
    writes.push("DELETE");
    return route.fulfill({ status: 204 });
  });
  await page.goto("/");
  await page.getByRole("button", { name: "Perspectives" }).click();
  const row = page.getByRole("button", { name: "view-one" });
  await expect(row).toBeVisible();
  return { writes, row };
}

test("perspectives on a read-only replica: Save and Delete are disabled with the reason", async ({ page }) => {
  const { writes, row } = await openPerspectives(page, true);

  const save = page.getByRole("button", { name: "Save current view" });
  await expect(save).toBeDisabled();
  await expect(save).toHaveAttribute("title", READ_ONLY_MESSAGE);

  // The delete button is hover-only today.
  await row.hover();
  const remove = page.getByRole("button", { name: "Delete perspective" });
  await expect(remove).toBeDisabled();
  await expect(remove).toHaveAttribute("title", READ_ONLY_MESSAGE);

  await remove.click({ force: true });
  await save.click({ force: true });
  await expect(page.getByRole("button", { name: "view-one" })).toBeVisible();
  await expect(page.getByPlaceholder("Name...")).toHaveCount(0);
  expect(writes).toEqual([]);
});

test("perspectives on a writable server: Save and Delete work", async ({ page }) => {
  const { writes, row } = await openPerspectives(page, false);

  const save = page.getByRole("button", { name: "Save current view" });
  await expect(save).toBeEnabled();
  await save.click();
  await page.getByPlaceholder("Name...").fill("view-new");
  await page.getByRole("button", { name: "Save", exact: true }).click();
  await expect.poll(() => writes).toEqual(["POST"]);

  // Saving closes the popover; the toggle now names the active view.
  await page.getByRole("button", { name: "view-new" }).click();
  await row.hover();
  const remove = page.getByTitle("Delete perspective").first();
  await expect(remove).toBeEnabled();
  await remove.click();
  await expect(page.getByRole("button", { name: "view-one" })).toHaveCount(0);
  expect(writes).toEqual(["POST", "DELETE"]);
});
