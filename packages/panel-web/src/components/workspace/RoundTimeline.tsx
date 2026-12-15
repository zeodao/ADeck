import { CheckCircle2, Clock, GitCommitHorizontal, History, XCircle } from "lucide-react";
import { useEffect, useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { PanelClient, Stage2SubState, WorkflowStage } from "../../api/client";
import type { RoundOutcome, RoundSummary } from "../../api/hub_rest";
import { navigate } from "../../lib/router";
import { Badge, type BadgeTone } from "../ui";

export interface RoundTimelineProps {
  client: PanelClient;
  projectId: string;
  briefId: string;
  activeRound: number;
  viewingRound: number | null;
  substate: Stage2SubState;
  briefStage: WorkflowStage;
  refreshToken?: number;
}

const OUTCOME_TONE: Record<RoundOutcome, BadgeTone> = {
  in_flight: "info",
  frozen: "success",
  superseded: "neutral",
  cancelled: "danger",
};

const OUTCOME_KEY: Record<
  RoundOutcome,
  | "workspace.roundTimeline.outcomes.in_flight"
  | "workspace.roundTimeline.outcomes.frozen"
  | "workspace.roundTimeline.outcomes.superseded"
  | "workspace.roundTimeline.outcomes.cancelled"
> = {
  in_flight: "workspace.roundTimeline.outcomes.in_flight",
  frozen: "workspace.roundTimeline.outcomes.frozen",
  superseded: "workspace.roundTimeline.outcomes.superseded",
  cancelled: "workspace.roundTimeline.outcomes.cancelled",
};

const DECISION_KEY: Record<
  string,
  | "workspace.roundTimeline.decisions.reject_and_re_explore"
  | "workspace.roundTimeline.decisions.refine_mcp_solution"
  | "workspace.roundTimeline.decisions.approve_and_freeze"
> = {
  reject_and_re_explore: "workspace.roundTimeline.decisions.reject_and_re_explore",
  refine_mcp_solution: "workspace.roundTimeline.decisions.refine_mcp_solution",
  approve_and_freeze: "workspace.roundTimeline.decisions.approve_and_freeze",
};

/**
 * Proposal Round timeline shown inside `SpecifyTab` below `Stage2Stepper`.
 * Collapses to a compact single-line summary when only 1 round exists.
 */
export function RoundTimeline({
  client,
  projectId,
  briefId,
  activeRound,
  viewingRound,
  substate,
  briefStage,
  refreshToken = 0,
}: RoundTimelineProps): ReactElement | null {
  const { t } = useTranslation();
  const [rounds, setRounds] = useState<RoundSummary[]>([]);

  useEffect(() => {
    let cancelled = false;
    void (async () => {
      try {
        const reply = await client.listRounds(briefId);
        if (!cancelled) setRounds(reply.rounds);
      } catch {
        // Keep existing list on transient errors or 404 in older mocks.
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [client, briefId, activeRound, substate, briefStage, refreshToken]);

  if (rounds.length === 0) return null;

  const currentRound = viewingRound ?? activeRound;

  if (rounds.length === 1) {
    const only = rounds[0];
    if (only === undefined) return null;
    return (
      <div
        data-testid="round-timeline-compact"
        className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-border-subtle bg-elevated/50 px-3 py-1.5 text-xs text-ink-secondary"
      >
        <div className="flex items-center gap-2">
          <History className="size-3.5 text-accent shrink-0" strokeWidth={1.75} aria-hidden="true" />
          <span className="font-medium text-ink">
            {t("workspace.roundTimeline.roundLabel", { round: only.round })}
          </span>
          <Badge tone={OUTCOME_TONE[only.outcome]} className="px-1.5 py-0 text-2xs">
            {t(OUTCOME_KEY[only.outcome])}
          </Badge>
          {only.head_commit_sha && (
            <code className="font-mono-tabular text-2xs text-ink-muted">
              {only.head_commit_sha.slice(0, 7)}
            </code>
          )}
        </div>
        <span className="font-mono-tabular text-2xs text-ink-muted">
          {t("workspace.roundTimeline.qaCount", { count: only.qa_count })}
        </span>
      </div>
    );
  }

  return (
    <section
      aria-label={t("workspace.roundTimeline.heading")}
      data-testid="round-timeline"
      className="space-y-1.5"
    >
      <div className="flex items-center gap-1.5 text-xs font-semibold text-ink-secondary">
        <History className="size-3.5 text-accent" strokeWidth={1.75} aria-hidden="true" />
        <span>{t("workspace.roundTimeline.heading")}</span>
      </div>

      <ol className="m-0 flex list-none items-stretch gap-2 overflow-x-auto p-0 pb-1">
        {rounds.map((item) => {
          const isSelected = item.round === currentRound;
          const decisionKey = item.decision !== null ? DECISION_KEY[item.decision] : undefined;
          const decisionText =
            decisionKey !== undefined ? t(decisionKey) : item.decision;

          return (
            <li key={item.round} className="flex-none">
              <button
                type="button"
                data-testid={`round-node-${item.round}`}
                aria-current={isSelected ? "step" : undefined}
                onClick={() =>
                  navigate({
                    kind: "brief-workspace",
                    projectId,
                    briefId,
                    stage: "specify",
                    round: item.round === activeRound ? null : item.round,
                  })
                }
                className={`flex flex-col items-start gap-1 rounded-lg border px-3 py-2 text-left text-xs transition-colors cursor-pointer min-w-[160px] ${
                  isSelected
                    ? "border-accent bg-accent-soft text-ink"
                    : "border-border-subtle bg-panel text-ink-secondary hover:border-border-strong hover:text-ink"
                }`}
              >
                <div className="flex w-full items-center justify-between gap-2">
                  <span className="inline-flex items-center gap-1 font-semibold text-ink">
                    {item.outcome === "frozen" ? (
                      <CheckCircle2 className="size-3.5 text-success" strokeWidth={2} aria-hidden="true" />
                    ) : item.outcome === "cancelled" ? (
                      <XCircle className="size-3.5 text-danger" strokeWidth={2} aria-hidden="true" />
                    ) : (
                      <Clock className="size-3.5 text-info" strokeWidth={2} aria-hidden="true" />
                    )}
                    <span>{t("workspace.roundTimeline.roundLabel", { round: item.round })}</span>
                  </span>
                  <Badge tone={OUTCOME_TONE[item.outcome]} className="px-1.5 py-0 text-2xs">
                    {t(OUTCOME_KEY[item.outcome])}
                  </Badge>
                </div>

                <div className="flex flex-wrap items-center gap-2 text-2xs text-ink-muted">
                  {item.head_commit_sha && (
                    <span className="inline-flex items-center gap-0.5 font-mono-tabular">
                      <GitCommitHorizontal className="size-3" aria-hidden="true" />
                      {item.head_commit_sha.slice(0, 7)}
                    </span>
                  )}
                  <span className="font-mono-tabular">
                    {t("workspace.roundTimeline.qaCount", { count: item.qa_count })}
                  </span>
                </div>

                {decisionText !== null && (
                  <div className="truncate max-w-[200px] text-2xs text-ink-secondary">
                    {decisionText}
                  </div>
                )}
              </button>
            </li>
          );
        })}
      </ol>
    </section>
  );
}
