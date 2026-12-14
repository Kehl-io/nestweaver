import AxeBuilder from "@axe-core/playwright";
import { expect, test, type APIRequestContext, type Page } from "@playwright/test";

// nw-u9f4 (the axe check nw-1130 asked for) and nw-irf1: axe runs on the main
// screens in both themes and on the open search popup. Contrast must have no
// serious or critical violation, and the popup must be a valid listbox.

interface SymbolCandidate {
  uid: string;
  name: string;
  kind: string;
}

async function findSymbol(request: APIRequestContext, query: string): Promise<SymbolCandidate> {
  for (let attempt = 0; attempt < 40; attempt += 1) {
    const response = await request.get(`/api/v1/search?q=${encodeURIComponent(query)}&limit=8`);
    if (response.ok()) {
      const symbols = (await response.json()) as SymbolCandidate[];
      const match = symbols.find((s) => s.name === query) ?? symbols[0];
      if (match) return match;
    }
    await new Promise((resolve) => setTimeout(resolve, 250));
  }
  throw new Error(`fixture has no searchable symbol for ${query}`);
}

function persistUi(page: Page, theme: "light" | "dark", explorerTab: "files" | "symbols" | "notes") {
  return page.addInitScript(
    ({ theme, explorerTab }) => {
      window.localStorage.setItem(
        "nestweaver-ui",
        JSON.stringify({
          state: { layoutMode: "panels", viewMode: "graph", representationMode: "graph", theme, explorerTab },
          version: 6,
        }),
      );
    },
    { theme, explorerTab },
  );
}

async function seriousViolations(page: Page, rules: string[]) {
  const results = await new AxeBuilder({ page }).withRules(rules).analyze();
  return results.violations
    .filter((violation) => violation.impact === "serious" || violation.impact === "critical")
    .map((violation) => ({
      id: violation.id,
      impact: violation.impact,
      nodes: violation.nodes.map((node) => `${node.target.join(" ")} :: ${node.any.map((check) => check.message).join("; ")}`),
    }));
}

const screens = [
  { name: "overview", path: () => "/", tab: "files" },
  { name: "notes", path: () => "/", tab: "notes" },
  { name: "symbols", path: () => "/", tab: "symbols" },
  { name: "symbol detail", path: (symbol: SymbolCandidate) => `/?node=${encodeURIComponent(symbol.uid)}&kind=${symbol.kind}`, tab: "files" },
  { name: "matrix", path: () => "/?representation=matrix", tab: "files" },
  { name: "JSON", path: () => "/?representation=json", tab: "files" },
] as const;

for (const theme of ["dark", "light"] as const) {
  for (const screen of screens) {
    test(`${screen.name} has no serious color-contrast violations in the ${theme} theme (nw-u9f4)`, async ({ page, request }) => {
      const symbol = await findSymbol(request, "greet");
      await persistUi(page, theme, screen.tab);
      await page.setViewportSize({ width: 1440, height: 900 });
      await page.goto(screen.path(symbol));
      await expect(page.getByTestId("top-bar")).toBeVisible({ timeout: 15_000 });
      await expect
        .poll(() => page.evaluate(() => document.documentElement.classList.contains("dark")))
        .toBe(theme === "dark");
      if (screen.name === "symbol detail") {
        await expect(page.getByRole("complementary", { name: "Source and note evidence" })).toContainText(symbol.name, { timeout: 15_000 });
      }
      if (screen.name === "symbols") {
        await expect(page.getByRole("tab", { name: "Symbols", exact: true })).toHaveAttribute("aria-selected", "true");
      }
      expect(await seriousViolations(page, ["color-contrast"])).toEqual([]);
    });
  }
}

for (const theme of ["dark", "light"] as const) {
  test(`the open search popup has no listbox or nested-interactive violations in the ${theme} theme (nw-irf1)`, async ({ page }) => {
    await persistUi(page, theme, "files");
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.goto("/");
    await expect(page.getByTestId("top-bar")).toBeVisible({ timeout: 15_000 });
    await page.getByTestId("search-input").fill("greet");
    await expect(page.getByRole("listbox", { name: "Search results" }).getByRole("option").first()).toBeVisible({ timeout: 10_000 });
    expect(
      await seriousViolations(page, [
        "nested-interactive",
        "aria-required-children",
        "aria-required-parent",
        "aria-allowed-role",
        "aria-valid-attr-value",
        "color-contrast",
      ]),
    ).toEqual([]);
  });
}
