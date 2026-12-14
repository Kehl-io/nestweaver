import { useEffect, useRef, useState } from "react";
import { useHotkeys } from "react-hotkeys-hook";
import { useDebouncedCallback } from "use-debounce";
import { api } from "../api/client";
import { searchHitTarget } from "../api/kinds";
import type { ScopedSearchHit, ScopedSymbolSearchHit } from "../api/p1Types";
import type { SearchHit, SymbolCandidate } from "../api/types";
import { brainSearchInWorkspace } from "../api/workspaces";
import { useStore } from "../stores";
import { PerspectiveSelector } from "./PerspectiveSelector";
import { SearchDropdown, SEARCH_HINT_ID, SEARCH_LISTBOX_ID } from "./SearchDropdown";
import { ScopeSelect } from "./shared/ScopeSelect";
import { ThemeMenu } from "./shared/ThemeMenu";
import { WorkspaceSwitcher } from "./workspace/WorkspaceSwitcher";

function getErrorMessage(error: unknown, fallback: string) {
  return error instanceof Error && error.message ? error.message : fallback;
}

function isScopedSymbolHit(hit: ScopedSearchHit): hit is ScopedSymbolSearchHit {
  return "repo_uid" in hit && "file_path" in hit;
}

function splitScopedSearchResults(results: ScopedSearchHit[]): {
  symbols: SymbolCandidate[];
  brain: SearchHit[];
} {
  return results.reduce(
    (acc, hit) => {
      if (isScopedSymbolHit(hit)) {
        acc.symbols.push({
          uid: hit.uid,
          name: hit.name || hit.title,
          kind: "symbol",
          file_path: hit.file_path,
          start_line: 0,
        });
      } else {
        acc.brain.push({
          uid: hit.uid,
          kind: hit.kind,
          title: hit.title,
          file_path: hit.file_path,
          vault_uid: hit.vault_uid,
          note_uid: hit.note_uid,
          score: hit.score,
        });
      }
      return acc;
    },
    { symbols: [] as SymbolCandidate[], brain: [] as SearchHit[] },
  );
}

export function TopBar() {
  const inputRef = useRef<HTMLInputElement>(null);
  const previousWorkspaceIdRef = useRef<string | null>(null);
  const searchGenerationRef = useRef(0);
  const [prefersDark, setPrefersDark] = useState(false);
  const [activeOption, setActiveOption] = useState<string | null>(null);

  const theme = useStore((s) => s.theme);
  const graphEpoch = useStore((s) => s.graphEpoch);
  const activeWorkspaceId = useStore((s) => s.activeWorkspaceId);
  const searchQuery = useStore((s) => s.searchQuery);
  const searchOpen = useStore((s) => s.searchOpen);
  const searchResults = useStore((s) => s.searchResults);
  const brainSearchResults = useStore((s) => s.brainSearchResults);
  const scopeFilter = useStore((s) => s.scopeFilter);
  const modalOpen = useStore((s) => s.llmBarOpen || s.shortcutsOpen);
  const setSearchQuery = useStore((s) => s.setSearchQuery);
  const setSearchOpen = useStore((s) => s.setSearchOpen);
  const setSearchLoading = useStore((s) => s.setSearchLoading);
  const setSearchResults = useStore((s) => s.setSearchResults);
  const clearSearch = useStore((s) => s.clearSearch);
  const exploreNode = useStore((s) => s.exploreNode);
  const setActiveLens = useStore((s) => s.setActiveLens);
  const setScopeFilter = useStore((s) => s.setScopeFilter);
  const selectNode = useStore((s) => s.selectNode);
  const inspectNode = useStore((s) => s.inspectNode);
  const setDetailFocus = useStore((s) => s.setDetailFocus);
  const addSeed = useStore((s) => s.addSeed);

  function isCurrentSearch(
    generation: number,
    q: string,
    workspaceId: string | null,
    scope: typeof scopeFilter,
  ) {
    const state = useStore.getState();
    return (
      searchGenerationRef.current === generation &&
      state.searchQuery === q &&
      state.activeWorkspaceId === workspaceId &&
      state.scopeFilter === scope
    );
  }

  // nw-593: the live region reports each finished search.
  function announceSearch(q: string, count: number) {
    useStore
      .getState()
      .announce(
        count === 0
          ? `No results for "${q}".`
          : `${count} result${count === 1 ? "" : "s"} for "${q}".`,
      );
  }

  function beginSearch(q: string, workspaceId: string | null, open = true) {
    const generation = searchGenerationRef.current + 1;
    searchGenerationRef.current = generation;
    if (!q.trim()) {
      setSearchResults([], []);
      setSearchLoading(false);
      setSearchOpen(false);
      return;
    }
    if (open) setSearchOpen(true);
    setSearchLoading(true);
    debouncedSearch(q, workspaceId, scopeFilter, generation, useStore.getState().graphEpoch);
  }

  const debouncedSearch = useDebouncedCallback(async (
    q: string,
    workspaceId: string | null,
    scope: typeof scopeFilter,
    generation: number,
    epoch: number,
  ) => {
    if (useStore.getState().graphEpoch !== epoch || !isCurrentSearch(generation, q, workspaceId, scope)) return;
    if (!q.trim()) {
      setSearchOpen(false);
      return;
    }
    setSearchLoading(true);
    try {
      if (workspaceId === "all") {
        const symbolsPromise =
          scope === "notes_only" ? Promise.resolve({results: [], _federation: undefined}) : api.searchPage(q, 10);
        const brainPromise =
          scope === "code_only" ? Promise.resolve({results: [], _federation: undefined}) : api.brainSearchPage(q, 5);
        const [symbolPage, brainPage] = await Promise.all([symbolsPromise, brainPromise]);
        const symbols = symbolPage.results;
        const brain = brainPage.results;
        if (useStore.getState().graphEpoch !== epoch || !isCurrentSearch(generation, q, workspaceId, scope)) return;
        setSearchResults(symbols, brain, [symbolPage._federation, brainPage._federation].filter((value) => value !== undefined));
        announceSearch(q, symbols.length + brain.length);
      } else {
        const scoped = await brainSearchInWorkspace(q, {
          workspaceId,
          limit: 15,
        });
        if (useStore.getState().graphEpoch !== epoch || !isCurrentSearch(generation, q, workspaceId, scope)) return;
        const split = splitScopedSearchResults(scoped.results);
        const symbols = scope === "notes_only" ? [] : split.symbols.slice(0, 10);
        const brain = scope === "code_only" ? [] : split.brain.slice(0, 5);
        setSearchResults(symbols, brain);
        announceSearch(q, symbols.length + brain.length);
      }
    } catch (error) {
      if (useStore.getState().graphEpoch !== epoch || !isCurrentSearch(generation, q, workspaceId, scope)) return;
      useStore.getState().notify({
        kind: "error",
        title: "Search failed",
        message: getErrorMessage(error, "Search request failed"),
      });
      setSearchResults([], []);
    } finally {
      if (useStore.getState().graphEpoch === epoch && isCurrentSearch(generation, q, workspaceId, scope)) {
        setSearchLoading(false);
      }
    }
  }, 200);

  useEffect(() => {
    if (previousWorkspaceIdRef.current === activeWorkspaceId) return;
    previousWorkspaceIdRef.current = activeWorkspaceId;
    setSearchResults([], []);
    beginSearch(searchQuery, activeWorkspaceId);
  }, [activeWorkspaceId]);

  useEffect(() => {
    if (!searchQuery.trim()) return;
    beginSearch(searchQuery, activeWorkspaceId);
    // Scope changes must re-issue the same query against the matching APIs.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [scopeFilter]);

  useEffect(() => {
    if (searchQuery.trim()) beginSearch(searchQuery, activeWorkspaceId, false);
    // A committed refresh updates held results without reopening dismissed search.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [graphEpoch]);

  // A new result set, or a closed popup, leaves no active option behind.
  useEffect(() => {
    setActiveOption(null);
  }, [searchOpen, searchResults, brainSearchResults]);

  function searchOptionIds(): string[] {
    const listbox = document.getElementById(SEARCH_LISTBOX_ID);
    if (!listbox) return [];
    return Array.from(listbox.querySelectorAll<HTMLElement>('[role="option"]'))
      .map((option) => option.id)
      .filter(Boolean);
  }

  function handleInputKeyDown(e: React.KeyboardEvent<HTMLInputElement>) {
    if (e.nativeEvent.isComposing) return;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      if (!searchOpen) {
        if (searchQuery.trim()) {
          e.preventDefault();
          setSearchOpen(true);
        }
        return;
      }
      const ids = searchOptionIds();
      if (ids.length === 0) return;
      e.preventDefault();
      const current = activeOption ? ids.indexOf(activeOption) : -1;
      const step = e.key === "ArrowDown" ? 1 : -1;
      const next =
        current === -1
          ? step === 1
            ? 0
            : ids.length - 1
          : (current + step + ids.length) % ids.length;
      setActiveOption(ids[next]);
      document.getElementById(ids[next])?.scrollIntoView?.({ block: "nearest" });
      return;
    }
    if (e.key === "Enter" && searchOpen && activeOption && !e.ctrlKey && !e.metaKey) {
      // Enter explores (the click action), Shift+Enter opens the detail and
      // Alt+Enter adds to the scene (nw-irf1): the actions that used to be
      // buttons inside each option.
      if (e.shiftKey && e.altKey) return;
      const uid = document.getElementById(activeOption)?.dataset.uid;
      if (!uid) return;
      const { searchResults: symbols, brainSearchResults: notes } = useStore.getState();
      const symbol = symbols.find((s) => s.uid === uid);
      const note = notes.find((n) => n.uid === uid);
      const target = symbol
        ? { uid: symbol.uid, kind: symbol.kind }
        : note
          ? searchHitTarget(note)
          : null;
      if (!target) return;
      e.preventDefault();
      if (e.shiftKey) openDetail(target.uid, target.kind);
      else if (e.altKey) addResultToScene(target.uid, target.kind);
      else handleSelect(target.uid, target.kind);
    }
  }

  function handleInputChange(e: React.ChangeEvent<HTMLInputElement>) {
    const q = e.target.value;
    setSearchQuery(q);
    setActiveOption(null);
    beginSearch(q, activeWorkspaceId);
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

  function handleSelect(uid: string, kind: string) {
    exploreNode(uid, kind);
    setActiveLens({
      lens: "search",
      label: "Search results",
      targetUid: uid,
      workspaceId: activeWorkspaceId,
    });
    clearSearch();
    inputRef.current?.blur();
  }

  useHotkeys(
    "/",
    (e) => {
      e.preventDefault();
      inputRef.current?.focus();
    },
    { enableOnFormTags: false, enabled: !modalOpen },
  );

  useEffect(() => {
    function handleGlobalSearchFocus(event: KeyboardEvent) {
      if (modalOpen) return;
      if (event.key !== "/") return;
      const target = event.target as HTMLElement | null;
      if (
        target?.tagName === "INPUT" ||
        target?.tagName === "TEXTAREA" ||
        target?.isContentEditable
      ) {
        return;
      }
      event.preventDefault();
      inputRef.current?.focus();
    }

    window.addEventListener("keydown", handleGlobalSearchFocus);
    return () => window.removeEventListener("keydown", handleGlobalSearchFocus);
  }, [modalOpen]);

  useHotkeys(
    "escape",
    (e) => {
      // Only claim the keypress when there was actually a search overlay to
      // close. `useStore.getState()` is a live read, not the `enabled` prop's
      // closure captured at last render, which matters here: react-hotkeys-hook
      // gives every useHotkeys("escape", ...) its own document keydown
      // listener, so this handler and useKeyboardShortcuts' global
      // escape-deselect handler both run synchronously on the same keypress.
      // Marking the event via preventDefault() (checked downstream through
      // ignoreEventWhen) is what lets the global handler reliably skip a
      // keypress this one already handled — a render-cycle-later state flag
      // would still be stale when the global handler's turn comes (nw-532).
      if (useStore.getState().searchOpen) {
        e.preventDefault();
      }
      clearSearch();
      inputRef.current?.blur();
    },
    { enableOnFormTags: ["INPUT"], enabled: !modalOpen },
  );

  useEffect(() => {
    if (typeof window === "undefined" || !window.matchMedia) return;

    const mediaQuery = window.matchMedia("(prefers-color-scheme: dark)");
    const syncPreference = () => setPrefersDark(mediaQuery.matches);
    syncPreference();
    mediaQuery.addEventListener("change", syncPreference);
    return () => mediaQuery.removeEventListener("change", syncPreference);
  }, []);

  const hasOptions = searchResults.length > 0 || brainSearchResults.length > 0;
  const darkLogo = theme === "dark" || (theme === "system" && prefersDark);

  return (
    // nw-566: below sm the header wraps to two rows (logo, workspace, view and
    // theme on the first; full-width search and scope on the second) so the
    // search input keeps a usable width at phone widths.
    <header
      data-testid="top-bar"
      className="sticky top-0 z-50 flex min-h-12 min-w-0 shrink-0 flex-wrap items-center gap-x-2 gap-y-1.5 overflow-visible border-b border-[var(--color-border)] bg-[var(--color-surface)] px-2 py-1.5 sm:h-12 sm:flex-nowrap sm:gap-3 sm:px-4 sm:py-0">
      <img
        src={darkLogo ? "/logo-icon-dark.svg" : "/logo-icon-light.svg"}
        alt="NestWeaver"
        className="h-8 w-8 shrink-0 sm:hidden"
      />
      <img
        src={darkLogo ? "/logo-horizontal-dark.svg" : "/logo-horizontal-light.svg"}
        alt="NestWeaver"
        className="hidden h-8 max-w-[8rem] shrink-0 sm:block"
      />

      <WorkspaceSwitcher />

      <div className="order-5 min-w-0 flex-1 sm:relative sm:order-none sm:max-w-md">
        <input
          data-testid="search-input"
          ref={inputRef}
          type="text"
          value={searchQuery}
          onChange={handleInputChange}
          onKeyDown={handleInputKeyDown}
          role="combobox"
          aria-autocomplete="list"
          aria-expanded={searchOpen && hasOptions}
          aria-controls={searchOpen && hasOptions ? SEARCH_LISTBOX_ID : undefined}
          aria-describedby={searchOpen && hasOptions ? SEARCH_HINT_ID : undefined}
          aria-activedescendant={searchOpen && activeOption ? activeOption : undefined}
          onFocus={() => {
            if (searchQuery.trim()) setSearchOpen(true);
          }}
          placeholder="Search"
          className="w-full rounded border border-[var(--color-border)] bg-[var(--color-surface-alt)] px-2 py-1.5 text-sm outline-none focus:border-[var(--color-graph-selection)] sm:px-3"
        />
        <span id={SEARCH_HINT_ID} className="sr-only">
          Use the arrow keys to choose a result. Enter explores it, Shift plus Enter opens its detail, and Alt plus Enter adds it to the scene.
        </span>
        {searchOpen && (
          <SearchDropdown
            onSelect={handleSelect}
            onDetail={openDetail}
            onAdd={addResultToScene}
            onActivate={setActiveOption}
            activeDescendant={activeOption ?? undefined}
          />
        )}
      </div>

      <div className="order-6 shrink-0 sm:order-none sm:contents">
        <ScopeSelect
          value={scopeFilter}
          onChange={setScopeFilter}
          label="Search filter"
          compact
        />
      </div>

      {/* nw-566: CSS order moves View/theme to row 1 below sm; tab order intentionally stays DOM order (same as desktop). */}
      <div className="order-3 ml-auto flex shrink-0 items-center gap-2 sm:order-none sm:contents">
        <PerspectiveSelector />
        <ThemeMenu />
      </div>
      <div aria-hidden="true" className="order-4 h-0 basis-full sm:hidden" />
    </header>
  );
}
