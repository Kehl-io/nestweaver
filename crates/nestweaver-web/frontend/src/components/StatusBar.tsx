import { useEffect, useState } from "react";
import { api } from "../api/client";
import { useStore } from "../stores";
import { useLiveUpdates } from "../sse/useLiveUpdates";
import { useWasmEngine } from "../hooks/useWasmEngine";
import type { BrainStatus, Repo } from "../api/types";
import { WorkspaceStatusChip } from "./workspace/WorkspaceStatusChip";

export function StatusBar() {
  useLiveUpdates();
  const wasm = useWasmEngine();

  const [status, setStatus] = useState<BrainStatus | null>(null);
  const [repos, setRepos] = useState<Repo[]>([]);
  const graphEpoch = useStore((s) => s.graphEpoch);
  const mode = useStore((s) => s.graphMode);
  const sseConnected = useStore((s) => s.sseConnected);
  const selectedWorkspace = useStore((s) => s.selectedWorkspace());
  const sceneMetadata = useStore((s) => s.sceneMetadata);

  useEffect(() => {
    let cancelled = false;
    const current = () => !cancelled && useStore.getState().graphEpoch === graphEpoch;
    api.brainStatus().then((value) => { if (current()) setStatus(value); }).catch((error) => {
      if (!current()) return;
      useStore.getState().notify({
        kind: "error",
        title: "Status unavailable",
        message: error instanceof Error ? error.message : "Brain status request failed",
      });
    });
    api.repos().then((value) => { if (current()) setRepos(value); }).catch((error) => {
      if (!current()) return;
      useStore.getState().notify({
        kind: "error",
        title: "Repos unavailable",
        message: error instanceof Error ? error.message : "Repository request failed",
      });
    });
    return () => { cancelled = true; };
  }, [graphEpoch]);

  const repoCount = selectedWorkspace?.counts.repo_count ?? repos.length;
  const vaultCount = selectedWorkspace?.counts.vault_count ?? status?.vault_count;
  const noteCount = selectedWorkspace?.counts.note_count ?? status?.note_count;

  return (
    <footer data-testid="status-bar" className="flex min-h-6 shrink-0 flex-wrap items-center gap-x-3 gap-y-0.5 border-t border-[var(--color-border)] px-2 py-0.5 text-xs whitespace-nowrap text-[var(--color-text-muted)] sm:h-6 sm:flex-nowrap sm:overflow-hidden sm:px-4 sm:py-0">
      <WorkspaceStatusChip
        workspace={selectedWorkspace}
        metadata={sceneMetadata}
      />
      <span>{repoCount} repo{repoCount !== 1 ? "s" : ""}</span>
      {vaultCount != null && (
        <span>{vaultCount} vault{vaultCount !== 1 ? "s" : ""}</span>
      )}
      {noteCount != null && (
        <span>{noteCount} note{noteCount !== 1 ? "s" : ""}</span>
      )}
      <span
        className={
          sseConnected
            ? "text-[var(--color-status-ok)]"
            : "text-[var(--color-text-muted)]"
        }
      >
        {sseConnected ? "● Live" : "○ Static"}
      </span>
      <span
        role="status"
        aria-label="Graph engine"
        data-syncs={wasm.syncs}
        className={
          wasm.mode === "wasm" && wasm.status === "ready"
            ? "text-[var(--color-graph-selection)]"
            : wasm.status === "error"
              ? "text-amber-400"
              : "text-[var(--color-text-muted)]"
        }
        title={
          wasm.mode === "server"
            ? "Graph algorithms run on the server."
            : wasm.status === "ready"
              ? `WASM snapshot loaded: ${wasm.nodeCount} nodes, ${wasm.edgeCount} edges. Queries run on the server.`
              : wasm.status === "error"
                ? `WASM failed: ${wasm.error ?? "unknown error"}`
                : "WASM: downloading the graph snapshot"
        }
      >
        {wasm.mode === "server"
          ? "Engine: server"
          : wasm.status === "ready"
            // nw-752: the module has a snapshot; nothing calls wasmPpr.
            ? `Engine: server · WASM snapshot (${wasm.nodeCount}n)`
            : wasm.status === "error"
              ? "Engine: WASM · failed"
              : "Engine: WASM · loading…"}
      </span>
      <span className="ml-auto capitalize">{mode}</span>
    </footer>
  );
}
