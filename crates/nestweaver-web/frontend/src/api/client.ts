import { searchEnvelope, type SearchEnvelope } from "./searchAvailability";
import { fetchAfterInitialGraphBaseline } from "../sse/initialReadBarrier";
import type {
  BacklinkRow,
  BrainContextResult,
  BrainStatus,
  ContextResult,
  FlowNode,
  GapReport,
  Note,
  NoteDetail,
  OverviewResponse,
  PathResult,
  Perspective,
  Repo,
  ScopeFilter,
  SearchHit,
  Service,
  SourceResponse,
  SymbolCandidate,
  SymbolDetail,
  Tag,
  NotesPage,
  UnlinkedMention,
  Vault,
} from "./types";
import { loadImpactLens } from "./impactLens";
import { appendWorkspaceParam } from "./workspaces";
import { normalizeBrainContext } from "./context";
import { apiErrorFromBody } from "./errors";
import type { Capabilities } from "./capabilities";

/** Page size the notes route allows (`LIST_NOTES_LIMIT_MAX`). */
export const NOTES_PAGE_SIZE = 1000;
/** Rows per request when listing one tag's notes. */
export const TAG_NOTES_PAGE_SIZE = 500;
const TAG_NOTES_TIMEOUT_MS = 30_000;

async function readNotesPage(res: Response): Promise<NotesPage> {
  if (!res.ok) {
    const body = await res.json().catch(() => ({ error: res.statusText }));
    throw apiErrorFromBody(res.status, body, res.statusText);
  }
  const header = res.headers.get("x-total-count");
  const total = header === null ? null : Number.parseInt(header, 10);
  // The next cursor comes from the server, not from the last row we got:
  // the server drops corrupt rows, so a short page is not the end.
  const next = res.headers.get("x-next-after");
  return {
    notes: (await res.json()) as Note[],
    total: total === null || Number.isNaN(total) ? null : total,
    nextAfter: next === null ? null : decodeURIComponent(next.replace(/\+/g, "%20")),
  };
}

async function request<T>(url: string, init?: RequestInit): Promise<T> {
  const graphRead = !init?.method || init.method.toUpperCase() === "GET" || ["/api/v1/context", "/api/v1/brain/context", "/api/v1/brain/wikilink", "/api/v1/llm/query"].includes(url);
  const res = await (graphRead ? fetchAfterInitialGraphBaseline(url, init) : fetch(url, init));
  if (init?.signal?.aborted) {
    throw new DOMException("Aborted", "AbortError");
  }
  if (!res.ok) {
    const body = await res.json().catch(() => ({ error: res.statusText }));
    throw apiErrorFromBody(res.status, body, res.statusText);
  }
  return res.json() as Promise<T>;
}

/** Like `request`, for routes that answer with no body (204 No Content). */
async function requestVoid(url: string, init?: RequestInit): Promise<void> {
  const res = await fetch(url, init);
  if (!res.ok) {
    const body = await res.json().catch(() => ({ error: res.statusText }));
    throw apiErrorFromBody(res.status, body, res.statusText);
  }
}

function get<T>(url: string, init?: RequestInit): Promise<T> {
  return request<T>(url, init);
}

function post<T>(url: string, body: unknown, signal?: AbortSignal): Promise<T> {
  return request<T>(url, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
    signal,
  });
}

export const api = {
  search(q: string, limit = 20, init?: RequestInit): Promise<SymbolCandidate[]> {
    return api.searchPage(q, limit, init).then((value) => value.results);
  },
  searchPage(q: string, limit = 20, init?: RequestInit): Promise<SearchEnvelope<SymbolCandidate>> {
    return get<SymbolCandidate[] | SearchEnvelope<SymbolCandidate>>(
      `/api/v1/search?q=${encodeURIComponent(q)}&limit=${limit}`,
      init,
    ).then(searchEnvelope<SymbolCandidate>);
  },

  symbol(uid: string, init?: RequestInit) {
    return get<SymbolDetail>(
      `/api/v1/symbol/${encodeURIComponent(uid)}`,
      init,
    );
  },

  symbolsInFile(path: string, init?: RequestInit) {
    return get<SymbolCandidate[]>(
      `/api/v1/symbols/file?path=${encodeURIComponent(path)}`,
      init,
    );
  },

  symbolsTop(limit = 20, workspaceId?: string | null) {
    const url = appendWorkspaceParam(`/api/v1/symbols/top?limit=${limit}`, workspaceId);
    return get<SymbolCandidate[]>(url);
  },

  context(seeds: string[], limit = 30) {
    return post<ContextResult>("/api/v1/context", { seeds, limit });
  },

  brainContext(
    seeds: string[],
    tokenBudget: number | null = 4096,
    scope: ScopeFilter = "all",
    workspaceId?: string | null,
    signal?: AbortSignal,
  ) {
    return post<unknown>("/api/v1/brain/context", {
      seeds,
      token_budget: tokenBudget ?? undefined,
      scope,
      workspace: workspaceId ?? undefined,
    }, signal).then(normalizeBrainContext);
  },

  overview(limit = 24) {
    return get<OverviewResponse>(`/api/v1/overview?limit=${limit}`);
  },

  impact(uid: string, depth = 3, confidence = 0.3, workspaceId?: string | null) {
    return loadImpactLens(uid, { depth, confidence, workspaceId });
  },

  repos(workspaceId?: string) {
    return get<Repo[]>(appendWorkspaceParam("/api/v1/repos", workspaceId));
  },

  services() {
    return get<Service[]>("/api/v1/services");
  },

  repoMap(budget = 2000) {
    return get<string>(`/api/v1/repo-map?budget=${budget}`);
  },

  suggestLinks() {
    return get<CrossRepoLinkSuggestion[]>("/api/v1/suggest-links");
  },

  brainStatus() {
    return get<BrainStatus>("/api/v1/brain/status");
  },

  brainVaults() {
    return get<Vault[]>("/api/v1/brain/vaults");
  },

  brainTags(init?: RequestInit) {
    return get<Tag[]>("/api/v1/brain/tags", init);
  },

  // NotesTab is a catalog, not a "top N" view, so it requests the API maximum
  // page (1000) PER VAULT (nw-648: one unfiltered page held only the first
  // vault) and pages on with the uid cursor `after`, which reaches the end
  // of a vault of any size. The handler still caps omitted `limit` at 20 so
  // curl/MCP cannot dump the whole vault; `total` comes from `X-Total-Count`
  // and the next cursor from `X-Next-After` (absent at the end).
  async brainNotesPage(vaultUid: string, after?: string, limit = NOTES_PAGE_SIZE): Promise<NotesPage> {
    const params = new URLSearchParams({ vault: vaultUid, limit: String(limit) });
    if (after !== undefined) params.set("after", after);
    return readNotesPage(await fetchAfterInitialGraphBaseline(`/api/v1/brain/notes?${params}`));
  },

  // nw-988: the notes carrying one tag (directly or through a section), by
  // the same uid cursor. `total` is the tag's true count; an unknown tag is a
  // 404. A direct read by tag, not a slice of the bounded context graph.
  async brainNotesForTagPage(tagUid: string, after?: string, limit = TAG_NOTES_PAGE_SIZE): Promise<NotesPage> {
    const params = new URLSearchParams({ tag: tagUid, limit: String(limit) });
    if (after !== undefined) params.set("after", after);
    // A page that never answers must end in the retryable error state, not
    // leave the list loading for as long as the connection stays open.
    const signal = AbortSignal.timeout(TAG_NOTES_TIMEOUT_MS);
    return readNotesPage(await fetchAfterInitialGraphBaseline(`/api/v1/brain/notes?${params}`, { signal }));
  },

  resolveWikilink(sourceUid: string, target: string) {
    return post<{ note_uid: string; heading_uid: string | null; heading_slug: string | null }>(
      "/api/v1/brain/wikilink", { source_uid: sourceUid, target });
  },

  brainNote(uid: string, init?: RequestInit) {
    return get<NoteDetail>(
      `/api/v1/brain/note/${encodeURIComponent(uid)}`,
      init,
    );
  },

  // Envelope `{ backlinks, count, total, truncated, limit }` since the HTTP
  // handler gained a notes-list-style cap. Unwrap so UI callers still receive
  // `BacklinkRow[]`. Default 1000 matches `brainNotesPage` (the UI needs the full
  // page; omitted `limit` on the API is 20).
  async brainBacklinks(uid: string, limit = 1000, init?: RequestInit) {
    const payload = await get<BacklinkRow[] | { backlinks?: BacklinkRow[] }>(
      `/api/v1/brain/backlinks/${encodeURIComponent(uid)}?limit=${limit}`,
      init,
    );
    if (Array.isArray(payload)) {
      return payload;
    }
    return payload.backlinks ?? [];
  },

  brainUnlinkedMentions(uid: string, init?: RequestInit) {
    return get<UnlinkedMention[]>(
      `/api/v1/brain/unlinked-mentions/${encodeURIComponent(uid)}`,
      init,
    );
  },

  brainSearch(q: string, limit = 20, init?: RequestInit): Promise<SearchHit[]> {
    return api.brainSearchPage(q, limit, init).then((value) => value.results);
  },
  brainSearchPage(q: string, limit = 20, init?: RequestInit): Promise<SearchEnvelope<SearchHit>> {
    return get<SearchHit[] | SearchEnvelope<SearchHit>>(
      `/api/v1/brain/search?q=${encodeURIComponent(q)}&limit=${limit}`,
      init,
    ).then(searchEnvelope<SearchHit>);
  },

  source(file: string, line?: number, context?: number, init?: RequestInit, repo?: string) {
    let url = `/api/v1/source?file=${encodeURIComponent(file)}`;
    // nw-683: several repos can index the same path; without `repo` the
    // server answers 409 `ambiguous_file` for such a path.
    if (repo) url += `&repo=${encodeURIComponent(repo)}`;
    if (line != null) url += `&line=${line}`;
    if (context != null) url += `&context=${context}`;
    return get<SourceResponse>(url, init);
  },

  paths(from: string, to: string, maxDepth = 5, limit = 10) {
    return get<PathResult[]>(
      `/api/v1/paths/${encodeURIComponent(from)}/${encodeURIComponent(to)}?max_depth=${maxDepth}&limit=${limit}`,
    );
  },

  flow(uid: string, maxDepth = 5) {
    return get<FlowNode>(
      `/api/v1/flow/${encodeURIComponent(uid)}?max_depth=${maxDepth}`,
    );
  },

  gaps() {
    return get<GapReport>("/api/v1/gaps");
  },

  capabilities() {
    return get<Capabilities>("/api/v1/capabilities");
  },

  perspectives() {
    return get<Perspective[]>("/api/v1/perspectives");
  },

  deletePerspective(id: string) {
    return requestVoid(`/api/v1/perspectives/${encodeURIComponent(id)}`, { method: "DELETE" });
  },

  createPerspective(name: string, config: Record<string, unknown>) {
    return post<Perspective>("/api/v1/perspectives", { name, config });
  },

  llmQuery(query: string, tokenBudget = 4096) {
    return post<{ seeds: string[]; explanation: string; context: BrainContextResult }>("/api/v1/llm/query", {
      query,
      token_budget: tokenBudget,
    });
  },
};

export async function loadGapItems(): Promise<import("../stores/analysisSlice").GapItem[]> {
  const report = await api.gaps();
  return [
    ...report.undocumented.map((m) => ({
      type: "undocumented" as const,
      label: m.module,
      detail: `${m.symbol_count} symbols with no documentation`,
      nodeUids: [] as string[],
    })),
    ...report.untested.map((uid) => ({
      type: "untested" as const,
      label: uid.split(":").pop() || uid,
      detail: "Entry point with no test coverage",
      nodeUids: [uid],
    })),
  ];
}

/** Return type for suggest-links; not in shared types since it's endpoint-specific. */
interface CrossRepoLinkSuggestion {
  source: string;
  target: string;
  confidence: number;
  reason: string;
}
