import assert from "node:assert/strict";
import test from "node:test";
import {
  isNoteChildSelection,
  noteUidOfNoteChild,
  resolveNoteChildSelection,
  searchHitTarget,
} from "./kinds.ts";

const NOTE = "note:vlt:default:0f6f5dc386e9:8e9014429591";
const HEADING = `head:${NOTE}:8e0e6a32c62a:4`;
const SECTION = `sec:${NOTE}:6:1a2b3c4d5e6f`;

test("a heading hit opens its owning note (nw-f5v6)", () => {
  assert.deepEqual(
    searchHitTarget({ uid: HEADING, kind: "heading", note_uid: NOTE }),
    { uid: NOTE, kind: "note" },
  );
  assert.deepEqual(
    searchHitTarget({ uid: SECTION, kind: "section", note_uid: NOTE }),
    { uid: NOTE, kind: "note" },
  );
});

test("a note hit opens itself and a missing note_uid falls back to the hit uid", () => {
  assert.deepEqual(
    searchHitTarget({ uid: NOTE, kind: "Note", note_uid: NOTE }),
    { uid: NOTE, kind: "Note" },
  );
  assert.deepEqual(searchHitTarget({ uid: NOTE, kind: "Note" }), { uid: NOTE, kind: "Note" });
  assert.deepEqual(
    searchHitTarget({ uid: HEADING, kind: "heading", note_uid: "" }),
    { uid: HEADING, kind: "heading" },
  );
  assert.deepEqual(
    searchHitTarget({ uid: "tag:vlt:x:topic", kind: "tag", note_uid: "" }),
    { uid: "tag:vlt:x:topic", kind: "tag" },
  );
});

test("heading and section uids resolve to the note they belong to", () => {
  assert.equal(noteUidOfNoteChild(HEADING), NOTE);
  assert.equal(noteUidOfNoteChild(SECTION), NOTE);
  assert.equal(noteUidOfNoteChild(NOTE), null);
  assert.equal(noteUidOfNoteChild("head:broken"), null);
  assert.deepEqual(resolveNoteChildSelection(HEADING, "heading"), { uid: NOTE, kind: "note" });
  assert.deepEqual(resolveNoteChildSelection(SECTION, null), { uid: NOTE, kind: "note" });
  assert.deepEqual(resolveNoteChildSelection("sym:a:b:c:1", "Function"), {
    uid: "sym:a:b:c:1",
    kind: "Function",
  });
  assert.equal(isNoteChildSelection(HEADING, null), true);
  assert.equal(isNoteChildSelection(NOTE, "Note"), false);
});
