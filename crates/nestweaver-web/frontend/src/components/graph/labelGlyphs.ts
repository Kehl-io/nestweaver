import { LABEL_GLYPH_RANGES } from "./labelGlyphTable.ts";

// nw-538: canvas labels use the bundled Inter font only. When troika meets a
// code point the font lacks it asks a CDN resolver for a fallback font; the
// UI's CSP blocks that request and the label then never typesets. So any code
// point outside the font is swapped for a placeholder before troika sees it.
export const LABEL_PLACEHOLDER = "?";

export function isLabelGlyphCovered(codePoint: number): boolean {
  let lo = 0;
  let hi = LABEL_GLYPH_RANGES.length - 1;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    const [start, end] = LABEL_GLYPH_RANGES[mid];
    if (codePoint < start) hi = mid - 1;
    else if (codePoint > end) lo = mid + 1;
    else return true;
  }
  return false;
}

/** Replaces each code point the label font lacks with one placeholder. */
export function substituteUncoveredGlyphs(text: string): string {
  let out = "";
  for (const ch of text) {
    // Iterating a string yields whole code points, so a surrogate pair is one
    // step and becomes a single placeholder.
    out += isLabelGlyphCovered(ch.codePointAt(0)!) ? ch : LABEL_PLACEHOLDER;
  }
  return out;
}
