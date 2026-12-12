import { useSymbolQuery } from "../../hooks/useSymbolQuery";
import { useStore } from "../../stores";
import { NodeActionBar } from "../actions/NodeActionBar";
import { Collapsible } from "../shared/Collapsible";
import { KindBadge } from "../shared/KindBadge";
import { NodeNotFound } from "../shared/NodeNotFound";
import { CodePreview } from "./CodePreview";

interface SymbolDetailProps {
  uid: string;
}

export function SymbolDetail({ uid }: SymbolDetailProps) {
  const exploreNode = useStore((s) => s.exploreNode);
  const detailFocus = useStore((s) => s.detailFocus);

  const query = useSymbolQuery(uid);
  const detail = query.detail;

  if (query.status === "loading" || query.status === "idle") {
    return (
      <div className="flex h-full items-center justify-center text-sm text-[var(--color-text-muted)]">
        Loading symbol...
      </div>
    );
  }

  if (query.status === "missing") {
    return <NodeNotFound uid={uid} />;
  }

  if (query.status === "error" || !detail) {
    return (
      <div role="alert" className="flex h-full items-center justify-center p-4 text-sm text-red-500">
        {query.error ?? "Symbol detail is unavailable."}
      </div>
    );
  }

  const { symbol, callers, callees } = detail;
  const refCount = callers.length + callees.length;

  const handleRefClick = (refUid: string, kind: string) => {
    exploreNode(refUid, kind);
  };

  return (
    <div className="flex min-w-0 h-full flex-col overflow-x-hidden overflow-y-auto p-4">
      {detail._federation && <p role="status" className="mb-3 text-xs text-[var(--color-text-muted)]">Upstream result · freshness unknown · read only. Source files and local navigation are unavailable.</p>}
      {/* Top: Identity */}
      <div className="mb-4">
        <div className="mb-1 flex min-w-0 items-start gap-2">
          <KindBadge kind={symbol.kind} />
          <span className="min-w-0 break-all text-sm font-semibold text-[var(--color-text)]">
            {symbol.name}
          </span>
        </div>
        <div className="mb-2 min-w-0 break-all text-xs text-[var(--color-text-muted)]">
          {symbol.file_path}:{symbol.start_line}
        </div>
        {symbol.signature && (
          <pre tabIndex={0} role="region" aria-label="Symbol signature" className="mb-2 overflow-x-auto rounded border border-[var(--color-border)] bg-[var(--color-surface-alt)] p-2 text-xs">
            {symbol.signature}
          </pre>
        )}
        <div className="flex gap-4 text-xs text-[var(--color-text-muted)]">
          <span>PageRank: {(symbol.pagerank_score ?? 0).toFixed(4)}</span>
          <span>
            Refs: {refCount}
          </span>
        </div>
        <NodeActionBar
          node={{ uid: symbol.uid, kind: symbol.kind, label: symbol.name }}
          ids={detail._federation ? ["impact", "copyLink"] : ["open", "explore", "impact", "trace", "path", "related", "ask", "copyLink"]}
          compact
          className="mt-3"
        />
      </div>

      {/* Middle: Callers & Callees */}
      <div className="mb-4 space-y-1">
        <Collapsible
          title="Callers"
          count={callers.length}
          defaultOpen={callers.length > 0}
          active={detailFocus === "related"}
        >
          {callers.length === 0 ? (
            <div className="px-4 py-1 text-[10px] text-[var(--color-text-muted)]">
              No callers.
            </div>
          ) : (
            <ul>
              {callers.map((c) => (
                <li key={c.uid}>
                  <button
                    type="button"
                    onClick={() => handleRefClick(c.uid, c.kind)}
                    className="flex w-full items-center gap-2 px-4 py-1 text-left text-xs text-[var(--color-text)] hover:bg-[var(--color-surface-alt)]"
                  >
                    <KindBadge kind={c.kind} />
                    <span className="min-w-0 flex-1 truncate">{c.name}</span>
                    <span className="shrink-0 text-[10px] text-[var(--color-text-muted)]">
                      {c.file_path.split("/").pop()}
                    </span>
                  </button>
                </li>
              ))}
            </ul>
          )}
        </Collapsible>

        <Collapsible
          title="Callees"
          count={callees.length}
          defaultOpen={callees.length > 0}
          active={detailFocus === "related"}
        >
          {callees.length === 0 ? (
            <div className="px-4 py-1 text-[10px] text-[var(--color-text-muted)]">
              No callees.
            </div>
          ) : (
            <ul>
              {callees.map((c) => (
                <li key={c.uid}>
                  <button
                    type="button"
                    onClick={() => handleRefClick(c.uid, c.kind)}
                    className="flex w-full items-center gap-2 px-4 py-1 text-left text-xs text-[var(--color-text)] hover:bg-[var(--color-surface-alt)]"
                  >
                    <KindBadge kind={c.kind} />
                    <span className="min-w-0 flex-1 truncate">{c.name}</span>
                    <span className="shrink-0 text-[10px] text-[var(--color-text-muted)]">
                      {c.file_path.split("/").pop()}
                    </span>
                  </button>
                </li>
              ))}
            </ul>
          )}
        </Collapsible>
      </div>

      {/* Bottom: Code Preview */}
      <div
        className={
          detailFocus === "source"
            ? "rounded border border-[var(--color-graph-selection)]/40 bg-[var(--color-graph-selection)]/5 p-2"
            : undefined
        }
      >
        <h3 className="mb-1 text-xs font-semibold uppercase tracking-wide text-[var(--color-text-muted)]">
          Source Evidence
        </h3>
        <CodePreview
          symbolUid={symbol.uid}
          filePath={symbol.file_path}
          line={symbol.start_line}
          repoUid={symbol.repo_uid}
          ariaLabel={`Source evidence for ${symbol.name}`}
        />
      </div>
    </div>
  );
}
