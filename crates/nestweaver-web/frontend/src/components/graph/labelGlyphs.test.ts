import assert from "node:assert/strict";
import test from "node:test";
import { substituteUncoveredGlyphs } from "./labelGlyphs.ts";
import { LABEL_GLYPH_RANGES } from "./labelGlyphTable.ts";

test("ASCII is kept", () => {
  assert.equal(substituteUncoveredGlyphs("def weird_name():"), "def weird_name():");
});

test("Latin-1 is kept", () => {
  assert.equal(substituteUncoveredGlyphs("weird_é"), "weird_é");
});

test("CJK is replaced, one placeholder per character", () => {
  assert.equal(substituteUncoveredGlyphs("weird_é日本"), "weird_é??");
});

test("an emoji is replaced", () => {
  assert.equal(substituteUncoveredGlyphs("ok\u{2764}x"), "ok?x");
});

test("an astral-plane surrogate pair becomes a single placeholder", () => {
  assert.equal(substituteUncoveredGlyphs("a\u{1F600}b"), "a?b");
  assert.equal(substituteUncoveredGlyphs("\u{1F600}"), "?");
});

test("a lone surrogate is replaced", () => {
  assert.equal(substituteUncoveredGlyphs("a\uD800b"), "a?b");
});

test("the glyph table has no astral code points (truncateLabel slices by code unit)", () => {
  for (const [, end] of LABEL_GLYPH_RANGES) assert.ok(end <= 0xffff, `0x${end.toString(16)} is astral`);
});
