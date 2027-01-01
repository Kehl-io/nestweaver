import { expect, test, type Page, type Route } from "@playwright/test";

const queuePath = "**/admin/api/queue";

async function openQueue(page: Page, drainStatus?: (route: Route) => void | Promise<void>) {
  await page.addInitScript(() => sessionStorage.setItem("admin_token", "fixture-admin-queue"));
  await page.clock.install();
  await page.route("**/admin/api/drain/status", drainStatus ?? ((route) =>
    route.fulfill({ json: { drained: false } })
  ));
  await page.goto("/admin/queue");
  await expect(page.getByRole("heading", { name: "Job Queue" })).toBeVisible();
}

function depth(route: Route, value: number) {
  return route.fulfill({ json: { depth: value, pending: value, running: [] } });
}

test("queue keeps the newest settled poll through slow success, outage, and recovery", async ({ page }) => {
  const held: Route[] = [];
  let hold = false;
  let currentDepth: number | null = 7;
  await page.route(queuePath, (route) => {
    if (hold) {
      held.push(route);
      return;
    }
    return currentDepth === null
      ? route.fulfill({ status: 503 })
      : depth(route, currentDepth);
  });
  await openQueue(page);
  await expect(page.getByText("7", { exact: true })).toBeVisible();

  hold = true;
  await page.clock.runFor(5000);
  await expect.poll(() => held.length).toBe(1);

  hold = false;
  currentDepth = null;
  await page.clock.runFor(5000);
  const failure = page.getByRole("alert").filter({ hasText: "503" });
  await expect(failure).toBeVisible();
  await expect(page.getByText("Queue Depth", { exact: true })).toHaveCount(0);
  await expect(page.getByText("Loading...", { exact: true })).toHaveCount(0);

  // An older success must neither replace the newer failure nor show its depth.
  await depth(held[0], 88);
  await page.clock.runFor(500);
  await expect(failure).toBeVisible();
  await expect(page.getByText("88", { exact: true })).toHaveCount(0);

  // A slow result may still be shown if the newer refresh has yet to settle.
  hold = true;
  await page.clock.runFor(5000);
  await expect.poll(() => held.length).toBe(2);
  await page.clock.runFor(5000);
  await expect.poll(() => held.length).toBe(3);
  await depth(held[1], 3);
  await expect(page.getByText("3", { exact: true })).toBeVisible();
  await expect(failure).toHaveCount(0);

  await depth(held[2], 4);
  await expect(page.getByText("4", { exact: true })).toBeVisible();
});

test("leaving the queue aborts outstanding polls and stops polling", async ({ page }) => {
  let calls = 0;
  await page.route(queuePath, (route) => {
    calls += 1;
    if (calls === 1) return depth(route, 7);
  });
  await page.route("**/admin/api/repos", (route) => route.fulfill({ json: [] }));
  await openQueue(page);
  await expect(page.getByText("7", { exact: true })).toBeVisible();
  await page.clock.runFor(5000);
  await expect.poll(() => calls).toBe(2);

  const aborted = page.waitForEvent("requestfailed", (request) =>
    new URL(request.url()).pathname === "/admin/api/queue",
  );
  await page.getByRole("link", { name: "Repos", exact: true }).click();
  await aborted;
  await expect(page).toHaveURL(/\/admin\/repos$/);
  await page.clock.runFor(10000);
  expect(calls).toBe(2);
});

test("successful drain invalidates pending reads from before the forced refresh", async ({ page }) => {
  const queueReads: Route[] = [];
  const drainReads: Route[] = [];
  let hold = false;
  await page.route(queuePath, (route) => {
    if (!hold) return depth(route, 7);
    queueReads.push(route);
  });
  await page.route("**/admin/api/drain", (route) =>
    route.fulfill({ json: { message: "workers drained" } }),
  );
  await openQueue(page, (route) => {
    if (!hold) return route.fulfill({ json: { drained: false } });
    drainReads.push(route);
  });
  const drain = page.getByRole("button", { name: "Drain", exact: true });
  await expect(drain).toBeVisible();
  await expect(page.getByText("7", { exact: true })).toBeVisible();

  hold = true;
  await page.clock.runFor(5000);
  await expect.poll(() => [queueReads.length, drainReads.length]).toEqual([1, 1]);
  await drain.click();
  // A mutation kicks off a refresh without waiting for the next interval.
  await expect.poll(() => [queueReads.length, drainReads.length]).toEqual([2, 2]);

  await depth(queueReads[0], 88);
  await drainReads[0].fulfill({ json: { drained: true } });
  await page.clock.runFor(500);
  await expect(page.getByText("7", { exact: true })).toBeVisible();
  await expect(page.getByText("88", { exact: true })).toHaveCount(0);
  await expect(drain).toBeVisible();

  await depth(queueReads[1], 3);
  await drainReads[1].fulfill({ json: { drained: true } });
  await expect(page.getByText("3", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Resume", exact: true })).toBeVisible();
});
