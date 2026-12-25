import type { WorkflowStage } from "../api/client";
import type { AcceptanceBundle, PanelClient } from "../api/client";
import type { BriefSummary } from "../api/hub_rest";
import { useState, type ReactElement } from "react";
import type { SseStore } from "../api/sse_store";
import { selectOpenCards } from "../api/sse_store";
import { Stage4Review } from "../components/dag";
import {
  AlertBanner,
  ArchiveBriefButton,
  ArchiveBriefDialog,
  ArchiveBriefErrorBanner,
  Badge,
  type BadgeTone,
  CancelBriefButton,
  CancelBriefDialog,
  CancelBriefFeedback,
  useArchiveBrief,
  useCancelBrief,
} from "../components/ui";
import { isBriefArchivable } from "../lib/brief_archive";
import {
  DiscussReadOnlyView,
  SpecifyTab,
  Stage1Form,
  StageStepper,
} from "../components/workspace";
import { lastReachedStage, navigate, stageIndex, type WorkspaceStage } from "../lib/router";
import { usePanelState } from "../lib/use_panel_state";
import { isStage4OfferCard } from "./AttentionInbox";
import { PipelineDagBoard } from "./PipelineDagBoard";
import { useTranslation } from "react-i18next";

export interface BriefWorkspaceProps {
  client: PanelClient;
  store: SseStore;
  projectId: string;
  briefId: string | null;
  stage: WorkspaceStage;
  round?: number | null;
  bundle: AcceptanceBundle | null;
  briefOverride?: BriefSummary | undefined;
  onBriefCreated?: (brief: BriefSummary) => void;
  onBriefArchived?: (briefId: string) => void;
  now?: () => number;
}

const STAGE_BADGE_TONE: Record<WorkflowStage, BadgeTone> = {
  discuss: "neutral",
  specify: "accent",
  implement: "info",
  accept: "success",
  cancelled: "danger",
};

const STAGE_LABEL_KEY: Record<
  WorkflowStage,
  | "shell.stages.discuss"
  | "shell.stages.specify"
  | "shell.stages.implement"
  | "shell.stages.accept"
  | "shell.stages.cancelled"
> = {
  discuss: "shell.stages.discuss",
  specify: "shell.stages.specify",
  implement: "shell.stages.implement",
  accept: "shell.stages.accept",
  cancelled: "shell.stages.cancelled",
};

/**
 * Brief-centric four-stage workbench (`Discuss`, `Specify`, `Implement`, `Accept`).
 */
export function BriefWorkspace({
  client,
  store,
  projectId,
  briefId,
  stage,
  round = null,
  bundle,
  briefOverride,
  onBriefCreated,
  onBriefArchived,
  now = () => Date.now(),
}: BriefWorkspaceProps): ReactElement {
  const { t } = useTranslation();
  const state = usePanelState(store);
  const [localBrief, setLocalBrief] = useState<BriefSummary | null>(null);
  const project = state.projectsById[projectId] ?? null;
  const brief =
    briefId !== null
      ? (state.briefsById[briefId] ??
        (briefOverride?.brief_id === briefId ? briefOverride : null) ??
        (localBrief?.brief_id === briefId ? localBrief : null))
      : null;

  const cancelBrief = useCancelBrief(
    client,
    briefId ?? undefined,
    brief?.stage,
    t("workspace.cancelBriefOutcome", { title: brief?.requirement.title ?? "" }),
  );
  const archiveBrief = useArchiveBrief(
    client,
    briefId ?? undefined,
    (archivedId) => {
      onBriefArchived?.(archivedId);
      navigate({ kind: "inbox", filterBriefId: null });
    },
  );

  if (briefId === null) {
    return (
      <section className="space-y-5" data-testid="brief-workspace-new">
        <header className="flex items-center gap-2">
          <h1 className="text-xl font-semibold tracking-tight text-ink m-0">
            {t("shell.breadcrumb.newBrief")}
          </h1>
        </header>
        <StageStepper
          briefStage="discuss"
          activeStage="discuss"
          lastReached="discuss"
          onSelectStage={() => {}}
        />
        <div role="tabpanel" aria-labelledby="workspace-tab-discuss">
          <Stage1Form
            client={client}
            projectId={projectId}
            facts={project?.baseline_facts ?? null}
            now={now}
            onFrozen={(frozen) => {
              setLocalBrief(frozen);
              onBriefCreated?.(frozen);
              navigate(
                {
                  kind: "brief-workspace",
                  projectId,
                  briefId: frozen.brief_id,
                  stage: "specify",
                  round: null,
                },
                { replace: true },
              );
            }}
            onRefreshBaseline={() => store.refreshProjectsNow()}
          />
        </div>
      </section>
    );
  }

  if (brief === null) {
    return (
      <AlertBanner tone="info" liveRole="status" data-testid="brief-pending">
        {t("spec.briefPendingPrefix")}{" "}
        <code className="font-mono-tabular text-xs">{briefId}</code>.{" "}
        {t("spec.briefPendingSuffix")}
      </AlertBanner>
    );
  }

  const openCards = selectOpenCards(state).filter((card) => card.brief_id === briefId);
  const signOffCard = openCards
    .filter((card) => isStage4OfferCard(card))
    .sort((a, b) => b.created_at_ms - a.created_at_ms)[0];
  const ticketCount = Object.keys(state.ticketsByBriefId[briefId] ?? {}).length;
  const briefStage: WorkflowStage = brief.stage ?? "discuss";
  const lastReached = lastReachedStage(brief, {
    hasAcceptanceBundle: bundle !== null && bundle.brief_id === briefId,
    cards: openCards,
    ticketCount,
  });

  const isArchived = Boolean(brief.archived_at_ms);
  const isCancelled = cancelBrief.isCancelled || briefStage === "cancelled";
  const isAcceptSignedOff =
    stage === "accept" && bundle !== null && signOffCard === undefined;
  const isHistoricalRound =
    stage === "specify" && round !== null && round !== undefined && round !== brief.active_round;
  const showCancelButton = !isArchived && !isCancelled && !isAcceptSignedOff && !isHistoricalRound;
  const ledger = state.implementFlowLedgersByBriefId[briefId] ?? null;
  const showArchiveButton =
    !isArchived && !isHistoricalRound && isBriefArchivable(brief, openCards.length, ledger);

  const isSpecifyReadOnly =
    isArchived || isCancelled || stageIndex(lastReached) > stageIndex("specify");

  return (
    <section className="space-y-5" data-testid="brief-workspace">
      <header className="flex flex-wrap items-center justify-between gap-3">
        <div className="min-w-0 flex items-center gap-2.5">
          <h1
            className="min-w-0 truncate text-xl font-semibold tracking-tight text-ink m-0"
            title={brief.requirement.title}
          >
            {brief.requirement.title}
          </h1>
          <Badge tone={STAGE_BADGE_TONE[briefStage]} data-testid="workspace-brief-stage">
            {t(STAGE_LABEL_KEY[briefStage])}
          </Badge>
        </div>

        {(showArchiveButton || showCancelButton) && (
          <div className="flex items-center gap-2">
            {showArchiveButton && (
              <ArchiveBriefButton
                archiving={archiveBrief.archiving}
                label={t("workspace.archiveBriefButton")}
                archivingLabel={t("workspace.archivingBrief")}
                testId="workspace-archive-brief-btn"
                onClick={archiveBrief.openConfirm}
              />
            )}
            {showCancelButton && (
              <CancelBriefButton
                cancelling={cancelBrief.cancelling}
                label={t("workspace.cancelBriefButton")}
                cancellingLabel={t("workspace.cancellingBrief")}
                testId="workspace-cancel-brief-btn"
                onClick={cancelBrief.openConfirm}
              />
            )}
          </div>
        )}
      </header>

      <ArchiveBriefErrorBanner error={archiveBrief.error} />
      <CancelBriefFeedback
        isCancelled={isCancelled}
        cancelledBanner={t("workspace.cancelledBanner")}
        cancelledBannerTestId="workspace-brief-cancelled-banner"
        outcome={cancelBrief.outcome}
        error={cancelBrief.error}
      />

      <StageStepper
        briefStage={briefStage}
        activeStage={stage}
        lastReached={lastReached}
        onSelectStage={(nextStage) =>
          navigate({
            kind: "brief-workspace",
            projectId,
            briefId,
            stage: nextStage,
            round: null,
          })
        }
      />

      <div role="tabpanel" aria-labelledby={`workspace-tab-${stage}`}>
        {stage === "discuss" && <DiscussReadOnlyView brief={brief} />}
        {stage === "specify" && (
          <SpecifyTab
            client={client}
            projectId={projectId}
            brief={brief}
            round={state.roundsByBriefId[briefId] ?? null}
            cards={openCards}
            specQueries={state.specQueriesByBriefId[briefId] ?? []}
            viewingRound={round}
            roundListVersion={state.roundListsVersionByBriefId?.[briefId] ?? 0}
            hideCancelBrief
            readOnly={isSpecifyReadOnly}
          />
        )}
        {stage === "implement" && (
          <PipelineDagBoard
            state={state}
            briefId={briefId}
            client={client}
            bundle={bundle}
            hideStage4
            hideCancelBrief
          />
        )}
        {stage === "accept" && (
          <Stage4Review
            key={briefId}
            card={signOffCard}
            bundle={bundle}
            client={client}
            ledger={ledger}
            {...(project?.default_target_branch !== undefined
              ? { defaultTargetBranch: project.default_target_branch }
              : {})}
          />
        )}
      </div>

      <CancelBriefDialog
        open={cancelBrief.confirmOpen}
        title={t("workspace.cancelBriefTitle")}
        description={t("workspace.cancelBriefPrompt", { title: brief.requirement.title })}
        confirmLabel={t("workspace.cancelBriefConfirm")}
        cancellingLabel={t("workspace.cancellingBrief")}
        cancelling={cancelBrief.cancelling}
        testId="workspace-cancel-brief-confirm"
        onConfirm={() => void cancelBrief.executeCancel()}
        onCancel={cancelBrief.closeConfirm}
      />

      <ArchiveBriefDialog
        open={archiveBrief.confirmOpen}
        title={t("workspace.archiveBriefTitle")}
        description={t("workspace.archiveBriefPrompt", { title: brief.requirement.title })}
        confirmLabel={t("workspace.archiveBriefConfirm")}
        archivingLabel={t("workspace.archivingBrief")}
        archiving={archiveBrief.archiving}
        onConfirm={() => void archiveBrief.executeArchive()}
        onCancel={archiveBrief.closeConfirm}
      />
    </section>
  );
}
