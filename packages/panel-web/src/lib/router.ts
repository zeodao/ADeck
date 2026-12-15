/**
 * Lightweight hash router (`hashchange` + `useSyncExternalStore`) for `Brief Workspace`
 * and global workbench views. Zero external router dependencies.
 *
 * @see .scratch/brief-workspace/spec.md §3 (Route Table & redirection rules)
 */
import { useSyncExternalStore } from "react";

import type { AttentionCard, WorkflowStage } from "../api/client";
import type { BriefSummary } from "../api/hub_rest";
import { CARD_OPTION_ACCEPT_AND_MERGE, CARD_OPTION_ACCEPT_AND_TAG } from "../api/hub_rest";

export type WorkspaceStage = Exclude<WorkflowStage, "cancelled">;

export const WORKSPACE_STAGES: readonly WorkspaceStage[] = [
  "discuss",
  "specify",
  "implement",
  "accept",
];

export type Route =
  | { kind: "inbox"; filterBriefId: string | null }
  | { kind: "fleet"; sessionId?: string | null }
  | { kind: "tokens" }
  | { kind: "new-brief"; projectId: string }
  | { kind: "brief-redirect"; projectId: string; briefId: string }
  | {
      kind: "brief-workspace";
      projectId: string;
      briefId: string;
      stage: WorkspaceStage;
      round: number | null;
    };

export interface ParsedHash {
  route: Route;
  /** True when the input hash was empty or unrecognized and fell back to `#/inbox`. */
  isFallback: boolean;
}

const VALID_STAGES = new Set<string>(WORKSPACE_STAGES);

function safeDecode(segment: string): string {
  try {
    return decodeURIComponent(segment);
  } catch {
    return segment;
  }
}

function parsePositiveInt(raw: string | null): number | null {
  if (raw === null || !/^\d+$/.test(raw)) return null;
  const parsed = Number.parseInt(raw, 10);
  return Number.isSafeInteger(parsed) && parsed >= 1 ? parsed : null;
}

/** Parse a `window.location.hash` string into a typed `Route`. */
export function parseHash(hash: string): ParsedHash {
  const withoutHash = hash.startsWith("#") ? hash.slice(1) : hash;
  if (withoutHash === "" || withoutHash === "/") {
    return { route: { kind: "inbox", filterBriefId: null }, isFallback: true };
  }

  const qIndex = withoutHash.indexOf("?");
  const rawPath = qIndex === -1 ? withoutHash : withoutHash.slice(0, qIndex);
  const rawQuery = qIndex === -1 ? "" : withoutHash.slice(qIndex + 1);
  const path = rawPath.endsWith("/") && rawPath.length > 1 ? rawPath.slice(0, -1) : rawPath;
  const query = new URLSearchParams(rawQuery);

  if (path === "/inbox") {
    const briefParam = query.get("brief");
    const filterBriefId = briefParam !== null && briefParam.trim() !== "" ? briefParam : null;
    return { route: { kind: "inbox", filterBriefId }, isFallback: false };
  }
  if (path === "/fleet") {
    const sessionParam = query.get("session");
    const sessionId = sessionParam !== null && sessionParam.trim() !== "" ? sessionParam : null;
    return {
      route: sessionId ? { kind: "fleet", sessionId } : { kind: "fleet" },
      isFallback: false,
    };
  }
  if (path === "/tokens") {
    return { route: { kind: "tokens" }, isFallback: false };
  }

  const segments = path.split("/").filter((s) => s.length > 0);
  if (segments[0] === "p" && segments[1] !== undefined) {
    const projectId = safeDecode(segments[1]);
    if (segments.length === 3 && segments[2] === "new") {
      return { route: { kind: "new-brief", projectId }, isFallback: false };
    }
    if (segments[2] === "b" && segments[3] !== undefined) {
      const briefId = safeDecode(segments[3]);
      if (segments.length === 4) {
        return { route: { kind: "brief-redirect", projectId, briefId }, isFallback: false };
      }
      const maybeStage = segments[4];
      if (segments.length === 5 && maybeStage !== undefined && VALID_STAGES.has(maybeStage)) {
        const stage = maybeStage as WorkspaceStage;
        const round = stage === "specify" ? parsePositiveInt(query.get("round")) : null;
        return {
          route: { kind: "brief-workspace", projectId, briefId, stage, round },
          isFallback: false,
        };
      }
    }
  }

  return { route: { kind: "inbox", filterBriefId: null }, isFallback: true };
}

/** Serialize a `Route` back into a canonical `#/...` hash string. */
export function serializeRoute(route: Route): string {
  switch (route.kind) {
    case "inbox":
      return route.filterBriefId !== null && route.filterBriefId.trim() !== ""
        ? `#/inbox?brief=${encodeURIComponent(route.filterBriefId)}`
        : "#/inbox";
    case "fleet":
      return route.sessionId && route.sessionId.trim() !== ""
        ? `#/fleet?session=${encodeURIComponent(route.sessionId)}`
        : "#/fleet";
    case "tokens":
      return "#/tokens";
    case "new-brief":
      return `#/p/${encodeURIComponent(route.projectId)}/new`;
    case "brief-redirect":
      return `#/p/${encodeURIComponent(route.projectId)}/b/${encodeURIComponent(route.briefId)}`;
    case "brief-workspace": {
      const base = `#/p/${encodeURIComponent(route.projectId)}/b/${encodeURIComponent(route.briefId)}/${route.stage}`;
      if (route.stage === "specify" && route.round !== null) {
        return `${base}?round=${route.round}`;
      }
      return base;
    }
  }
}

export function stageIndex(stage: WorkspaceStage): number {
  return WORKSPACE_STAGES.indexOf(stage);
}

function cardIsStage4(card: AttentionCard): boolean {
  return (
    card.kind === "stage4_sign_off" ||
    card.options.some(
      (option) =>
        option.option_id === CARD_OPTION_ACCEPT_AND_MERGE ||
        option.option_id === CARD_OPTION_ACCEPT_AND_TAG,
    )
  );
}

export interface LastReachedStageContext {
  hasAcceptanceBundle?: boolean;
  cards?: readonly AttentionCard[];
  ticketCount?: number;
}

/**
 * Derive the last reached `WorkspaceStage` tab for a brief.
 *
 * For active briefs, this is `brief.stage` directly.
 * For `cancelled` briefs, follows spec §3 priority:
 * 1. Existing Stage 4 `AcceptanceBundle` or Stage 4 card -> `accept`
 * 2. `stage2_substate === "spec_frozen"` or persisted `tickets` -> `implement`
 * 3. Otherwise -> `specify`
 */
export function lastReachedStage(
  brief: BriefSummary,
  context: LastReachedStageContext = {},
): WorkspaceStage {
  const stage: WorkflowStage = brief.stage ?? "discuss";
  if (stage !== "cancelled") {
    return stage;
  }
  if (
    context.hasAcceptanceBundle === true ||
    (context.cards ?? []).some((card) => card.brief_id === brief.brief_id && cardIsStage4(card))
  ) {
    return "accept";
  }
  if (brief.stage2_substate === "spec_frozen" || (context.ticketCount ?? 0) > 0) {
    return "implement";
  }
  return "specify";
}

const listeners = new Set<() => void>();

function notifyListeners(): void {
  for (const listener of listeners) {
    listener();
  }
}

function getCurrentHash(): string {
  return typeof window === "undefined" ? "#/inbox" : window.location.hash;
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  if (typeof window === "undefined") {
    return () => {
      listeners.delete(listener);
    };
  }
  const onHashChange = (): void => {
    listener();
  };
  window.addEventListener("hashchange", onHashChange);
  return () => {
    listeners.delete(listener);
    window.removeEventListener("hashchange", onHashChange);
  };
}

let cachedHash: string | null = null;
let cachedRoute: Route = { kind: "inbox", filterBriefId: null };

function getSnapshot(): Route {
  const current = getCurrentHash();
  if (current !== cachedHash) {
    cachedHash = current;
    cachedRoute = parseHash(current).route;
  }
  return cachedRoute;
}

function getServerSnapshot(): Route {
  return { kind: "inbox", filterBriefId: null };
}

/** Subscribe to the current parsed hash route. */
export function useRoute(): Route {
  return useSyncExternalStore(subscribe, getSnapshot, getServerSnapshot);
}

/** Navigate to a `Route` or `#/...` hash string, optionally replacing the current history entry. */
export function navigate(to: Route | string, options?: { replace?: boolean }): void {
  if (typeof window === "undefined") return;
  const targetHash = typeof to === "string" ? (to.startsWith("#") ? to : `#${to}`) : serializeRoute(to);
  if (window.location.hash === targetHash) return;
  if (options?.replace) {
    window.history.replaceState(null, "", targetHash);
  } else {
    window.location.hash = targetHash;
  }
  notifyListeners();
}
