import { expect, test } from "@playwright/test";

// nw-538: a graph label containing code points the bundled Inter font lacks
// (CJK, emoji) must not make troika ask a remote font resolver. The API is
// mocked, so this needs no daemon; it only
// needs the UI served from a Vite dev server or the embedded build.

const LABEL_SYMBOL = "def weird_é日本():";

const landmark = (uid: string, label: string, score: number) => ({
  uid,
  kind: "symbol",
  label,
  location: "m.py",
  score,
  reason: "fixture",
});

test("labels with uncovered glyphs never reach a remote font resolver (nw-538)", async ({ page }) => {
  // Software GL typesets slowly; the config default of 30 s is too short.
  test.setTimeout(120_000);
  const requests: string[] = [];
  const consoleMessages: string[] = [];
  const pageErrors: string[] = [];
  page.on("request", (req) => requests.push(req.url()));
  page.on("console", (msg) => consoleMessages.push(msg.text()));
  page.on("pageerror", (err) => pageErrors.push(String(err)));

  const landmarks = [
    landmark("sym:weird", LABEL_SYMBOL, 9),
    landmark("sym:emoji", "party_\u{1F600}_handler", 8),
    landmark("sym:plain", "plain_ascii", 7),
  ];
  await page.route((u) => u.pathname.startsWith("/api/v1/"), async (route) => {
    const url = new URL(route.request().url());
    const json = (body: unknown) =>
      route.fulfill({ contentType: "application/json", body: JSON.stringify(body) });
    if (url.pathname === "/api/v1/overview") {
      return json({
        counts: { project_count: 1, repo_count: 1, service_count: 0, vault_count: 0, note_count: 0, symbol_count: 3, gap_count: 0 },
        landmarks,
        start_here: landmarks,
        gaps: [],
      });
    }
    if (url.pathname === "/api/v1/brain/status") return json({});
    if (url.pathname === "/api/v1/events") return route.abort();
    return json([]);
  });

  await page.setViewportSize({ width: 900, height: 600 });
  await page.goto("/");

  // Positive control: troika requests the label font only once a label
  // <Text> has mounted, and it checks glyph coverage right after loading it.
  // Without this the zero-request assertions below could pass vacuously.
  await expect(page.locator("canvas").first()).toBeVisible({ timeout: 60_000 });
  await expect
    .poll(() => requests.some((u) => new URL(u).pathname === "/fonts/inter-500.ttf"), {
      message: "troika never requested the label font, so no label <Text> mounted",
      timeout: 60_000,
    })
    .toBe(true);
  // Bounded window for the resolver call (if any) that would follow.
  await page.waitForTimeout(5_000);

  // DOM panes keep the full, unsubstituted name.
  await expect(page.getByText(LABEL_SYMBOL).first()).toBeVisible();

  const resolver = (text: string) =>
    text.includes("cdn.jsdelivr.net") || text.includes("unicode-font-resolver");
  expect(requests.filter(resolver), "requests to a remote font resolver").toEqual([]);
  expect(consoleMessages.filter(resolver), "console messages naming a remote font resolver").toEqual([]);
  expect(pageErrors, "uncaught page errors").toEqual([]);
});
