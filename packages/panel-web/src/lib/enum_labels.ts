import type { TFunction } from "i18next";

import type { AgentRunState, AgentRuntimeKind, TicketStatus, WorkflowStage } from "../api/client";
import type { RoundOutcome } from "../api/hub_rest";
import type { ConnectionState } from "../api/sse_store";

export function connectionLabel(state: ConnectionState, t: TFunction): string {
  switch (state) {
    case "live":
      return t("common.live");
    case "connecting":
      return t("common.connecting");
    case "reconnecting":
      return t("common.reconnecting");
    case "idle":
      return t("common.idle");
  }
}

export function workflowStageLabel(stage: WorkflowStage, t: TFunction): string {
  switch (stage) {
    case "discuss":
      return t("shell.stages.discuss");
    case "specify":
      return t("shell.stages.specify");
    case "implement":
      return t("shell.stages.implement");
    case "accept":
      return t("shell.stages.accept");
    case "cancelled":
      return t("shell.stages.cancelled");
  }
}

export function roundOutcomeLabel(outcome: RoundOutcome, t: TFunction): string {
  switch (outcome) {
    case "in_flight":
      return t("workspace.roundTimeline.outcomes.in_flight");
    case "frozen":
      return t("workspace.roundTimeline.outcomes.frozen");
    case "superseded":
      return t("workspace.roundTimeline.outcomes.superseded");
    case "cancelled":
      return t("workspace.roundTimeline.outcomes.cancelled");
  }
}

export function agentRuntimeLabel(kind: AgentRuntimeKind | null | undefined, t: TFunction): string {
  switch (kind) {
    case "pi":
      return t("inbox.runtimes.pi");
    case "opencode":
      return t("inbox.runtimes.opencode");
    case "antigravity":
      return t("inbox.runtimes.antigravity");
    default:
      return t("fleet.unmanaged");
  }
}

export function agentRunStateLabel(state: AgentRunState, t: TFunction): string {
  switch (state) {
    case "starting":
      return t("fleet.states.starting");
    case "running":
      return t("fleet.states.running");
    case "idle":
      return t("fleet.states.idle");
    case "awaiting_human":
      return t("fleet.states.awaiting_human");
    case "completed":
      return t("fleet.states.completed");
    case "failed":
      return t("fleet.states.failed");
    case "aborted":
      return t("fleet.states.aborted");
  }
}

export function ticketStatusLabelI18n(status: TicketStatus, t: TFunction): string {
  switch (status) {
    case "pending":
      return t("dag.status.pending");
    case "ready":
      return t("dag.status.ready");
    case "running":
      return t("dag.status.running");
    case "verifying_ticket":
      return t("dag.status.verifying_ticket");
    case "merging_integration":
      return t("dag.status.merging_integration");
    case "succeeded":
      return t("dag.status.succeeded");
    case "blocked":
      return t("dag.status.blocked");
    case "failed":
      return t("dag.status.failed");
  }
}
