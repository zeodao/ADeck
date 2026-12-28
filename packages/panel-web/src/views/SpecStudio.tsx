/**
 * Compatibility wrapper around `Stage1Form` and `SpecifyTab` for direct `SpecStudio` tests.
 */
import "../i18n";
import { FileCode2 } from "lucide-react";
import { useState } from "react";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";

import type { PanelClient } from "../api/client";
import {
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_CONTINUE_GRILL,
  CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
  CARD_OPTION_FINISH_GRILL,
  CARD_OPTION_REFINE_MCP_SOLUTION,
  CARD_OPTION_REJECT_AND_RE_EXPLORE,
  CARD_OPTION_RETRY_MCP,
  CARD_OPTION_RETRY_STAGE2_SESSION,
  type BriefSummary,
} from "../api/hub_rest";
import type { SseStore } from "../api/sse_store";
import { selectOpenCards } from "../api/sse_store";
import { AlertBanner } from "../components/ui";
import {
  SpecifyTab,
  Stage1Form,
  realityCheckCounts,
  validateTicketDag,
} from "../components/workspace";
import { isBriefArchived } from "../lib/brief_archive";
import { usePanelState } from "../lib/use_panel_state";

export {
  CARD_OPTION_APPROVE_AND_FREEZE,
  CARD_OPTION_CONTINUE_GRILL,
  CARD_OPTION_DEGRADE_TO_SINGLE_PROPOSAL,
  CARD_OPTION_FINISH_GRILL,
  CARD_OPTION_REFINE_MCP_SOLUTION,
  CARD_OPTION_REJECT_AND_RE_EXPLORE,
  CARD_OPTION_RETRY_MCP,
  CARD_OPTION_RETRY_STAGE2_SESSION,
  realityCheckCounts,
  validateTicketDag,
};

export interface SpecStudioProps {
  client: PanelClient;
  store: SseStore;
  projectId: string;
  briefId?: string | null;
  now?: () => number;
}

export function SpecStudio({
  client,
  store,
  projectId,
  briefId = null,
  now = () => Date.now(),
}: SpecStudioProps): ReactElement {
  const { t } = useTranslation();
  const state = usePanelState(store);
  const [frozen, setFrozen] = useState<BriefSummary | null>(null);

  const activeBriefId = frozen?.brief_id ?? briefId;
  const summary =
    activeBriefId === null
      ? null
      : (state.briefsById[activeBriefId] ??
        state.archivedBriefsById?.[activeBriefId] ??
        (frozen?.brief_id === activeBriefId ? frozen : null));
  const project = state.projectsById[projectId] ?? null;

  return (
    <section className="space-y-5" aria-labelledby="spec-studio-title">
      <header className="flex items-center gap-2">
        <FileCode2 className="size-5 text-accent" strokeWidth={1.75} aria-hidden="true" />
        <h1 id="spec-studio-title" className="text-xl font-semibold tracking-tight text-ink m-0">
          {t("spec.title")}
        </h1>
      </header>

      {activeBriefId !== null && summary === null ? (
        <AlertBanner tone="info" liveRole="status" data-testid="brief-pending">
          {t("spec.briefPendingPrefix")}{" "}
          <code className="font-mono-tabular text-xs">{activeBriefId}</code>.{" "}
          {t("spec.briefPendingSuffix")}
        </AlertBanner>
      ) : summary === null || activeBriefId === null ? (
        <Stage1Form
          client={client}
          projectId={projectId}
          facts={project?.baseline_facts ?? null}
          now={now}
          onFrozen={setFrozen}
          onRefreshBaseline={() => store.refreshProjectsNow()}
        />
      ) : (
        <SpecifyTab
          client={client}
          brief={summary}
          round={state.roundsByBriefId[activeBriefId] ?? null}
          cards={selectOpenCards(state).filter((card) => card.brief_id === activeBriefId)}
          specQueries={state.specQueriesByBriefId[activeBriefId] ?? []}
          readOnly={isBriefArchived(summary) || summary.stage === "cancelled"}
        />
      )}
    </section>
  );
}
