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
  const row = page.getByRole("button", { name: "view-one", exact: true });
  await expect(row).toBeVisible();
  return { writes, row };
}

test("perspectives on a read-only replica: Save and Delete are aria-disabled, say why, and write nothing", async ({ page }) => {
  const { writes, row } = await openPerspectives(page, true);
  const toasts = page.getByRole("region", { name: "Notifications" });

  // aria-disabled keeps the control focusable; the reason is in its name.
  const save = page.getByRole("button", { name: `Save current view, unavailable: ${READ_ONLY_MESSAGE}` });
  await expect(save).toHaveAttribute("aria-disabled", "true");
  await save.focus();
  await expect(save).toBeFocused();

  const remove = page.getByRole("button", {
    name: `Delete perspective view-one, unavailable: ${READ_ONLY_MESSAGE}`,
    exact: true,
  });
  await expect(remove).toHaveAttribute("aria-disabled", "true");

  // Activation explains itself with a toast and performs no write.
  await save.click({ force: true }); // aria-disabled fails Playwright actionability
  await expect(toasts.getByText(READ_ONLY_MESSAGE, { exact: true })).toBeVisible();
  await expect(page.getByPlaceholder("Name...")).toHaveCount(0);
  await remove.click({ force: true });
  await expect(toasts.getByText("Delete failed", { exact: true })).toBeVisible();

  // Settle, then check no request was sent and the view is still listed.
  await page.waitForTimeout(500);
  await expect(row).toBeVisible();
  expect(writes).toEqual([]);
});

test("perspectives on a writable server: Save and Delete work", async ({ page }) => {
  const { writes } = await openPerspectives(page, false);

  const save = page.getByRole("button", { name: "Save current view" });
  await expect(save).toBeEnabled();
  await save.click();
  await page.getByPlaceholder("Name...").fill("view-new");
  await page.getByRole("button", { name: "Save", exact: true }).click();
  await expect.poll(() => writes).toEqual(["POST"]);

  // Saving closes the popover; the toggle now names the active view.
  await page.getByRole("button", { name: "view-new" }).click();
  const remove = page.getByRole("button", { name: "Delete perspective view-one", exact: true });
  await expect(remove).toBeEnabled();
  await remove.click();
  await page.getByRole("button", { name: "Confirm delete perspective view-one", exact: true }).click();
  await expect(page.getByRole("button", { name: "view-one", exact: true })).toHaveCount(0);
  expect(writes).toEqual(["POST", "DELETE"]);
});
