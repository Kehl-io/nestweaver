export const SYMBOL_KINDS = new Set([
  "symbol",
  "Function",
  "Class",
  "Method",
  "Interface",
  "Trait",
  "Enum",
  "Module",
  "Extension",
  "Constant",
  "Property",
  "TypeAlias",
  "Variable",
]);

export function isSymbolKind(kind?: string | null): boolean {
  return kind != null && SYMBOL_KINDS.has(kind);
}

export function isNoteSelection(
  uid?: string | null,
  kind?: string | null,
): boolean {
  return Boolean(uid?.startsWith("note:") || kind === "note" || kind === "Note");
}

export function isTagSelection(
  uid?: string | null,
  kind?: string | null,
): boolean {
  return Boolean(uid?.startsWith("tag:") || kind === "tag" || kind === "Tag");
}

export function isFileSelection(
  uid?: string | null,
  kind?: string | null,
): boolean {
  if (!uid || isNoteSelection(uid, kind)) return false;
  if (
    uid.startsWith("sym:") ||
    uid.startsWith("repo:") ||
    uid.startsWith("svc:") ||
    uid.startsWith("tag:")
  ) {
    return false;
  }
  if (kind?.toLowerCase() === "file") return true;
  return uid.includes("/") || /\.[A-Za-z0-9]+$/.test(uid);
}

/** A heading or section row: it belongs to a note and has no detail of its own. */
export function isNoteChildSelection(
  uid?: string | null,
  kind?: string | null,
): boolean {
  const lowered = kind?.toLowerCase();
  return Boolean(
    uid?.startsWith("head:") ||
      uid?.startsWith("sec:") ||
      lowered === "heading" ||
      lowered === "section",
  );
}

/**
 * The owning note of a `head:{note_uid}:{slug_hash}:{line}` or
 * `sec:{note_uid}:{start_line}:{hash}` uid. The note uid has colons of its own,
 * so the last two components come off the right (mirrors `note_uid_of_heading`
 * in nestweaver-schema).
 */
export function noteUidOfNoteChild(uid: string): string | null {
  if (!uid.startsWith("head:") && !uid.startsWith("sec:")) return null;
  const rest = uid.slice(uid.indexOf(":") + 1);
  const lineSplit = rest.lastIndexOf(":");
  if (lineSplit <= 0) return null;
  const hashSplit = rest.lastIndexOf(":", lineSplit - 1);
  if (hashSplit <= 0) return null;
  const noteUid = rest.slice(0, hashSplit);
  return noteUid.startsWith("note:") ? noteUid : null;
}

export interface SelectionTarget {
  uid: string;
  kind: string;
}

/** Deep links name a heading or section by uid; open its note instead (nw-f5v6). */
export function resolveNoteChildSelection(
  uid: string,
  kind?: string | null,
): { uid: string; kind: string | null } {
  if (isNoteChildSelection(uid, kind)) {
    const noteUid = noteUidOfNoteChild(uid);
    if (noteUid) return { uid: noteUid, kind: "note" };
  }
  return { uid, kind: kind ?? null };
}

/**
 * The selection a search result opens. Headings and sections have no detail
 * view, so they open their owning note (`note_uid`, carried by the server);
 * everything else, and a heading without `note_uid`, opens itself.
 */
export function searchHitTarget(hit: {
  uid: string;
  kind: string;
  note_uid?: string | null;
}): SelectionTarget {
  const noteUid = hit.note_uid?.trim();
  if (noteUid && isNoteChildSelection(hit.uid, hit.kind)) {
    return { uid: noteUid, kind: "note" };
  }
  return { uid: hit.uid, kind: hit.kind };
}
