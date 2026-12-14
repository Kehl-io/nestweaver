export interface SymbolCandidate {
  federation_source?: string;
  uid: string;
  name: string;
  kind: string;
  file_path: string;
  start_line: number;
  /**
   * Repo the symbol belongs to. Sent by /symbols/top (groups files by repo)
   * and /symbols/file (names the repo of a path several repos index).
   */
  repo_uid?: string;
}

export interface Symbol {
  uid: string;
  name: string;
  kind: string;
  repo_uid: string;
  file_path: string;
  start_line: number;
  signature: string | null;
  summary: string | null;
  pagerank_score: number;
}

export interface FederationDetail { source: string; freshness: string; read_only: boolean; source_available?: boolean; }

export interface SymbolDetail {
  _federation?: FederationDetail;
  symbol: Symbol;
  callers: Symbol[];
  callees: Symbol[];
}

export interface ContextNode {
  uid: string;
  name: string;
  kind: string;
  file_path: string;
  start_line: number;
  signature: string | null;
  relevance: number;
}

export interface ContextResult {
  seeds: ContextNode[];
  connected: ContextNode[];
  cross_repo_links: CrossRepoLink[];
}

export interface CrossRepoLink {
  package: string;
  link_type: string;
  confidence: number;
}

export interface BrainNode {
  uid: string;
  kind: string;
  title: string;
  location: string;
  relevance: number;
  /** Normalized betweenness for the scene's top bridges (absent otherwise) */
  bridge_score?: number;
}

export interface BrainContextResult {
  seeds: BrainNode[];
  connected: BrainNode[];
  unresolved_seeds: string[];
  edges?: ContextEdge[];
  graph_meta?: ContextGraphMeta;
  _meta?: import("./p1Types").SceneMetadata;
}

export interface ContextEdge {
  source: string;
  target: string;
  edge_type: string;
  confidence: number | null;
  evidence: string | null;
}

export interface ContextGraphMeta {
  generation: number;
  node_limit: number;
  edge_limit: number;
  omitted_nodes: number;
  omitted_edges: number;
  edge_count_relation: "eq" | "gte";
  truncated: boolean;
  edge_scope: "returned_nodes";
}

export interface OverviewCounts {
  project_count: number;
  repo_count: number;
  service_count: number;
  vault_count: number;
  note_count: number;
  symbol_count: number;
  gap_count: number;
}

export interface OverviewLandmark {
  uid: string;
  kind: string;
  label: string;
  location: string;
  score: number;
  reason: string;
  /** Normalized betweenness for the scene's top bridges (absent otherwise) */
  bridge_score?: number;
}

export interface OverviewGap {
  kind: string;
  label: string;
  detail: string;
}

export interface OverviewResponse {
  upstream_repositories?: Array<{
    source: string;
    status: string;
    indexed_repositories: number | null;
  }>;
  counts: OverviewCounts;
  landmarks: OverviewLandmark[];
  start_here: OverviewLandmark[];
  gaps: OverviewGap[];
}

export interface Repo {
  uid: string;
  url: string;
  /** Display name override; absent when the server derives it from `url`. */
  name?: string;
  indexed_sha: string | null;
  staleness_commits_behind: number;
  instance_id: string;
}

export interface Service {
  uid: string;
  name: string;
  repo_uid: string;
  summary: string | null;
}

export interface Vault {
  uid: string;
  name: string;
  root_path: string;
  instance_id: string;
  /** True note count for the vault (nw-648); absent from older servers. */
  note_count?: number;
}

/** One page of `/api/v1/brain/notes` plus the filter's total (nw-648). */
export interface NotesPage {
  notes: Note[];
  /** Notes matching the filter, from `X-Total-Count`; null if not sent. */
  total: number | null;
  /**
   * Cursor for the next page, from `X-Next-After`; null at the end. Computed
   * server-side before corrupt rows are dropped, so a short page with a
   * cursor is NOT the end of the vault.
   */
  nextAfter: string | null;
}

export interface Note {
  uid: string;
  vault_uid: string;
  file_path: string;
  title: string;
  note_kind: string;
  word_count: number;
  pagerank_score: number;
}

export interface Heading {
  uid: string;
  note_uid: string;
  level: number;
  text: string;
  slug: string;
  start_line: number;
  end_line: number;
}

export interface Section {
  uid: string;
  note_uid: string;
  heading_uid: string | null;
  start_line: number;
  end_line: number;
  word_count: number;
  pagerank_score: number;
}

export interface Tag {
  uid: string;
  vault_uid: string;
  name: string;
}

export interface BacklinkRow {
  source_note_uid: string;
  source_note_title: string;
  source_note_path: string;
  source_section_uid: string;
  confidence: number;
  display: string | null;
}

export interface SearchHit {
  federation_source?: string;
  uid: string;
  kind: string;
  title: string;
  file_path?: string;
  vault_uid: string;
  /** Owning note of a heading or section hit; a note hit carries its own uid. */
  note_uid?: string;
  score: number;
}

export interface ImpactNode {
  uid: string;
  name: string;
  file_path: string;
  start_line: number;
  edge_type: string;
  confidence: number;
  depth: number;
}

export interface FlowNode {
  uid: string;
  name: string;
  file_path: string;
  depth: number;
  children: FlowNode[];
}

export interface PathEdge {
  type: string;
  confidence: number;
}

export interface PathResult {
  nodes: string[];
  edges: PathEdge[];
  length: number;
}

export interface SourceResponse {
  file: string;
  /** Uid of the repo whose copy of `file` was served. */
  repo?: string;
  start_line?: number;
  end_line?: number;
  lines?: string[];
  total_lines?: number;
}

export interface BrainStatus {
  vault_count: number;
  note_count: number;
  heading_count: number;
  section_count: number;
  tag_count: number;
  wikilink_count: number;
  cross_domain_count: number;
}

export interface NoteDetail {
  _federation?: FederationDetail;
  note: Note;
  headings: Heading[];
  sections: Section[];
  body: string;
}

export interface UnlinkedMention {
  note_uid: string;
  title: string;
  path: string;
  snippet: string;
}

export interface Perspective {
  id: string;
  name: string;
  config: Record<string, unknown>;
}

export interface GapReport {
  undocumented: { module: string; symbol_count: number }[];
  untested: string[];
  disconnected_pairs: {
    community_a: string;
    community_b: string;
    similarity: number;
  }[];
}

export type GraphMode =
  "overview" | "context" | "impact" | "repos" | "features" | "local";
export type ScopeFilter = "all" | "code_only" | "notes_only";
