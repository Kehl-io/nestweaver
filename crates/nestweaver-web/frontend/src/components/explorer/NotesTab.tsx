import { useEffect, useMemo, useRef, useState } from "react";
import { api } from "../../api/client";
import type { Note, Tag, Vault } from "../../api/types";
import { useStore } from "../../stores";
import { rememberTags } from "../../hooks/tagCatalog";
import { Collapsible } from "../shared/Collapsible";

const KIND_BADGE: Record<
  string,
  { label: string; className: string }
> = {
  General: {
    label: "General",
    className: "bg-gray-200 text-gray-700 dark:bg-gray-700 dark:text-gray-300",
  },
  PRD: {
    label: "PRD",
    className: "bg-blue-100 text-blue-700 dark:bg-blue-900 dark:text-blue-300",
  },
  Design: {
    label: "Design",
    className:
      "bg-purple-100 text-purple-700 dark:bg-purple-900 dark:text-purple-300",
  },
  Meeting: {
    label: "Meeting",
    className:
      "bg-green-100 text-green-700 dark:bg-green-900 dark:text-green-300",
  },
  Journal: {
    label: "Journal",
    className:
      "bg-amber-100 text-amber-700 dark:bg-amber-900 dark:text-amber-300",
  },
};

function KindBadge({ kind }: { kind: string }) {
  const badge = KIND_BADGE[kind] ?? {
    label: kind,
    className:
      "bg-gray-100 text-gray-600 dark:bg-gray-800 dark:text-gray-400",
  };
  return (
    <span
      className={`shrink-0 rounded px-1.5 py-0.5 text-[10px] font-medium leading-none ${badge.className}`}
    >
      {badge.label}
    </span>
  );
}

/** A template note, hidden from the explorer (and disclosed as hidden). */
function isTemplate(n: Note): boolean {
  return n.title.includes("{{") || n.file_path.includes("_templates/");
}

/** Loaded notes for one vault plus its true size (nw-648). */
interface VaultNotes {
  notes: Note[];
  /** Scanned page extent, retained across refresh even when rows are deleted. */
  pagesLoaded: number;
  /** The vault's real note count: vault inventory first, page header second. */
  total: number;
  /** The server has no notes after the last loaded page. */
  exhausted: boolean;
  /**
   * Server-issued cursor for the next page (`X-Next-After`). Not the last
   * loaded uid: the server drops corrupt rows, so a short page is not the end.
   */
  nextAfter: string | null;
  loadingMore: boolean;
  error: string | null;
}

function errorMessage(e: unknown, fallback: string): string {
  return e instanceof Error && e.message ? e.message : fallback;
}

export function NotesTab() {
  const graphEpoch = useStore((s) => s.graphEpoch);
  const workspaceId = useStore((s) => s.activeWorkspaceId);
  const catalogSeq = useRef(0);
  const loadedWorkspace = useRef<string | null>(null);
  const errorWorkspace = useRef<string | null>(null);
  const loadedPages = useRef<Record<string, VaultNotes>>({});
  const exploreNode = useStore((s) => s.exploreNode);
  const selectNode = useStore((s) => s.selectNode);

  const [vaults, setVaults] = useState<Vault[]>([]);
  const [byVault, setByVault] = useState<Record<string, VaultNotes>>({});
  const [tags, setTags] = useState<Tag[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [filter, setFilter] = useState("");
  // Where focus goes once a vault's "Load more" button disappears.
  const [focusAfterLoad, setFocusAfterLoad] = useState<{
    vaultUid: string;
    noteUid: string | null;
  } | null>(null);
  const listRef = useRef<HTMLDivElement>(null);

  // nw-648: one unfiltered 1000-row page held only the first vault, so the
  // explorer showed "BRAIN 991" while the brain had two vaults and ~1918
  // notes. Every vault is now listed from the inventory with its TRUE count,
  // each loads its own first page through the vault filter, and one vault's
  // failure is shown on that vault instead of blanking the tab.
  useEffect(() => {
    const sequence = ++catalogSeq.current;
    let cancelled = false;
    const current = () => !cancelled && sequence === catalogSeq.current && useStore.getState().graphEpoch === graphEpoch && useStore.getState().activeWorkspaceId === workspaceId;
    const previous = loadedWorkspace.current === workspaceId ? loadedPages.current : {};
    setLoading(true);
    setError(null);
    Promise.all([api.brainVaults(), api.brainTags()])
      .then(async ([v, t]) => {
        // A tag opened from this list needs no second catalog read for its name.
        rememberTags(t);
        const pages = await Promise.allSettled(
          v.map(async (vault) => {
            const target = Math.max(1, previous[vault.uid]?.pagesLoaded ?? 1);
            let page = await api.brainNotesPage(vault.uid);
            const notes = [...page.notes];
            let pagesLoaded = 1;
            const cursors = new Set<string>();
            while (current() && pagesLoaded < target && page.nextAfter !== null) {
              if (cursors.has(page.nextAfter)) throw new Error("Notes cursor did not advance");
              cursors.add(page.nextAfter);
              page = await api.brainNotesPage(vault.uid, page.nextAfter);
              notes.push(...page.notes);
              pagesLoaded += 1;
            }
            return { ...page, notes, pagesLoaded };
          }),
        );
        if (!current()) return;
        const loaded: Record<string, VaultNotes> = {};
        v.forEach((vault, i) => {
          const result = pages[i];
          if (result.status === "fulfilled") {
            const page = result.value;
            loaded[vault.uid] = {
              notes: page.notes,
              pagesLoaded: page.pagesLoaded,
              total: vault.note_count ?? page.total ?? page.notes.length,
              exhausted: page.nextAfter === null,
              nextAfter: page.nextAfter,
              loadingMore: false,
              error: null,
            };
          } else {
            loaded[vault.uid] = {
              notes: previous[vault.uid]?.notes ?? [],
              pagesLoaded: previous[vault.uid]?.pagesLoaded ?? 0,
              total: vault.note_count ?? 0,
              exhausted: previous[vault.uid]?.exhausted ?? false,
              nextAfter: previous[vault.uid]?.nextAfter ?? null,
              loadingMore: false,
              error: errorMessage(result.reason, "Failed to load this vault's notes"),
            };
          }
        });
        loadedWorkspace.current = workspaceId;
        loadedPages.current = loaded;
        setVaults(v);
        setByVault(loaded);
        setTags(t);
      })
      .catch((e) => {
        if (current()) {
          errorWorkspace.current = workspaceId;
          setError(errorMessage(e, "Failed to load notes"));
          // The epoch invalidated outstanding page callbacks. Retain useful
          // rows and cursors, but release their obsolete request busy state.
          setByVault((previous) => current()
            ? Object.fromEntries(Object.entries(previous).map(([uid, entry]) => [uid, { ...entry, loadingMore: false }]))
            : previous);
        }
      })
      .finally(() => {
        if (current()) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [graphEpoch, workspaceId]);

  useEffect(() => { loadedPages.current = byVault; }, [byVault]);

  const loadMore = (vaultUid: string) => {
    const sequence = catalogSeq.current;
    const isCurrent = () => sequence === catalogSeq.current && useStore.getState().graphEpoch === graphEpoch && useStore.getState().activeWorkspaceId === workspaceId;
    const current = byVault[vaultUid];
    if (!current || current.loadingMore || loading) return;
    // No cursor yet (the first page failed) retries the first page.
    const after = current.nextAfter ?? undefined;
    setByVault((prev) => ({
      ...prev,
      [vaultUid]: { ...prev[vaultUid], loadingMore: true, error: null },
    }));
    api
      .brainNotesPage(vaultUid, after)
      .then((page) => {
        if (!isCurrent()) return;
        const exhausted = page.nextAfter === null;
        setByVault((prev) => ({
          ...prev,
          [vaultUid]: {
            ...prev[vaultUid],
            notes: [...prev[vaultUid].notes, ...page.notes],
            pagesLoaded: prev[vaultUid].pagesLoaded + 1,
            exhausted,
            nextAfter: page.nextAfter,
            loadingMore: false,
          },
        }));
        if (exhausted || current.notes.length + page.notes.length >= current.total) {
          // The button is about to vanish: hand focus to the first note this
          // page added (or, failing that, the vault's status line).
          const first = page.notes.find((n) => !isTemplate(n));
          setFocusAfterLoad({ vaultUid, noteUid: first?.uid ?? null });
        }
      })
      .catch((e) => {
        if (!isCurrent()) return;
        setByVault((prev) => ({
          ...prev,
          [vaultUid]: {
            ...prev[vaultUid],
            loadingMore: false,
            error: errorMessage(e, "Failed to load more notes"),
          },
        }));
      });
  };

  useEffect(() => {
    if (!focusAfterLoad || !listRef.current) return;
    const root = listRef.current;
    const byUid = focusAfterLoad.noteUid
      ? root.querySelector<HTMLElement>(`[data-note-uid="${CSS.escape(focusAfterLoad.noteUid)}"]`)
      : null;
    const fallback = root.querySelector<HTMLElement>(
      `[data-vault-status="${CSS.escape(focusAfterLoad.vaultUid)}"]`,
    );
    (byUid ?? fallback)?.focus();
    setFocusAfterLoad(null);
  }, [focusAfterLoad, byVault]);

  const lc = filter.toLowerCase();
  const notesByVault = useMemo(() => {
    const map = new Map<string, Note[]>();
    for (const [vaultUid, entry] of Object.entries(byVault)) {
      map.set(
        vaultUid,
        entry.notes.filter(
          (n) => !isTemplate(n) && (!lc || n.title.toLowerCase().includes(lc)),
        ),
      );
    }
    return map;
  }, [byVault, lc]);

  const tagsByVault = useMemo(() => {
    const map = new Map<string, Tag[]>();
    for (const t of tags) {
      if (!map.has(t.vault_uid)) map.set(t.vault_uid, []);
      map.get(t.vault_uid)!.push(t);
    }
    return map;
  }, [tags]);

  const totalNotes = Object.values(byVault).reduce((sum, v) => sum + v.total, 0);
  const anyVaultError = Object.values(byVault).some((v) => v.error);

  if (loadedWorkspace.current !== workspaceId && !(error && errorWorkspace.current === workspaceId)) {
    return (
      <div className="flex h-full items-center justify-center text-sm text-[var(--color-text-muted)]">
        Loading...
      </div>
    );
  }

  if (error && errorWorkspace.current === workspaceId && loadedWorkspace.current !== workspaceId) {
    return (
      <div className="flex h-full items-center justify-center p-4 text-sm text-red-500">
        {error}
      </div>
    );
  }

  if (vaults.length === 0 || (totalNotes === 0 && !anyVaultError)) {
    return (
      <div className="flex h-full items-center justify-center p-4 text-sm text-[var(--color-text-muted)]">
        No notes indexed yet.
      </div>
    );
  }

  return (
    <div className="flex h-full flex-col overflow-hidden">
      {error && errorWorkspace.current === workspaceId && <div role="alert" className="p-2 text-xs text-red-500">{error}</div>}
      {/* Search input */}
      <div className="border-b border-[var(--color-border)] p-2">
        <input
          type="text"
          placeholder="Filter notes..."
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
          className="w-full rounded border border-[var(--color-border)] bg-[var(--color-surface-alt)] px-2 py-1 text-xs text-[var(--color-text)] placeholder:text-[var(--color-text-muted)] focus:outline-none focus:ring-1 focus:ring-blue-500"
        />
      </div>

      <div ref={listRef} className="flex-1 overflow-y-auto">
        {/* Notes grouped by vault */}
        {vaults.map((vault) => {
          const vaultNotes = notesByVault.get(vault.uid) ?? [];
          const entry = byVault[vault.uid];
          const loaded = entry?.notes.length ?? 0;
          const total = entry?.total ?? loaded;
          const templatesHidden = entry?.notes.filter(isTemplate).length ?? 0;
          // nw-648 review: a failed page keeps the button (as "Retry"), even
          // when it was the FIRST page — hiding it left the rest of the vault
          // unreachable until a reload. loadMore resumes from the last cursor.
          const canLoadMore =
            !!entry && !entry.exhausted && (!!entry.error || loaded < total);
          const unlisted = Math.max(0, total - loaded);
          const statusParts: string[] = [];
          if (unlisted > 0) statusParts.push(`Showing ${loaded} of ${total} notes.`);
          if (templatesHidden > 0) {
            statusParts.push(
              `${templatesHidden} template${templatesHidden === 1 ? "" : "s"} hidden.`,
            );
          }
          // While a title filter is active the chip reads "matches / total",
          // so a narrowed list is never mistaken for the vault's size.
          const count = lc ? `${vaultNotes.length} / ${total}` : total;
          return (
            <Collapsible
              key={vault.uid}
              title={vault.name}
              count={count}
              defaultOpen
            >
              <div className="pb-1" data-testid={`notes-vault-${vault.name}`}>
                {vaultNotes.length === 0 ? (
                  <div className="px-4 py-1 text-[10px] text-[var(--color-text-muted)]">
                    No matching notes.
                  </div>
                ) : (
                  <ul>
                    {vaultNotes.map((note) => {
                      const folder = note.file_path?.split("/").slice(-2, -1)[0] ?? "";
                      return (
                      <li key={note.uid}>
                        <button
                          type="button"
                          data-note-uid={note.uid}
                          // Title and folder are separate in the name; the
                          // visible spans alone would read "Open TasksTasks".
                          aria-label={
                            folder
                              ? `${note.title}, in folder ${folder}, ${note.note_kind}${
                                  note.word_count > 0 ? `, ${note.word_count}w` : ""
                                }`
                              : undefined
                          }
                          onClick={() => {
                            exploreNode(note.uid, "note");
                          }}
                          className="flex w-full items-center gap-1.5 border-b border-[var(--color-border)] px-4 py-1.5 text-left hover:bg-[var(--color-surface-alt)]"
                        >
                          <span className="min-w-0 flex-1 truncate text-xs text-[var(--color-text)]">
                            {note.title}
                            {folder && (
                              <span className="ml-1 text-[10px] text-[var(--color-text-muted)]">
                                <span className="sr-only">, in folder </span>
                                {folder}
                              </span>
                            )}
                          </span>
                          <KindBadge kind={note.note_kind} />
                          {note.word_count > 0 && (
                            <span className="shrink-0 text-[10px] text-[var(--color-text-muted)]">
                              {note.word_count}w
                            </span>
                          )}
                        </button>
                      </li>
                      );
                    })}
                  </ul>
                )}
                <div
                  className={`flex items-center gap-2 text-[10px] text-[var(--color-text-muted)] ${
                    statusParts.length > 0 || canLoadMore ? "px-4 py-1" : ""
                  }`}
                  data-vault-status={vault.uid}
                  tabIndex={-1}
                >
                  {/* Only the status text is live: wrapping the button made
                      every "Loading..." / "Load more" flip an announcement. */}
                  <span data-testid="notes-vault-status" aria-live="polite">
                    {statusParts.join(" ")}
                  </span>
                  {canLoadMore && (
                    <button
                      type="button"
                      onClick={() => loadMore(vault.uid)}
                      aria-busy={loading || entry.loadingMore}
                      aria-disabled={loading || entry.loadingMore}
                      className="text-[var(--color-graph-selection)] hover:underline aria-disabled:opacity-50"
                    >
                      {entry.loadingMore ? "Loading..." : entry.error ? "Retry" : "Load more"}
                    </button>
                  )}
                </div>
                {entry?.error && (
                  <div
                    role="alert"
                    className="px-4 py-1 text-[10px] text-red-500"
                    data-testid="notes-vault-error"
                  >
                    {entry.error}
                  </div>
                )}
              </div>
            </Collapsible>
          );
        })}

        {/* Tags section — collapsed by default */}
        <Collapsible title="Tags" count={tags.length} defaultOpen={false}>
          <div className="pb-1">
            {vaults.map((vault) => {
              const vaultTags = tagsByVault.get(vault.uid) ?? [];
              if (vaultTags.length === 0) return null;
              return (
                <div key={vault.uid}>
                  <div className="px-4 py-0.5 text-[10px] font-semibold uppercase tracking-wide text-[var(--color-text-muted)]">
                    {vault.name}
                  </div>
                  <ul>
                    {vaultTags.map((tag) => (
                      <li key={tag.uid}>
                        <button
                          type="button"
                          onClick={() => selectNode(tag.uid, "tag")}
                          className="flex w-full items-center gap-1.5 px-5 py-1 text-left text-xs text-[var(--color-text)] hover:bg-[var(--color-surface-alt)]"
                        >
                          <span className="text-[var(--color-tag)]">#</span>
                          <span className="truncate">{tag.name}</span>
                        </button>
                      </li>
                    ))}
                  </ul>
                </div>
              );
            })}
          </div>
        </Collapsible>
      </div>
    </div>
  );
}
