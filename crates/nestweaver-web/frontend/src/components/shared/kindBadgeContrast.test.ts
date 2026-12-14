import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

// nw-u9f4: every KindBadge colour, with its text colour, must reach WCAG AA
// (4.5:1) in both themes. The values are read from index.css so a token edit
// that breaks contrast fails here, without a browser.

const css = readFileSync(new URL("../../index.css", import.meta.url), "utf8");
const badgeSource = readFileSync(new URL("./KindBadge.tsx", import.meta.url), "utf8");

function block(opening: string): Map<string, string> {
  const start = css.indexOf(opening);
  assert.notEqual(start, -1, `index.css has ${opening}`);
  const end = css.indexOf("\n}", start);
  const tokens = new Map<string, string>();
  for (const match of css.slice(start, end).matchAll(/(--[a-z0-9-]+):\s*(#[0-9a-fA-F]{6})\s*;/g)) {
    tokens.set(match[1], match[2]);
  }
  return tokens;
}

function channel(value: number): number {
  const c = value / 255;
  return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
}

function luminance(hex: string): number {
  const n = Number.parseInt(hex.slice(1), 16);
  return 0.2126 * channel((n >> 16) & 255) + 0.7152 * channel((n >> 8) & 255) + 0.0722 * channel(n & 255);
}

function ratio(a: string, b: string): number {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
  return (hi + 0.05) / (lo + 0.05);
}

const themes = new Map([
  ["light", new Map([...block("@theme {"), ...block(":root {")])],
  ["dark", block(":root.dark {")],
]);

const kindColours = [...badgeSource.matchAll(/color: "([a-z-]+)"/g)].map((m) => m[1]);

test("KindBadge names the colours this test covers", () => {
  assert.ok(kindColours.length >= 15, `found ${kindColours.length} kind entries`);
  assert.ok(new Set(kindColours).size >= 8);
  assert.match(badgeSource, /--color-badge-\$\{/);
  assert.doesNotMatch(badgeSource, /text-white/);
});

for (const [theme, tokens] of themes) {
  test(`every KindBadge colour has 4.5:1 with its text in the ${theme} theme`, () => {
    const text = tokens.get("--color-on-accent");
    assert.ok(text, `${theme} defines --color-on-accent`);
    for (const colour of new Set(kindColours)) {
      const background = tokens.get(`--color-badge-${colour}`);
      assert.ok(background, `${theme} defines --color-badge-${colour}`);
      const value = ratio(text, background);
      assert.ok(value >= 4.5, `${theme} ${colour}: ${value.toFixed(2)}:1 is below 4.5:1`);
    }
  });

  test(`accent buttons have 4.5:1 text in the ${theme} theme`, () => {
    const text = tokens.get("--color-on-accent");
    const accent = tokens.get("--color-graph-selection");
    assert.ok(text && accent);
    const value = ratio(text, accent);
    assert.ok(value >= 4.5, `${theme} accent button: ${value.toFixed(2)}:1`);
  });
}
