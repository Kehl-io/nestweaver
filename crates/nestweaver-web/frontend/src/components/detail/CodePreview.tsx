import { useEffect, useState } from "react";
import { fetchSource } from "../../api/nodeQueries";
import { ambiguousCandidates, sourceErrorText } from "../../api/source";
import { fetchSymbol } from "../../api/symbolQuery";
import type { SourceResponse } from "../../api/types";
import { useStore } from "../../stores";
import { RepoPicker } from "./RepoPicker";

interface CodePreviewProps {
  /** Symbol identity whose current metadata must validate these coordinates. Omit for literal file previews. */
  symbolUid?: string;
  filePath: string;
  line: number;
  context?: number;
  ariaLabel?: string;
  /** Repo whose copy of `filePath` to show; required when several repos index it (nw-683). */
  repoUid?: string;
  /**
   * Called when the path is ambiguous and the user picks a repo (nw-683).
   * A parent that also filters other data by repo handles the pick; without
   * it the preview keeps the choice itself.
   */
  onPickRepo?: (repoUid: string, candidates: string[]) => void;
}

interface LocalPick {
  symbolUid?: string;
  workspaceId: string;
  filePath: string;
  repo: string;
  candidates: string[];
}

export function CodePreview({
  symbolUid,
  filePath,
  line,
  context = 10,
  ariaLabel,
  repoUid,
  onPickRepo,
}: CodePreviewProps) {
  const graphEpoch = useStore((s) => s.graphEpoch);
  const workspaceId = useStore((s) => s.activeWorkspaceId);
  const [source, setSource] = useState<SourceResponse | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [candidates, setCandidates] = useState<string[] | null>(null);
  // A pick applies only to its path, workspace and source identity.
  const [localPick, setLocalPick] = useState<LocalPick | null>(null);
  const pick = localPick?.filePath === filePath && localPick.workspaceId === workspaceId &&
    localPick.symbolUid === symbolUid
    ? localPick : null;
  const effectiveRepo = pick?.repo ?? repoUid;

  useEffect(() => {
    const controller = new AbortController();
    const current = () => !controller.signal.aborted &&
      useStore.getState().graphEpoch === graphEpoch &&
      useStore.getState().activeWorkspaceId === workspaceId;
    setSource(null);
    setError(null);
    setCandidates(null);
    const load = async () => {
      if (symbolUid !== undefined) {
        // Parents may retain old metadata while its shared query refreshes.
        // Never read a new file body using coordinates from that older query.
        const detail = await fetchSymbol(symbolUid);
        if (detail._federation?.source_available === false) {
          if (current()) setError("Remote source files are unsupported; indexed symbol metadata and impact remain available.");
          return;
        }
        const { symbol } = detail;
        if (!current()) return;
        if (symbol.uid !== symbolUid || symbol.file_path !== filePath ||
          symbol.start_line !== line || !symbol.repo_uid || symbol.repo_uid !== effectiveRepo) {
          setError("Source evidence is unavailable for the selected symbol.");
          return;
        }
      }
      if (!current()) return;
      return fetchSource(filePath, line, context, controller.signal, effectiveRepo);
    };
    load()
      .then((data) => {
        if (data && current()) setSource(data);
      })
      .catch((e: unknown) => {
        if (current()) {
          setError(sourceErrorText(e, filePath, `Source not available: ${filePath}:${line}`));
          setCandidates(ambiguousCandidates(e));
        }
      });
    return () => controller.abort();
    // A committed index can change the body while all source coordinates stay
    // identical. Layout-only graphVersion changes must not invalidate source.
  }, [symbolUid, context, filePath, line, effectiveRepo, graphEpoch, workspaceId]);

  const handlePick = (uid: string, options: string[]) => {
    if (onPickRepo) onPickRepo(uid, options);
    else setLocalPick({ symbolUid, workspaceId, filePath, repo: uid, candidates: options });
  };

  if (error && candidates) {
    return (
      <RepoPicker
        filePath={filePath}
        candidates={candidates}
        onPick={(uid) => handlePick(uid, candidates)}
      />
    );
  }

  const picker = pick ? (
    <div className="mb-2">
      <RepoPicker
        filePath={filePath}
        candidates={pick.candidates}
        selected={pick.repo}
        onPick={(uid) => handlePick(uid, pick.candidates)}
      />
    </div>
  ) : null;

  if (error) {
    // nw-683: keep the picker mounted so a failed local pick can be changed
    // rather than dead-ending on the error text.
    return (
      <>
        {picker}
        <div className="rounded border border-[var(--color-border)] bg-[var(--color-surface-alt)] px-3 py-2 text-xs text-[var(--color-text-muted)]">
          {error}
        </div>
      </>
    );
  }

  if (!source || !source.lines) {
    return (
      <>
        {picker}
        <div className="rounded border border-[var(--color-border)] bg-[var(--color-surface-alt)] px-3 py-2 text-xs text-[var(--color-text-muted)]">
          Loading source...
        </div>
      </>
    );
  }

  const startLine = source.start_line ?? 1;

  return (
    <>
      {picker}
      <div
        className="overflow-x-auto rounded border border-[var(--color-border)] bg-[var(--color-surface-alt)]"
        role="region"
        tabIndex={0}
        aria-label={ariaLabel ?? `Source preview for ${filePath}:${line}`}
      >
        <pre className="text-xs leading-5">
          <code>
          {source.lines.map((content, i) => {
            const lineNum = startLine + i;
            const isTarget = lineNum === line;
            return (
              <span
                key={lineNum}
                aria-current={isTarget ? "true" : undefined}
                className={`block min-w-max ${isTarget ? "bg-yellow-500/20" : ""}`}
              >
                <span className="inline-block w-10 select-none pr-2 text-right text-[var(--color-text-muted)]">
                  {lineNum}
                </span>
                <span>{content}</span>
              </span>
            );
          })}
          </code>
        </pre>
      </div>
    </>
  );
}
