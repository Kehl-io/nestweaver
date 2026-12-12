import { useStore } from "../stores";
import { api } from "./client";
import { sharedRequest } from "./sharedRequest";
import type { NoteDetail, SourceResponse } from "./types";

// nw-1133: the reads every view of one selected node repeats. Keyed by the
// workspace and graph epoch they were started under, so a read begun before a
// workspace switch or re-index is never handed to a caller after it.
function scope(): string {
  const { activeWorkspaceId, graphEpoch } = useStore.getState();
  return JSON.stringify([activeWorkspaceId, graphEpoch]);
}

export function fetchNote(uid: string, signal?: AbortSignal): Promise<NoteDetail> {
  return sharedRequest(
    `note|${scope()}|${uid}`,
    (shared) => api.brainNote(uid, { signal: shared }),
    signal,
  );
}

export function fetchSource(
  file: string,
  line: number | undefined,
  context: number | undefined,
  signal?: AbortSignal,
  repo?: string,
): Promise<SourceResponse> {
  return sharedRequest(
    `source|${scope()}|${JSON.stringify([file, repo ?? null, line ?? null, context ?? null])}`,
    (shared) => api.source(file, line, context, { signal: shared }, repo),
    signal,
  );
}
