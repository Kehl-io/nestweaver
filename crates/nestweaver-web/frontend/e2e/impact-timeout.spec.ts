import { expect, test } from "@playwright/test";
import { IMPACT_TIMEOUT_MS, impactTimeoutMessage } from "../src/api/impactLens";

// nw-1132: a client-side impact timeout must not blame rank computation, since
// a slow read on a heavily depended-on symbol times out on a settled graph.
const META = {
  workspace_id: "ws",
  workspace_type: "project",
  trust: {
    data_scope: "local-only",
    federation: "local-only",
    freshness: "current",
    capability: "local-index",
    result: "complete",
    source_confidence: "extracted",
    partial: false,
    unsupported: [],
    message: "",
  },
  provenance: [],
  truncation: { truncated: false },
  continuation: { has_more: false },
};

test.describe("Impact timeout wording (nw-1132)", () => {
  test("a hung impact request does not claim ranks are computing", async ({ page }) => {
    test.setTimeout(60_000);
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.clock.install();

    await page.route("**/api/v1/**", (route) => {
      const path = new URL(route.request().url()).pathname;
      if (path.startsWith("/api/v1/impact/")) return; // never respond
      if (path === "/api/v1/events") return route.abort();
      const hub = {
        uid: "py:hub", name: "hub", kind: "function", repo_uid: "repo",
        file_path: "h.py", start_line: 1, signature: "def hub()",
        summary: null, pagerank_score: 0.5,
      };
      const body = path.startsWith("/api/v1/symbol/")
        ? { symbol: hub, callers: [], callees: [] }
        : path === "/api/v1/workspaces"
        ? {
            workspaces: [{
              id: "ws",
              type: "project",
              label: "ws",
              counts: {
                project_count: 1, repo_count: 1, service_count: 0,
                vault_count: 0, note_count: 0, symbol_count: 1,
              },
              _meta: META,
            }],
            _meta: META,
          }
        : path === "/api/v1/overview"
          ? { counts: {}, landmarks: [], start_here: [], gaps: [], _meta: META }
          : [];
      return route.fulfill({
        status: 200,
        contentType: "application/json",
        body: JSON.stringify(body),
      });
    });

    await page.goto("/?mode=impact&lens=impact&node=py%3Ahub&kind=function&workspace=ws");
    await expect(page.getByTestId("graph-panel")).toBeVisible({ timeout: 15_000 });
    // Release the initial-read barrier, then run out the 30 s client timeout.
    await page.clock.fastForward(3_000);
    await page.clock.fastForward(IMPACT_TIMEOUT_MS + 1_000);

    const body = page.locator("body");
    const expected = impactTimeoutMessage();
    expect(expected).toContain(`${IMPACT_TIMEOUT_MS / 1000} seconds`);
    await expect(body).toContainText(expected, { timeout: 10_000 });
    // The toast carries the same text.
    const toast = page.getByRole("region", { name: "Notifications" });
    await expect(toast).toContainText("Impact is taking longer than expected");
    await expect(toast).toContainText(expected);
    await expect(body).not.toContainText("ranks are computing");
  });
});
