import { useCallback, useEffect, useRef, useState } from "react";
import { api } from "../api/client";
import { isNotFoundError } from "../api/symbolQuery";
import type { Note, NotesPage } from "../api/types";
import { useStore } from "../stores";

// One request per page, however many components ask for it: the detail panel
// and a preview card can both show the same tag, and a development-mode
// effect re-run asks twice. The shared promise is dropped once settled, so a
// retry or a later selection reads again.
const inflight = new Map<string, Promise<NotesPage>>();

// The graph epoch is part of the key: a request started before a re-index must
// not be joined by one asked after it.
function fetchTagPage(tagUid: string, after: string | null, epoch: number): Promise<NotesPage> {
  const key = `${epoch}\n${tagUid}\n${after ?? ""}`;
  const existing = inflight.get(key);
  if (existing) return existing;
  const request = api.brainNotesForTagPage(tagUid, after ?? undefined).finally(() => {
    if (inflight.get(key) === request) inflight.delete(key);
  });
  inflight.set(key, request);
  return request;
}

export interface TagNotesState {
  notes: Note[];
  /** The tag's true note count (`X-Total-Count`); null until a page arrived. */
  total: number | null;
  nextAfter: string | null;
  loading: boolean;
  loadingMore: boolean;
  error: string | null;
  notFound: boolean;
}

const INITIAL: TagNotesState = {
  notes: [],
  total: null,
  nextAfter: null,
  loading: true,
  loadingMore: false,
  error: null,
  notFound: false,
};

function messageOf(error: unknown): string {
  return error instanceof Error && error.message ? error.message : "Request failed";
}

/**
 * The notes carrying one tag, listed by the server and paged by cursor.
 * `retry` re-asks for whatever page failed: the first one, or the next one
 * after the rows already shown (which are kept).
 */
export function useTagNotes(tagUid: string): TagNotesState & { loadMore: () => void; retry: () => void } {
  const graphEpoch = useStore((s) => s.graphEpoch);
  const [state, setState] = useState<TagNotesState>(INITIAL);
  const [attempt, setAttempt] = useState(0);
  const generation = useRef(0);
  const stateRef = useRef(state);
  stateRef.current = state;

  useEffect(() => {
    const mine = ++generation.current;
    setState(INITIAL);
    fetchTagPage(tagUid, null, graphEpoch).then(
      (page) => {
        if (generation.current !== mine) return;
        setState({ ...INITIAL, notes: page.notes, total: page.total, nextAfter: page.nextAfter, loading: false });
      },
      (error: unknown) => {
        if (generation.current !== mine) return;
        setState({ ...INITIAL, loading: false, error: messageOf(error), notFound: isNotFoundError(error) });
      },
    );
    return () => {
      generation.current += 1;
    };
  }, [tagUid, graphEpoch, attempt]);

  const loadMore = useCallback(() => {
    const current = stateRef.current;
    if (current.nextAfter === null || current.loading || current.loadingMore) return;
    const mine = generation.current;
    const after = current.nextAfter;
    setState({ ...current, loadingMore: true, error: null });
    fetchTagPage(tagUid, after, graphEpoch).then(
      (page) => {
        if (generation.current !== mine) return;
        const seen = new Set(stateRef.current.notes.map((note) => note.uid));
        setState({
          ...stateRef.current,
          notes: [...stateRef.current.notes, ...page.notes.filter((note) => !seen.has(note.uid))],
          total: page.total ?? stateRef.current.total,
          nextAfter: page.nextAfter,
          loadingMore: false,
          error: null,
        });
      },
      (error: unknown) => {
        if (generation.current !== mine) return;
        setState({ ...stateRef.current, loadingMore: false, error: messageOf(error) });
      },
    );
  }, [tagUid, graphEpoch]);

  const retry = useCallback(() => {
    if (stateRef.current.notes.length === 0) setAttempt((n) => n + 1);
    else loadMore();
  }, [loadMore]);

  return { ...state, loadMore, retry };
}
