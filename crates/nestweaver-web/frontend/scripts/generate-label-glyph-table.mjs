// Generates src/components/graph/labelGlyphTable.ts from the cmap of the
// bundled graph-label font (public/fonts/inter-500.ttf). nw-538.
//
// Usage (from the frontend directory):
//   node scripts/generate-label-glyph-table.mjs          # rewrite the table
//   node scripts/generate-label-glyph-table.mjs --check  # exit 1 if it is stale
//
// The output lists the Unicode code points the font covers as inclusive
// [start, end] ranges. It depends only on the font bytes, so re-running on
// an unchanged font produces a byte-identical file. No dependencies.
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const fontPath = resolve(here, "../public/fonts/inter-500.ttf");
const outPath = resolve(here, "../src/components/graph/labelGlyphTable.ts");

const buf = readFileSync(fontPath);
const view = new DataView(buf.buffer, buf.byteOffset, buf.byteLength);

function findTable(tag) {
  const numTables = view.getUint16(4);
  for (let i = 0; i < numTables; i++) {
    const rec = 12 + i * 16;
    const name = String.fromCharCode(...buf.subarray(rec, rec + 4));
    if (name === tag) return view.getUint32(rec + 8);
  }
  throw new Error(`font has no ${tag} table`);
}

const cmap = findTable("cmap");
const subtableCount = view.getUint16(cmap + 2);

// Parse every cmap subtable the way troika's bundled Typr does
// (troika-three-text libs/typr.factory.js: `cmap.parse`, `parse0`, `parse4`,
// `parse12`), keyed "p<platform>e<encoding>" like Typr. Subtables that share
// an offset are parsed once.
const parsedByOffset = new Map();
const keyed = new Map();
for (let i = 0; i < subtableCount; i++) {
  const rec = cmap + 4 + i * 8;
  const key = `p${view.getUint16(rec)}e${view.getUint16(rec + 2)}`;
  const off = cmap + view.getUint32(rec + 4);
  if (keyed.has(key)) throw new Error(`multiple cmap tables for ${key} (Typr throws too)`);
  if (!parsedByOffset.has(off)) parsedByOffset.set(off, parseSubtable(off));
  keyed.set(key, parsedByOffset.get(off));
}

function parseSubtable(off) {
  const format = view.getUint16(off);
  if (format === 0) {
    const length = view.getUint16(off + 2);
    const map = [];
    for (let i = 0; i < length - 6; i++) map.push(view.getUint8(off + 6 + i));
    return { format, map };
  }
  if (format === 4) {
    const length = view.getUint16(off + 2);
    const segs = view.getUint16(off + 6) / 2;
    let p = off + 14;
    const endCount = [];
    for (let i = 0; i < segs; i++, p += 2) endCount.push(view.getUint16(p));
    p += 2; // reservedPad
    const startCount = [];
    for (let i = 0; i < segs; i++, p += 2) startCount.push(view.getUint16(p));
    const idDelta = [];
    for (let i = 0; i < segs; i++, p += 2) idDelta.push(view.getInt16(p));
    const idRangeOffset = [];
    for (let i = 0; i < segs; i++, p += 2) idRangeOffset.push(view.getUint16(p));
    const glyphIdArray = [];
    for (; p < off + length; p += 2) glyphIdArray.push(view.getUint16(p));
    return { format, endCount, startCount, idDelta, idRangeOffset, glyphIdArray };
  }
  if (format === 12) {
    const n = view.getUint32(off + 12);
    const groups = [];
    for (let g = 0; g < n; g++) {
      const r = off + 16 + g * 12;
      groups.push([view.getUint32(r), view.getUint32(r + 4), view.getUint32(r + 8)]);
    }
    return { format, groups };
  }
  throw new Error(`unsupported cmap format ${format}; troika's codeToGlyph would throw`);
}

// Mirrors Typr's `U.codeToGlyph` (troika-three-text 0.52.4,
// libs/typr.factory.js). In particular: format 4 returns
// `glyphIdArray[...] & 0xFFFF` WITHOUT adding idDelta when idRangeOffset is
// non-zero (the OpenType spec adds it; Typr does not), and the first segment
// whose endCount >= code point decides.
function codeToGlyph(t, cp) {
  if (t.format === 0) return cp >= t.map.length ? 0 : t.map[cp];
  if (t.format === 4) {
    let s = -1;
    for (let i = 0; i < t.endCount.length; i++) {
      if (cp <= t.endCount[i]) {
        s = i;
        break;
      }
    }
    if (s === -1 || t.startCount[s] > cp) return 0;
    const v =
      t.idRangeOffset[s] !== 0
        ? t.glyphIdArray[cp - t.startCount[s] + (t.idRangeOffset[s] >> 1) - (t.idRangeOffset.length - s)]
        : cp + t.idDelta[s];
    return (v ?? 0) & 0xffff;
  }
  if (cp > t.groups[t.groups.length - 1][1]) return 0;
  for (const g of t.groups) if (g[0] <= cp && cp <= g[1]) return g[2] + (cp - g[0]);
  return 0;
}

function coveredSet(t) {
  const out = new Set();
  const consider = (cp) => {
    if (codeToGlyph(t, cp) !== 0) out.add(cp);
  };
  if (t.format === 0) for (let cp = 0; cp < t.map.length; cp++) consider(cp);
  else if (t.format === 4) {
    for (let s = 0; s < t.endCount.length; s++)
      for (let cp = t.startCount[s]; cp <= t.endCount[s]; cp++) consider(cp);
  } else for (const [a, b] of t.groups) for (let cp = a; cp <= b; cp++) consider(cp);
  return out;
}

// Troika's choice: Typr `U.codeToGlyph` priority p0e4, p3e1, p1e0, p0e3.
const chosenKey = ["p0e4", "p3e1", "p1e0", "p0e3"].find((k) => keyed.has(k));
if (!chosenKey) throw new Error("no cmap subtable troika would read (p0e4, p3e1, p1e0, p0e3)");
const covered = coveredSet(keyed.get(chosenKey));

// Any other Unicode subtable that disagrees means this table is only right for
// as long as troika keeps choosing `chosenKey`. Fail loudly instead.
for (const [key, t] of keyed) {
  if (!/^p0e|^p3e(1|10)$/.test(key) || t === keyed.get(chosenKey)) continue;
  const other = coveredSet(t);
  const same = other.size === covered.size && [...other].every((cp) => covered.has(cp));
  if (!same) throw new Error(`cmap ${key} disagrees with ${chosenKey}, which troika reads`);
}

if (covered.size === 0) throw new Error("no Unicode cmap subtable read");

const sorted = [...covered].sort((a, b) => a - b);
const ranges = [];
for (const cp of sorted) {
  const last = ranges[ranges.length - 1];
  if (last && cp === last[1] + 1) last[1] = cp;
  else ranges.push([cp, cp]);
}

const hex = (n) => "0x" + n.toString(16).toUpperCase().padStart(4, "0");
const lines = ranges.map(([a, b]) => `  [${hex(a)}, ${hex(b)}],`);
const out = `// GENERATED by scripts/generate-label-glyph-table.mjs from the cmap of
// public/fonts/inter-500.ttf. Do not edit by hand; re-run the script when the
// font changes. Inclusive [start, end] code point ranges, sorted. (nw-538)
export const LABEL_GLYPH_RANGES: ReadonlyArray<readonly [number, number]> = [
${lines.join("\n")}
];
`;
if (process.argv.includes("--check")) {
  const current = existsSync(outPath) ? readFileSync(outPath, "utf8") : null;
  if (current !== out) {
    console.error(
      "labelGlyphTable.ts does not match public/fonts/inter-500.ttf; run: node scripts/generate-label-glyph-table.mjs",
    );
    process.exit(1);
  }
  console.log(`labelGlyphTable.ts is up to date (${sorted.length} code points)`);
  process.exit(0);
}
writeFileSync(outPath, out);
console.log(`${sorted.length} code points in ${ranges.length} ranges -> ${outPath}`);
