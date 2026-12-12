import { useEffect, useMemo, useRef, type KeyboardEvent } from "react";
import { useStore } from "../stores";
import { loadGapItems } from "../api/client";
import {
  executeSearchPhrase,
  parseSearchPhrase,
  PhrasePreview,
  resolveSearchPhrase,
  type PhraseCandidate,
  type PhraseCandidateOverrides,
} from "../searchPhrases";
import { GlassPanel } from "./panels/GlassPanel";
import { KindBadge } from "./shared/KindBadge";

export const SEARCH_LISTBOX_ID = "search-results-listbox";

interface SearchDropdownProps {
  onSelect: (uid: string, kind: string) => void;
  activeDescendant?: string;
}

export function SearchDropdown({ onSelect, activeDescendant }: SearchDropdownProps) {
  const searchQuery = useStore((s) => s.searchQuery);
  const searchLoading = useStore((s) => s.searchLoading);
  const searchAvailability = useStore((s) => s.searchAvailability);
  const searchResults = useStore((s) => s.searchResults);
  const brainSearchResults = useStore((s) => s.brainSearchResults);
  const phraseIntent = useStore((s) => s.phraseIntent);
  const phraseResolution = useStore((s) => s.phraseResolution);
  const phraseResolving = useStore((s) => s.phraseResolving);
  const phraseError = useStore((s) => s.phraseError);
  const scopeFilter = useStore((s) => s.scopeFilter);
  const activeWorkspaceId = useStore((s) => s.activeWorkspaceId);
  const workspaces = useStore((s) => s.workspaces);
  const selectNode = useStore((s) => s.selectNode);
  const inspectNode = useStore((s) => s.inspectNode);
  const setDetailFocus = useStore((s) => s.setDetailFocus);
  const setActiveLens = useStore((s) => s.setActiveLens);
  const setSearchOpen = useStore((s) => s.setSearchOpen);
  const addSeed = useStore((s) => s.addSeed);
  const setGapItems = useStore((s) => s.setGapItems);
  const toggleGapPanel = useStore((s) => s.toggleGapPanel);
  const gapActive = useStore((s) => s.gapActive);
  const openLlmBar = useStore((s) => s.openLlmBar);
  const setLlmQuery = useStore((s) => s.setLlmQuery);
  const notify = useStore((s) => s.notify);
  const setPhraseIntent = useStore((s) => s.setPhraseIntent);
  const setPhraseResolution = useStore((s) => s.setPhraseResolution);
  const setPhraseResolving = useStore((s) => s.setPhraseResolving);
  const setPhraseError = useStore((s) => s.setPhraseError);
  const clearSearch = useStore((s) => s.clearSearch);
  const phraseRequestIdRef = useRef(0);
  const phraseExecutionIdRef = useRef(0);

  const symbols = searchResults.slice(0, 5);
  const notes = brainSearchResults.slice(0, 3);
  const hasResults = symbols.length > 0 || notes.length > 0;
  const normalizedQuery = searchQuery.trim().toLowerCase();
  const parsedPhrase = useMemo(() => parseSearchPhrase(searchQuery), [searchQuery]);
  const askText = searchQuery.replace(/^ask\s+/i, "").trim();

  useEffect(() => {
    setPhraseIntent(parsedPhrase);
  }, [parsedPhrase, setPhraseIntent]);

  useEffect(() => {
    phraseExecutionIdRef.current += 1;
  }, [searchQuery]);

  useEffect(() => {
    const requestId = ++phraseRequestIdRef.current;
    if (!phraseIntent) {
      setPhraseResolution(null);
      setPhraseResolving(false);
      return;
    }

    setPhraseResolving(true);
    resolveSearchPhrase(phraseIntent, {
      activeWorkspaceId,
      workspaces,
      symbolResults: searchResults,
      brainResults: brainSearchResults,
      scopeFilter,
    })
      .then((resolution) => {
        if (requestId !== phraseRequestIdRef.current) return;
        setPhraseResolution(resolution);
      })
      .catch((error) => {
        if (requestId !== phraseRequestIdRef.current) return;
        setPhraseError(
          error instanceof Error && error.message
            ? error.message
            : "Phrase resolution failed",
        );
      });
  }, [
    activeWorkspaceId,
    brainSearchResults,
    phraseIntent,
    scopeFilter,
    searchResults,
    setPhraseError,
    setPhraseResolution,
    setPhraseResolving,
    workspaces,
  ]);

  async function showGaps() {
    try {
      const items = await loadGapItems();
      setGapItems(items);
      if (!gapActive) toggleGapPanel();
    } catch (error) {
      notify({
        kind: "error",
        title: "Gap analysis failed",
        message:
          error instanceof Error && error.message
            ? error.message
            : "Gap analysis request failed",
      });
    }
  }

  function openDetail(uid: string, kind: string) {
    inspectNode(uid, kind);
    setDetailFocus("summary");
    // Detail is a terminal action on this dropdown (nw-532): leaving it open
    // afterward left it floating over the Graph/Table/Matrix/JSON views,
    // intercepting their clicks (nw-564) until a separate Escape closed it.
    // Close the dropdown, but keep the typed query so refocusing the search
    // box reopens the same results.
    setSearchOpen(false);
  }

  function addResultToScene(uid: string, kind: string) {
    selectNode(uid, kind);
    addSeed(uid);
    setActiveLens({
      lens: "search",
      label: "Search results",
      targetUid: uid,
      workspaceId: activeWorkspaceId,
    });
  }

  function activateFocusedOption(event: KeyboardEvent<HTMLDivElement>, uid: string, kind: string) {
    // Nested buttons own their keyboard activation, just like pointer clicks.
    if (event.target !== event.currentTarget || event.defaultPrevented || event.nativeEvent.isComposing
      || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
    if (event.key === "Enter" || event.key === " ") {
      event.preventDefault();
      onSelect(uid, kind);
    }
  }

  function askFromSearch() {
    if (!askText) return;
    setLlmQuery(askText);
    openLlmBar();
  }

  async function runPhrase(
    candidate?: PhraseCandidate,
    candidateOverrides?: PhraseCandidateOverrides,
  ) {
    if (!phraseResolution) return;
    const executionId = ++phraseExecutionIdRef.current;
    const isCurrent = () => executionId === phraseExecutionIdRef.current;
    try {
      const result = await executeSearchPhrase(useStore.getState(), phraseResolution, {
        targetOverride: candidate,
        targetOverrides: candidateOverrides,
        isCurrent,
        getCurrentState: useStore.getState,
      });
      if (!isCurrent() || result.status === "cancelled") return;
      notify({
        kind: result.status === "error" ? "error" : "info",
        title: result.status === "unsupported" ? "Phrase unsupported" : "Phrase executed",
        message: result.message,
      });
      if (result.status !== "unsupported" && result.status !== "error") {
        clearSearch();
      }
    } catch (error) {
      notify({
        kind: "error",
        title: "Phrase failed",
        message:
          error instanceof Error && error.message
            ? error.message
            : "Search phrase execution failed",
      });
    }
  }

  return (
    <GlassPanel
      id={SEARCH_LISTBOX_ID}
      role="listbox"
      aria-label="Search results"
      className="absolute top-full left-0 right-0 max-sm:left-2 max-sm:right-2 sm:max-[899px]:fixed sm:max-[899px]:top-12 sm:max-[899px]:left-4 sm:max-[899px]:right-4 z-50 mt-1 max-h-80 min-h-[10rem] overflow-y-auto rounded-md border border-[var(--color-border)] bg-[var(--color-surface)] shadow-lg pointer-events-auto"
    >
      {searchAvailability.length > 0 && <div role="status" aria-label="Search availability" className="border-b border-[var(--color-border)] px-3 py-2 text-xs text-[var(--color-text-muted)]">
        {searchAvailability.some((state) => state.partial) ? "Partial search · upstream unavailable or permission-rejected" : "Federated search"}
        {" · freshness unknown"}
        {searchAvailability.some((state) => state.read_only) && " · read only"}
        {" · "}{[...new Set(searchAvailability.flatMap((state) => state.upstreams.map((peer) => `${peer.source}: ${peer.status}`)))].join(", ")}
      </div>}
      {searchLoading && (
        <div className="px-3 py-2 text-sm text-[var(--color-text-muted)]">
          Searching...
        </div>
      )}

      {phraseIntent && (
        <PhrasePreview
          resolution={phraseResolution}
          resolving={phraseResolving}
          onExecute={(candidateOverrides) => runPhrase(undefined, candidateOverrides)}
          onCandidateExecute={(candidate) => runPhrase(candidate)}
        />
      )}

      {phraseError && (
        <div className="border-b border-[var(--color-border)] px-3 py-2 text-sm text-[var(--color-danger)]">
          {phraseError}
        </div>
      )}

      {!searchLoading && !hasResults && !phraseIntent && (
        <div className="px-3 py-2 text-sm text-[var(--color-text-muted)]">
          No results
        </div>
      )}

      {!phraseIntent && !searchLoading && normalizedQuery === "show gaps" && (
        <button
          type="button"
          onClick={showGaps}
          className="flex w-full items-center justify-between px-3 py-2 text-left text-sm hover:bg-[var(--color-surface-alt)]"
        >
          <span>
            <span className="font-medium">Show gaps</span>
            <span className="ml-2 text-xs text-[var(--color-text-muted)]">
              Open structural gap analysis
            </span>
          </span>
          <span className="text-xs text-[var(--color-graph-selection)]">Run</span>
        </button>
      )}

      {!phraseIntent && !searchLoading && normalizedQuery.startsWith("ask ") && (
        <button
          type="button"
          onClick={askFromSearch}
          disabled={!askText}
          className="flex w-full items-center justify-between px-3 py-2 text-left text-sm hover:bg-[var(--color-surface-alt)] disabled:cursor-not-allowed disabled:opacity-50"
        >
          <span>
            <span className="font-medium">Ask</span>
            <span className="ml-2 text-xs text-[var(--color-text-muted)]">
              {askText}
            </span>
          </span>
          <span className="text-xs text-[var(--color-graph-selection)]">Open</span>
        </button>
      )}

      {symbols.length > 0 && (
        <div>
          <div className="px-3 py-1.5 text-[10px] font-semibold uppercase tracking-wide text-[var(--color-text-muted)]">
            Symbols
          </div>
          {symbols.map((s, index) => (
            <div
              key={s.uid}
              id={`search-option-sym-${index}`}
              data-uid={s.uid}
              role="option"
              tabIndex={0}
              aria-selected={activeDescendant === `search-option-sym-${index}`}
              onClick={() => onSelect(s.uid, s.kind)}
              onKeyDown={(event) => activateFocusedOption(event, s.uid, s.kind)}
              className="flex min-w-0 w-full flex-col items-stretch gap-2 px-3 py-1.5 text-sm hover:bg-[var(--color-surface-alt)] aria-selected:bg-[var(--color-surface-alt)] aria-selected:ring-2 aria-selected:ring-inset aria-selected:ring-[var(--color-graph-selection)]"
            >
              <button
                type="button"
                onClick={(event) => {
                  event.stopPropagation();
                  onSelect(s.uid, s.kind);
                }}
                className="grid min-w-0 grid-cols-[auto_minmax(0,1fr)] items-start gap-2 text-left"
              >
                <KindBadge kind={s.kind} />
                <span className="min-w-0 break-all font-medium" title={s.name}>
                  {s.name}
                </span>
                <span
                  className="col-span-2 min-w-0 break-all text-xs text-[var(--color-text-muted)]"
                  title={s.file_path}
                >
                  {s.file_path}{s.federation_source && ` · Source: ${s.federation_source}`}
                </span>
              </button>
              <span className="flex flex-wrap gap-1">
                <button
                  type="button"
                  onClick={(event) => {
                    event.stopPropagation();
                    openDetail(s.uid, s.kind);
                  }}
                  className="rounded border border-[var(--color-border)] px-1.5 py-0.5 text-[10px] text-[var(--color-text-muted)] hover:text-[var(--color-text)]"
                >
                  Detail
                </button>
                <button
                  type="button"
                  onClick={(event) => {
                    event.stopPropagation();
                    onSelect(s.uid, s.kind);
                  }}
                  className="rounded border border-[var(--color-border)] px-1.5 py-0.5 text-[10px] text-[var(--color-text-muted)] hover:text-[var(--color-text)]"
                >
                  Explore
                </button>
                <button
                  type="button"
                  onClick={(event) => {
                    event.stopPropagation();
                    addResultToScene(s.uid, s.kind);
                  }}
                  className="rounded border border-[var(--color-border)] px-1.5 py-0.5 text-[10px] text-[var(--color-text-muted)] hover:text-[var(--color-text)]"
                >
                  Add
                </button>
              </span>
            </div>
          ))}
        </div>
      )}

      {notes.length > 0 && (
        <div>
          <div className="px-3 py-1.5 text-[10px] font-semibold uppercase tracking-wide text-[var(--color-text-muted)]">
            Notes &amp; Tags
          </div>
          {notes.map((n, index) => (
            <div
              key={n.uid}
              id={`search-option-note-${index}`}
              data-uid={n.uid}
              role="option"
              tabIndex={0}
              aria-selected={activeDescendant === `search-option-note-${index}`}
              onClick={() => onSelect(n.uid, n.kind)}
              onKeyDown={(event) => activateFocusedOption(event, n.uid, n.kind)}
              className="flex min-w-0 w-full flex-col items-stretch gap-2 px-3 py-1.5 text-sm hover:bg-[var(--color-surface-alt)] aria-selected:bg-[var(--color-surface-alt)] aria-selected:ring-2 aria-selected:ring-inset aria-selected:ring-[var(--color-graph-selection)]"
            >
              <button
                type="button"
                onClick={(event) => {
                  event.stopPropagation();
                  onSelect(n.uid, n.kind);
                }}
                className="grid min-w-0 grid-cols-[auto_minmax(0,1fr)_auto] items-start gap-2 text-left"
              >
                <KindBadge kind={n.kind} />
                <span className="min-w-0 break-all font-medium" title={n.title}>
                  {n.title}{n.federation_source && <span className="ml-2 text-xs">Source: {n.federation_source}</span>}
                </span>
                {Number.isFinite(n.score) && (
                  <span className="ml-auto shrink-0 text-xs text-[var(--color-text-muted)]">
                    {n.score.toFixed(2)}
                  </span>
                )}
                {n.file_path && (
                  <span
                    className="col-span-3 min-w-0 break-all text-xs text-[var(--color-text-muted)]"
                    title={n.file_path}
                  >
                    {n.file_path}
                  </span>
                )}
              </button>
              <span className="flex flex-wrap gap-1">
                <button
                  type="button"
                  onClick={(event) => {
                    event.stopPropagation();
                    openDetail(n.uid, n.kind);
                  }}
                  className="rounded border border-[var(--color-border)] px-1.5 py-0.5 text-[10px] text-[var(--color-text-muted)] hover:text-[var(--color-text)]"
                >
                  Detail
                </button>
                <button
                  type="button"
                  onClick={(event) => {
                    event.stopPropagation();
                    onSelect(n.uid, n.kind);
                  }}
                  className="rounded border border-[var(--color-border)] px-1.5 py-0.5 text-[10px] text-[var(--color-text-muted)] hover:text-[var(--color-text)]"
                >
                  Explore
                </button>
                <button
                  type="button"
                  onClick={(event) => {
                    event.stopPropagation();
                    addResultToScene(n.uid, n.kind);
                  }}
                  className="rounded border border-[var(--color-border)] px-1.5 py-0.5 text-[10px] text-[var(--color-text-muted)] hover:text-[var(--color-text)]"
                >
                  Add
                </button>
              </span>
            </div>
          ))}
        </div>
      )}
    </GlassPanel>
  );
}
