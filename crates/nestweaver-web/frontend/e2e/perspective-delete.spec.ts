import { expect, test, type Page } from "@playwright/test";

// nw-1044: a refused or failed perspective delete must not remove the view.

const PERSPECTIVES = [
  { id: "p-1", name: "view-one", config: { mode: "context" } },
  { id: "p-2", name: "view-two", config: { mode: "context" } },
];

// The visible toast lives in the "Notifications" region; the aria-live announcer
// repeats the same text outside it, so scope to the region to stay unambiguous.
function toasts(page: Page) {
  return page.getByRole("region", { name: "Notifications" });
}

async function openWithDelete(page: Page, status: number, body: unknown) {
  await page.route("**/api/v1/perspectives", async (route) => {
    if (route.request().method() === "GET") {
      await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(PERSPECTIVES) });
    } else {
      await route.fallback();
    }
  });
  await page.route("**/api/v1/perspectives/p-1", async (route) => {
    if (route.request().method() !== "DELETE") return route.fallback();
    if (status === 204) return route.fulfill({ status });
    return route.fulfill({ status, contentType: "application/json", body: JSON.stringify(body) });
  });
  await page.goto("/");
  await page.getByRole("button", { name: "Perspectives" }).click();
  const row = page.getByRole("button", { name: "view-one", exact: true });
  await expect(row).toBeVisible();
  await page.getByRole("button", { name: "Delete perspective view-one", exact: true }).click();
  await page.getByRole("button", { name: "Confirm delete perspective view-one", exact: true }).click();
}

test("perspective delete: a 403 keeps the view and shows the server message", async ({ page }) => {
  await openWithDelete(page, 403, { error: "read_only_replica", message: "replica is read-only" });
  await expect(toasts(page).getByText("Delete failed", { exact: true })).toBeVisible();
  await expect(toasts(page).getByText("replica is read-only", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "view-one", exact: true })).toBeVisible();
});

test("perspective delete: a 204 removes the view", async ({ page }) => {
  await openWithDelete(page, 204, null);
  await expect(page.getByRole("button", { name: "view-one", exact: true })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "view-two", exact: true })).toBeVisible();
  await expect(page.getByText("Delete failed", { exact: true })).toHaveCount(0);
});

test("perspective delete: a 404 removes the view without an error toast", async ({ page }) => {
  await openWithDelete(page, 404, { error: "perspective p-1 not found" });
  await expect(page.getByRole("button", { name: "view-one", exact: true })).toHaveCount(0);
  await expect(page.getByText("Delete failed", { exact: true })).toHaveCount(0);
});

// nw-1130: the delete button must be reachable without hovering (keyboard, touch).
test("perspective delete: reachable by keyboard without hover and named after its view", async ({ page }) => {
  await page.route("**/api/v1/perspectives", async (route) => {
    if (route.request().method() === "GET") {
      await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(PERSPECTIVES) });
    } else {
      await route.fallback();
    }
  });
  await page.route("**/api/v1/perspectives/p-1", async (route) => {
    if (route.request().method() !== "DELETE") return route.fallback();
    return route.fulfill({ status: 204 });
  });
  await page.goto("/");
  await page.getByRole("button", { name: "Perspectives" }).click();
  const restore = page.getByRole("button", { name: "view-one", exact: true });
  await expect(restore).toBeVisible();

  const remove = page.getByRole("button", { name: "Delete perspective view-one", exact: true });
  await expect(remove).toHaveCount(1);
  // Never hovered: it is rendered, not display:none.
  expect(await remove.evaluate((el) => getComputedStyle(el).display)).not.toBe("none");

  // At rest it is fully opaque and a comfortable touch target.
  expect(await remove.evaluate((el) => getComputedStyle(el).opacity)).toBe("1");
  const box = await remove.boundingBox();
  expect(box?.width ?? 0).toBeGreaterThanOrEqual(24);
  expect(box?.height ?? 0).toBeGreaterThanOrEqual(24);

  await restore.focus();
  await page.keyboard.press("Tab");
  await expect(remove).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(restore).toBeVisible();
  await expect(page.getByRole("button", { name: "Cancel", exact: true })).toBeFocused();
  await page.keyboard.press("Tab");
  const confirm = page.getByRole("button", { name: "Confirm delete perspective view-one", exact: true });
  await expect(confirm).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(restore).toHaveCount(0);
  const next = page.getByRole("button", { name: "view-two", exact: true });
  await expect(next).toBeVisible();
  // Focus moves to the next row's restore button rather than falling to <body>.
  await expect(next).toBeFocused();
});

test("perspective delete: deleting the last row focuses the previous row, then the toggle", async ({ page }) => {
  await page.route("**/api/v1/perspectives", async (route) => {
    if (route.request().method() === "GET") {
      await route.fulfill({ status: 200, contentType: "application/json", body: JSON.stringify(PERSPECTIVES) });
    } else {
      await route.fallback();
    }
  });
  await page.route("**/api/v1/perspectives/*", async (route) => {
    if (route.request().method() !== "DELETE") return route.fallback();
    return route.fulfill({ status: 204 });
  });
  await page.goto("/");
  await page.getByRole("button", { name: "Perspectives" }).click();
  await page.getByRole("button", { name: "Delete perspective view-two", exact: true }).focus();
  await page.keyboard.press("Enter");
  await page.getByRole("button", { name: "Confirm delete perspective view-two", exact: true }).click();
  await expect(page.getByRole("button", { name: "view-one", exact: true })).toBeFocused();
  await page.getByRole("button", { name: "Delete perspective view-one", exact: true }).focus();
  await page.keyboard.press("Enter");
  await page.getByRole("button", { name: "Confirm delete perspective view-one", exact: true }).click();
  await expect(page.getByRole("button", { name: "Perspectives" })).toBeFocused();
});


test("perspective delete: touch asks first and cancel never writes", async ({ browser, baseURL }) => {
  const context = await browser.newContext({ baseURL, viewport: { width: 390, height: 844 }, hasTouch: true });
  try {
    const page = await context.newPage();
    const deleted: string[] = [];
    let finishDelete!: () => void;
    const response = new Promise<void>((resolve) => {
      finishDelete = resolve;
    });
    await page.route("**/api/v1/perspectives", (route) => route.fulfill({ json: PERSPECTIVES }));
    await page.route("**/api/v1/perspectives/*", async (route) => {
      if (route.request().method() !== "DELETE") return route.fallback();
      deleted.push(new URL(route.request().url()).pathname.split("/").pop()!);
      await response;
      await route.fulfill({ status: 204 });
    });
    try {
      await page.goto("/");
      await page.getByRole("button", { name: "View", exact: true }).tap();
      const remove = page.getByRole("button", { name: "Delete perspective view-one", exact: true });
      const confirm = page.getByRole("button", { name: "Confirm delete perspective view-one", exact: true });
      const first = page.getByRole("button", { name: "view-one", exact: true });
      const second = page.getByRole("button", { name: "view-two", exact: true });

      await remove.tap();
      await expect(confirm).toBeVisible();
      expect(deleted).toEqual([]);
      await page.keyboard.press("Escape");
      await expect(confirm).toHaveCount(0);
      await expect(remove).toBeFocused();

      await remove.tap();
      await second.focus();
      await expect(confirm).toHaveCount(0);
      await expect(first).toBeVisible();
      expect(deleted).toEqual([]);

      await remove.tap();
      await confirm.tap();
      await expect(confirm).toHaveAttribute("aria-disabled", "true");
      await expect.poll(() => deleted).toEqual(["p-1"]);
      await confirm.tap({ force: true });
      finishDelete();
      await expect(first).toHaveCount(0);
      await expect(second).toBeVisible();
      expect(deleted).toEqual(["p-1"]);
    } finally {
      finishDelete();
    }
  } finally {
    await context.close();
  }
});

for (const focusTarget of ["another control in the popover", "the workspace selector"]) {
  test(`perspective delete: a delayed completion preserves focus on ${focusTarget}`, async ({ page }) => {
    await page.route("**/api/v1/perspectives", (route) => route.fulfill({ json: PERSPECTIVES }));
    let finishDelete!: () => void;
    const pending = new Promise<void>((resolve) => { finishDelete = resolve; });
    await page.route("**/api/v1/perspectives/p-1", async (route) => {
      if (route.request().method() !== "DELETE") return route.fallback();
      await pending;
      await route.fulfill({ status: 204 });
    });

    try {
      await page.goto("/");
      const toggle = page.getByRole("button", { name: "Perspectives", exact: true });
      await toggle.click();
      await page.getByRole("button", { name: "view-one", exact: true }).click();
      await page.getByRole("button", { name: "view-one", exact: true }).click();

      const remove = page.getByRole("button", { name: "Delete perspective view-one", exact: true });
      await remove.click();
      const confirm = page.getByRole("button", { name: "Confirm delete perspective view-one", exact: true });
      await confirm.click();
      await expect(confirm).toHaveAttribute("aria-disabled", "true");

      const workspaceFocus = focusTarget === "the workspace selector";
      if (workspaceFocus) await page.keyboard.press("Escape");
      const target = workspaceFocus
        ? page.getByRole("combobox", { name: "Workspace", exact: true })
        : page.getByRole("button", { name: "Save current view", exact: true });
      await target.focus();
      finishDelete();

      // The toggle changes from the active view's name when deletion completes.
      await expect(toggle).toBeVisible();
      await expect(target).toBeFocused();
      if (workspaceFocus) await toggle.click();
      await expect(page.getByRole("button", { name: "view-two", exact: true })).toBeVisible();
      await expect(remove).toHaveCount(0);
    } finally {
      finishDelete();
    }
  });
}
