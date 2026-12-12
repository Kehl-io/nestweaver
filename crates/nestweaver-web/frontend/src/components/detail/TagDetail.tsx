import { useEffect, useRef } from "react";
import { useNodePreview } from "../../hooks/useNodePreview";
import { useTagNotes } from "../../hooks/useTagNotes";
import { useStore } from "../../stores";

/** A notes-vault tag: its name and the notes carrying it (nw-968, nw-988). */
export function TagDetail({ uid, kind }: { uid: string; kind: string | null }) {
  const selectNode = useStore((s) => s.selectNode);
  // The name comes from the tag catalog; the notes come from their own read.
  // A failing list therefore keeps the heading (and the breadcrumb).
  const preview = useNodePreview(uid, kind);
  const list = useTagNotes(uid);
  const tag = preview.data?.type === "tag" ? preview.data.tag : null;
  const notFound = preview.notFound || list.notFound;
  const total = list.total ?? list.notes.length;
  const statusRef = useRef<HTMLParagraphElement>(null);
  const focusAfterMore = useRef(false);
  // Defence against a server that still sends a cursor at the total.
  const showLoadMore =
    list.nextAfter !== null && (list.total === null || list.notes.length < list.total);
  // When the page that ends the list arrives, the focused "Load more" button
  // unmounts; move focus to the status line instead of dropping it to <body>.
  useEffect(() => {
    if (!focusAfterMore.current || list.loadingMore) return;
    focusAfterMore.current = false;
    if (showLoadMore || list.error) return;
    // The control that started the fetch has unmounted, so focus is on <body>.
    // If the user moved elsewhere meanwhile, leave focus alone.
    const active = document.activeElement;
    if (active === null || active === document.body) statusRef.current?.focus();
  }, [list.loadingMore, list.error, showLoadMore]);
  const retryAll = () => {
    if (!tag && preview.error && !preview.notFound) preview.retry();
    // A failed later page: its Retry button unmounts, so restore focus after.
    if (list.notes.length > 0) focusAfterMore.current = true;
    list.retry();
  };
  const status =
    list.notes.length < total
      ? `Showing ${list.notes.length} of ${total} notes.`
      : `${total} note${total === 1 ? "" : "s"}.`;
  return (
    <div className="space-y-2 p-4">
      <p className="text-[10px] font-medium uppercase tracking-wide text-[var(--color-text-muted)]">
        Tag
      </p>
      {tag ? (
        <h2 className="break-words text-sm font-semibold text-[var(--color-text)]">{tag.name}</h2>
      ) : (
        <p className="text-xs text-[var(--color-text-muted)]">
          {notFound ? "Tag not found." : preview.loading ? "Loading tag..." : preview.error}
        </p>
      )}
      {!tag && !notFound && !preview.loading && preview.error && !list.error ? (
        <button
          type="button"
          onClick={preview.retry}
          className="text-xs text-[var(--color-graph-selection)] hover:underline"
        >
          Retry tag name
        </button>
      ) : null}
      {notFound ? null : (
        <>
          {list.loading ? (
            <p role="status" className="text-xs text-[var(--color-text-muted)]">
              Loading notes...
            </p>
          ) : null}
          {list.notes.length > 0 ? (
            <ul aria-label="Tagged notes">
              {list.notes.map((note) => (
                <li key={note.uid}>
                  <button
                    type="button"
                    onClick={() => selectNode(note.uid, "note")}
                    className="w-full truncate rounded px-2 py-1 text-left text-xs text-[var(--color-text)] hover:bg-[var(--color-surface-alt)]"
                  >
                    {note.title}
                  </button>
                </li>
              ))}
            </ul>
          ) : !list.loading && !list.error ? (
            <p className="text-xs text-[var(--color-text-muted)]">No tagged notes.</p>
          ) : null}
          {!list.loading && list.notes.length > 0 ? (
            <p
              className="text-xs text-[var(--color-text-muted)]"
              data-testid="tag-notes-status"
              ref={statusRef}
              tabIndex={-1}
              aria-live="polite"
            >
              {status}
            </p>
          ) : null}
          {list.error ? (
            <div role="alert" className="space-y-1 text-xs text-red-500" data-testid="tag-notes-error">
              <p>
                {list.notes.length > 0
                  ? "More notes could not be loaded."
                  : "The notes for this tag could not be loaded."}
              </p>
              <p className="break-words text-[var(--color-text-muted)]">{list.error}</p>
              <button
                type="button"
                onClick={retryAll}
                className="text-[var(--color-graph-selection)] hover:underline"
              >
                Retry
              </button>
            </div>
          ) : showLoadMore ? (
            <button
              type="button"
              onClick={() => {
                focusAfterMore.current = true;
                list.loadMore();
              }}
              aria-busy={list.loadingMore}
              aria-disabled={list.loadingMore}
              className="text-xs text-[var(--color-graph-selection)] hover:underline aria-disabled:opacity-50"
            >
              {list.loadingMore ? "Loading..." : "Load more"}
            </button>
          ) : null}
        </>
      )}
      <p className="break-all font-mono text-[10px] text-[var(--color-text-muted)]" title="Node UID">
        {uid}
      </p>
    </div>
  );
}
