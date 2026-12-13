import { useEffect, useRef } from "react";
import { useStore } from "../stores";
import type { GraphMode } from "../api/types";
import { resolveNoteChildSelection } from "../api/kinds";
import type { ActiveLens, RepresentationMode } from "../api/p1Types";
import { parseOverviewKind } from "../stores/graphSlice";
import { ENGINE_MODE } from "../engine/wasmEngine";
import {
  DEFAULT_IMPACT_CONFIDENCE,
  DEFAULT_IMPACT_DEPTH,
} from "../stores/sceneSlice";

const graphModes: GraphMode[] = [
  "overview",
  "context",
  "impact",
  "repos",
  "features",
  "local",
];
const activeLenses: ActiveLens[] = [
  "overview",
  "context",
  "search",
  "impact",
  "trace",
  "path",
  "rationale",
  "freshness",
  "unsupported",
];
const representationModes: RepresentationMode[] = [
  "graph",
  "list",
  "table",
  "matrix",
  "json",
];

// Params that make a URL a scene deep link (as opposed to a bare `/`).
const NAVIGATION_PARAMS = ["seeds", "mode", "workspace", "node", "kind", "lens"];

function validGraphMode(value: string | null): GraphMode | null {
  return value && graphModes.includes(value as GraphMode)
    ? (value as GraphMode)
    : null;
}

function validLens(value: string | null): ActiveLens | null {
  return value && activeLenses.includes(value as ActiveLens)
    ? (value as ActiveLens)
    : null;
}

function validRepresentation(value: string | null): RepresentationMode | null {
  return value && representationModes.includes(value as RepresentationMode)
    ? (value as RepresentationMode)
    : null;
}

function graphModeForLens(lens: ActiveLens): GraphMode | null {
  if (lens === "overview" || lens === "context" || lens === "impact") {
    return lens;
  }
  return null;
}

function parseNumberParam(value: string | null): number | undefined {
  if (!value) return undefined;
  const parsed = Number(value);
  return Number.isFinite(parsed) ? parsed : undefined;
}

export function useDeepLink() {
  const seeds = useStore((s) => s.seeds);
  const graphMode = useStore((s) => s.graphMode);
  const activeWorkspaceId = useStore((s) => s.activeWorkspaceId);
  const selectedNodeId = useStore((s) => s.selectedNodeId);
  const selectedNodeKind = useStore((s) => s.selectedNodeKind);
  const overviewKind = useStore((s) => s.overviewKind);
  const activeLens = useStore((s) => s.activeLens);
  const representationMode = useStore((s) => s.representationMode);
  const impactDepth = useStore((s) => s.impactDepth);
  const impactConfidence = useStore((s) => s.impactConfidence);
  const setSeeds = useStore((s) => s.setSeeds);
  const setGraphMode = useStore((s) => s.setGraphMode);
  const setActiveWorkspaceId = useStore((s) => s.setActiveWorkspaceId);
  const selectNode = useStore((s) => s.selectNode);
  const setActiveLens = useStore((s) => s.setActiveLens);
  const setRepresentationMode = useStore((s) => s.setRepresentationMode);
  const initializedRef = useRef(false);
  const skipNextWriteRef = useRef(false);

  // On mount: read URL params and apply to store
  useEffect(() => {
    if (initializedRef.current) return;
    initializedRef.current = true;

    const params = new URLSearchParams(window.location.search);
    skipNextWriteRef.current = params.toString().length > 0;
    const seedParam = params.get("seeds");
    const modeParam = params.get("mode");
    const workspaceParam = params.get("workspace");
    const nodeParam = params.get("node");
    const kindParam = params.get("kind");
    const lensParam = validLens(params.get("lens"));
    const representationParam = validRepresentation(
      params.get("representation") ?? params.get("view"),
    );

    if (seedParam) {
      setSeeds(seedParam.split(",").filter(Boolean));
    }
    if (workspaceParam) {
      setActiveWorkspaceId(workspaceParam);
    }
    // A heading or section uid opens the note that owns it (nw-f5v6).
    const nodeTarget = nodeParam ? resolveNoteChildSelection(nodeParam, kindParam) : null;
    if (nodeParam && nodeTarget) {
      selectNode(nodeTarget.uid, nodeTarget.kind);
    } else if (kindParam) {
      // Without a node, `kind` narrows the Overview landmarks (nw-595).
      const overviewKindParam = parseOverviewKind(kindParam);
      if (overviewKindParam) {
        useStore.getState().setOverviewKind(overviewKindParam);
      } else {
        useStore.getState().notify({
          kind: "warning",
          title: "Unsupported kind filter",
          message: `kind=${kindParam} needs a node; Overview filters by repo, note, service, or symbol.`,
        });
      }
    }
    if (representationParam) {
      setRepresentationMode(representationParam);
    } else if (NAVIGATION_PARAMS.some((name) => params.has(name))) {
      // A deep link describes a whole scene: with no representation it means
      // the graph, not whatever mode the last session left in storage (nw-571).
      setRepresentationMode("graph");
    }
    const depthParam = parseNumberParam(params.get("depth"));
    const confidenceParam = parseNumberParam(params.get("confidence"));
    if (depthParam !== undefined || confidenceParam !== undefined) {
      useStore.getState().setImpactFilters({
        depth: depthParam,
        confidence: confidenceParam,
      });
    }
    if (lensParam) {
      setActiveLens({
        lens: lensParam,
        label: lensParam.charAt(0).toUpperCase() + lensParam.slice(1),
        targetUid: nodeTarget?.uid ?? nodeParam,
        workspaceId: workspaceParam,
      });
      const modeFromLens = graphModeForLens(lensParam);
      if (modeFromLens) {
        setGraphMode(modeFromLens);
      }
    }
    const validMode = validGraphMode(modeParam);
    if (validMode) {
      setGraphMode(validMode);
    }
    if (nodeParam) {
      // Frame the linked node once its scene is loaded (nw-572); after the
      // mode is set, since a mode change resets the fit target.
      useStore.getState().requestCameraFit([nodeTarget?.uid ?? nodeParam]);
    }
  }, [
    selectNode,
    setActiveLens,
    setActiveWorkspaceId,
    setGraphMode,
    setRepresentationMode,
    setSeeds,
  ]);

  // On state change: update URL
  useEffect(() => {
    if (!initializedRef.current) return;
    if (skipNextWriteRef.current) {
      skipNextWriteRef.current = false;
      return;
    }

    const params = new URLSearchParams();
    // The engine is fixed for the page's lifetime; keep it in the address
    // bar so a reload or shared link stays on the same engine (nw-570).
    if (ENGINE_MODE === "wasm") params.set("engine", "wasm");
    if (seeds.length > 0) params.set("seeds", seeds.join(","));
    if (graphMode !== "overview") params.set("mode", graphMode);
    if (activeWorkspaceId !== "all") params.set("workspace", activeWorkspaceId);
    if (selectedNodeId) params.set("node", selectedNodeId);
    if (selectedNodeId && selectedNodeKind) {
      params.set("kind", selectedNodeKind);
    } else if (!selectedNodeId && overviewKind) {
      params.set("kind", overviewKind);
    }
    if (activeLens.lens !== "overview") params.set("lens", activeLens.lens);
    if (representationMode !== "graph") {
      params.set("representation", representationMode);
    }
    if (impactDepth !== DEFAULT_IMPACT_DEPTH) {
      params.set("depth", String(impactDepth));
    }
    if (impactConfidence !== DEFAULT_IMPACT_CONFIDENCE) {
      params.set("confidence", String(impactConfidence));
    }

    const url = params.toString()
      ? `${window.location.pathname}?${params}`
      : window.location.pathname;

    window.history.replaceState(null, "", url);
  }, [
    activeLens,
    activeWorkspaceId,
    graphMode,
    impactConfidence,
    impactDepth,
    overviewKind,
    representationMode,
    seeds,
    selectedNodeId,
    selectedNodeKind,
  ]);
}
