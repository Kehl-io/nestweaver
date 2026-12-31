import { useEffect, useRef, useState } from "react";
import { useHotkeys } from "react-hotkeys-hook";
import { api } from "../api/client";
import { READ_ONLY_PERSPECTIVE_MESSAGE } from "../api/capabilities";
import { ApiError } from "../api/errors";
import type { Perspective } from "../api/types";
import { useReadOnlyReplica } from "../hooks/useCapabilities";
import { useStore } from "../stores";

export function PerspectiveSelector() {
  const [open, setOpen] = useState(false);
  const [saving, setSaving] = useState(false);
  const [newName, setNewName] = useState("");
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
  const [deletingId, setDeletingId] = useState<string | null>(null);
  const deleteTrigger = useRef<HTMLButtonElement>(null);
  const containerRef = useRef<HTMLDivElement>(null);
  const toggleRef = useRef<HTMLButtonElement>(null);
  // Where focus lands once a deleted row has left the DOM: a perspective id
  // (its restore button) or null (the Perspectives toggle).
  const [focusAfterDelete, setFocusAfterDelete] = useState<{ id: string | null } | null>(null);
  // nw-1013: a read-only snapshot replica refuses every perspective write,
  // so its Save and Delete controls are disabled and say why.
  const readOnly = useReadOnlyReplica();

  const perspectives = useStore((s) => s.perspectives);
  const activePerspectiveId = useStore((s) => s.activePerspectiveId);
  const setPerspectives = useStore((s) => s.setPerspectives);
  const setActivePerspectiveId = useStore((s) => s.setActivePerspectiveId);

  const graphMode = useStore((s) => s.graphMode);
  const seeds = useStore((s) => s.seeds);
  const scopeFilter = useStore((s) => s.scopeFilter);
  const communityOverlay = useStore((s) => s.communityOverlay);
  const tagsVisible = useStore((s) => s.tagsVisible);
  const minimapVisible = useStore((s) => s.minimapVisible);

  const setGraphMode = useStore((s) => s.setGraphMode);
  const setSeeds = useStore((s) => s.setSeeds);
  const setScopeFilter = useStore((s) => s.setScopeFilter);
  const toggleCommunityOverlay = useStore((s) => s.toggleCommunityOverlay);
  const toggleTags = useStore((s) => s.toggleTags);
  const toggleMinimap = useStore((s) => s.toggleMinimap);

  useEffect(() => {
    api.perspectives().then(setPerspectives).catch((error) => {
      useStore.getState().notify({
        kind: "error",
        title: "Perspectives unavailable",
        message: error instanceof Error ? error.message : "Perspective request failed",
      });
    });
  }, [setPerspectives]);

  useEffect(() => {
    function handleClickOutside(e: MouseEvent) {
      if (
        containerRef.current &&
        !containerRef.current.contains(e.target as Node)
      ) {
        setOpen(false);
        setSaving(false);
        setNewName("");
        setConfirmDeleteId(null);
      }
    }
    document.addEventListener("mousedown", handleClickOutside);
    return () => document.removeEventListener("mousedown", handleClickOutside);
  }, []);

  // Escape closes the popover without falling through to the global
  // escape-deselect hotkey (nw-532): focus commonly rests on a non-form
  // element in here (the toggle button, a perspective row), which the
  // global handler doesn't exclude, so it used to clear the selected node
  // whenever someone pressed Escape to back out of this popover.
  // preventDefault() marks the event so the global handler's
  // ignoreEventWhen skips it — but that only works if this listener runs
  // before the global one, and react-hotkeys-hook only attaches a hotkey's
  // document listener while `enabled` is true. Gating registration itself
  // on `enabled: open` meant this listener didn't exist yet at mount time
  // and only got attached (at the *end* of the browser's listener list,
  // after Escape had already been pressed to open the popover once) the
  // first time the popover opened — so on that very keypress the global
  // handler, registered at mount, still ran unopposed. Stay registered
  // unconditionally (same as TopBar's own Escape handler) and gate the
  // actual close behavior inside the callback instead, so this listener's
  // position in the dispatch order — before the global one, since it
  // mounts as a descendant of it — is fixed from the start.
  useHotkeys("escape", (e) => {
    if (!open) return;
    e.preventDefault();
    if (confirmDeleteId !== null && deletingId === null) {
      cancelDelete();
      return;
    }
    setConfirmDeleteId(null);
    setOpen(false);
    setSaving(false);
    setNewName("");
  });

  // The deleted row's buttons are gone after the list updates, so focus would
  // fall to <body>; hand it to the neighbouring row, else the toggle.
  useEffect(() => {
    if (!focusAfterDelete) return;
    const { id } = focusAfterDelete;
    setFocusAfterDelete(null);
    const target = id
      ? containerRef.current?.querySelector<HTMLElement>(`[data-restore-id="${CSS.escape(id)}"]`)
      : null;
    (target ?? toggleRef.current)?.focus();
  }, [focusAfterDelete]);

  const activePerspective = perspectives.find(
    (p) => p.id === activePerspectiveId,
  );

  function restorePerspective(p: Perspective) {
    const cfg = p.config;

    if (cfg.mode != null) {
      setGraphMode(cfg.mode as typeof graphMode);
    }
    if (Array.isArray(cfg.seeds)) {
      setSeeds(cfg.seeds as string[]);
    }
    if (cfg.scope != null) {
      setScopeFilter(cfg.scope as typeof scopeFilter);
    }
    if (typeof cfg.communityOverlay === "boolean" && cfg.communityOverlay !== communityOverlay) {
      toggleCommunityOverlay();
    }
    if (typeof cfg.tagsVisible === "boolean" && cfg.tagsVisible !== tagsVisible) {
      toggleTags();
    }
    if (typeof cfg.minimapVisible === "boolean" && cfg.minimapVisible !== minimapVisible) {
      toggleMinimap();
    }

    setActivePerspectiveId(p.id);
    setConfirmDeleteId(null);
    setOpen(false);
  }

  function notifyReadOnly(title: string) {
    useStore.getState().notify({
      kind: "warning",
      title,
      message: READ_ONLY_PERSPECTIVE_MESSAGE,
    });
  }

  function cancelDelete() {
    setConfirmDeleteId(null);
    deleteTrigger.current?.focus();
  }

  async function deletePerspective(id: string) {
    if (deletingId !== null || confirmDeleteId !== id) return;
    if (readOnly) {
      notifyReadOnly("Delete failed");
      cancelDelete();
      return;
    }
    setDeletingId(id);
    try {
      try {
        await api.deletePerspective(id);
      } catch (error) {
        // 404: already deleted elsewhere, so the view is gone either way.
        if (!(error instanceof ApiError && error.status === 404)) throw error;
      }
      // Read the store at resolve time: a list captured when the handler was
      // created would restore views deleted while this request was in flight.
      const current = useStore.getState();
      const index = current.perspectives.findIndex((p) => p.id === id);
      const remaining = current.perspectives.filter((p) => p.id !== id);
      setPerspectives(remaining);
      if (index >= 0) {
        const neighbour = remaining[index] ?? remaining[index - 1];
        setFocusAfterDelete({ id: neighbour?.id ?? null });
      }
      if (current.activePerspectiveId === id) {
        setActivePerspectiveId(null);
      }
    } catch (error) {
      useStore.getState().notify({
        kind: "error",
        title: "Delete failed",
        message: error instanceof Error ? error.message : "Failed to delete perspective",
      });
      if (containerRef.current?.contains(document.activeElement)) {
        deleteTrigger.current?.focus();
      }
    } finally {
      setDeletingId(null);
      setConfirmDeleteId(null);
    }
  }

  async function saveCurrentView() {
    const name = newName.trim();
    if (readOnly) {
      // The replica flag can arrive after the input opened: say why nothing
      // was saved and close the input rather than returning silently.
      notifyReadOnly("Save failed");
      setNewName("");
      setSaving(false);
      return;
    }
    if (!name) return;

    try {
      const p = await api.createPerspective(name, {
        mode: graphMode,
        seeds,
        scope: scopeFilter,
        communityOverlay,
        tagsVisible,
        minimapVisible,
      });
      setPerspectives([...perspectives, p]);
      setActivePerspectiveId(p.id);
      setNewName("");
      setSaving(false);
      setOpen(false);
    } catch (error) {
      useStore.getState().notify({
        kind: "error",
        title: "Save failed",
        message: error instanceof Error ? error.message : "Failed to save perspective",
      });
    }
  }

  return (
    <div ref={containerRef} className="relative">
      <button
        ref={toggleRef}
        type="button"
        onClick={() => {
          setConfirmDeleteId(null);
          setOpen(!open);
        }}
        className="shrink-0 rounded border border-[var(--color-border)] bg-[var(--color-surface-alt)] px-2 py-1.5 text-xs outline-none hover:bg-[var(--color-surface)]"
      >
        <span className="hidden sm:inline">
          {activePerspective ? activePerspective.name : "Perspectives"}
        </span>
        <span className="sm:hidden">View</span>
      </button>

      {open && (
        <div className="absolute right-0 top-full z-50 mt-1 w-56 rounded-md border border-[var(--color-border)] bg-[var(--color-surface)] shadow-lg">
          {perspectives.length === 0 && (
            <div className="px-3 py-2 text-sm text-[var(--color-text-muted)]">
              No saved perspectives
            </div>
          )}

          {perspectives.map((p) => (
            <div key={p.id}>
              <div className="flex items-center hover:bg-[var(--color-surface-alt)]">
                <button
                  type="button"
                  onClick={() => restorePerspective(p)}
                  data-restore-id={p.id}
                  className="min-w-0 flex-1 break-words px-3 py-1.5 text-left text-sm"
                >
                  {p.name}
                </button>
                <button
                  type="button"
                  onClick={(event) => {
                    if (readOnly) {
                      notifyReadOnly("Delete failed");
                      return;
                    }
                    if (deletingId !== null) return;
                    deleteTrigger.current = event.currentTarget;
                    setConfirmDeleteId(p.id);
                  }}
                  aria-disabled={readOnly || deletingId !== null}
                  aria-expanded={confirmDeleteId === p.id}
                  aria-label={
                    readOnly
                      ? `Delete perspective ${p.name}, unavailable: ${READ_ONLY_PERSPECTIVE_MESSAGE}`
                      : `Delete perspective ${p.name}`
                  }
                  className="mr-1 flex min-h-7 min-w-7 items-center justify-center px-2 text-sm text-[var(--color-text-muted)] hover:text-red-400 aria-disabled:cursor-not-allowed aria-disabled:opacity-50 aria-disabled:hover:text-[var(--color-text-muted)]"
                  title={readOnly ? READ_ONLY_PERSPECTIVE_MESSAGE : "Delete perspective"}
                >
                  <span aria-hidden="true">×</span>
                </button>
              </div>
              {confirmDeleteId === p.id && (
                <div
                  role="group"
                  aria-label={`Delete perspective ${p.name}?`}
                  onBlur={(event) => {
                    if (
                      deletingId === null &&
                      !event.currentTarget.contains(event.relatedTarget as Node | null)
                    ) {
                      setConfirmDeleteId(null);
                    }
                  }}
                  className="flex flex-wrap items-center justify-end gap-2 border-t border-[var(--color-border)] px-3 py-2 text-xs"
                >
                  <span className="mr-auto break-words">
                    Delete {p.name}?
                  </span>
                  <button
                    type="button"
                    autoFocus
                    aria-disabled={deletingId !== null}
                    onClick={() => {
                      if (deletingId === null) cancelDelete();
                    }}
                    className="min-h-7 rounded border border-[var(--color-border)] px-2 aria-disabled:opacity-50"
                  >
                    Cancel
                  </button>
                  <button
                    type="button"
                    aria-disabled={readOnly || deletingId !== null}
                    aria-label={`Confirm delete perspective ${p.name}`}
                    onClick={() => deletePerspective(p.id)}
                    className="min-h-7 rounded border border-red-400 px-2 text-red-400 aria-disabled:opacity-50"
                  >
                    {deletingId === p.id ? "Deleting…" : "Delete"}
                  </button>
                </div>
              )}
            </div>
          ))}

          <div className="border-t border-[var(--color-border)]">
            {saving ? (
              <div className="flex items-center gap-1 px-3 py-1.5">
                <input
                  type="text"
                  value={newName}
                  onChange={(e) => setNewName(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === "Enter") saveCurrentView();
                    if (e.key === "Escape") {
                      setSaving(false);
                      setNewName("");
                    }
                  }}
                  placeholder="Name..."
                  autoFocus
                  className="min-w-0 flex-1 rounded border border-[var(--color-border)] bg-[var(--color-surface-alt)] px-2 py-1 text-xs outline-none focus:border-[var(--color-graph-selection)]"
                />
                <button
                  type="button"
                  onClick={saveCurrentView}
                  aria-disabled={readOnly}
                  aria-label={
                    readOnly ? `Save, unavailable: ${READ_ONLY_PERSPECTIVE_MESSAGE}` : undefined
                  }
                  title={readOnly ? READ_ONLY_PERSPECTIVE_MESSAGE : undefined}
                  className="rounded bg-[var(--color-graph-selection)] px-2 py-1 text-xs text-[var(--color-on-accent)] opacity-90 hover:opacity-100 aria-disabled:cursor-not-allowed aria-disabled:opacity-50"
                >
                  Save
                </button>
              </div>
            ) : (
              <button
                type="button"
                onClick={() => {
                  if (readOnly) {
                    notifyReadOnly("Save failed");
                    return;
                  }
                  setSaving(true);
                }}
                aria-disabled={readOnly}
                aria-label={
                  readOnly
                    ? `Save current view, unavailable: ${READ_ONLY_PERSPECTIVE_MESSAGE}`
                    : undefined
                }
                title={readOnly ? READ_ONLY_PERSPECTIVE_MESSAGE : undefined}
                className="w-full px-3 py-1.5 text-left text-sm text-[var(--color-graph-selection)] hover:bg-[var(--color-surface-alt)] aria-disabled:cursor-not-allowed aria-disabled:opacity-50 aria-disabled:hover:bg-transparent"
              >
                Save current view
              </button>
            )}
          </div>
        </div>
      )}
    </div>
  );
}
