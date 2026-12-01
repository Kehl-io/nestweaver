import { useNodePreview } from "../../hooks/useNodePreview";
import { useStore } from "../../stores";

/** A notes-vault tag: its name and the notes carrying it (nw-968). */
export function TagDetail({ uid, kind }: { uid: string; kind: string | null }) {
  const selectNode = useStore((s) => s.selectNode);
  const { data, loading, error, notFound } = useNodePreview(uid, kind);
  const tag = data?.type === "tag" ? data : null;
  return (
    <div className="space-y-2 p-4">
      <p className="text-[10px] font-medium uppercase tracking-wide text-[var(--color-text-muted)]">
        Tag
      </p>
      {tag ? (
        <>
          <h2 className="break-words text-sm font-semibold text-[var(--color-text)]">
            {tag.tag.name}
          </h2>
          {tag.notes.length === 0 ? (
            <p className="text-xs text-[var(--color-text-muted)]">No tagged notes.</p>
          ) : (
            <ul aria-label="Tagged notes">
              {tag.notes.map((note) => (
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
          )}
          {tag.incomplete ? (
            <p className="text-xs text-[var(--color-text-muted)]" data-testid="tag-notes-incomplete">
              Tagged notes beyond the context limit are not shown.
            </p>
          ) : null}
        </>
      ) : (
        <p className="text-xs text-[var(--color-text-muted)]">
          {loading ? "Loading tag..." : notFound ? "Tag not found." : error}
        </p>
      )}
      <p className="break-all font-mono text-[10px] text-[var(--color-text-muted)]" title="Node UID">
        {uid}
      </p>
    </div>
  );
}
